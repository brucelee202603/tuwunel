//! 离线设备自动注销服务
//!
//! 周期性扫描所有本地用户设备，识别并注销超过可配置阈值未登录的僵尸设备。
//! Dehydrated Device（MSC3814）在任何情况下均不在注销范围内。

use std::{
	sync::{
		Arc,
		atomic::{AtomicBool, AtomicI64, AtomicU64},
	},
	time::Duration,
};

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

// ── 任务 3.1：CleanupStats 结构体 ─────────────────────────────────────────────

/// Cleanup_Worker 运行时统计，使用原子变量无需加锁。
///
/// 所有字段均可在不持锁的情况下并发读写，适合监控端和 Worker 端同时访问。
pub struct CleanupStats {
	/// 上次完整清理完成的 Unix 时间戳（秒），0 表示从未运行
	pub last_run_ts: AtomicI64,
	/// 上次清理耗时（毫秒）
	pub last_duration_ms: AtomicU64,
	/// 上次识别到的 Offline_Device 数量
	pub last_devices_found: AtomicU64,
	/// 上次实际注销的设备数量（device_exists 通过后的成功注销数）
	pub last_devices_removed: AtomicU64,
	/// 并发防护标志：true 表示扫描正在进行中
	pub is_running: AtomicBool,
	/// 下一次自动清理的预计 Unix 时间戳（秒），0 表示未调度（enabled=false 或从未运行）
	pub next_run_ts: AtomicI64,
}

impl Default for CleanupStats {
	fn default() -> Self {
		Self {
			last_run_ts: AtomicI64::new(0),
			last_duration_ms: AtomicU64::new(0),
			last_devices_found: AtomicU64::new(0),
			last_devices_removed: AtomicU64::new(0),
			is_running: AtomicBool::new(false),
			next_run_ts: AtomicI64::new(0),
		}
	}
}

// ── 任务 3.2：ScanConfig、ScanResult、CleanupStatsSnapshot、Service 结构体 ────

/// 单次扫描使用的参数快照，避免热重载在扫描中途改变行为。
///
/// 在扫描开始时从当前配置复制一份，整个扫描过程使用此快照。
struct ScanConfig {
	/// 离线阈值时长
	threshold: Duration,
	/// `last_seen_ts` 为 `None` 的设备是否跳过（`true` 时保守跳过）
	skip_unknown_last_seen: bool,
	/// 截止时间戳（毫秒）：`now_ms - threshold_ms`；`last_seen_ts < cutoff_ms` 即视为离线
	cutoff_ms: u64,
	/// 两次自动扫描之间的间隔
	interval: Duration,
}

/// 一次扫描任务的执行结果，由 `run_once` 和 Admin 命令使用。
#[derive(Clone, Copy, Debug, Default)]
pub struct ScanResult {
	/// 本次扫描遍历的本地用户数
	pub users_scanned: u64,
	/// 识别到的 Offline_Device 数量
	pub devices_found: u64,
	/// 实际成功注销的设备数量
	pub devices_removed: u64,
	/// 本次扫描总耗时（毫秒）
	pub elapsed_ms: u64,
	/// 是否被关闭信号中断（`true` 时结果为部分统计）
	pub interrupted: bool,
}

/// `CleanupStats` 的不可变快照，供 `current_stats()` 无锁返回。
///
/// 字段类型均为普通值类型，与 `CleanupStats` 中的原子字段一一对应。
#[derive(Clone, Copy, Debug, Default)]
pub struct CleanupStatsSnapshot {
	/// 上次完整清理完成的 Unix 时间戳（秒），0 表示从未运行
	pub last_run_ts: i64,
	/// 上次清理耗时（毫秒）
	pub last_duration_ms: u64,
	/// 上次识别到的 Offline_Device 数量
	pub last_devices_found: u64,
	/// 上次实际注销的设备数量
	pub last_devices_removed: u64,
	/// 当前是否有扫描任务正在进行
	pub is_running: bool,
	/// 下一次自动清理的预计 Unix 时间戳（秒），0 表示未调度
	pub next_run_ts: i64,
}

/// 离线设备自动注销服务。
///
/// 实现 `crate::Service` trait，由服务管理器自动 spawn worker goroutine，
/// 并通过 `interrupt()` 实现优雅关闭。
pub struct Service {
	/// 共享服务引用，用于访问 users、config、server 等依赖
	services: Arc<crate::services::OnceServices>,
	/// Worker 运行时统计，供监控端无锁读取
	pub stats: Arc<CleanupStats>,
	/// 优雅关闭令牌：调用 `self.shutdown.cancel()` 通知 worker 停止
	shutdown: CancellationToken,
}

