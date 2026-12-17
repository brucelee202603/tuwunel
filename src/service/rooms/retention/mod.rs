//! Retains original event JSON when accepted timeline events are redacted.
//!
//! Originals are indexed by redaction time for periodic expiry. Saving and
//! scheduled cleanup are controlled independently so operators can retain
//! originals indefinitely when expiry is disabled.

use std::{
	sync::{Arc, Mutex},
	time::Duration,
};

use async_trait::async_trait;
use futures::{Stream, TryStreamExt};
use lru_cache::LruCache;
use ruma::{CanonicalJsonObject, EventId, OwnedRoomId};
use tuwunel_core::{
	Result, debug_info, expected, implement,
	matrix::pdu::PduEvent,
	utils::{TryReadyExt, time::now},
};
use tuwunel_database::{Database, Deserialized, Json, Map};
use tuwunel_database::keyval::KeyBuf;

use crate::rooms::timeline::RoomMutexGuard;

mod cursor;

mod candidates;
#[allow(unused_imports)]
pub(crate) use candidates::ParsedPurgeJob;

mod expiry;
pub use expiry::{adjust_batch_size, clamp_lifetime, is_pdu_expired, now_millis, should_filter_pdu};

mod filter;
pub use filter::retention_filter_pdus;

mod policy;

mod purge;

mod job;

#[cfg(test)]
mod tests;

#[cfg(test)]
mod retention_tests;

/// 某个房间的有效保留策略（已应用三层优先级和 clamp）
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RetentionPolicy {
	/// 最长保留时长；None 表示无限期保留
	pub max_lifetime: Option<Duration>,
	/// 最短保留时长；None 表示无最短约束
	pub min_lifetime: Option<Duration>,
}

/// Purge_Worker 运行时状态，供 retention-stats 命令读取
/// 使用原子变量，无需持锁即可读取
pub struct PurgeStats {
	/// 上次 Worker 完成时的 Unix 时间戳（秒）
	pub last_run_ts: std::sync::atomic::AtomicI64,
	/// 上次运行删除的 PDU 总数
	pub last_deleted_count: std::sync::atomic::AtomicU64,
	/// 上次运行是否触发了 compaction
	pub last_compact_triggered: std::sync::atomic::AtomicBool,
	/// 上次 compaction 是否成功
	pub last_compact_success: std::sync::atomic::AtomicBool,
	/// 本批处理的房间数
	pub last_rooms_processed: std::sync::atomic::AtomicU64,
	/// 本批跳过的 PDU 数（min_lifetime 保护）
	pub last_skipped_count: std::sync::atomic::AtomicU64,
	/// 本批总耗时（毫秒）
	pub last_batch_duration_ms: std::sync::atomic::AtomicU64,
	/// 连续 compact 跳过次数
	pub consecutive_compact_skips: std::sync::atomic::AtomicU64,
	/// 处理最慢的前 3 个房间（RwLock 保护）
	pub slowest_rooms: tokio::sync::RwLock<Vec<(OwnedRoomId, u64)>>,
}

impl Default for PurgeStats {
	fn default() -> Self {
		Self {
			last_run_ts: std::sync::atomic::AtomicI64::new(0),
			last_deleted_count: std::sync::atomic::AtomicU64::new(0),
			last_compact_triggered: std::sync::atomic::AtomicBool::new(false),
			last_compact_success: std::sync::atomic::AtomicBool::new(false),
			last_rooms_processed: std::sync::atomic::AtomicU64::new(0),
			last_skipped_count: std::sync::atomic::AtomicU64::new(0),
			last_batch_duration_ms: std::sync::atomic::AtomicU64::new(0),
			consecutive_compact_skips: std::sync::atomic::AtomicU64::new(0),
			slowest_rooms: tokio::sync::RwLock::new(Vec::new()),
		}
	}
}

/// Stores and expires the unredacted originals of redacted events.
///
/// Each retained event has a primary row and a time-ordered expiry index row.
/// The background worker removes entries once their configured retention
/// interval has elapsed.
pub struct Service {
	services: Arc<crate::services::OnceServices>,
	eventid_originalpdu: Arc<Map>,
	timeredacted_eventid: Arc<Map>,
	// 新增：保留策略清理游标
	pub(crate) retention_purge_cursor: Arc<Map>,
	// 新增：策略 LRU 缓存（容量 1000）
	pub(crate) policy_cache: Mutex<LruCache<OwnedRoomId, Option<RetentionPolicy>>>,
	// 新增：Purge_Worker 运行时统计
	pub stats: Arc<PurgeStats>,
	// 新增：防止并发 compaction 的 tokio Mutex
	pub(crate) compact_lock: Arc<tokio::sync::Mutex<()>>,
	// purge_room 需要直接操作的数据库 map（与 timeline::Service 共享同名 CF）
	pub(crate) pduid_pdu: Arc<Map>,
	pub(crate) eventid_pduid: Arc<Map>,
	pub(crate) eventid_outlierpdu: Arc<Map>,
	pub(crate) roomid_tscount_pducount: Arc<Map>,
	pub(crate) db: Arc<Database>,
}

