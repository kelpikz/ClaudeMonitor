//! Regression tests for the core review findings, one section for each finding.

use std::collections::HashMap;

use chrono::{DateTime, Duration, TimeZone, Utc};

use claudemonitor_core::allowance::build_allowance_report;
use claudemonitor_core::config::{AlertsConfig, Config, ProviderConfig};
use claudemonitor_core::models::{
    AllowanceFilter, AllowanceKind, AllowanceObservation, AllowancePeriod, AllowanceReport,
    CliReply, EffortLevel, FetchError, Forecast, IconColor, NudgeReason, ProviderId, ProviderView,
    Reading, SurfaceFailureReason, SurfaceId, UsageRecord, UsageWindow,
};
use claudemonitor_core::notifications::{NotificationTracker, parse_hhmm};
use claudemonitor_core::nudge::{NudgeStateMachine, nudge_reason};
use claudemonitor_core::projects::build_local_usage_report;
use claudemonitor_core::scheduler::{MAX_RETRY_AFTER_SECONDS, ProviderSchedule};
use claudemonitor_core::session_logs::{
    merge_claude_records, merge_codex_records, parse_claude_log, parse_codex_log,
    record_total_tokens,
};
use claudemonitor_core::session_pricing::price_usage;
use claudemonitor_core::state::{AppState, Effect, Msg, reduce};
use claudemonitor_core::time::{ObservedAt, ResetsAt, RunEndedAt};
use claudemonitor_core::view::{
    ProviderViewContext, build_provider_view, build_tray_view, forecast_window,
};
use claudemonitor_core::wording::MAX_TRAY_TOOLTIP_CHARS;

const NOON: (u8, u8) = (12, 0);

/// Monday 2026-10-26, 12:00 UTC.
fn t0() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 10, 26, 12, 0, 0).unwrap()
}

fn secs(seconds: i64) -> Duration {
    Duration::seconds(seconds)
}

fn window(used: f64, resets_at: Option<DateTime<Utc>>) -> UsageWindow {
    UsageWindow {
        utilization_pct: used,
        resets_at: resets_at.map(ResetsAt),
    }
}

fn healthy(at: DateTime<Utc>, five: UsageWindow, seven: Option<UsageWindow>) -> Reading {
    Reading {
        provider: ProviderId::Claude,
        observed_at: ObservedAt(at),
        five_hour: Some(five),
        seven_day: seven,
        error: None,
        status_code: Some(200),
        retry_after_seconds: None,
    }
}

fn failed(at: DateTime<Utc>, error: FetchError) -> Reading {
    Reading {
        provider: ProviderId::Claude,
        observed_at: ObservedAt(at),
        five_hour: None,
        seven_day: None,
        error: Some(error),
        status_code: None,
        retry_after_seconds: None,
    }
}

fn rate_limited(at: DateTime<Utc>, retry_after: Option<u64>) -> Reading {
    Reading {
        status_code: Some(429),
        retry_after_seconds: retry_after,
        ..failed(at, FetchError::RateLimited)
    }
}

fn view_at(reading: &Reading, now: DateTime<Utc>) -> ProviderView {
    build_provider_view(
        reading,
        ProviderViewContext {
            config: &Config::default(),
            last_good: None,
            refresh_exhausted: false,
            retry_after_at: None,
            now,
            local_offset_minutes: 0,
        },
    )
}

fn record(provider: ProviderId, response_id: &str, output_tokens: u64) -> UsageRecord {
    UsageRecord {
        provider,
        session_id: "s1".into(),
        response_id: response_id.into(),
        timestamp: t0() - Duration::hours(1),
        model: "claude-opus-4-6".into(),
        project_path: Some(r"C:\code\app".into()),
        input_tokens: 100,
        output_tokens,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
        cache_write_long_tokens: 0,
        service_tier: None,
        turn_id: None,
        reconciled_mirror: None,
        is_main_copy: true,
    }
}

fn cli_reply(succeeded: bool) -> CliReply {
    CliReply {
        succeeded,
        detail: String::new(),
        input_tokens: None,
        output_tokens: None,
        reply_text: String::new(),
        cost_usd: None,
        duration_seconds: None,
    }
}

fn nudge_finished(manual: bool, succeeded: bool, finished_at: DateTime<Utc>) -> Msg {
    Msg::NudgeFinished {
        provider: ProviderId::Claude,
        manual,
        reply: cli_reply(succeeded),
        finished_at,
    }
}

fn starts_fetch(effects: &[Effect]) -> bool {
    effects.contains(&Effect::StartFetch(ProviderId::Claude))
}

fn starts_nudge(effects: &[Effect]) -> bool {
    effects
        .iter()
        .any(|e| matches!(e, Effect::StartNudge { .. }))
}

fn notification_count(effects: &[Effect]) -> usize {
    effects
        .iter()
        .filter(|e| matches!(e, Effect::Notify(_)))
        .count()
}

fn manual_run() -> Msg {
    Msg::ManualRunRequested {
        provider: ProviderId::Claude,
        model: "haiku".into(),
        effort: EffortLevel::Low,
        mcp_servers: vec![],
    }
}

// ===== H1 / L2 — deduplication across files =====

