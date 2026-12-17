#![cfg(test)]

use clap::Parser;

use crate::{admin::AdminCommand, media::MediaCommand, query::QueryCommand, user::UserCommand};

#[test]
fn get_help_short() { get_help_inner("-h"); }

#[test]
fn get_help_long() { get_help_inner("--help"); }

#[test]
fn get_help_subcommand() { get_help_inner("help"); }

#[test]
fn delete_backups_requires_keep() {
	assert!(
		parse_err(&["argv[0] doesn't matter", "server", "delete-backups"]).contains("KEEP"),
		"deleting every backup must not be the default"
	);
}

#[test]
fn delete_range_requires_direction() {
	assert!(
		parse_err(&["argv[0] doesn't matter", "media", "delete-range", "7d"])
			.contains("--older-than|--newer-than"),
		"a direction flag must be required"
	);
}

#[test]
fn delete_range_rejects_both_directions() {
	assert!(
		parse_err(&[
			"argv[0] doesn't matter",
			"media",
			"delete-range",
			"7d",
			"--older-than",
			"--newer-than",
		])
		.contains("cannot be used with"),
		"the direction flags must be exclusive"
	);
}

#[test]
fn delete_range_accepts_one_direction() {
	for direction in ["--older-than", "-o"] {
		let AdminCommand::Media(MediaCommand::DeleteRange { older_than, newer_than, .. }) =
			parse_ok(&["argv[0] doesn't matter", "media", "delete-range", "7d", direction])
		else {
			panic!("{direction} must parse as a media delete-range command");
		};

		assert!(older_than, "{direction} must select the older-than direction");
		assert!(!newer_than, "{direction} must leave the newer-than direction unset");
	}
}

#[test]
fn query_feds_parse() {
	for survey in ["version", "state", "head"] {
		let command =
			parse_ok(&["argv[0] doesn't matter", "query", "feds", survey, "!room:example.org"]);

		assert!(
			matches!(command, AdminCommand::Query(QueryCommand::Feds(_))),
			"{survey} must parse as a query feds command"
		);
	}
}

#[test]
fn query_feds_event_parse() {
	let command =
		parse_ok(&["argv[0] doesn't matter", "query", "feds", "event", "$event:example.org"]);

	assert!(matches!(command, AdminCommand::Query(QueryCommand::Feds(_))));
}

#[test]
fn query_feds_require_a_room() {
	for survey in ["version", "state", "head"] {
		assert!(
			parse_err(&["argv[0] doesn't matter", "query", "feds", survey]).contains("ROOM"),
			"{survey} must require a room"
		);
	}
}

#[test]
fn query_feds_reject_zero_width() {
	let error = parse_err(&[
		"argv[0] doesn't matter",
		"query",
		"feds",
		"version",
		"!room:example.org",
		"--width",
		"0",
	]);

	assert!(error.contains("invalid value '0'"), "a survey width must be nonzero");
}

fn get_help_inner(input: &str) {
	let error = parse_err(&["argv[0] doesn't matter", input]);

	// Search for a handful of keywords that suggest the help printed properly
	assert!(error.contains("Usage:"));
	assert!(error.contains("Commands:"));
	assert!(error.contains("Options:"));
}

fn parse_err(argv: &[&str]) -> String {
	let Err(error) = AdminCommand::try_parse_from(argv) else {
		panic!("parsing {argv:?} must fail");
	};

	error.to_string()
}

fn parse_ok(argv: &[&str]) -> AdminCommand {
	AdminCommand::try_parse_from(argv)
		.unwrap_or_else(|error| panic!("parsing {argv:?} must succeed: {error}"))
}

#[test]
fn create_users_batch_parse() {
	// 基本用法
	let cmd = parse_ok(&["argv[0] doesn't matter", "user", "create-users-batch", "5"]);
	assert!(
		matches!(cmd, AdminCommand::Users(UserCommand::CreateUsersBatch { num: 5, prefix: None })),
		"create-users-batch 5 must parse correctly"
	);

	// 带前缀
	let cmd =
		parse_ok(&["argv[0] doesn't matter", "user", "create-users-batch", "3", "--prefix", "test"]);
	assert!(
		matches!(cmd, AdminCommand::Users(UserCommand::CreateUsersBatch { num: 3, prefix: Some(_) })),
		"create-users-batch 3 --prefix test must parse correctly"
	);

	// 别名 create-batch
	let cmd = parse_ok(&["argv[0] doesn't matter", "user", "create-batch", "1"]);
	assert!(
		matches!(cmd, AdminCommand::Users(UserCommand::CreateUsersBatch { num: 1, prefix: None })),
		"create-batch alias must work"
	);
}

#[test]
fn create_users_batch_invalid_num() {
	// num 为非数字时应解析失败
	assert!(
		!parse_err(&["argv[0] doesn't matter", "user", "create-users-batch", "abc"]).is_empty(),
		"non-numeric num must fail to parse"
	);
}

// create-users-batch 参数校验测试
// 注意：num 范围（1..=1024）和 prefix 合法性由运行时逻辑校验，而非 clap 层面。
// 以下测试覆盖 clap 解析层面能发现的场景（解析成功但字段值待运行时校验），
// 以及 clap 本身能拒绝的场景（非数字输入）。

