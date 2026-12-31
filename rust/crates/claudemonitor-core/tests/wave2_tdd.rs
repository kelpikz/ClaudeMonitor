//! Wave 2 TDD tests: allowance history, session logs, session pricing,
//! projects breakdown, and full single-owner reducer (state.rs) end-to-end scenarios.

use chrono::{DateTime, Duration, TimeZone, Utc};

use claudemonitor_core::allowance::{
    build_allowance_report, reading_overdue, reduce_points, reset_moved,
};
use claudemonitor_core::config::Config;
use claudemonitor_core::models::{
    AllowanceFilter, AllowanceKind, AllowanceObservation, AllowancePeriod, AllowancePoint,
    CliReply, EffortLevel, FetchError, IconColor, NudgeReason, ProviderId, Reading,
    SurfaceFailureReason, SurfaceId, UsageRecord, UsageWindow,
};
use claudemonitor_core::projects::{build_local_usage_report, project_display_name};
use claudemonitor_core::session_logs::{
    merge_codex_records, parse_claude_log, parse_codex_log, record_total_tokens,
};
use claudemonitor_core::session_pricing::{normalize_model, price_usage, price_usage_with_details};
use claudemonitor_core::state::{AppState, Effect, Msg, reduce};
use claudemonitor_core::time::{ObservedAt, ResetsAt};

fn now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 10, 26, 12, 0, 0).unwrap()
}

fn obs(
    provider: ProviderId,
    at: DateTime<Utc>,
    interval: u64,
    used_5h: Option<f64>,
    reset_5h: Option<DateTime<Utc>>,
    error: Option<FetchError>,
) -> AllowanceObservation {
    AllowanceObservation {
        provider,
        observed_at: ObservedAt(at),
        poll_interval_seconds: interval,
        five_hour: used_5h.map(|u| UsageWindow {
            utilization_pct: u,
            resets_at: reset_5h.map(ResetsAt),
        }),
        seven_day: None,
        fetch_error: error,
    }
}

// =========================================================================
// 8. allowance.rs — report building, gaps, jitter, resets, thinning
// =========================================================================

#[test]
fn allowance_report_breaks_on_errors_gaps_and_resets_but_tolerates_jitter() {
    let t = now();
    assert!(!reading_overdue(120.0, 30));
    assert!(reading_overdue(121.0, 30));
    assert!(!reading_overdue(180.0, 60));
    assert!(reading_overdue(181.0, 60));

    let r0 = ResetsAt(t + Duration::hours(2));
    assert!(!reset_moved(
        Some(r0),
        Some(ResetsAt(r0.0 + Duration::seconds(60)))
    ));
    assert!(reset_moved(
        Some(r0),
        Some(ResetsAt(r0.0 + Duration::seconds(61)))
    ));

    // Jitter <= 60s stays one continuous segment with no reset marker.
    let jitter_rows = vec![
        obs(
            ProviderId::Claude,
            t - Duration::seconds(90),
            30,
            Some(20.0),
            Some(r0.0),
            None,
        ),
        obs(
            ProviderId::Claude,
            t - Duration::seconds(60),
            30,
            Some(25.0),
            Some(r0.0 + Duration::seconds(1)),
            None,
        ),
        obs(
            ProviderId::Claude,
            t - Duration::seconds(30),
            30,
            Some(24.0),
            Some(r0.0 - Duration::seconds(1)),
            None,
        ),
    ];
    let filter = AllowanceFilter {
        window: AllowanceKind::FiveHour,
        period: AllowancePeriod::Hours24,
    };
    let report = build_allowance_report(
        &jitter_rows,
        &jitter_rows[2..3],
        &jitter_rows[2..3],
        filter,
        t,
        &[ProviderId::Claude],
    );
    assert_eq!(report.providers[0].segments.len(), 1);
    assert_eq!(report.providers[0].segments[0].points.len(), 3);
    assert!(report.providers[0].resets.is_empty());

    // Confirmed reset breaks segment and records reset marker; earlier row's interval detects gap.
    let reset_time = t - Duration::seconds(40);
    let reset_rows = vec![
        obs(
            ProviderId::Claude,
            t - Duration::minutes(15),
            60,
            Some(10.0),
            Some(reset_time),
            None,
        ),
        // 14m gap (> max(120, 3*60) = 180s) even though this row has interval 600s!
        obs(
            ProviderId::Claude,
            t - Duration::seconds(60),
            600,
            Some(85.0),
            Some(reset_time),
            None,
        ),
        // Confirmed reset!
        obs(
            ProviderId::Claude,
            t - Duration::seconds(30),
            60,
            Some(4.0),
            Some(t + Duration::hours(5)),
            None,
        ),
        // Rolling decline stays in the same segment!
        obs(
            ProviderId::Claude,
            t,
            60,
            Some(3.0),
            Some(t + Duration::hours(5)),
            None,
        ),
    ];
    let report2 = build_allowance_report(
        &reset_rows,
        &reset_rows[3..4],
        &reset_rows[3..4],
        filter,
        t,
        &[ProviderId::Claude],
    );
    let claude = &report2.providers[0];
    assert_eq!(claude.segments.len(), 3);
    assert_eq!(claude.segments[2].points.len(), 2);
    assert_eq!(claude.resets.len(), 1);
    assert_eq!(claude.resets[0].timestamp, reset_time);
}

