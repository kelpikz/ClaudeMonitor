//! Unit tests for `PendingSettings`, rotating log file rollover, `poll_cmd` JSON formatting,
//! `logging::log_reading`, and `workers`.

use std::cell::Cell;
use std::fs;
use std::io::{self, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use chrono::{DateTime, TimeZone, Utc};
use claudemonitor_app::SINGLE_INSTANCE_MUTEX;
use claudemonitor_app::inbox::{Inbox, coalescing_waker, noop_waker};
use claudemonitor_app::logging::{
    RotatingFileWriter, SharedRotatingWriter, format_reading_log, install_panic_hook,
};
use claudemonitor_app::poll_cmd::{attach_parent_console, run_poll_with_registry};
use claudemonitor_app::settings_bridge::{
    PendingSettings, ProjectFilter, SettingsError, card_design_from_index, card_design_to_index,
    chart_canvas_size, dpi_from_scale_factor, format_low_thresholds, parse_low_thresholds,
    project_rows, provider_from_index, provider_to_index,
};
use claudemonitor_app::surfaces::{CardRender, CardToggle, SurfaceHealth};
use claudemonitor_app::workers::{
    self, ActiveJobs, DEFAULT_NUDGE_TIMEOUT, LogRoots, RunGate, spawn_reporting, spawn_thread,
};
use claudemonitor_app::writer::{AllowanceReload, OrderedWriter, WriteJob, WriteTargets};
use claudemonitor_core::config::Config;
use claudemonitor_core::models::{
    AllowanceFilter, AllowanceObservation, CardDesign, EffortLevel, FetchError, LocalUsageReport,
    ProjectUsageRow, ProviderId, Reading, SurfaceFailureReason, SurfaceId, UsageWindow,
};
use claudemonitor_core::state::Msg;
use claudemonitor_core::time::{Clock, ObservedAt, ResetsAt, SystemClock};
use claudemonitor_sources::{
    AllowanceHistoryStore, ConfigStore, ProviderRegistry, ReadingSource, SessionHistoryStore,
};

fn sample_time() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 27, 15, 0, 0).unwrap()
}

struct StubSource {
    provider: ProviderId,
    reading: Reading,
}

impl ReadingSource for StubSource {
    fn provider(&self) -> ProviderId {
        self.provider
    }

    fn fetch(&self) -> Reading {
        self.reading.clone()
    }

    fn default_model(&self) -> String {
        String::new()
    }
}

#[test]
fn parse_and_format_low_thresholds_round_trip_and_validate() {
    assert_eq!(parse_low_thresholds("50, 30, 10"), Ok(vec![50, 30, 10]));
    assert_eq!(parse_low_thresholds("10, 50, 30, 30"), Ok(vec![50, 30, 10]));
    assert_eq!(parse_low_thresholds("   "), Ok(Vec::new()));
    assert!(parse_low_thresholds("0, 50").is_err());
    assert!(parse_low_thresholds("100").is_err());
    assert!(parse_low_thresholds("abc").is_err());
    assert_eq!(format_low_thresholds(&[50, 30, 10]), "50, 30, 10");
}

#[test]
fn pending_settings_validates_thresholds_intervals_and_quiet_hours() {
    let cfg = Config::default();
    let mut pending = PendingSettings::from_config(&cfg, false);

    // Red >= Amber is rejected.
    pending.edit(|f| {
        f.amber_below = 30;
        f.red_below = 30;
    });
    let errs = pending.commit(&cfg).unwrap_err();
    assert!(errs.contains(&SettingsError::ThresholdsOrder));

    // Reset and test invalid low thresholds.
    pending.discard();
    pending.edit(|f| f.low_thresholds_text = "50, nope".to_string());
    let errs = pending.commit(&cfg).unwrap_err();
    assert!(errs.contains(&SettingsError::LowThresholds));

    // Reset and test invalid quiet hours end.
    pending.discard();
    pending.edit(|f| f.quiet_hours_end = "99:00".to_string());
    let errs = pending.commit(&cfg).unwrap_err();
    assert!(errs.contains(&SettingsError::QuietHoursEnd));

    // Reset and test valid commit including autostart change.
    pending.discard();
    pending.edit(|f| {
        f.start_with_windows = true;
        f.claude.effort = EffortLevel::High;
        f.codex.enabled = true;
        f.low_thresholds_text = "40, 20".to_string();
    });
    assert!(pending.is_dirty());
    let commit = pending.commit(&cfg).expect("valid settings");
    assert!(commit.config_changed);
    assert!(commit.autostart_changed);
    assert!(commit.start_with_windows);
    assert_eq!(commit.config.claude.effort, EffortLevel::High);
    assert!(commit.config.codex.enabled);
    assert_eq!(commit.config.alerts.low_thresholds, vec![40, 20]);
    assert!(!pending.is_dirty());
}

