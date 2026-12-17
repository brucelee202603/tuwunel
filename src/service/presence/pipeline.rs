//! Presence update pipeline.
//!
//! This module centralizes the write path for presence updates. It keeps the
//! aggregation and timer logic in one place so the public `Service` surface
//! remains small and the update flow is easy to review.

use std::time::Duration;

use futures::{StreamExt, TryFutureExt};
use ruma::{
	DeviceId, OwnedRoomId, OwnedServerName, OwnedUserId, UInt, UserId, presence::PresenceState,
};
use tokio::time::sleep;
use tuwunel_core::{
	Error, Result, debug,
	debug::INFO_SPAN_LEVEL,
	debug_warn, error,
	result::LogErr,
	smallvec::SmallVec,
	trace,
	utils::{self, IterStream, future::OptionFutureExt, option::OptionExt, stream::BroadbandExt},
};

use super::{
	Ping, Service, TimerFired,
	aggregate::{self, StatusMsg, UpdateMode},
};

type Servers = SmallVec<[OwnedServerName; 1]>;

impl Service {
	fn device_key(device_id: Option<&DeviceId>, is_remote: bool) -> aggregate::DeviceKey {
		if is_remote {
			return aggregate::DeviceKey::Remote;
		}

		match device_id {
			| Some(device_id) => aggregate::DeviceKey::Device(device_id.to_owned()),
			| None => aggregate::DeviceKey::UnknownLocal,
		}
	}

	pub(super) fn schedule_presence_timer_at(
		&self,
		user_id: &UserId,
		presence_state: &PresenceState,
		last_active_ts: u64,
		max_last_update_ts: Option<u64>,
		count: u64,
		now_ms: u64,
	) -> Result {
		if !(self.timeout_remote_users || self.services.globals.user_is_local(user_id))
			|| user_id == self.services.globals.server_user
		{
			return Ok(());
		}

		let ago = now_ms.saturating_sub(last_active_ts);
		let timeout_ms = match presence_state {
			| PresenceState::Online | PresenceState::Busy => {
				let next_threshold = self.idle_timeout.min(self.offline_timeout);
				Some(next_threshold.saturating_sub(ago))
			},
			| PresenceState::Unavailable => Some(self.offline_timeout.saturating_sub(ago)),
			| PresenceState::Offline => max_last_update_ts.map(|last_update_ts| {
				self.offline_timeout
					.saturating_sub(now_ms.saturating_sub(last_update_ts))
			}),
			| _ => Some(self.offline_timeout.saturating_sub(ago)),
		};

		let Some(timeout_ms) = timeout_ms else {
			return Ok(());
		};

		self.timer_channel
			.0
			.send((user_id.to_owned(), Duration::from_millis(timeout_ms), count))
			.map_err(|e| {
				error!("Failed to add presence timer: {}", e);
				Error::bad_database("Failed to add presence timer")
			})
	}

	fn refresh_skip_decision(
		refresh_window_ms: Option<u64>,
		last_active_ts: Option<u64>,
		now_ms: u64,
		last_count: Option<u64>,
	) -> Option<(u64, u64)> {
		let (Some(refresh_ms), Some(last_active_ts), Some(count)) =
			(refresh_window_ms, last_active_ts, last_count)
		else {
			return None;
		};

		let last_last_active_ago = now_ms.saturating_sub(last_active_ts);

		(last_last_active_ago < refresh_ms).then_some((count, last_last_active_ago))
	}

	fn timer_is_stale(expected_count: u64, current_count: u64) -> bool {
		expected_count != current_count
	}