#[test]
fn allowance_reduce_points_preserves_extrema_chronologically() {
    let t = now();
    let start = t - Duration::hours(24);
    let mut points = Vec::new();
    for i in 0..500 {
        let ts = start + Duration::seconds(i * 170);
        let used = if i == 123 {
            99.0
        } else if i == 124 {
            1.0
        } else {
            50.0
        };
        points.push(AllowancePoint {
            timestamp: ts,
            used_pct: used,
        });
    }
    let thinned = reduce_points(&points, start, t, 20);
    assert!(thinned.len() <= 80);
    assert!(thinned.iter().any(|p| p.used_pct == 99.0));
    assert!(thinned.iter().any(|p| p.used_pct == 1.0));
    for w in thinned.windows(2) {
        assert!(w[0].timestamp <= w[1].timestamp);
    }
}

// =========================================================================
// 9. session_logs.rs, session_pricing.rs, projects.rs
// =========================================================================

#[test]
fn claude_log_parser_deduplicates_prefers_main_copy_and_extracts_cwd() {
    let lines = [
        // Sidechain copy first
        r#"{"type":"assistant","sessionId":"s1","requestId":"req1","isSidechain":true,"cwd":"C:\\work\\alpha","timestamp":"2026-10-25T10:00:00Z","message":{"id":"m1","model":"claude-sonnet-4-5-20250929","usage":{"input_tokens":10,"output_tokens":5,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}}"#,
        // Main copy overwrites sidechain copy for same response key
        r#"{"type":"assistant","sessionId":"s1","requestId":"req1","isSidechain":false,"cwd":"C:\\work\\alpha","timestamp":"2026-10-25T10:00:01Z","message":{"id":"m1","model":"claude-sonnet-4-5-20250929","usage":{"input_tokens":100,"output_tokens":50,"cache_read_input_tokens":200,"cache_creation_input_tokens":40,"cache_creation":{"ephemeral_5m_input_tokens":30,"ephemeral_1h_input_tokens":10}}}}"#,
        // Malformed line counted in skipped_lines
        "{not valid json",
    ];
    let parsed = parse_claude_log(lines, "fallback");
    assert_eq!(parsed.skipped_lines, 1);
    assert!(!parsed.excluded_fork_replay);
    assert_eq!(parsed.records.len(), 1);
    let rec = &parsed.records[0];
    assert_eq!(rec.provider, ProviderId::Claude);
    assert_eq!(rec.project_path.as_deref(), Some(r"C:\work\alpha"));
    assert_eq!(rec.input_tokens, 100);
    assert_eq!(rec.output_tokens, 50);
    assert_eq!(rec.cache_read_tokens, 200);
    assert_eq!(rec.cache_write_tokens, 30);
    assert_eq!(rec.cache_write_long_tokens, 10);
    assert!(rec.is_main_copy);
    assert_eq!(record_total_tokens(rec), 390);
}

