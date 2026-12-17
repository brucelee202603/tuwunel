//! Media auto-cleanup worker: retention, URL-preview GC, pending MXC cleanup.

use std::{
	sync::atomic::Ordering,
	time::{Duration, Instant},
};

use futures::{StreamExt, pin_mut};
use tuwunel_core::{
	debug, debug_info,
	utils::time::{now, now_millis},
	warn,
};

use super::{RetentionCycleResult, Service};

// ── Worker main loop ─────────────────────────────────────────────────────────

impl Service {
	/// Background worker: runs access-time flush, media retention, URL-preview
	/// GC, and pending-MXC cleanup on configurable intervals.
	pub(crate) async fn worker_loop(self: std::sync::Arc<Self>) -> tuwunel_core::Result {
		use tokio::time::{interval, MissedTickBehavior};
		let config = &self.services.config;

		let mut access_flush = interval(Duration::from_secs(60));
		access_flush.set_missed_tick_behavior(MissedTickBehavior::Delay);
		let retention_dur = tuwunel_core::utils::time::parse_duration(
			&config.media_retention_check_interval,
		)
		.unwrap_or(Duration::from_secs(3600));
		let pending_dur = tuwunel_core::utils::time::parse_duration(
			&config.media_retention_pending_cleanup_interval,
		)
		.unwrap_or(Duration::from_secs(3600));

		let mut retention_ticker = interval(retention_dur);
		retention_ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
		let mut pending_ticker = interval(pending_dur);
		pending_ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
		// L-3: only create the URL-GC ticker when the url_preview feature is compiled in.
		// This avoids a useless wakeup every url_preview_cleanup_interval when the feature
		// is absent.
		#[cfg(feature = "url_preview")]
		let url_gc_dur = tuwunel_core::utils::time::parse_duration(
			&config.url_preview_cleanup_interval,
		)
		.unwrap_or(Duration::from_secs(3600));
		#[cfg(feature = "url_preview")]
		let mut url_gc_ticker = {
			let mut t = interval(url_gc_dur);
			t.set_missed_tick_behavior(MissedTickBehavior::Delay);
			t
		};

		// consume the immediate first tick so tasks don't fire at t=0
		access_flush.tick().await;
		retention_ticker.tick().await;
		#[cfg(feature = "url_preview")]
		url_gc_ticker.tick().await;
		pending_ticker.tick().await;

		loop {
			// Re-read config fields each tick so runtime config reloads take effect
			// without requiring a service restart.
			let retention_enabled = config.media_retention_enabled;
			let retention_has_lifetime = config.media_retention_local_media_lifetime.is_some()
				|| config.media_retention_remote_media_lifetime.is_some();

			// L-3: When url_preview is not compiled in, the GC future never resolves so
			// the select branch is never chosen.
			#[cfg(feature = "url_preview")]
			let url_gc_fut = url_gc_ticker.tick();
			#[cfg(not(feature = "url_preview"))]
			let url_gc_fut = std::future::pending::<tokio::time::Instant>();

			tokio::select! {
				_ = access_flush.tick() => {
					self.flush_recently_accessed().await;
				}
				_ = retention_ticker.tick(), if retention_enabled && retention_has_lifetime => {
					let result = self.run_retention_cycle().await;
					self.update_cleanup_stats(&result);
					debug_info!(
						local = result.local_deleted,
						remote = result.remote_deleted,
						avatar_spared = result.avatar_spared,
						protected = result.protected_skipped,
						"Media retention cycle completed"
					);
				}
				_ = url_gc_fut => {
					#[cfg(feature = "url_preview")]
					self.run_url_preview_gc().await;
				}
				_ = pending_ticker.tick(), if retention_enabled => {
					self.run_pending_cleanup().await;
				}
				() = self.services.server.until_shutdown() => {
					// Flush any pending access-time records before exiting
					self.flush_recently_accessed().await;
					return Ok(());
				},
			}
		}
	}

	pub(super) fn update_cleanup_stats(&self, result: &RetentionCycleResult) {
		let stats = &self.cleanup_stats;
		let now_secs = now().as_secs() as i64;
		stats.last_run_ts.store(now_secs, Ordering::Relaxed);
		stats.last_local_deleted.store(result.local_deleted, Ordering::Relaxed);
		stats.last_remote_deleted.store(result.remote_deleted, Ordering::Relaxed);
		// H-2 / M-1: store both split skip counters and compact_success.
		stats.last_avatar_spared.store(result.avatar_spared, Ordering::Relaxed);
		stats.last_protected_count.store(result.protected_skipped, Ordering::Relaxed);
		stats.last_compact_triggered.store(result.compact_triggered, Ordering::Relaxed);
		stats.last_compact_success.store(result.compact_success, Ordering::Relaxed);
		stats.total_local_deleted.fetch_add(result.local_deleted, Ordering::Relaxed);
		stats.total_remote_deleted.fetch_add(result.remote_deleted, Ordering::Relaxed);
	}
}

