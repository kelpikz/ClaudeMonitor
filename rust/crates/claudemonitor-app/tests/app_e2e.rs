//! End-to-end scenarios driving [`AppRuntime`] from "data received from the API" to
//! "what every surface is told to show", using a fake clock and a fake effect executor.
//!
//! The eight scenarios mirror `docs/rewrite/architecture-demo.html`.

use std::collections::BTreeMap;
use std::fs;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration as StdDuration;

use chrono::{DateTime, Duration, TimeZone, Utc};
use claudemonitor_app::inbox::{Inbox, noop_waker};
use claudemonitor_app::runtime::{AppRuntime, EffectExecutor};
use claudemonitor_app::settings_bridge::{
    PendingSettings, ProjectFilter, SettingsError, project_rows, taskbar_status_text,
};
use claudemonitor_app::surfaces::{CardRender, CardToggle};
use claudemonitor_app::timer::{ScheduleTimer, poll_deadlines};
use claudemonitor_app::workers::{self, CliProcess, LogRoots, NudgeRequest};
use claudemonitor_core::cli_command::{cli_arguments, format_command_line};
use claudemonitor_core::config::Config;
use claudemonitor_core::models::{
    AllowanceFilter, AllowanceKind, AllowanceObservation, AllowancePeriod, EffortLevel, FetchError,
    NudgeReason, ProviderId, Reading, Rect, SurfaceFailureReason, SurfaceId, UsageCardView,
    UsageWindow,
};
use claudemonitor_core::placement::place_taskbar_label;
use claudemonitor_core::state::{AppState, Effect, Msg};
use claudemonitor_core::time::{Clock, ObservedAt, ResetsAt, SystemClock};
use claudemonitor_sources::{AllowanceHistoryStore, CliProcessOutput, SessionHistoryStore};
use claudemonitor_win::taskbar::{PlacementFn, label_window_rect};

// ---------------------------------------------------------------------------------------------
// Test doubles
// ---------------------------------------------------------------------------------------------

/// Manually advanced clock shared by the runtime and the test.
struct FakeClock {
    now: Mutex<DateTime<Utc>>,
    local_hm: Mutex<(u8, u8)>,
}

impl FakeClock {
    /// Create a clock frozen at `now` with local time 12:00.
    fn at(now: DateTime<Utc>) -> Arc<Self> {
        Arc::new(Self {
            now: Mutex::new(now),
            local_hm: Mutex::new((12, 0)),
        })
    }

    /// Move the clock forward by `seconds`.
    fn advance(&self, seconds: i64) {
        *self.now.lock().unwrap() += Duration::seconds(seconds);
    }

    /// Set the local wall-clock `(hour, minute)` used for quiet hours.
    fn set_local_hm(&self, hm: (u8, u8)) {
        *self.local_hm.lock().unwrap() = hm;
    }

    /// Current fake UTC time.
    fn now(&self) -> DateTime<Utc> {
        *self.now.lock().unwrap()
    }
}

impl Clock for FakeClock {
    fn now_utc(&self) -> DateTime<Utc> {
        self.now()
    }

    fn now_local_hm(&self) -> (u8, u8) {
        *self.local_hm.lock().unwrap()
    }
}

/// CLI process double returning a canned output and recording the argv it was given.
struct FakeProcess {
    output: CliProcessOutput,
    calls: Mutex<Vec<(ProviderId, String, Vec<String>)>>,
}

impl FakeProcess {
    /// A Claude CLI run that exits 0 with a lean JSON reply.
    fn claude_success() -> Self {
        Self {
            output: CliProcessOutput {
                exit_code: Some(0),
                stdout: r#"{"type":"result","is_error":false,"result":"hi","total_cost_usd":0.0005,"usage":{"input_tokens":600,"output_tokens":4}}"#.to_string(),
                stderr: String::new(),
                timed_out: false,
                duration_seconds: 2.0,
                spawn_error: None,
            },
            calls: Mutex::new(Vec::new()),
        }
    }
}

impl CliProcess for FakeProcess {
    fn run(
        &self,
        provider: ProviderId,
        program: &str,
        args: &[String],
        _timeout: StdDuration,
    ) -> CliProcessOutput {
        self.calls
            .lock()
            .unwrap()
            .push((provider, program.to_string(), args.to_vec()));
        self.output.clone()
    }
}

/// Fake executor: records every effect and simulates the few effects whose outcome
/// comes back to the inbox (taskbar failure, nudges, history and log scans).
struct FakeExecutor {
    executed: Vec<Effect>,
    taskbar_failure: Option<SurfaceFailureReason>,
    clock: Arc<FakeClock>,
    process: Arc<FakeProcess>,
    allowance_store: Option<Arc<AllowanceHistoryStore>>,
    session_scan: Option<(Arc<SessionHistoryStore>, LogRoots)>,
    mcp_servers: Vec<String>,
    timer: Option<ScheduleTimer>,
}

impl FakeExecutor {
    /// Executor with no stores and a successful fake CLI.
    fn new(clock: Arc<FakeClock>) -> Self {
        Self {
            executed: Vec::new(),
            taskbar_failure: None,
            clock,
            process: Arc::new(FakeProcess::claude_success()),
            allowance_store: None,
            session_scan: None,
            mcp_servers: Vec::new(),
            timer: None,
        }
    }
}

impl EffectExecutor for FakeExecutor {
    fn execute(&mut self, effect: Effect, state: &AppState, inbox: &Inbox) {
        match &effect {
            Effect::RenderTaskbar(view) if !view.segments.is_empty() => {
                if let Some(reason) = &self.taskbar_failure {
                    inbox.send(Msg::SurfaceFailed {
                        surface: SurfaceId::TaskbarLabel,
                        reason: reason.clone(),
                    });
                }
            }
            Effect::StartNudge {
                provider,
                reason,
                manual,
                model,
                effort,
            } => {
                let request = NudgeRequest {
                    provider: *provider,
                    reason: *reason,
                    manual: *manual,
                    model: model.clone(),
                    effort: *effort,
                };
                inbox.send(workers::run_nudge(
                    &request,
                    &self.mcp_servers,
                    self.process.as_ref(),
                    self.clock.as_ref(),
                ));
            }
            Effect::SaveHistory(observation) => {
                if let Some(store) = &self.allowance_store {
                    store.record(observation).expect("history row saved");
                }
            }
            Effect::LoadAllowanceHistory(filter) => {
                if let Some(store) = &self.allowance_store {
                    let enabled = workers::enabled_providers(&state.config);
                    inbox.send(workers::load_allowance_report(
                        store,
                        *filter,
                        self.clock.now(),
                        &enabled,
                    ));
                }
            }
            Effect::StartLogScan => {
                if let Some((store, roots)) = &self.session_scan {
                    inbox.send(workers::scan_local_usage(store, roots, self.clock.now()));
                }
            }
            _ => {}
        }
        self.executed.push(effect);
    }