#[test]
fn rotating_file_writer_rolls_over_and_keeps_three_backups() {
    let dir = tempfile::tempdir().unwrap();
    let log_path = dir.path().join("claudemonitor.log");

    // Tiny max_bytes (50) to trigger multiple rotations.
    let mut writer = RotatingFileWriter::new(log_path.clone(), 50, 3).unwrap();
    for i in 0..8 {
        let record = format!("line-{i}-0123456789abcdef0123456789\n");
        writer.write_all(record.as_bytes()).unwrap();
    }
    writer.flush().unwrap();

    assert!(log_path.exists());
    assert!(dir.path().join("claudemonitor.log.1").exists());
    assert!(dir.path().join("claudemonitor.log.2").exists());
    assert!(dir.path().join("claudemonitor.log.3").exists());
    assert!(!dir.path().join("claudemonitor.log.4").exists());

    let current = fs::read_to_string(&log_path).unwrap();
    assert!(current.contains("line-7"));
}

#[test]
fn format_reading_log_matches_info_and_error_conventions() {
    let ok = Reading {
        provider: ProviderId::Claude,
        observed_at: ObservedAt(sample_time()),
        five_hour: Some(UsageWindow {
            utilization_pct: 87.0,
            resets_at: Some(ResetsAt(sample_time())),
        }),
        seven_day: Some(UsageWindow {
            utilization_pct: 64.0,
            resets_at: Some(ResetsAt(sample_time())),
        }),
        error: None,
        status_code: Some(200),
        retry_after_seconds: None,
    };
    let (is_err, line) = format_reading_log(&ok);
    assert!(!is_err);
    assert_eq!(line, "fetched claude 5h=87% 7d=64%");

    let err = Reading {
        provider: ProviderId::Codex,
        observed_at: ObservedAt(sample_time()),
        five_hour: None,
        seven_day: None,
        error: Some(FetchError::RateLimited),
        status_code: Some(429),
        retry_after_seconds: Some(120),
    };
    let (is_err, line) = format_reading_log(&err);
    assert!(is_err);
    assert!(line.contains("codex"));
    assert!(line.contains("rate_limited") || line.contains("RateLimited"));
}

#[test]
fn gemini_settings_are_validated_and_saved_like_the_others() {
    let cfg = Config::default();
    let mut pending = PendingSettings::from_config(&cfg, false);
    pending.edit(|f| f.provider_mut(ProviderId::Gemini).cooldown_seconds = 5);
    let errors = pending.commit(&cfg).unwrap_err();
    assert_eq!(
        errors,
        [SettingsError::ProviderCooldown(ProviderId::Gemini)]
    );
    assert_eq!(
        errors[0].message(),
        "Gemini cooldown must be between 60 and 86400 seconds."
    );

    pending.discard();
    pending.edit(|f| {
        f.gemini.enabled = true;
        f.gemini.model = " gemini-4-hydrogen ".to_string();
    });
    let commit = pending.commit(&cfg).expect("valid settings");
    assert!(commit.config.gemini.enabled);
    assert_eq!(commit.config.gemini.model, "gemini-4-hydrogen");
    assert_eq!(commit.config.codex, cfg.codex);
}

#[test]
fn provider_and_filter_choices_follow_the_order_on_screen() {
    for (index, provider) in ProviderId::ALL.into_iter().enumerate() {
        let index = index as i32;
        assert_eq!(provider_from_index(index), provider);
        assert_eq!(provider_to_index(provider), index);
        assert_eq!(
            ProjectFilter::from_index(index + 1),
            ProjectFilter::Only(provider)
        );
    }
    for unknown in [-1, 0, 99] {
        assert_eq!(ProjectFilter::from_index(unknown), ProjectFilter::All);
    }
    assert_eq!(provider_from_index(99), ProviderId::Claude);
}