// ── Retention cycle ──────────────────────────────────────────────────────────

impl Service {
	/// Run one full media retention cleanup cycle.
	pub(crate) async fn run_retention_cycle(&self) -> RetentionCycleResult {
		let config = &self.services.config;
		let started = Instant::now();

		let local_lifetime_secs: Option<u64> = config
			.media_retention_local_media_lifetime
			.as_deref()
			.and_then(|s| tuwunel_core::utils::time::parse_duration(s).ok())
			.map(|d| d.as_secs());

		let remote_lifetime_secs: Option<u64> = config
			.media_retention_remote_media_lifetime
			.as_deref()
			.and_then(|s| tuwunel_core::utils::time::parse_duration(s).ok())
			.map(|d| d.as_secs());

		// Collect avatar MXCs to spare (if protect_profiles is on)
		let spared = if config.media_retention_protect_profiles {
			self.avatar_mxcs().await
		} else {
			std::collections::HashSet::new()
		};

		let now_secs = now().as_secs();
		let mut local_deleted: u64 = 0;
		let mut remote_deleted: u64 = 0;
		// M-1: track avatar whitelist skips and explicit-protect skips separately.
		let mut avatar_spared: u64 = 0;
		let mut protected_skipped: u64 = 0;

		// Stream all known MXC URIs.
		// The same MXC appears multiple times in mediaid_file (once per variant / thumbnail
		// size); we deduplicate by MXC string so each logical media item is deleted at most
		// once per cycle, avoiding redundant storage I/O after the first successful delete.
		//
		// M-2: Use stream_all_media_keys() to avoid loading the full mediaid_file table
		// into memory at once. Keys are processed one at a time as they arrive from the DB.
		// seen_mxcs de-duplicates MXC strings; kept in memory but typically much smaller
		// than the full key set (many variant rows share one MXC string).
		//
		// L-5: seen_mxcs starts with a reasonable default capacity. We no longer have
		// all_keys.len() available upfront (streaming), so use a fixed initial capacity.
		let mut seen_mxcs: std::collections::HashSet<String> =
			std::collections::HashSet::with_capacity(1024);
		let key_stream = self.db.stream_all_media_keys();
		pin_mut!(key_stream);
		while let Some(key) = key_stream.next().await {
			if self.services.server.is_stopping() {
				break;
			}

			// Parse MXC URI from the raw key (first 0xFF-delimited segment)
			let mxc_bytes = key.split(|&b| b == 0xFF).next().unwrap_or(&key);
			let Ok(mxc_str) = std::str::from_utf8(mxc_bytes) else {
				continue;
			};

			// Skip variants of an already-processed MXC
			if !seen_mxcs.insert(mxc_str.to_owned()) {
				continue;
			}
			let mxc_uri: ruma::OwnedMxcUri = ruma::OwnedMxcUri::from(mxc_str);
			// Parse Mxc<'_> borrowing mxc_uri
			let mxc: ruma::Mxc<'_> = match mxc_uri.as_str().try_into() {
				| Ok(m) => m,
				| Err(_) => continue,
			};

			// M-1: avatar whitelist takes priority; count separately from explicit protect.
			if spared.contains(&mxc_uri) {
				avatar_spared = avatar_spared.saturating_add(1);
				continue;
			}

			// Explicit protect flag
			if self.db.is_protected(mxc_str).await {
				protected_skipped = protected_skipped.saturating_add(1);
				continue;
			}

			let sn_res = mxc_uri.server_name();
			let fallback_sn = self.services.globals.server_name();
			let sn = sn_res.unwrap_or(fallback_sn);
			let is_local = self.services.globals.server_is_ours(sn);

			if is_local {
				let Some(lifetime) = local_lifetime_secs else { continue; };
				let Ok(media_id) = mxc_uri.media_id() else { continue; };
				// TODO(known-limitation): mtime fallback not yet implemented.
				// Media items with no last_access_ts record (e.g. uploaded before this
				// feature was added and not covered by the backfill migration) are skipped
				// and will never be cleaned up until they get a fresh access record.
				// Fix: call storage_provider.head(key).last_modified here.
				let access_ts = self.db.get_local_last_access_ts(media_id).await;
				let Some(ts) = access_ts else { continue; };
				if now_secs.saturating_sub(ts) > lifetime {
					if self.delete(&mxc).await.is_ok() {
						local_deleted = local_deleted.saturating_add(1);
					} else {
						// L-4: use warn! so deletion failures surface in production logs.
						warn!(%mxc_uri, "retention: failed to delete local media");
					}
				}
			} else {
				let Some(lifetime) = remote_lifetime_secs else { continue; };
				let Ok(server_name) = mxc_uri.server_name() else { continue; };
				let Ok(media_id) = mxc_uri.media_id() else { continue; };
				let access_ts =
					self.db.get_remote_last_access_ts(server_name.as_str(), media_id).await;
				let Some(ts) = access_ts else { continue; };
				if now_secs.saturating_sub(ts) > lifetime {
					if self.delete(&mxc).await.is_ok() {
						remote_deleted = remote_deleted.saturating_add(1);
					} else {
						// L-4: use warn! so deletion failures surface in production logs.
						warn!(%mxc_uri, "retention: failed to delete remote media");
					}
				}
			}
		}

