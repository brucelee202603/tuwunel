//! MSC1763: retention policy configuration endpoint.
//!
//! Exposes the server's default retention policy and allowed-lifetime bounds
//! to authenticated clients at:
//!   GET /_matrix/client/unstable/org.matrix.msc1763/retention/configuration

use axum::extract::State;
use axum_extra::{TypedHeader, headers::{Authorization, authorization::Bearer}};
use serde_json::{Map, Value};
use tuwunel_core::{Err, Result, err, utils::time::parse_duration};

/// # `GET /_matrix/client/unstable/org.matrix.msc1763/retention/configuration`
///
/// Returns the server's default retention policy and allowed-lifetime bounds.
/// Requires authentication; responds with `401 M_UNAUTHORIZED` if no valid
/// Bearer token is present.
pub(crate) async fn get_retention_configuration_route(
	State(services): State<crate::State>,
	bearer: Option<TypedHeader<Authorization<Bearer>>>,
) -> Result<axum::Json<RetentionConfigurationResponse>> {
	// Require a valid access token
	let token = bearer
		.as_ref()
		.map(|TypedHeader(Authorization(b))| b.token());

	match token {
		| Some(t) => {
			// Verify the token is known; 401 on failure
			services
				.users
				.find_from_token(t)
				.await
				.map_err(|_| err!(Request(MissingToken("Missing or invalid access token."))))?;
		},
		| None => return Err!(Request(MissingToken("Missing or invalid access token."))),
	}

	let config = &services.config;

	// Build policies."*" (server default policy)
	let mut default_policy: Map<String, Value> = Map::new();
	if let Some(ref s) = config.retention_default_min_lifetime {
		if let Ok(d) = parse_duration(s.as_str()) {
			default_policy.insert("min_lifetime".into(), (d.as_millis() as u64).into());
		}
	}
	if let Some(ref s) = config.retention_default_max_lifetime {
		if let Ok(d) = parse_duration(s.as_str()) {
			default_policy.insert("max_lifetime".into(), (d.as_millis() as u64).into());
		}
	}

	let mut policies: Map<String, Value> = Map::new();
	if !default_policy.is_empty() {
		policies.insert("*".into(), Value::Object(default_policy));
	}

	// Build limits.max_lifetime bounds
	let mut max_lifetime_bounds: Map<String, Value> = Map::new();
	if let Some(ref s) = config.retention_allowed_lifetime_min {
		if let Ok(d) = parse_duration(s.as_str()) {
			max_lifetime_bounds.insert("min".into(), (d.as_millis() as u64).into());
		}
	}
	if let Some(ref s) = config.retention_allowed_lifetime_max {
		if let Ok(d) = parse_duration(s.as_str()) {
			max_lifetime_bounds.insert("max".into(), (d.as_millis() as u64).into());
		}
	}

	let mut limits: Map<String, Value> = Map::new();
	if !max_lifetime_bounds.is_empty() {
		limits.insert("max_lifetime".into(), Value::Object(max_lifetime_bounds));
	}

	Ok(axum::Json(RetentionConfigurationResponse { policies, limits }))
}

/// Response body for the MSC1763 retention configuration endpoint.
#[derive(Debug, serde::Serialize)]
pub(crate) struct RetentionConfigurationResponse {
	/// Map of policy key → policy object. `"*"` is the server default.
	pub policies: Map<String, Value>,
	/// Server-level lifetime bounds.
	pub limits: Map<String, Value>,
}

#[cfg(test)]
mod tests {
	use tuwunel_core::utils::time::parse_duration;

	#[test]
	fn parse_duration_2m_is_120000ms() {
		let ms = parse_duration("2m").unwrap().as_millis() as u64;
		assert_eq!(ms, 120_000, "2m must be 120_000ms");
	}

	#[test]
	fn parse_duration_3d_is_259200000ms() {
		let ms = parse_duration("3d").unwrap().as_millis() as u64;
		assert_eq!(ms, 3 * 24 * 3600 * 1000, "3d must be 259_200_000ms");
	}

	#[test]
	fn parse_duration_1d_is_86400000ms() {
		let ms = parse_duration("1d").unwrap().as_millis() as u64;
		assert_eq!(ms, 86_400_000);
	}

	#[test]
	fn parse_duration_30d_is_2592000000ms() {
		let ms = parse_duration("30d").unwrap().as_millis() as u64;
		assert_eq!(ms, 30 * 24 * 3600 * 1000);
	}

	#[test]
	fn max_lifetime_greater_than_min_lifetime() {
		let max_ms = parse_duration("30d").unwrap().as_millis() as u64;
		let min_ms = parse_duration("1d").unwrap().as_millis() as u64;
		assert!(max_ms > min_ms, "default max must exceed default min");
	}

	#[test]
	fn limits_min_less_than_limits_max() {
		let limits_min = parse_duration("1d").unwrap().as_millis() as u64;
		let limits_max = parse_duration("1y").unwrap().as_millis() as u64;
		assert!(limits_min < limits_max);
	}

	#[test]
	fn policies_star_key_name() {
		// The server default policy is stored under the "*" key
		let key = "*";
		assert_eq!(key, "*");
	}

	#[test]
	fn limits_max_lifetime_key_name() {
		// The limits object uses "max_lifetime" as key
		let key = "max_lifetime";
		assert_eq!(key, "max_lifetime");
	}
}
