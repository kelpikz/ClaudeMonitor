//! Gemini from end to end: what `agy` gives (limits and conversations) to what the user sees.
#![cfg(windows)]

#[path = "../../claudemonitor-core/tests/protobuf_encoder/mod.rs"]
mod protobuf_encoder;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Duration, TimeZone, Utc};
use claudemonitor_app::inbox::Inbox;
use claudemonitor_app::poll_cmd::run_poll_with_registry;
use claudemonitor_app::runtime::{AppRuntime, EffectExecutor};
use claudemonitor_app::settings_bridge::{ProjectFilter, project_rows};
use claudemonitor_app::workers::{CliProcess, LogRoots, NudgeRequest, run_nudge, scan_local_usage};
use claudemonitor_core::config::Config;
use claudemonitor_core::models::{
    IconColor, NudgeReason, ProviderId, TaskbarLabelView, TrayView, UsageCardView,
};
use claudemonitor_core::state::{AppState, Effect, Msg};
use claudemonitor_core::time::Clock;
use claudemonitor_sources::cli_runner::{CliProcessOutput, run_cli_process};
use claudemonitor_sources::gemini::GeminiCliSource;
use claudemonitor_sources::{CliRunner, ProviderRegistry, SessionHistoryStore};
use protobuf_encoder::{
    GenerationFixture, StepFixture, generation_blob, step_blob, trajectory_blob, usage_blob,
};
use rusqlite::{Connection, params};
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

fn now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 30, 12, 0, 0).unwrap()
}

/// What the user can see, plus every nudge the app asked for.
#[derive(Default)]
struct Screen {
    tray: Option<TrayView>,
    taskbar: Option<TaskbarLabelView>,
    card: Option<UsageCardView>,
    nudges: Vec<Option<NudgeReason>>,
}

/// Runs the fake `agy` in place of the real one for a nudge.
struct FakeAgy(PathBuf);

impl CliProcess for FakeAgy {
    fn run(
        &self,
        _provider: ProviderId,
        _program: &str,
        args: &[String],
        timeout: std::time::Duration,
    ) -> CliProcessOutput {
        run_cli_process(&self.0.to_string_lossy(), args, timeout)
    }
}

/// Runs real fetches and nudges, and keeps the views that production code would draw.
struct ScreenExecutor {
    registry: Arc<ProviderRegistry>,
    agy: FakeAgy,
    screen: Arc<Mutex<Screen>>,
}

impl EffectExecutor for ScreenExecutor {
    fn execute(&mut self, effect: Effect, _state: &AppState, inbox: &Inbox) {
        let mut screen = self.screen.lock().unwrap();
        match effect {
            Effect::StartFetch(provider) => {
                let source = self.registry.get(provider).expect("registered");
                inbox.send(Msg::Fetched(source.fetch()));
            }
            Effect::StartNudge {
                provider,
                reason,
                manual,
                model,
                effort,
            } => {
                screen.nudges.push(reason);
                let request = NudgeRequest {
                    provider,
                    reason,
                    manual,
                    model,
                    effort,
                };
                inbox.send(run_nudge(&request, &[], &self.agy, &FixedClock(now())));
            }
            Effect::RenderTray(view) => screen.tray = Some(view),
            Effect::RenderTaskbar(view) => screen.taskbar = Some(view),
            Effect::RenderUsageCard(view) => screen.card = Some(view),
            _ => {}
        }
    }

    fn sync_deadlines(&mut self, _deadlines: &BTreeMap<ProviderId, DateTime<Utc>>) {}
}