    fn sync_deadlines(&mut self, deadlines: &BTreeMap<ProviderId, DateTime<Utc>>) {
        if let Some(timer) = &self.timer {
            timer.set_deadlines(deadlines.clone());
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------------------------

/// 14:21:00 UTC, the start time of every demo scenario.
fn t0() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 27, 14, 21, 0).unwrap()
}

/// A successful reading with `used_5h`% and `used_7d`% used, 5h window resetting in 2h13m.
fn ok_reading(provider: ProviderId, at: DateTime<Utc>, used_5h: f64, used_7d: f64) -> Reading {
    Reading {
        provider,
        observed_at: ObservedAt(at),
        five_hour: Some(UsageWindow {
            utilization_pct: used_5h,
            resets_at: Some(ResetsAt(at + Duration::minutes(133))),
        }),
        seven_day: Some(UsageWindow {
            utilization_pct: used_7d,
            resets_at: Some(ResetsAt(at + Duration::days(3))),
        }),
        error: None,
        status_code: Some(200),
        retry_after_seconds: None,
    }
}

/// A failed reading carrying `error`, an HTTP status, and an optional Retry-After.
fn err_reading(
    provider: ProviderId,
    at: DateTime<Utc>,
    error: FetchError,
    status: u16,
    retry_after_seconds: Option<u64>,
) -> Reading {
    Reading {
        provider,
        observed_at: ObservedAt(at),
        five_hour: None,
        seven_day: None,
        error: Some(error),
        status_code: Some(status),
        retry_after_seconds,
    }
}

/// Default config with Codex switched on as well.
fn both_providers_config() -> Config {
    let mut config = Config::default();
    config.codex.enabled = true;
    config
}

/// Build a runtime around a fresh fake executor.
fn runtime_with(config: Config, clock: &Arc<FakeClock>) -> AppRuntime<FakeExecutor> {
    AppRuntime::new(
        config,
        FakeExecutor::new(Arc::clone(clock)),
        Arc::clone(clock) as Arc<dyn Clock>,
        noop_waker(),
    )
}

/// The taskbar row text the runtime would currently show for `provider`.
fn label_text(runtime: &AppRuntime<FakeExecutor>, provider: ProviderId) -> String {
    let (now, hm) = runtime.now();
    runtime
        .state()
        .taskbar_label_view(now, hm)
        .segments
        .into_iter()
        .find(|segment| segment.provider == provider)
        .map(|segment| segment.text)
        .unwrap_or_default()
}

/// Count how many `StartFetch(provider)` effects are in `effects`.
fn fetch_count(effects: &[Effect], provider: ProviderId) -> usize {
    effects
        .iter()
        .filter(|effect| **effect == Effect::StartFetch(provider))
        .count()
}

/// Whether `effects` contains a render of the tray and of the taskbar label.
fn renders_tray_and_label(effects: &[Effect]) -> bool {
    effects.iter().any(|e| matches!(e, Effect::RenderTray(_)))
        && effects
            .iter()
            .any(|e| matches!(e, Effect::RenderTaskbar(_)))
}

/// Write one Claude Code JSONL session log under `root/<project>/session.jsonl`.
fn write_claude_log(root: &std::path::Path, cwd: &str, at: DateTime<Utc>) {
    let project_dir = root.join("C--work-alpha");
    fs::create_dir_all(&project_dir).unwrap();
    let timestamp = at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let cwd_json = cwd.replace('\\', "\\\\");
    let line = format!(
        r#"{{"type":"assistant","sessionId":"s1","requestId":"req1","isSidechain":false,"cwd":"{cwd_json}","timestamp":"{timestamp}","message":{{"id":"m1","model":"claude-sonnet-4-5-20250929","usage":{{"input_tokens":100,"output_tokens":50,"cache_read_input_tokens":200,"cache_creation_input_tokens":40}}}}}}"#
    );
    fs::write(project_dir.join("session.jsonl"), format!("{line}\n")).unwrap();
}

// ---------------------------------------------------------------------------------------------
// Scenario 1: normal update
// ---------------------------------------------------------------------------------------------

#[test]
fn scenario_1_normal_update_fetches_saves_history_and_renders_every_surface() {
    let clock = FakeClock::at(t0());
    let mut runtime = runtime_with(Config::default(), &clock);

    let start = runtime.dispatch(Msg::Tick);
    assert_eq!(fetch_count(&start, ProviderId::Claude), 1);
    assert_eq!(
        fetch_count(&start, ProviderId::Codex),
        0,
        "Codex is off by default"
    );

    let fetched = runtime.dispatch(Msg::Fetched(ok_reading(
        ProviderId::Claude,
        t0(),
        14.0,
        36.0,
    )));
    assert!(
        fetched
            .iter()
            .any(|e| matches!(e, Effect::SaveHistory(obs) if obs.provider == ProviderId::Claude))
    );
    assert!(renders_tray_and_label(&fetched));
    assert!(
        !fetched
            .iter()
            .any(|e| matches!(e, Effect::RenderUsageCard(_))),
        "the closed card does nothing"
    );
    assert!(label_text(&runtime, ProviderId::Claude).contains("86%"));
    assert!(!label_text(&runtime, ProviderId::Claude).contains('*'));

    // The timer is told the next due time; nothing fetches before it.
    let deadlines = poll_deadlines(runtime.state(), clock.now());
    assert_eq!(
        deadlines.get(&ProviderId::Claude),
        Some(&(t0() + Duration::seconds(60)))
    );
    assert!(!deadlines.contains_key(&ProviderId::Codex));
    assert_eq!(runtime.last_deadlines(), &deadlines);

    clock.advance(60);
    let due = runtime.dispatch(Msg::Due(ProviderId::Claude));
    assert_eq!(due, vec![Effect::StartFetch(ProviderId::Claude)]);

    // Every executed effect reached the executor, in order.
    let executed = &runtime.executor().executed;
    assert_eq!(
        executed.first(),
        Some(&Effect::StartFetch(ProviderId::Claude))
    );
    assert_eq!(
        executed.last(),
        Some(&Effect::StartFetch(ProviderId::Claude))
    );
}

// ---------------------------------------------------------------------------------------------
// Scenario 2: Claude 429, Codex keeps polling, stale mark, recovery
// ---------------------------------------------------------------------------------------------

#[test]
fn scenario_2_claude_429_waits_while_codex_polls_independently_then_recovers() {
    let clock = FakeClock::at(t0());
    let mut runtime = runtime_with(both_providers_config(), &clock);

    let start = runtime.dispatch(Msg::Tick);
    assert_eq!(fetch_count(&start, ProviderId::Claude), 1);
    assert_eq!(fetch_count(&start, ProviderId::Codex), 1);
    runtime.dispatch(Msg::Fetched(ok_reading(
        ProviderId::Claude,
        t0(),
        14.0,
        36.0,
    )));
    clock.advance(30);
    runtime.dispatch(Msg::Fetched(ok_reading(
        ProviderId::Codex,
        clock.now(),
        5.0,
        10.0,
    )));
    assert!(label_text(&runtime, ProviderId::Codex).contains("95%"));

    // 14:22:00 Claude is due and the API answers 429 with Retry-After: 300.
    clock.advance(30);
    runtime.dispatch(Msg::Due(ProviderId::Claude));
    let limited = runtime.dispatch(Msg::Fetched(err_reading(
        ProviderId::Claude,
        clock.now(),
        FetchError::RateLimited,
        429,
        Some(300),
    )));
    assert!(renders_tray_and_label(&limited));
    let wait_until = clock.now() + Duration::seconds(300);
    assert_eq!(
        runtime
            .state()
            .scheduler
            .get(ProviderId::Claude)
            .retry_after_until(),
        Some(wait_until)
    );
    assert!(
        label_text(&runtime, ProviderId::Claude).contains("86%"),
        "old value is kept"
    );

    // The Codex due time did not move.
    let deadlines = poll_deadlines(runtime.state(), clock.now());
    assert_eq!(deadlines.get(&ProviderId::Claude), Some(&wait_until));
    assert_eq!(
        deadlines.get(&ProviderId::Codex),
        Some(&(t0() + Duration::seconds(90)))
    );

    // 14:22:30 Codex polls on its own timer; only its row changes.
    clock.advance(30);
    assert_eq!(
        runtime.dispatch(Msg::Due(ProviderId::Codex)),
        vec![Effect::StartFetch(ProviderId::Codex)]
    );
    runtime.dispatch(Msg::Fetched(ok_reading(
        ProviderId::Codex,
        clock.now(),
        6.0,
        10.0,
    )));
    assert!(label_text(&runtime, ProviderId::Codex).contains("94%"));
    assert!(label_text(&runtime, ProviderId::Claude).contains("86%"));

    // 14:26:01 the last good Claude reading is older than the stale limit: marked with '*'.
    clock.advance(211);
    let stale = runtime.dispatch(Msg::StaleCheck);
    assert!(renders_tray_and_label(&stale));
    assert!(label_text(&runtime, ProviderId::Claude).contains('*'));

    // 14:27:00 the wait is over: Claude fetches again and the mark disappears.
    clock.advance(59);
    assert_eq!(
        poll_deadlines(runtime.state(), clock.now()).get(&ProviderId::Claude),
        Some(&wait_until)
    );
    assert_eq!(
        runtime.dispatch(Msg::Due(ProviderId::Claude)),
        vec![Effect::StartFetch(ProviderId::Claude)]
    );
    runtime.dispatch(Msg::Fetched(ok_reading(
        ProviderId::Claude,
        clock.now(),
        15.0,
        36.0,
    )));
    let text = label_text(&runtime, ProviderId::Claude);
    assert!(text.contains("85%"), "{text}");
    assert!(!text.contains('*'));
    assert_eq!(
        runtime
            .state()
            .scheduler
            .get(ProviderId::Claude)
            .retry_after_until(),
        None
    );
}

// ---------------------------------------------------------------------------------------------
// Scenario 3: Refresh during the 429 wait
// ---------------------------------------------------------------------------------------------

#[test]
fn scenario_3_refresh_during_wait_fetches_codex_only_and_deduplicates_clicks() {
    let clock = FakeClock::at(t0());
    let mut runtime = runtime_with(both_providers_config(), &clock);
    runtime.dispatch(Msg::Tick);
    runtime.dispatch(Msg::Fetched(err_reading(
        ProviderId::Claude,
        t0(),
        FetchError::RateLimited,
        429,
        Some(300),
    )));
    runtime.dispatch(Msg::Fetched(ok_reading(ProviderId::Codex, t0(), 5.0, 10.0)));

    clock.advance(130);
    let first = runtime.dispatch(Msg::UserRefresh);
    assert_eq!(first, vec![Effect::StartFetch(ProviderId::Codex)]);

    let second = runtime.dispatch(Msg::UserRefresh);
    assert!(
        second.is_empty(),
        "a duplicate click while Codex is in flight does nothing"
    );

    // The surfaces say when Claude tries again.
    let (now, hm) = runtime.now();
    let claude_view = runtime.state().provider_view(ProviderId::Claude, now, hm);
    assert_eq!(
        claude_view.retry_after_at,
        Some(t0() + Duration::seconds(300))
    );

    // After Retry-After, Refresh reaches Claude too.
    runtime.dispatch(Msg::Fetched(ok_reading(
        ProviderId::Codex,
        clock.now(),
        5.0,
        10.0,
    )));
    clock.advance(171);
    let after_wait = runtime.dispatch(Msg::UserRefresh);
    assert_eq!(fetch_count(&after_wait, ProviderId::Claude), 1);
}

// ---------------------------------------------------------------------------------------------
// Scenario 4: token expired -> lean nudge -> proof on next fetch
// ---------------------------------------------------------------------------------------------

#[test]
fn scenario_4_expired_token_runs_lean_nudge_and_next_fetch_proves_renewal() {
    let clock = FakeClock::at(t0());
    let mut runtime = runtime_with(Config::default(), &clock);
    runtime.dispatch(Msg::Tick);

    let expired = runtime.dispatch(Msg::Fetched(err_reading(
        ProviderId::Claude,
        t0(),
        FetchError::TokenExpired,
        401,
        None,
    )));
    assert!(expired.iter().any(|e| matches!(
        e,
        Effect::StartNudge {
            provider: ProviderId::Claude,
            reason: Some(NudgeReason::RenewToken),
            manual: false,
            ..
        }
    )));

    // The fake executor ran the lean CLI argv and posted NudgeFinished (exit 0).
    let calls = runtime.executor().process.calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 1);
    let (provider, program, args) = &calls[0];
    assert_eq!(*provider, ProviderId::Claude);
    assert_eq!(program, "claude");
    assert!(
        args.iter()
            .any(|a| a == "--output-format" || a.starts_with("--output-format"))
    );
    assert!(!args.iter().any(|a| a == "--bare"), "never claude --bare");