#[test]
fn claude_merge_keeps_the_best_copy_in_any_input_order() {
    let small = record(ProviderId::Claude, "response:m1:r1", 10);
    let large = record(ProviderId::Claude, "response:m1:r1", 50);
    let mut side = record(ProviderId::Claude, "response:m1:r1", 900);
    side.is_main_copy = false;
    let other = record(ProviderId::Claude, "response:m2:r2", 7);

    let forward = merge_claude_records(vec![
        small.clone(),
        side.clone(),
        large.clone(),
        other.clone(),
    ]);
    let backward = merge_claude_records(vec![other.clone(), large.clone(), side, small]);
    assert_eq!(forward, vec![large, other]);
    assert_eq!(forward, backward);
}

#[test]
fn claude_merge_breaks_ties_by_latest_time_then_by_session() {
    let early = record(ProviderId::Claude, "response:m1:r1", 10);
    let mut late = early.clone();
    late.timestamp += secs(5);
    assert_eq!(
        merge_claude_records(vec![late.clone(), early.clone()]),
        vec![late.clone()]
    );

    // A resumed session copies the same response under a new session.
    let mut resumed = late.clone();
    resumed.session_id = "s2".into();
    assert_eq!(
        merge_claude_records(vec![resumed.clone(), late.clone()]),
        merge_claude_records(vec![late, resumed])
    );
}

#[test]
fn codex_merge_keeps_the_best_copy_in_any_input_order() {
    let partial = record(ProviderId::Codex, "owned:s1:r1", 10);
    let complete = record(ProviderId::Codex, "owned:s1:r1", 50);
    for rows in [
        [partial.clone(), complete.clone()],
        [complete.clone(), partial.clone()],
    ] {
        assert_eq!(merge_codex_records(&rows), vec![complete.clone()]);
    }
}

#[test]
fn codex_merge_keeps_equal_requests_from_different_turns() {
    let mut legacy = record(ProviderId::Codex, "counter:s1:0:1", 10);
    legacy.is_main_copy = false;
    legacy.turn_id = Some("turn-1".into());
    let mut owned = record(ProviderId::Codex, "owned:s1:r2", 10);
    owned.timestamp += secs(2);
    owned.turn_id = Some("turn-2".into());
    assert_eq!(
        merge_codex_records(&[legacy.clone(), owned.clone()]).len(),
        2
    );

    owned.turn_id = Some("turn-1".into());
    let mut expected = owned.clone();
    expected.reconciled_mirror = Some(legacy.response_id.clone());
    assert_eq!(merge_codex_records(&[legacy, owned]), vec![expected]);
}

#[test]
fn codex_parser_stores_the_turn_and_the_service_tier() {
    let lines = [
        r#"{"type":"session_meta","payload":{"id":"cx1"}}"#,
        r#"{"type":"turn_context","payload":{"model":"gpt-6-sol","turn_id":"t1"}}"#,
        r#"{"type":"token_usage_record","timestamp":"2026-10-25T10:00:00Z","payload":{"response_id":"a","usage":{"input_tokens":10,"output_tokens":1}}}"#,
        r#"{"type":"event_msg","payload":{"type":"thread_settings_applied","thread_settings":{"service_tier":"priority"}}}"#,
        r#"{"type":"token_usage_record","timestamp":"2026-10-25T10:01:00Z","payload":{"response_id":"b","usage":{"input_tokens":10,"output_tokens":1}}}"#,
        // A turn that names no tier keeps the last one.
        r#"{"type":"turn_context","payload":{"model":"gpt-6-sol","turn_id":"t2"}}"#,
        r#"{"type":"token_usage_record","timestamp":"2026-10-25T10:02:00Z","payload":{"response_id":"c","usage":{"input_tokens":10,"output_tokens":1}}}"#,
        r#"{"type":"turn_context","payload":{"model":"gpt-6-sol","turn_id":"t3","service_tier":"default"}}"#,
        r#"{"type":"token_usage_record","timestamp":"2026-10-25T10:03:00Z","payload":{"response_id":"d","usage":{"input_tokens":10,"output_tokens":1}}}"#,
        // Settings that name no tier go back to the standard one.
        r#"{"type":"event_msg","payload":{"type":"thread_settings_applied","thread_settings":{}}}"#,
        r#"{"type":"token_usage_record","timestamp":"2026-10-25T10:04:00Z","payload":{"response_id":"e","usage":{"input_tokens":10,"output_tokens":1}}}"#,
    ];
    let records = parse_codex_log(lines, "fb").records;
    let tiers: Vec<_> = records.iter().map(|r| r.service_tier.as_deref()).collect();
    assert_eq!(
        tiers,
        [
            None,
            Some("priority"),
            Some("priority"),
            Some("default"),
            None
        ]
    );
    let turns: Vec<_> = records.iter().map(|r| r.turn_id.as_deref()).collect();
    assert_eq!(turns, ["t1", "t1", "t2", "t3", "t3"].map(Some));
    assert!(price_usage(&records[0]).is_some());
    assert!(price_usage(&records[1]).is_none());
}

#[test]
fn cached_records_without_the_new_fields_still_load() {
    let mut json = serde_json::to_value(record(ProviderId::Claude, "r", 1)).unwrap();
    let fields = json.as_object_mut().unwrap();
    for key in [
        "cache_write_long_tokens",
        "service_tier",
        "turn_id",
        "reconciled_mirror",
    ] {
        assert!(fields.remove(key).is_some());
    }
    let loaded: UsageRecord = serde_json::from_value(json).unwrap();
    assert_eq!(loaded, record(ProviderId::Claude, "r", 1));
}