#[test]
fn codex_log_parser_handles_disjoint_counts_reconciliation_forks_and_cwd() {
    let lines = [
        r#"{"type":"session_meta","payload":{"id":"cx1","cwd":"C:\\work\\beta"}}"#,
        r#"{"type":"turn_context","payload":{"model":"gpt-5.4","turn_id":"turn-1"}}"#,
        // Legacy cumulative counter (input=1000 includes cached=600 -> uncached input=400)
        r#"{"type":"event_msg","timestamp":"2026-10-25T10:00:00Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000,"cached_input_tokens":600,"output_tokens":100,"cache_creation_tokens":0}}}}"#,
        // Owned ledger mirror of the same turn within 5 seconds -> reconciles 1-to-1!
        r#"{"type":"token_usage_record","timestamp":"2026-10-25T10:00:02Z","payload":{"response_id":"resp-1","model":"gpt-5.4","usage":{"input_tokens":1000,"cached_input_tokens":600,"output_tokens":100,"cache_creation_tokens":0}}}"#,
    ];
    let parsed = parse_codex_log(lines, "fallback");
    assert_eq!(parsed.records.len(), 1);
    let rec = &parsed.records[0];
    assert_eq!(rec.provider, ProviderId::Codex);
    assert_eq!(rec.project_path.as_deref(), Some(r"C:\work\beta"));
    assert_eq!(rec.input_tokens, 400);
    assert_eq!(rec.cache_read_tokens, 600);
    assert_eq!(rec.output_tokens, 100);
    assert!(rec.is_main_copy);

    // Merging duplicated live + archived copies keeps only 1 record.
    let dup = vec![rec.clone(), rec.clone()];
    assert_eq!(merge_codex_records(&dup).len(), 1);

    // Forked Codex session is excluded and flagged.
    let fork_lines = [
        r#"{"type":"session_meta","payload":{"id":"cx2","forked_from_id":"cx1"}}"#,
        r#"{"type":"token_usage_record","timestamp":"2026-10-25T10:00:02Z","payload":{"response_id":"resp-2","model":"gpt-5.4","usage":{"input_tokens":500,"cached_input_tokens":0,"output_tokens":50,"cache_creation_tokens":0}}}"#,
    ];
    let fork_parsed = parse_codex_log(fork_lines, "fallback");
    assert!(fork_parsed.records.is_empty());
    assert!(fork_parsed.excluded_fork_replay);
}