#[async_trait]
impl crate::Service for Service {
	fn build(args: &crate::Args<'_>) -> Result<Arc<Self>> {
		Ok(Arc::new(Self {
			services: args.services.clone(),
			eventid_originalpdu: args.db["eventid_originalpdu"].clone(),
			timeredacted_eventid: args.db["timeredacted_eventid"].clone(),
			retention_purge_cursor: args.db["retention_purge_cursor"].clone(),
			policy_cache: Mutex::new(LruCache::new(1000)),
			stats: Arc::new(PurgeStats::default()),
			compact_lock: Arc::new(tokio::sync::Mutex::new(())),
			pduid_pdu: args.db["pduid_pdu"].clone(),
			eventid_pduid: args.db["eventid_pduid"].clone(),
			eventid_outlierpdu: args.db["eventid_outlierpdu"].clone(),
			roomid_tscount_pducount: args.db["roomid_tscount_pducount"].clone(),
			db: args.db.clone(),
		}))
	}

	async fn worker(self: Arc<Self>) -> Result {
		use std::time::Instant;
		use tuwunel_core::utils::time::parse_duration;
		use crate::rooms::retention::{candidates::ParsedPurgeJob, job::PurgeJobState};

		// Parse purge-job configs once at startup
		let parsed_jobs: Vec<ParsedPurgeJob> =
			if self.services.config.retention_purge_jobs.is_empty() {
				vec![ParsedPurgeJob {
					interval: Duration::from_secs(86400),
					shortest_max_lifetime: None,
					longest_max_lifetime: None,
				}]
			} else {
				self.services
					.config
					.retention_purge_jobs
					.iter()
					.filter_map(|job| {
						let interval = parse_duration(&job.interval).ok()?;
						let shortest = job
							.shortest_max_lifetime
							.as_deref()
							.and_then(|s| parse_duration(s).ok());
						let longest = job
							.longest_max_lifetime
							.as_deref()
							.and_then(|s| parse_duration(s).ok());
						Some(ParsedPurgeJob {
							interval,
							shortest_max_lifetime: shortest,
							longest_max_lifetime: longest,
						})
					})
					.collect()
			};

		let init_batch_size = self.services.config.retention_purge_batch_size;
		let mut job_states: Vec<PurgeJobState> = parsed_jobs
			.into_iter()
			.map(|config| {
				let last_triggered = Instant::now()
					.checked_sub(config.interval)
					.unwrap_or_else(Instant::now);
				PurgeJobState {
					current_batch_size: init_batch_size,
					last_triggered,
					config,
					running_handle: None,
				}
			})
			.collect();

		loop {
			// Existing redaction-retention cleanup
			let retention_seconds = self.services.config.redaction_retention_seconds;
			if retention_seconds != 0 {
				debug_info!("Cleaning up retained events");
				let now = now().as_secs();
				let count = self
					.timeredacted_eventid
					.keys::<(u64, &EventId)>()
					.ready_try_take_while(|(time_redacted, _)| {
						let time_redacted = *time_redacted;
						Ok(expected!(time_redacted + retention_seconds) < now)
					})
					.ready_try_fold_default(|count: usize, (time_redacted, event_id)| {
						self.eventid_originalpdu.remove(event_id);
						self.timeredacted_eventid.del((time_redacted, event_id));
						Ok(count.saturating_add(1))
					})
					.await?;
				debug_info!(?count, "Finished cleaning up retained events");
			}

			// Retention purge jobs — each job runs as an independent background
			// task so that a long-running purge cannot block the main worker loop
			// or delay shutdown signal handling.
			if self.services.config.retention_enabled {
				// Determine whether any new jobs are about to be spawned this tick.
				// Stats are reset only when at least one new job is about to start,
				// so that the last-run figures remain visible between runs.
				let mut any_spawning = false;
				for state in job_states.iter() {
					if state.last_triggered.elapsed() < state.config.interval {
						continue;
					}
					// Job whose handle finished (or was never started) is eligible.
					let handle_idle = state
						.running_handle
						.as_ref()
						.map_or(true, |h| h.is_finished());
					if handle_idle {
						any_spawning = true;
						break;
					}
				}
				if any_spawning {
					use std::sync::atomic::Ordering;
					let st = &self.stats;
					st.last_deleted_count.store(0, Ordering::Relaxed);
					st.last_rooms_processed.store(0, Ordering::Relaxed);
					st.last_skipped_count.store(0, Ordering::Relaxed);
				}

				for (idx, state) in job_states.iter_mut().enumerate() {
					// Check whether this job's interval has elapsed.
					if state.last_triggered.elapsed() < state.config.interval {
						continue;
					}

					// If the previous run is still executing, skip this tick to
					// avoid overlapping executions of the same job.
					if let Some(ref mut handle) = state.running_handle {
						if !handle.is_finished() {
							tuwunel_core::debug!(
								idx,
								"retention: purge job still running, skipping tick"
							);
							continue;
						}
						// Previous run finished — read back the auto-adjusted batch size.
						if let Ok(new_size) = handle.await {
							state.current_batch_size = new_size;
						}
						state.running_handle = None;
					}

					// Spawn the purge job as a background task.  The task returns
					// the (possibly auto-adjusted) batch_size so the worker loop
					// can apply it on the next tick.
					let svc = self.clone();
					let job_idx = idx as u8;
					let batch_size = state.current_batch_size;
					let job_config = ParsedPurgeJob {
						interval: state.config.interval,
						shortest_max_lifetime: state.config.shortest_max_lifetime,
						longest_max_lifetime: state.config.longest_max_lifetime,
					};

					let handle = tokio::task::spawn(async move {
						use crate::rooms::retention::job::PurgeJobState;
						let mut ephemeral_state = PurgeJobState {
							current_batch_size: batch_size,
							last_triggered: Instant::now(),
							config: job_config,
							running_handle: None,
						};
						svc.run_purge_job(job_idx, &mut ephemeral_state).await;
						// Return the (possibly auto-adjusted) batch size to the caller.
						ephemeral_state.current_batch_size
					});

					state.running_handle = Some(handle);
					state.last_triggered = Instant::now();
				}
			}

			tokio::select! {
				() = tokio::time::sleep(Duration::from_secs(60)) => {},
				() = self.services.server.until_shutdown() => return Ok(()),
			}
		}
	}