	#[tracing::instrument(
		name = "presence",
		level = INFO_SPAN_LEVEL,
		skip_all,
		fields(
			%user_id,
			?device_key,
			%state,
			?currently_active,
		),
	)]
	#[expect(clippy::too_many_arguments)]
	async fn apply_device_presence_update(
		&self,
		user_id: &UserId,
		device_key: aggregate::DeviceKey,
		state: &PresenceState,
		currently_active: Option<bool>,
		last_active_ago: Option<UInt>,
		status_msg: StatusMsg,
		mode: UpdateMode,
		refresh_window_ms: Option<u64>,
	) -> Result {
		let now = utils::millis_since_unix_epoch();
		let preserve_status = matches!(status_msg, StatusMsg::Unchanged);

		// 1) Capture per-device presence snapshot for aggregation.
		debug!(
			?user_id,
			?device_key,
			?state,
			currently_active,
			last_active_ago = last_active_ago.map(u64::from),
			"Presence update received"
		);

		self.device_presence
			.update(
				user_id,
				device_key,
				state,
				currently_active,
				last_active_ago,
				status_msg,
				mode,
				now,
			)
			.await;

		// 2) Compute the aggregated presence across all devices.
		let aggregated = self
			.device_presence
			.aggregate(user_id, now, self.idle_timeout, self.offline_timeout)
			.await;

		debug!(
			?user_id,
			agg_state = ?aggregated.state,
			agg_currently_active = aggregated.currently_active,
			agg_last_active_ts = aggregated.last_active_ts,
			agg_device_count = aggregated.device_count,
			"Presence aggregate computed"
		);

		// 3) Load the last persisted presence to decide whether to skip or merge.
		let (last_count, last_presence) = match self.db.get_presence_raw(user_id).await {
			| Ok((count, presence)) => (Some(count), Some(presence)),
			| Err(_) => (None, None),
		};

		// 4) Unchanged preserves the last non-empty status; explicit None clears it.
		let fallback_status = || {
			last_presence
				.as_ref()
				.and_then(|presence| presence.status_msg.clone())
				.filter(|msg| !msg.is_empty())
		};

		let status_msg = aggregated
			.status_msg
			.filter(|msg| !msg.is_empty())
			.or_else(|| preserve_status.then(fallback_status).flatten());

		let last_state = last_presence
			.as_ref()
			.map(|presence| presence.state.clone());

		let changed = last_presence.as_ref().is_none_or(|last| {
			let last_status = last.status_msg.as_deref().filter(|msg| !msg.is_empty());
			last.state != aggregated.state
				|| last.currently_active != aggregated.currently_active
				|| last_status != status_msg.as_deref()
		});

		// 5) Skip redundant DB writes when state, activity, and status_msg are
		//    unchanged and we are inside the refresh window or made no timestamp progress.
		if !changed
			&& let (Some(count), Some(last)) = (last_count, &last_presence)
		{
			let refresh_hit = Self::refresh_skip_decision(
				refresh_window_ms,
				Some(last.last_active_ts),
				now,
				Some(count),
			);
			let no_progress = aggregated.last_active_ts <= last.last_active_ts
				|| aggregated.state == PresenceState::Offline;

			if refresh_hit.is_some() || no_progress {
				self.schedule_presence_timer_at(
					user_id,
					&last.state,
					last.last_active_ts,
					Some(aggregated.max_last_update_ts),
					count,
					now,
				)
				.log_err()
				.ok();

				debug!(
					?user_id,
					?state,
					last_last_active_ago = refresh_hit.map(|(_, ago)| ago),
					no_progress,
					"Skipping presence update (timer rescheduled)"
				);

				return Ok(());
			}
		}

		// 6) If we just transitioned away from online, flush suppressed pushes.
		if matches!(last_state, Some(PresenceState::Online))
			&& aggregated.state != PresenceState::Online
		{
			debug!(
				?user_id,
				from = ?PresenceState::Online,
				to = ?aggregated.state,
				"Presence went inactive; flushing suppressed pushes"
			);

			self.services
				.sending
				.schedule_flush_suppressed_for_user(
					user_id.to_owned(),
					"presence->inactive (aggregate)",
				);
		}

		let last_active_ago =
			Some(UInt::new_saturating(now.saturating_sub(aggregated.last_active_ts)));

		self.set_presence_internal(
			user_id,
			&aggregated.state,
			Some(aggregated.currently_active),
			last_active_ago,
			status_msg,
			Some(aggregated.max_last_update_ts),
		)
		.await
	}

	/// Pings the presence of the given user, defaulting the state to online.
	///
	/// Requests authenticated with an appservice token do not imply user
	/// activity. In particular, they must not update presence or device
	/// last-seen data. Explicit appservice presence updates use
	/// [`Self::set_presence_for_device`] instead.
	pub async fn maybe_ping_presence(&self, user_id: &UserId, args: Ping<'_>) -> Result {
		const REFRESH_TIMEOUT: u64 = 30 * 1000;

		if args.appservice.is_some()
			|| !self.services.server.config.allow_local_presence
			|| self.services.db.is_read_only()
		{
			return Ok(());
		}

		let update_device_seen = args.device_id.map_async(|device_id| {
			self.services
				.users
				.update_device_last_seen(user_id, device_id, args.client_ip, None)
		});

		let new_state = args.new_state.unwrap_or(&PresenceState::Online);
		let currently_active = *new_state == PresenceState::Online;
		let set_presence = self.apply_device_presence_update(
			user_id,
			Self::device_key(args.device_id, false),
			new_state,
			Some(currently_active),
			UInt::new(0),
			StatusMsg::Unchanged,
			UpdateMode::Ping {
				idle_timeout_ms: self.idle_timeout,
				offline_timeout_ms: self.offline_timeout,
			},
			Some(REFRESH_TIMEOUT),
		);

		debug!(?user_id, ?new_state, currently_active, "Presence ping accepted");

		futures::future::try_join(set_presence, update_device_seen.unwrap_or(Ok(())))
			.map_ok(|_| ())
			.await
	}

	/// Applies an explicit presence update for a local device.
	pub async fn set_presence_for_device(
		&self,
		user_id: &UserId,
		device_id: Option<&DeviceId>,
		state: &PresenceState,
		status_msg: Option<String>,
	) -> Result {
		let currently_active = *state == PresenceState::Online;
		self.apply_device_presence_update(
			user_id,
			Self::device_key(device_id, false),
			state,
			Some(currently_active),
			None,
			StatusMsg::Set(status_msg),
			UpdateMode::Explicit,
			None,
		)
		.await
	}

	/// Applies a presence update received over federation.
	pub async fn set_presence_from_federation(
		&self,
		user_id: &UserId,
		state: &PresenceState,
		currently_active: bool,
		last_active_ago: UInt,
		status_msg: Option<String>,
	) -> Result {
		self.apply_device_presence_update(
			user_id,
			Self::device_key(None, true),
			state,
			Some(currently_active),
			Some(last_active_ago),
			StatusMsg::Set(status_msg),
			UpdateMode::Explicit,
			None,
		)
		.await
	}

	/// Adds a presence event which will be saved until a new event replaces it.
	pub async fn set_presence(
		&self,
		user_id: &UserId,
		state: &PresenceState,
		currently_active: Option<bool>,
		last_active_ago: Option<UInt>,
		status_msg: Option<String>,
	) -> Result {
		self.set_presence_internal(
			user_id,
			state,
			currently_active,
			last_active_ago,
			status_msg,
			None,
		)
		.await
	}

	async fn set_presence_internal(
		&self,
		user_id: &UserId,
		state: &PresenceState,
		currently_active: Option<bool>,
		last_active_ago: Option<UInt>,
		status_msg: Option<String>,
		max_last_update_ts: Option<u64>,
	) -> Result {
		let presence_state = match state.as_str() {
			| "" => &PresenceState::Offline, // default an empty string to 'offline'
			| &_ => state,
		};

		let result = self
			.db
			.set_presence(user_id, presence_state, currently_active, last_active_ago, status_msg)
			.await?;

		if let Some((count, notify_sync, last_active_ts)) = result {
			let now = utils::millis_since_unix_epoch();
			self.schedule_presence_timer_at(
				user_id,
				presence_state,
				last_active_ts,
				max_last_update_ts,
				count,
				now,
			)?;

			if notify_sync {
				self.presence_update_sender.send(user_id.to_owned()).ok();
				self.flush_presence_servers(user_id).await;
			}
		}

		Ok(())
	}

	async fn flush_presence_servers(&self, user_id: &UserId) {
		if !self.services.server.config.allow_outgoing_presence
			|| !self.services.globals.user_is_local(user_id)
			|| user_id == self.services.globals.server_user
			|| !self.services.server.is_running()
		{
			return;
		}

		let mut servers: Servers = self
			.services
			.state_cache
			.rooms_joined(user_id)
			.map(ToOwned::to_owned)
			.broad_then(async |room_id: OwnedRoomId| {
				self.services
					.state_cache
					.remote_room_servers(&room_id)
					.map(ToOwned::to_owned)
					.collect::<Vec<_>>()
					.await
			})
			.flat_map(|servers: Vec<OwnedServerName>| servers.into_iter().stream())
			.collect()
			.await;

		if servers.is_empty() {
			return;
		}

		servers.sort_unstable();
		servers.dedup();

		self.services
			.sending
			.flush_servers(servers.iter().map(|server| &**server).stream())
			.await
			.inspect_err(|e| debug_warn!(%e, ?user_id, "presence flush refused"))
			.ok();
	}

	pub(super) async fn process_presence_timer(
		&self,
		user_id: &OwnedUserId,
		expected_count: u64,
	) -> Result {
		let Ok((current_count, presence)) = self.db.get_presence_raw(user_id).await else {
			return Ok(());
		};

		if Self::timer_is_stale(expected_count, current_count) {
			trace!(?user_id, expected_count, current_count, "Skipping stale presence timer");
			return Ok(());
		}

		let presence_state = presence.state.clone();
		let now = utils::millis_since_unix_epoch();
		let aggregated = self
			.device_presence
			.aggregate(user_id, now, self.idle_timeout, self.offline_timeout)
			.await;

		if aggregated.device_count == 0 {
			let ago = now.saturating_sub(presence.last_active_ts);
			let last_active_ago = Some(UInt::new_saturating(ago));
			let status_msg = presence.status_msg;

			let new_state = match &presence_state {
				| PresenceState::Online | PresenceState::Busy if ago >= self.offline_timeout =>
					Some(PresenceState::Offline),
				| PresenceState::Online | PresenceState::Busy if ago >= self.idle_timeout =>
					Some(PresenceState::Unavailable),
				| PresenceState::Unavailable if ago >= self.offline_timeout =>
					Some(PresenceState::Offline),
				| _ => None,
			};

			debug!(
				"Processed presence timer for user '{user_id}': Old state = {presence_state}, \
				 New state = {new_state:?}"
			);

			if let Some(new_state) = new_state {
				if matches!(new_state, PresenceState::Unavailable | PresenceState::Offline) {
					self.services
						.sending
						.schedule_flush_suppressed_for_user(
							user_id.to_owned(),
							"presence->inactive",
						);
				}
				self.set_presence_internal(
					user_id,
					&new_state,
					Some(false),
					last_active_ago,
					status_msg,
					None,
				)
				.await?;
			} else if matches!(
				presence_state,
				PresenceState::Online | PresenceState::Busy | PresenceState::Unavailable
			) {
				self.schedule_presence_timer_at(
					user_id,
					&presence_state,
					presence.last_active_ts,
					None,
					current_count,
					now,
				)
				.log_err()
				.ok();
			}

			return Ok(());
		}

		if aggregated.state == presence_state {
			self.schedule_presence_timer_at(
				user_id,
				&aggregated.state,
				aggregated.last_active_ts,
				Some(aggregated.max_last_update_ts),
				current_count,
				now,
			)
			.log_err()
			.ok();
			return Ok(());
		}

		if matches!(aggregated.state, PresenceState::Unavailable | PresenceState::Offline) {
			self.services
				.sending
				.schedule_flush_suppressed_for_user(user_id.to_owned(), "presence->inactive");
		}

		let status_msg = aggregated.status_msg.or(presence.status_msg);
		let last_active_ago =
			Some(UInt::new_saturating(now.saturating_sub(aggregated.last_active_ts)));

		self.set_presence_internal(
			user_id,
			&aggregated.state,
			Some(aggregated.currently_active),
			last_active_ago,
			status_msg,
			Some(aggregated.max_last_update_ts),
		)
		.await?;

		Ok(())
	}
}

pub(super) async fn presence_timer(
	user_id: OwnedUserId,
	timeout: Duration,
	count: u64,
) -> TimerFired {
	sleep(timeout).await;

	(user_id, count)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn refresh_window_skip_decision() {
		let decision = Service::refresh_skip_decision(Some(20), Some(90), 100, Some(5));
		assert_eq!(decision, Some((5, 10)), "within refresh window should skip");

		let decision = Service::refresh_skip_decision(Some(5), Some(90), 100, Some(5));
		assert_eq!(decision, None, "outside refresh window should not skip");

		let decision = Service::refresh_skip_decision(Some(20), None, 100, Some(5));
		assert_eq!(decision, None, "missing last_active_ts should not skip");

		let decision = Service::refresh_skip_decision(Some(20), Some(90), 100, None);
		assert_eq!(decision, None, "missing last_count should not skip");
	}

	#[test]
	fn timer_stale_detection() {
		assert!(Service::timer_is_stale(2, 3));
		assert!(!Service::timer_is_stale(2, 2));
	}
}