		// Compaction
		// L-2: threshold = 0 means compaction is disabled; threshold > 0 enables it
		// and triggers once total deletions reach that count.
		let total_deleted = local_deleted.saturating_add(remote_deleted);
		let threshold = config.media_retention_compact_threshold;
		let compact_triggered = threshold > 0 && total_deleted >= threshold;
		let compact_success = if compact_triggered {
			self.try_trigger_compaction().await
		} else {
			false
		};

		let duration_ms = started.elapsed().as_millis() as u64;

		RetentionCycleResult {
			local_deleted,
			remote_deleted,
			avatar_spared,
			protected_skipped,
			compact_triggered,
			compact_success,
			duration_ms,
		}
	}

	/// Attempt to trigger a RocksDB compaction (non-blocking via try_lock).
	async fn try_trigger_compaction(&self) -> bool {
		// Use try_lock_owned so the guard is 'static-safe for spawn_blocking
		let guard = match self.compact_lock.clone().try_lock_owned() {
			| Ok(g) => g,
			| Err(_) => {
				debug!("media retention: compaction skipped (another run in progress)");
				return false;
			},
		};

		// Wait for pending compactions on the whole engine
		let engine = self.services.db.engine.clone();
		let result = tokio::task::spawn_blocking(move || {
			let _guard = guard;
			engine.wait_compactions_blocking()
		})
		.await;

		match result {
			| Ok(Ok(())) => {
				debug!("media retention: compaction completed");
				true
			},
			| Ok(Err(e)) => {
				warn!("media retention: compaction failed: {e}");
				false
			},
			| Err(e) => {
				warn!("media retention: compaction task panicked: {e}");
				false
			},
		}
	}
}

// ── URL preview GC ───────────────────────────────────────────────────────────

impl Service {
	#[cfg(feature = "url_preview")]
	pub async fn run_url_preview_gc(&self) {
		let now = now_millis();
		let mut deleted: u64 = 0;

		// Collect expired preview keys first, then process each
		let all_keys: Vec<String> = {
			let stream = self.db.stream_url_preview_keys();
			pin_mut!(stream);
			let mut v = Vec::new();
			while let Some(key) = stream.next().await {
				v.push(key);
			}
			v
		};

		for url_key in all_keys {
			// Use get_url_preview_for_gc to get the entry regardless of expiry,
			// so we can read media_mxc and expires_ts to decide cleanup.
			let Some(cached) = self.db.get_url_preview_for_gc(&url_key).await else {
				// Entry failed to deserialize (corrupt/legacy format) — remove it.
				debug!(%url_key, "url_preview GC: removing undeserializable entry");
				self.db.remove_url_preview(&url_key);
				deleted = deleted.saturating_add(1);
				continue;
			};

			if cached.expires_ts >= now {
				continue; // not expired
			}

			// Delete associated media if any
			if let Some(mxc_str) = cached.media_mxc {
				if let Ok(mxc) = mxc_str.as_str().try_into() {
					let _ = self.delete(&mxc).await;
				}
			}
			self.db.remove_url_preview(&url_key);
			deleted = deleted.saturating_add(1);
		}

		debug!(deleted, "URL preview GC completed");
	}

	#[cfg(not(feature = "url_preview"))]
	pub async fn run_url_preview_gc(&self) {}
}

// ── Pending MXC cleanup ──────────────────────────────────────────────────────

impl Service {
	pub async fn run_pending_cleanup(&self) {
		let now = now_millis();
		let mut deleted: u64 = 0;

		let expired: Vec<String> = {
			let stream = self.db.stream_pending_mxcs();
			pin_mut!(stream);
			let mut v = Vec::new();
			while let Some((mxc_key, (expires_at, _user))) = stream.next().await {
				if expires_at < now {
					v.push(mxc_key);
				}
			}
			v
		};

		for mxc_key in expired {
			self.db.remove_pending_mxc_by_key(&mxc_key);
			deleted = deleted.saturating_add(1);
		}

		debug!(deleted, "Pending MXC cleanup completed");
		self.cleanup_stats
			.last_pending_deleted
			.store(deleted, Ordering::Relaxed);
	}
}