	fn name(&self) -> &str { crate::service::make_name(std::module_path!()) }
}

/// Returns a retained original decoded as a PDU.
///
/// Missing rows and malformed stored JSON are reported to the caller.
#[implement(Service)]
pub async fn get_original_pdu(&self, event_id: &EventId) -> Result<PduEvent> {
	self.eventid_originalpdu
		.get(event_id)
		.await?
		.deserialized()
}

/// Returns a retained original as canonical event JSON.
///
/// Missing rows and malformed stored JSON are reported to the caller.
#[implement(Service)]
pub async fn get_original_pdu_json(&self, event_id: &EventId) -> Result<CanonicalJsonObject> {
	self.eventid_originalpdu
		.get(event_id)
		.await?
		.deserialized()
}

/// Retains an event's original JSON before it is redacted.
///
/// Saving is skipped when saving originals is disabled or an original already
/// exists.
/// The primary row and its redaction-time expiry index are committed in one
/// transaction while the caller retains the room timeline guard.
#[implement(Service)]
pub async fn save_original_pdu(
	&self,
	event_id: &EventId,
	pdu: &CanonicalJsonObject,
	_state_lock: &RoomMutexGuard,
) {
	if !self.services.config.save_unredacted_events {
		return;
	}

	if self
		.eventid_originalpdu
		.exists(event_id)
		.await
		.is_ok()
	{
		return;
	}

	self.insert_original(event_id, pdu, now().as_secs());
}

/// Writes a retained original and its expiry index atomically.
///
/// The supplied timestamp is the redaction time used by the cleanup worker.
#[implement(Service)]
fn insert_original(&self, event_id: &EventId, pdu: &CanonicalJsonObject, time: u64) {
	let mut txn = self.services.db.txn();

	txn.raw_put(&self.eventid_originalpdu, event_id, Json(pdu));
	txn.put_raw(&self.timeredacted_eventid, (time, event_id), []);
	txn.execute();
}

/// Streams the raw JSON values of all retained originals.
///
/// Values borrow the database cursor and must be owned before they are retained
/// across another poll. Storage errors remain in the stream.
#[implement(Service)]
pub fn retained_pdus_raw(&self) -> impl Stream<Item = Result<&[u8]>> + Send {
	self.eventid_originalpdu
		.raw_stream()
		.map_ok(|x| x.1)
}

