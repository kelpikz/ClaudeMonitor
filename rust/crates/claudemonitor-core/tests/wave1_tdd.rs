//! Wave 1 TDD tests: wording, cli_command, placement (including proptest),
//! scheduler, nudge, notifications, and view (including insta snapshots).

use std::collections::HashMap;

use chrono::{DateTime, Duration, TimeZone, Utc};
use proptest::prelude::*;

use claudemonitor_core::cli_command::{
    claude_cli_arguments, codex_cli_arguments, extract_codex_default_model_from_toml,
    extract_codex_mcp_servers_from_toml, format_command_line, parse_claude_cli_reply,
    parse_codex_cli_reply, quote_command_line,
};
use claudemonitor_core::config::{AlertsConfig, Config, ProviderConfig, ThresholdsConfig};
use claudemonitor_core::models::{
    AllowanceKind, CardDesign, CliReply, EffortLevel, FetchError, Forecast, IconColor, ProviderId,
    Reading, Rect, SurfaceFailureReason, UsageWindow,
};
use claudemonitor_core::notifications::{NotificationTracker, is_in_quiet_hours, parse_hhmm};
use claudemonitor_core::nudge::{NudgeStateMachine, future_reset_time, nudge_reason};
use claudemonitor_core::placement::{place_taskbar_label, to_taskbar_relative};
use claudemonitor_core::scheduler::{PollScheduler, ProviderSchedule};
use claudemonitor_core::time::{ObservedAt, ResetsAt, RunEndedAt};
use claudemonitor_core::view::{
    ProviderViewContext, build_provider_view, build_taskbar_label_view, build_tray_view,
    build_usage_card_view, clean_reading, forecast_window, icon_color_for_utilization,
    remaining_pct_floor, stale_threshold_seconds,
};
use claudemonitor_core::wording::{
    ALL_FETCH_ERRORS, MAX_TRAY_TOOLTIP_CHARS, ManualRunPhase, ManualRunState,
    NO_PROVIDER_MENU_STATUS, NO_PROVIDER_TOOLTIP, clamp_tooltip, error_display,
    format_compact_tokens, format_countdown_compact, format_countdown_long, format_elapsed,
    format_manual_run_text, format_money, format_tokens_with_commas, format_updated_line,
};

fn now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 6, 20, 12, 0, 0).unwrap()
}

fn reading(
    provider: ProviderId,
    observed_at: DateTime<Utc>,
    five_hour: Option<UsageWindow>,
    seven_day: Option<UsageWindow>,
    error: Option<FetchError>,
) -> Reading {
    Reading {
        provider,
        observed_at: ObservedAt(observed_at),
        five_hour,
        seven_day,
        error,
        status_code: if error.is_none() { Some(200) } else { None },
        retry_after_seconds: None,
    }
}

// =========================================================================
// 1. wording.rs — policy table, formatting, manual run text, snapshots
// =========================================================================

#[test]
fn fetch_error_policy_table_covers_every_variant_for_every_provider() {
    for &err in &ALL_FETCH_ERRORS {
        for provider in ProviderId::ALL {
            let normal = error_display(err, provider, "2m", false);
            assert!(!normal.short_taskbar_label.is_empty());
            assert!(!normal.menu_status_prefix.is_empty());
            assert!(!normal.tooltip_sentence.is_empty());

            let exhausted = error_display(err, provider, "2m", true);
            if err == FetchError::TokenExpired {
                assert_eq!(exhausted.short_taskbar_label, "sign in");
                assert_eq!(exhausted.menu_status_prefix, "Sign-in needed");
                assert!(exhausted.tooltip_sentence.contains("login"));
            } else {
                assert_eq!(exhausted, normal);
            }
        }
    }
}