#[test]
fn poll_cmd_serializes_pretty_json_for_both_providers() {
    let mut registry = ProviderRegistry::new();
    registry.register(Arc::new(StubSource {
        provider: ProviderId::Claude,
        reading: Reading {
            provider: ProviderId::Claude,
            observed_at: ObservedAt(sample_time()),
            five_hour: Some(UsageWindow {
                utilization_pct: 12.5,
                resets_at: Some(ResetsAt(sample_time())),
            }),
            seven_day: None,
            error: None,
            status_code: Some(200),
            retry_after_seconds: None,
        },
    }));
    registry.register(Arc::new(StubSource {
        provider: ProviderId::Codex,
        reading: Reading {
            provider: ProviderId::Codex,
            observed_at: ObservedAt(sample_time()),
            five_hour: None,
            seven_day: None,
            error: Some(FetchError::NoCredentials),
            status_code: None,
            retry_after_seconds: None,
        },
    }));

    let (json, exit_code) = run_poll_with_registry(&registry);
    assert_eq!(exit_code, 0, "at least one provider succeeded");
    let parsed: serde_json::Value = serde_json::from_str(&json).expect("valid JSON");
    assert_eq!(parsed["claude"]["five_hour"]["utilization_pct"], 12.5);
    assert_eq!(parsed["codex"]["error"], "no_credentials");
}

#[test]
fn project_rows_filters_by_provider_and_formats_cost_and_tokens() {
    let report = LocalUsageReport {
        generated_at: ObservedAt(sample_time()),
        provider_summaries: Vec::new(),
        projects: vec![
            ProjectUsageRow {
                project_path: r"C:\work\alpha".into(),
                project_name: "alpha".into(),
                provider: ProviderId::Claude,
                sessions: 3,
                total_tokens: 12_500,
                input_tokens: 5_000,
                output_tokens: 2_500,
                cache_read_tokens: 4_000,
                cache_write_tokens: 1_000,
                estimated_cost_usd: Some(1.25),
                has_unpriced_usage: false,
            },
            ProjectUsageRow {
                project_path: r"C:\work\beta".into(),
                project_name: "beta".into(),
                provider: ProviderId::Codex,
                sessions: 1,
                total_tokens: 500,
                input_tokens: 400,
                output_tokens: 100,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                estimated_cost_usd: None,
                has_unpriced_usage: true,
            },
        ],
    };

    assert_eq!(project_rows(&report, ProjectFilter::All).len(), 2);
    let claude = project_rows(&report, ProjectFilter::Only(ProviderId::Claude));
    assert_eq!(claude.len(), 1);
    assert_eq!(claude[0].project, "alpha");
    assert_eq!(claude[0].tokens, "12,500");
    assert_eq!(claude[0].cost, "$1.25");

    let codex = project_rows(&report, ProjectFilter::Only(ProviderId::Codex));
    assert_eq!(codex.len(), 1);
    assert_eq!(codex[0].project, "beta");
    assert_eq!(codex[0].cost, "Unpriced");
}

// ---------------------------------------------------------------------------------------------
// Startup: mutex, console, and early messages
// ---------------------------------------------------------------------------------------------

#[test]
fn the_single_instance_mutex_name_stays_stable_for_upgrades() {
    // Must match the retired v0.1 Python release so an upgrade never runs two instances together.
    assert_eq!(SINGLE_INSTANCE_MUTEX, "ClaudeMonitor.SingleInstance");
}

#[test]
fn redirected_output_keeps_its_target() {
    // The test runner gives this process a console, a file, or a pipe.
    assert!(!attach_parent_console());
}

#[test]
fn a_waker_posts_one_drain_until_that_drain_starts() {
    let posted = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&posted);
    let (inbox, receiver) = Inbox::channel(coalescing_waker(move |pending| {
        sink.lock().unwrap().push(pending);
    }));

    inbox.send(Msg::Tick);
    inbox.send(Msg::StaleCheck);
    assert_eq!(posted.lock().unwrap().len(), 1);

    // The drain starts: the next message needs a drain of its own.
    posted.lock().unwrap().clear();
    inbox.send(Msg::UserRefresh);
    assert_eq!(posted.lock().unwrap().len(), 1);
    assert_eq!(std::iter::from_fn(|| receiver.try_recv().ok()).count(), 3);
}

#[test]
fn a_drain_that_could_not_be_posted_does_not_block_later_ones() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&attempts);
    // The event loop does not run yet, so every post fails and drops its drain.
    let (inbox, receiver) = Inbox::channel(coalescing_waker(move |_pending| {
        counter.fetch_add(1, Ordering::SeqCst);
    }));
    inbox.send(Msg::Tick);
    inbox.send(Msg::StaleCheck);
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    assert_eq!(
        receiver.try_recv(),
        Ok(Msg::Tick),
        "the messages stay in the inbox"
    );
    assert_eq!(receiver.try_recv(), Ok(Msg::StaleCheck));
}