/// Drops the retained original of a purged event.
///
/// The paired expiry-index row is deliberately left for the retention worker
/// to reap at its scheduled time.
#[implement(Service)]
pub fn purge_original(&self, event_id: &EventId) { self.eventid_originalpdu.remove(event_id); }

// ── Placeholder stubs for tasks 6.1 and 7.1 ──────────────────────────────────
//
// `try_trigger_compaction` (task 6.1) and `update_stats` (task 7.1) are
// implemented in later waves. The stubs below let `run_purge_job` (task 5.4)
// compile without error in the meantime.

/// Triggers a manual RocksDB compaction over the deleted key range.
#[implement(Service)]
pub async fn try_trigger_compaction(
	&self,
	first_key: Option<KeyBuf>,
	last_key: Option<KeyBuf>,
) -> bool {
	use std::{sync::atomic::Ordering, time::Instant};
	use tuwunel_core::{debug, warn};
	use tuwunel_database::compact::Options;

	// Use try_lock_owned so the guard owns its Arc and is 'static-safe for spawn_blocking
	let guard = match self.compact_lock.clone().try_lock_owned() {
		Ok(g) => g,
		Err(_) => {
			let skips = self
				.stats
				.consecutive_compact_skips
				.fetch_add(1, Ordering::Relaxed)
				.saturating_add(1);
			debug!("retention: compaction skipped: previous run still in progress (skips={skips})");
			if skips >= 3 {
				warn!(
					"retention compaction consistently skipped: possible long-running \
					 compaction or high write load (consecutive_skips={skips})"
				);
			}
			return false;
		},
	};

	self.stats.consecutive_compact_skips.store(0, Ordering::Relaxed);

	let opts = Options {
		range: (first_key, last_key),
		level: (None, None),
		exhaustive: false,
		exclusive: false,
	};

	let pduid_pdu = self.pduid_pdu.clone();
	let eventid_pduid = self.eventid_pduid.clone();
	let roomid_tscount = self.roomid_tscount_pducount.clone();
	let compact_start = Instant::now();

	let result = tokio::task::spawn_blocking(move || {
		let _guard = guard;
		pduid_pdu.compact_blocking(opts.clone())?;
		eventid_pduid.compact_blocking(opts.clone())?;
		roomid_tscount.compact_blocking(opts)?;
		Ok::<_, tuwunel_core::Error>(())
	})
	.await;

	let elapsed_ms = compact_start.elapsed().as_millis() as u64;
	match result {
		Ok(Ok(())) => {
			tuwunel_core::debug!(elapsed_ms, "retention compaction completed");
			true
		},
		Ok(Err(e)) => {
			tuwunel_core::warn!(?e, "retention compaction failed");
			false
		},
		Err(e) => {
			tuwunel_core::warn!(?e, "retention compaction task panicked");
			false
		},
	}
}

/// Updates `PurgeStats` atomically after a purge batch completes.
///
/// When multiple purge jobs run concurrently, counts are **accumulated**
/// (deleted, skipped, rooms) so that the stats reflect the total across all
/// jobs rather than the last writer's data. The timestamps, duration, and
/// compaction fields are overwritten on each call (last writer wins), which is
/// acceptable because those fields describe a single job's characteristics.
#[implement(Service)]
pub(crate) fn update_stats(
	&self,
	deleted: u64,
	skipped: u64,
	rooms: u64,
	batch_ms: u64,
	compact_triggered: bool,
	compact_success: bool,
	slowest: &[(OwnedRoomId, u64)],
) {
	use std::sync::atomic::Ordering;

	let s = &self.stats;
	let ts = now().as_secs() as i64;
	s.last_run_ts.store(ts, Ordering::Relaxed);
	// Accumulate counts so concurrent jobs don't overwrite each other's data.
	s.last_deleted_count.fetch_add(deleted, Ordering::Relaxed);
	s.last_rooms_processed.fetch_add(rooms, Ordering::Relaxed);
	s.last_skipped_count.fetch_add(skipped, Ordering::Relaxed);
	s.last_batch_duration_ms.store(batch_ms, Ordering::Relaxed);
	s.last_compact_triggered.store(compact_triggered, Ordering::Relaxed);
	s.last_compact_success.store(compact_success, Ordering::Relaxed);

	if let Ok(mut guard) = s.slowest_rooms.try_write() {
		guard.clear();
		guard.extend_from_slice(slowest);
	}
}