// ── 任务 3.3：is_offline_device 纯函数 ────────────────────────────────────────

/// 判断设备是否应被注销（纯函数，无 I/O，无服务访问，便于属性测试）。
///
/// # 参数
/// - `last_seen_ms`：设备最后活跃时间戳（毫秒），`None` 表示数据库中无记录
/// - `config`：本次扫描使用的参数快照
///
/// # 返回值
/// - `true`：设备应被注销
/// - `false`：设备应被保留
///
/// # 行为说明
/// - `None` + `skip_unknown_last_seen=true` → `false`（保守跳过，不注销未知设备）
/// - `None` + `skip_unknown_last_seen=false` → `true`（视为离线，注销）
/// - `Some(ts)` → `ts < config.cutoff_ms`（最后活跃时间早于截止时间戳则为离线）
fn is_offline_device(last_seen_ms: Option<u64>, config: &ScanConfig) -> bool {
	match last_seen_ms {
		None => !config.skip_unknown_last_seen,
		Some(ts) => ts < config.cutoff_ms,
	}
}

// ── 任务 4.1：scan_and_cleanup 核心扫描逻辑 ───────────────────────────────────

impl Service {
	/// 执行一次完整的离线设备扫描与注销流程。
	///
	/// # 并发防护
	/// 若扫描任务已在进行中（`is_running=true`），立即返回错误。
	/// 使用 RAII guard 确保退出时（含 panic）重置 `is_running=false`。
	///
	/// # 关闭信号
	/// 每处理完一个用户后检查关闭信号；收到信号则停止并设 `interrupted=true`。
	async fn scan_and_cleanup(&self, config: ScanConfig) -> tuwunel_core::Result<ScanResult> {
		use std::sync::atomic::Ordering;
		use futures::StreamExt;
		use tuwunel_core::info;
		use tuwunel_core::utils::time::now;

		// ── 并发防护：CAS false -> true ──────────────────────────────────────
		self.stats
			.is_running
			.compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
			.map_err(|_| tuwunel_core::err!("注销任务正在运行中，请稍后重试"))?;

		// RAII guard：退出时（含 panic）自动重置 is_running=false
		struct RunGuard<'a>(&'a AtomicBool);
		impl Drop for RunGuard<'_> {
			fn drop(&mut self) {
				self.0.store(false, Ordering::Release);
			}
		}
		let _guard = RunGuard(&self.stats.is_running);

		// ── 扫描开始 ─────────────────────────────────────────────────────────
		let start = now();
		let start_ms = u64::try_from(start.as_millis()).unwrap_or(u64::MAX);

		info!(
			cutoff_ms = config.cutoff_ms,
			threshold_secs = config.threshold.as_secs(),
			"开始离线设备扫描"
		);

		let mut users_scanned: u64 = 0;
		let mut devices_found: u64 = 0;
		let mut devices_removed: u64 = 0;
		let mut interrupted = false;

		// ── 流式遍历本地用户 ─────────────────────────────────────────────────
		let mut user_stream = std::pin::pin!(self.services.users.list_local_users());

		'user_loop: loop {
			// 每次用户迭代前检查关闭信号
			tokio::select! {
				biased;
				() = self.services.server.until_shutdown() => {
					info!(
						users_scanned,
						devices_removed,
						"离线设备扫描被关闭信号中断"
					);
					interrupted = true;
					break 'user_loop;
				},
				() = self.shutdown.cancelled() => {
					info!(
						users_scanned,
						devices_removed,
						"离线设备扫描被中断信号取消"
					);
					interrupted = true;
					break 'user_loop;
				},
				user_opt = user_stream.next() => {
					let user_id = match user_opt {
						Some(uid) => uid,
						None => break 'user_loop,
					};

					let (found, removed) =
						self.process_user_devices(user_id, &config).await;
					devices_found = devices_found.saturating_add(found);
					devices_removed = devices_removed.saturating_add(removed);
					users_scanned += 1;
				},
			}
		}

		// ── 计算耗时 ──────────────────────────────────────────────────────────
		let elapsed = now();
		let elapsed_ms = u64::try_from(
			elapsed.as_millis().saturating_sub(u128::from(start_ms)),
		)
		.unwrap_or(u64::MAX);

		info!(
			users_scanned,
			devices_found,
			devices_removed,
			elapsed_ms,
			interrupted,
			"离线设备扫描完成"
		);

		// ── 更新统计字段（Relaxed ordering）──────────────────────────────────
		let now_secs = i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX);
		let interval_secs = i64::try_from(config.interval.as_secs()).unwrap_or(i64::MAX);

		self.stats.last_run_ts.store(now_secs, Ordering::Relaxed);
		self.stats.last_duration_ms.store(elapsed_ms, Ordering::Relaxed);
		self.stats.last_devices_found.store(devices_found, Ordering::Relaxed);
		self.stats.last_devices_removed.store(devices_removed, Ordering::Relaxed);
		self.stats.next_run_ts.store(
			now_secs.saturating_add(interval_secs),
			Ordering::Relaxed,
		);

		Ok(ScanResult {
			users_scanned,
			devices_found,
			devices_removed,
			elapsed_ms,
			interrupted,
		})
	}

	/// 处理单个用户的所有设备，识别并注销离线设备（Fix 4：提取公共逻辑）。
	///
	/// 返回 `(devices_found, devices_removed)`。
	async fn process_user_devices(
		&self,
		user_id: &ruma::UserId,
		config: &ScanConfig,
	) -> (u64, u64) {
		use futures::StreamExt;
		use tuwunel_core::info;

		let dd_id = self
			.services
			.users
			.get_dehydrated_device_id(user_id)
			.await
			.ok();

		let mut device_stream = std::pin::pin!(
			self.services.users.all_devices_metadata(user_id)
		);

		let mut devices_found: u64 = 0;
		let mut devices_removed: u64 = 0;

		while let Some(device) = device_stream.next().await {
			// 跳过 Dehydrated Device
			if dd_id.as_deref() == Some(device.device_id.as_ref()) {
				continue;
			}

			// 将 MilliSecondsSinceUnixEpoch 转换为 u64 毫秒
			let last_seen_ms = device.last_seen_ts.map(|ts| u64::from(ts.get()));

			// 判断是否为离线设备
			if !is_offline_device(last_seen_ms, config) {
				continue;
			}

			devices_found += 1;

			// 幂等性保护：先检查设备是否仍然存在
			if !self
				.services
				.users
				.device_exists(user_id, &device.device_id)
				.await
			{
				continue;
			}

			// 注销设备
			self.services
				.users
				.remove_device(user_id, &device.device_id)
				.await;

			devices_removed += 1;
			info!(
				user_id = %user_id,
				device_id = %device.device_id,
				?last_seen_ms,
				"已注销离线设备"
			);
		}

		(devices_found, devices_removed)
	}
}

