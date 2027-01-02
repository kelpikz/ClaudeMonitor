//! Comprehensive edge-case, policy-table, snapshot, and property tests across
//! every module of `claudemonitor-core`.

use std::collections::HashMap;

use chrono::{DateTime, Duration, TimeZone, Utc};
use proptest::prelude::*;

use claudemonitor_core::allowance::{build_allowance_report, reduce_points};
use claudemonitor_core::cli_command::{
    parse_claude_cli_reply, parse_codex_cli_reply, quote_command_line,
};
use claudemonitor_core::config::{AlertsConfig, Config, ProviderConfig};
use claudemonitor_core::models::{
    AllowanceFilter, AllowanceKind, AllowanceObservation, AllowancePeriod, AllowancePoint,
    AllowanceReport, CliReply, EffortLevel, FetchError, Forecast, IconColor, LocalUsageReport,
    NudgeReason, ProviderId, Reading, Rect, SurfaceFailureReason, UsageRecord, UsageWindow,
};
use claudemonitor_core::notifications::{NotificationTracker, is_in_quiet_hours, parse_hhmm};
use claudemonitor_core::nudge::NudgeStateMachine;
use claudemonitor_core::placement::place_taskbar_label;
use claudemonitor_core::projects::build_local_usage_report;
use claudemonitor_core::scheduler::{PollScheduler, ProviderSchedule};
use claudemonitor_core::session_logs::{merge_codex_records, parse_claude_log, parse_codex_log};
use claudemonitor_core::session_pricing::price_usage;
use claudemonitor_core::state::{AppState, Effect, Msg, reduce};
use claudemonitor_core::time::{ObservedAt, ResetsAt, RunEndedAt};
use claudemonitor_core::view::{
    ProviderViewContext, build_loading_provider_view, build_provider_view, build_tray_view,
};
use claudemonitor_core::wording::{
    ManualRunPhase, ManualRunState, clamp_tooltip, format_manual_run_text,
};

fn t0() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 10, 26, 12, 0, 0).unwrap()
}

fn mk_reading(
    provider: ProviderId,
    at: DateTime<Utc>,
    five: Option<UsageWindow>,
    seven: Option<UsageWindow>,
    error: Option<FetchError>,
) -> Reading {
    Reading {
        provider,
        observed_at: ObservedAt(at),
        five_hour: five,
        seven_day: seven,
        error,
        status_code: if error.is_none() { Some(200) } else { None },
        retry_after_seconds: None,
    }
}