/// Run the app against a fake `agy` that prints these texts. See [`run_app`].
fn show(stdout: &str, stderr: &str, exit_code: i32) -> (Screen, serde_json::Value, i32) {
    let dir = tempdir().unwrap();
    let path = |name: &str| dir.path().join(name);
    fs::write(path("out.txt"), stdout).unwrap();
    fs::write(path("err.txt"), stderr).unwrap();
    let script = format!(
        "@type \"{}\"\r\n@type \"{}\" 1>&2\r\n@exit /b {exit_code}\r\n",
        path("out.txt").display(),
        path("err.txt").display()
    );
    fs::write(path("agy.cmd"), script).unwrap();
    run_app(dir.path())
}

/// Run the app once with the `agy.cmd` of this folder, and return the screen and the result
/// of the `poll` command.
fn run_app(dir: &Path) -> (Screen, serde_json::Value, i32) {
    let program = dir.join("agy.cmd");
    let clock: Arc<dyn Clock> = Arc::new(FixedClock(now()));
    let mut registry = ProviderRegistry::new();
    registry.register(Arc::new(
        GeminiCliSource::new(Arc::new(CliRunner::new()))
            .with_program(program.to_string_lossy())
            .with_log_file(dir.join("agy.log"))
            .with_clock(Arc::clone(&clock)),
    ));
    let registry = Arc::new(registry);

    let mut config = Config::default();
    config.claude.enabled = false;
    config.gemini.enabled = true;
    let screen = Arc::new(Mutex::new(Screen::default()));
    let executor = ScreenExecutor {
        registry: Arc::clone(&registry),
        agy: FakeAgy(program),
        screen: Arc::clone(&screen),
    };
    let mut runtime = AppRuntime::new(config, executor, clock, Arc::new(|| {}));
    runtime.dispatch(Msg::Tick);
    runtime.drain_inbox();
    runtime.dispatch(Msg::OpenCard);
    runtime.drain_inbox();

    let (json, poll_code) = run_poll_with_registry(&registry);
    let screen = std::mem::take(&mut *screen.lock().unwrap());
    (screen, serde_json::from_str(&json).unwrap(), poll_code)
}

/// The reply of `agy usage --json` with the given Gemini buckets.
fn usage_reply(gemini_buckets: &str) -> String {
    format!(
        r#"{{"status":"SUCCESS","command":{{"name":"usage","data":{{"groups":[{{"buckets":[{gemini_buckets}]}},{{"buckets":[{{"id":"3p-weekly","window":"weekly","remaining_fraction":0}}]}}]}}}}}}"#
    )
}

#[test]
fn limits_from_agy_reach_the_tray_the_taskbar_the_card_and_poll() {
    let reply = usage_reply(
        r#"{"id":"gemini-weekly","window":"weekly","remaining_fraction":0.75,"reset_time":"2027-01-04T08:00:00Z"},
           {"id":"gemini-5h","window":"5h","remaining_fraction":0.4,"reset_time":"2026-12-30T14:15:00Z"}"#,
    );
    let (screen, poll, poll_code) = show(&reply, "", 0);

    let tray = screen.tray.expect("tray");
    assert_eq!(tray.icon_color, IconColor::Amber);
    assert_eq!(tray.badge_remaining_pct, Some(40));
    let taskbar = screen.taskbar.expect("taskbar");
    assert_eq!(taskbar.segments.len(), 1);
    assert_eq!(taskbar.segments[0].provider, ProviderId::Gemini);
    assert!(taskbar.segments[0].text.contains("40%"));
    let card = screen.card.expect("card");
    assert_eq!(card.providers[0].five_hour.remaining_pct, Some(40));
    assert_eq!(card.providers[0].seven_day.remaining_pct, Some(75));

    assert_eq!(poll_code, 0);
    assert_eq!(poll["gemini"]["seven_day"]["utilization_pct"], 25.0);
}

