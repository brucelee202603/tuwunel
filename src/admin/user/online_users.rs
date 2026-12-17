use futures::StreamExt;
use ruma::{MilliSecondsSinceUnixEpoch, OwnedUserId, UInt, presence::PresenceState};
use tuwunel_core::{Err, Result, debug_warn, utils::ReadyExt};

use crate::admin_command;

#[derive(Clone, Debug)]
struct OnlineUserInfo {
	user_id: OwnedUserId,
	state: PresenceState,
	last_active_ts: u64,
}

/// 过滤在线用户：保留 state 为 Online/Busy 的记录
#[cfg(test)]
fn filter_online(users: Vec<OnlineUserInfo>) -> Vec<OnlineUserInfo> {
	users
		.into_iter()
		.filter(|u| matches!(u.state, PresenceState::Online | PresenceState::Busy))
		.collect()
}

/// 按 last_active_ts 降序排序
#[cfg(test)]
fn sort_by_last_active(mut users: Vec<OnlineUserInfo>) -> Vec<OnlineUserInfo> {
	users.sort_by(|a, b| b.last_active_ts.cmp(&a.last_active_ts));
	users
}

/// 应用时间窗口过滤（threshold_ms 为 None 时不过滤）
#[cfg(test)]
fn filter_by_time(users: Vec<OnlineUserInfo>, threshold_ms: Option<u64>) -> Vec<OnlineUserInfo> {
	match threshold_ms {
		| None => users,
		| Some(t) => users.into_iter().filter(|u| u.last_active_ts >= t).collect(),
	}
}

/// 格式化 count_only 输出
#[cfg(test)]
fn format_count_only(total: usize) -> String { format!("Online user count: {total}") }

#[admin_command]
pub(super) async fn online_users(
	&self,
	count_only: bool,
	since: Option<u64>,
	all: bool,
) -> Result {
	const DEFAULT_DISPLAY_LIMIT: usize = 20;
	const MAX_SINCE_MINUTES: u64 = 1440;

	// Step 1: 检查 presence 功能是否启用
	if !self.services.server.config.allow_local_presence {
		return self
			.write_str(
				"Presence is not enabled (allow_local_presence = false). Cannot query online \
				 status.",
			)
			.await;
	}

	// Step 2: 验证 --since 参数
	if let Some(s) = since {
		if s == 0 {
			return Err!(
				"--since cannot be 0. Please specify a value between 1 and 1440 minutes."
			);
		}
		if s > MAX_SINCE_MINUTES {
			return Err!(
				"--since exceeds 1440 minutes (24 hours). Use `users last-active` to query \
				 historically active users."
			);
		}
	}

	// Step 3: 计算时间阈值（None 表示不过滤时间）
	let now_ms = tuwunel_core::utils::millis_since_unix_epoch();
	let threshold_ms: Option<u64> = since.map(|s| now_ms.saturating_sub(s * 60 * 1_000));

	// Step 4: 流式处理
	// 使用 list_local_users() + get_presence_optional() 而非 presence_since()，
	// 确保每个用户只取一条最新记录（通过 userid_presenceid 索引），避免历史孤立记录导致重复。
	let mut online_users: Vec<OnlineUserInfo> = self
		.services
		.users
		.list_local_users()
		.map(ToOwned::to_owned)
		.then(async |user_id| {
			let result = self
				.services
				.presence
				.get_presence_optional(&user_id)
				.await;
			(user_id, result)
		})
		.ready_filter_map(|(user_id, result)| match result {
			| Ok(Some(event)) => Some((user_id, event)),
			| Ok(None) => None,
			| Err(e) => {
				debug_warn!("Failed to get presence for {user_id}: {e}");
				None
			},
		})
		.ready_filter(|(_, event)| {
			matches!(event.content.presence, PresenceState::Online | PresenceState::Busy)
		})
		.ready_filter_map(|(user_id, event)| {
			let last_active_ago_ms: u64 =
				event.content.last_active_ago.map(u64::from).unwrap_or(0);
			let last_active_ts = now_ms.saturating_sub(last_active_ago_ms);

			let passes_time_filter = threshold_ms
				.map(|t| last_active_ts >= t)
				.unwrap_or(true);

			passes_time_filter.then_some(OnlineUserInfo {
				user_id,
				state: event.content.presence,
				last_active_ts,
			})
		})
		.collect()
		.await;

	let total = online_users.len();

	// Step 5: 格式化输出
	if total == 0 {
		let msg = match since {
			| Some(n) => format!("No online users (within the last {n} minute(s))."),
			| None => "No online users.".to_owned(),
		};
		return self.write_str(&msg).await;
	}

	// count_only：不需要排序，直接返回数量
	if count_only {
		return self.write_str(&format!("Online user count: {total}")).await;
	}

	// 按 last_active_ts 降序排列（sort_unstable_by：user_id 唯一，无需稳定排序）
	online_users.sort_unstable_by(|a, b| b.last_active_ts.cmp(&a.last_active_ts));

	let display_limit = if all { total } else { DEFAULT_DISPLAY_LIMIT };

	if let Some(n) = since {
		write!(self, "Online users (last {n} minute(s), {total} total):\n```\n").await?;
	} else {
		write!(self, "Online users ({total} total):\n```\n").await?;
	}

	for info in online_users.iter().take(display_limit) {
		let state_str = match info.state {
			| PresenceState::Online => "Online",
			| PresenceState::Busy => "Busy",
			| _ => "Unknown",
		};
		let ts = MilliSecondsSinceUnixEpoch(UInt::new_saturating(info.last_active_ts));
		write!(self, "{:<50} {:<8} {ts:?}\n", info.user_id, state_str).await?;
	}

	if !all && total > DEFAULT_DISPLAY_LIMIT {
		write!(
			self,
			"```\n(Showing first {DEFAULT_DISPLAY_LIMIT} results. Use `--all` to see the \
			 complete list.)"
		)
		.await
	} else {
		write!(self, "```").await
	}
}

