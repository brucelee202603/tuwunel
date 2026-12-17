use axum::extract::State;
use futures::{TryFutureExt, future::join3, pin_mut};
use ruma::api::client::room::get_room_event;
use tuwunel_core::{
	Err, Event, Pdu, Result, err,
	result::IsErrOr,
	utils::{BoolExt, FutureBoolExt, TryFutureExtExt, future::OptionFutureExt},
};
use tuwunel_service::rooms::retention::{is_pdu_expired, now_millis};

use crate::{
	Ruma,
	client::{annotate_membership, is_ignored_pdu},
};

/// # `GET /_matrix/client/r0/rooms/{roomId}/event/{eventId}`
///
/// Gets a single event.
pub(crate) async fn get_room_event_route(
	State(services): State<crate::State>,
	body: Ruma<get_room_event::v3::Request>,
) -> Result<get_room_event::v3::Response> {
	let sender_user = body.sender_user();
	let event_id = &body.event_id;
	let room_id = &body.room_id;

	let event = services
		.timeline
		.get_pdu(event_id)
		.map_err(|_| err!(Request(NotFound("Event {} not found.", event_id))));

	let retained_event = body
		.include_unredacted_content
		.then_async(async || {
			let is_admin = services.admin.user_is_admin(sender_user);

			let can_redact = services
				.config
				.allow_room_admins_to_request_unredacted_events
				.then_async(|| {
					services
						.state_accessor
						.get_power_levels(room_id)
						.map_ok_or(false, |power_levels| {
							power_levels.for_user(sender_user) >= power_levels.redact
						})
				})
				.unwrap_or(false);

			pin_mut!(is_admin, can_redact);

			if is_admin.or(can_redact).await {
				services
					.retention
					.get_original_pdu(event_id)
					.await
					.map_err(|_| err!(Request(NotFound("Event {} not found.", event_id))))
			} else {
				Err!(Request(Forbidden("You are not allowed to see the original event")))
			}
		});

	let visible = services
		.state_accessor
		.user_can_see_event(sender_user, room_id, event_id);

	let (mut event, retained_event, visible): (Result<Pdu>, Option<Result<Pdu>>, _) =
		join3(event, retained_event, visible).await;

	if event.as_ref().is_err_or(Event::is_redacted)
		&& let Some(retained_event) = retained_event
	{
		event = retained_event;
	}

	let mut event = event?;

	if !visible {
		return Err!(Request(NotFound("Event not found.")));
	}

	// Reject expired non-state events so this endpoint honours retention policy
	// consistently with /sync, /messages and /context.
	if event.state_key.is_none() {
		if let Some(policy) = services.retention.get_effective_retention_policy(room_id).await {
			if let Some(max_lifetime) = policy.max_lifetime {
				let ts_ms: u64 = u64::from(event.origin_server_ts);
				let now = now_millis();
				// Only filter if the event is past max_lifetime AND not protected
				// by min_lifetime. min_lifetime is a floor: events newer than
				// min_lifetime must be kept even when max_lifetime has elapsed.
				let expired = is_pdu_expired(ts_ms, now, max_lifetime.as_millis() as u64);
				let min_protected = policy.min_lifetime.map_or(false, |min| {
					!is_pdu_expired(ts_ms, now, min.as_millis() as u64)
				});
				if expired && !min_protected {
					return Err!(Request(NotFound("Event not found.")));
				}
			}
		}
	}

	if is_ignored_pdu(&services, &event, body.sender_user()).await {
		return Err!(HttpJson(NOT_FOUND, {
			"errcode": "M_SENDER_IGNORED",
			"error": "You have ignored the user that sent this event",
			"sender": event.sender().as_str(),
		}));
	}

	debug_assert!(
		event.event_id() == event_id && event.room_id() == room_id,
		"Fetched PDU must match requested"
	);

	event.add_age().ok();

	let encrypted = services
		.state_accessor
		.is_encrypted_room(room_id)
		.await;

	annotate_membership(&services, &mut event, sender_user, encrypted).await;

	let event = services
		.pdu_metadata
		.bundle_aggregations(sender_user, event)
		.await;

	Ok(get_room_event::v3::Response { event: event.into_format() })
}
