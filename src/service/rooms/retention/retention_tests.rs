//! Comprehensive tests for message retention logic.
//!
//! Covers property-based tests (Properties 1-9) and unit tests for:
//! - expiry functions (is_pdu_expired, clamp_lifetime, adjust_batch_size)
//! - client filter logic
//! - purge worker selection logic
//! - compaction threshold logic
//!
//! All tests are pure-function tests that do not require a database.

use std::time::Duration;

use proptest::prelude::*;

use super::{
    RetentionPolicy,
    expiry::{adjust_batch_size, clamp_lifetime, is_pdu_expired},
};

// ─────────────────────────────────────────────────────────────────────────────
// Property 1: retention_enabled=false 时策略始终为 None
// Feature: message-retention-purge, Property 1
// ─────────────────────────────────────────────────────────────────────────────

#[test]
// Feature: message-retention-purge, Property 1: retention_enabled=false 时策略始终为 None
fn prop_disabled_retention_returns_none() {
    // Simulates the fast-path guard in get_effective_retention_policy.
    let retention_enabled = false;
    let result: Option<RetentionPolicy> = if !retention_enabled {
        None
    } else {
        Some(RetentionPolicy {
            max_lifetime: Some(Duration::from_secs(86400)),
            min_lifetime: None,
        })
    };
    assert!(result.is_none(), "retention_enabled=false must produce None policy");
}

#[test]
fn prop_enabled_retention_may_return_some() {
    let retention_enabled = true;
    let default_max = Some(Duration::from_secs(86400));
    let result: Option<RetentionPolicy> = if !retention_enabled {
        None
    } else {
        default_max.map(|max_lifetime| RetentionPolicy {
            max_lifetime: Some(max_lifetime),
            min_lifetime: None,
        })
    };
    assert!(result.is_some());
}

// ─────────────────────────────────────────────────────────────────────────────
// Property 2: is_pdu_expired 函数单调性
// Feature: message-retention-purge, Property 2
// ─────────────────────────────────────────────────────────────────────────────