#[test]
fn create_users_batch_num_zero_parses_with_value() {
	// num=0 在 clap 层面是合法的 u64（clap 不做范围检查），解析应成功
	// 运行时 create_users_batch 函数会拒绝并返回错误
	let cmd = parse_ok(&["argv[0] doesn't matter", "user", "create-users-batch", "0"]);
	assert!(
		matches!(cmd, AdminCommand::Users(UserCommand::CreateUsersBatch { num: 0, prefix: None })),
		"num=0 should parse successfully at clap level (rejected at runtime)"
	);
}

#[test]
fn create_users_batch_num_over_limit_parses_with_value() {
	// num=1025 在 clap 层面是合法的 u64，解析应成功
	// 运行时 create_users_batch 函数会拒绝并返回错误（超过 1024 上限）
	let cmd = parse_ok(&["argv[0] doesn't matter", "user", "create-users-batch", "1025"]);
	assert!(
		matches!(
			cmd,
			AdminCommand::Users(UserCommand::CreateUsersBatch { num: 1025, prefix: None })
		),
		"num=1025 should parse successfully at clap level (rejected at runtime)"
	);
}

#[test]
fn create_users_batch_prefix_too_long_parses_with_value() {
	// prefix 超过 14 个字符时，clap 层面解析成功，运行时会拒绝
	// 15 个字符的前缀（等于 BATCH_USERNAME_LENGTH - 1）应被运行时拒绝
	let cmd = parse_ok(&[
		"argv[0] doesn't matter",
		"user",
		"create-users-batch",
		"1",
		"--prefix",
		"abcdefghijklmno", // 15 chars
	]);
	assert!(
		matches!(
			cmd,
			AdminCommand::Users(UserCommand::CreateUsersBatch {
				num: 1,
				prefix: Some(ref p)
			}) if p == "abcdefghijklmno"
		),
		"overlong prefix should parse at clap level (rejected at runtime)"
	);
}

#[test]
fn create_users_batch_prefix_with_invalid_chars_parses_with_value() {
	// prefix 含大写字母时，clap 层面解析成功，运行时会拒绝
	let cmd = parse_ok(&[
		"argv[0] doesn't matter",
		"user",
		"create-users-batch",
		"1",
		"--prefix",
		"Test", // 含大写字母，运行时会报错
	]);
	assert!(
		matches!(
			cmd,
			AdminCommand::Users(UserCommand::CreateUsersBatch {
				num: 1,
				prefix: Some(ref p)
			}) if p == "Test"
		),
		"invalid-char prefix should parse at clap level (rejected at runtime)"
	);
}

#[test]
fn create_users_batch_prefix_starting_with_digit_parses_with_value() {
	// prefix 以数字开头时，clap 层面解析成功，运行时会拒绝
	let cmd = parse_ok(&[
		"argv[0] doesn't matter",
		"user",
		"create-users-batch",
		"1",
		"--prefix",
		"1abc", // 首字符为数字，运行时会报错
	]);
	assert!(
		matches!(
			cmd,
			AdminCommand::Users(UserCommand::CreateUsersBatch {
				num: 1,
				prefix: Some(ref p)
			}) if p == "1abc"
		),
		"digit-starting prefix should parse at clap level (rejected at runtime)"
	);
}

#[test]
fn create_users_batch_min_boundary_parses() {
	// num=1（最小合法值）应解析并运行时通过
	let cmd = parse_ok(&["argv[0] doesn't matter", "user", "create-users-batch", "1"]);
	assert!(
		matches!(cmd, AdminCommand::Users(UserCommand::CreateUsersBatch { num: 1, prefix: None })),
		"num=1 (minimum) must parse correctly"
	);
}

#[test]
fn create_users_batch_max_boundary_parses() {
	// num=1024（最大合法值）应解析并运行时通过
	let cmd = parse_ok(&["argv[0] doesn't matter", "user", "create-users-batch", "1024"]);
	assert!(
		matches!(
			cmd,
			AdminCommand::Users(UserCommand::CreateUsersBatch { num: 1024, prefix: None })
		),
		"num=1024 (maximum) must parse correctly"
	);
}

#[test]
fn create_users_batch_valid_prefix_max_length_parses() {
	// prefix 长度为 14（最大合法长度）时应解析成功
	let cmd = parse_ok(&[
		"argv[0] doesn't matter",
		"user",
		"create-users-batch",
		"1",
		"--prefix",
		"abcdefghijklmn", // 14 chars - max valid length
	]);
	assert!(
		matches!(
			cmd,
			AdminCommand::Users(UserCommand::CreateUsersBatch {
				num: 1,
				prefix: Some(ref p)
			}) if p == "abcdefghijklmn"
		),
		"14-char prefix (max valid) must parse correctly"
	);
}

#[test]
fn create_users_batch_float_num_rejected() {
	// num 为浮点数时（如 "1.5"），clap 应拒绝解析
	assert!(
		!parse_err(&["argv[0] doesn't matter", "user", "create-users-batch", "1.5"]).is_empty(),
		"float num must fail to parse"
	);
}

#[test]
fn create_users_batch_negative_num_rejected() {
	// num 为负数时（如 "-1"），clap 应拒绝解析（u64 不接受负数）
	assert!(
		!parse_err(&["argv[0] doesn't matter", "user", "create-users-batch", "-1"]).is_empty(),
		"negative num must fail to parse"
	);
}
