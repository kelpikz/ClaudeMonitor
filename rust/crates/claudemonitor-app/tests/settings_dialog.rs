//! The settings window without a desktop: a real Slint window drawn by nobody.
//!
//! Each test has a Slint platform of its own, because Slint keeps one per thread.

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use chrono::{TimeZone, Utc};
use claudemonitor_app::inbox::{Inbox, InboxReceiver, noop_waker};
use claudemonitor_app::settings_dialog::{SettingsDialog, SettingsDialogDeps};
use claudemonitor_core::config::Config;
use claudemonitor_core::models::{
    AllowanceFilter, AllowanceKind, AllowancePeriod, CliReply, EffortLevel, ProviderId,
};
use claudemonitor_core::state::{AppState, Msg, reduce};
use claudemonitor_sources::ProviderRegistry;
use claudemonitor_win::error::WinError;
use claudemonitor_win::platform::{AutostartManager, AutostartStore};
use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Platform, WindowAdapter, update_timers_and_animations};
use slint::{ComponentHandle, PlatformError};

/// Slint platform whose windows exist only in memory.
struct HeadlessPlatform;

impl Platform for HeadlessPlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer))
    }
}

/// Sign-in entry that is absent and that accepts or refuses every write.
struct FakeAutostart {
    accepts_writes: bool,
}

impl AutostartStore for FakeAutostart {
    fn read(&self) -> Result<Option<String>, WinError> {
        Ok(None)
    }

    fn write(&self, _command: &str) -> Result<(), WinError> {
        if self.accepts_writes {
            Ok(())
        } else {
            Err(WinError::Message("access denied".to_string()))
        }
    }

    fn delete(&self) -> Result<(), WinError> {
        Ok(())
    }
}

/// The dialog, the application state behind it, and the messages it sent.
struct Harness {
    dialog: SettingsDialog,
    state: AppState,
    receiver: InboxReceiver,
}

impl Harness {
    /// Open the dialog on the General tab.
    fn open(accepts_autostart: bool, codex_config: &Path) -> Self {
        slint::platform::set_platform(Box::new(HeadlessPlatform)).expect("one platform per test");
        let (inbox, receiver) = Inbox::channel(noop_waker());
        let state = AppState::new(Config::default());
        let deps = SettingsDialogDeps {
            inbox,
            registry: Arc::new(ProviderRegistry::new()),
            autostart: AutostartManager::with_store(Box::new(FakeAutostart {
                accepts_writes: accepts_autostart,
            })),
            executable_path: PathBuf::from(r"C:\app\claudemonitor.exe"),
            codex_config: codex_config.to_path_buf(),
        };
        let dialog = SettingsDialog::new(Rc::new(deps), &state.config).expect("settings window");
        dialog.open(&state, None, None);
        update_timers_and_animations();
        Self {
            dialog,
            state,
            receiver,
        }
    }

    /// Open the dialog with a working sign-in entry and no Codex config.
    fn open_default() -> Self {
        Self::open(true, Path::new("no-such-config.toml"))
    }

    /// Take every message the dialog has sent.
    fn sent(&self) -> Vec<Msg> {
        std::iter::from_fn(|| self.receiver.try_recv().ok()).collect()
    }

    /// Reduce one message and show the result, as the runtime does.
    fn dispatch(&mut self, msg: Msg) {
        let now = Utc.with_ymd_and_hms(2026, 12, 27, 15, 0, 0).unwrap();
        reduce(&mut self.state, msg, now, (12, 0));
        self.dialog.on_state_changed(&self.state, None);
    }

    /// Dispatch everything the dialog has sent.
    fn dispatch_sent(&mut self) {
        for msg in self.sent() {
            self.dispatch(msg);
        }
    }
}

#[test]
fn a_tab_with_saved_data_asks_for_it_when_the_user_opens_it() {
    let h = Harness::open_default();
    h.sent();
    for (tab, expected) in [
        (4, vec![Msg::TabOpened]),
        (5, vec![Msg::TabOpened]),
        (2, vec![]),
        (3, vec![]),
        (1, vec![Msg::TabOpened]),
        (0, vec![]),
    ] {
        h.dialog.window().set_active_tab(tab);
        update_timers_and_animations();
        assert_eq!(h.sent(), expected, "tab {tab}");
    }
}

#[test]
fn only_an_open_window_on_the_usage_tab_counts_as_a_visible_usage_tab() {
    let h = Harness::open_default();
    assert!(!h.dialog.is_usage_tab_visible());
    h.dialog.window().set_active_tab(4);
    assert!(h.dialog.is_usage_tab_visible());
    h.dialog.close();
    assert!(!h.dialog.is_usage_tab_visible());
    assert_eq!(h.dialog.dpi(), None);
}