// ---------------------------------------------------------------------------------------------
// Log file
// ---------------------------------------------------------------------------------------------

#[test]
fn a_log_that_cannot_be_renamed_is_continued_and_loses_nothing() {
    const SHARE_READ_AND_WRITE: u32 = 3;
    let dir = tempfile::tempdir().unwrap();
    let log_path = dir.path().join("claudemonitor.log");
    let backup = |idx: usize| dir.path().join(format!("claudemonitor.log.{idx}"));
    for idx in 1..=3 {
        fs::write(backup(idx), format!("backup-{idx}")).unwrap();
    }
    let mut writer = RotatingFileWriter::new(log_path.clone(), 20, 3).unwrap();
    writer.write_all(b"line-0-0123456789\n").unwrap();

    // Without delete sharing, Windows refuses to rename the file.
    let holder = fs::OpenOptions::new()
        .read(true)
        .share_mode(SHARE_READ_AND_WRITE)
        .open(&log_path)
        .unwrap();
    for i in 1..6 {
        writeln!(writer, "line-{i}-0123456789").unwrap();
    }
    let kept = fs::read_to_string(&log_path).unwrap();
    assert!(
        (0..6).all(|i| kept.contains(&format!("line-{i}-"))),
        "{kept}"
    );
    assert_eq!(fs::read_to_string(backup(2)).unwrap(), "backup-1");
    assert_eq!(fs::read_to_string(backup(3)).unwrap(), "backup-2");

    drop(holder);
    writeln!(writer, "line-6-0123456789").unwrap();
    assert_eq!(fs::read_to_string(backup(1)).unwrap(), kept);
    assert_eq!(
        fs::read_to_string(&log_path).unwrap(),
        "line-6-0123456789\n"
    );
}

#[test]
fn a_panic_is_written_to_the_log() {
    let dir = tempfile::tempdir().unwrap();
    let log_path = dir.path().join("panic.log");
    let writer = RotatingFileWriter::new(log_path.clone(), 1 << 20, 1).unwrap();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(SharedRotatingWriter::new(writer))
        .finish();

    install_panic_hook();
    tracing::subscriber::with_default(subscriber, || {
        let _ = std::panic::catch_unwind(|| panic!("the disk is on fire"));
    });
    let log = fs::read_to_string(&log_path).unwrap();
    assert!(log.contains("ERROR"), "{log}");
    assert!(log.contains("the disk is on fire"), "{log}");
}

// ---------------------------------------------------------------------------------------------
// Workers
// ---------------------------------------------------------------------------------------------

/// Failure message that carries its reason, so a test can read it.
fn nudge_failure(reason: String) -> Msg {
    workers::failed_nudge(ProviderId::Codex, None, true, reason, sample_time())
}

#[test]
fn a_worker_sends_its_result() {
    let (inbox, receiver) = Inbox::channel(noop_waker());
    spawn_reporting(
        |body| spawn_thread("test-ok".to_string(), body),
        &inbox,
        || Msg::Tick,
        nudge_failure,
    );
    assert_eq!(receiver.recv_timeout(Duration::from_secs(5)), Ok(Msg::Tick));
}

#[test]
fn a_worker_that_panics_reports_a_failed_run() {
    let (inbox, receiver) = Inbox::channel(noop_waker());
    spawn_reporting(
        |body| spawn_thread("test-panic".to_string(), body),
        &inbox,
        || panic!("bad reply"),
        nudge_failure,
    );
    let msg = receiver.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(msg, nudge_failure("internal error: bad reply".to_string()));
    assert!(matches!(
        msg,
        Msg::NudgeFinished { provider: ProviderId::Codex, manual: true, ref reply, .. }
            if !reply.succeeded
    ));
}

#[test]
fn a_worker_that_cannot_start_reports_a_failure_at_once() {
    let (inbox, receiver) = Inbox::channel(noop_waker());
    spawn_reporting(
        |_body| Err(io::Error::other("no threads left")),
        &inbox,
        || Msg::Tick,
        |_| workers::failed_fetch(ProviderId::Claude, sample_time()),
    );
    let Ok(Msg::Fetched(reading)) = receiver.try_recv() else {
        panic!("expected a failed fetch");
    };
    assert_eq!(reading.provider, ProviderId::Claude);
    assert_eq!(reading.error, Some(FetchError::Unknown));
    assert!(receiver.try_recv().is_err(), "exactly one message");
}