#[test]
fn pricing_table_handles_date_suffixes_long_context_cache_and_unknown_models() {
    assert_eq!(
        normalize_model("claude-sonnet-4-5-20250929"),
        "claude-sonnet-4-5"
    );
    assert_eq!(normalize_model("GPT-5.4-2026-10-01"), "gpt-5.4");

    let rec = UsageRecord {
        provider: ProviderId::Claude,
        session_id: "s1".into(),
        response_id: "r1".into(),
        timestamp: now(),
        model: "claude-sonnet-4-5-20250929".into(),
        project_path: Some(r"C:\code\app".into()),
        input_tokens: 100_000,
        output_tokens: 10_000,
        cache_read_tokens: 50_000,
        cache_write_tokens: 20_000,
        cache_write_long_tokens: 0,
        service_tier: None,
        turn_id: None,
        reconciled_mirror: None,
        is_main_copy: true,
    };
    let cost = price_usage(&rec).expect("known model must be priced");
    // Prompt = 170k <= 200k (standard):
    // input: 0.1 * 3 = 0.30, output: 0.01 * 15 = 0.15, read: 0.05 * 0.3 = 0.015, write: 0.02 * 3.75 = 0.075
    assert!((cost.input - 0.30).abs() < 1e-9);
    assert!((cost.output - 0.15).abs() < 1e-9);
    assert!((cost.cache_read - 0.015).abs() < 1e-9);
    assert!((cost.cache_write - 0.075).abs() < 1e-9);
    assert!((cost.cache_savings - 0.135).abs() < 1e-9);

    // Long context (> 200k for claude-sonnet-4-5) applies 2x input / 1.5x output.
    let mut long_rec = rec.clone();
    long_rec.input_tokens = 250_000;
    let long_cost = price_usage(&long_rec).unwrap();
    assert!((long_cost.input - 1.50).abs() < 1e-9);
    assert!((long_cost.output - 0.225).abs() < 1e-9);

    // Fast tier on opus-4-8 applies 2x, unsupported tier returns None, unknown model returns None!
    let mut opus = rec.clone();
    opus.model = "claude-opus-4-8".into();
    let fast_cost = price_usage_with_details(&opus, 0, "fast").unwrap();
    let std_cost = price_usage_with_details(&opus, 0, "standard").unwrap();
    assert!((fast_cost.total() - 2.0 * std_cost.total()).abs() < 1e-9);
    assert!(price_usage_with_details(&opus, 0, "unknown_tier").is_none());

    let mut unknown = rec;
    unknown.model = "mystery-model-99".into();
    assert!(price_usage(&unknown).is_none());
}

