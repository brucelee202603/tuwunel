//! Single-room PDU purge for the retention background worker.
//!
//! Mirrors the deletion logic in `rooms::timeline::purge` but driven by the
//! effective retention policy rather than a caller-supplied boundary count, and
//! integrated with the search, relation, and redaction-retention indexes.

use tuwunel_core::{
	Event, debug, implement,
	matrix::pdu::{PduCount, PduEvent, PduId, RawPduId},
	smallvec::SmallVec,
};
use tuwunel_database::KeyBuf;
use ruma::{OwnedEventId, OwnedRoomId, RoomId, events::TimelineEventType};
use serde::Deserialize;

use super::{Service, candidates::ParsedPurgeJob, is_pdu_expired, now_millis};
use crate::rooms::timeline::bias_count;

/// Temporary struct for extracting the body of a room message.
#[derive(Deserialize)]
struct ExtractBody {
	body: Option<String>,
}

/// Purge expired non-state PDUs from a single room.
///
/// Applies the room's effective retention policy. State events are always
/// preserved, and the highest-count non-state PDU is protected as the forward
/// extremity. PDUs newer than `min_lifetime` are skipped without deletion.
///
/// Returns `(deleted, skipped, first_key, last_key)`:
/// - `deleted`: number of PDUs physically removed
/// - `skipped`: PDUs protected by `min_lifetime`
/// - `first_key`/`last_key`: raw key range of deleted PDUs (compaction hints)
#[implement(Service)]
pub(crate) async fn purge_room(
	&self,
	room_id: &RoomId,
	_job_config: &ParsedPurgeJob,
) -> (u64, u64, Option<KeyBuf>, Option<KeyBuf>) {
	use futures::TryStreamExt;
	use tuwunel_core::utils::ReadyExt;

	// 0. Non-blocking mutex_insert check: skip room if an insertion is in progress.
	//    Prevents purging from racing with concurrent event writes.
	let owned_room_id: OwnedRoomId = room_id.to_owned();
	let _insert_guard = match self.services.timeline.mutex_insert.try_try_lock(&owned_room_id) {
		Ok(guard) => guard,
		Err(_) => {
			debug!(?room_id, "retention: skipping room: event insertion in progress");
			return (0, 0, None, None);
		},
	};

	// 1. Get effective policy; skip room if none or no max_lifetime
	let policy = match self.get_effective_retention_policy(room_id).await {
		Some(p) => p,
		None => return (0, 0, None, None),
	};
	let max_lifetime_ms = match policy.max_lifetime {
		Some(d) => d.as_millis() as u64,
		None => return (0, 0, None, None),
	};

	let current_time_ms = now_millis();

	// min_lifetime: PDUs newer than this timestamp are protected
	let min_cutoff_ts: Option<u64> = policy.min_lifetime.map(|ml| {
		current_time_ms.saturating_sub(ml.as_millis() as u64)
	});

	// 2. Get shortroomid; bail if unknown room
	let shortroomid = match self.services.short.get_shortroomid(room_id).await {
		Ok(id) => id,
		Err(_) => return (0, 0, None, None),
	};

	// 3. Find the latest non-state PDU using a REVERSE scan — O(1) in the common
	//    case instead of a full O(n) forward scan.
	let end: RawPduId = PduId {
		shortroomid,
		count: PduCount::max(),
	}
	.into();
	let prefix_bytes = {
		let start_for_prefix: RawPduId = PduId {
			shortroomid,
			count: PduCount::min(),
		}
		.into();
		start_for_prefix.shortroomid()
	};

	let mut latest_non_state_raw: Option<RawPduId> = None;
	{
		let stream = self
			.pduid_pdu
			.rev_raw_stream_from(&end)
			.ready_take_while(move |kv| {
				let Ok((key, _)) = *kv else { return false; };
				key.starts_with(&prefix_bytes)
			});

		futures::pin_mut!(stream);
		while let Some((key, value)) = stream.try_next().await.ok().flatten() {
			if let Ok(pdu) = serde_json::from_slice::<PduEvent>(value) {
				if pdu.state_key.is_none() {
					latest_non_state_raw = Some(RawPduId::from(key));
					break; // Found the latest — stop immediately
				}
			}
		}
	}

	// 4. Single forward scan: collect PDUs to delete
	let start: RawPduId = PduId {
		shortroomid,
		count: PduCount::min(),
	}
	.into();
	let prefix = start.shortroomid();

	let mut to_delete: SmallVec<[(RawPduId, PduEvent); 64]> = SmallVec::new();
	let mut skipped: u64 = 0;

	{
		let stream = self
			.pduid_pdu
			.raw_stream_from(&start)
			.ready_take_while(move |kv| {
				let Ok((key, _)) = *kv else { return false; };
				key.starts_with(&prefix)
			});

		futures::pin_mut!(stream);
		while let Some((key, value)) = stream.try_next().await.ok().flatten() {
			if let Ok(pdu) = serde_json::from_slice::<PduEvent>(value) {
				// State events are always preserved
				if pdu.state_key.is_some() {
					continue;
				}

				let raw_id = RawPduId::from(key);

				// Protect the latest non-state event (forward extremity)
				if latest_non_state_raw.as_ref() == Some(&raw_id) {
					continue;
				}

				let ts: u64 = pdu.origin_server_ts.into();

				// min_lifetime protection: skip PDUs newer than the min cutoff
				if let Some(min_cutoff) = min_cutoff_ts {
					if ts >= min_cutoff {
						skipped = skipped.saturating_add(1);
						continue;
					}
				}

				// Expiry check: PDU must be strictly older than the cutoff
				if is_pdu_expired(ts, current_time_ms, max_lifetime_ms) {
					to_delete.push((raw_id, pdu));
				}
			}
		}
	}

	if to_delete.is_empty() {
		return (0, skipped, None, None);
	}

	let first_key: Option<KeyBuf> =
		to_delete.first().map(|(id, _)| id.as_bytes().to_vec().into());
	let last_key: Option<KeyBuf> =
		to_delete.last().map(|(id, _)| id.as_bytes().to_vec().into());

	// 5. Batch delete: all primary index deletions in a SINGLE transaction.
	//    This avoids per-PDU WAL flushes and drastically reduces I/O overhead
	//    when purging large numbers of events.
	{
		let mut txn = self.db.txn();
		for (raw_pdu_id, pdu) in &to_delete {
			let ts: u64 = pdu.origin_server_ts.into();
			let owned_event_id: OwnedEventId = pdu.event_id.clone();

			txn.del_raw(&self.pduid_pdu, raw_pdu_id.as_bytes());
			txn.del_raw(&self.eventid_pduid, &owned_event_id);
			txn.del_raw(&self.eventid_outlierpdu, &owned_event_id);
			txn.del(
				&self.roomid_tscount_pducount,
				(room_id, ts, bias_count(raw_pdu_id.count())),
			);
		}
		txn.execute(); // Single WAL flush for all deletions
	}

	// 6. Auxiliary index cleanup (outside transaction — best-effort)
	for (raw_pdu_id, pdu) in &to_delete {
		let owned_event_id: OwnedEventId = pdu.event_id.clone();
		let count = raw_pdu_id.pdu_count();

		// Search index cleanup (room messages only)
		if pdu.kind == TimelineEventType::RoomMessage
			&& let Ok(ExtractBody { body: Some(ref body) }) = pdu.get_content()
		{
			self.services
				.search
				.deindex_pdu(shortroomid, raw_pdu_id, body);
		}

		// Relation metadata cleanup
		self.services
			.pdu_metadata
			.purge_event_relations(shortroomid, count, room_id, &owned_event_id)
			.await;

		// Redaction original cleanup
		self.services.retention.purge_original(&owned_event_id);
	}

	(to_delete.len() as u64, skipped, first_key, last_key)
}