// ===== H2 — one-hour cache writes and service tiers, from log line to cost =====

/// Parse one Claude log line with `usage` and return its record.
fn claude_record(usage: &str) -> UsageRecord {
    let line = format!(
        r#"{{"type":"assistant","sessionId":"s1","requestId":"r1","cwd":"C:\\code\\app","timestamp":"2026-10-26T10:00:00Z","message":{{"id":"m1","model":"claude-opus-4-8","usage":{usage}}}}}"#
    );
    let mut parsed = parse_claude_log([line.as_str()], "fb");
    assert_eq!(parsed.skipped_lines, 0);
    parsed.records.remove(0)
}

#[test]
fn claude_log_line_reaches_the_report_with_an_exact_cost() {
    let usage = |speed: &str| {
        format!(
            r#"{{"input_tokens":100000,"output_tokens":10000,"cache_read_input_tokens":200000,"cache_creation_input_tokens":300000,"cache_creation":{{"ephemeral_5m_input_tokens":100000,"ephemeral_1h_input_tokens":200000}},"service_tier":"standard","speed":"{speed}"}}"#
        )
    };
    let standard = claude_record(&usage("standard"));
    assert_eq!(standard.cache_write_tokens, 100_000);
    assert_eq!(standard.cache_write_long_tokens, 200_000);
    assert_eq!(record_total_tokens(&standard), 610_000);

    // Opus 4.8 per million: input 5, output 25, read 0.5, 5m write 6.25, 1h write 10.
    let expected = 0.5 + 0.25 + 0.1 + 0.625 + 2.0;
    let report = build_local_usage_report(&[standard], &[], t0());
    let summary = &report.provider_summaries[0];
    assert!((summary.estimated_cost_usd.unwrap() - expected).abs() < 1e-9);
    assert_eq!(summary.cache_write_tokens, 300_000);
    assert_eq!(summary.total_tokens, 610_000);
    assert!((report.projects[0].estimated_cost_usd.unwrap() - expected).abs() < 1e-9);
    assert_eq!(report.projects[0].cache_write_tokens, 300_000);

    let fast = build_local_usage_report(&[claude_record(&usage("fast"))], &[], t0());
    let fast_cost = fast.provider_summaries[0].estimated_cost_usd.unwrap();
    assert!((fast_cost - 2.0 * expected).abs() < 1e-9);

    let unknown = build_local_usage_report(&[claude_record(&usage("warp"))], &[], t0());
    assert_eq!(unknown.provider_summaries[0].estimated_cost_usd, None);
    assert!(unknown.provider_summaries[0].has_unpriced_usage);
    assert_eq!(unknown.projects[0].estimated_cost_usd, None);
}

