use std::time::Instant;

use ruma::OwnedRoomId;
use tuwunel_core::{Result, utils::time::parse_duration};
use tuwunel_service::rooms::retention::now_millis;

use crate::admin_command;

#[admin_command]
pub(super) async fn room_purge_history(
	&self,
	room_id: OwnedRoomId,
	before: Option<String>,
	compact: bool,
) -> Result {
	let services = self.services;

	let cutoff_ts_ms: u64 = match before {
		Some(ref s) => parse_before_arg(s)?,
		None => {
			let policy = services
				.retention
				.get_effective_retention_policy(&room_id)
				.await;
			match policy.and_then(|p| p.max_lifetime) {
				Some(ml) => now_millis().saturating_sub(ml.as_millis() as u64),
				None => {
					return write!(
						self,
						"该房间没有保留策略。请使用 --before 参数指定截止时间。"
					)
					.await;
				},
			}
		},
	};

	let (deleted, protected) = services
		.retention
		.purge_room_before(&room_id, cutoff_ts_ms)
		.await?;

	let compact_info = if compact {
		let start = Instant::now();
		services
			.retention
			.try_trigger_compaction(None, None)
			.await;
		format!("，压缩耗时 {}ms", start.elapsed().as_millis())
	} else {
		String::new()
	};

	write!(
		self,
		"已清理 {deleted} 条消息，{protected} 条受保护（最新消息）{compact_info}。"
	)
	.await
}

fn parse_before_arg(s: &str) -> Result<u64> {
	if let Ok(ts) = s.parse::<u64>() {
		return Ok(ts);
	}
	if let Ok(duration) = parse_duration(s) {
		return Ok(now_millis().saturating_sub(duration.as_millis() as u64));
	}
	Err(tuwunel_core::err!(
		Request(BadJson(
			"--before 参数无效：请输入 cyborgtime 时长（如 \"7d\"）或 Unix 毫秒时间戳"
		))
	))
}

#[cfg(test)]
mod tests {
	use super::parse_before_arg;

	#[test]
	fn parses_decimal_unix_ms_timestamp() {
		let ts = 1_700_000_000_000_u64;
		assert_eq!(parse_before_arg(&ts.to_string()).unwrap(), ts);
	}

	#[test]
	fn parses_zero_as_unix_ms_timestamp() {
		assert_eq!(parse_before_arg("0").unwrap(), 0);
	}

	#[test]
	fn parses_cyborgtime_duration_7d() {
		let result = parse_before_arg("7d").unwrap();
		// Result should be approximately now_millis - 7d, which is > 0
		assert!(result > 0);
	}

	#[test]
	fn parses_cyborgtime_duration_1h() {
		let result = parse_before_arg("1h").unwrap();
		assert!(result > 0);
	}

	#[test]
	fn rejects_invalid_string() {
		assert!(parse_before_arg("definitely-not-valid!!").is_err());
	}

	#[test]
	fn rejects_empty_string() {
		assert!(parse_before_arg("").is_err());
	}

	#[test]
	fn rejects_float_string() {
		// floats are not valid Unix ms timestamps or cyborgtime
		assert!(parse_before_arg("123.45").is_err());
	}
}
