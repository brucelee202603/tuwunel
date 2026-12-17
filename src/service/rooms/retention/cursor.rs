//! Persistent purge-job progress cursors.
//!
//! Each purge job stores its last-processed room_id in the
//! `retention_purge_cursor` column family so a subsequent run can
//! resume from where it left off rather than starting over.

use ruma::{OwnedRoomId, RoomId};
use tuwunel_core::implement;

use super::Service;

/// Returns the cursor (last processed room_id) for the given job index,
/// or `None` when no cursor exists (job starts from the beginning).
#[implement(Service)]
pub(crate) async fn read_cursor(&self, job_index: u8) -> Option<OwnedRoomId> {
	let key = [job_index];
	self.retention_purge_cursor
		.get(&key)
		.await
		.ok()
		.and_then(|bytes| {
			std::str::from_utf8(&bytes)
				.ok()
				.and_then(|s| s.try_into().ok())
		})
}

/// Writes the cursor for the given job index atomically.
///
/// The cursor records the last room_id processed in the current batch so
/// the next run can skip ahead to the following room.
#[implement(Service)]
pub(crate) fn write_cursor(&self, job_index: u8, room_id: &RoomId) {
	let key = [job_index];
	self.retention_purge_cursor
		.raw_put(key, room_id.as_bytes());
}

/// Deletes the cursor for the given job index.
///
/// Called when a batch processes all candidate rooms, signalling that the
/// next run should start from the beginning.
#[implement(Service)]
pub(crate) fn clear_cursor(&self, job_index: u8) {
	let key = [job_index];
	self.retention_purge_cursor.remove(&key);
}