#[test]
fn claude_service_tier_is_used_when_speed_is_absent_or_standard() {
    let tier =
        |fields: &str| claude_record(&format!(r#"{{"input_tokens":1{fields}}}"#)).service_tier;
    assert_eq!(tier(""), None);
    assert_eq!(tier(r#","service_tier":null"#), None);
    assert_eq!(
        tier(r#","service_tier":"priority""#).as_deref(),
        Some("priority")
    );
    assert_eq!(
        tier(r#","service_tier":"priority","speed":"standard""#).as_deref(),
        Some("priority")
    );
    assert_eq!(
        tier(r#","service_tier":"standard","speed":"fast""#).as_deref(),
        Some("fast")
    );
}

// ===== H3 — icon color from the worst window =====

#[test]
fn icon_color_uses_the_worst_of_both_windows() {
    let five = window(10.0, Some(t0() + Duration::hours(3)));
    for week_reset in [Some(t0() + Duration::days(3)), None] {
        let reading = healthy(t0(), five.clone(), Some(window(100.0, week_reset)));
        let tray = build_tray_view(&[view_at(&reading, t0())], &HashMap::new());
        assert_eq!(tray.icon_color, IconColor::Red);
        assert_eq!(tray.badge_remaining_pct, Some(0));
    }

    let week_ok = window(5.0, Some(t0() + Duration::days(3)));
    let five_low = window(60.0, Some(t0() + Duration::hours(1)));
    let view = view_at(&healthy(t0(), five_low, Some(week_ok)), t0());
    assert_eq!(view.icon_color, IconColor::Amber);
}

// ===== H4 / L9 — surface recovery and the tray tooltip =====

fn taskbar_failed() -> Msg {
    Msg::SurfaceFailed {
        surface: SurfaceId::TaskbarLabel,
        reason: SurfaceFailureReason::NoRoom,
    }
}

#[test]
fn surface_recovered_clears_the_failure_and_renders_once() {
    let mut state = AppState::new(Config::default());
    reduce(&mut state, taskbar_failed(), t0(), NOON);
    assert!(!state.taskbar_healthy());

    let recovered = Msg::SurfaceRecovered(SurfaceId::TaskbarLabel);
    let effects = reduce(&mut state, recovered.clone(), t0(), NOON);
    assert!(state.taskbar_healthy());
    assert!(effects.iter().any(|e| matches!(e, Effect::RenderTray(_))));
    assert!(
        effects
            .iter()
            .any(|e| matches!(e, Effect::RenderTaskbar(_)))
    );

    // A surface that already works must not start a render loop.
    assert!(reduce(&mut state, recovered, t0(), NOON).is_empty());
}

#[test]
fn applied_settings_clear_the_taskbar_failure() {
    let mut state = AppState::new(Config::default());
    reduce(&mut state, taskbar_failed(), t0(), NOON);
    reduce(&mut state, Msg::SettingsApplied(Box::default()), t0(), NOON);
    assert!(state.taskbar_healthy());
}

#[test]
fn tray_tooltip_shows_the_taskbar_failure_within_the_limit() {
    let mut config = Config::default();
    config.codex.enabled = true;
    let mut state = AppState::new(config);
    reduce(&mut state, taskbar_failed(), t0(), NOON);
    let tooltip = state.tray_view(t0(), NOON).tooltip;
    assert!(tooltip.contains("No free room on the taskbar"), "{tooltip}");
    assert!(tooltip.contains("Claude"));

    let long = SurfaceFailureReason::RenderFailed("x".repeat(400));
    let failures = HashMap::from([(SurfaceId::TaskbarLabel, long)]);
    let reading = healthy(t0(), window(10.0, Some(t0() + Duration::hours(3))), None);
    let views = [view_at(&reading, t0())];
    let tooltip = build_tray_view(&views, &failures).tooltip;
    assert!(tooltip.chars().count() <= MAX_TRAY_TOOLTIP_CHARS);
    assert!(tooltip.starts_with("Claude  90%"));
    assert!(tooltip.contains("Render failed"));

    // Turning the label off removes the failure text too.
    reduce(&mut state, Msg::ToggleTaskbar, t0(), NOON);
    assert!(!state.tray_view(t0(), NOON).tooltip.contains("No free room"));
}

// ===== M1 / M2 / L1 — the poll schedule =====

#[test]
fn a_shorter_interval_moves_the_next_poll_earlier() {
    let ok = healthy(t0(), window(10.0, None), None);
    let mut schedule = ProviderSchedule::new(3600);
    schedule.on_reading(&ok, t0());
    schedule.set_baseline(60, t0() + secs(10));
    assert_eq!(schedule.next_poll_at().unwrap().0, t0() + secs(70));

    // A longer interval leaves the pending poll alone.
    schedule.set_baseline(600, t0() + secs(20));
    assert_eq!(schedule.next_poll_at().unwrap().0, t0() + secs(70));

    // An active Retry-After still wins.
    let mut limited = ProviderSchedule::new(3600);
    limited.on_reading(&rate_limited(t0(), Some(300)), t0());
    limited.set_baseline(60, t0());
    assert_eq!(limited.next_poll_at().unwrap().0, t0() + secs(300));
}

#[test]
fn applied_settings_reschedule_the_pending_poll() {
    let mut config = Config::default();
    config.polling.interval_seconds = 3600;
    let mut state = AppState::new(config.clone());
    let ok = healthy(t0(), window(10.0, None), None);
    reduce(&mut state, Msg::Fetched(ok), t0(), NOON);
    config.polling.interval_seconds = 60;
    reduce(
        &mut state,
        Msg::SettingsApplied(Box::new(config)),
        t0(),
        NOON,
    );
    let next = state.scheduler.get(ProviderId::Claude).next_poll_at();
    assert_eq!(next.unwrap().0, t0() + secs(60));
}

#[test]
fn retry_after_is_clamped_and_does_not_inflate_the_interval() {
    let mut schedule = ProviderSchedule::new(60);
    let waited = schedule.on_reading(&rate_limited(t0(), Some(u64::MAX)), t0());
    assert_eq!(waited, MAX_RETRY_AFTER_SECONDS);
    assert_eq!(schedule.retry_after_until(), Some(t0() + Duration::days(1)));
    assert_eq!(schedule.current_interval_seconds(), 60);

    // The first success returns to the normal rate at once.
    let later = t0() + Duration::days(1);
    let ok = healthy(later, window(10.0, None), None);
    assert_eq!(schedule.on_reading(&ok, later), 60);

    // A short Retry-After never polls sooner than the baseline.
    assert_eq!(schedule.on_reading(&rate_limited(t0(), Some(20)), t0()), 60);
    assert_eq!(schedule.retry_after_until(), Some(t0() + secs(20)));
}

// ===== M3 — the copied command is the run command =====

#[test]
fn copied_and_displayed_codex_commands_switch_off_mcp_servers() {
    let mut state = AppState::new(Config::default());
    let expected = "mcp_servers.github.enabled=false";
    let copy = Msg::CopyCommandRequested {
        provider: ProviderId::Codex,
        model: String::new(),
        effort: EffortLevel::Low,
        mcp_servers: vec!["github".into()],
    };
    let effects = reduce(&mut state, copy, t0(), NOON);
    assert!(matches!(&effects[..], [Effect::CopyToClipboard(line)] if line.contains(expected)));
    assert!(state.manual_run_text(ProviderId::Codex).contains(expected));

    let run = Msg::ManualRunRequested {
        provider: ProviderId::Codex,
        model: String::new(),
        effort: EffortLevel::Low,
        mcp_servers: vec!["linear".into()],
    };
    reduce(&mut state, run, t0(), NOON);
    assert!(
        state
            .manual_run_text(ProviderId::Codex)
            .contains("mcp_servers.linear.enabled=false")
    );
}

// ===== M4 / M5 — nudges =====

#[test]
fn idle_window_wakes_until_a_run_proves_its_reset() {
    let config = ProviderConfig::claude_default();
    let reset = t0() + Duration::hours(4);
    let idle = |at| healthy(at, window(0.0, Some(reset)), None);
    let mut nudger = NudgeStateMachine::new();
    assert_eq!(nudge_reason(&idle(t0())), Some(NudgeReason::WakeSession));
    assert_eq!(
        nudger.evaluate(&idle(t0()), &config, t0()),
        Some(NudgeReason::WakeSession)
    );
    nudger.on_nudge_finished(false, true, RunEndedAt(t0() + secs(5)));

    for at in [t0() + secs(10), t0() + Duration::hours(3)] {
        assert_eq!(nudger.evaluate(&idle(at), &config, at), None);
    }
    assert_eq!(nudger.consecutive_failures(), 0);

    let after = reset + secs(60);
    assert_eq!(
        nudger.evaluate(&idle(after), &config, after),
        Some(NudgeReason::WakeSession)
    );
}

#[test]
fn a_reading_from_before_the_run_ended_does_not_judge_it() {
    let config = ProviderConfig::claude_default();
    let mut nudger = NudgeStateMachine::new();
    let expired = |at| failed(at, FetchError::TokenExpired);
    assert!(nudger.evaluate(&expired(t0()), &config, t0()).is_some());
    nudger.on_nudge_finished(false, true, RunEndedAt(t0() + secs(5)));

    let now = t0() + secs(6);
    nudger.evaluate(&expired(t0() + secs(3)), &config, now);
    assert_eq!(nudger.consecutive_failures(), 0);
    nudger.evaluate(&expired(now), &config, now);
    assert_eq!(nudger.consecutive_failures(), 1);
}

#[test]
fn polls_are_held_while_a_nudge_runs() {
    let mut state = AppState::new(Config::default());
    let idle = healthy(t0(), window(0.0, None), None);
    let effects = reduce(&mut state, Msg::Fetched(idle), t0(), NOON);
    assert!(starts_nudge(&effects));

    let later = t0() + secs(90);
    for msg in [Msg::Due(ProviderId::Claude), Msg::UserRefresh, Msg::Tick] {
        assert!(!starts_fetch(&reduce(&mut state, msg, later, NOON)));
    }
    // A failed run must still release the held poll.
    let effects = reduce(&mut state, nudge_finished(false, false, later), later, NOON);
    assert!(starts_fetch(&effects));
}

#[test]
fn a_failed_nudge_does_not_poll_early_when_nothing_was_held() {
    let mut state = AppState::new(Config::default());
    let idle = healthy(t0(), window(0.0, None), None);
    reduce(&mut state, Msg::Fetched(idle), t0(), NOON);
    let end = t0() + secs(5);
    let effects = reduce(&mut state, nudge_finished(false, false, end), end, NOON);
    assert!(!starts_fetch(&effects));
}

#[test]
fn a_fetch_in_flight_when_the_nudge_ends_is_followed_by_a_fresh_one() {
    let mut state = AppState::new(Config::default());
    assert!(starts_fetch(&reduce(&mut state, Msg::Tick, t0(), NOON)));
    assert!(starts_nudge(&reduce(&mut state, manual_run(), t0(), NOON)));
    let end = t0() + secs(5);
    let effects = reduce(&mut state, nudge_finished(true, true, end), end, NOON);
    assert!(!starts_fetch(&effects), "one fetch at a time");

    // The old fetch returns an expired token: fetch again, but do not nudge on it.
    let stale = failed(t0(), FetchError::TokenExpired);
    let effects = reduce(&mut state, Msg::Fetched(stale), end + secs(1), NOON);
    assert!(starts_fetch(&effects));
    assert!(!starts_nudge(&effects));

    // The fresh reading is a normal one.
    let fresh = healthy(end + secs(1), window(5.0, None), None);
    let effects = reduce(&mut state, Msg::Fetched(fresh), end + secs(2), NOON);
    assert!(!starts_fetch(&effects));
}

#[test]
fn a_provider_switched_off_during_a_nudge_is_not_fetched() {
    let mut state = AppState::new(Config::default());
    let idle = healthy(t0(), window(0.0, None), None);
    reduce(&mut state, Msg::Fetched(idle), t0(), NOON);
    reduce(&mut state, Msg::UserRefresh, t0(), NOON);
    let mut config = Config::default();
    config.claude.enabled = false;
    reduce(
        &mut state,
        Msg::SettingsApplied(Box::new(config)),
        t0(),
        NOON,
    );
    let end = t0() + secs(5);
    let effects = reduce(&mut state, nudge_finished(false, true, end), end, NOON);
    assert!(!starts_fetch(&effects));
}

// ===== M6 / M7 / M8 / L4 — forecasts =====

fn empty_label(forecast: Forecast) -> String {
    match forecast {
        Forecast::EmptyAt { label, .. } => label,
        other => panic!("expected EmptyAt, got {other:?}"),
    }
}

#[test]
fn forecast_does_not_drift_while_no_new_reading_arrives() {
    let reading = healthy(t0(), window(60.0, Some(t0() + Duration::hours(3))), None);
    let fresh = view_at(&reading, t0()).forecast;
    assert_eq!(
        view_at(&reading, t0() + Duration::minutes(40)).forecast,
        fresh
    );
    assert_eq!(empty_label(fresh), "Empty at 13:20");

    // After the reset, the old reading predicts nothing.
    let after = t0() + Duration::hours(4);
    assert_eq!(view_at(&reading, after).forecast, Forecast::Unavailable);
}

#[test]
fn forecast_needs_five_percent_of_the_window() {
    let forecast = |kind, elapsed: Duration, total: Duration| {
        let reset = t0() + total - elapsed;
        forecast_window(&window(20.0, Some(reset)), kind, t0(), 0)
    };
    let five = Duration::hours(5);
    let week = Duration::days(7);
    let early = Duration::minutes(14);
    let ready = Duration::minutes(15);
    assert_eq!(
        forecast(AllowanceKind::FiveHour, early, five),
        Forecast::Unavailable
    );
    empty_label(forecast(AllowanceKind::FiveHour, ready, five));
    let early = Duration::hours(8);
    let ready = Duration::hours(9);
    assert_eq!(
        forecast(AllowanceKind::SevenDay, early, week),
        Forecast::Unavailable
    );
    empty_label(forecast(AllowanceKind::SevenDay, ready, week));
}

#[test]
fn used_up_window_is_empty_now() {
    let used_up = window(100.0, Some(t0() + Duration::hours(3)));
    let expected = Forecast::EmptyAt {
        at: t0(),
        label: "Empty now".into(),
    };
    assert_eq!(
        forecast_window(&used_up, AllowanceKind::FiveHour, t0(), 0),
        expected
    );
    let view = view_at(&healthy(t0(), used_up, None), t0() + Duration::hours(1));
    assert_eq!(view.forecast, expected);
}

#[test]
fn forecast_names_the_weekday_when_it_is_not_today() {
    // Monday 12:00, 40% used in 2 days: the last 60% takes 3 days, so Thursday 12:00.
    let week = window(40.0, Some(t0() + Duration::days(5)));
    let forecast = |offset| forecast_window(&week, AllowanceKind::SevenDay, t0(), offset);
    assert_eq!(empty_label(forecast(0)), "Empty Thu 12:00");
    assert_eq!(empty_label(forecast(330)), "Empty Thu 17:30");

    // The local date decides, not the UTC date: 13:20 UTC is after midnight at UTC+11.
    let five = window(60.0, Some(t0() + Duration::hours(3)));
    let label = empty_label(forecast_window(&five, AllowanceKind::FiveHour, t0(), 660));
    assert_eq!(label, "Empty Tue 00:20");
}

// ===== M9 / M11 — alerts =====

fn check_pair(before: UsageWindow, after: UsageWindow, at: DateTime<Utc>) -> usize {
    let mut tracker = NotificationTracker::new();
    let alerts = AlertsConfig {
        low_thresholds: vec![],
        ..AlertsConfig::default()
    };
    tracker.check(&healthy(t0(), before, None), &alerts, NOON);
    tracker
        .check(&healthy(at, after, None), &alerts, NOON)
        .len()
}

#[test]
fn reset_alert_follows_the_reset_time_and_not_the_new_usage() {
    let old = t0() + Duration::hours(1);
    let new = old + Duration::hours(5);
    let after = old + secs(30);
    for (before, now_used) in [(80.0, 0.0), (80.0, 12.0), (5.0, 12.0)] {
        assert_eq!(
            check_pair(
                window(before, Some(old)),
                window(now_used, Some(new)),
                after
            ),
            1,
            "{before}% -> {now_used}%"
        );
    }

    // The reset time moved a little and the old one has not passed: no reset.
    let jitter = window(39.0, Some(old + secs(61)));
    assert_eq!(
        check_pair(window(40.0, Some(old)), jitter, t0() + secs(60)),
        0
    );
    // The old time passed, but the new one is only jitter.
    let jitter = window(40.0, Some(old + secs(60)));
    assert_eq!(check_pair(window(40.0, Some(old)), jitter, after), 0);
    // A window that nobody used has nothing to report.
    let unused = window(0.0, Some(new));
    assert_eq!(check_pair(window(0.0, Some(old)), unused, after), 0);
}

#[test]
fn disabled_provider_sends_no_alerts_and_keeps_no_old_baseline() {
    let mut state = AppState::new(Config::default());
    let reset = Some(t0() + Duration::hours(4));
    let reading = |used| Msg::Fetched(healthy(t0(), window(used, reset), None));
    reduce(&mut state, reading(10.0), t0(), NOON);

    let mut off = Config::default();
    off.claude.enabled = false;
    reduce(&mut state, Msg::SettingsApplied(Box::new(off)), t0(), NOON);
    for used in [10.0, 95.0, 10.0] {
        assert_eq!(
            notification_count(&reduce(&mut state, reading(used), t0(), NOON)),
            0
        );
    }

    reduce(&mut state, Msg::SettingsApplied(Box::default()), t0(), NOON);
    assert_eq!(
        notification_count(&reduce(&mut state, reading(95.0), t0(), NOON)),
        0
    );
}

// ===== M12 — project paths =====

#[test]
fn one_folder_is_one_project_however_its_path_is_written() {
    let paths = [
        "c:/users/dev/myapp/",
        r"C:\Users\Dev\MyApp",
        r"c:\users\dev\myapp",
        r"C:\Users\Dev\MyApp\\",
    ];
    let records: Vec<UsageRecord> = paths
        .iter()
        .enumerate()
        .map(|(i, path)| UsageRecord {
            project_path: Some((*path).into()),
            ..record(ProviderId::Claude, &format!("r{i}"), 1)
        })
        .collect();
    let mut reversed = records.clone();
    reversed.reverse();
    for rows in [records, reversed] {
        let projects = build_local_usage_report(&rows, &[], t0()).projects;
        assert_eq!(projects.len(), 1);
        assert_eq!(projects[0].project_path, r"C:\Users\Dev\MyApp");
        assert_eq!(projects[0].project_name, "MyApp");
        assert_eq!(projects[0].total_tokens, 404);
    }
}

#[test]
fn a_drive_root_stays_a_path() {
    let root = UsageRecord {
        project_path: Some(r"C:\".into()),
        ..record(ProviderId::Claude, "r", 1)
    };
    let projects = build_local_usage_report(&[root], &[], t0()).projects;
    assert_eq!(projects[0].project_path, r"C:\");
}

// ===== M13 / L3 / L5 / L8 — one wording and one rounding =====

#[test]
fn usage_tab_uses_the_shared_stale_threshold() {
    let freshness = |age: i64| {
        let row = AllowanceObservation {
            provider: ProviderId::Claude,
            observed_at: ObservedAt(t0() - secs(age)),
            poll_interval_seconds: 60,
            five_hour: Some(window(10.0, None)),
            seven_day: None,
            fetch_error: None,
        };
        let rows = [row];
        let filter = AllowanceFilter::default();
        let report =
            build_allowance_report(&rows, &rows, &rows, filter, t0(), &[ProviderId::Claude]);
        let chart = &report.providers[0];
        (chart.freshness_label.clone(), chart.detail_label.clone())
    };
    assert_eq!(freshness(300), ("Updated 5m ago".into(), String::new()));
    assert_eq!(
        freshness(301),
        ("Last seen 5m ago".into(), "Stale reading".into())
    );
}

#[test]
fn a_report_for_an_old_filter_is_ignored() {
    let mut state = AppState::new(Config::default());
    let report = |filter| AllowanceReport {
        filter,
        range_start: t0() - Duration::days(1),
        range_end: t0(),
        folds: vec![],
        providers: vec![],
    };
    let old = state.allowance_filter;
    let selected = AllowanceFilter {
        window: AllowanceKind::FiveHour,
        period: AllowancePeriod::Hours24,
    };
    reduce(
        &mut state,
        Msg::AllowanceFilterChanged(selected),
        t0(),
        NOON,
    );
    reduce(&mut state, Msg::AllowanceLoaded(report(old)), t0(), NOON);
    assert_eq!(state.allowance_report, None);
    reduce(
        &mut state,
        Msg::AllowanceLoaded(report(selected)),
        t0(),
        NOON,
    );
    assert_eq!(state.allowance_report, Some(report(selected)));
}

#[test]
fn every_surface_rounds_the_remaining_percentage_down() {
    let five = window(0.4, Some(t0() + Duration::hours(3)));
    let week = window(0.4, Some(t0() + Duration::days(3)));
    let view = view_at(&healthy(t0(), five, Some(week)), t0());
    assert_eq!(view.five_hour.remaining_pct, Some(99));
    assert_eq!(view.seven_day.remaining_pct, Some(99));
    for text in [&view.taskbar_text, &view.tray_line, &view.tooltip] {
        assert!(text.contains("99%") && !text.contains("100%"), "{text}");
    }
    assert!(view.tray_line.ends_with("week 99%"));
}

#[test]
fn one_invalid_alert_field_does_not_reset_the_others() {
    let config = Config::from_toml_lenient(
        r#"
[alerts]
low_thresholds = "many"
reset_alerts = false
quiet_hours_enabled = true
quiet_hours_start = "9:00"
quiet_hours_end = 7
"#,
    );
    let expected = AlertsConfig {
        low_thresholds: vec![50, 30, 10],
        reset_alerts: false,
        quiet_hours_enabled: true,
        quiet_hours_start: "9:00".into(),
        quiet_hours_end: "08:00".into(),
    };
    assert_eq!(config.alerts, expected);

    let thresholds = |list: &str| {
        Config::from_toml_lenient(&format!("[alerts]\nlow_thresholds = {list}"))
            .alerts
            .low_thresholds
    };
    assert_eq!(thresholds(r#"[40, "x", 300, 0]"#), [40]);
    assert_eq!(thresholds("[300]"), [50, 30, 10]);
    assert_eq!(thresholds("[]"), Vec::<u8>::new());
}

#[test]
fn quiet_hours_accept_a_single_digit_hour() {
    assert_eq!(parse_hhmm("8:00"), Some((8, 0)));
    for invalid in ["8:0", "+8:00", ":00", "008:00", "24:00"] {
        assert_eq!(parse_hhmm(invalid), None, "{invalid}");
    }
}

// ===== Codex PR follow-up: reconcile each ledger record with a counter only once =====

#[test]
fn codex_ledger_record_reconciles_with_counter_only_once() {
    // One owned ledger record plus two identical counter deltas within 5s in the same turn.
    let single_file = [
        r#"{"type":"session_meta","payload":{"id":"sess-1","cwd":"C:\\code\\app"}}"#,
        r#"{"type":"turn_context","payload":{"turn_id":"turn-1","model":"gpt-5.4"}}"#,
        r#"{"type":"event_msg","timestamp":"2026-10-26T10:00:01Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":100,"cached_input_tokens":20,"output_tokens":30,"reasoning_output_tokens":0}}}}"#,
        r#"{"type":"token_usage_record","timestamp":"2026-10-26T10:00:02Z","payload":{"response_id":"resp-1","usage":{"input_tokens":100,"cached_input_tokens":20,"output_tokens":30}}}"#,
        r#"{"type":"event_msg","timestamp":"2026-10-26T10:00:03Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":200,"cached_input_tokens":40,"output_tokens":60,"reasoning_output_tokens":0}}}}"#,
    ];

    let parsed = parse_codex_log(single_file, "fb");
    assert_eq!(
        parsed.records.len(),
        2,
        "single-file parse must keep ledger + unmatched counter"
    );

    // Passing parsed records through merge_codex_records must NOT consume the second counter!
    let merged = merge_codex_records(&parsed.records);
    assert_eq!(
        merged.len(),
        2,
        "merge_codex_records must not reconcile the same ledger record a second time"
    );
    let total_tokens: u64 = merged.iter().map(record_total_tokens).sum();
    assert_eq!(total_tokens, 260);

    // Archived copy holding only the same ledger record must still preserve both records.
    let archive = [
        r#"{"type":"session_meta","payload":{"id":"sess-1","cwd":"C:\\code\\app"}}"#,
        r#"{"type":"turn_context","payload":{"turn_id":"turn-1","model":"gpt-5.4"}}"#,
        r#"{"type":"token_usage_record","timestamp":"2026-10-26T10:00:02Z","payload":{"response_id":"resp-1","usage":{"input_tokens":100,"cached_input_tokens":20,"output_tokens":30}}}"#,
    ];
    let mut combined = parsed.records.clone();
    combined.extend(parse_codex_log(archive, "fb").records);
    let merged_with_archive = merge_codex_records(&combined);
    assert_eq!(merged_with_archive.len(), 2);

    // Cross-file reconciliation still works when ledger and counter arrive in separate files.
    let counter_only = [
        r#"{"type":"session_meta","payload":{"id":"sess-2","cwd":"C:\\code\\app"}}"#,
        r#"{"type":"turn_context","payload":{"turn_id":"turn-2","model":"gpt-5.4"}}"#,
        r#"{"type":"event_msg","timestamp":"2026-10-26T10:00:01Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":100,"cached_input_tokens":20,"output_tokens":30,"reasoning_output_tokens":0}}}}"#,
    ];
    let ledger_only = [
        r#"{"type":"session_meta","payload":{"id":"sess-2","cwd":"C:\\code\\app"}}"#,
        r#"{"type":"turn_context","payload":{"turn_id":"turn-2","model":"gpt-5.4"}}"#,
        r#"{"type":"token_usage_record","timestamp":"2026-10-26T10:00:02Z","payload":{"response_id":"resp-2","usage":{"input_tokens":100,"cached_input_tokens":20,"output_tokens":30}}}"#,
    ];
    let mut split = parse_codex_log(counter_only, "fb").records;
    split.extend(parse_codex_log(ledger_only, "fb").records);
    let merged_split = merge_codex_records(&split);
    assert_eq!(
        merged_split.len(),
        1,
        "unreconciled ledger and counter from different files must still reconcile"
    );

    // Full log (ledger + counter) merged with a truncated copy containing ONLY the counter
    // (before the ledger row was written) must still count 1 request (130 tokens), not 2 (260).
    let full_one = [
        r#"{"type":"session_meta","payload":{"id":"sess-3","cwd":"C:\\code\\app"}}"#,
        r#"{"type":"turn_context","payload":{"turn_id":"turn-3","model":"gpt-5.4"}}"#,
        r#"{"type":"event_msg","timestamp":"2026-10-26T10:00:01Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":100,"cached_input_tokens":20,"output_tokens":30,"reasoning_output_tokens":0}}}}"#,
        r#"{"type":"token_usage_record","timestamp":"2026-10-26T10:00:02Z","payload":{"response_id":"resp-3","usage":{"input_tokens":100,"cached_input_tokens":20,"output_tokens":30}}}"#,
    ];
    let truncated_one = &full_one[..3];
    let mut trunc_comb = parse_codex_log(full_one, "fb").records;
    trunc_comb.extend(parse_codex_log(truncated_one.iter().copied(), "fb").records);
    let merged_trunc = merge_codex_records(&trunc_comb);
    assert_eq!(merged_trunc.len(), 1);
    assert_eq!(
        merged_trunc.iter().map(record_total_tokens).sum::<u64>(),
        130
    );

    // Two requests in the full log merged with a copy truncated after the second counter
    // (missing the ledger row): must keep 2 requests (260 tokens), not 3 (390).
    let truncated_two = [
        single_file[0],
        single_file[1],
        single_file[2],
        single_file[4],
    ];
    let mut trunc_two_comb = parsed.records.clone();
    trunc_two_comb.extend(parse_codex_log(truncated_two, "fb").records);
    let merged_trunc_two = merge_codex_records(&trunc_two_comb);
    assert_eq!(merged_trunc_two.len(), 2);
    assert_eq!(
        merged_trunc_two
            .iter()
            .map(record_total_tokens)
            .sum::<u64>(),
        260
    );
}