/// Purges non-state PDUs older than `cutoff_ts_ms` from a single room.
///
/// Used by the admin `purge-history` command. Unlike `purge_room`, the
/// cutoff comes from the caller rather than from the room's retention policy.
///
/// State events are always preserved. The highest-count non-state PDU is
/// protected (forward extremity). Returns `(deleted, protected)`.
#[implement(Service)]
pub async fn purge_room_before(
	&self,
	room_id: &RoomId,
	cutoff_ts_ms: u64,
) -> tuwunel_core::Result<(u64, u64)> {
	use futures::TryStreamExt;
	use tuwunel_core::utils::ReadyExt;
	use ruma::events::TimelineEventType;

	let shortroomid = match self.services.short.get_shortroomid(room_id).await {
		Ok(id) => id,
		Err(_) => return Ok((0, 0)),
	};

	// Reverse scan to find the latest non-state PDU in O(1)
	let end: RawPduId = PduId {
		shortroomid,
		count: PduCount::max(),
	}
	.into();
	let prefix_bytes = {
		let start_for_prefix: RawPduId = PduId {
			shortroomid,
			count: PduCount::min(),
		}
		.into();
		start_for_prefix.shortroomid()
	};

	let mut latest_non_state_raw: Option<RawPduId> = None;
	{
		let stream = self
			.pduid_pdu
			.rev_raw_stream_from(&end)
			.ready_take_while(move |kv| {
				let Ok((key, _)) = *kv else { return false; };
				key.starts_with(&prefix_bytes)
			});
		futures::pin_mut!(stream);
		while let Some((key, value)) = stream.try_next().await.ok().flatten() {
			if let Ok(pdu) = serde_json::from_slice::<PduEvent>(value) {
				if pdu.state_key.is_none() {
					latest_non_state_raw = Some(RawPduId::from(key));
					break;
				}
			}
		}
	}

	// Forward scan: collect PDUs older than cutoff_ts_ms
	let start: RawPduId = PduId {
		shortroomid,
		count: PduCount::min(),
	}
	.into();
	let prefix = start.shortroomid();

	let mut to_delete: SmallVec<[(RawPduId, PduEvent); 64]> = SmallVec::new();
	let mut protected: u64 = 0;

	{
		let stream = self
			.pduid_pdu
			.raw_stream_from(&start)
			.ready_take_while(move |kv| {
				let Ok((key, _)) = *kv else { return false; };
				key.starts_with(&prefix)
			});
		futures::pin_mut!(stream);
		while let Some((key, value)) = stream.try_next().await.ok().flatten() {
			if let Ok(pdu) = serde_json::from_slice::<PduEvent>(value) {
				if pdu.state_key.is_some() {
					continue;
				}

				let raw_id = RawPduId::from(key);

				if latest_non_state_raw.as_ref() == Some(&raw_id) {
					protected = 1;
					continue;
				}

				let ts: u64 = pdu.origin_server_ts.into();
				if ts < cutoff_ts_ms {
					to_delete.push((raw_id, pdu));
				}
			}
		}
	}

	if to_delete.is_empty() {
		return Ok((0, protected));
	}

	// Batch transaction for all primary index deletions
	{
		let mut txn = self.db.txn();
		for (raw_pdu_id, pdu) in &to_delete {
			let ts: u64 = pdu.origin_server_ts.into();
			let owned_event_id: OwnedEventId = pdu.event_id.clone();

			txn.del_raw(&self.pduid_pdu, raw_pdu_id.as_bytes());
			txn.del_raw(&self.eventid_pduid, &owned_event_id);
			txn.del_raw(&self.eventid_outlierpdu, &owned_event_id);
			txn.del(
				&self.roomid_tscount_pducount,
				(room_id, ts, bias_count(raw_pdu_id.count())),
			);
		}
		txn.execute();
	}

	// Auxiliary cleanup outside transaction
	for (raw_pdu_id, pdu) in &to_delete {
		let owned_event_id: OwnedEventId = pdu.event_id.clone();
		let count = raw_pdu_id.pdu_count();

		if pdu.kind == TimelineEventType::RoomMessage
			&& let Ok(ExtractBody { body: Some(ref body) }) = pdu.get_content()
		{
			self.services
				.search
				.deindex_pdu(shortroomid, raw_pdu_id, body);
		}

		self.services
			.pdu_metadata
			.purge_event_relations(shortroomid, count, room_id, &owned_event_id)
			.await;

		self.services.retention.purge_original(&owned_event_id);
	}

	Ok((to_delete.len() as u64, protected))
}
