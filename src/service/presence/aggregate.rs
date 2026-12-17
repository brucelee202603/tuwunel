//! Presence aggregation across devices.
//!
//! This module keeps per-device presence snapshots and computes a single
//! user-level presence view. Aggregation applies idle/offline thresholds,
//! favors higher-ranked states, and prunes stale devices to cap memory.

use std::collections::HashMap;

use ruma::{OwnedDeviceId, OwnedUserId, UInt, UserId, presence::PresenceState};
use tokio::sync::RwLock;
use tuwunel_core::debug;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum DeviceKey {
	Device(OwnedDeviceId),
	Remote,
	UnknownLocal,
}

/// Kinds of updates to the per-device `status_msg`.
///
/// `Unchanged` preserves what the device already has.
/// `Set` writes through, including `None` and `Some("")` to clear it.
#[derive(Debug, Clone)]
pub(crate) enum StatusMsg {
	Set(Option<String>),
	Unchanged,
}

/// How an incoming device presence update should interact with existing device state.
#[derive(Debug, Clone, Copy)]
pub(crate) enum UpdateMode {
	/// Explicit status update (`PUT /presence/.../status` or federation).
	Explicit,
	/// Passive activity or `/sync` ping. Preserves an unexpired `Busy` state when
	/// pinged as `Online`, and preserves existing `last_active_ts` when pinged as
	/// `Unavailable` or `Offline`.
	Ping {
		idle_timeout_ms: u64,
		offline_timeout_ms: u64,
	},
}

#[derive(Debug, Clone)]
struct DevicePresence {
	state: PresenceState,
	currently_active: bool,
	last_active_ts: u64,
	last_update_ts: u64,
	status_msg: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct AggregatedPresence {
	pub(crate) state: PresenceState,
	pub(crate) currently_active: bool,
	pub(crate) last_active_ts: u64,
	pub(crate) max_last_update_ts: u64,
	pub(crate) status_msg: Option<String>,
	pub(crate) device_count: usize,
}

#[derive(Debug, Default)]
pub(crate) struct PresenceAggregator {
	inner: RwLock<HashMap<OwnedUserId, HashMap<DeviceKey, DevicePresence>>>,
}

impl PresenceAggregator {
	/// Create a new, empty aggregator.
	pub(crate) fn new() -> Self { Self::default() }

	/// Clear all tracked device state.
	pub(crate) async fn clear(&self) { self.inner.write().await.clear(); }

	/// Update presence state for a single device.
	#[expect(clippy::too_many_arguments)]
	pub(crate) async fn update(
		&self,
		user_id: &UserId,
		device_key: DeviceKey,
		state: &PresenceState,
		currently_active: Option<bool>,
		last_active_ago: Option<UInt>,
		status_msg: StatusMsg,
		mode: UpdateMode,
		now_ms: u64,
	) {
		let mut guard = self.inner.write().await;
		let devices = guard.entry(user_id.to_owned()).or_default();

		let last_active_ts = match last_active_ago {
			| None => now_ms,
			| Some(ago) => now_ms.saturating_sub(ago.into()),
		};

		let initial_status = match &status_msg {
			| StatusMsg::Set(msg) => msg.clone(),
			| StatusMsg::Unchanged => None,
		};

		match devices.get_mut(&device_key) {
			| Some(entry) => {
				let mut next_state = state.clone();
				let mut next_active = currently_active.unwrap_or(false);
				let mut next_last_active_ts = last_active_ts;

				if let UpdateMode::Ping { idle_timeout_ms, offline_timeout_ms } = mode {
					if *state == PresenceState::Online
						&& entry.state == PresenceState::Busy
						&& now_ms.saturating_sub(entry.last_active_ts) < idle_timeout_ms
						&& now_ms.saturating_sub(entry.last_update_ts) < offline_timeout_ms
					{
						next_state = PresenceState::Busy;
						next_active = entry.currently_active;
					} else if matches!(
						state,
						PresenceState::Unavailable | PresenceState::Offline
					) {
						// Polling sync with set_presence=unavailable|offline must not
						// reset last_active_ts to now and delay offline expiration.
						next_last_active_ts = entry.last_active_ts;
					}
				}

				entry.state = next_state;
				entry.currently_active = next_active;
				entry.last_active_ts = next_last_active_ts;
				entry.last_update_ts = now_ms;
				if let StatusMsg::Set(msg) = status_msg {
					entry.status_msg = msg;
				}
			},
			| None => {
				devices.insert(device_key, DevicePresence {
					state: state.clone(),
					currently_active: currently_active.unwrap_or(false),
					last_active_ts,
					last_update_ts: now_ms,
					status_msg: initial_status,
				});
			},
		}
	}

