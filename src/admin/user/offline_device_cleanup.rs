use std::time::Duration;

use ruma::OwnedUserId;
use tuwunel_core::{
	Result,
	utils::time::{parse_duration, pretty, rfc2822_from_seconds},
};

use crate::admin_command;

/// 手动触发一次离线设备扫描与注销。
///
/// - `--threshold`：覆盖配置中的离线阈值（仅本次有效），如 `"7d"`、`"168h"`
/// - `--user`：限制扫描范围为指定用户
#[admin_command]
pub(super) async fn offline_device_cleanup_run(
	&self,
	threshold: Option<String>,
	user: Option<OwnedUserId>,
) -> Result {
	// 解析 --threshold 参数
	let threshold_override = if let Some(ref s) = threshold {
		match parse_duration(s) {
			Ok(d) => {
				// 小于 1 小时时输出警告（需求 5.3）
				if d < Duration::from_secs(3600) {
					write!(
						self,
						"⚠️  警告：threshold 小于 1 小时，可能误注销活跃设备。\n\n"
					)
					.await?;
				}
				Some(d)
			},
			Err(e) => {
				return write!(self, "错误：无法解析 --threshold 参数：{e}").await;
			},
		}
	} else {
		None
	};

	// 触发扫描（需求 5.1、5.5）
	let result = match self
		.services
		.offline_device_cleanup
		.run_once(threshold_override, user)
		.await
	{
		Ok(r) => r,
		Err(e) => {
			return write!(self, "错误：{e}").await;
		},
	};

	// 格式化输出（需求 5.2，设计文档 run 命令输出格式）
	let elapsed = pretty(Duration::from_millis(result.elapsed_ms));
	write!(
		self,
		"扫描完成：\n  扫描用户数：{}\n  识别离线设备：{}\n  实际注销设备：{}\n  耗时：{}",
		result.users_scanned,
		result.devices_found,
		result.devices_removed,
		elapsed,
	)
	.await?;

	// 若被中断则附加标注（需求 5.6）
	if result.interrupted {
		write!(
			self,
			"\n（已中断：服务器关闭信号触发，结果为部分统计）"
		)
		.await?;
	}

	Ok(())
}

/// 查看离线设备自动注销功能的配置与统计信息。
#[admin_command]
pub(super) async fn offline_device_cleanup_status(&self) -> Result {
	let stats = self.services.offline_device_cleanup.current_stats();
	let config = &self.services.config;

	// 格式化 threshold（需求 6.1）
	let threshold_pretty = parse_duration(&config.offline_device_cleanup_threshold)
		.map(|d| {
			format!(
				"{} (configured: \"{}\")",
				pretty(d),
				config.offline_device_cleanup_threshold
			)
		})
		.unwrap_or_else(|_| config.offline_device_cleanup_threshold.clone());

	// 格式化 interval
	let interval_pretty = parse_duration(&config.offline_device_cleanup_interval)
		.map(|d| {
			format!(
				"{} (configured: \"{}\")",
				pretty(d),
				config.offline_device_cleanup_interval
			)
		})
		.unwrap_or_else(|_| config.offline_device_cleanup_interval.clone());

	// 格式化上次运行时间
	let last_run = if stats.last_run_ts == 0 {
		"never".to_owned()
	} else {
		rfc2822_from_seconds(stats.last_run_ts)
	};

	// 格式化距今多久（last_run_ts > 0 时显示）
	let last_run_ago = if stats.last_run_ts > 0 {
		use tuwunel_core::utils::time::now;
		let now_secs = now().as_secs() as i64;
		let ago_secs = now_secs.saturating_sub(stats.last_run_ts);
		format!(
			"\n  距上次清理：{} ago",
			pretty(Duration::from_secs(ago_secs as u64))
		)
	} else {
		String::new()
	};

	// 格式化下次运行时间
	let next_run = if !config.offline_device_cleanup_enabled {
		"disabled".to_owned()
	} else if stats.next_run_ts == 0 {
		"unknown".to_owned()
	} else {
		rfc2822_from_seconds(stats.next_run_ts)
	};

	// 格式化上次耗时
	let last_duration = if stats.last_duration_ms == 0 {
		"—".to_owned()
	} else {
		pretty(Duration::from_millis(stats.last_duration_ms))
	};

	write!(
		self,
		"离线设备自动注销状态：\n\
		 \n\
		 配置：\n\
		   启用：{}\n\
		   离线阈值：{}\n\
		   扫描间隔：{}\n\
		 \n\
		 上次运行：{}{}\n\
		   识别离线设备：{}\n\
		   实际注销设备：{}\n\
		   耗时：{}\n\
		 \n\
		 下次运行：{}",
		config.offline_device_cleanup_enabled,
		threshold_pretty,
		interval_pretty,
		last_run,
		last_run_ago,
		stats.last_devices_found,
		stats.last_devices_removed,
		last_duration,
		next_run,
	)
	.await
}