    let finished = runtime.drain_inbox();
    assert_eq!(
        fetch_count(&finished, ProviderId::Claude),
        1,
        "a success fetches at once"
    );
    assert!(runtime.state().nudgers[&ProviderId::Claude].consecutive_failures() == 0);

    // The next fetch no longer shows an expired token: renewal proven, no new nudge.
    clock.advance(5);
    let proven = runtime.dispatch(Msg::Fetched(ok_reading(
        ProviderId::Claude,
        clock.now(),
        20.0,
        30.0,
    )));
    assert!(
        !proven
            .iter()
            .any(|e| matches!(e, Effect::StartNudge { .. }))
    );
    assert_eq!(
        runtime.state().nudgers[&ProviderId::Claude].consecutive_failures(),
        0
    );
    assert!(label_text(&runtime, ProviderId::Claude).contains("80%"));
}

#[test]
fn scenario_4b_renewal_that_still_shows_expired_token_counts_toward_breaker() {
    let clock = FakeClock::at(t0());
    let mut runtime = runtime_with(Config::default(), &clock);
    runtime.dispatch(Msg::Tick);
    runtime.dispatch(Msg::Fetched(err_reading(
        ProviderId::Claude,
        t0(),
        FetchError::TokenExpired,
        401,
        None,
    )));
    runtime.drain_inbox();

    clock.advance(5);
    let still_expired = runtime.dispatch(Msg::Fetched(err_reading(
        ProviderId::Claude,
        clock.now(),
        FetchError::TokenExpired,
        401,
        None,
    )));
    assert!(
        !still_expired
            .iter()
            .any(|e| matches!(e, Effect::StartNudge { .. })),
        "the cooldown holds the next nudge back"
    );
    assert_eq!(
        runtime.state().nudgers[&ProviderId::Claude].consecutive_failures(),
        1
    );
}