// ── 任务 4.2：run_once、scan_single_user、current_stats ──────────────────────

impl Service {
	/// 手动触发一次完整扫描，供 Admin 命令调用。
	///
	/// - `threshold_override`：若提供则覆盖配置中的 threshold（仅本次有效）
	/// - `user_filter`：若提供则只扫描该用户
	pub async fn run_once(
		&self,
		threshold_override: Option<Duration>,
		user_filter: Option<ruma::OwnedUserId>,
	) -> tuwunel_core::Result<ScanResult> {
		use tuwunel_core::utils::time::{now_millis, parse_duration};

		let threshold = if let Some(t) = threshold_override {
			t
		} else {
			parse_duration(&self.services.config.offline_device_cleanup_threshold)
				.unwrap_or(Duration::from_secs(30 * 24 * 3600))
		};

		let interval = parse_duration(&self.services.config.offline_device_cleanup_interval)
			.unwrap_or(Duration::from_secs(86400));

		let now_ms = now_millis();
		let threshold_ms = u64::try_from(threshold.as_millis()).unwrap_or(u64::MAX);
		let cutoff_ms = now_ms.saturating_sub(threshold_ms);

		let config = ScanConfig {
			threshold,
			skip_unknown_last_seen: self
				.services
				.config
				.offline_device_cleanup_skip_unknown_last_seen,
			cutoff_ms,
			interval,
		};

		// 若指定了用户过滤，只注销该用户
		if let Some(ref uid) = user_filter {
			self.scan_single_user(uid, &config).await
		} else {
			self.scan_and_cleanup(config).await
		}
	}