#[test]
fn a_nudge_has_two_minutes() {
    assert_eq!(DEFAULT_NUDGE_TIMEOUT, Duration::from_secs(120));
}

#[test]
fn shutdown_waits_for_a_running_job_but_not_for_ever() {
    let jobs = ActiveJobs::default();
    assert!(jobs.wait_until_idle(Duration::ZERO));

    let ticket = jobs.begin();
    assert!(!jobs.wait_until_idle(Duration::from_millis(20)));

    let worker = std::thread::spawn(move || {
        let _ticket = ticket;
        std::thread::sleep(Duration::from_millis(50));
    });
    let started = Instant::now();
    assert!(jobs.wait_until_idle(Duration::from_secs(10)));
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "it wakes when the job ends"
    );
    worker.join().unwrap();
}

#[test]
fn many_scan_requests_give_one_running_and_one_waiting_scan() {
    let gate = RunGate::default();
    let runs = Cell::new(0);
    assert!(gate.request());
    assert!(!gate.request());
    gate.run_requested(|| {
        runs.set(runs.get() + 1);
        if runs.get() == 1 {
            assert!((0..5).all(|_| !gate.request()), "no second thread");
        }
    });
    assert_eq!(runs.get(), 2);
    assert!(gate.request(), "the gate is free again");
}

#[test]
fn a_scan_that_panics_or_cannot_start_frees_the_gate() {
    let gate = RunGate::default();
    assert!(gate.request());
    gate.run_requested(|| panic!("broken log"));
    assert!(gate.request());
    gate.reset();
    assert!(gate.request());
}

#[test]
fn a_claude_response_copied_into_two_logs_counts_once() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("claude");
    let line = r#"{"type":"assistant","sessionId":"SESSION","requestId":"req1","isSidechain":false,"cwd":"C:\\work\\alpha","timestamp":"2026-12-27T14:00:00Z","message":{"id":"m1","model":"claude-sonnet-4-5-20250929","usage":{"input_tokens":100,"output_tokens":50}}}"#;
    for session in ["one", "two"] {
        fs::create_dir_all(root.join("alpha")).unwrap();
        let text = line.replace("SESSION", session) + "\n";
        fs::write(root.join("alpha").join(format!("{session}.jsonl")), text).unwrap();
    }
    let store = SessionHistoryStore::new(dir.path().join("sessions.sqlite3"));
    let roots = LogRoots {
        claude: vec![root],
        codex: Vec::new(),
        gemini: Vec::new(),
    };
    let Msg::LocalUsageLoaded(report) = workers::scan_local_usage(&store, &roots, sample_time())
    else {
        panic!("expected LocalUsageLoaded");
    };
    let total: u64 = report.projects.iter().map(|row| row.total_tokens).sum();
    assert_eq!(total, 150);
}

// ---------------------------------------------------------------------------------------------
// Writer thread
// ---------------------------------------------------------------------------------------------

#[test]
fn the_writer_keeps_the_order_and_ends_with_every_job_done() {
    let written = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&written);
    let mut writer = OrderedWriter::start("test-writer", move |job: u32| {
        std::thread::sleep(Duration::from_millis(1));
        assert_ne!(job, 3, "one bad job");
        sink.lock().unwrap().push(job);
    })
    .unwrap();
    for job in 0..20 {
        writer.submit(job).unwrap();
    }
    assert!(writer.finish(Duration::from_secs(10)));
    let expected: Vec<u32> = (0..20).filter(|&job| job != 3).collect();
    assert_eq!(*written.lock().unwrap(), expected);
    assert_eq!(
        writer.submit(99),
        Err(99),
        "a finished writer gives the job back"
    );
}

#[test]
fn a_blocked_disk_stops_neither_submit_nor_shutdown() {
    let (release, blocked) = mpsc::channel::<()>();
    let mut writer = OrderedWriter::start("test-blocked-writer", move |_job: u32| {
        let _ = blocked.recv();
    })
    .unwrap();
    let started = Instant::now();
    writer.submit(1).unwrap();
    writer.submit(2).unwrap();
    assert!(!writer.finish(Duration::from_millis(50)));
    assert!(started.elapsed() < Duration::from_secs(5));
    drop(release);
}