// ---------------------------------------------------------------------------------------------
// Scenario 5: taskbar label NoRoom is isolated
// ---------------------------------------------------------------------------------------------

#[test]
fn scenario_5_taskbar_no_room_is_isolated_and_recovers_on_taskbar_changed() {
    let clock = FakeClock::at(t0());
    let mut runtime = runtime_with(Config::default(), &clock);
    runtime.executor_mut().taskbar_failure = Some(SurfaceFailureReason::NoRoom);
    assert_eq!(taskbar_status_text(runtime.state()), "Shown");

    runtime.dispatch(Msg::Tick);
    let fetched = runtime.dispatch(Msg::Fetched(ok_reading(
        ProviderId::Claude,
        t0(),
        14.0,
        36.0,
    )));
    assert!(renders_tray_and_label(&fetched));

    let failure = runtime.drain_inbox();
    assert!(
        failure.iter().any(|e| matches!(e, Effect::RenderTray(_))),
        "tray still renders"
    );
    assert!(!runtime.state().taskbar_healthy());
    assert_eq!(
        taskbar_status_text(runtime.state()),
        "Hidden: No free room on the taskbar (next to another widget)"
    );

    // Polling continues.
    clock.advance(60);
    assert_eq!(
        runtime.dispatch(Msg::Due(ProviderId::Claude)),
        vec![Effect::StartFetch(ProviderId::Claude)]
    );

    // Room appears again after the taskbar changes.
    runtime.executor_mut().taskbar_failure = None;
    let recovered = runtime.dispatch(Msg::TaskbarChanged);
    assert!(
        recovered
            .iter()
            .any(|e| matches!(e, Effect::RenderTaskbar(_)))
    );
    assert!(runtime.drain_inbox().is_empty());
    assert!(runtime.state().taskbar_healthy());
    assert_eq!(taskbar_status_text(runtime.state()), "Shown");
}

#[test]
fn scenario_5b_a_good_draw_clears_the_failure_and_draws_every_surface_again() {
    let clock = FakeClock::at(t0());
    let mut runtime = runtime_with(Config::default(), &clock);
    runtime.executor_mut().taskbar_failure = Some(SurfaceFailureReason::NoRoom);
    runtime.dispatch(Msg::Tick);
    runtime.dispatch(Msg::Fetched(ok_reading(
        ProviderId::Claude,
        t0(),
        14.0,
        36.0,
    )));
    runtime.drain_inbox();
    assert!(!runtime.state().taskbar_healthy());

    runtime.executor_mut().taskbar_failure = None;
    let recovered = runtime.dispatch(Msg::SurfaceRecovered(SurfaceId::TaskbarLabel));
    assert!(renders_tray_and_label(&recovered));
    assert!(runtime.state().taskbar_healthy());
    assert_eq!(taskbar_status_text(runtime.state()), "Shown");
    assert!(
        runtime
            .dispatch(Msg::SurfaceRecovered(SurfaceId::TaskbarLabel))
            .is_empty(),
        "a second report must not start a loop"
    );
}

#[test]
fn the_label_lands_inside_a_taskbar_that_does_not_start_at_the_screen_corner() {
    // The same callback that `live.rs` gives to `TaskbarLabelSurface`.
    let placement: PlacementFn = Box::new(place_taskbar_label);
    let taskbar = Rect::new(-1920, 1032, 0, 1080);
    let tray = Rect::new(-300, 1032, 0, 1080);
    let slot = placement(taskbar, tray, 120, 40, &[]).expect("room left of the tray");
    assert_eq!(
        slot,
        Rect::new(-420, 1036, -300, 1076),
        "screen coordinates"
    );

    assert_eq!(
        label_window_rect(slot, taskbar, true),
        Rect::new(1500, 4, 1620, 44),
        "a child window is placed from the taskbar's corner, once"
    );
    assert_eq!(
        label_window_rect(slot, taskbar, false),
        slot,
        "a popup from the screen's"
    );
}

#[test]
fn taskbar_status_text_reports_turned_off_when_user_hides_label() {
    let clock = FakeClock::at(t0());
    let mut runtime = runtime_with(Config::default(), &clock);
    runtime.dispatch(Msg::ToggleTaskbar);
    assert_eq!(taskbar_status_text(runtime.state()), "Hidden: turned off");
}