	/// 只扫描并注销单个用户的离线设备，供 `run_once(user_filter=Some(...))` 调用。
	async fn scan_single_user(
		&self,
		user_id: &ruma::UserId,
		config: &ScanConfig,
	) -> tuwunel_core::Result<ScanResult> {
		use std::sync::atomic::Ordering;

		use tuwunel_core::utils::time::now;

		self.stats
			.is_running
			.compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
			.map_err(|_| tuwunel_core::err!("注销任务正在运行中，请稍后重试"))?;

		struct RunGuard<'a>(&'a AtomicBool);
		impl Drop for RunGuard<'_> {
			fn drop(&mut self) { self.0.store(false, Ordering::Release); }
		}
		let _guard = RunGuard(&self.stats.is_running);

		let start_ms = u64::try_from(now().as_millis()).unwrap_or(u64::MAX);

		let (devices_found, devices_removed) =
			self.process_user_devices(user_id, config).await;

		let elapsed = now();
		let elapsed_ms = u64::try_from(
			elapsed.as_millis().saturating_sub(u128::from(start_ms)),
		)
		.unwrap_or(u64::MAX);

		// 更新统计字段
		let now_secs = i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX);
		let interval_secs = i64::try_from(config.interval.as_secs()).unwrap_or(i64::MAX);

		self.stats.last_run_ts.store(now_secs, Ordering::Relaxed);
		self.stats.last_duration_ms.store(elapsed_ms, Ordering::Relaxed);
		self.stats.last_devices_found.store(devices_found, Ordering::Relaxed);
		self.stats.last_devices_removed.store(devices_removed, Ordering::Relaxed);
		self.stats.next_run_ts.store(
			now_secs.saturating_add(interval_secs),
			Ordering::Relaxed,
		);

		Ok(ScanResult {
			users_scanned: 1,
			devices_found,
			devices_removed,
			elapsed_ms,
			interrupted: false,
		})
	}

	/// 无锁读取当前统计数据快照，供 Admin status 命令调用。
	pub fn current_stats(&self) -> CleanupStatsSnapshot {
		use std::sync::atomic::Ordering;

		CleanupStatsSnapshot {
			last_run_ts: self.stats.last_run_ts.load(Ordering::Relaxed),
			last_duration_ms: self.stats.last_duration_ms.load(Ordering::Relaxed),
			last_devices_found: self.stats.last_devices_found.load(Ordering::Relaxed),
			last_devices_removed: self.stats.last_devices_removed.load(Ordering::Relaxed),
			is_running: self.stats.is_running.load(Ordering::Relaxed),
			next_run_ts: self.stats.next_run_ts.load(Ordering::Relaxed),
		}
	}
}

// ── 任务 5.1：crate::Service trait 实现 ──────────────────────────────────────

#[async_trait]
impl crate::Service for Service {
	fn build(args: &crate::Args<'_>) -> tuwunel_core::Result<Arc<Self>>
	where
		Self: Sized,
	{
		use tuwunel_core::utils::time::parse_duration;

		// 1. 验证 threshold 可解析（双重保险，check() 已验证过一次）
		// 注意：build() 阶段 OnceServices 尚未初始化，必须通过 args.server.config 访问配置，
		// 不能通过 args.services.config（会触发 once_services panic）
		let _ = parse_duration(&args.server.config.offline_device_cleanup_threshold)
			.map_err(|e| tuwunel_core::err!(Config("offline_device_cleanup_threshold", "{e}")))?;

		// 2. 验证 interval 可解析
		let _ = parse_duration(&args.server.config.offline_device_cleanup_interval)
			.map_err(|e| tuwunel_core::err!(Config("offline_device_cleanup_interval", "{e}")))?;

		// 3. 若 threshold < 1h 输出 warn（与 check 中的行为一致）
		if let Ok(threshold) =
			parse_duration(&args.server.config.offline_device_cleanup_threshold)
		{
			if threshold < Duration::from_secs(3600) {
				tuwunel_core::warn!(
					"offline_device_cleanup_threshold is less than 1 hour; \
					 active devices may be logged out"
				);
			}
		}

		Ok(Arc::new(Self {
			services: args.services.clone(),
			stats: Arc::new(CleanupStats::default()),
			shutdown: CancellationToken::new(),
		}))
	}

	async fn worker(self: Arc<Self>) -> tuwunel_core::Result<()> {
		use tuwunel_core::utils::time::{now_millis, parse_duration};

		loop {
			let enabled = self.services.config.offline_device_cleanup_enabled;
			let interval =
				parse_duration(&self.services.config.offline_device_cleanup_interval)
					.unwrap_or(Duration::from_secs(86400));

			if enabled {
				let threshold =
					parse_duration(&self.services.config.offline_device_cleanup_threshold)
						.unwrap_or(Duration::from_secs(30 * 24 * 3600));
				let now_ms = now_millis();
				let threshold_ms =
					u64::try_from(threshold.as_millis()).unwrap_or(u64::MAX);
				let cutoff_ms = now_ms.saturating_sub(threshold_ms);

				let config = ScanConfig {
					threshold,
					skip_unknown_last_seen: self
						.services
						.config
						.offline_device_cleanup_skip_unknown_last_seen,
					cutoff_ms,
					interval,
				};

				// 忽略并发冲突错误（Admin run 可能已在运行）
				let _ = self.scan_and_cleanup(config).await;
			}

			tokio::select! {
				biased;
				// until_shutdown()：框架级关闭信号（如 SIGTERM），触发来自服务管理器
				// shutdown.cancelled()：服务级中断信号，由 interrupt() 或测试代码触发
				// 两者独立：框架 shutdown 不会调用 interrupt()，interrupt() 也不会触发框架 shutdown
				() = self.services.server.until_shutdown() => break,
				() = self.shutdown.cancelled() => break,
				() = tokio::time::sleep(interval) => {},
			}
		}

		Ok(())
	}

	async fn interrupt(&self) { self.shutdown.cancel(); }

	fn name(&self) -> &str { crate::service::make_name(std::module_path!()) }
}

#[cfg(test)]
mod tests {
	use std::time::Duration;