#[test]
fn local_usage_report_aggregates_providers_and_sorts_projects_by_cost_and_tokens() {
    assert_eq!(project_display_name(r"C:\Users\dev\my-repo\"), "my-repo");
    assert_eq!(project_display_name("/home/dev/other"), "other");

    let t = now();
    let records = vec![
        UsageRecord {
            provider: ProviderId::Claude,
            session_id: "s1".into(),
            response_id: "r1".into(),
            timestamp: t - Duration::days(2),
            model: "claude-opus-4-6".into(),
            project_path: Some(r"C:\code\expensive".into()),
            input_tokens: 1_000_000,
            output_tokens: 100_000,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            cache_write_long_tokens: 0,
            service_tier: None,
            turn_id: None,
            reconciled_mirror: None,
            is_main_copy: true,
        },
        UsageRecord {
            provider: ProviderId::Claude,
            session_id: "s2".into(),
            response_id: "r2".into(),
            timestamp: t - Duration::days(1),
            model: "claude-haiku-4-5".into(),
            project_path: Some(r"C:\code\cheap".into()),
            input_tokens: 100_000,
            output_tokens: 10_000,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            cache_write_long_tokens: 0,
            service_tier: None,
            turn_id: None,
            reconciled_mirror: None,
            is_main_copy: true,
        },
        // Older than 30 days -> excluded
        UsageRecord {
            provider: ProviderId::Claude,
            session_id: "old".into(),
            response_id: "r-old".into(),
            timestamp: t - Duration::days(40),
            model: "claude-opus-4-6".into(),
            project_path: Some(r"C:\code\ancient".into()),
            input_tokens: 9_000_000,
            output_tokens: 0,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            cache_write_long_tokens: 0,
            service_tier: None,
            turn_id: None,
            reconciled_mirror: None,
            is_main_copy: true,
        },
    ];
    let report = build_local_usage_report(&records, &[], t);
    assert_eq!(report.provider_summaries.len(), ProviderId::ALL.len());
    let claude_sum = &report.provider_summaries[0];
    assert_eq!(claude_sum.sessions, 2);
    assert_eq!(claude_sum.total_tokens, 1_210_000);
    assert!(claude_sum.estimated_cost_usd.unwrap() > 7.0);

    assert_eq!(report.projects.len(), 2);
    assert_eq!(report.projects[0].project_name, "expensive");
    assert_eq!(report.projects[1].project_name, "cheap");
}

// =========================================================================
// 6. state.rs — single-owner AppState + pure reduce end-to-end scenarios
// =========================================================================

#[test]
fn reducer_end_to_end_poll_nudge_notify_manual_run_settings_and_quit() {
    let t0 = now();
    let mut state = AppState::new(Config::default());
    assert_eq!(state.manual_run_text(ProviderId::Claude), "");
    assert!(state.taskbar_healthy());

    // 1. Initial Tick triggers StartFetch for Claude (enabled) only (Codex disabled).
    let fx = reduce(&mut state, Msg::Tick, t0, (12, 0));
    assert!(fx.contains(&Effect::StartFetch(ProviderId::Claude)));
    assert!(!fx.contains(&Effect::StartFetch(ProviderId::Codex)));
    assert!(fx.iter().any(|e| matches!(e, Effect::RenderTray(_))));
    assert!(fx.iter().any(|e| matches!(e, Effect::RenderTaskbar(_))));

    // 2. Fetched idle 0% reading triggers SaveHistory + StartNudge(WakeSession) + Render.
    let idle = Reading {
        provider: ProviderId::Claude,
        observed_at: ObservedAt(t0 + Duration::seconds(1)),
        five_hour: Some(UsageWindow {
            utilization_pct: 0.0,
            resets_at: None,
        }),
        seven_day: None,
        error: None,
        status_code: Some(200),
        retry_after_seconds: None,
    };
    let fx2 = reduce(
        &mut state,
        Msg::Fetched(idle),
        t0 + Duration::seconds(1),
        (12, 0),
    );
    assert!(fx2.iter().any(|e| matches!(e, Effect::SaveHistory(_))));
    assert!(fx2.iter().any(|e| matches!(
        e,
        Effect::StartNudge {
            provider: ProviderId::Claude,
            reason: Some(NudgeReason::WakeSession),
            manual: false,
            ..
        }
    )));

    // 3. Nudge finishes successfully -> triggers immediate StartFetch to refresh numbers!
    let fx3 = reduce(
        &mut state,
        Msg::NudgeFinished {
            provider: ProviderId::Claude,
            manual: false,
            reply: CliReply {
                succeeded: true,
                detail: String::new(),
                input_tokens: Some(600),
                output_tokens: Some(4),
                reply_text: "hi".into(),
                cost_usd: Some(0.0005),
                duration_seconds: Some(2.1),
            },
            finished_at: t0 + Duration::seconds(4),
        },
        t0 + Duration::seconds(4),
        (12, 0),
    );
    assert!(fx3.contains(&Effect::StartFetch(ProviderId::Claude)));

    // 4. Subsequent Fetched dropping from 100% -> 5% remaining emits 3 Notify effects!
    let low = Reading {
        provider: ProviderId::Claude,
        observed_at: ObservedAt(t0 + Duration::seconds(10)),
        five_hour: Some(UsageWindow {
            utilization_pct: 95.0,
            resets_at: Some(ResetsAt(t0 + Duration::hours(5))),
        }),
        seven_day: None,
        error: None,
        status_code: Some(200),
        retry_after_seconds: None,
    };
    let fx4 = reduce(
        &mut state,
        Msg::Fetched(low),
        t0 + Duration::seconds(10),
        (12, 0),
    );
    let notif_count = fx4
        .iter()
        .filter(|e| matches!(e, Effect::Notify(_)))
        .count();
    assert_eq!(notif_count, 3);
    assert_eq!(
        state
            .tray_view(t0 + Duration::seconds(10), (12, 0))
            .icon_color,
        IconColor::Red
    );

    // 5. CopyCommand & ManualRun update manual_run_text and emit effects.
    let fx_copy = reduce(
        &mut state,
        Msg::CopyCommandRequested {
            provider: ProviderId::Claude,
            model: "haiku".into(),
            effort: EffortLevel::Low,
            mcp_servers: vec![],
        },
        t0 + Duration::seconds(12),
        (12, 0),
    );
    assert!(
        fx_copy
            .iter()
            .any(|e| matches!(e, Effect::CopyToClipboard(_)))
    );
    assert!(
        state
            .manual_run_text(ProviderId::Claude)
            .starts_with("Command copied")
    );

    let fx_man = reduce(
        &mut state,
        Msg::ManualRunRequested {
            provider: ProviderId::Claude,
            model: "haiku".into(),
            effort: EffortLevel::Low,
            mcp_servers: vec![],
        },
        t0 + Duration::seconds(13),
        (12, 0),
    );
    assert!(fx_man.iter().any(|e| matches!(
        e,
        Effect::StartNudge {
            provider: ProviderId::Claude,
            reason: None,
            manual: true,
            ..
        }
    )));
    assert!(
        state
            .manual_run_text(ProviderId::Claude)
            .starts_with("Running…")
    );

    // 6. Card open/close, SurfaceFailed, TaskbarChanged, ToggleTaskbar, SettingsApplied, TabOpened, Quit.
    let fx_card = reduce(
        &mut state,
        Msg::OpenCard,
        t0 + Duration::seconds(15),
        (12, 0),
    );
    assert!(
        fx_card
            .iter()
            .any(|e| matches!(e, Effect::RenderUsageCard(_)))
    );
    reduce(
        &mut state,
        Msg::CloseCard,
        t0 + Duration::seconds(16),
        (12, 0),
    );
    assert!(!state.card_open);

    reduce(
        &mut state,
        Msg::SurfaceFailed {
            surface: SurfaceId::TaskbarLabel,
            reason: SurfaceFailureReason::NoRoom,
        },
        t0 + Duration::seconds(17),
        (12, 0),
    );
    assert!(!state.taskbar_healthy());
    let fx_tb_chg = reduce(
        &mut state,
        Msg::TaskbarChanged,
        t0 + Duration::seconds(18),
        (12, 0),
    );
    assert!(state.taskbar_healthy());
    assert!(
        fx_tb_chg
            .iter()
            .any(|e| matches!(e, Effect::RenderTaskbar(_)))
    );

    let fx_toggle = reduce(
        &mut state,
        Msg::ToggleTaskbar,
        t0 + Duration::seconds(19),
        (12, 0),
    );
    assert!(!state.config.taskbar.enabled);
    assert!(fx_toggle.iter().any(|e| matches!(e, Effect::SaveConfig(_))));
    assert!(
        state
            .taskbar_label_view(t0 + Duration::seconds(19), (12, 0))
            .segments
            .is_empty()
    );

    let fx_tab = reduce(
        &mut state,
        Msg::TabOpened,
        t0 + Duration::seconds(20),
        (12, 0),
    );
    assert!(
        fx_tab
            .iter()
            .any(|e| matches!(e, Effect::LoadAllowanceHistory(_)))
    );
    assert!(fx_tab.contains(&Effect::StartLogScan));

    let mut new_cfg = state.config.clone();
    new_cfg.codex.enabled = true;
    let fx_cfg = reduce(
        &mut state,
        Msg::SettingsApplied(Box::new(new_cfg)),
        t0 + Duration::seconds(21),
        (12, 0),
    );
    assert!(fx_cfg.iter().any(|e| matches!(e, Effect::SaveConfig(_))));
    assert!(fx_cfg.contains(&Effect::StartFetch(ProviderId::Codex)));

    let fx_quit = reduce(&mut state, Msg::Quit, t0 + Duration::seconds(22), (12, 0));
    assert!(state.shutting_down);
    assert_eq!(fx_quit, vec![Effect::Shutdown]);
}
