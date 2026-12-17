use axum::extract::State;
use ruma::{Mxc, UInt};
use synapse_admin_api::media::list_user_media::v1::{self as list_user_media, UserMedia};
use tuwunel_core::{Err, Result};
use tuwunel_service::media::UserMediaEntry;

use super::{select_page, usize_from};
use crate::{Ruma, State as AppState, client::admin::require_admin};

/// # `GET /_synapse/admin/v1/users/{user_id}/media`
pub(crate) async fn admin_list_user_media_route(
	State(services): State<crate::State>,
	body: Ruma<list_user_media::Request>,
) -> Result<list_user_media::Response> {
	require_admin(&services, body.sender_user()).await?;

	if !services
		.globals
		.server_is_ours(body.user_id.server_name())
	{
		return Err!(Request(InvalidParam("Can only look up local users")));
	}

	if !services.users.exists(&body.user_id).await {
		return Err!(Request(NotFound("User not found")));
	}

	let entries = services.media.user_media(&body.user_id).await?;

	let total = UInt::try_from(entries.len()).unwrap_or(UInt::MAX);

	let from = body.from.map(usize_from).unwrap_or(0);
	let limit = body.limit.map(usize_from).unwrap_or(100);

	let page = select_page(entries, body.order_by.as_ref(), body.dir, from, limit);

	let next_token = (from.saturating_add(page.len()) < usize_from(total))
		.then(|| UInt::try_from(from.saturating_add(page.len())).unwrap_or(UInt::MAX));

	let mut media = Vec::with_capacity(page.len());
	for entry in page {
		media.push(into_user_media(&services, entry).await);
	}

	Ok(list_user_media::Response { media, next_token, total })
}

async fn into_user_media(services: &AppState, entry: UserMediaEntry) -> UserMedia {
	let media_id = entry.mxc.media_id().unwrap_or_default().to_owned();
	let server_name = services.globals.server_name();
	let is_local = entry.mxc.server_name()
		.ok()
		.is_some_and(|sn| services.globals.server_is_ours(sn));

	// Query real last_access_ts and protect flag for local media
	// UserMedia.last_access_ts is UInt (non-optional in the Synapse schema).
	// Fall back to 0 when no access record exists (consistent with "never accessed").
	let last_access_ts = if is_local {
		services
			.media
			.local_last_access_ts(&media_id)
			.await
			.and_then(|ts| UInt::try_from(ts).ok())
			.unwrap_or_else(|| UInt::from(0_u32))
	} else {
		UInt::from(0_u32)
	};

	let safe_from_quarantine = if is_local {
		let mxc = Mxc { server_name, media_id: &media_id };
		services.media.is_protected(&mxc).await
	} else {
		false
	};

	UserMedia {
		media_id,
		media_type: entry.media_type.unwrap_or_default(),
		media_length: entry
			.media_length
			.and_then(|len| UInt::try_from(len).ok()),
		upload_name: entry.upload_name.unwrap_or_default(),
		created_ts: UInt::try_from(entry.created_ts).unwrap_or(UInt::MAX),
		url_cache: None,
		last_access_ts,
		quarantined_by: None,
		safe_from_quarantine,
		user_id: entry.user_id,
		authenticated: None,
		sha256: None,
	}
}