#[test]
fn taskbar_status_text_says_when_no_provider_is_left_to_show() {
    let clock = FakeClock::at(t0());
    let mut config = Config::default();
    config.taskbar.hide_provider(ProviderId::Claude);
    let runtime = runtime_with(config, &clock);
    assert_eq!(
        taskbar_status_text(runtime.state()),
        "Hidden: no provider to show"
    );
}

// ---------------------------------------------------------------------------------------------
// Scenario 6: opening the usage card fetches nothing
// ---------------------------------------------------------------------------------------------

#[test]
fn scenario_6_open_usage_card_renders_existing_views_without_fetching() {
    let clock = FakeClock::at(t0());
    let mut runtime = runtime_with(Config::default(), &clock);
    runtime.dispatch(Msg::Tick);
    runtime.dispatch(Msg::Fetched(ok_reading(
        ProviderId::Claude,
        t0(),
        14.0,
        36.0,
    )));
    clock.advance(10);

    let opened = runtime.dispatch(Msg::OpenCard);
    assert_eq!(opened.len(), 1);
    let Effect::RenderUsageCard(view) = &opened[0] else {
        panic!("expected RenderUsageCard, got {opened:?}");
    };
    assert_eq!(view.providers.len(), 1);
    assert_eq!(view.providers[0].provider, ProviderId::Claude);
    assert_eq!(view.providers[0].five_hour.remaining_pct, Some(86));
    assert_eq!(fetch_count(&opened, ProviderId::Claude), 0);

    // While open, every new reading re-renders the card; closing stops that.
    clock.advance(50);
    runtime.dispatch(Msg::Due(ProviderId::Claude));
    let while_open = runtime.dispatch(Msg::Fetched(ok_reading(
        ProviderId::Claude,
        clock.now(),
        15.0,
        36.0,
    )));
    assert!(
        while_open
            .iter()
            .any(|e| matches!(e, Effect::RenderUsageCard(_)))
    );
    runtime.dispatch(Msg::CloseCard);
    assert!(!runtime.state().card_open);
}

// ---------------------------------------------------------------------------------------------
// Scenario 7: settings pending edits
// ---------------------------------------------------------------------------------------------

#[test]
fn scenario_7_settings_cancel_discards_and_apply_saves_and_reschedules_keeping_retry_after() {
    let clock = FakeClock::at(t0());
    let mut runtime = runtime_with(Config::default(), &clock);
    runtime.dispatch(Msg::Tick);
    runtime.dispatch(Msg::Fetched(err_reading(
        ProviderId::Claude,
        t0(),
        FetchError::RateLimited,
        429,
        Some(300),
    )));
    let retry_until = runtime
        .state()
        .scheduler
        .get(ProviderId::Claude)
        .retry_after_until();
    assert!(retry_until.is_some());

    let original = runtime.state().config.clone();
    let mut pending = PendingSettings::from_config(&original, false);
    assert!(!pending.is_dirty());

    // Cancel: the edit is discarded and nothing reaches the state.
    pending.edit(|form| form.poll_interval_seconds = 120);
    assert!(pending.is_dirty());
    let restored = pending.discard();
    assert_eq!(restored.poll_interval_seconds, 60);
    assert!(!pending.is_dirty());
    assert_eq!(runtime.state().config, original);
    assert!(
        !runtime
            .executor()
            .executed
            .iter()
            .any(|e| matches!(e, Effect::SaveConfig(_)))
    );

    // An invalid edit is refused and leaves the buffer dirty.
    pending.edit(|form| form.quiet_hours_start = "25:00".to_string());
    let refused = pending.commit(&runtime.state().config);
    assert!(matches!(refused, Err(ref errors) if errors.contains(&SettingsError::QuietHoursStart)));
    pending.edit(|form| form.quiet_hours_start = "22:00".to_string());

    // Apply: config saved, schedule rebased, Retry-After preserved.
    pending.edit(|form| form.poll_interval_seconds = 120);
    let commit = pending
        .commit(&runtime.state().config)
        .expect("valid settings");
    assert!(commit.config_changed);
    assert!(!pending.is_dirty(), "Apply leaves nothing pending");
    let applied = runtime.dispatch(Msg::SettingsApplied(Box::new(commit.config.clone())));
    assert!(
        applied
            .iter()
            .any(|e| matches!(e, Effect::SaveConfig(cfg) if cfg.polling.interval_seconds == 120))
    );
    assert_eq!(runtime.state().config.polling.interval_seconds, 120);
    assert_eq!(
        runtime
            .state()
            .scheduler
            .get(ProviderId::Claude)
            .retry_after_until(),
        retry_until,
        "Retry-After survives a new poll interval"
    );
    assert_eq!(
        poll_deadlines(runtime.state(), clock.now()).get(&ProviderId::Claude),
        retry_until.as_ref()
    );
}

#[test]
fn scenario_7b_a_shorter_poll_interval_does_not_wait_for_the_old_deadline() {
    let clock = FakeClock::at(t0());
    let mut config = Config::default();
    config.polling.interval_seconds = 3600;
    let mut runtime = runtime_with(config.clone(), &clock);
    let (inbox, posted) = Inbox::channel(noop_waker());
    runtime.executor_mut().timer = Some(ScheduleTimer::start(
        inbox,
        Arc::clone(&clock) as Arc<dyn Clock>,
        StdDuration::from_secs(3600),
    ));

    runtime.dispatch(Msg::Tick);
    runtime.dispatch(Msg::Fetched(ok_reading(
        ProviderId::Claude,
        t0(),
        14.0,
        36.0,
    )));
    clock.advance(30);
    assert!(
        posted.recv_timeout(StdDuration::from_millis(50)).is_err(),
        "not due for an hour"
    );

    config.polling.interval_seconds = 10;
    runtime.dispatch(Msg::SettingsApplied(Box::new(config)));
    let deadline = runtime.last_deadlines()[&ProviderId::Claude];
    assert!(
        deadline <= clock.now() + Duration::seconds(10),
        "{deadline}"
    );

    // The timer thread waits with the real clock, so only a deadline in the past is posted now.
    clock.advance(10);
    runtime
        .executor_mut()
        .timer
        .as_ref()
        .unwrap()
        .handle()
        .request_stale_check(StdDuration::ZERO);
    let mut seen = Vec::new();
    while let Ok(msg) = posted.recv_timeout(StdDuration::from_millis(500)) {
        seen.push(msg);
    }
    assert!(seen.contains(&Msg::Due(ProviderId::Claude)), "{seen:?}");
}

