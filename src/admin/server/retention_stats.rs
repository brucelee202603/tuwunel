use std::sync::atomic::Ordering;

use tuwunel_core::{Result, utils::time::rfc2822_from_seconds};

use crate::admin_command;

/// Column families tracked for retention disk-usage reporting.
const RETENTION_CFS: &[&str] = &[
	"pduid_pdu",
	"eventid_pduid",
	"eventid_outlierpdu",
	"roomid_tscount_pducount",
];

#[admin_command]
pub(super) async fn retention_stats(&self) -> Result {
	let services = self.services;
	let stats = &services.retention.stats;

	let mut report = String::new();

	// ── Column-family disk stats ─────────────────────────────────────────────
	report.push_str("## 列族存储统计\n```\n");
	for cf_name in RETENTION_CFS {
		let map = &services.db[*cf_name];
		let sst = map
			.property("rocksdb.total-sst-files-size")
			.unwrap_or_else(|_| "?".to_owned());
		let live = map
			.property("rocksdb.estimate-live-data-size")
			.unwrap_or_else(|_| "?".to_owned());
		let pending = map
			.property("rocksdb.compaction-pending")
			.unwrap_or_else(|_| "?".to_owned());
		report.push_str(&format!(
			"  {cf_name}: SST文件={sst} 实际数据={live} 待压缩={pending}\n"
		));
	}
	report.push_str("```\n");

	// ── Purge worker run summary ─────────────────────────────────────────────
	let last_run_ts = stats.last_run_ts.load(Ordering::Relaxed);
	let last_run = if last_run_ts == 0 {
		"从未运行".to_owned()
	} else {
		rfc2822_from_seconds(last_run_ts)
	};

	let compact_triggered = stats.last_compact_triggered.load(Ordering::Relaxed);
	let compact_success_line = if compact_triggered {
		format!(
			"\n- 压缩成功：{}",
			stats.last_compact_success.load(Ordering::Relaxed)
		)
	} else {
		String::new()
	};

	report.push_str(&format!(
		"\n## 上次清理任务运行\n\
		 - 运行时间：{last_run}\n\
		 - 已清理消息：{deleted}\n\
		 - 跳过消息：{skipped}\n\
		 - 处理房间数：{rooms}\n\
		 - 批次耗时：{dur}ms\n\
		 - 触发压缩：{ct}{cs}\n",
		deleted = stats.last_deleted_count.load(Ordering::Relaxed),
		skipped = stats.last_skipped_count.load(Ordering::Relaxed),
		rooms = stats.last_rooms_processed.load(Ordering::Relaxed),
		dur = stats.last_batch_duration_ms.load(Ordering::Relaxed),
		ct = compact_triggered,
		cs = compact_success_line,
	));

	// ── Slowest rooms ────────────────────────────────────────────────────────
	let slowest = stats.slowest_rooms.read().await;
	if slowest.is_empty() {
		report.push_str("\n## 耗时最长的房间\n（无数据）\n");
	} else {
		report.push_str("\n## 耗时最长的房间（前3名）\n```\n");
		for (room_id, ms) in slowest.iter() {
			report.push_str(&format!("  {room_id}: {ms}ms\n"));
		}
		report.push_str("```\n");
	}

	write!(self, "{report}").await
}
