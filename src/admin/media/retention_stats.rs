use std::sync::atomic::Ordering;

use chrono::{DateTime, Local, TimeZone};
use tuwunel_core::Result;

use crate::admin_command;

#[admin_command]
pub(super) async fn media_retention_stats(&self) -> Result {
	let config = &self.services.server.config;
	let stats = &self.services.media.cleanup_stats;

	let enabled = config.media_retention_enabled;
	let last_run_ts = stats.last_run_ts.load(Ordering::Relaxed);

	let mut output = String::from("### 媒体自动清理统计\n\n");

	if !enabled {
		output.push_str("**状态**: 清理任务未启用 (`media_retention_enabled = false`)\n\n");
	}

	if last_run_ts == 0 {
		output.push_str("**上次运行**: 从未运行\n");
	} else {
		let now_secs = std::time::SystemTime::now()
			.duration_since(std::time::UNIX_EPOCH)
			.unwrap_or_default()
			.as_secs() as i64;
		let elapsed_secs = now_secs.saturating_sub(last_run_ts);
		let relative = format_relative(elapsed_secs as u64);

		// Format as "2026-10-11 14:30:05 (3 分钟前)"
		let dt: DateTime<Local> = Local.timestamp_opt(last_run_ts, 0)
			.single()
			.unwrap_or_else(Local::now);
		let formatted = dt.format("%Y-%m-%d %H:%M:%S").to_string();
		output.push_str(&format!("**上次运行**: {formatted} ({relative})\n"));
	}

	let local = stats.last_local_deleted.load(Ordering::Relaxed);
	let remote = stats.last_remote_deleted.load(Ordering::Relaxed);
	let pending = stats.last_pending_deleted.load(Ordering::Relaxed);
	// M-1: read the two separate skip counters.
	let avatar_spared = stats.last_avatar_spared.load(Ordering::Relaxed);
	let protected = stats.last_protected_count.load(Ordering::Relaxed);
	let compact = stats.last_compact_triggered.load(Ordering::Relaxed);
	// H-2: read compact_success so operators can tell whether compaction succeeded.
	let compact_success = stats.last_compact_success.load(Ordering::Relaxed);
	let total_local = stats.total_local_deleted.load(Ordering::Relaxed);
	let total_remote = stats.total_remote_deleted.load(Ordering::Relaxed);

	output.push_str(&format!("\n**本次清理**:\n"));
	output.push_str(&format!("- 本地媒体删除: {local}\n"));
	output.push_str(&format!("- 远程媒体删除: {remote}\n"));
	output.push_str(&format!("- Pending MXC 删除: {pending}\n"));
	// M-1: show the two skip reasons separately.
	output.push_str(&format!("- Avatar 白名单跳过: {avatar_spared}\n"));
	output.push_str(&format!("- 显式保护跳过: {protected}\n"));
	// H-2: show both triggered and success status.
	output.push_str(&format!("- 触发 Compaction: {compact} (成功: {compact_success})\n"));
	output.push_str(&format!("\n**累计** (自服务启动):\n"));
	output.push_str(&format!("- 本地媒体总删除: {total_local}\n"));
	output.push_str(&format!("- 远程媒体总删除: {total_remote}\n"));

	self.write_str(&output).await
}

fn format_relative(secs: u64) -> String {
	if secs < 60 {
		format!("{secs} 秒前")
	} else if secs < 3600 {
		format!("{} 分钟前", secs / 60)
	} else if secs < 86400 {
		format!("{} 小时前", secs / 3600)
	} else {
		format!("{} 天前", secs / 86400)
	}
}