// ---------------------------------------------------------------------------------------------
// Scenario 8: projects tab log scan + usage tab filter switch
// ---------------------------------------------------------------------------------------------

#[test]
fn scenario_8_projects_scan_and_usage_filter_switch_load_from_local_stores() {
    let dir = tempfile::tempdir().unwrap();
    let claude_root = dir.path().join("claude-projects");
    let clock = FakeClock::at(t0());
    write_claude_log(&claude_root, r"C:\work\alpha", t0() - Duration::days(1));

    let mut runtime = runtime_with(Config::default(), &clock);
    let allowance = Arc::new(AllowanceHistoryStore::new(
        dir.path().join("allowance.sqlite3"),
    ));
    let sessions = Arc::new(SessionHistoryStore::new(
        dir.path().join("sessions.sqlite3"),
    ));
    runtime.executor_mut().allowance_store = Some(Arc::clone(&allowance));
    runtime.executor_mut().session_scan = Some((
        sessions,
        LogRoots {
            claude: vec![claude_root.clone()],
            codex: vec![dir.path().join("no-codex")],
            gemini: vec![dir.path().join("no-gemini")],
        },
    ));

    // Two polls land in the history store through SaveHistory.
    runtime.dispatch(Msg::Tick);
    runtime.dispatch(Msg::Fetched(ok_reading(
        ProviderId::Claude,
        t0(),
        14.0,
        36.0,
    )));
    clock.advance(60);
    runtime.dispatch(Msg::Due(ProviderId::Claude));
    runtime.dispatch(Msg::Fetched(ok_reading(
        ProviderId::Claude,
        clock.now(),
        16.0,
        37.0,
    )));

    // Opening the tab reads history and scans the logs, off the main thread in production.
    let opened = runtime.dispatch(Msg::TabOpened);
    assert!(opened.contains(&Effect::LoadAllowanceHistory(AllowanceFilter::default())));
    assert!(opened.contains(&Effect::StartLogScan));
    runtime.drain_inbox();

    let local = runtime
        .state()
        .local_usage_report
        .clone()
        .expect("log scan loaded");
    let all_rows = project_rows(&local, ProjectFilter::All);
    assert_eq!(all_rows.len(), 1);
    assert_eq!(all_rows[0].project, "alpha");
    assert_eq!(all_rows[0].provider, "Claude");
    assert_eq!(all_rows[0].sessions, "1");
    assert_eq!(all_rows[0].tokens, "390");
    assert_eq!(
        project_rows(&local, ProjectFilter::Only(ProviderId::Claude)).len(),
        1
    );
    assert!(project_rows(&local, ProjectFilter::Only(ProviderId::Codex)).is_empty());

    let first_report = runtime
        .state()
        .allowance_report
        .clone()
        .expect("history loaded");
    assert_eq!(first_report.filter, AllowanceFilter::default());

    // Switching the Usage filter rereads the saved polls, never the API.
    let five_hour_day = AllowanceFilter {
        window: AllowanceKind::FiveHour,
        period: AllowancePeriod::Hours24,
    };
    let switched = runtime.dispatch(Msg::AllowanceFilterChanged(five_hour_day));
    assert_eq!(switched, vec![Effect::LoadAllowanceHistory(five_hour_day)]);
    runtime.drain_inbox();
    let report = runtime
        .state()
        .allowance_report
        .clone()
        .expect("history reloaded");
    assert_eq!(report.filter, five_hour_day);
    let claude_chart = report
        .providers
        .iter()
        .find(|chart| chart.provider == ProviderId::Claude)
        .expect("claude chart");
    let points: usize = claude_chart.segments.iter().map(|s| s.points.len()).sum();
    assert_eq!(points, 2);
    assert_eq!(claude_chart.latest_used_pct, Some(16.0));
    assert_eq!(
        fetch_count(&runtime.executor().executed, ProviderId::Claude),
        2
    );
}

// ---------------------------------------------------------------------------------------------
// Alerts: quiet hours and window resets
// ---------------------------------------------------------------------------------------------

#[test]
fn quiet_hours_suppress_low_limit_notifications() {
    let clock = FakeClock::at(t0());
    let mut config = Config::default();
    config.alerts.quiet_hours_enabled = true;
    let mut runtime = runtime_with(config, &clock);
    clock.set_local_hm((23, 30));

    runtime.dispatch(Msg::Tick);
    runtime.dispatch(Msg::Fetched(ok_reading(
        ProviderId::Claude,
        t0(),
        10.0,
        20.0,
    )));
    clock.advance(60);
    runtime.dispatch(Msg::Due(ProviderId::Claude));
    let quiet = runtime.dispatch(Msg::Fetched(ok_reading(
        ProviderId::Claude,
        clock.now(),
        95.0,
        40.0,
    )));
    assert!(!quiet.iter().any(|e| matches!(e, Effect::Notify(_))));
}

