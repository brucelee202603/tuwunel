//! Batch execution of a single retention purge job.

use std::time::Instant;

use ruma::OwnedRoomId;
use tuwunel_core::{debug_info, implement, warn};
use tuwunel_database::keyval::KeyBuf;

use super::{
	Service,
	candidates::ParsedPurgeJob,
	expiry::adjust_batch_size,
};

/// Per-job runtime state held by the worker loop.
pub(crate) struct PurgeJobState {
	/// Current batch size (may grow/shrink with auto-adjust).
	pub(crate) current_batch_size: usize,
	/// When this job was last triggered.
	pub(crate) last_triggered: Instant,
	/// Parsed configuration for this job.
	pub(crate) config: ParsedPurgeJob,
	/// Handle to a currently running background task for this job, if any.
	/// Used to detect overlapping executions and skip re-spawning when the
	/// previous run has not yet completed. The task returns the updated
	/// batch_size so the worker loop can apply the auto-adjusted value on the
	/// next tick without a shared Mutex.
	pub(crate) running_handle: Option<tokio::task::JoinHandle<usize>>,
}

/// Executes one batch of a purge job.
///
/// Reads the cursor to determine the starting room, collects candidate rooms,
/// processes up to `current_batch_size` rooms, updates the cursor, optionally
/// triggers compaction, and updates `PurgeStats`.
#[implement(Service)]
pub(crate) async fn run_purge_job(&self, job_index: u8, state: &mut PurgeJobState) {
	let batch_start = Instant::now();
	let config = &self.services.config;

	// 1. Read cursor (last processed room_id from previous batch)
	let cursor_room_id: Option<OwnedRoomId> = self.read_cursor(job_index).await;

	// 2. Collect all candidate rooms sorted by estimated PDU count (hot rooms first)
	let mut candidate_rooms = self.collect_candidate_rooms(&state.config).await;
	// Note: collect_candidate_rooms already sorts descending by estimated count

	// 3. Determine start position from cursor
	let start_idx = cursor_room_id
		.as_ref()
		.and_then(|cursor| candidate_rooms.iter().position(|(id, _)| id == cursor))
		.map(|pos| pos + 1)
		.unwrap_or(0);

	let batch: Vec<_> = candidate_rooms
		.drain(start_idx..)
		.take(state.current_batch_size)
		.collect();

	let is_last_batch = batch.len() < state.current_batch_size;

	// 4. Process each room
	let mut total_deleted: u64 = 0;
	let mut total_skipped: u64 = 0;
	let mut first_deleted_key: Option<KeyBuf> = None;
	let mut last_deleted_key: Option<KeyBuf> = None;
	let mut slowest: Vec<(OwnedRoomId, u64)> = Vec::with_capacity(3);

	for (room_id, _) in &batch {
		// Respect shutdown signal
		if self.services.server.is_stopping() {
			break;
		}

		let room_start = Instant::now();
		let (deleted, skipped, first_key, last_key) =
			self.purge_room(room_id, &state.config).await;

		total_deleted = total_deleted.saturating_add(deleted);
		total_skipped = total_skipped.saturating_add(skipped);

		if let Some(k) = first_key {
			first_deleted_key.get_or_insert(k);
		}
		if let Some(k) = last_key {
			last_deleted_key = Some(k);
		}

		let elapsed_ms = room_start.elapsed().as_millis() as u64;

		// Warn on slow rooms (only when PDUs were actually deleted)
		if elapsed_ms > config.retention_room_warn_ms && deleted > 0 {
			warn!(?room_id, elapsed_ms, deleted, "retention: slow room purge");
		}

		// Track slowest 3 rooms
		slowest.push((room_id.clone(), elapsed_ms));
		slowest.sort_unstable_by(|a, b| b.1.cmp(&a.1));
		slowest.truncate(3);
	}

	// 5. Write or clear cursor
	if is_last_batch {
		self.clear_cursor(job_index);
	} else if let Some((last_room, _)) = batch.last() {
		self.write_cursor(job_index, last_room);
	}

	// 6. Trigger compaction if threshold exceeded
	let compact_triggered = total_deleted > config.retention_compact_threshold;
	let compact_success = if compact_triggered {
		self.try_trigger_compaction(first_deleted_key, last_deleted_key).await
	} else {
		false
	};

	// 7. Update PurgeStats
	let batch_ms = batch_start.elapsed().as_millis() as u64;
	self.update_stats(
		total_deleted,
		total_skipped,
		batch.len() as u64,
		batch_ms,
		compact_triggered,
		compact_success,
		&slowest,
	);

	// 8. Optionally auto-adjust batch size
	if config.retention_purge_batch_size_auto {
		state.current_batch_size =
			adjust_batch_size(state.current_batch_size, batch_ms, state.config.interval);
	}

	debug_info!(
		total_deleted,
		total_skipped,
		rooms = batch.len(),
		"retention purge job completed"
	);
}