#[test]
fn wording_edge_cases_and_utf8_clamping() {
    // Multi-byte UTF-8 clamping never splits characters.
    let s = "Claude — 50% · resets in 2h — ".repeat(6);
    let c = clamp_tooltip(&s, 127);
    assert_eq!(c.chars().count(), 127);
    assert!(c.ends_with('…'));
    assert_eq!(clamp_tooltip("abc", 0), "");
    assert_eq!(clamp_tooltip("abc", 1), "…");
    assert_eq!(clamp_tooltip("abc", 3), "abc");

    // Manual run text edge cases.
    let empty_reply = ManualRunState {
        phase: ManualRunPhase::Finished,
        command: "codex exec hi".into(),
        reply: Some(CliReply {
            succeeded: true,
            detail: String::new(),
            input_tokens: Some(10),
            output_tokens: None,
            reply_text: "   \n  ".into(),
            cost_usd: None,
            duration_seconds: None,
        }),
    };
    insta::assert_snapshot!(format_manual_run_text(ProviderId::Codex, &empty_reply), @r###"
    Succeeded.
    Reply: (empty)
    Tokens: 10 in, unknown out
    Cost: not reported by the Codex CLI

    Command:
    codex exec hi
    "###);

    let no_tokens = ManualRunState {
        phase: ManualRunPhase::Finished,
        command: "claude -p hi".into(),
        reply: Some(CliReply {
            succeeded: true,
            detail: String::new(),
            input_tokens: None,
            output_tokens: None,
            reply_text: "ok".into(),
            cost_usd: None,
            duration_seconds: Some(0.4),
        }),
    };
    assert!(
        format_manual_run_text(ProviderId::Claude, &no_tokens).contains("Tokens: not reported")
    );
}

#[test]
fn view_edge_cases_not_started_unknown_reset_stale_and_limiting_seven_day() {
    let now = t0();
    let cfg = Config::default();

    // 1. 0% + null reset -> Not started; >0% + null reset -> Reset unknown.
    let not_started = mk_reading(
        ProviderId::Claude,
        now,
        Some(UsageWindow {
            utilization_pct: 0.0,
            resets_at: None,
        }),
        Some(UsageWindow {
            utilization_pct: 12.0,
            resets_at: None,
        }),
        None,
    );
    let v = build_provider_view(
        &not_started,
        ProviderViewContext {
            config: &cfg,
            last_good: None,
            refresh_exhausted: false,
            retry_after_at: None,
            now,
            local_offset_minutes: 0,
        },
    );
    assert_eq!(v.five_hour.reset_label, "Not started");
    assert_eq!(v.seven_day.reset_label, "Reset unknown");
    assert_eq!(v.taskbar_text, "100% (not started)");
    assert!(
        v.tooltip
            .contains("5h: send a message to start the session")
    );

    // 2. Both windows not started suppresses duplicate 5h prompt.
    let both_idle = mk_reading(
        ProviderId::Claude,
        now,
        Some(UsageWindow {
            utilization_pct: 0.0,
            resets_at: None,
        }),
        Some(UsageWindow {
            utilization_pct: 0.0,
            resets_at: None,
        }),
        None,
    );
    let v_both = build_provider_view(
        &both_idle,
        ProviderViewContext {
            config: &cfg,
            last_good: None,
            refresh_exhausted: false,
            retry_after_at: None,
            now,
            local_offset_minutes: 0,
        },
    );
    assert!(
        v_both
            .tooltip
            .contains("Week: send a message to start the session")
    );
    assert!(!v_both.tooltip.contains("5h:"));

    // 3. Stale strictly > 300s (300s is NOT stale, 301s IS stale).
    let at_300 = mk_reading(
        ProviderId::Claude,
        now - Duration::seconds(300),
        Some(UsageWindow {
            utilization_pct: 20.0,
            resets_at: Some(ResetsAt(now + Duration::hours(2))),
        }),
        None,
        None,
    );
    let v_300 = build_provider_view(
        &at_300,
        ProviderViewContext {
            config: &cfg,
            last_good: None,
            refresh_exhausted: false,
            retry_after_at: None,
            now,
            local_offset_minutes: 0,
        },
    );
    assert!(!v_300.is_stale);
    assert!(!v_300.taskbar_text.contains('*'));

    let at_301 = mk_reading(
        ProviderId::Claude,
        now - Duration::seconds(301),
        Some(UsageWindow {
            utilization_pct: 20.0,
            resets_at: Some(ResetsAt(now + Duration::hours(2))),
        }),
        None,
        None,
    );
    let v_301 = build_provider_view(
        &at_301,
        ProviderViewContext {
            config: &cfg,
            last_good: None,
            refresh_exhausted: false,
            retry_after_at: None,
            now,
            local_offset_minutes: 0,
        },
    );
    assert!(v_301.is_stale);
    assert!(v_301.taskbar_text.contains("80% *"));

    // 4. 7d window empties before reset while 5h lasts -> 7d is limiting!
    let seven_limiting = mk_reading(
        ProviderId::Claude,
        now,
        Some(UsageWindow {
            utilization_pct: 10.0, // 90% left, 1h elapsed -> lasts until reset
            resets_at: Some(ResetsAt(now + Duration::hours(4))),
        }),
        Some(UsageWindow {
            utilization_pct: 95.0, // 5% left, 2d elapsed -> empties in ~2.5h < 5d!
            resets_at: Some(ResetsAt(now + Duration::days(5))),
        }),
        None,
    );
    let v_7d = build_provider_view(
        &seven_limiting,
        ProviderViewContext {
            config: &cfg,
            last_good: None,
            refresh_exhausted: false,
            retry_after_at: None,
            now,
            local_offset_minutes: 0,
        },
    );
    assert_eq!(v_7d.limiting_window, Some(AllowanceKind::SevenDay));
    assert!(v_7d.seven_day.is_limiting);
    assert!(!v_7d.five_hour.is_limiting);
    assert_eq!(v_7d.limiting_remaining_pct, Some(5));
    assert!(matches!(v_7d.forecast, Forecast::EmptyAt { .. }));

    // 5. Across two providers, TrayView badge picks the one that empties FIRST!
    let claude_fast = build_provider_view(
        &mk_reading(
            ProviderId::Claude,
            now,
            Some(UsageWindow {
                utilization_pct: 60.0, // 40% left, 4.5h elapsed -> empties in 3h? Wait: 60% in 4h -> empties in 2.66h; let's use 4h elapsed -> resets in 1h: 60% in 4h = 15%/h -> 40% left = 2.67h > 1h. Instead: 2h elapsed (resets in 3h), 80% used -> 40%/h -> 20% left -> empties in 30m!
                resets_at: Some(ResetsAt(now + Duration::hours(3))),
            }),
            None,
            None,
        ),
        ProviderViewContext {
            config: &cfg,
            last_good: None,
            refresh_exhausted: false,
            retry_after_at: None,
            now,
            local_offset_minutes: 0,
        },
    );
    let codex_slow = build_provider_view(
        &mk_reading(
            ProviderId::Codex,
            now,
            Some(UsageWindow {
                utilization_pct: 70.0, // 30% left, 4h elapsed (resets in 1h) -> 17.5%/h -> 1.7h > 1h -> LastsUntilReset!
                resets_at: Some(ResetsAt(now + Duration::hours(1))),
            }),
            None,
            None,
        ),
        ProviderViewContext {
            config: &cfg,
            last_good: None,
            refresh_exhausted: false,
            retry_after_at: None,
            now,
            local_offset_minutes: 0,
        },
    );
    // Claude empties at +1h20m (before reset), Codex lasts until reset -> Claude runs out first -> badge 40%!
    assert!(matches!(claude_fast.forecast, Forecast::EmptyAt { .. }));
    assert_eq!(codex_slow.forecast, Forecast::LastsUntilReset);
    let tray = build_tray_view(&[claude_fast, codex_slow], &HashMap::new());
    assert_eq!(tray.badge_remaining_pct, Some(40));

    // 6. Missing 5h window with no error -> grey, unavailable windows, never 0%.
    let no_five = mk_reading(ProviderId::Claude, now, None, None, None);
    let v_none = build_provider_view(
        &no_five,
        ProviderViewContext {
            config: &cfg,
            last_good: None,
            refresh_exhausted: false,
            retry_after_at: None,
            now,
            local_offset_minutes: 0,
        },
    );
    assert_eq!(v_none.icon_color, IconColor::Grey);
    assert_eq!(v_none.five_hour.used_pct, None);
    assert_eq!(v_none.five_hour.remaining_pct, None);
    assert_eq!(v_none.five_hour.reset_label, "Unavailable");

    // 7. Loading placeholder view.
    let loading = build_loading_provider_view(ProviderId::Codex, now);
    assert_eq!(loading.icon_color, IconColor::Grey);
    assert_eq!(loading.taskbar_text, "loading...");
}

#[test]
fn scheduler_large_baseline_and_zero_retry_after() {
    let now = t0();
    let mut sched = ProviderSchedule::new(900);
    let mut r429 = mk_reading(
        ProviderId::Claude,
        now,
        None,
        None,
        Some(FetchError::RateLimited),
    );
    r429.status_code = Some(429);
    r429.retry_after_seconds = Some(0); // treated as headerless
    assert_eq!(sched.on_reading(&r429, now), 900); // capped at max(600, 900)

    sched.set_baseline(30, now);
    assert_eq!(sched.current_interval_seconds(), 30);

    let mut ps = PollScheduler::new(60);
    ps.get_mut(ProviderId::Claude).on_reading(&r429, now);
    assert_eq!(ps.earliest_next_poll(|p| p == ProviderId::Codex), None);
    assert!(ps.earliest_next_poll(|p| p == ProviderId::Claude).is_some());
}

#[test]
fn nudge_switches_manual_lock_and_post_reset_retrigger() {
    let now = t0();
    let mut cfg = ProviderConfig::claude_default();
    cfg.renew_token = false;
    cfg.wake_session = true;

    let mut sm = NudgeStateMachine::new();
    let expired = mk_reading(
        ProviderId::Claude,
        now,
        None,
        None,
        Some(FetchError::TokenExpired),
    );
    assert_eq!(sm.evaluate(&expired, &cfg, now), None);

    // Manual run locks out automatic nudge while in flight, and manual failure doesn't bump breaker.
    assert!(sm.try_start_manual());
    assert!(!sm.try_start_manual());
    let idle = mk_reading(
        ProviderId::Claude,
        now,
        Some(UsageWindow {
            utilization_pct: 0.0,
            resets_at: None,
        }),
        None,
        None,
    );
    assert_eq!(sm.evaluate(&idle, &cfg, now), None);
    sm.on_nudge_finished(true, false, RunEndedAt(now + Duration::seconds(2)));
    assert_eq!(sm.consecutive_failures(), 0);

    // Automatic wake succeeds, proved by future reset, suppressed until reset passes, then wakes again!
    assert_eq!(
        sm.evaluate(&idle, &cfg, now),
        Some(NudgeReason::WakeSession)
    );
    sm.on_nudge_finished(false, true, RunEndedAt(now + Duration::seconds(3)));
    let end = now + Duration::hours(5);
    let proved = mk_reading(
        ProviderId::Claude,
        now + Duration::seconds(30),
        Some(UsageWindow {
            utilization_pct: 0.0,
            resets_at: Some(ResetsAt(end)),
        }),
        None,
        None,
    );
    assert_eq!(
        sm.evaluate(&proved, &cfg, now + Duration::seconds(30)),
        None
    );

    // After window ends, 0% with null reset triggers a fresh wake!
    let after_end = end + Duration::minutes(1);
    let idle_after = mk_reading(
        ProviderId::Claude,
        after_end,
        Some(UsageWindow {
            utilization_pct: 0.0,
            resets_at: None,
        }),
        None,
        None,
    );
    assert_eq!(
        sm.evaluate(&idle_after, &cfg, after_end),
        Some(NudgeReason::WakeSession)
    );
}

#[test]
fn notifications_daytime_quiet_hours_exact_boundaries_and_claude_idle_reset() {
    assert_eq!(parse_hhmm("9:00"), Some((9, 0)));
    assert_eq!(parse_hhmm("09:00"), Some((9, 0)));

    let daytime = AlertsConfig {
        quiet_hours_enabled: true,
        quiet_hours_start: "13:00".into(),
        quiet_hours_end: "15:00".into(),
        ..AlertsConfig::default()
    };
    assert!(!is_in_quiet_hours((12, 59), &daytime));
    assert!(is_in_quiet_hours((13, 0), &daytime));
    assert!(is_in_quiet_hours((14, 59), &daytime));
    assert!(!is_in_quiet_hours((15, 0), &daytime));

    let same = AlertsConfig {
        quiet_hours_enabled: true,
        quiet_hours_start: "10:00".into(),
        quiet_hours_end: "10:00".into(),
        ..AlertsConfig::default()
    };
    assert!(!is_in_quiet_hours((10, 0), &same));

    let alerts = AlertsConfig::default();
    let mut tracker = NotificationTracker::new();
    let now = t0();
    let r_end = ResetsAt(now + Duration::hours(2));

    // Baseline 51% remaining -> drop to 50% crosses 50 -> stay at 50% does not re-fire.
    let b = mk_reading(
        ProviderId::Claude,
        now,
        Some(UsageWindow {
            utilization_pct: 49.0,
            resets_at: Some(r_end),
        }),
        None,
        None,
    );
    assert!(tracker.check(&b, &alerts, (12, 0)).is_empty());

    let at_50 = mk_reading(
        ProviderId::Claude,
        now + Duration::minutes(1),
        Some(UsageWindow {
            utilization_pct: 50.0,
            resets_at: Some(r_end),
        }),
        None,
        None,
    );
    assert_eq!(tracker.check(&at_50, &alerts, (12, 1)).len(), 1);
    assert!(tracker.check(&at_50, &alerts, (12, 2)).is_empty());

    // Claude resets to 0% with null resets_at -> fires reset alert!
    let reset_idle = mk_reading(
        ProviderId::Claude,
        now + Duration::hours(2) + Duration::minutes(1),
        Some(UsageWindow {
            utilization_pct: 0.0,
            resets_at: None,
        }),
        None,
        None,
    );
    let evs = tracker.check(&reset_idle, &alerts, (14, 1));
    assert_eq!(evs.len(), 1);
    assert!(evs[0].title.contains("reset"));
}

#[test]
fn placement_ignores_floating_flyouts_and_handles_negative_monitor_coords() {
    let taskbar = Rect::new(-1920, 1032, 0, 1080);
    let tray = Rect::new(-200, 1032, 0, 1080);
    // Floating flyout above the taskbar should NOT block placement.
    let flyout = Rect::new(-400, 600, -100, 1000);
    let placed = place_taskbar_label(taskbar, tray, 150, 32, &[flyout]).unwrap();
    assert_eq!(placed, Rect::new(-350, 1040, -200, 1072));
    assert!(!placed.intersects(flyout));
}

proptest! {
    #[test]
    fn placement_no_room_is_complete_when_no_gap_exists(
        tb_width in 20i32..120,
        tray_width in 5i32..30,
        label_width in 5i32..40,
        sibling_spans in prop::collection::vec((0i32..120, 1i32..40), 0..8),
    ) {
        let taskbar = Rect::new(0, 0, tb_width, 40);
        let tray_left = (tb_width - tray_width).max(0);
        let tray = Rect::new(tray_left, 0, tb_width, 40);
        let siblings: Vec<Rect> = sibling_spans
            .into_iter()
            .map(|(x, w)| Rect::new(x, 0, x + w, 40))
            .collect();

        match place_taskbar_label(taskbar, tray, label_width, 20, &siblings) {
            Ok(placed) => {
                prop_assert!(placed.left >= 0 && placed.right <= tray_left);
                for s in &siblings {
                    prop_assert!(!placed.intersects(*s));
                }
            }
            Err(SurfaceFailureReason::NoRoom) => {
                // Brute-force verify NO integer x in [0, tray_left - label_width] fits!
                if tray_left >= label_width {
                    for x in 0..=(tray_left - label_width) {
                        let cand = Rect::new(x, 10, x + label_width, 30);
                        prop_assert!(
                            siblings.iter().any(|s| cand.intersects(*s)),
                            "found unplaced valid slot {:?}",
                            cand
                        );
                    }
                }
            }
            Err(other) => prop_assert!(false, "unexpected error: {:?}", other),
        }
    }
}

#[test]
fn allowance_reset_into_idle_and_disabled_provider_status() {
    let now = t0();
    let reset = now - Duration::minutes(5);
    let rows = vec![
        AllowanceObservation {
            provider: ProviderId::Claude,
            observed_at: ObservedAt(now - Duration::minutes(5) - Duration::seconds(30)),
            poll_interval_seconds: 60,
            five_hour: Some(UsageWindow {
                utilization_pct: 92.0,
                resets_at: Some(ResetsAt(reset)),
            }),
            seven_day: None,
            fetch_error: None,
        },
        AllowanceObservation {
            provider: ProviderId::Claude,
            observed_at: ObservedAt(now - Duration::minutes(4) - Duration::seconds(30)),
            poll_interval_seconds: 60,
            five_hour: Some(UsageWindow {
                utilization_pct: 0.0,
                resets_at: None,
            }),
            seven_day: None,
            fetch_error: None,
        },
        // Future reading must be excluded
        AllowanceObservation {
            provider: ProviderId::Claude,
            observed_at: ObservedAt(now + Duration::minutes(5)),
            poll_interval_seconds: 60,
            five_hour: Some(UsageWindow {
                utilization_pct: 50.0,
                resets_at: None,
            }),
            seven_day: None,
            fetch_error: None,
        },
    ];
    let report = build_allowance_report(
        &rows,
        &rows[1..2],
        &rows[1..2],
        AllowanceFilter {
            window: AllowanceKind::FiveHour,
            period: AllowancePeriod::Days7,
        },
        now,
        &[ProviderId::Claude],
    );
    assert_eq!(report.providers[0].resets.len(), 1);
    assert_eq!(report.providers[0].resets[0].timestamp, reset);
    assert_eq!(report.providers[0].segments.len(), 2);
    assert_eq!(report.providers[1].detail_label, "Tracking disabled");

    assert!(reduce_points(&[], now - Duration::hours(1), now, 10).is_empty());
    let single = vec![AllowancePoint {
        timestamp: now,
        used_pct: 10.0,
    }];
    assert!(reduce_points(&single, now - Duration::hours(1), now, 0).is_empty());
}

#[test]
fn session_logs_pricing_and_projects_edge_cases() {
    // Claude: main copy is NOT overwritten by a later sidechain copy.
    let claude_lines = [
        r#"{"type":"assistant","sessionId":"s1","requestId":"r1","isSidechain":false,"timestamp":"2026-10-25T10:00:00Z","message":{"id":"m1","model":"claude-haiku-5-5","usage":{"input_tokens":500,"output_tokens":50}}}"#,
        r#"{"type":"assistant","sessionId":"s1","requestId":"r1","isSidechain":true,"timestamp":"2026-10-25T10:00:01Z","message":{"id":"m1","model":"claude-haiku-5-5","usage":{"input_tokens":1,"output_tokens":1}}}"#,
        // Invalid negative/bool token counts skipped
        r#"{"type":"assistant","sessionId":"s1","timestamp":"2026-10-25T10:00:02Z","message":{"id":"m2","model":"claude-haiku-5-5","usage":{"input_tokens":true,"output_tokens":1}}}"#,
    ];
    let parsed = parse_claude_log(claude_lines, "fb");
    assert_eq!(parsed.records.len(), 1);
    assert_eq!(parsed.records[0].input_tokens, 500);
    assert_eq!(parsed.skipped_lines, 1);

    // Codex: counter reset mid-session uses last_token_usage; rate-limit null info not counted as skipped.
    let codex_lines = [
        r#"{"type":"session_meta","payload":{"id":"cx1"}}"#,
        r#"{"type":"turn_context","payload":{"model":"gpt-6-sol","turn_id":"t1"}}"#,
        r#"{"type":"event_msg","timestamp":"2026-10-25T10:00:00Z","payload":{"type":"token_count","info":null}}"#,
        r#"{"type":"event_msg","timestamp":"2026-10-25T10:00:01Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000,"cached_input_tokens":200,"output_tokens":100,"cache_creation_tokens":100}}}}"#,
        // Reset (lower totals) falls back to last_token_usage
        r#"{"type":"event_msg","timestamp":"2026-10-25T10:01:00Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":300,"cached_input_tokens":0,"output_tokens":20,"cache_creation_tokens":0},"last_token_usage":{"input_tokens":300,"cached_input_tokens":0,"output_tokens":20,"cache_creation_tokens":0}}}}"#,
    ];
    let cx = parse_codex_log(codex_lines, "fb");
    assert_eq!(cx.skipped_lines, 0);
    assert_eq!(cx.records.len(), 2);
    assert_eq!(cx.records[0].input_tokens, 700);
    assert_eq!(cx.records[0].cache_write_tokens, 100);
    assert_eq!(cx.records[1].input_tokens, 300);

    // merge_codex_records reconciles owned + legacy within 5s, preserves distinct turns.
    let mut owned = cx.records[0].clone();
    owned.response_id = "owned:cx1:r9".into();
    owned.is_main_copy = true;
    owned.timestamp = cx.records[0].timestamp + Duration::seconds(2);
    let merged = merge_codex_records(&[cx.records[0].clone(), cx.records[1].clone(), owned]);
    assert_eq!(merged.len(), 2);

    // Pricing: gpt-6-sol has explicit cache write rate (1.25x input) and 272k long-context multiplier.
    let mut sol = cx.records[0].clone();
    sol.input_tokens = 300_000;
    sol.cache_write_tokens = 10_000;
    let c_sol = price_usage(&sol).unwrap();
    // 2.0 * 2x = 4.0/M input -> 0.3M * 4.0 = 1.20; write = 2.5 * 2x = 5.0/M -> 0.01M * 5.0 = 0.05
    assert!((c_sol.input - 1.20).abs() < 1e-9);
    assert!((c_sol.cache_write - 0.05).abs() < 1e-9);

    // 1h long-TTL cache write pricing on Claude
    let claude_long_write = UsageRecord {
        provider: ProviderId::Claude,
        session_id: "s".into(),
        response_id: "r".into(),
        timestamp: t0(),
        model: "claude-opus-4-6".into(),
        project_path: None,
        input_tokens: 0,
        output_tokens: 0,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
        cache_write_long_tokens: 1_000_000,
        service_tier: None,
        turn_id: None,
        reconciled_mirror: None,
        is_main_copy: true,
    };
    let c_1h = price_usage(&claude_long_write).unwrap();
    // opus-4-6 input = $5/M, 1h long write = 2x = $10/M
    assert!((c_1h.cache_write - 10.0).abs() < 1e-9);

    // Projects report: unpriced-only project gets None cost (never 0.0) and Unknown project label.
    let unpriced_rec = UsageRecord {
        model: "unknown-model".into(),
        ..claude_long_write
    };
    let rep = build_local_usage_report(&[unpriced_rec], &["Malformed line".into()], t0());
    assert_eq!(rep.provider_summaries[0].estimated_cost_usd, None);
    assert!(rep.provider_summaries[0].has_unpriced_usage);
    assert!(
        rep.provider_summaries[0]
            .status_note
            .contains("Malformed line")
    );
    assert_eq!(rep.projects[0].project_name, "Unknown project");
    assert_eq!(rep.projects[0].estimated_cost_usd, None);
}

#[test]
fn cli_reply_error_edge_cases_and_quoting() {
    let bad = parse_claude_cli_reply(1, "not json", "line1\nauth failed\n");
    assert!(!bad.succeeded);
    assert_eq!(bad.detail, "auth failed");

    let no_reply = parse_codex_cli_reply(0, "", "");
    assert!(!no_reply.succeeded);
    assert!(no_reply.detail.contains("without a reply"));

    assert_eq!(
        quote_command_line(&["cmd".into(), r#"a "b" c"#.into(), r"C:\dir\".into()]),
        r#"cmd "a \"b\" c" C:\dir\"#
    );
}

#[test]
fn reducer_remaining_messages_and_retry_after_enforcement() {
    let now = t0();
    let mut state = AppState::new(Config::default());

    // Due(Claude) starts fetch; duplicate Due(Claude) ignored while in-flight.
    assert_eq!(
        reduce(&mut state, Msg::Due(ProviderId::Claude), now, (12, 0)),
        vec![Effect::StartFetch(ProviderId::Claude)]
    );
    assert!(reduce(&mut state, Msg::Due(ProviderId::Claude), now, (12, 0)).is_empty());

    // Fetched 429 with Retry-After=120 blocks UserRefresh for 120s.
    let mut r429 = mk_reading(
        ProviderId::Claude,
        now,
        None,
        None,
        Some(FetchError::RateLimited),
    );
    r429.status_code = Some(429);
    r429.retry_after_seconds = Some(120);
    reduce(&mut state, Msg::Fetched(r429), now, (12, 0));
    assert!(
        reduce(
            &mut state,
            Msg::UserRefresh,
            now + Duration::seconds(30),
            (12, 0)
        )
        .is_empty(),
        "UserRefresh must respect active Retry-After"
    );
    assert_eq!(
        reduce(
            &mut state,
            Msg::UserRefresh,
            now + Duration::seconds(120),
            (12, 0)
        ),
        vec![Effect::StartFetch(ProviderId::Claude)]
    );

    // OpenSettings, StaleCheck, AllowanceFilterChanged, AllowanceLoaded, LocalUsageLoaded.
    assert_eq!(
        reduce(
            &mut state,
            Msg::OpenSettings {
                initial_tab: Some(2),
            },
            now,
            (12, 0),
        ),
        vec![Effect::OpenSettingsDialog(Some(2))]
    );

    let filter = AllowanceFilter {
        window: AllowanceKind::FiveHour,
        period: AllowancePeriod::Hours24,
    };
    assert_eq!(
        reduce(
            &mut state,
            Msg::AllowanceFilterChanged(filter),
            now,
            (12, 0)
        ),
        vec![Effect::LoadAllowanceHistory(filter)]
    );
    assert_eq!(state.allowance_filter, filter);

    let empty_allowance = AllowanceReport {
        filter,
        range_start: now - Duration::hours(24),
        range_end: now,
        folds: vec![],
        providers: vec![],
    };
    reduce(
        &mut state,
        Msg::AllowanceLoaded(empty_allowance.clone()),
        now,
        (12, 0),
    );
    assert_eq!(state.allowance_report, Some(empty_allowance));

    let empty_local = LocalUsageReport {
        generated_at: ObservedAt(now),
        provider_summaries: vec![],
        projects: vec![],
    };
    reduce(
        &mut state,
        Msg::LocalUsageLoaded(empty_local.clone()),
        now,
        (12, 0),
    );
    assert_eq!(state.local_usage_report, Some(empty_local));

    let stale_fx = reduce(&mut state, Msg::StaleCheck, now, (12, 0));
    assert!(stale_fx.iter().any(|e| matches!(e, Effect::RenderTray(_))));
    assert!(
        stale_fx
            .iter()
            .any(|e| matches!(e, Effect::RenderTaskbar(_)))
    );

    // CopyCommand does not clobber Running manual run, and duplicate ManualRun is ignored.
    let m1 = reduce(
        &mut state,
        Msg::ManualRunRequested {
            provider: ProviderId::Claude,
            model: "haiku".into(),
            effort: EffortLevel::Low,
            mcp_servers: vec![],
        },
        now,
        (12, 0),
    );
    assert_eq!(m1.len(), 1);
    assert!(
        reduce(
            &mut state,
            Msg::ManualRunRequested {
                provider: ProviderId::Claude,
                model: "haiku".into(),
                effort: EffortLevel::Low,
                mcp_servers: vec![],
            },
            now,
            (12, 0),
        )
        .is_empty()
    );
    let copy_fx = reduce(
        &mut state,
        Msg::CopyCommandRequested {
            provider: ProviderId::Claude,
            model: "haiku".into(),
            effort: EffortLevel::Low,
            mcp_servers: vec![],
        },
        now,
        (12, 0),
    );
    assert!(
        copy_fx
            .iter()
            .any(|e| matches!(e, Effect::CopyToClipboard(_)))
    );
    assert!(
        state
            .manual_run_text(ProviderId::Claude)
            .starts_with("Running…")
    );

    // After Quit, subsequent messages produce no effects.
    assert_eq!(
        reduce(&mut state, Msg::Quit, now, (12, 0)),
        vec![Effect::Shutdown]
    );
    assert!(reduce(&mut state, Msg::Tick, now, (12, 0)).is_empty());
}
