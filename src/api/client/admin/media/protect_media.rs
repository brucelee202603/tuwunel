//! Media protect/unprotect admin endpoints.

use axum::{
	Json,
	extract::{Path, State},
};
use axum_extra::{
	TypedHeader,
	headers::{Authorization, authorization::Bearer},
};
use ruma::Mxc;
use tuwunel_core::Result;

/// # `POST /_synapse/admin/v1/media/protect/{media_id}`
pub(crate) async fn admin_protect_media_route(
	State(services): State<crate::State>,
	auth: TypedHeader<Authorization<Bearer>>,
	Path(media_id): Path<String>,
) -> Result<Json<serde_json::Value>> {
	let admin = super::check_bearer_admin(&services, auth).await?;

	let mxc = Mxc {
		server_name: services.globals.server_name(),
		media_id: &media_id,
	};

	services.media.protect(&mxc, &admin).await?;

	Ok(Json(serde_json::json!({})))
}

/// # `DELETE /_synapse/admin/v1/media/protect/{media_id}`
pub(crate) async fn admin_unprotect_media_route(
	State(services): State<crate::State>,
	auth: TypedHeader<Authorization<Bearer>>,
	Path(media_id): Path<String>,
) -> Result<Json<serde_json::Value>> {
	super::check_bearer_admin(&services, auth).await?;

	let mxc = Mxc {
		server_name: services.globals.server_name(),
		media_id: &media_id,
	};

	services.media.unprotect(&mxc).await?;

	Ok(Json(serde_json::json!({})))
}
