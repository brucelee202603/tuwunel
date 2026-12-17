use tuwunel_core::{Result, warn};

use crate::admin_command;

#[admin_command]
pub(super) async fn cleanup_now(&self) -> Result {
	let config = &self.services.server.config;

	// Must have at least one lifetime configured (Req 11.5)
	if config.media_retention_local_media_lifetime.is_none()
		&& config.media_retention_remote_media_lifetime.is_none()
	{
		return self
			.write_str(
				"错误: 未配置任何媒体保留策略，无法执行清理。\n\
				 请在配置文件中设置 `media_retention_local_media_lifetime` 或 \
				 `media_retention_remote_media_lifetime`。",
			)
			.await;
	}

	// Warn if auto-cleanup is disabled (Req 11.3 — manual trigger still runs)
	if !config.media_retention_enabled {
		warn!(
			"media cleanup-now triggered while media_retention_enabled = false; \
			 manual trigger proceeds regardless"
		);
	}

	// H-1: run all three cleanup phases, mirroring the automatic worker.
	let result = self.services.media.run_retention_cycle_once().await;

	// H-1: URL preview GC (only when feature is compiled in)
	#[cfg(feature = "url_preview")]
	self.services.media.run_url_preview_gc().await;

	// H-1: Pending MXC expiry cleanup
	self.services.media.run_pending_cleanup().await;

	// Read pending_deleted written by run_pending_cleanup so we can include it in
	// the summary output.
	let pending_deleted = self
		.services
		.media
		.cleanup_stats
		.last_pending_deleted
		.load(std::sync::atomic::Ordering::Relaxed);

	// H-2 / M-1: show avatar_spared and protected_skipped separately;
	// show compact_success alongside compact_triggered.
	let output = format!(
		"### 媒体清理完成\n\n\
		 - 本地媒体删除: {}\n\
		 - 远程媒体删除: {}\n\
		 - Pending MXC 删除: {}\n\
		 - Avatar 白名单跳过: {}\n\
		 - 显式保护跳过: {}\n\
		 - 触发 Compaction: {} (成功: {})\n\
		 - 耗时: {} ms",
		result.local_deleted,
		result.remote_deleted,
		pending_deleted,
		result.avatar_spared,
		result.protected_skipped,
		result.compact_triggered,
		result.compact_success,
		result.duration_ms,
	);

	self.write_str(&output).await
}
