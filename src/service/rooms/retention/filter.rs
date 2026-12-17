//! Filters expired PDUs from client-facing timeline responses.
//!
//! Used by /sync, /messages, and /context to hide expired events before
//! they are physically purged by the background worker.

use ruma::RoomId;
use tuwunel_core::matrix::pdu::{PduCount, PduEvent};

use crate::Services;

use super::{is_pdu_expired, now_millis};

/// Filters expired PDUs from a list before returning them to a client.
///
/// Rules:
/// - State events are always retained.
/// - The highest-count non-state PDU is always retained (forward extremity
///   protection).
/// - Other non-state PDUs are removed when they precede the expiry cutoff.
///
/// Returns the original list unchanged when retention is disabled or the room
/// has no effective `max_lifetime`.
pub async fn retention_filter_pdus(
	services: &Services,
	room_id: &RoomId,
	pdus: Vec<(PduCount, PduEvent)>,
) -> Vec<(PduCount, PduEvent)> {
	if pdus.is_empty() {
		return pdus;
	}

	let Some(policy) = services
		.retention
		.get_effective_retention_policy(room_id)
		.await
	else {
		return pdus;
	};

	let Some(max_lifetime) = policy.max_lifetime else {
		return pdus;
	};

	let current_time_ms = now_millis();
	let max_lifetime_ms = max_lifetime.as_millis() as u64;

	// Find the highest-count non-state PDU for forward-extremity protection
	let latest_non_state_count = pdus
		.iter()
		.filter(|(_, pdu)| pdu.state_key.is_none())
		.map(|(count, _)| *count)
		.max();

	pdus.into_iter()
		.filter(|(count, pdu)| {
			// State events are always retained
			if pdu.state_key.is_some() {
				return true;
			}
			// Protect the latest non-state event
			if Some(*count) == latest_non_state_count {
				return true;
			}
			// Filter expired events
			let ts_ms: u64 = u64::from(pdu.origin_server_ts);
			!is_pdu_expired(ts_ms, current_time_ms, max_lifetime_ms)
		})
		.collect()
}