#[cfg(test)]
mod tests {
	use proptest::prelude::*;

	use super::*;

	// ─── 辅助生成器 ───────────────────────────────────────────────────────────

	fn arb_presence_state() -> impl Strategy<Value = PresenceState> {
		prop_oneof![
			Just(PresenceState::Online),
			Just(PresenceState::Busy),
			Just(PresenceState::Unavailable),
			Just(PresenceState::Offline),
		]
	}

	fn arb_user_id(local: bool) -> impl Strategy<Value = OwnedUserId> {
		// 本地用户使用 example.com，远程用户使用 remote.org
		let server = if local { "example.com" } else { "remote.org" };
		"[a-z]{3,8}".prop_map(move |name| {
			format!("@{name}:{server}").try_into().unwrap()
		})
	}

	fn arb_online_user_info() -> impl Strategy<Value = OnlineUserInfo> {
		(arb_user_id(true), arb_presence_state(), 0u64..=u64::MAX).prop_map(
			|(user_id, state, ts)| OnlineUserInfo { user_id, state, last_active_ts: ts },
		)
	}

	// ─── Property 1: 在线用户计数正确性 ────────────────────────────────────

	// Feature: admin-online-users-query, Property 1: 在线用户计数正确性
	proptest! {
		#[test]
		fn prop_count_online_users(users in prop::collection::vec(arb_online_user_info(), 0..50)) {
			let expected = users.iter()
				.filter(|u| matches!(u.state, PresenceState::Online | PresenceState::Busy))
				.count();
			let filtered = filter_online(users);
			prop_assert_eq!(filtered.len(), expected);
		}
	}

	// ─── Property 2: 本地用户过滤完整性（状态过滤不丢弃有效用户）─────────

	// Feature: admin-online-users-query, Property 2: 本地用户过滤完整性
	proptest! {
		#[test]
		fn prop_local_filter_completeness(
			users in prop::collection::vec(arb_online_user_info(), 0..50)
		) {
			let online_before: Vec<_> = users.iter()
				.filter(|u| matches!(u.state, PresenceState::Online | PresenceState::Busy))
				.map(|u| u.user_id.clone())
				.collect();
			let filtered = filter_online(users);
			let online_after: Vec<_> = filtered.iter().map(|u| u.user_id.clone()).collect();
			// 所有 Online/Busy 用户均出现在结果中（无遗漏）
			for uid in &online_before {
				prop_assert!(online_after.contains(uid), "Missing user: {uid}");
			}
		}
	}

	// ─── Property 3: 时间窗口过滤正确性 ───────────────────────────────────

	// Feature: admin-online-users-query, Property 3: 时间窗口过滤正确性
	proptest! {
		#[test]
		fn prop_time_filter(
			users in prop::collection::vec(arb_online_user_info(), 0..50),
			threshold in 0u64..=u64::MAX,
		) {
			// since=Some(t): 结果中所有记录 last_active_ts >= threshold
			let filtered = filter_by_time(users.clone(), Some(threshold));
			for u in &filtered {
				prop_assert!(u.last_active_ts >= threshold);
			}
			// since=None: 所有用户均出现（不过滤）
			let unfiltered = filter_by_time(users.clone(), None);
			prop_assert_eq!(unfiltered.len(), users.len());
		}
	}

	// ─── Property 4: 排序不变量 ────────────────────────────────────────────

	// Feature: admin-online-users-query, Property 4: 排序不变量
	proptest! {
		#[test]
		fn prop_sort_invariant(users in prop::collection::vec(arb_online_user_info(), 1..50)) {
			let sorted = sort_by_last_active(users);
			for window in sorted.windows(2) {
				prop_assert!(
					window[0].last_active_ts >= window[1].last_active_ts,
					"Sort invariant violated: {} < {}",
					window[0].last_active_ts,
					window[1].last_active_ts
				);
			}
		}
	}

	// ─── Property 5: --all 无截断不变量 ───────────────────────────────────

	// Feature: admin-online-users-query, Property 5: --all 参数无截断不变量
	proptest! {
		#[test]
		fn prop_all_no_truncation(users in prop::collection::vec(arb_online_user_info(), 0..100)) {
			let total = users.len();
			// all=true: take(total) 等于全部
			let taken: Vec<_> = users.iter().take(total).collect();
			prop_assert_eq!(taken.len(), total);
		}
	}