#[test]
fn choosing_a_provider_shows_its_last_run_and_busy_state() {
    let mut h = Harness::open_default();
    h.dispatch(Msg::ManualRunRequested {
        provider: ProviderId::Codex,
        model: String::new(),
        effort: EffortLevel::Default,
        mcp_servers: Vec::new(),
    });
    assert!(!h.dialog.window().get_manual_run_busy(), "Claude is shown");
    assert_eq!(h.dialog.window().get_manual_run_text(), "");

    h.dialog.window().invoke_provider_selected(1);
    h.dispatch_sent();
    assert!(h.dialog.window().get_manual_run_busy());

    h.dispatch(Msg::NudgeFinished {
        provider: ProviderId::Codex,
        manual: true,
        reply: CliReply {
            succeeded: true,
            detail: String::new(),
            input_tokens: None,
            output_tokens: None,
            reply_text: "hi from codex".to_string(),
            cost_usd: None,
            duration_seconds: None,
        },
        finished_at: Utc.with_ymd_and_hms(2026, 12, 27, 15, 0, 0).unwrap(),
    });
    assert!(!h.dialog.window().get_manual_run_busy());
    assert!(
        h.dialog
            .window()
            .get_manual_run_text()
            .contains("hi from codex")
    );

    h.dialog.window().invoke_provider_selected(0);
    h.dispatch_sent();
    assert_eq!(h.dialog.window().get_manual_run_text(), "");
}

#[test]
fn gemini_is_the_third_choice_and_starts_switched_off() {
    let h = Harness::open_default();
    let window = h.dialog.window();
    assert_eq!(window.get_provider_default_effort_text(), "Default (low)");
    window.invoke_provider_selected(2);
    update_timers_and_animations();
    assert_eq!(window.get_selected_provider_index(), 2);
    assert_eq!(
        window.get_provider_default_effort_text(),
        "Default (model's own)"
    );
    assert!(!window.get_provider_enabled());
    assert!(!window.get_provider_wake_session());
    assert_eq!(window.get_provider_effort_index(), 0);

    h.sent();
    window.set_provider_enabled(true);
    window.invoke_form_edited();
    window.invoke_run_now();
    let sent = h.sent();
    assert!(
        matches!(
            sent.as_slice(),
            [Msg::ManualRunRequested { provider: ProviderId::Gemini, mcp_servers, .. }]
                if mcp_servers.is_empty()
        ),
        "{sent:?}"
    );
}

#[test]
fn copy_and_run_send_the_mcp_servers_of_codex_only() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config.toml");
    std::fs::write(&config, "[mcp_servers.docs]\ncommand = \"docs\"\n").unwrap();
    let h = Harness::open(true, &config);

    let servers_sent = || -> Vec<Vec<String>> {
        h.dialog.window().invoke_copy_command();
        h.dialog.window().invoke_run_now();
        h.sent()
            .into_iter()
            .filter_map(|msg| match msg {
                Msg::CopyCommandRequested { mcp_servers, .. }
                | Msg::ManualRunRequested { mcp_servers, .. } => Some(mcp_servers),
                _ => None,
            })
            .collect()
    };
    assert_eq!(servers_sent(), vec![Vec::<String>::new(); 2]);
    h.dialog.window().invoke_provider_selected(1);
    assert_eq!(servers_sent(), vec![vec!["docs".to_string()]; 2]);
}

#[test]
fn apply_on_another_tab_keeps_a_taskbar_switch_made_from_the_tray() {
    let mut h = Harness::open_default();
    h.sent();
    h.dispatch(Msg::ToggleTaskbar);
    assert!(!h.dialog.window().get_taskbar_enabled());
    assert!(!h.dialog.window().get_dirty());

    h.dialog.window().set_poll_interval_seconds(120);
    h.dialog.window().invoke_form_edited();
    h.dialog.window().invoke_apply_clicked();

    let sent = h.sent();
    let [Msg::SettingsApplied(config)] = sent.as_slice() else {
        panic!("expected one SettingsApplied, got {sent:?}");
    };
    assert_eq!(config.polling.interval_seconds, 120);
    assert!(!config.taskbar.enabled, "the tray's choice stays");
}

