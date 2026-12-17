//! Enumerates rooms eligible for retention purging.
//!
//! A room is a candidate when it has an effective max_lifetime that falls
//! within the job's configured lifetime range.

use std::time::Duration;

use futures::StreamExt;
use ruma::OwnedRoomId;
use tuwunel_core::implement;

use super::Service;

/// Internal config describing one purge job's lifetime range filter.
pub(crate) struct ParsedPurgeJob {
	pub(crate) interval: Duration,
	pub(crate) shortest_max_lifetime: Option<Duration>,
	pub(crate) longest_max_lifetime: Option<Duration>,
}

/// Collects rooms eligible for the given purge job, together with an
/// estimated PDU count, sorted in **descending** order (hot rooms first).
///
/// A room is eligible when its effective `max_lifetime` is non-None and
/// falls within `[shortest_max_lifetime, longest_max_lifetime]`.
///
/// PDU count is estimated via a raw prefix key count on `pduid_pdu` using
/// the fixed 8-byte `shortroomid` prefix. This avoids per-PDU deserialization
/// that `last_timeline_count` previously performed with a reverse iterator.
#[implement(Service)]
pub(crate) async fn collect_candidate_rooms(
	&self,
	job: &ParsedPurgeJob,
) -> Vec<(OwnedRoomId, u64)> {
	let mut candidates: Vec<(OwnedRoomId, u64)> = self
		.services
		.metadata
		.iter_ids()
		.filter_map(async |room_id| {
			let room_id = room_id.to_owned();

			let policy = self
				.get_effective_retention_policy(&room_id)
				.await?;

			let max_lifetime = policy.max_lifetime?;

			// Check job range bounds
			if let Some(shortest) = job.shortest_max_lifetime {
				if max_lifetime < shortest {
					return None;
				}
			}
			if let Some(longest) = job.longest_max_lifetime {
				if max_lifetime > longest {
					return None;
				}
			}

			// Estimate PDU count using a lightweight raw prefix key count on
			// pduid_pdu. This avoids the per-PDU deserialization overhead of the
			// old last_timeline_count reverse-iterator approach.
			let estimated: u64 = self.estimate_room_pdu_count(&room_id).await;

			Some((room_id, estimated))
		})
		.collect()
		.await;

	// Sort by estimated PDU count descending (hot rooms first)
	candidates.sort_unstable_by(|a, b| b.1.cmp(&a.1));
	candidates
}

/// Estimates the number of PDUs in a room by counting entries in the
/// `roomid_tscount_pducount` secondary index using a room_id prefix scan.
///
/// This avoids looking up `shortroomid` and scanning `pduid_pdu` (which stores
/// large PDU JSON values). The secondary index holds small values (just the
/// PDU count), so the prefix scan is cheaper per key.
///
/// The prefix is encoded as `(room_id, Interfix)` → `room_id_bytes\xFF` so
/// that the scan is bounded to this room's entries and does not bleed into
/// keys whose room-id is a byte-prefix of this room's id.
///
/// Returns 0 if the prefix scan finds no entries.
#[implement(Service)]
async fn estimate_room_pdu_count(&self, room_id: &ruma::RoomId) -> u64 {
	use tuwunel_database::Interfix;

	// Key layout: (room_id, ts, count_key) → serialized as room_id_bytes\xFF + ts_bytes\xFF + count_bytes
	// Using (room_id, Interfix) as prefix gives room_id_bytes\xFF, which is an
	// exact bounded prefix for all entries of this room, and avoids the
	// depth-0 debug_assert that fires when serializing a bare &RoomId.
	self.roomid_tscount_pducount
		.count_prefix(&(room_id, Interfix))
		.await as u64
}