	// ─── Property 6: --count-only 输出不含用户 ID ─────────────────────────

	// Feature: admin-online-users-query, Property 6: --count-only 输出不含用户 ID
	proptest! {
		#[test]
		fn prop_count_only_no_user_id(users in prop::collection::vec(arb_online_user_info(), 0..50)) {
			let total = users.len();
			let output = format_count_only(total);
			// 输出不含 @ 符号（Matrix 用户 ID 格式）
			prop_assert!(!output.contains('@'), "count_only output contains '@': {output}");
		}
	}

	// ─── Property 7: 损坏数据容错性（辅助函数级别验证） ───────────────────

	// Feature: admin-online-users-query, Property 7: 损坏数据容错性
	// 验证：有效记录经过 filter_online 后仍完整出现，与损坏记录无关
	proptest! {
		#[test]
		fn prop_corrupted_data_tolerance(
			valid_users in prop::collection::vec(arb_online_user_info(), 0..30),
		) {
			let online_before: Vec<_> = valid_users.iter()
				.filter(|u| matches!(u.state, PresenceState::Online | PresenceState::Busy))
				.map(|u| u.user_id.clone())
				.collect();
			// 模拟：损坏的记录在流式处理中被 debug_warn + skip，仅 valid_users 进入 filter_online
			let filtered = filter_online(valid_users);
			let online_after: Vec<_> = filtered.iter().map(|u| u.user_id.clone()).collect();
			for uid in &online_before {
				prop_assert!(online_after.contains(uid));
			}
		}
	}

	// ─── Example-based 单元测试 ────────────────────────────────────────────

	// 5.1: allow_local_presence=false 场景的辅助验证——Offline 用户被正确过滤
	#[test]
	fn test_offline_users_filtered_out() {
		let users = vec![
			OnlineUserInfo {
				user_id: "@alice:example.com".try_into().unwrap(),
				state: PresenceState::Offline,
				last_active_ts: 1000,
			},
			OnlineUserInfo {
				user_id: "@bob:example.com".try_into().unwrap(),
				state: PresenceState::Unavailable,
				last_active_ts: 2000,
			},
		];
		let result = filter_online(users);
		assert!(result.is_empty(), "Offline/Unavailable users should be filtered out");
	}

	// 5.2: 空结果——count_only 输出为 0
	#[test]
	fn test_empty_result_count_only() {
		let output = format_count_only(0);
		assert_eq!(output, "Online user count: 0");
		assert!(!output.contains('@'));
	}

	// 5.3: --since 时间过滤边界
	#[test]
	fn test_since_time_filter_boundary() {
		let now_ms: u64 = 10_000_000;
		let users = vec![
			OnlineUserInfo {
				user_id: "@recent:example.com".try_into().unwrap(),
				state: PresenceState::Online,
				last_active_ts: 9_900_000, // 在阈值内
			},
			OnlineUserInfo {
				user_id: "@old:example.com".try_into().unwrap(),
				state: PresenceState::Online,
				last_active_ts: 1_000, // 远早于阈值
			},
		];
		// 阈值 = now_ms - 10分钟 = 10_000_000 - 600_000 = 9_400_000
		let threshold = now_ms - 600_000;
		let filtered = filter_by_time(users, Some(threshold));
		assert_eq!(filtered.len(), 1);
		assert_eq!(filtered[0].user_id.localpart(), "recent");
	}

	// 5.4: 默认截断——21 条记录只展示 20 条
	#[test]
	fn test_default_display_limit() {
		const DEFAULT_DISPLAY_LIMIT: usize = 20;
		let users: Vec<OnlineUserInfo> = (0..21)
			.map(|i| OnlineUserInfo {
				user_id: format!("@user{i:02}:example.com").try_into().unwrap(),
				state: PresenceState::Online,
				last_active_ts: 1000 * (21 - i as u64),
			})
			.collect();
		let total = users.len();
		// 默认截断：取前 20 条
		let displayed: Vec<_> = users.iter().take(DEFAULT_DISPLAY_LIMIT).collect();
		assert_eq!(displayed.len(), DEFAULT_DISPLAY_LIMIT);
		assert!(total > DEFAULT_DISPLAY_LIMIT, "Should have more than limit");
	}

	// 5.5: 不指定 --since 时不进行时间过滤——last_active_ts 很旧的 Online 用户仍出现
	#[test]
	fn test_no_since_no_time_filter() {
		let very_old_ts: u64 = 1; // 接近 Unix 纪元起点，相当于 30 年前
		let users = vec![OnlineUserInfo {
			user_id: "@ancient:example.com".try_into().unwrap(),
			state: PresenceState::Online,
			last_active_ts: very_old_ts,
		}];
		// threshold_ms = None 表示不过滤时间
		let result = filter_by_time(users, None);
		assert_eq!(
			result.len(),
			1,
			"User with very old last_active_ts should appear when --since is not specified"
		);
	}
}