#[test]
fn the_dialog_can_switch_the_taskbar_label_back_on_after_the_tray_hid_it() {
    let mut h = Harness::open_default();
    h.sent();
    h.dispatch(Msg::ToggleTaskbar);
    h.dialog.window().set_taskbar_enabled(true);
    h.dialog.window().invoke_form_edited();
    h.dialog.window().invoke_apply_clicked();
    h.dispatch_sent();
    assert!(h.state.config.taskbar.enabled);
    assert!(h.dialog.window().get_taskbar_enabled());
    assert!(!h.dialog.window().get_dirty());
}

#[test]
fn a_refused_autostart_change_is_shown_and_can_be_tried_again() {
    let mut h = Harness::open(false, Path::new("no-such-config.toml"));
    h.sent();
    h.dialog.window().set_start_with_windows(true);
    h.dialog.window().set_poll_interval_seconds(120);
    h.dialog.window().invoke_form_edited();
    h.dialog.window().invoke_ok_clicked();

    assert!(
        h.dialog.is_visible(),
        "OK leaves the window open with the error"
    );
    let error = h.dialog.window().get_validation_error();
    assert!(error.contains("access denied"), "{error}");
    assert!(h.dialog.window().get_dirty(), "Apply can try it again");
    h.dispatch_sent();
    assert_eq!(
        h.state.config.polling.interval_seconds, 120,
        "the rest is applied"
    );
}

#[test]
fn ok_applies_and_closes_when_everything_is_saved() {
    let mut h = Harness::open_default();
    h.sent();
    h.dialog.window().set_start_with_windows(true);
    h.dialog.window().set_amber_below(60);
    h.dialog.window().invoke_ok_clicked();
    assert!(!h.dialog.is_visible());
    h.dispatch_sent();
    assert_eq!(h.state.config.thresholds.amber_below, 60.0);
}

#[test]
fn a_validation_error_does_not_survive_closing_and_opening_again() {
    let h = Harness::open_default();
    let show_error = || {
        h.dialog.window().set_quiet_hours_start("25:00".into());
        h.dialog.window().invoke_apply_clicked();
        assert_ne!(h.dialog.window().get_validation_error(), "");
    };

    show_error();
    h.dialog.window().invoke_cancel_clicked();
    assert_eq!(h.dialog.window().get_validation_error(), "");
    assert!(!h.dialog.is_visible());

    h.dialog.open(&h.state, None, None);
    assert_eq!(h.dialog.window().get_quiet_hours_start(), "22:00");
    show_error();
    h.dialog.open(&h.state, None, None);
    assert_eq!(h.dialog.window().get_validation_error(), "");
}

#[test]
fn the_usage_filter_follows_the_choice_and_not_the_older_report() {
    let mut h = Harness::open_default();
    h.dispatch(Msg::AllowanceFilterChanged(AllowanceFilter {
        window: AllowanceKind::FiveHour,
        period: AllowancePeriod::Hours24,
    }));
    assert!(
        h.state.allowance_report.is_none(),
        "the new report is not here yet"
    );
    assert_eq!(h.dialog.window().get_usage_window_index(), 0);
    assert_eq!(h.dialog.window().get_usage_period_index(), 0);
}

#[test]
fn the_usage_chart_is_drawn_for_the_space_it_has() {
    let h = Harness::open_default();
    h.dialog.window().set_active_tab(4);
    h.dialog
        .window()
        .window()
        .set_size(slint::PhysicalSize::new(820, 620));
    update_timers_and_animations();
    let (width, height) = h.dialog.chart_pixel_size().expect("chart size");
    assert!((700..820).contains(&width), "width {width}");
    assert!((220..620).contains(&height), "height {height}");
    h.sent();

    h.dialog
        .window()
        .window()
        .set_size(slint::PhysicalSize::new(1020, 720));
    update_timers_and_animations();
    assert_eq!(
        h.dialog.chart_pixel_size(),
        Some((width + 200, height + 100))
    );
    assert!(
        h.sent().contains(&Msg::StaleCheck),
        "it must be drawn again"
    );

    h.dialog.window().set_active_tab(0);
    update_timers_and_animations();
    h.sent();
    h.dialog
        .window()
        .window()
        .set_size(slint::PhysicalSize::new(820, 620));
    update_timers_and_animations();
    assert!(h.sent().is_empty(), "a hidden chart must not be drawn");
    assert_eq!(h.dialog.chart_pixel_size(), Some((width, height)));
}

#[test]
fn settings_window_carries_the_application_icon() {
    let h = Harness::open_default();
    let size = h.dialog.window().get_app_icon().size();
    assert_eq!(size.width, 64);
    assert_eq!(size.height, 64);
}