#[test]
fn a_used_up_week_shows_zero_and_does_not_wake_gemini() {
    let reply = usage_reply(
        r#"{"id":"gemini-5h","window":"5h","remaining_fraction":1,"disabled":true},
           {"id":"gemini-weekly","window":"weekly","remaining_fraction":0,"reset_time":"2027-01-04T08:00:00Z"}"#,
    );
    let (screen, _, _) = show(&reply, "", 0);
    let tray = screen.tray.expect("tray");
    assert_eq!(tray.icon_color, IconColor::Red);
    assert_eq!(tray.badge_remaining_pct, Some(0));
    assert_eq!(screen.nudges, []);
    let card = screen.card.expect("card");
    assert_eq!(card.providers[0].five_hour.remaining_pct, None);
    assert_eq!(card.providers[0].seven_day.remaining_pct, Some(0));
}

#[test]
fn an_account_with_only_a_weekly_limit_shows_it() {
    let reply = usage_reply(
        r#"{"id":"gemini-weekly","window":"weekly","remaining_fraction":0.44,"reset_time":"2027-01-02T14:00:00Z"}"#,
    );
    let (screen, poll, poll_code) = show(&reply, "", 0);
    let tray = screen.tray.expect("tray");
    assert_eq!(tray.badge_remaining_pct, Some(44));
    assert_eq!(tray.tooltip, "Gemini  week 44% (3d 2h)");
    let taskbar = screen.taskbar.expect("taskbar");
    assert_eq!(taskbar.segments[0].text, "44% (3d 2h)");
    assert_eq!(poll_code, 0);
    assert!(poll["gemini"]["five_hour"].is_null());
}