	/// Aggregate per-device state into a single presence snapshot.
	///
	/// Prunes devices that have not updated within the offline timeout to keep
	/// the map bounded.
	pub(crate) async fn aggregate(
		&self,
		user_id: &UserId,
		now_ms: u64,
		idle_timeout_ms: u64,
		offline_timeout_ms: u64,
	) -> AggregatedPresence {
		let mut guard = self.inner.write().await;
		let Some(devices) = guard.get_mut(user_id) else {
			return AggregatedPresence {
				state: PresenceState::Offline,
				currently_active: false,
				last_active_ts: now_ms,
				max_last_update_ts: 0,
				status_msg: None,
				device_count: 0,
			};
		};

		let mut best_state = PresenceState::Offline;
		let mut best_rank = state_rank(&best_state);
		let mut any_currently_active = false;
		let mut active_last_active_ts = 0_u64;
		let mut fallback_last_active_ts = 0_u64;
		let mut max_last_update_ts = 0_u64;
		let mut latest_status: Option<(u64, String)> = None;

		devices.retain(|_, device| {
			let last_update_age = now_ms.saturating_sub(device.last_update_ts);

			// Drop devices that haven't updated in a long time to keep the map small,
			// before letting their stale state/status leak into the aggregate.
			if last_update_age >= offline_timeout_ms {
				return false;
			}

			let last_active_age = now_ms.saturating_sub(device.last_active_ts);
			let effective_state = effective_device_state(
				&device.state,
				last_active_age,
				idle_timeout_ms,
				offline_timeout_ms,
			);

			let rank = state_rank(&effective_state);
			if rank > best_rank {
				best_rank = rank;
				best_state = effective_state.clone();
			}

			if (effective_state == PresenceState::Online
				|| effective_state == PresenceState::Busy)
				&& device.currently_active
				&& last_active_age < idle_timeout_ms
			{
				any_currently_active = true;
			}

			if let Some(msg) = device
				.status_msg
				.as_ref()
				.filter(|msg| !msg.is_empty())
			{
				match latest_status {
					| None => {
						latest_status = Some((device.last_update_ts, msg.clone()));
					},
					| Some((ts, _)) if device.last_update_ts > ts => {
						latest_status = Some((device.last_update_ts, msg.clone()));
					},
					| _ => {},
				}
			}

			if effective_state != PresenceState::Offline
				&& device.last_active_ts > active_last_active_ts
			{
				active_last_active_ts = device.last_active_ts;
			}

			if device.last_active_ts > fallback_last_active_ts {
				fallback_last_active_ts = device.last_active_ts;
			}

			if device.last_update_ts > max_last_update_ts {
				max_last_update_ts = device.last_update_ts;
			}

			true
		});

		let device_count = devices.len();
		let status_msg = latest_status.map(|(_, msg)| msg);

		if device_count == 0 {
			guard.remove(user_id);
			return AggregatedPresence {
				state: PresenceState::Offline,
				currently_active: false,
				last_active_ts: now_ms,
				max_last_update_ts: 0,
				status_msg: None,
				device_count: 0,
			};
		}

		let last_active_ts = if active_last_active_ts != 0 {
			active_last_active_ts
		} else if fallback_last_active_ts != 0 {
			fallback_last_active_ts
		} else {
			now_ms
		};

		debug!(
			?user_id,
			device_count,
			state = ?best_state,
			currently_active = any_currently_active,
			last_active_ts,
			status_msg = status_msg.as_deref(),
			"Aggregated presence"
		);

		AggregatedPresence {
			state: best_state,
			currently_active: any_currently_active,
			last_active_ts,
			max_last_update_ts,
			status_msg,
			device_count,
		}
	}
}

fn effective_device_state(
	state: &PresenceState,
	last_active_age: u64,
	idle_timeout_ms: u64,
	offline_timeout_ms: u64,
) -> PresenceState {
	match state {
		| PresenceState::Busy | PresenceState::Online =>
			if last_active_age >= offline_timeout_ms {
				PresenceState::Offline
			} else if last_active_age >= idle_timeout_ms {
				PresenceState::Unavailable
			} else {
				state.clone()
			},
		| PresenceState::Unavailable =>
			if last_active_age >= offline_timeout_ms {
				PresenceState::Offline
			} else {
				PresenceState::Unavailable
			},
		| PresenceState::Offline => PresenceState::Offline,
		| _ => state.clone(),
	}
}

fn state_rank(state: &PresenceState) -> u8 {
	match state {
		| PresenceState::Busy => 3,
		| PresenceState::Online => 2,
		| PresenceState::Unavailable => 1,
		| _ => 0,
	}
}

#[cfg(test)]
mod tests {
	use ruma::{device_id, uint, user_id};

