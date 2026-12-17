use ruma::OwnedUserId;
use tuwunel_core::{Err, Result, utils};
use tuwunel_service::users::Register;

use crate::admin_command;

// ── 常量定义 ────────────────────────────────────────────────────────────────

/// 批量创建用户时，随机用户名的总字符长度（含前缀）
const BATCH_USERNAME_LENGTH: usize = 16;

/// 批量创建用户时，自动生成密码的字符长度
const BATCH_PASSWORD_LENGTH: usize = 30;

/// 单次批量创建命令允许创建的最大用户数
const BATCH_MAX_USERS: u64 = 1024;

/// 用户名冲突时的最大重试次数
const BATCH_USERNAME_MAX_RETRIES: usize = 10;

/// 仅含小写字母的字符集，用于生成用户名首字符（确保用户名以字母开头）
const LOWERCASE_ALPHA: &[u8] = b"abcdefghijklmnopqrstuvwxyz";

/// 小写字母 + 数字的字符集，用于生成用户名的其余字符
const LOWERCASE_ALPHANUMERIC: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";

// ── 辅助函数 ────────────────────────────────────────────────────────────────

/// 生成用于批量创建的随机用户名（localpart，不含 `@` 和服务器名）。
///
/// - **无前缀**：生成总长 16 位的用户名，首字符取自 `LOWERCASE_ALPHA`（确保以
///   字母开头），其余 15 位取自 `LOWERCASE_ALPHANUMERIC`（小写字母 + 数字）。
/// - **有前缀**：以 `prefix` 打头，其后用 `LOWERCASE_ALPHANUMERIC` 随机填充至
///   `BATCH_USERNAME_LENGTH` 位。
///
/// 使用 [`tuwunel_core::utils::random_string_from`] 而非 `random_string`，
/// 以确保输出仅含小写字母和数字，符合 Matrix 用户名规范。
fn generate_batch_username(prefix: Option<&str>) -> String {
	match prefix {
		| None => {
			// 首字符：从纯字母集中取 1 个
			let first = utils::random_string_from(LOWERCASE_ALPHA, 1);
			// 剩余 15 位：从字母+数字集中取
			let rest = utils::random_string_from(LOWERCASE_ALPHANUMERIC, BATCH_USERNAME_LENGTH - 1);
			format!("{first}{rest}")
		},
		| Some(p) => {
			// 前缀已占用部分长度，随机填充剩余位数
			let fill_len = BATCH_USERNAME_LENGTH.saturating_sub(p.len());
			let fill = utils::random_string_from(LOWERCASE_ALPHANUMERIC, fill_len);
			format!("{p}{fill}")
		},
	}
}

/// 尝试生成一个在服务器上尚未存在的用户名，最多重试 [`BATCH_USERNAME_MAX_RETRIES`] 次。
///
/// 成功时返回 `(OwnedUserId, username_string)`，重试耗尽后返回错误。
async fn try_generate_unique_username(
	services: &tuwunel_service::Services,
	prefix: Option<&str>,
) -> Result<(OwnedUserId, String)> {
	for _ in 0..BATCH_USERNAME_MAX_RETRIES {
		let username = generate_batch_username(prefix);

		// 尝试将 localpart 解析为完整的 UserId；解析失败则继续重试
		let Ok(user_id) =
			ruma::UserId::parse_with_server_name(&username, services.globals.server_name())
		else {
			continue;
		};

		// 检查该用户是否已存在；不存在则直接返回
		if !services.users.exists(&user_id).await {
			return Ok((user_id, username));
		}
	}

	Err!("Username generation failed after {BATCH_USERNAME_MAX_RETRIES} retries")
}

#[admin_command]
pub(super) async fn create_users_batch(
	&self,
	num: u64,
	prefix: Option<String>,
) -> Result {
	// ── 1. 验证 num 范围 ────────────────────────────────────────────────────
	if num < 1 || num > BATCH_MAX_USERS {
		return Err!("Invalid num: must be between 1 and {BATCH_MAX_USERS}");
	}

	// ── 2. 验证 prefix（如果提供）──────────────────────────────────────────
	if let Some(ref p) = prefix {
		// 不允许空前缀
		if p.is_empty() {
			return Err!("Prefix must not be empty");
		}

		// 长度限制：前缀至少要给随机部分留 1 个字符
		if p.len() >= BATCH_USERNAME_LENGTH - 1 {
			return Err!("Prefix too long: must be less than 15 characters");
		}

		// 首字符必须为 a-z（不能是数字）
		let first_char = p.chars().next().expect("non-empty prefix has a first char");
		if !first_char.is_ascii_lowercase() || first_char.is_ascii_digit() {
			return Err!("Invalid prefix: must start with a lowercase letter (a-z)");
		}

		// 所有字符只能是 a-z 或 0-9
		if let Some(bad) = p.chars().find(|c| !c.is_ascii_lowercase() && !c.is_ascii_digit()) {
			return Err!("Invalid prefix: must contain only lowercase letters and digits (found '{bad}')");
		}
	}

	// ── 3. 批量注册主循环 ──────────────────────────────────────────────────
	let mut successes: Vec<(String, String)> = Vec::new(); // (user_id, password)
	let mut failures: Vec<(usize, String)> = Vec::new(); // (index, error)

	for i in 1..=(num as usize) {
		// 3a. 尝试生成不冲突的用户名
		let (user_id, _username) =
			match try_generate_unique_username(self.services, prefix.as_deref()).await {
				| Ok(v) => v,
				| Err(e) => {
					failures.push((i, e.to_string()));
					continue;
				},
			};

		// 3b. 生成密码
		let password = utils::random_string(BATCH_PASSWORD_LENGTH);

		// 3c. 调用 full_register
		match self
			.services
			.users
			.full_register(Register {
				user_id: Some(&user_id),
				password: Some(&password),
				grant_first_user_admin: false,
				is_guest: false,
				..Default::default()
			})
			.await
		{
			| Ok(()) => successes.push((user_id.to_string(), password)),
			| Err(e) => failures.push((i, e.to_string())),
		}
	}

	// ── 4. 流式写入输出结果 ───────────────────────────────────────────────
	let succeeded = successes.len();
	let failed = failures.len();

	if !successes.is_empty() {
		write!(
			self,
			"Batch created {succeeded} users:\n```\n {:>3}  {:<45}  {}\n",
			"#", "user_id", "password"
		)
		.await?;
		for (i, (user_id, password)) in successes.iter().enumerate() {
			write!(self, " {:>3}  {:<45}  {}\n", i + 1, user_id, password).await?;
		}
		write!(self, "```\n").await?;
	} else {
		write!(self, "Batch user creation completed:\n").await?;
	}

	if !failures.is_empty() {
		write!(self, "Failures:\n").await?;
		for (idx, err) in &failures {
			write!(self, "- User #{idx}: {err}\n").await?;
		}
	}

	write!(
		self,
		"\nSummary: {succeeded} succeeded, {failed} failed.\n\n⚠️ 请及时记录以上凭据并考虑清除本消息，密码以明文形式展示在聊天记录中。"
	)
	.await
}