	use proptest::prelude::*;

	use super::{ScanConfig, is_offline_device};

	// Feature: to-device-offline-cleanup, Property 1: 离线判定单调性
	// Validates: Requirements 2.2, 2.6
	proptest! {
		#[test]
		fn prop_offline_detection_monotone(
			last_seen_ms in 0u64..=u64::MAX / 2,
			threshold_secs in 1u64..=365u64 * 24 * 3600,
			now_ms in (u64::MAX / 2)..=u64::MAX,
		) {
			let threshold_ms = threshold_secs.saturating_mul(1000);
			let cutoff_ms = now_ms.saturating_sub(threshold_ms);
			let config = ScanConfig {
				threshold: Duration::from_secs(threshold_secs),
				skip_unknown_last_seen: false,
				cutoff_ms,
				interval: Duration::from_secs(86400),
			};
			let result = is_offline_device(Some(last_seen_ms), &config);
			let expected = last_seen_ms < cutoff_ms;
			prop_assert_eq!(result, expected);
		}
	}

	// Feature: to-device-offline-cleanup, Property 2: parse_duration 拒绝无效输入
	// Validates: Requirements 1.2, 1.3
	proptest! {
		#[test]
		fn prop_parse_duration_rejects_invalid(
			s in "[^0-9a-zA-Z]{1,20}",
		) {
			use tuwunel_core::utils::time::parse_duration;
			prop_assert!(parse_duration(&s).is_err());
		}
	}

	// Feature: to-device-offline-cleanup, Property 3: 注销幂等性（纯内存模拟）
	// Validates: Requirements 7.1, 3.4
	proptest! {
		#[test]
		fn prop_cleanup_idempotent(
			devices in proptest::collection::vec(
				proptest::option::of(0u64..u64::MAX),
				0..20_usize,
			),
		) {
			let config = ScanConfig {
				threshold: Duration::from_secs(86400),
				skip_unknown_last_seen: true,
				cutoff_ms: u64::MAX / 2,
				interval: Duration::from_secs(86400),
			};

			// 执行一次清理
			let mut state_once: Vec<Option<u64>> = devices.clone();
			state_once.retain(|ts| !is_offline_device(*ts, &config));

			// 对已清理的结果再执行一次（幂等性：结果应不变）
			let before_second = state_once.clone();
			state_once.retain(|ts| !is_offline_device(*ts, &config));
			prop_assert_eq!(&state_once, &before_second);

			// 执行两次 vs 执行一次，结果应相同
			let mut state_twice: Vec<Option<u64>> = devices.clone();
			state_twice.retain(|ts| !is_offline_device(*ts, &config));
			state_twice.retain(|ts| !is_offline_device(*ts, &config));
			prop_assert_eq!(state_once, state_twice);
		}
	}
}