	use super::*;

	#[tokio::test]
	async fn aggregates_rank_and_status_msg() {
		let aggregator = PresenceAggregator::new();
		let user = user_id!("@alice:example.com");
		let now = 1_000_u64;

		aggregator
			.update(
				user,
				DeviceKey::Device(device_id!("DEVICE_A").to_owned()),
				&PresenceState::Unavailable,
				Some(false),
				Some(uint!(50)),
				StatusMsg::Set(Some("away".into())),
				UpdateMode::Explicit,
				now,
			)
			.await;

		aggregator
			.update(
				user,
				DeviceKey::Device(device_id!("DEVICE_B").to_owned()),
				&PresenceState::Online,
				Some(true),
				Some(uint!(10)),
				StatusMsg::Set(Some("online".into())),
				UpdateMode::Explicit,
				now + 10,
			)
			.await;

		let aggregated = aggregator
			.aggregate(user, now + 10, 100, 300)
			.await;

		assert_eq!(aggregated.state, PresenceState::Online);
		assert!(aggregated.currently_active);
		assert_eq!(aggregated.status_msg.as_deref(), Some("online"));
		assert_eq!(aggregated.device_count, 2);
	}

	#[tokio::test]
	async fn degrades_online_to_unavailable_after_idle() {
		let aggregator = PresenceAggregator::new();
		let user = user_id!("@bob:example.com");
		let now = 10_000_u64;

		aggregator
			.update(
				user,
				DeviceKey::Device(device_id!("DEVICE_IDLE").to_owned()),
				&PresenceState::Online,
				Some(true),
				Some(uint!(500)),
				StatusMsg::Unchanged,
				UpdateMode::Explicit,
				now,
			)
			.await;

		let aggregated = aggregator
			.aggregate(user, now + 500, 100, 1_000)
			.await;

		assert_eq!(aggregated.state, PresenceState::Unavailable);
	}

	#[tokio::test]
	async fn explicit_set_clears_status_msg() {
		let aggregator = PresenceAggregator::new();
		let user = user_id!("@alice:example.com");
		let device = DeviceKey::Device(device_id!("DEVICE_A").to_owned());
		let now = 1_000_u64;

		aggregator
			.update(
				user,
				device.clone(),
				&PresenceState::Online,
				Some(true),
				Some(uint!(0)),
				StatusMsg::Set(Some("busy".to_owned())),
				UpdateMode::Explicit,
				now,
			)
			.await;

		let aggregated = aggregator.aggregate(user, now, 100, 300).await;
		assert_eq!(aggregated.status_msg.as_deref(), Some("busy"));

		aggregator
			.update(
				user,
				device.clone(),
				&PresenceState::Online,
				Some(true),
				Some(uint!(0)),
				StatusMsg::Set(Some(String::new())),
				UpdateMode::Explicit,
				now + 1,
			)
			.await;

		let aggregated = aggregator
			.aggregate(user, now + 1, 100, 300)
			.await;

		assert!(aggregated.status_msg.is_none());

		aggregator
			.update(
				user,
				device.clone(),
				&PresenceState::Online,
				Some(true),
				Some(uint!(0)),
				StatusMsg::Set(Some("back".to_owned())),
				UpdateMode::Explicit,
				now + 2,
			)
			.await;

		aggregator
			.update(
				user,
				device,
				&PresenceState::Online,
				Some(true),
				Some(uint!(0)),
				StatusMsg::Set(None),
				UpdateMode::Explicit,
				now + 3,
			)
			.await;

		let aggregated = aggregator
			.aggregate(user, now + 3, 100, 300)
			.await;

		assert!(aggregated.status_msg.is_none());
	}

	#[tokio::test]
	async fn unchanged_preserves_status_msg() {
		let aggregator = PresenceAggregator::new();
		let user = user_id!("@alice:example.com");
		let device = DeviceKey::Device(device_id!("DEVICE_A").to_owned());
		let now = 1_000_u64;

		aggregator
			.update(
				user,
				device.clone(),
				&PresenceState::Online,
				Some(true),
				Some(uint!(0)),
				StatusMsg::Set(Some("away".to_owned())),
				UpdateMode::Explicit,
				now,
			)
			.await;

		aggregator
			.update(
				user,
				device,
				&PresenceState::Online,
				Some(true),
				Some(uint!(0)),
				StatusMsg::Unchanged,
				UpdateMode::Explicit,
				now + 1,
			)
			.await;

		let aggregated = aggregator
			.aggregate(user, now + 1, 100, 300)
			.await;

		assert_eq!(aggregated.status_msg.as_deref(), Some("away"));
	}