#[test]
fn a_saved_poll_reloads_the_open_usage_tab_only() {
    let dir = tempfile::tempdir().unwrap();
    let (inbox, receiver) = Inbox::channel(noop_waker());
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let config_path = dir.path().join("config.toml");
    let targets = WriteTargets {
        config_store: ConfigStore::new(config_path.clone()),
        allowance_store: Arc::new(AllowanceHistoryStore::new(dir.path().join("a.sqlite3"))),
        clock: Arc::clone(&clock),
        inbox,
    };
    let save = |reload| {
        targets.perform(WriteJob::SaveHistory {
            observation: AllowanceObservation {
                provider: ProviderId::Claude,
                observed_at: ObservedAt(clock.now_utc()),
                poll_interval_seconds: 60,
                five_hour: None,
                seven_day: Some(UsageWindow {
                    utilization_pct: 14.0,
                    resets_at: None,
                }),
                fetch_error: None,
            },
            reload,
        });
    };

    save(None);
    assert!(receiver.try_recv().is_err());

    let filter = AllowanceFilter::default();
    save(Some(AllowanceReload {
        filter,
        enabled: vec![ProviderId::Claude],
    }));
    let Ok(Msg::AllowanceLoaded(report)) = receiver.try_recv() else {
        panic!("expected a new report");
    };
    assert_eq!(report.filter, filter);
    let claude = report
        .providers
        .iter()
        .find(|chart| chart.provider == ProviderId::Claude)
        .unwrap();
    assert_eq!(
        claude.latest_used_pct,
        Some(14.0),
        "the poll was saved first"
    );

    let mut config = Config::default();
    config.polling.interval_seconds = 120;
    targets.perform(WriteJob::SaveConfig(Box::new(config)));
    assert_eq!(
        ConfigStore::new(config_path)
            .load_or_seed()
            .polling
            .interval_seconds,
        120
    );
}

// ---------------------------------------------------------------------------------------------
// Surfaces
// ---------------------------------------------------------------------------------------------

#[test]
fn a_surface_reports_recovery_once_after_a_failure() {
    let health = SurfaceHealth::new(SurfaceId::TaskbarLabel);
    let recovered = Some(Msg::SurfaceRecovered(SurfaceId::TaskbarLabel));
    assert_eq!(health.on_drawn(false), None);
    assert_eq!(
        health.on_failed(SurfaceFailureReason::NoRoom),
        Msg::SurfaceFailed {
            surface: SurfaceId::TaskbarLabel,
            reason: SurfaceFailureReason::NoRoom,
        }
    );
    assert_eq!(health.on_drawn(false), recovered);
    assert_eq!(health.on_drawn(false), None);
    assert_eq!(
        health.on_drawn(true),
        recovered,
        "the state still shows a failure"
    );
}

#[test]
fn a_tray_click_opens_and_closes_the_card() {
    let card = CardToggle::default();
    assert_eq!(card.on_click(false), Some(Msg::OpenCard));
    assert!(!card.is_open());
    assert_eq!(card.on_render(false), CardRender::Show);
    assert!(card.is_open());
    assert_eq!(
        card.on_render(true),
        CardRender::Update,
        "a refresh must not move the card"
    );
    assert_eq!(card.on_click(false), Some(Msg::CloseCard));
    assert!(!card.is_open());
    assert_eq!(card.on_render(false), CardRender::Skip);
}

#[test]
fn the_click_that_dismissed_the_card_does_not_open_it_again() {
    let card = CardToggle::default();
    card.on_click(false);
    card.on_render(false);
    card.on_closed();
    assert_eq!(card.on_click(true), None);
    assert_eq!(
        card.on_render(false),
        CardRender::Skip,
        "a late refresh stays hidden"
    );
    assert_eq!(card.on_click(false), Some(Msg::OpenCard));
}

#[test]
fn hovering_the_label_previews_the_card_until_the_pointer_leaves() {
    let card = CardToggle::default();
    assert_eq!(card.on_hover_start(), Some(Msg::OpenCard));
    assert_eq!(card.on_render(false), CardRender::Preview);
    assert_eq!(card.on_render(true), CardRender::Update);
    assert_eq!(card.on_hover_end(), Some(Msg::CloseCard));
    assert!(!card.is_open());
    assert_eq!(card.on_render(false), CardRender::Skip);
}

#[test]
fn a_pointer_that_leaves_before_the_first_drawing_shows_no_card() {
    let card = CardToggle::default();
    card.on_hover_start();
    assert_eq!(card.on_hover_end(), Some(Msg::CloseCard));
    assert_eq!(card.on_render(false), CardRender::Skip);
}