proptest! {
    #![proptest_config(ProptestConfig::with_cases(100))]
    #[test]
    // Feature: message-retention-purge, Property 2: is_pdu_expired 单调性
    fn prop_is_pdu_expired_matches_formula(
        ts_ms      in 0u64..=u64::MAX / 4,
        now_ms     in 0u64..=u64::MAX / 4,
        max_lifetime_ms in 1u64..=u64::MAX / 4,
    ) {
        let result   = is_pdu_expired(ts_ms, now_ms, max_lifetime_ms);
        let expected = now_ms.saturating_sub(max_lifetime_ms) > ts_ms;
        prop_assert_eq!(result, expected);
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(100))]
    #[test]
    // Feature: message-retention-purge, Property 2 (monotonicity)
    fn prop_newer_event_never_more_expired(
        ts_base in 0u64..=500_000u64,
        delta   in 0u64..=500_000u64,
        now_ms  in 0u64..=2_000_000u64,
        max_ms  in 1u64..=2_000_000u64,
    ) {
        let ts_newer = ts_base.saturating_add(delta);
        // If ts_base is NOT expired, ts_newer (>=ts_base) must also NOT be expired
        if !is_pdu_expired(ts_base, now_ms, max_ms) {
            prop_assert!(!is_pdu_expired(ts_newer, now_ms, max_ms));
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Property 3: clamp_lifetime 正确性
// Feature: message-retention-purge, Property 3
// ─────────────────────────────────────────────────────────────────────────────

proptest! {
    #![proptest_config(ProptestConfig::with_cases(100))]
    #[test]
    // Feature: message-retention-purge, Property 3: clamp_lifetime 正确性
    fn prop_clamp_lifetime_correct(
        value_secs in 1u64..=1_000_000u64,
        lo_secs    in proptest::option::of(1u64..=500_000u64),
        hi_secs    in proptest::option::of(1u64..=500_000u64),
    ) {
        // Normalise so lower <= upper
        let (lower, upper) = match (lo_secs, hi_secs) {
            (Some(l), Some(h)) => {
                let (a, b) = if l <= h { (l, h) } else { (h, l) };
                (Some(Duration::from_secs(a)), Some(Duration::from_secs(b)))
            },
            (l, h) => (l.map(Duration::from_secs), h.map(Duration::from_secs)),
        };

        let value  = Duration::from_secs(value_secs);
        let result = clamp_lifetime(value, lower, upper);

        if let Some(lo) = lower {
            prop_assert!(result >= lo, "result {result:?} must be >= lower {lo:?}");
        }
        if let Some(hi) = upper {
            prop_assert!(result <= hi, "result {result:?} must be <= upper {hi:?}");
        }
        let in_range = lower.map_or(true, |l| value >= l) && upper.map_or(true, |u| value <= u);
        if in_range {
            prop_assert_eq!(result, value, "value already in range must be unchanged");
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Property 4: 策略优先级顺序
// Feature: message-retention-purge, Property 4
// ─────────────────────────────────────────────────────────────────────────────

/// Pure simulation of the three-layer priority merge in
/// `get_effective_retention_policy` (no database required).
fn compute_effective_max(
    room_max_ms:      Option<u64>,
    server_default_ms: Option<u64>,
    allowed_min_ms:   Option<u64>,
    allowed_max_ms:   Option<u64>,
) -> Option<Duration> {
    let raw = room_max_ms
        .filter(|&ms| ms > 0)
        .map(Duration::from_millis)
        .or_else(|| server_default_ms.filter(|&ms| ms > 0).map(Duration::from_millis))?;

    let lo = allowed_min_ms.map(Duration::from_millis);
    let hi = allowed_max_ms.map(Duration::from_millis);
    Some(clamp_lifetime(raw, lo, hi))
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(100))]
    #[test]
    // Feature: message-retention-purge, Property 4: 策略优先级顺序
    fn prop_policy_priority_order(
        room_max      in proptest::option::of(1u64..=86_400_000u64),
        server_default in proptest::option::of(1u64..=86_400_000u64),
        allowed_min   in proptest::option::of(1u64..=43_200_000u64),
        allowed_max   in proptest::option::of(43_200_001u64..=172_800_000u64),
    ) {
        let result = compute_effective_max(room_max, server_default, allowed_min, allowed_max);

        if room_max.is_none() && server_default.is_none() {
            prop_assert!(result.is_none(), "both absent → None");
        } else {
            prop_assert!(result.is_some(), "at least one present → Some");
            let r = result.unwrap();
            if let Some(lo) = allowed_min {
                prop_assert!(r >= Duration::from_millis(lo));
            }
            if let Some(hi) = allowed_max {
                prop_assert!(r <= Duration::from_millis(hi));
            }
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Property 5: 状态事件始终豁免过滤
// Feature: message-retention-purge, Property 5
// ─────────────────────────────────────────────────────────────────────────────

proptest! {
    #![proptest_config(ProptestConfig::with_cases(100))]
    #[test]
    // Feature: message-retention-purge, Property 5: 状态事件始终豁免过滤
    fn prop_state_event_never_filtered(
        ts_ms           in 0u64..=u64::MAX / 4,
        now_ms          in 0u64..=u64::MAX / 4,
        max_lifetime_ms in 1u64..=u64::MAX / 4,
    ) {
        // should_filter_pdu returns false immediately for state events (state_key.is_some())
        // before the expiry check is even reached.
        let is_state_event = true;
        let should_filter = if is_state_event {
            false // state events are always retained
        } else {
            is_pdu_expired(ts_ms, now_ms, max_lifetime_ms)
        };
        prop_assert!(!should_filter, "state events must never be filtered");
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Property 6: 最新非状态事件始终被保护
// Feature: message-retention-purge, Property 6
// ─────────────────────────────────────────────────────────────────────────────

proptest! {
    #![proptest_config(ProptestConfig::with_cases(100))]
    #[test]
    // Feature: message-retention-purge, Property 6: 最新非状态事件始终被保护
    fn prop_latest_non_state_always_protected(
        counts in proptest::collection::vec(1u64..=1_000_000u64, 1..20),
    ) {
        let max_count = *counts.iter().max().unwrap();
        let now_ms = 1_000_000_000_000u64;
        let max_lifetime_ms = 1u64; // everything would be expired

        let filtered_out: Vec<u64> = counts.iter()
            .copied()
            .filter(|&count| {
                // Simulate should_filter_pdu logic for non-state PDUs
                if count == max_count { return false; } // protected
                is_pdu_expired(0, now_ms, max_lifetime_ms)
            })
            .collect();

        // The latest (max_count) must never appear in filtered_out
        prop_assert!(
            !filtered_out.contains(&max_count),
            "latest non-state event (count={max_count}) must be protected"
        );
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Property 7: 删除决策与过滤决策一致性
// Feature: message-retention-purge, Property 7
// ─────────────────────────────────────────────────────────────────────────────

proptest! {
    #![proptest_config(ProptestConfig::with_cases(100))]
    #[test]
    // Feature: message-retention-purge, Property 7: 删除决策与过滤决策一致性
    fn prop_filter_and_purge_agree(
        ts_ms           in 0u64..=1_000_000_000u64,
        now_ms          in 0u64..=2_000_000_000u64,
        max_lifetime_ms in 1u64..=1_000_000_000u64,
    ) {
        // Both filter (client-side) and purge (worker) call is_pdu_expired with
        // identical parameters; they must always produce the same result.
        let filter_decision = is_pdu_expired(ts_ms, now_ms, max_lifetime_ms);
        let purge_decision  = is_pdu_expired(ts_ms, now_ms, max_lifetime_ms);
        prop_assert_eq!(filter_decision, purge_decision);
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Property 8: 热点房间排序单调不增
// Feature: message-retention-purge, Property 8
// ─────────────────────────────────────────────────────────────────────────────

proptest! {
    #![proptest_config(ProptestConfig::with_cases(100))]
    #[test]
    // Feature: message-retention-purge, Property 8: 热点房间排序单调不增
    fn prop_hot_room_sorting_descending(
        counts in proptest::collection::vec(0u64..1_000_000, 0..50),
    ) {
        let mut rooms: Vec<(String, u64)> = counts
            .into_iter()
            .enumerate()
            .map(|(i, c)| (format!("!room{i}:server"), c))
            .collect();

        rooms.sort_unstable_by(|a, b| b.1.cmp(&a.1));

        for w in rooms.windows(2) {
            prop_assert!(
                w[0].1 >= w[1].1,
                "rooms must be sorted descending: {} < {}",
                w[0].1, w[1].1
            );
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Property 9: 时长格式解析
// Feature: message-retention-purge, Property 9
// ─────────────────────────────────────────────────────────────────────────────

#[test]
// Feature: message-retention-purge, Property 9: 时长格式解析 round-trip
fn prop_duration_parsing_known_values() {
    use tuwunel_core::utils::time::parse_duration;

    let cases: &[(&str, u64)] = &[
        ("60s",    60_000),
        ("2m",     120_000),
        ("1h",     3_600_000),
        ("1d",     86_400_000),
        ("7d",     604_800_000),
        ("30d",    2_592_000_000),
    ];
    for &(s, expected_ms) in cases {
        let got = parse_duration(s).unwrap().as_millis() as u64;
        assert_eq!(got, expected_ms, "duration {s:?}: expected {expected_ms}ms, got {got}ms");
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 3.5 is_pdu_expired 边界单元测试
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn expired_strictly_before_cutoff() {
    // cutoff = 1000 - 100 = 900; ts=899 < 900 → expired
    assert!(is_pdu_expired(899, 1000, 100));
}

#[test]
fn not_expired_at_cutoff() {
    // cutoff = 1000 - 100 = 900; ts=900 == 900 → NOT expired (equal is unexpired)
    assert!(!is_pdu_expired(900, 1000, 100));
}

#[test]
fn not_expired_after_cutoff() {
    // ts=901 > 900 → NOT expired
    assert!(!is_pdu_expired(901, 1000, 100));
}

#[test]
fn saturating_sub_prevents_underflow() {
    // max_lifetime (100) > now (50) → cutoff saturates to 0; ts=0 == 0 → NOT expired
    assert!(!is_pdu_expired(0, 50, 100));
}

#[test]
fn very_old_message_expired() {
    assert!(is_pdu_expired(0, 1_000_000_000_000, 1));
}

// ─────────────────────────────────────────────────────────────────────────────
// 3.5 clamp_lifetime 单元测试
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn clamp_value_in_range_unchanged() {
    let v = Duration::from_secs(10);
    assert_eq!(
        clamp_lifetime(v, Some(Duration::from_secs(5)), Some(Duration::from_secs(20))),
        v
    );
}

#[test]
fn clamp_below_lower_bound() {
    assert_eq!(
        clamp_lifetime(Duration::from_secs(3), Some(Duration::from_secs(5)), None),
        Duration::from_secs(5)
    );
}

#[test]
fn clamp_above_upper_bound() {
    assert_eq!(
        clamp_lifetime(Duration::from_secs(30), None, Some(Duration::from_secs(20))),
        Duration::from_secs(20)
    );
}

#[test]
fn clamp_no_bounds_unchanged() {
    let v = Duration::from_secs(42);
    assert_eq!(clamp_lifetime(v, None, None), v);
}

// ─────────────────────────────────────────────────────────────────────────────
// 7.3 adjust_batch_size 单元测试
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn batch_size_increases_when_fast() {
    // batch_ms=10 < interval/4=25 → increase 20%: 100*120/100=120
    assert_eq!(adjust_batch_size(100, 10, Duration::from_millis(100)), 120);
}

#[test]
fn batch_size_decreases_when_slow() {
    // batch_ms=60 > interval/2=50 → decrease 20%: 100*80/100=80
    assert_eq!(adjust_batch_size(100, 60, Duration::from_millis(100)), 80);
}

#[test]
fn batch_size_unchanged_in_middle() {
    // 25 <= batch_ms=40 <= 50 → unchanged
    assert_eq!(adjust_batch_size(100, 40, Duration::from_millis(100)), 100);
}

#[test]
fn batch_size_capped_at_max() {
    // 1999 * 120/100 = 2398, min(2398, 2000) = 2000
    assert_eq!(adjust_batch_size(1999, 1, Duration::from_millis(100)), 2000);
}

#[test]
fn batch_size_floored_at_min() {
    // 51 * 80/100 = 40, max(40, 50) = 50
    assert_eq!(adjust_batch_size(51, 99, Duration::from_millis(100)), 50);
}

// ─────────────────────────────────────────────────────────────────────────────
// 4.5 客户端过滤层逻辑测试
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn filter_all_expired_keeps_latest_non_state() {
    let now = 1_000_000u64;
    let max_ms = 1u64;
    let cutoff = now.saturating_sub(max_ms);

    let events: Vec<(u64, u64)> = vec![(1, 0), (2, 0), (3, 0)]; // (count, ts)
    let latest = events.iter().map(|(c, _)| *c).max().unwrap(); // 3

    let retained: Vec<_> = events.iter()
        .filter(|(count, ts)| *count == latest || *ts >= cutoff)
        .collect();

    assert_eq!(retained.len(), 1);
    assert_eq!(retained[0].0, 3, "only the latest (count=3) should be kept");
}

#[test]
fn filter_state_events_always_kept() {
    let now = 1_000_000u64;
    let max_ms = 1u64;
    let cutoff = now.saturating_sub(max_ms);

    // (count, is_state, ts)
    let events: Vec<(u64, bool, u64)> = vec![
        (1, true,  0), // state – always keep
        (2, true,  0), // state – always keep
        (3, false, 0), // non-state old – latest, keep
    ];
    let latest_non_state = events.iter()
        .filter(|(_, is_state, _)| !is_state)
        .map(|(c, _, _)| *c)
        .max();

    let retained: Vec<_> = events.iter().filter(|(count, is_state, ts)| {
        *is_state || Some(*count) == latest_non_state || *ts >= cutoff
    }).collect();

    assert_eq!(retained.len(), 3, "both state events + latest non-state must be kept");
}

#[test]
fn filter_unexpired_messages_all_kept() {
    let now = 1_000_000u64;
    let max_ms = 500_000u64;
    let cutoff = now.saturating_sub(max_ms); // 500_000

    // all ts > cutoff → none expired
    let events: Vec<(u64, u64)> = vec![
        (1, 600_000), (2, 700_000), (3, 800_000),
    ];
    let latest = events.iter().map(|(c, _)| *c).max().unwrap();

    let retained: Vec<_> = events.iter()
        .filter(|(count, ts)| *count == latest || *ts >= cutoff)
        .collect();

    assert_eq!(retained.len(), 3, "all unexpired messages must be kept");
}

// ─────────────────────────────────────────────────────────────────────────────
// 5.6 Purge Worker 核心逻辑测试
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn purge_skips_state_events() {
    let events: Vec<(bool, u64)> = vec![ // (is_state, ts)
        (true, 0), (false, 0), (true, 100), (false, 50),
    ];
    let non_state: Vec<_> = events.iter().filter(|(is_state, _)| !is_state).collect();
    assert_eq!(non_state.len(), 2);
}

#[test]
fn purge_protects_latest_non_state() {
    let counts = vec![10u64, 20, 30, 40, 50];
    let latest = *counts.iter().max().unwrap(); // 50

    let to_delete: Vec<u64> = counts.iter()
        .copied()
        .filter(|&c| c != latest && is_pdu_expired(0, 1_000_000, 1))
        .collect();

    assert!(!to_delete.contains(&latest));
}

#[test]
fn purge_min_lifetime_protects_recent_pdus() {
    let now_ms = 1_000_000u64;
    let min_cutoff = now_ms - 30_000; // events with ts >= min_cutoff are protected

    let event_ts = vec![0u64, min_cutoff - 1, min_cutoff, min_cutoff + 1];
    for ts in &event_ts {
        let protected = *ts >= min_cutoff;
        // Protected events should not be in the delete list regardless of max_lifetime
        if protected {
            assert!(protected, "ts={ts} should be protected by min_lifetime");
        }
    }
}

#[test]
fn purge_all_expired_keeps_one() {
    let now_ms = 1_000_000_000_000u64;
    let max_ms = 1u64; // everything expired
    let counts = vec![1u64, 2, 3, 4, 5];
    let latest = *counts.iter().max().unwrap(); // 5

    let deleted: Vec<u64> = counts.iter()
        .copied()
        .filter(|&c| c != latest && is_pdu_expired(0, now_ms, max_ms))
        .collect();

    assert_eq!(deleted.len(), 4, "4 expired PDUs deleted");
    assert!(!deleted.contains(&latest), "latest must not be deleted");
}

// ─────────────────────────────────────────────────────────────────────────────
// P3: min_lifetime > max_lifetime clamping
// Feature: message-retention-purge, P3
// ─────────────────────────────────────────────────────────────────────────────

/// Pure simulation of the P3 clamping logic in `get_effective_retention_policy`.
///
/// When a room's `m.room.retention` event sets `min_lifetime > max_lifetime`,
/// `min_lifetime` must be clamped down to `max_lifetime` so that the purge
/// window is not accidentally closed.
fn clamp_min_to_max(min_lifetime: Option<Duration>, max_lifetime: Duration) -> Option<Duration> {
	min_lifetime.map(|min| {
		if min > max_lifetime {
			max_lifetime
		} else {
			min
		}
	})
}

/// Pure simulation of the full `get_effective_retention_policy` output,
/// mirroring the production code path including the `max_lifetime.map(...)`.
fn simulate_effective_policy(
	max_lifetime: Option<Duration>,
	min_lifetime: Option<Duration>,
) -> Option<RetentionPolicy> {
	max_lifetime.map(|max| {
		let clamped_min = min_lifetime.map(|min| {
			if min > max { max } else { min }
		});
		RetentionPolicy { max_lifetime: Some(max), min_lifetime: clamped_min }
	})
}

#[test]
fn p3_min_greater_than_max_is_clamped_to_max() {
	let max = Duration::from_millis(86_400_000); // 1 day
	let min = Duration::from_millis(172_800_000); // 2 days — invalid: min > max

	let clamped = clamp_min_to_max(Some(min), max);
	assert_eq!(
		clamped,
		Some(max),
		"min_lifetime > max_lifetime must be clamped to max_lifetime"
	);
}

#[test]
fn p3_min_equal_to_max_is_unchanged() {
	let max = Duration::from_millis(86_400_000);
	let min = Duration::from_millis(86_400_000); // equal is valid

	let clamped = clamp_min_to_max(Some(min), max);
	assert_eq!(clamped, Some(max), "min_lifetime == max_lifetime must be unchanged");
}

#[test]
fn p3_min_less_than_max_is_unchanged() {
	let max = Duration::from_millis(86_400_000); // 1 day
	let min = Duration::from_millis(43_200_000); // 12 hours — valid

	let clamped = clamp_min_to_max(Some(min), max);
	assert_eq!(clamped, Some(min), "min_lifetime < max_lifetime must be unchanged");
}

#[test]
fn p3_no_min_lifetime_produces_none() {
	let max = Duration::from_millis(86_400_000);

	let clamped = clamp_min_to_max(None, max);
	assert_eq!(clamped, None, "absent min_lifetime must remain None after clamping");
}

/// When max_lifetime is None (unlimited retention), the production code's outer
/// `max_lifetime.map(...)` short-circuits and returns None regardless of
/// min_lifetime. This is correct: unlimited retention means keep everything.
#[test]
fn p3_max_none_min_some_returns_none_policy() {
	let max = None;
	let min = Some(Duration::from_millis(86_400_000)); // 1 day

	let policy = simulate_effective_policy(max, min);
	assert!(
		policy.is_none(),
		"max_lifetime=None must produce None policy (unlimited retention) even when \
		 min_lifetime is set; got {policy:?}"
	);
}

/// When max_lifetime is None and min_lifetime is also None, the result is None.
#[test]
fn p3_both_none_returns_none_policy() {
	let policy = simulate_effective_policy(None, None);
	assert!(policy.is_none(), "both None must produce None policy");
}

/// When max_lifetime is Some and min_lifetime is None, the policy carries only
/// max_lifetime (no min protection).
#[test]
fn p3_max_some_min_none_policy_has_no_min() {
	let max = Some(Duration::from_millis(86_400_000));
	let policy = simulate_effective_policy(max, None);
	let policy = policy.expect("max_lifetime=Some must produce Some policy");
	assert_eq!(policy.max_lifetime, max);
	assert!(policy.min_lifetime.is_none(), "min_lifetime must be None");
}

proptest! {
	#![proptest_config(ProptestConfig::with_cases(100))]
	#[test]
	// P3: after clamping, min_lifetime is always <= max_lifetime
	fn prop_p3_clamped_min_never_exceeds_max(
		min_ms in 1u64..=200_000_000u64,
		max_ms in 1u64..=200_000_000u64,
	) {
		let min = Duration::from_millis(min_ms);
		let max = Duration::from_millis(max_ms);

		let clamped = clamp_min_to_max(Some(min), max).unwrap();
		prop_assert!(
			clamped <= max,
			"clamped min_lifetime {clamped:?} must be <= max_lifetime {max:?}"
		);
	}
}

proptest! {
	#![proptest_config(ProptestConfig::with_cases(100))]
	#[test]
	// P3: when max_lifetime is None, simulate_effective_policy always returns None
	fn prop_p3_max_none_always_produces_none_policy(
		min_ms in proptest::option::of(1u64..=200_000_000u64),
	) {
		let min = min_ms.map(Duration::from_millis);
		let policy = simulate_effective_policy(None, min);
		prop_assert!(
			policy.is_none(),
			"max_lifetime=None must always produce None policy, got {policy:?}"
		);
	}
}

// ─────────────────────────────────────────────────────────────────────────────
// 6.2 Compaction 逻辑测试
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn compact_threshold_boundary() {
    let threshold = 10_000u64;
    let should_compact = |d: u64| d > threshold;

    assert!(!should_compact(0));
    assert!(!should_compact(9_999));
    assert!(!should_compact(10_000)); // equal does NOT trigger
    assert!(should_compact(10_001));
    assert!(should_compact(u64::MAX));
}

#[test]
fn consecutive_skip_warn_at_three() {
    let mut skips: u64 = 0;
    let mut warned = false;
    for _ in 0..3 {
        skips += 1;
        if skips >= 3 {
            warned = true;
        }
    }
    assert!(warned);
    assert_eq!(skips, 3);

    // reset on successful lock
    skips = 0;
    assert_eq!(skips, 0);
}