	#[tokio::test]
	async fn drops_stale_devices_on_aggregate() {
		let aggregator = PresenceAggregator::new();
		let user = user_id!("@carol:example.com");

		aggregator
			.update(
				user,
				DeviceKey::Device(device_id!("DEVICE_STALE").to_owned()),
				&PresenceState::Online,
				Some(true),
				Some(uint!(10)),
				StatusMsg::Unchanged,
				UpdateMode::Explicit,
				0,
			)
			.await;

		let aggregated = aggregator.aggregate(user, 1_000, 100, 100).await;

		assert_eq!(aggregated.device_count, 0);
		assert_eq!(aggregated.state, PresenceState::Offline);
	}

	#[tokio::test]
	async fn online_transitions_to_offline_after_offline_timeout() {
		let aggregator = PresenceAggregator::new();
		let user = user_id!("@dave:example.com");

		aggregator
			.update(
				user,
				DeviceKey::Device(device_id!("DEVICE_1").to_owned()),
				&PresenceState::Online,
				Some(true),
				Some(uint!(500)),
				StatusMsg::Unchanged,
				UpdateMode::Explicit,
				1_000,
			)
			.await;

		let aggregated = aggregator.aggregate(user, 1_100, 100, 500).await;
		assert_eq!(aggregated.state, PresenceState::Offline, "expected offline after offline timeout");
	}

	#[tokio::test]
	async fn stale_dropped_device_does_not_leak_status_msg() {
		let aggregator = PresenceAggregator::new();
		let user = user_id!("@erin:example.com");

		aggregator
			.update(
				user,
				DeviceKey::Device(device_id!("STALE").to_owned()),
				&PresenceState::Online,
				Some(true),
				Some(uint!(0)),
				StatusMsg::Set(Some("old status".to_owned())),
				UpdateMode::Explicit,
				100,
			)
			.await;

		aggregator
			.update(
				user,
				DeviceKey::Device(device_id!("FRESH").to_owned()),
				&PresenceState::Online,
				Some(true),
				Some(uint!(0)),
				StatusMsg::Unchanged,
				UpdateMode::Explicit,
				1_000,
			)
			.await;

		let aggregated = aggregator.aggregate(user, 1_000, 100, 500).await;
		assert_eq!(aggregated.device_count, 1, "stale device should be dropped");
		assert_eq!(aggregated.status_msg, None, "dropped stale device must not leak status_msg");
	}

	#[tokio::test]
	async fn ping_preserves_busy_and_unavailable_last_active_ts() {
		let aggregator = PresenceAggregator::new();
		let user = user_id!("@frank:example.com");
		let device = DeviceKey::Device(device_id!("DEV").to_owned());
		let mode = UpdateMode::Ping {
			idle_timeout_ms: 1_000,
			offline_timeout_ms: 5_000,
		};

		aggregator
			.update(
				user,
				device.clone(),
				&PresenceState::Busy,
				Some(false),
				None,
				StatusMsg::Set(Some("focus".to_owned())),
				UpdateMode::Explicit,
				1_000,
			)
			.await;

		aggregator
			.update(
				user,
				device.clone(),
				&PresenceState::Online,
				Some(true),
				Some(uint!(0)),
				StatusMsg::Unchanged,
				mode,
				1_500,
			)
			.await;

		let aggregated = aggregator.aggregate(user, 1_500, 1_000, 5_000).await;
		assert_eq!(aggregated.state, PresenceState::Busy, "ping should preserve unexpired busy state");
		assert_eq!(aggregated.status_msg.as_deref(), Some("focus"), "busy status_msg should be preserved");
		assert_eq!(aggregated.last_active_ts, 1_500, "ping should refresh last_active_ts");

		aggregator
			.update(
				user,
				device,
				&PresenceState::Unavailable,
				Some(false),
				Some(uint!(0)),
				StatusMsg::Unchanged,
				mode,
				2_000,
			)
			.await;

		let aggregated = aggregator.aggregate(user, 2_000, 1_000, 5_000).await;
		assert_eq!(aggregated.state, PresenceState::Unavailable, "explicit unavailable ping should switch state");
		assert_eq!(aggregated.last_active_ts, 1_500, "unavailable ping must not reset last_active_ts");
	}
}