#[test]
fn hovering_the_label_leaves_a_clicked_card_open() {
    let card = CardToggle::default();
    card.on_click(false);
    assert_eq!(card.on_hover_start(), None);
    assert_eq!(card.on_hover_end(), None);
    assert_eq!(card.on_render(false), CardRender::Show);
    assert_eq!(card.on_hover_start(), None);
    assert_eq!(card.on_hover_end(), None);
    assert!(card.is_open());
}

#[test]
fn a_label_click_keeps_the_previewed_card_open_after_the_pointer_leaves() {
    let card = CardToggle::default();
    card.on_hover_start();
    card.on_render(false);
    assert_eq!(card.on_label_click(), Some(Msg::OpenCard));
    assert_eq!(card.on_render(false), CardRender::ShowAboveLabel);
    assert_eq!(card.on_hover_end(), None, "the card stays open");
    assert_eq!(card.on_render(true), CardRender::Update);

    assert_eq!(card.on_label_click(), Some(Msg::CloseCard));
    assert_eq!(card.on_render(false), CardRender::Skip);
}

#[test]
fn a_label_click_before_the_hover_opens_the_card() {
    let card = CardToggle::default();
    assert_eq!(card.on_label_click(), Some(Msg::OpenCard));
    assert_eq!(card.on_hover_start(), None);
    assert_eq!(card.on_render(false), CardRender::ShowAboveLabel);
    assert_eq!(card.on_hover_end(), None);
    assert!(card.is_open());
}

#[test]
fn a_label_click_during_the_first_drawing_of_a_preview_opens_the_card() {
    let card = CardToggle::default();
    card.on_hover_start();
    assert_eq!(card.on_label_click(), Some(Msg::OpenCard));
    assert_eq!(card.on_render(false), CardRender::ShowAboveLabel);
}

#[test]
fn a_label_click_closes_a_card_that_the_tray_opened() {
    let card = CardToggle::default();
    card.on_click(false);
    card.on_render(false);
    assert_eq!(card.on_label_click(), Some(Msg::CloseCard));
    assert!(!card.is_open());
}

#[test]
fn a_label_click_opens_the_card_again_just_after_a_dismissal() {
    let card = CardToggle::default();
    card.on_label_click();
    card.on_render(false);
    card.on_closed();
    assert_eq!(card.on_label_click(), Some(Msg::OpenCard));
}

#[test]
fn a_card_that_counts_as_open_but_is_hidden_opens_again() {
    type Opener = fn(&CardToggle) -> Option<Msg>;
    let openers: [(Opener, CardRender); 3] = [
        (|card| card.on_click(false), CardRender::Show),
        (CardToggle::on_label_click, CardRender::ShowAboveLabel),
        (CardToggle::on_hover_start, CardRender::Preview),
    ];
    for (open, expected) in openers {
        let card = CardToggle::default();
        open(&card);
        card.on_render(false);
        assert_eq!(card.on_render(true), CardRender::Update);
        assert_eq!(card.on_render(false), expected);
    }
}

#[test]
fn a_tray_click_after_a_preview_opens_the_card() {
    let card = CardToggle::default();
    card.on_hover_start();
    card.on_render(false);
    card.on_hover_end();
    assert_eq!(card.on_hover_end(), None, "the preview ends only once");
    assert_eq!(card.on_click(false), Some(Msg::OpenCard));
    assert_eq!(card.on_render(false), CardRender::Show);
}

#[test]
fn the_chart_gets_more_pixels_on_a_high_dpi_monitor() {
    assert_eq!(chart_canvas_size(96), (740, 260));
    assert_eq!(chart_canvas_size(144), (1110, 390));
    assert_eq!(chart_canvas_size(dpi_from_scale_factor(2.0)), (1480, 520));
}

// ---------------------------------------------------------------------------------------------
// Pending settings that change from outside the dialog
// ---------------------------------------------------------------------------------------------

#[test]
fn a_taskbar_switch_from_outside_moves_the_baseline_and_an_untouched_draft() {
    let config = Config::default();
    let mut pending = PendingSettings::from_config(&config, false);
    pending.rebase_taskbar(false);
    assert!(!pending.draft().taskbar.enabled);
    assert!(!pending.is_dirty());

    // The user has already changed the switch here, so the draft stays.
    let mut pending = PendingSettings::from_config(&config, false);
    pending.edit(|form| form.taskbar.enabled = false);
    pending.rebase_taskbar(false);
    assert!(!pending.draft().taskbar.enabled);
    pending.rebase_taskbar(true);
    assert!(pending.draft().taskbar.enabled);
}

