//! Pure helper functions for message retention expiry decisions.
//!
//! All functions are stateless and operate only on their arguments,
//! making them straightforward to test with property-based tests.

use std::time::{Duration, UNIX_EPOCH};

use tuwunel_core::matrix::pdu::{PduCount, PduEvent};

use super::RetentionPolicy;

/// Returns true when the PDU's timestamp is strictly before the cutoff.
///
/// cutoff = current_time_ms - max_lifetime_ms (using saturating subtraction)
/// A PDU at exactly the cutoff is considered unexpired (returns false).
#[inline]
pub fn is_pdu_expired(origin_server_ts_ms: u64, current_time_ms: u64, max_lifetime_ms: u64) -> bool {
	current_time_ms.saturating_sub(max_lifetime_ms) > origin_server_ts_ms
}

/// Clamps `value` into the range `[lower, upper]`.
///
/// If `lower` is `None`, no lower bound is applied.
/// If `upper` is `None`, no upper bound is applied.
pub fn clamp_lifetime(
	value: Duration,
	lower: Option<Duration>,
	upper: Option<Duration>,
) -> Duration {
	let value = lower.map_or(value, |l| value.max(l));
	upper.map_or(value, |u| value.min(u))
}

/// Returns the current time in milliseconds since the Unix epoch.
pub fn now_millis() -> u64 {
	std::time::SystemTime::now()
		.duration_since(UNIX_EPOCH)
		.unwrap_or_default()
		.as_millis() as u64
}

/// Returns true when the PDU should be hidden from client responses.
///
/// State events are always retained regardless of age.
/// The highest-count non-state PDU is always retained (forward extremity
/// protection). Other non-state PDUs are filtered when their timestamp
/// precedes the cutoff.
pub fn should_filter_pdu(
	pdu: &PduEvent,
	pdu_count: PduCount,
	latest_non_state_count: Option<PduCount>,
	policy: &RetentionPolicy,
	current_time_ms: u64,
) -> bool {
	// State events are always retained
	if pdu.state_key.is_some() {
		return false;
	}
	// Protect the latest non-state event (forward extremity)
	if Some(pdu_count) == latest_non_state_count {
		return false;
	}
	// No max_lifetime means keep forever
	let Some(max_lifetime) = policy.max_lifetime else {
		return false;
	};
	let ts_ms: u64 = u64::from(pdu.origin_server_ts);
	is_pdu_expired(ts_ms, current_time_ms, max_lifetime.as_millis() as u64)
}

const BATCH_SIZE_MIN: usize = 50;
const BATCH_SIZE_MAX: usize = 2000;

/// Dynamically adjusts the batch size based on observed throughput.
///
/// If the last batch completed in under a quarter of the interval, increase
/// by 20 % (up to `BATCH_SIZE_MAX`).
/// If it took more than half the interval, decrease by 20 % (down to
/// `BATCH_SIZE_MIN`).
/// Otherwise leave the size unchanged.
pub fn adjust_batch_size(current: usize, batch_ms: u64, interval: Duration) -> usize {
	let interval_ms = interval.as_millis() as u64;
	if batch_ms < interval_ms / 4 {
		(current.saturating_mul(120) / 100).min(BATCH_SIZE_MAX)
	} else if batch_ms > interval_ms / 2 {
		(current.saturating_mul(80) / 100).max(BATCH_SIZE_MIN)
	} else {
		current
	}
}