#[test]
fn low_limit_crossings_notify_outside_quiet_hours() {
    let clock = FakeClock::at(t0());
    let mut config = Config::default();
    config.alerts.quiet_hours_enabled = true;
    let mut runtime = runtime_with(config, &clock);
    clock.set_local_hm((12, 0));

    runtime.dispatch(Msg::Tick);
    runtime.dispatch(Msg::Fetched(ok_reading(
        ProviderId::Claude,
        t0(),
        10.0,
        20.0,
    )));
    clock.advance(60);
    runtime.dispatch(Msg::Due(ProviderId::Claude));
    let loud = runtime.dispatch(Msg::Fetched(ok_reading(
        ProviderId::Claude,
        clock.now(),
        95.0,
        40.0,
    )));
    let titles: Vec<String> = loud
        .iter()
        .filter_map(|e| match e {
            Effect::Notify(event) => Some(event.title.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(titles.len(), 3, "{titles:?}");
    assert!(titles.iter().all(|t| t.starts_with("Claude usage below")));
}

#[test]
fn window_reset_raises_reset_notification() {
    let clock = FakeClock::at(t0());
    let mut runtime = runtime_with(Config::default(), &clock);
    runtime.dispatch(Msg::Tick);
    runtime.dispatch(Msg::Fetched(ok_reading(
        ProviderId::Claude,
        t0(),
        60.0,
        20.0,
    )));

    clock.advance(3 * 3600);
    runtime.dispatch(Msg::Due(ProviderId::Claude));
    let mut reset = ok_reading(ProviderId::Claude, clock.now(), 0.0, 20.0);
    reset.five_hour.as_mut().unwrap().resets_at = Some(ResetsAt(clock.now() + Duration::hours(5)));
    let effects = runtime.dispatch(Msg::Fetched(reset));
    assert!(effects.iter().any(|e| matches!(
        e,
        Effect::Notify(event) if event.title == "Claude 5h window reset"
    )));
}

// ---------------------------------------------------------------------------------------------
// Manual run / copy command reach the CLI and the "Last run" box
// ---------------------------------------------------------------------------------------------

#[test]
fn manual_run_and_copy_command_fill_last_run_box() {
    let clock = FakeClock::at(t0());
    let mut runtime = runtime_with(Config::default(), &clock);
    assert_eq!(runtime.state().manual_run_text(ProviderId::Claude), "");

    let copied = runtime.dispatch(Msg::CopyCommandRequested {
        provider: ProviderId::Claude,
        model: "haiku".into(),
        effort: EffortLevel::Low,
        mcp_servers: Vec::new(),
    });
    assert!(
        copied
            .iter()
            .any(|e| matches!(e, Effect::CopyToClipboard(cmd) if cmd.starts_with("claude ")))
    );
    assert!(
        runtime
            .state()
            .manual_run_text(ProviderId::Claude)
            .starts_with("Command copied")
    );

    runtime.dispatch(Msg::ManualRunRequested {
        provider: ProviderId::Claude,
        model: "haiku".into(),
        effort: EffortLevel::Low,
        mcp_servers: Vec::new(),
    });
    let finished = runtime.drain_inbox();
    assert!(renders_tray_and_label(&finished));
    let text = runtime.state().manual_run_text(ProviderId::Claude);
    assert!(text.contains("hi"), "{text}");
}

#[test]
fn the_copied_codex_command_is_the_command_that_runs() {
    let clock = FakeClock::at(t0());
    let mut runtime = runtime_with(both_providers_config(), &clock);
    let servers = vec!["docs".to_string()];
    runtime.executor_mut().mcp_servers = servers.clone();

    let copied = runtime.dispatch(Msg::CopyCommandRequested {
        provider: ProviderId::Codex,
        model: String::new(),
        effort: EffortLevel::Default,
        mcp_servers: servers.clone(),
    });
    let Some(Effect::CopyToClipboard(command)) = copied.first() else {
        panic!("expected CopyToClipboard, got {copied:?}");
    };
    assert!(command.contains("docs"), "{command}");

    runtime.dispatch(Msg::ManualRunRequested {
        provider: ProviderId::Codex,
        model: String::new(),
        effort: EffortLevel::Default,
        mcp_servers: servers.clone(),
    });
    let calls = runtime.executor().process.calls.lock().unwrap().clone();
    let (provider, _, args) = &calls[0];
    assert_eq!(*provider, ProviderId::Codex);
    assert_eq!(
        *args,
        cli_arguments(ProviderId::Codex, "", EffortLevel::Default, &servers)
    );
    assert_eq!(
        *command,
        format_command_line(ProviderId::Codex, "", EffortLevel::Default, &servers)
    );
}

// ---------------------------------------------------------------------------------------------
// The real timer thread
// ---------------------------------------------------------------------------------------------

#[test]
fn schedule_timer_posts_due_at_deadline_and_stale_ticks_without_busy_polling() {
    let (inbox, receiver) = Inbox::channel(noop_waker());
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let mut timer = ScheduleTimer::start(inbox, Arc::clone(&clock), StdDuration::from_millis(150));

    let mut deadlines = BTreeMap::new();
    deadlines.insert(
        ProviderId::Codex,
        clock.now_utc() + Duration::milliseconds(40),
    );
    timer.set_deadlines(deadlines);

    let first = receiver
        .recv_timeout(StdDuration::from_secs(2))
        .expect("Due posted");
    assert_eq!(first, Msg::Due(ProviderId::Codex));

    let second = receiver
        .recv_timeout(StdDuration::from_secs(2))
        .expect("stale tick posted");
    assert_eq!(
        second,
        Msg::StaleCheck,
        "the deadline is posted once, then only stale ticks"
    );

    let started = std::time::Instant::now();
    timer.stop();
    assert!(
        started.elapsed() < StdDuration::from_secs(1),
        "stop wakes the condvar"
    );
    while receiver.try_recv().is_ok() {}
    std::thread::sleep(StdDuration::from_millis(250));
    assert!(
        receiver.try_recv().is_err(),
        "a stopped timer posts nothing"
    );
}

#[test]
fn a_burst_of_display_changes_gives_one_early_stale_check() {
    let (inbox, receiver) = Inbox::channel(noop_waker());
    let timer = ScheduleTimer::start(inbox, Arc::new(SystemClock), StdDuration::from_secs(3600));
    let handle = timer.handle();
    for _ in 0..10 {
        handle.request_stale_check(StdDuration::from_millis(100));
    }
    assert_eq!(
        receiver.recv_timeout(StdDuration::from_secs(5)),
        Ok(Msg::StaleCheck)
    );
    assert!(
        receiver
            .recv_timeout(StdDuration::from_millis(300))
            .is_err()
    );
}

// ---------------------------------------------------------------------------------------------
// Hover over the taskbar label
// ---------------------------------------------------------------------------------------------

/// The usage card that `effects` draws, if there is one.
fn drawn_card(effects: Vec<Effect>) -> Option<UsageCardView> {
    effects.into_iter().find_map(|effect| match effect {
        Effect::RenderUsageCard(view) => Some(view),
        _ => None,
    })
}

#[test]
fn hovering_the_label_shows_current_data_of_every_provider_until_the_pointer_leaves() {
    let clock = FakeClock::at(t0());
    let mut runtime = runtime_with(both_providers_config(), &clock);
    let card = CardToggle::default();
    runtime.dispatch(Msg::Tick);
    runtime.dispatch(Msg::Fetched(ok_reading(
        ProviderId::Claude,
        t0(),
        3.0,
        40.0,
    )));
    runtime.dispatch(Msg::Fetched(err_reading(
        ProviderId::Codex,
        t0(),
        FetchError::NoCredentials,
        401,
        None,
    )));

    clock.advance(30);
    let msg = card.on_hover_start().expect("a hover opens the card");
    let view = drawn_card(runtime.dispatch(msg)).expect("card");
    assert_eq!(card.on_render(false), CardRender::Preview);
    let claude = &view.providers[0];
    assert_eq!(claude.five_hour.remaining_pct, Some(97));
    assert_eq!(claude.seven_day.remaining_pct, Some(60));
    assert!(
        claude.last_updated_label.contains("30s"),
        "the age is counted at the hover: {}",
        claude.last_updated_label
    );
    let codex = &view.providers[1];
    assert_eq!(codex.five_hour.remaining_pct, None);
    assert!(codex.error_summary.is_some());

    // A new reading is drawn into the open preview.
    let refreshed = drawn_card(runtime.dispatch(Msg::Fetched(ok_reading(
        ProviderId::Claude,
        clock.now(),
        10.0,
        41.0,
    ))))
    .expect("refreshed card");
    assert_eq!(card.on_render(true), CardRender::Update);
    assert_eq!(refreshed.providers[0].five_hour.remaining_pct, Some(90));

    let msg = card.on_hover_end().expect("leaving closes the card");
    assert_eq!(drawn_card(runtime.dispatch(msg)), None);
    assert!(!runtime.state().card_open);
}

#[test]
fn clicking_the_label_keeps_current_data_open_until_the_next_click() {
    let clock = FakeClock::at(t0());
    let mut runtime = runtime_with(both_providers_config(), &clock);
    let card = CardToggle::default();
    runtime.dispatch(Msg::Tick);
    runtime.dispatch(Msg::Fetched(ok_reading(
        ProviderId::Claude,
        t0(),
        3.0,
        40.0,
    )));
    runtime.dispatch(Msg::Fetched(err_reading(
        ProviderId::Codex,
        t0(),
        FetchError::BadResponse,
        200,
        None,
    )));

    runtime.dispatch(card.on_hover_start().expect("preview"));
    card.on_render(false);
    let msg = card.on_label_click().expect("a click opens the card");
    let view = drawn_card(runtime.dispatch(msg)).expect("card");
    assert_eq!(card.on_render(false), CardRender::ShowAboveLabel);
    assert_eq!(view.providers[0].five_hour.remaining_pct, Some(97));
    assert_eq!(view.providers[1].five_hour.remaining_pct, None);
    assert!(view.providers[1].error_summary.is_some());

    assert_eq!(card.on_hover_end(), None);
    assert!(
        runtime.state().card_open,
        "the pointer left, the card stays"
    );
    let refreshed = runtime.dispatch(Msg::Fetched(ok_reading(
        ProviderId::Claude,
        clock.now(),
        10.0,
        41.0,
    )));
    let refreshed = drawn_card(refreshed).expect("refreshed card");
    assert_eq!(refreshed.providers[0].five_hour.remaining_pct, Some(90));

    runtime.dispatch(card.on_label_click().expect("the next click closes"));
    assert!(!runtime.state().card_open);
}

/// Shows and hides a pretend card window in the same way as the live executor.
#[derive(Default)]
struct CardExecutor {
    toggle: Rc<CardToggle>,
    card_visible: bool,
}

impl EffectExecutor for CardExecutor {
    fn execute(&mut self, effect: Effect, _state: &AppState, _inbox: &Inbox) {
        if let Effect::RenderUsageCard(_) = effect {
            // An update draws into an open card only. It does not show a hidden one.
            let drawing = self.toggle.on_render(self.card_visible);
            self.card_visible |= !matches!(drawing, CardRender::Skip | CardRender::Update);
        }
    }

    fn after_msg(&mut self, state: &AppState, _inbox: &Inbox) {
        self.card_visible &= state.card_open;
    }
}

#[test]
fn clicks_and_hovers_that_wait_together_leave_the_card_as_the_last_one_asked() {
    let hover: fn(&CardToggle) -> Option<Msg> = CardToggle::on_hover_start;
    let leave: fn(&CardToggle) -> Option<Msg> = CardToggle::on_hover_end;
    let click: fn(&CardToggle) -> Option<Msg> = CardToggle::on_label_click;
    let cases = [
        (vec![hover], true),
        (vec![hover, leave], false),
        (vec![hover, leave, click], true),
        (vec![hover, leave, hover], true),
        (vec![click, click, click], true),
        (vec![hover, click, leave], true),
        (vec![hover, click, click], false),
    ];
    for (number, (actions, expected)) in cases.into_iter().enumerate() {
        let clock = FakeClock::at(t0());
        let executor = CardExecutor::default();
        let toggle = Rc::clone(&executor.toggle);
        let mut runtime = AppRuntime::new(both_providers_config(), executor, clock, noop_waker());
        for action in actions {
            if let Some(msg) = action(&toggle) {
                runtime.inbox().send(msg);
            }
        }
        runtime.drain_inbox();
        assert_eq!(runtime.executor().card_visible, expected, "case {number}");
        assert_eq!(runtime.state().card_open, expected, "case {number}");
        assert_eq!(toggle.is_open(), expected, "case {number}");
    }
}

#[test]
fn both_periods_show_an_early_reset_just_after_the_24_hour_cutoff() {
    let dir = tempfile::tempdir().unwrap();
    let store = AllowanceHistoryStore::new(dir.path().join("history.sqlite3"));
    let now = Utc.with_ymd_and_hms(2026, 12, 30, 12, 0, 0).unwrap();
    let cutoff = now - Duration::hours(24);
    let reset_seen = cutoff + Duration::minutes(1);
    for (observed_at, used, resets_at) in [
        (cutoff - Duration::minutes(1), 50.0, now + Duration::days(3)),
        (reset_seen, 0.0, reset_seen + Duration::days(7)),
    ] {
        store
            .record(&AllowanceObservation {
                provider: ProviderId::Codex,
                observed_at: ObservedAt(observed_at),
                poll_interval_seconds: 60,
                five_hour: None,
                seven_day: Some(UsageWindow {
                    utilization_pct: used,
                    resets_at: Some(ResetsAt(resets_at)),
                }),
                fetch_error: None,
            })
            .unwrap();
    }

    for period in [AllowancePeriod::Hours24, AllowancePeriod::Days7] {
        let filter = AllowanceFilter {
            window: AllowanceKind::SevenDay,
            period,
        };
        let msg = workers::load_allowance_report(&store, filter, now, &[ProviderId::Codex]);
        let Msg::AllowanceLoaded(report) = msg else {
            panic!("the worker sends the report");
        };
        let codex = report
            .providers
            .iter()
            .find(|chart| chart.provider == ProviderId::Codex)
            .expect("codex chart");
        let resets: Vec<_> = codex.resets.iter().map(|r| r.timestamp).collect();
        assert_eq!(resets, [reset_seen], "{period:?}");
    }
}