#[test]
fn a_chosen_card_design_is_committed_and_can_be_dropped() {
    let config = Config::default();
    let mut pending = PendingSettings::from_config(&config, false);
    pending.edit(|form| form.card_design = CardDesign::Numbers);
    assert!(pending.is_dirty());
    assert_eq!(pending.discard().card_design, CardDesign::SlimBars);

    pending.edit(|form| form.card_design = CardDesign::Boxes);
    let commit = pending.commit(&config).unwrap();
    assert!(commit.config_changed);
    assert_eq!(commit.config.card.design, CardDesign::Boxes);
    assert!(!pending.is_dirty());
}

#[test]
fn every_card_design_has_its_own_place_in_the_window() {
    for (index, design) in CardDesign::ALL.into_iter().enumerate() {
        assert_eq!(card_design_to_index(design), index as i32);
        assert_eq!(card_design_from_index(index as i32), design);
    }
    for unknown in [-1, 3] {
        assert_eq!(card_design_from_index(unknown), CardDesign::default());
    }
}

#[test]
fn a_refused_autostart_write_leaves_the_edit_pending() {
    let config = Config::default();
    let mut pending = PendingSettings::from_config(&config, false);
    pending.edit(|form| form.start_with_windows = true);
    assert!(pending.commit(&config).unwrap().autostart_changed);
    assert!(!pending.is_dirty());

    pending.restore_autostart_baseline();
    assert!(pending.is_dirty());
    assert!(
        pending.commit(&config).unwrap().autostart_changed,
        "it is tried again"
    );
}

#[test]
fn format_nudge_log_reports_tokens_cost_and_failure_reason() {
    use claudemonitor_app::logging::format_nudge_log;
    use claudemonitor_core::models::{CliReply, NudgeReason};

    let ok_claude = CliReply {
        succeeded: true,
        detail: String::new(),
        input_tokens: Some(612),
        output_tokens: Some(4),
        reply_text: "ok".into(),
        cost_usd: Some(0.0005),
        duration_seconds: Some(1.4),
    };
    let (is_err, line) = format_nudge_log(
        ProviderId::Claude,
        Some(NudgeReason::RenewToken),
        false,
        &ok_claude,
    );
    assert!(!is_err);
    assert!(line.contains("nudge claude (auto, renew_token) succeeded"));
    assert!(line.contains("in=612"));
    assert!(line.contains("out=4"));
    assert!(line.contains("cost=$0.0005"));
    assert!(line.contains("duration=1.4s"));

    let ok_codex = CliReply {
        succeeded: true,
        detail: String::new(),
        input_tokens: Some(1800),
        output_tokens: Some(12),
        reply_text: "ok".into(),
        cost_usd: None,
        duration_seconds: Some(2.0),
    };
    let (is_err, line) = format_nudge_log(ProviderId::Codex, None, true, &ok_codex);
    assert!(!is_err);
    assert!(line.contains("nudge codex (manual, run_now) succeeded"));
    assert!(line.contains("in=1800 out=12"));
    assert!(!line.contains("cost="));

    let failed = CliReply {
        succeeded: false,
        detail: "Codex CLI timed out".into(),
        input_tokens: None,
        output_tokens: None,
        reply_text: String::new(),
        cost_usd: None,
        duration_seconds: Some(120.0),
    };
    let (is_err, line) = format_nudge_log(
        ProviderId::Codex,
        Some(NudgeReason::RenewToken),
        false,
        &failed,
    );
    assert!(is_err);
    assert!(line.contains("nudge codex (auto, renew_token) failed: Codex CLI timed out"));
    assert!(line.contains("duration=120.0s"));
}

#[test]
fn log_filter_without_a_valid_directive_logs_info_and_above() {
    use claudemonitor_app::logging::log_filter;
    use tracing::Level;

    for directives in [None, Some("app=not-a-level")] {
        let filter = log_filter(directives);
        assert!(filter.would_enable("claudemonitor_app", &Level::INFO));
        assert!(!filter.would_enable("claudemonitor_app", &Level::DEBUG));
    }
}

#[test]
fn log_filter_reads_rust_log_directives() {
    use claudemonitor_app::logging::log_filter;
    use tracing::Level;

    let filter = log_filter(Some("warn,claudemonitor_app=debug"));
    assert!(filter.would_enable("claudemonitor_app::live", &Level::DEBUG));
    assert!(filter.would_enable("winit", &Level::WARN));
    assert!(!filter.would_enable("winit", &Level::INFO));
}