/// Write a fake `agy` whose saved login is refused until a message was sent.
///
/// A message ends with `message_code`. Only the code 0 renews the login.
fn write_agy_with_refused_login(dir: &Path, message_code: i32) {
    let limits = usage_reply(r#"{"id":"gemini-5h","window":"5h","remaining_fraction":0.4}"#);
    fs::write(dir.join("limits.json"), limits).unwrap();
    let answer = r#"{"status":"SUCCESS","response":"Hello"}"#;
    fs::write(dir.join("answer.json"), answer).unwrap();
    let script = [
        "@echo off",
        "if \"%~3\"==\"usage\" goto usage",
        &format!("if not {message_code}==0 exit /b {message_code}"),
        "echo yes>\"%~dp0renewed.txt\"",
        "type \"%~dp0answer.json\"",
        "exit /b 0",
        ":usage",
        "if exist \"%~dp0renewed.txt\" goto limits",
        "echo keyringAuth: loaded token, expired=true>\"%~2\"",
        "echo Error: Please sign in to view account usage. 1>&2",
        "exit /b 1",
        ":limits",
        "type \"%~dp0limits.json\"",
        "exit /b 0",
        "",
    ]
    .join("\r\n");
    fs::write(dir.join("agy.cmd"), script).unwrap();
}

#[test]
fn an_expired_token_is_renewed_with_one_message_and_the_limits_come_back() {
    let dir = tempdir().unwrap();
    write_agy_with_refused_login(dir.path(), 0);
    let (screen, poll, _) = run_app(dir.path());
    assert_eq!(screen.nudges, [Some(NudgeReason::RenewToken)]);
    assert_eq!(screen.tray.expect("tray").badge_remaining_pct, Some(40));
    assert!(poll["gemini"]["error"].is_null());
}

#[test]
fn a_failed_renewal_shows_an_expired_token_and_waits_before_the_next_try() {
    let dir = tempdir().unwrap();
    write_agy_with_refused_login(dir.path(), 1);
    let (screen, poll, _) = run_app(dir.path());
    assert_eq!(screen.nudges, [Some(NudgeReason::RenewToken)]);
    let taskbar = screen.taskbar.expect("taskbar");
    assert_eq!(taskbar.segments[0].text, "token expired");
    assert_eq!(poll["gemini"]["error"], "token_expired");
}

#[test]
fn an_unused_five_hour_window_is_not_woken_by_default() {
    let reply = usage_reply(r#"{"id":"gemini-5h","window":"5h","remaining_fraction":1}"#);
    let (screen, _, _) = show(&reply, "", 0);
    assert_eq!(screen.tray.expect("tray").badge_remaining_pct, Some(100));
    assert_eq!(screen.nudges, [], "a wake would use real allowance");
}

#[test]
fn failures_show_the_matching_text() {
    let sign_in = "Error: Please sign in to view account usage.";
    let old_cli = "Error: unexpected argument \"usage\"";
    for (stdout, stderr, code, label, error) in [
        ("", sign_in, 1, "not logged in", "no_credentials"),
        ("", old_cli, 2, "bad response", "bad_response"),
        ("<html>", "", 0, "bad response", "bad_response"),
        (&usage_reply(""), "", 0, "no data", "no_data"),
        ("", "read: network is unreachable", 1, "offline", "offline"),
    ] {
        let (screen, poll, poll_code) = show(stdout, stderr, code);
        assert_eq!(screen.tray.expect("tray").icon_color, IconColor::Grey);
        assert_eq!(screen.taskbar.expect("taskbar").segments[0].text, label);
        assert_eq!(poll["gemini"]["error"], error);
        assert_eq!(poll_code, 1);
        assert_eq!(screen.nudges, [], "a message cannot repair this");
    }
}

/// Create one conversation of `agy` with one request in a project folder.
fn write_conversation(path: &Path, usage: Vec<u8>, seconds: u64) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let db = Connection::open(path).unwrap();
    db.execute_batch(
        "CREATE TABLE gen_metadata (idx INTEGER PRIMARY KEY, data BLOB);
         CREATE TABLE steps (idx INTEGER PRIMARY KEY, metadata BLOB);
         CREATE TABLE trajectory_metadata_blob (id TEXT PRIMARY KEY, data BLOB);",
    )
    .unwrap();
    let generation = generation_blob(&GenerationFixture {
        model_id: 1525,
        model_name: "gemini-4-hydrogen-tiered-high",
        usage: usage.clone(),
        retries: Vec::new(),
    });
    db.execute("INSERT INTO gen_metadata VALUES (0, ?1)", [generation])
        .unwrap();
    db.execute(
        "INSERT INTO steps VALUES (?1, ?2)",
        params![1, step_blob(&StepFixture { seconds, usage })],
    )
    .unwrap();
    db.execute(
        "INSERT INTO trajectory_metadata_blob VALUES ('main', ?1)",
        [trajectory_blob(seconds, "file:///c%3A/work/alpha")],
    )
    .unwrap();
}

#[test]
fn conversations_reach_the_project_table_and_the_30_day_totals() {
    let dir = tempdir().unwrap();
    let yesterday = (now() - Duration::days(1)).timestamp() as u64;
    let usage = usage_blob(1525, 1_000_000, 1_000_000, 0, "request-1");
    // The same conversation is also in the backup folder, and must count once.
    for folder in ["live", "backup"] {
        let database = dir.path().join(folder).join("chat.db");
        write_conversation(&database, usage.clone(), yesterday);
    }
    let roots = LogRoots {
        claude: Vec::new(),
        codex: Vec::new(),
        gemini: vec![dir.path().join("live"), dir.path().join("backup")],
    };
    let store = SessionHistoryStore::new(dir.path().join("sessions.sqlite3"));
    let Msg::LocalUsageLoaded(report) = scan_local_usage(&store, &roots, now()) else {
        panic!("expected LocalUsageLoaded");
    };

    let rows = project_rows(&report, ProjectFilter::Only(ProviderId::Gemini));
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].project, "alpha");
    assert_eq!(rows[0].provider, "Gemini");
    assert_eq!(rows[0].sessions, "1");
    assert_eq!(rows[0].tokens, "2,000,000");
    assert_eq!(rows[0].cost, "$9.00");
    let totals = &report.provider_summaries[2];
    assert_eq!(totals.provider, ProviderId::Gemini);
    assert_eq!(totals.total_tokens, 2_000_000);
}