#[test]
fn wording_error_table_snapshot() {
    let rows: Vec<String> = ALL_FETCH_ERRORS
        .iter()
        .map(|&err| {
            let c = error_display(err, ProviderId::Claude, "3m", false);
            let x = error_display(err, ProviderId::Codex, "3m", false);
            format!(
                "{err:?} | {} | {} | claude={} | codex={}",
                c.short_taskbar_label, c.menu_status_prefix, c.tooltip_sentence, x.tooltip_sentence
            )
        })
        .collect();
    insta::assert_snapshot!(rows.join("\n"), @r###"
    NoCredentials | not logged in | Not logged in | claude=Claude credentials not found — log in via Claude Code | codex=Codex credentials not found — log in via Codex
    TokenExpired | token expired | Token expired | claude=Claude token expired — start Claude Code to refresh | codex=Codex token expired — start Codex to refresh
    RateLimited | rate limited | Rate limited | claude=Rate limited — too many requests, will retry | codex=Rate limited — too many requests, will retry
    Timeout | offline | Offline | claude=Offline — last update 3m ago | codex=Offline — last update 3m ago
    Offline | offline | Offline | claude=Offline — last update 3m ago | codex=Offline — last update 3m ago
    BadResponse | bad response | Error | claude=Unexpected API response — see log for details | codex=Unexpected API response — see log for details
    NoData | no data | Error | claude=No usage data yet | codex=No usage data yet
    Unknown | unavailable | Error | claude=Internal error — see log | codex=Internal error — see log
    "###);
}

#[test]
fn countdown_age_and_number_formatting() {
    let t = now();
    assert_eq!(format_countdown_long(None, t), "unknown");
    assert_eq!(
        format_countdown_long(
            Some(ResetsAt(t + Duration::days(3) + Duration::hours(4))),
            t
        ),
        "3d 4h"
    );
    assert_eq!(
        format_countdown_long(
            Some(ResetsAt(t + Duration::hours(2) + Duration::minutes(15))),
            t
        ),
        "2h 15m"
    );
    assert_eq!(
        format_countdown_long(
            Some(ResetsAt(t + Duration::minutes(4) + Duration::seconds(9))),
            t
        ),
        "4m 9s"
    );
    assert_eq!(
        format_countdown_long(Some(ResetsAt(t + Duration::seconds(20))), t),
        "20s"
    );
    assert_eq!(
        format_countdown_long(Some(ResetsAt(t - Duration::seconds(5))), t),
        "0s"
    );

    assert_eq!(format_countdown_compact(None, t), "unknown");
    assert_eq!(
        format_countdown_compact(Some(ResetsAt(t + Duration::hours(3))), t),
        "3h 0m"
    );
    assert_eq!(
        format_countdown_compact(Some(ResetsAt(t + Duration::minutes(14))), t),
        "14m"
    );
    assert_eq!(
        format_countdown_compact(Some(ResetsAt(t + Duration::seconds(42))), t),
        "under a minute"
    );

    assert_eq!(format_elapsed(-5), "0s");
    assert_eq!(format_elapsed(15), "15s");
    assert_eq!(format_elapsed(120), "2m");
    assert_eq!(format_elapsed(7200), "2h");
    assert_eq!(
        format_updated_line(ObservedAt(t - Duration::seconds(15)), t),
        "Updated (15 seconds ago)"
    );

    assert_eq!(format_tokens_with_commas(0), "0");
    assert_eq!(format_tokens_with_commas(1234567), "1,234,567");
    assert_eq!(format_compact_tokens(360), "360");
    assert_eq!(format_compact_tokens(1_500), "1.5K");
    assert_eq!(format_compact_tokens(2_000_000), "2M");
    assert_eq!(format_money(None), "Unpriced");
    assert_eq!(format_money(Some(0.003)), "<$0.01");
    assert_eq!(format_money(Some(12.345)), "$12.35");

    let long = "a".repeat(200);
    let clamped = clamp_tooltip(&long, MAX_TRAY_TOOLTIP_CHARS);
    assert_eq!(clamped.chars().count(), MAX_TRAY_TOOLTIP_CHARS);
    assert!(clamped.ends_with('…'));
}

#[test]
fn manual_run_text_snapshot() {
    assert_eq!(
        format_manual_run_text(ProviderId::Claude, &ManualRunState::default()),
        ""
    );

    let copied = ManualRunState {
        phase: ManualRunPhase::Copied,
        command: "claude -p hi".into(),
        reply: None,
    };
    assert_eq!(
        format_manual_run_text(ProviderId::Claude, &copied),
        "Command copied to the clipboard:\nclaude -p hi"
    );

    let running = ManualRunState {
        phase: ManualRunPhase::Running,
        command: "claude -p hi".into(),
        reply: None,
    };
    assert_eq!(
        format_manual_run_text(ProviderId::Claude, &running),
        "Running…\nclaude -p hi"
    );

    let ok = ManualRunState {
        phase: ManualRunPhase::Finished,
        command: "claude -p hi".into(),
        reply: Some(CliReply {
            succeeded: true,
            detail: String::new(),
            input_tokens: Some(1250),
            output_tokens: Some(4),
            reply_text: "Hello\nworld".into(),
            cost_usd: Some(0.0012),
            duration_seconds: Some(3.46),
        }),
    };
    insta::assert_snapshot!(format_manual_run_text(ProviderId::Claude, &ok), @r###"
    Succeeded in 3.5 s.
    Reply: Hello world
    Tokens: 1,250 in, 4 out
    Cost: $0.0012

    Command:
    claude -p hi
    "###);

    let codex_fail = ManualRunState {
        phase: ManualRunPhase::Finished,
        command: "codex exec hi".into(),
        reply: Some(CliReply {
            succeeded: false,
            detail: "Not authenticated".into(),
            input_tokens: None,
            output_tokens: None,
            reply_text: String::new(),
            cost_usd: None,
            duration_seconds: Some(1.2),
        }),
    };
    insta::assert_snapshot!(format_manual_run_text(ProviderId::Codex, &codex_fail), @r###"
    Failed after 1.2 s.
    Not authenticated

    Command:
    codex exec hi
    "###);
}

// =========================================================================
// 2. cli_command.rs — lean argv, PowerShell 5.1 safety, reply parsers
// =========================================================================

#[test]
fn claude_cli_args_are_lean_never_bare_and_powershell_safe() {
    let args = claude_cli_arguments("haiku", EffortLevel::Default);
    assert!(!args.iter().any(|a| a == "--bare"));
    assert!(args.iter().any(|a| a == "--setting-sources="));
    assert!(args.iter().any(|a| a == "--tools="));
    assert!(args.iter().all(|a| !a.is_empty()));
    assert!(args.windows(2).any(|w| w == ["--model", "haiku"]));
    assert!(args.windows(2).any(|w| w == ["--effort", "low"]));
    assert_eq!(args.last().map(String::as_str), Some("hi"));

    let no_model = claude_cli_arguments("", EffortLevel::High);
    assert!(!no_model.iter().any(|a| a == "--model"));
    assert!(no_model.windows(2).any(|w| w == ["--effort", "high"]));
}

#[test]
fn codex_cli_args_disable_features_via_c_and_strip_mcps_without_quotes() {
    let mcps = vec![
        "github".to_string(),
        "bad name!".to_string(),
        "my_mcp-2".to_string(),
    ];
    let args = codex_cli_arguments("gpt-5.4-mini", EffortLevel::Default, &mcps);
    assert!(!args.iter().any(|a| a == "--disable"));
    assert!(args.windows(2).any(|w| w == ["-m", "gpt-5.4-mini"]));
    assert!(
        args.windows(2)
            .any(|w| w == ["-c", "model_reasoning_effort=low"])
    );
    assert!(
        args.windows(2)
            .any(|w| w == ["-c", "features.shell_tool=false"])
    );
    assert!(
        args.windows(2)
            .any(|w| w == ["-c", "mcp_servers.github.enabled=false"])
    );
    assert!(
        args.windows(2)
            .any(|w| w == ["-c", "mcp_servers.my_mcp-2.enabled=false"])
    );
    assert!(!args.iter().any(|a| a.contains("bad name")));
    // No `-c` value contains a double quote (PowerShell 5.1 strips inner quotes).
    for pair in args.windows(2) {
        if pair[0] == "-c" {
            assert!(!pair[1].contains('"'), "quoted -c arg: {}", pair[1]);
        }
    }

    let line = format_command_line(ProviderId::Codex, "", EffortLevel::Low, &mcps);
    assert!(line.starts_with("codex exec "));
    assert!(line.contains("\"instructions=Reply briefly.\""));
    assert_eq!(
        quote_command_line(&[
            "claude".into(),
            "--system-prompt".into(),
            "Reply briefly.".into()
        ]),
        "claude --system-prompt \"Reply briefly.\""
    );
}

#[test]
fn codex_toml_helpers_extract_mcp_servers_and_profile_model() {
    let toml_doc = r#"
model = "gpt-5.4"
profile = "fast"

[profiles.fast]
model = "gpt-5.4-mini"

[mcp_servers.linear]
command = "npx"

[mcp_servers."quoted space"]
command = "npx"
"#;
    assert_eq!(
        extract_codex_default_model_from_toml(toml_doc),
        "gpt-5.4-mini"
    );
    assert_eq!(
        extract_codex_mcp_servers_from_toml(toml_doc),
        vec!["linear".to_string()]
    );
}

#[test]
fn cli_reply_parsers_handle_claude_and_codex_success_and_error() {
    let claude_ok = r#"{"is_error":false,"result":"Hi!","total_cost_usd":0.0015,"usage":{"input_tokens":10,"cache_creation_input_tokens":200,"cache_read_input_tokens":300,"output_tokens":5}}"#;
    let r = parse_claude_cli_reply(0, claude_ok, "");
    assert!(r.succeeded);
    assert_eq!(r.reply_text, "Hi!");
    assert_eq!(r.input_tokens, Some(510));
    assert_eq!(r.output_tokens, Some(5));
    assert_eq!(r.cost_usd, Some(0.0015));

    let claude_err = r#"{"is_error":true,"result":"OAuth token expired"}"#;
    let r_err = parse_claude_cli_reply(0, claude_err, "");
    assert!(!r_err.succeeded);
    assert_eq!(r_err.detail, "OAuth token expired");

    let codex_ok = concat!(
        "{\"type\":\"error\",\"message\":\"transient retry\"}\n",
        "{\"type\":\"item.completed\",\"item\":{\"type\":\"agent_message\",\"text\":\"ok\"}}\n",
        "{\"type\":\"turn.completed\",\"usage\":{\"input_tokens\":1900,\"output_tokens\":3}}\n"
    );
    let cr = parse_codex_cli_reply(0, codex_ok, "");
    assert!(cr.succeeded);
    assert_eq!(cr.reply_text, "ok");
    assert_eq!(cr.input_tokens, Some(1900));
    assert_eq!(cr.output_tokens, Some(3));
    assert_eq!(cr.cost_usd, None);

    let codex_fail = "{\"type\":\"turn.failed\",\"error\":{\"message\":\"{\\\"error\\\":{\\\"message\\\":\\\"Sign in required\\\"}}\"}}\n";
    let cf = parse_codex_cli_reply(1, codex_fail, "");
    assert!(!cf.succeeded);
    assert_eq!(cf.detail, "Sign in required");
}

// =========================================================================
// 3. placement.rs — geometry + proptest non-overlap invariant
// =========================================================================

#[test]
fn placement_places_left_of_tray_and_steps_around_siblings() {
    let taskbar = Rect::new(0, 1032, 1920, 1080);
    let tray = Rect::new(1720, 1032, 1920, 1080);

    let slot = place_taskbar_label(taskbar, tray, 140, 32, &[]).unwrap();
    assert_eq!(slot, Rect::new(1580, 1040, 1720, 1072));
    assert_eq!(
        to_taskbar_relative(slot, taskbar),
        Rect::new(1580, 8, 1720, 40)
    );

    // Sibling abutting tray forces label to step left of the sibling.
    let widget = Rect::new(1600, 1032, 1720, 1080);
    let slot2 = place_taskbar_label(taskbar, tray, 140, 32, &[widget]).unwrap();
    assert_eq!(slot2, Rect::new(1460, 1040, 1600, 1072));
    assert!(!slot2.intersects(widget));

    // Crowded taskbar returns NoRoom rather than overlapping.
    let huge_blocker = Rect::new(0, 1032, 1700, 1080);
    assert_eq!(
        place_taskbar_label(taskbar, tray, 140, 32, &[huge_blocker]),
        Err(SurfaceFailureReason::NoRoom)
    );
}

proptest! {
    #[test]
    fn placement_never_overlaps_visible_siblings_and_stays_in_taskbar(
        tb_left in -2000i32..2000,
        tb_top in 0i32..2000,
        tb_width in 100i32..3840,
        tb_height in 24i32..96,
        tray_width in 20i32..400,
        label_width in 10i32..300,
        label_height in 10i32..80,
        sibling_specs in prop::collection::vec((0i32..3840, 1i32..400, -20i32..100, 1i32..100), 0..12),
    ) {
        let taskbar = Rect::new(tb_left, tb_top, tb_left + tb_width, tb_top + tb_height);
        let tray_left = (taskbar.right - tray_width).max(taskbar.left);
        let tray = Rect::new(tray_left, taskbar.top, taskbar.right, taskbar.bottom);
        let siblings: Vec<Rect> = sibling_specs
            .into_iter()
            .map(|(dx, w, dy, h)| {
                Rect::new(tb_left + dx, tb_top + dy, tb_left + dx + w, tb_top + dy + h)
            })
            .collect();

        if let Ok(placed) = place_taskbar_label(taskbar, tray, label_width, label_height, &siblings) {
            prop_assert_eq!(placed.width(), label_width);
            prop_assert_eq!(placed.height(), label_height);
            prop_assert!(placed.left >= taskbar.left);
            prop_assert!(placed.right <= taskbar.right);
            prop_assert!(placed.top >= taskbar.top);
            prop_assert!(placed.bottom <= taskbar.bottom);
            prop_assert!(placed.right <= tray.left);
            for sibling in &siblings {
                prop_assert!(!placed.intersects(*sibling), "placed {:?} overlapped {:?}", placed, sibling);
            }
        }
    }
}

// =========================================================================
// 4. scheduler.rs — per-provider schedule & 429 backoff
// =========================================================================

#[test]
fn scheduler_handles_retry_after_headerless_429_recovery_and_user_refresh() {
    let t0 = now();
    let mut sched = ProviderSchedule::new(60);
    assert!(sched.is_due(t0));
    assert!(sched.mark_started());
    assert!(!sched.mark_started(), "duplicate in-flight rejected");
    assert!(
        !sched.request_user_refresh(t0),
        "in-flight blocks user refresh"
    );

    // 429 with Retry-After=20 polls no sooner than the baseline (60).
    let mut r429 = reading(
        ProviderId::Claude,
        t0,
        None,
        None,
        Some(FetchError::RateLimited),
    );
    r429.status_code = Some(429);
    r429.retry_after_seconds = Some(20);
    assert_eq!(sched.on_reading(&r429, t0), 60);
    assert!(sched.is_in_retry_after(t0 + Duration::seconds(10)));
    assert!(
        !sched.request_user_refresh(t0 + Duration::seconds(10)),
        "Retry-After blocks user refresh"
    );

    // 429 with Retry-After=180 respected.
    r429.retry_after_seconds = Some(180);
    let t1 = t0 + Duration::seconds(60);
    assert_eq!(sched.on_reading(&r429, t1), 180);
    assert!(!sched.request_user_refresh(t1 + Duration::seconds(100)));
    assert!(sched.request_user_refresh(t1 + Duration::seconds(180)));

    // Headerless 429 doubles up to max(600, baseline).
    let mut s2 = ProviderSchedule::new(60);
    let mut headerless = reading(
        ProviderId::Claude,
        t0,
        None,
        None,
        Some(FetchError::RateLimited),
    );
    headerless.status_code = Some(429);
    assert_eq!(s2.on_reading(&headerless, t0), 120);
    assert_eq!(s2.on_reading(&headerless, t0), 240);
    assert_eq!(s2.on_reading(&headerless, t0), 480);
    assert_eq!(s2.on_reading(&headerless, t0), 600);
    assert_eq!(s2.on_reading(&headerless, t0), 600);

    // Other errors keep interval unchanged.
    let offline = reading(
        ProviderId::Claude,
        t0,
        None,
        None,
        Some(FetchError::Offline),
    );
    assert_eq!(s2.on_reading(&offline, t0), 600);

    // 200 reduces by 5s toward baseline.
    let ok = reading(
        ProviderId::Claude,
        t0,
        Some(UsageWindow {
            utilization_pct: 10.0,
            resets_at: Some(ResetsAt(t0 + Duration::hours(4))),
        }),
        None,
        None,
    );
    assert_eq!(s2.on_reading(&ok, t0), 595);

    // Independent per-provider schedules in PollScheduler.
    let mut ps = PollScheduler::new(60);
    ps.get_mut(ProviderId::Claude).on_reading(&r429, t0);
    assert!(ps.get(ProviderId::Codex).is_due(t0));
    assert!(
        !ps.get(ProviderId::Claude)
            .is_due(t0 + Duration::seconds(60))
    );
}

// =========================================================================
// 5. nudge.rs — unified NudgeStateMachine
// =========================================================================

#[test]
fn nudge_state_machine_renewal_wake_proof_cooldown_and_breaker() {
    let t0 = now();
    let cfg = ProviderConfig::claude_default();

    // TokenExpired -> RenewToken
    let expired = reading(
        ProviderId::Claude,
        t0,
        None,
        None,
        Some(FetchError::TokenExpired),
    );
    assert_eq!(
        nudge_reason(&expired),
        Some(claudemonitor_core::models::NudgeReason::RenewToken)
    );

    // 0% with no future reset -> WakeSession
    let idle = reading(
        ProviderId::Claude,
        t0,
        Some(UsageWindow {
            utilization_pct: 0.0,
            resets_at: None,
        }),
        None,
        None,
    );
    assert_eq!(
        nudge_reason(&idle),
        Some(claudemonitor_core::models::NudgeReason::WakeSession)
    );

    // 0% WITH future reset -> still idle: only a proven wake suppresses the nudge
    let already_woken = reading(
        ProviderId::Claude,
        t0,
        Some(UsageWindow {
            utilization_pct: 0.0,
            resets_at: Some(ResetsAt(t0 + Duration::hours(4))),
        }),
        None,
        None,
    );
    assert_eq!(
        future_reset_time(&already_woken),
        Some(ResetsAt(t0 + Duration::hours(4)))
    );
    assert_eq!(
        nudge_reason(&already_woken),
        Some(claudemonitor_core::models::NudgeReason::WakeSession)
    );

    // Full renewal proof + breaker test:
    let mut sm = NudgeStateMachine::new();
    assert_eq!(
        sm.evaluate(&expired, &cfg, t0),
        Some(claudemonitor_core::models::NudgeReason::RenewToken)
    );
    assert!(sm.is_in_flight());
    // CLI reports success, but next fetch is offline (defers judgment), then still TokenExpired (counts as failure!)
    sm.on_nudge_finished(false, true, RunEndedAt(t0 + Duration::seconds(5)));
    let offline = reading(
        ProviderId::Claude,
        t0 + Duration::seconds(10),
        None,
        None,
        Some(FetchError::Offline),
    );
    assert_eq!(
        sm.evaluate(&offline, &cfg, t0 + Duration::seconds(10)),
        None
    );
    assert_eq!(sm.consecutive_failures(), 0);

    let still_expired = reading(
        ProviderId::Claude,
        t0 + Duration::seconds(20),
        None,
        None,
        Some(FetchError::TokenExpired),
    );
    assert_eq!(
        sm.evaluate(&still_expired, &cfg, t0 + Duration::seconds(20)),
        None,
        "within cooldown"
    );
    assert_eq!(sm.consecutive_failures(), 1);

    // 2 more failures trip the 3-failure breaker.
    let t2 = t0 + Duration::seconds(901);
    assert!(sm.evaluate(&still_expired, &cfg, t2).is_some());
    sm.on_nudge_finished(false, false, RunEndedAt(t2 + Duration::seconds(2)));
    assert_eq!(sm.consecutive_failures(), 2);

    let t3 = t2 + Duration::seconds(901);
    assert!(sm.evaluate(&still_expired, &cfg, t3).is_some());
    sm.on_nudge_finished(false, false, RunEndedAt(t3 + Duration::seconds(2)));
    assert!(sm.is_exhausted());

    let t4 = t3 + Duration::seconds(901);
    assert_eq!(sm.evaluate(&still_expired, &cfg, t4), None);

    // Healthy reading needing no nudge re-arms breaker.
    let healthy = reading(
        ProviderId::Claude,
        t4,
        Some(UsageWindow {
            utilization_pct: 25.0,
            resets_at: Some(ResetsAt(t4 + Duration::hours(3))),
        }),
        None,
        None,
    );
    assert_eq!(sm.evaluate(&healthy, &cfg, t4), None);
    assert!(!sm.is_exhausted());
    assert_eq!(sm.consecutive_failures(), 0);
}

#[test]
fn nudge_wake_proof_suppresses_until_reset_or_fails_after_cooldown() {
    let t0 = now();
    let cfg = ProviderConfig::codex_default(); // wake_session = true, cooldown = 900
    let mut sm = NudgeStateMachine::new();

    let idle = |at: DateTime<Utc>| {
        reading(
            ProviderId::Codex,
            at,
            Some(UsageWindow {
                utilization_pct: 0.0,
                resets_at: None,
            }),
            None,
            None,
        )
    };
    assert_eq!(
        sm.evaluate(&idle(t0), &cfg, t0),
        Some(claudemonitor_core::models::NudgeReason::WakeSession)
    );
    sm.on_nudge_finished(false, true, RunEndedAt(t0 + Duration::seconds(5)));

    // Before 1 cooldown, API still reports 0% + no reset -> suppressed, no failure yet.
    assert_eq!(
        sm.evaluate(
            &idle(t0 + Duration::seconds(60)),
            &cfg,
            t0 + Duration::seconds(60)
        ),
        None
    );
    assert_eq!(sm.consecutive_failures(), 0);

    // After 1 cooldown, still no future reset and still 0% -> counts as failure and retries.
    let t_after = t0 + Duration::seconds(910);
    assert_eq!(
        sm.evaluate(&idle(t_after), &cfg, t_after),
        Some(claudemonitor_core::models::NudgeReason::WakeSession)
    );
    assert_eq!(sm.consecutive_failures(), 1);
    sm.on_nudge_finished(false, true, RunEndedAt(t_after + Duration::seconds(3)));

    // Now fetch returns a future reset -> proves wake and clears failures!
    let reset_time = t_after + Duration::hours(5);
    let proved = reading(
        ProviderId::Codex,
        t_after + Duration::seconds(30),
        Some(UsageWindow {
            utilization_pct: 0.0,
            resets_at: Some(ResetsAt(reset_time)),
        }),
        None,
        None,
    );
    assert_eq!(
        sm.evaluate(&proved, &cfg, t_after + Duration::seconds(30)),
        None
    );
    assert_eq!(sm.consecutive_failures(), 0);
}

// =========================================================================
// 6. notifications.rs — thresholds, resets, quiet hours
// =========================================================================

#[test]
fn notifications_handle_downward_crossings_resets_and_quiet_hours() {
    assert_eq!(parse_hhmm("22:00"), Some((22, 0)));
    assert_eq!(parse_hhmm("08:30"), Some((8, 30)));
    assert_eq!(parse_hhmm("25:00"), None);

    let overnight = AlertsConfig {
        quiet_hours_enabled: true,
        quiet_hours_start: "22:00".into(),
        quiet_hours_end: "08:00".into(),
        ..AlertsConfig::default()
    };
    assert!(is_in_quiet_hours((23, 30), &overnight));
    assert!(is_in_quiet_hours((7, 59), &overnight));
    assert!(!is_in_quiet_hours((8, 0), &overnight));
    assert!(!is_in_quiet_hours((14, 0), &overnight));

    let alerts = AlertsConfig::default(); // [50, 30, 10], reset_alerts = true
    let mut tracker = NotificationTracker::new();
    let t0 = now();
    let reset1 = ResetsAt(t0 + Duration::hours(3));

    // First good reading sets baseline without notifying.
    let r1 = reading(
        ProviderId::Claude,
        t0,
        Some(UsageWindow {
            utilization_pct: 40.0, // 60% remaining
            resets_at: Some(reset1),
        }),
        None,
        None,
    );
    assert!(tracker.check(&r1, &alerts, (12, 0)).is_empty());

    // Error preserves baseline.
    let err = reading(
        ProviderId::Claude,
        t0,
        None,
        None,
        Some(FetchError::Offline),
    );
    assert!(tracker.check(&err, &alerts, (12, 1)).is_empty());

    // Big drop from 60% -> 5% crosses 50, 30, and 10 in one poll!
    let r2 = reading(
        ProviderId::Claude,
        t0 + Duration::minutes(5),
        Some(UsageWindow {
            utilization_pct: 95.0, // 5% remaining
            resets_at: Some(reset1),
        }),
        None,
        None,
    );
    let crossed = tracker.check(&r2, &alerts, (12, 5));
    assert_eq!(crossed.len(), 3);
    assert!(crossed[0].title.contains("50%"));
    assert!(crossed[1].title.contains("30%"));
    assert!(crossed[2].title.contains("10%"));

    // Window resets -> emits reset alert.
    let r3 = reading(
        ProviderId::Claude,
        t0 + Duration::hours(3) + Duration::minutes(1),
        Some(UsageWindow {
            utilization_pct: 0.0,
            resets_at: Some(ResetsAt(t0 + Duration::hours(8))),
        }),
        None,
        None,
    );
    let reset_events = tracker.check(&r3, &alerts, (15, 1));
    assert_eq!(reset_events.len(), 1);
    assert!(reset_events[0].title.to_lowercase().contains("reset"));

    // Quiet hours suppresses alerts while still advancing baseline.
    let r4 = reading(
        ProviderId::Claude,
        t0 + Duration::hours(4),
        Some(UsageWindow {
            utilization_pct: 60.0, // 40% remaining (crosses 50)
            resets_at: Some(ResetsAt(t0 + Duration::hours(8))),
        }),
        None,
        None,
    );
    assert!(tracker.check(&r4, &overnight, (23, 0)).is_empty());
}

// =========================================================================
// 7. view.rs — clean_reading, forecast, limiting window, TrayView/TaskbarLabelView
// =========================================================================

#[test]
fn view_cleaning_colors_staleness_and_forecasts() {
    let t0 = now();
    assert_eq!(remaining_pct_floor(0.0), 100);
    assert_eq!(remaining_pct_floor(0.1), 99);
    assert_eq!(remaining_pct_floor(100.0), 0);
    assert_eq!(remaining_pct_floor(150.0), 0);
    assert_eq!(remaining_pct_floor(-10.0), 100);

    let dirty = reading(
        ProviderId::Claude,
        t0,
        Some(UsageWindow {
            utilization_pct: 120.0,
            resets_at: None,
        }),
        Some(UsageWindow {
            utilization_pct: f64::NAN,
            resets_at: None,
        }),
        None,
    );
    let cleaned = clean_reading(&dirty);
    assert_eq!(cleaned.five_hour.unwrap().utilization_pct, 100.0);
    assert!(cleaned.seven_day.is_none());

    let th = ThresholdsConfig::default();
    assert_eq!(icon_color_for_utilization(49.0, &th), IconColor::Green);
    assert_eq!(icon_color_for_utilization(50.0, &th), IconColor::Amber);
    assert_eq!(icon_color_for_utilization(80.0, &th), IconColor::Amber);
    assert_eq!(icon_color_for_utilization(80.1, &th), IconColor::Red);

    assert_eq!(stale_threshold_seconds(60), 300);
    assert_eq!(stale_threshold_seconds(200), 400);

    // Burn-rate forecast: 5h window, 2h elapsed (resets in 3h), 60% used -> 30%/h -> 40% left -> empty in 1h 20m (< 3h)!
    let fast_burn = UsageWindow {
        utilization_pct: 60.0,
        resets_at: Some(ResetsAt(t0 + Duration::hours(3))),
    };
    match forecast_window(&fast_burn, AllowanceKind::FiveHour, t0, 0) {
        Forecast::EmptyAt { label, .. } => assert_eq!(label, "Empty at 13:20"),
        other => panic!("expected EmptyAt, got {other:?}"),
    }

    // Slow burn: 2h elapsed (resets in 3h), 10% used -> 5%/h -> 90% left -> 18h > 3h -> LastsUntilReset.
    let slow_burn = UsageWindow {
        utilization_pct: 10.0,
        resets_at: Some(ResetsAt(t0 + Duration::hours(3))),
    };
    assert_eq!(
        forecast_window(&slow_burn, AllowanceKind::FiveHour, t0, 0),
        Forecast::LastsUntilReset
    );
}

#[test]
fn provider_tray_taskbar_and_card_views_snapshot() {
    let t0 = now();
    let cfg = Config::default();

    let claude_reading = reading(
        ProviderId::Claude,
        t0 - Duration::seconds(15),
        Some(UsageWindow {
            utilization_pct: 30.0,
            resets_at: Some(ResetsAt(t0 + Duration::hours(2) + Duration::minutes(15))),
        }),
        Some(UsageWindow {
            utilization_pct: 10.0,
            resets_at: Some(ResetsAt(t0 + Duration::days(3) + Duration::hours(4))),
        }),
        None,
    );
    let claude_view = build_provider_view(
        &claude_reading,
        ProviderViewContext {
            config: &cfg,
            last_good: None,
            refresh_exhausted: false,
            retry_after_at: None,
            now: t0,
            local_offset_minutes: 0,
        },
    );

    // Codex rate-limited with a valid last-good showing 15% left (red!)
    let codex_good = reading(
        ProviderId::Codex,
        t0 - Duration::minutes(2),
        Some(UsageWindow {
            utilization_pct: 85.0,
            resets_at: Some(ResetsAt(t0 + Duration::hours(1))),
        }),
        None,
        None,
    );
    let codex_429 = reading(
        ProviderId::Codex,
        t0,
        None,
        None,
        Some(FetchError::RateLimited),
    );
    let codex_view = build_provider_view(
        &codex_429,
        ProviderViewContext {
            config: &cfg,
            last_good: Some(&codex_good),
            refresh_exhausted: false,
            retry_after_at: Some(t0 + Duration::minutes(2)),
            now: t0,
            local_offset_minutes: 0,
        },
    );

    assert_eq!(claude_view.icon_color, IconColor::Green);
    assert_eq!(codex_view.icon_color, IconColor::Red);

    let tray = build_tray_view(&[claude_view.clone(), codex_view.clone()], &HashMap::new());
    assert_eq!(tray.icon_color, IconColor::Red);
    assert_eq!(tray.badge_remaining_pct, Some(15));
    assert!(tray.tooltip.chars().count() <= MAX_TRAY_TOOLTIP_CHARS);

    let taskbar = build_taskbar_label_view(&[claude_view.clone(), codex_view.clone()]);
    assert_eq!(taskbar.segments.len(), 2);

    let card = build_usage_card_view(vec![claude_view, codex_view], CardDesign::Boxes, t0);
    assert_eq!(card.providers.len(), 2);

    // Disabled/empty providers -> grey icon + Settings hint
    let empty_tray = build_tray_view(&[], &HashMap::new());
    assert_eq!(empty_tray.icon_color, IconColor::Grey);
    assert_eq!(empty_tray.badge_remaining_pct, None);
    assert_eq!(empty_tray.tooltip, NO_PROVIDER_TOOLTIP);
    assert_eq!(empty_tray.status_lines, vec![NO_PROVIDER_MENU_STATUS]);

    let empty_taskbar = build_taskbar_label_view(&[]);
    assert!(empty_taskbar.segments.is_empty());

    insta::assert_snapshot!(
        format!(
            "tray_tooltip:\n{}\n---\ntray_status:\n{}\n---\ntaskbar:\n{} | {}",
            tray.tooltip,
            tray.status_lines.join("\n"),
            taskbar.segments[0].text,
            taskbar.segments[1].text,
        ),
        @r###"
    tray_tooltip:
    Claude  70% (2h 15m) · week 90%
    Codex  15% (1h 0m)
    ---
    tray_status:
    Claude — Updated 15s ago
    Codex — Rate limited — last update 2m ago
    ---
    taskbar:
    70% (2h 15m) | 15% (1h 0m)
    "###
    );
}

#[test]
fn provider_usage_urls_point_to_subscription_usage_pages() {
    assert_eq!(
        ProviderId::Claude.usage_url(),
        "https://claude.ai/settings/usage"
    );
    assert_eq!(
        ProviderId::Codex.usage_url(),
        "https://chatgpt.com/codex/settings/usage"
    );
    // Google has no usage page for this plan; its limits page is the closest one.
    assert_eq!(
        ProviderId::Gemini.usage_url(),
        "https://antigravity.google/docs/plans"
    );
}
