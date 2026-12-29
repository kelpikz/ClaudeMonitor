//! End-to-end feature tests: fake Claude & Codex CLI protocols -> ProviderRegistry ->
//! AppRuntime -> user-visible TrayView, TaskbarLabelView, UsageCardView, and `poll` JSON.
#![cfg(windows)]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use chrono::{DateTime, TimeZone, Utc};
use claudemonitor_app::inbox::Inbox;
use claudemonitor_app::poll_cmd::run_poll_with_registry;
use claudemonitor_app::runtime::{AppRuntime, EffectExecutor};
use claudemonitor_core::config::Config;
use claudemonitor_core::models::{
    FetchError, IconColor, ProviderId, TaskbarLabelView, TrayView, UsageCardView,
};
use claudemonitor_core::state::{AppState, Effect, Msg};
use claudemonitor_core::time::Clock;
use claudemonitor_sources::claude::ClaudeCliSource;
use claudemonitor_sources::codex::CodexCliSource;
use claudemonitor_sources::{CliRunner, ProviderRegistry};
use tempfile::tempdir;

struct FixedClock(DateTime<Utc>);

impl Clock for FixedClock {
    fn now_utc(&self) -> DateTime<Utc> {
        self.0
    }
    fn now_local_hm(&self) -> (u8, u8) {
        (14, 0)
    }
}

fn fixed_time() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 28, 12, 0, 0).unwrap()
}

fn ps_quote(path: &Path) -> String {
    format!("'{}'", path.to_string_lossy().replace('\'', "''"))
}

fn write_fake_cli(dir: &Path, name: &str, steps: &[&[&str]]) -> PathBuf {
    let program = dir.join(format!("{name}.cmd"));
    let ps_path = dir.join(format!("{name}.ps1"));
    let mut ps = String::new();
    ps.push_str("$ErrorActionPreference = 'Stop'\r\n");
    ps.push_str("$utf8 = New-Object System.Text.UTF8Encoding($false)\r\n");
    ps.push_str(
        "$stdin = New-Object System.IO.StreamReader([Console]::OpenStandardInput(), $utf8)\r\n",
    );
    ps.push_str("$stdout = [Console]::OpenStandardOutput()\r\n");
    for (step_idx, lines) in steps.iter().enumerate() {
        ps.push_str("$line = $stdin.ReadLine()\r\n");
        ps.push_str("if ($null -eq $line) { exit 0 }\r\n");
        for (line_idx, payload) in lines.iter().enumerate() {
            let file = dir.join(format!("{name}.s{step_idx}.l{line_idx}.txt"));
            fs::write(&file, format!("{payload}\n")).unwrap();
            ps.push_str(&format!(
                "$bytes = [System.IO.File]::ReadAllBytes({})\r\n",
                ps_quote(&file)
            ));
            ps.push_str("$stdout.Write($bytes, 0, $bytes.Length)\r\n");
            ps.push_str("$stdout.Flush()\r\n");
        }
    }
    fs::write(&ps_path, ps).unwrap();
    let script = format!(
        "@echo off\r\npowershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File \"{}\"\r\n",
        ps_path.display()
    );
    fs::write(&program, script).unwrap();
    program
}

/// Captures every UI surface the runtime renders and executes real `ReadingSource::fetch` calls.
#[derive(Default)]
struct CapturedUi {
    tray: Option<TrayView>,
    taskbar: Option<TaskbarLabelView>,
    card: Option<UsageCardView>,
}

struct RealFetchExecutor {
    registry: Arc<ProviderRegistry>,
    ui: Arc<Mutex<CapturedUi>>,
}

impl EffectExecutor for RealFetchExecutor {
    fn execute(&mut self, effect: Effect, _state: &AppState, inbox: &Inbox) {
        match effect {
            Effect::StartFetch(provider) => {
                if let Some(source) = self.registry.get(provider) {
                    inbox.send(Msg::Fetched(source.fetch()));
                }
            }
            Effect::RenderTray(view) => {
                self.ui.lock().unwrap().tray = Some(view);
            }
            Effect::RenderTaskbar(view) => {
                self.ui.lock().unwrap().taskbar = Some(view);
            }
            Effect::RenderUsageCard(view) => {
                self.ui.lock().unwrap().card = Some(view);
            }
            _ => {}
        }
    }

    fn sync_deadlines(&mut self, _deadlines: &BTreeMap<ProviderId, DateTime<Utc>>) {}
}

