//! Computes the effective retention policy for a room by combining room-level
//! `m.room.retention` state, server defaults, and allowed-lifetime bounds.

use std::time::Duration;

use ruma::{RoomId, events::StateEventType};
use serde_json::Value;
use tuwunel_core::{Event, implement, utils::time::parse_duration};

use super::{RetentionPolicy, Service, clamp_lifetime};

/// Returns the effective retention policy for `room_id`, or `None` when
/// retention is disabled or no policy applies (unlimited retention).
///
/// Priority: room `m.room.retention` → server default → None
/// The resolved `max_lifetime` is then clamped to
/// `[allowed_lifetime_min, allowed_lifetime_max]`.
///
/// Results are cached in an LRU cache keyed by room_id.
#[implement(Service)]
pub async fn get_effective_retention_policy(&self, room_id: &RoomId) -> Option<RetentionPolicy> {
	// Fast path: retention is globally disabled
	if !self.services.config.retention_enabled {
		return None;
	}

	// Check LRU cache first
	{
		let mut cache = self.policy_cache.lock().expect("policy_cache poisoned");
		if let Some(cached) = cache.get_mut(room_id) {
			return *cached;
		}
	}

	// Read room-level m.room.retention state event (once, to get both fields)
	let room_policy = self.read_room_retention_event(room_id).await;

	let config = &self.services.config;

	// Resolve max_lifetime: room → server default → None
	let max_lifetime: Option<Duration> = room_policy
		.as_ref()
		.and_then(|p| p.max_lifetime_ms)
		.and_then(|ms| if ms > 0 { Some(Duration::from_millis(ms)) } else { None })
		.or_else(|| parse_config_duration(config.retention_default_max_lifetime.as_deref()));

	// Resolve min_lifetime: room → server default → None
	let min_lifetime: Option<Duration> = room_policy
		.as_ref()
		.and_then(|p| p.min_lifetime_ms)
		.and_then(|ms| if ms > 0 { Some(Duration::from_millis(ms)) } else { None })
		.or_else(|| parse_config_duration(config.retention_default_min_lifetime.as_deref()));

	// Apply allowed_lifetime clamp to max_lifetime
	let max_lifetime = max_lifetime.map(|ml| {
		let lower = parse_config_duration(config.retention_allowed_lifetime_min.as_deref());
		let upper = parse_config_duration(config.retention_allowed_lifetime_max.as_deref());
		clamp_lifetime(ml, lower, upper)
	});

	// Build result: None means no restriction (unlimited retention)
	let result = max_lifetime.map(|max_lifetime| {
		// Clamp min_lifetime to max_lifetime when the room policy is inconsistent
		// (min > max). Such a policy would prevent all purges, so we cap min at max
		// and log a warning so operators can investigate the offending room event.
		let min_lifetime = min_lifetime.map(|min| {
			if min > max_lifetime {
				tuwunel_core::warn!(
					room_id = %room_id,
					min_lifetime_ms = min.as_millis(),
					max_lifetime_ms = max_lifetime.as_millis(),
					"m.room.retention has min_lifetime > max_lifetime; clamping \
					 min_lifetime to max_lifetime to prevent policy bypass"
				);
				max_lifetime
			} else {
				min
			}
		});
		RetentionPolicy {
			max_lifetime: Some(max_lifetime),
			min_lifetime,
		}
	});

	// Store in cache
	{
		let mut cache = self.policy_cache.lock().expect("policy_cache poisoned");
		cache.insert(room_id.to_owned(), result);
	}

	result
}

/// Reads the `m.room.retention` state event content for a room, if present.
///
/// Returns `None` when the event is absent or malformed.
/// Field values of 0 are left for the caller to handle (filtered in
/// `get_effective_retention_policy`).
#[implement(Service)]
async fn read_room_retention_event(&self, room_id: &RoomId) -> Option<RawRetentionContent> {
	let event = self
		.services
		.state_accessor
		.room_state_get(room_id, &StateEventType::from("m.room.retention"), "")
		.await
		.ok()?;

	let content: Value = event.get_content().ok()?;

	Some(RawRetentionContent {
		max_lifetime_ms: content
			.get("max_lifetime")
			.and_then(Value::as_u64),
		min_lifetime_ms: content
			.get("min_lifetime")
			.and_then(Value::as_u64),
	})
}

/// Invalidates the cached retention policy for a room.
///
/// Should be called after a room's `m.room.retention` state event is updated.
#[implement(Service)]
pub fn invalidate_policy_cache(&self, room_id: &RoomId) {
	let mut cache = self.policy_cache.lock().expect("policy_cache poisoned");
	cache.remove(room_id);
}

/// Raw `m.room.retention` event content before validity filtering.
struct RawRetentionContent {
	/// `max_lifetime` field value in milliseconds (may be 0, meaning invalid).
	max_lifetime_ms: Option<u64>,
	/// `min_lifetime` field value in milliseconds (may be 0, meaning invalid).
	min_lifetime_ms: Option<u64>,
}

/// Parses a cyborgtime duration string from a config option.
///
/// Returns `None` for absent values or parse failures (already validated
/// at startup by `check_retention`, so failures here are unexpected).
pub(super) fn parse_config_duration(s: Option<&str>) -> Option<Duration> {
	s.and_then(|v| parse_duration(v).ok())
}