fn enabled_both_config() -> Config {
    let mut cfg = Config::default();
    cfg.claude.enabled = true;
    cfg.codex.enabled = true;
    // Disable auto-nudges so E2E fetch tests observe fetch->UI cleanly.
    cfg.claude.renew_token = false;
    cfg.claude.wake_session = false;
    cfg.codex.renew_token = false;
    cfg.codex.wake_session = false;
    cfg
}

#[test]
fn e2e_happy_path_from_claude_and_codex_cli_protocols_to_rendered_ui_and_poll_json() {
    let tmp = tempdir().unwrap();
    let now = fixed_time();
    let clock: Arc<dyn Clock> = Arc::new(FixedClock(now));
    let runner = Arc::new(CliRunner::new());

    let claude_cmd = write_fake_cli(
        tmp.path(),
        "claude-ok",
        &[
            &[
                r#"{"type":"control_response","response":{"subtype":"success","request_id":"cm-init","response":{"account":{"email":"a@b.com","subscriptionType":"Claude Pro"}}}}"#,
            ],
            &[
                r#"{"type":"control_response","response":{"subtype":"success","request_id":"cm-usage","response":{"rate_limits_available":true,"rate_limits":{"five_hour":{"utilization":20,"utilization_precise":20.0,"resets_at":"2026-12-28T15:00:00Z"},"seven_day":{"utilization":35,"utilization_precise":35.0,"resets_at":"2027-01-02T12:00:00Z"}}}}}"#,
            ],
        ],
    );
    let codex_cmd = write_fake_cli(
        tmp.path(),
        "codex-ok",
        &[
            &[r#"{"id":1,"result":{"userAgent":"codex-cli/0.180.0"}}"#],
            &[],
            &[
                r#"{"id":2,"result":{"account":{"type":"chatgpt","planType":"plus"},"requiresOpenaiAuth":true}}"#,
            ],
            &[r#"{"id":3,"result":{"config":{"model_provider":"openai"}}}"#],
            &[
                r#"{"id":4,"result":{"rateLimits":{"limitId":"codex","planType":"plus","primary":{"usedPercent":60,"windowDurationMins":300,"resetsAt":1798470000},"secondary":{"usedPercent":10,"windowDurationMins":10080,"resetsAt":1799000000}}}}"#,
            ],
        ],
    );

    let mut registry = ProviderRegistry::new();
    registry.register(Arc::new(
        ClaudeCliSource::new(Arc::clone(&runner))
            .with_program(claude_cmd.to_string_lossy().into_owned())
            .with_managed_mcp_path(tmp.path().join("none.json"))
            .with_clock(Arc::clone(&clock)),
    ));
    registry.register(Arc::new(
        CodexCliSource::from_codex_home(tmp.path().to_path_buf(), Arc::clone(&runner))
            .with_program(codex_cmd.to_string_lossy().into_owned())
            .with_clock(Arc::clone(&clock)),
    ));
    let registry = Arc::new(registry);

    // 1) Drive full AppRuntime from Tick -> StartFetch -> real CLI fetch -> rendered surfaces.
    let ui = Arc::new(Mutex::new(CapturedUi::default()));
    let executor = RealFetchExecutor {
        registry: Arc::clone(&registry),
        ui: Arc::clone(&ui),
    };
    let mut runtime = AppRuntime::new(
        enabled_both_config(),
        executor,
        Arc::clone(&clock),
        Arc::new(|| {}),
    );
    runtime.dispatch(Msg::Tick);
    runtime.drain_inbox();
    runtime.dispatch(Msg::OpenCard);
    runtime.drain_inbox();

    let captured = ui.lock().unwrap();
    let tray = captured.tray.as_ref().expect("tray rendered");
    // Claude has 80% left (Green), Codex has 40% left (Amber below 50%) -> worst is Amber, badge 40%.
    assert_eq!(tray.icon_color, IconColor::Amber);
    assert_eq!(tray.badge_remaining_pct, Some(40));

    let taskbar = captured.taskbar.as_ref().expect("taskbar rendered");
    assert_eq!(taskbar.segments.len(), 2);
    assert_eq!(taskbar.segments[0].provider, ProviderId::Claude);
    assert!(
        taskbar.segments[0].text.contains("80%"),
        "claude taskbar={:?}",
        taskbar.segments[0].text
    );
    assert_eq!(taskbar.segments[1].provider, ProviderId::Codex);
    assert!(
        taskbar.segments[1].text.contains("40%"),
        "codex taskbar={:?}",
        taskbar.segments[1].text
    );

    let card = captured.card.as_ref().expect("usage card rendered");
    assert_eq!(card.providers.len(), 2);
    assert_eq!(card.providers[0].five_hour.remaining_pct, Some(80));
    assert_eq!(card.providers[0].seven_day.remaining_pct, Some(65));
    assert_eq!(card.providers[1].five_hour.remaining_pct, Some(40));
    assert_eq!(card.providers[1].seven_day.remaining_pct, Some(90));

    // 2) Same registry also powers `claudemonitor poll` JSON output.
    let (json_out, exit_code) = run_poll_with_registry(&registry);
    assert_eq!(exit_code, 0);
    let parsed: serde_json::Value = serde_json::from_str(&json_out).unwrap();
    assert_eq!(parsed["claude"]["five_hour"]["utilization_pct"], 20.0);
    assert_eq!(parsed["codex"]["five_hour"]["utilization_pct"], 60.0);
}

#[test]
fn e2e_edge_cases_render_exact_user_visible_errors() {
    let tmp = tempdir().unwrap();
    let now = fixed_time();
    let clock: Arc<dyn Clock> = Arc::new(FixedClock(now));
    let runner = Arc::new(CliRunner::new());

    // Claude returns malformed utilization; Codex reports not logged in.
    let claude_bad = write_fake_cli(
        tmp.path(),
        "claude-bad",
        &[
            &[
                r#"{"type":"control_response","response":{"subtype":"success","request_id":"cm-init","response":{"account":{"email":"a@b.com"}}}}"#,
            ],
            &[
                r#"{"type":"control_response","response":{"subtype":"success","request_id":"cm-usage","response":{"rate_limits_available":true,"rate_limits":{"five_hour":{"utilization":"corrupt"}}}}}"#,
            ],
        ],
    );
    let codex_unauth = write_fake_cli(
        tmp.path(),
        "codex-unauth",
        &[
            &[r#"{"id":1,"result":{"userAgent":"codex-cli/0.180.0"}}"#],
            &[],
            &[r#"{"id":2,"result":{"account":null,"requiresOpenaiAuth":true}}"#],
        ],
    );

    let mut registry = ProviderRegistry::new();
    registry.register(Arc::new(
        ClaudeCliSource::new(Arc::clone(&runner))
            .with_program(claude_bad.to_string_lossy().into_owned())
            .with_managed_mcp_path(tmp.path().join("none.json"))
            .with_clock(Arc::clone(&clock)),
    ));
    registry.register(Arc::new(
        CodexCliSource::from_codex_home(tmp.path().to_path_buf(), Arc::clone(&runner))
            .with_program(codex_unauth.to_string_lossy().into_owned())
            .with_clock(Arc::clone(&clock)),
    ));
    let registry = Arc::new(registry);

    let ui = Arc::new(Mutex::new(CapturedUi::default()));
    let executor = RealFetchExecutor {
        registry: Arc::clone(&registry),
        ui: Arc::clone(&ui),
    };
    let mut runtime = AppRuntime::new(
        enabled_both_config(),
        executor,
        Arc::clone(&clock),
        Arc::new(|| {}),
    );
    runtime.dispatch(Msg::Tick);
    runtime.drain_inbox();

    let captured = ui.lock().unwrap();
    let tray = captured.tray.as_ref().expect("tray rendered");
    assert_eq!(tray.icon_color, IconColor::Grey);
    assert_eq!(tray.badge_remaining_pct, None);

    let taskbar = captured.taskbar.as_ref().expect("taskbar rendered");
    assert_eq!(taskbar.segments.len(), 2);
    assert_eq!(taskbar.segments[0].text, "bad response");
    assert_eq!(taskbar.segments[1].text, "not logged in");

    let (json_out, exit_code) = run_poll_with_registry(&registry);
    assert_eq!(exit_code, 1, "both providers failed");
    let parsed: serde_json::Value = serde_json::from_str(&json_out).unwrap();
    assert_eq!(
        serde_json::from_value::<FetchError>(parsed["claude"]["error"].clone()).unwrap(),
        FetchError::BadResponse
    );
    assert_eq!(
        serde_json::from_value::<FetchError>(parsed["codex"]["error"].clone()).unwrap(),
        FetchError::NoCredentials
    );
}
