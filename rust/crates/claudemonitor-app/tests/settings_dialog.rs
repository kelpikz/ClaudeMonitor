//! The settings window without a desktop: a real Slint window drawn by nobody.
//!
//! Each test has a Slint platform of its own, because Slint keeps one per thread.

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use chrono::{Duration, TimeZone, Utc};
use claudemonitor_app::inbox::{Inbox, InboxReceiver, noop_waker};
use claudemonitor_app::settings_dialog::{SettingsDialog, SettingsDialogDeps};
use claudemonitor_app::{CardDesignItem, EditorCursor, EditorKey, EditorLook, EditorPart};
use claudemonitor_core::config::{Config, TaskbarConfig};
use claudemonitor_core::models::{
    AllowanceFilter, AllowanceKind, AllowancePeriod, CardDesign, CliReply, EffortLevel, ProviderId,
    Reading, TaskbarItem, UsageWindow,
};
use claudemonitor_core::state::{AppState, Msg, reduce};
use claudemonitor_core::time::{ObservedAt, ResetsAt};
use claudemonitor_sources::ProviderRegistry;
use claudemonitor_win::error::WinError;
use claudemonitor_win::platform::{AutostartManager, AutostartStore};
use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Key, Platform, WindowAdapter, WindowEvent, update_timers_and_animations};
use slint::{ComponentHandle, Model, PlatformError};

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

/// Places of two tabs in the window.
const CARD_TAB: i32 = 4;
const USAGE_TAB: i32 = 5;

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
        (5, vec![Msg::TabOpened]),
        (6, vec![Msg::TabOpened]),
        (CARD_TAB, vec![Msg::StaleCheck]),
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
    h.dialog.window().set_active_tab(USAGE_TAB);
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

/// Return the parts of the label editor whose key starts with `prefix`, from top to bottom and
/// from left to right.
fn editor_parts(h: &Harness, prefix: &str) -> Vec<EditorPart> {
    let parts = h.dialog.window().get_label_parts();
    let mut parts: Vec<EditorPart> = parts
        .iter()
        .filter(|part| part.key.starts_with(prefix))
        .collect();
    parts.sort_by(|a, b| (a.y, a.x).partial_cmp(&(b.y, b.x)).unwrap());
    parts
}

/// Return the part with this key.
fn part(h: &Harness, key: &str) -> EditorPart {
    let part = editor_parts(h, key)
        .into_iter()
        .find(|part| part.key == key);
    part.unwrap_or_else(|| panic!("{key} is not shown"))
}

/// Return the point where the user holds a part: its handle.
fn handle(h: &Harness, key: &str) -> (f32, f32) {
    let part = part(h, key);
    (part.x + 9.0, part.y + part.height / 2.0)
}

/// Return a point near the start of a part, for a drop before it.
fn before(h: &Harness, key: &str) -> (f32, f32) {
    let part = part(h, key);
    (part.x + 2.0, part.y + 2.0)
}

/// Return a point near the end of a part, for a drop after it.
fn after(h: &Harness, key: &str) -> (f32, f32) {
    let part = part(h, key);
    (part.x + part.width - 2.0, part.y + part.height - 2.0)
}

/// Return a point in the Hidden lane that has no part.
fn hidden_lane(h: &Harness) -> (f32, f32) {
    (40.0, h.dialog.window().get_label_view().height - 4.0)
}

/// Press at `from` and move to `to` in steps.
fn hold(h: &Harness, from: (f32, f32), to: (f32, f32)) {
    let window = h.dialog.window();
    window.invoke_label_pointer_pressed(from.0, from.1);
    for step in 1..=4 {
        let along = |a: f32, b: f32| a + (b - a) * step as f32 / 4.0;
        window.invoke_label_pointer_moved(along(from.0, to.0), along(from.1, to.1));
    }
}

/// Drag the part with this key to a point.
fn drag(h: &Harness, key: &str, to: (f32, f32)) {
    hold(h, handle(h, key), to);
    h.dialog.window().invoke_label_pointer_released(to.0, to.1);
}

/// Return the text of one provider in the preview.
fn label_text(h: &Harness, provider: &str) -> String {
    let values = editor_parts(h, &format!("label/{provider}/"));
    let texts: Vec<&str> = values.iter().map(|part| part.text.as_str()).collect();
    texts.join(" ")
}

/// Return the names of the providers in the lanes, from top to bottom.
fn lane_names(h: &Harness) -> Vec<String> {
    let lanes = editor_parts(h, "lane/").into_iter();
    lanes
        .filter(|part| part.look == EditorLook::Lane)
        .map(|part| part.name.into())
        .collect()
}

/// Return the keys of the parts for which `is_wanted` is true.
fn keys_with(h: &Harness, is_wanted: impl Fn(&EditorPart) -> bool) -> Vec<String> {
    let parts = editor_parts(h, "").into_iter().filter(is_wanted);
    parts.map(|part| part.key.into()).collect()
}

/// Return an open dialog that tracks all providers, on the Taskbar tab.
fn open_taskbar_tab() -> Harness {
    let mut h = Harness::open_default();
    h.state.config.codex.enabled = true;
    h.state.config.gemini.enabled = true;
    h.dialog.close();
    h.dialog.open(&h.state, Some(3), None);
    for provider in ProviderId::ALL {
        h.dispatch(Msg::Fetched(reading(provider)));
    }
    h.sent();
    h
}

/// A reading from now with 94% left for 4 hours, and 64% left for 3 days.
fn reading(provider: ProviderId) -> Reading {
    let window = |used, hours| {
        // Some seconds more, so that the text stays the same while the test runs.
        let resets_at = Utc::now() + Duration::hours(hours) + Duration::seconds(40);
        Some(UsageWindow {
            utilization_pct: used,
            resets_at: Some(ResetsAt(resets_at)),
        })
    };
    Reading {
        provider,
        observed_at: ObservedAt(Utc::now()),
        five_hour: window(6.0, 4),
        seven_day: window(36.0, 72),
        error: None,
        status_code: None,
        retry_after_seconds: None,
    }
}

#[test]
fn the_taskbar_layout_goes_from_the_editor_to_the_label() {
    let mut h = open_taskbar_tab();
    assert_eq!(lane_names(&h), ["Claude", "Codex", "Gemini"]);
    assert!(!h.dialog.window().get_dirty());

    // One move in the preview, and one in the lanes.
    drag(&h, "label/claude", after(&h, "label/gemini"));
    assert_eq!(lane_names(&h), ["Codex", "Gemini", "Claude"]);
    assert!(h.dialog.window().get_dirty(), "a move can be applied");
    drag(&h, "lane/gemini", before(&h, "lane/codex"));
    assert_eq!(lane_names(&h), ["Gemini", "Codex", "Claude"]);

    // The values of one provider change, and those of the others stay.
    let first = before(&h, "lane/claude/five_hour_left");
    drag(&h, "hidden/claude/week_left", first);
    drag(&h, "lane/claude/five_hour_left", hidden_lane(&h));
    drag(&h, "hidden/codex/week_reset", after(&h, "label/codex"));
    drag(&h, "label/codex/five_hour_left", hidden_lane(&h));

    h.dialog.window().invoke_apply_clicked();
    assert!(!h.dialog.window().get_dirty());
    h.dispatch_sent();

    let taskbar = &h.state.config.taskbar;
    use TaskbarItem::{FiveHourLeft, FiveHourReset, WeekLeft, WeekReset};
    assert_eq!(taskbar.items(ProviderId::Claude), [WeekLeft, FiveHourReset]);
    assert_eq!(taskbar.items(ProviderId::Codex), [FiveHourReset, WeekReset]);
    assert_eq!(
        taskbar.items(ProviderId::Gemini),
        [FiveHourLeft, FiveHourReset]
    );
    let label = h.state.taskbar_label_view(Utc::now(), (12, 0));
    let providers: Vec<ProviderId> = label.segments.iter().map(|row| row.provider).collect();
    use ProviderId::{Claude, Codex, Gemini};
    assert_eq!(providers, [Gemini, Codex, Claude]);
    for segment in &label.segments {
        let in_editor = label_text(&h, segment.provider.key());
        let in_label = segment.text.replace(" · ", " ");
        assert_eq!(in_editor, in_label, "the preview shows the real values");
    }
}

#[test]
fn a_provider_can_be_hidden_and_shown_again() {
    let h = open_taskbar_tab();
    assert_eq!(part(&h, "lane/codex").text, "");
    drag(&h, "lane/codex", hidden_lane(&h));
    assert_eq!(label_text(&h, "codex"), "");
    assert_eq!(editor_parts(&h, "hidden/codex/").len(), 4);
    assert_eq!(lane_names(&h), ["Claude", "Codex", "Gemini"], "its place");
    assert!(part(&h, "lane/codex").text.starts_with("Not in the label"));

    drag(&h, "hidden/codex/week_left", after(&h, "lane/codex"));
    assert_eq!(label_text(&h, "codex"), "week 64%");
    assert_eq!(part(&h, "lane/codex").text, "");

    for provider in ["claude", "codex", "gemini"] {
        assert!(!h.dialog.window().get_label_view().is_label_empty);
        drag(&h, &format!("label/{provider}"), hidden_lane(&h));
    }
    assert!(h.dialog.window().get_label_view().is_label_empty);
}

#[test]
fn the_editor_shows_the_real_values_and_follows_new_ones() {
    let mut h = Harness::open_default();
    assert_eq!(label_text(&h, "claude"), "– –", "no reading yet");
    assert_eq!(part(&h, "lane/claude/five_hour_left").text, "–");

    h.dispatch(Msg::Fetched(reading(ProviderId::Claude)));
    let left = part(&h, "lane/claude/five_hour_left");
    assert_eq!((left.text.as_str(), left.name.as_str()), ("94%", "5h left"));
    assert!(label_text(&h, "claude").starts_with("94% ("));

    // The preview changes at once, before Apply, and a new reading keeps the edits.
    drag(&h, "hidden/claude/week_left", after(&h, "lane/claude"));
    drag(&h, "lane/claude/five_hour_reset", hidden_lane(&h));
    assert_eq!(label_text(&h, "claude"), "94% week 64%");
    h.dispatch(Msg::Fetched(reading(ProviderId::Claude)));
    assert_eq!(label_text(&h, "claude"), "94% week 64%");
    assert!(h.dialog.window().get_dirty());
}

#[test]
fn a_drag_shows_a_line_and_a_new_reading_does_not_stop_it() {
    let mut h = open_taskbar_tab();
    let to = after(&h, "lane/gemini");
    hold(&h, handle(&h, "lane/claude"), to);
    let view = h.dialog.window().get_label_view();
    assert!(view.mark_width > view.mark_height, "a line below the lane");
    assert!(view.mark_height > 0.0);
    assert_eq!(view.cursor, EditorCursor::Holding);
    assert!(h.dialog.window().get_label_held().row_count() > 1);
    let held = h.dialog.window().get_label_held().row_data(0).unwrap();
    let is_line_visible = held.width < view.mark_width - 40.0;
    assert!(is_line_visible, "the held lane does not cover the line");
    let names = ["Claude", "Codex", "Gemini"];
    assert_eq!(lane_names(&h), names, "nothing moves during a drag");
    assert!(part(&h, "lane/claude").is_held);
    assert!(!h.dialog.window().get_dirty(), "not dropped yet");

    h.dispatch(Msg::Fetched(reading(ProviderId::Claude)));
    assert_eq!(h.dialog.window().get_label_view().mark_y, view.mark_y);
    h.dialog.window().invoke_label_pointer_released(to.0, to.1);
    assert_eq!(h.dialog.window().get_label_held().row_count(), 0);
    assert_eq!(h.dialog.window().get_label_view().mark_width, 0.0);
    assert!(h.dialog.window().get_dirty());
    assert_eq!(lane_names(&h), ["Codex", "Gemini", "Claude"]);
}

#[test]
fn a_held_value_shows_the_lanes_that_take_it() {
    let h = open_taskbar_tab();
    let other_lane = after(&h, "lane/codex");
    hold(&h, handle(&h, "lane/claude/five_hour_left"), other_lane);
    assert!(part(&h, "lane/codex").is_refusing);
    assert!(part(&h, "lane/gemini").is_refusing);
    assert!(!part(&h, "lane/claude").is_refusing);
    assert!(!part(&h, "lane/claude").is_target);
    assert_eq!(h.dialog.window().get_label_view().mark_width, 0.0);

    let own_lane = after(&h, "lane/claude");
    let window = h.dialog.window();
    window.invoke_label_pointer_moved(own_lane.0, own_lane.1);
    assert!(part(&h, "lane/claude").is_target);
    let hidden = hidden_lane(&h);
    window.invoke_label_pointer_moved(hidden.0, hidden.1);
    assert!(window.get_label_view().is_hiding);
    assert!(!part(&h, "lane/claude").is_target);

    window.invoke_label_pointer_released(other_lane.0, other_lane.1);
    assert!(!window.get_dirty(), "the other lane refused the value");
}

#[test]
fn a_part_and_its_twin_are_marked_when_the_user_points_at_one() {
    let h = open_taskbar_tab();
    let at = handle(&h, "label/claude/five_hour_left");
    h.dialog.window().invoke_label_pointer_moved(at.0, at.1);
    let twins = ["label/claude/five_hour_left", "lane/claude/five_hour_left"];
    assert_eq!(keys_with(&h, |part| part.is_pointed), twins);
    let cursor = || h.dialog.window().get_label_view().cursor;
    assert_eq!(cursor(), EditorCursor::CanHold);

    h.dialog.window().invoke_label_pointer_moved(1.0, 1.0);
    assert!(keys_with(&h, |part| part.is_pointed).is_empty());
    assert_eq!(cursor(), EditorCursor::Normal);
}

#[test]
fn a_cancelled_drag_and_a_click_change_nothing() {
    let h = open_taskbar_tab();
    let window = h.dialog.window();
    let to = after(&h, "lane/gemini");
    hold(&h, handle(&h, "lane/claude"), to);
    window.invoke_label_pointer_cancelled();
    window.invoke_label_pointer_released(to.0, to.1);

    hold(&h, handle(&h, "lane/claude"), to);
    assert!(window.invoke_label_key_used(EditorKey::Cancel), "Escape");
    assert_eq!(window.get_label_held().row_count(), 0);
    window.invoke_label_pointer_released(to.0, to.1);
    assert!(!window.invoke_label_key_used(EditorKey::Cancel));

    for key in ["lane/claude", "lane/claude/five_hour_left", "label/codex"] {
        drag(&h, key, handle(&h, key));
    }
    hold(&h, (1.0, 1.0), to);
    window.invoke_label_pointer_released(to.0, to.1);
    drag(&h, "label/claude", (300.0, 5000.0));
    assert_eq!(lane_names(&h), ["Claude", "Codex", "Gemini"]);
    assert!(!window.get_dirty());
}

#[test]
fn the_keyboard_moves_hides_and_shows_parts() {
    let h = open_taskbar_tab();
    let press = |key| h.dialog.window().invoke_label_key_used(key);
    let selected = || keys_with(&h, |part| part.is_selected);
    assert!(!press(EditorKey::Down), "nothing is selected");

    assert!(press(EditorKey::Next));
    assert_eq!(selected(), ["lane/claude"]);
    assert!(press(EditorKey::Down));
    assert_eq!(lane_names(&h), ["Codex", "Claude", "Gemini"]);
    assert!(press(EditorKey::Up));
    assert!(
        press(EditorKey::Up),
        "the first lane stays, without a scroll"
    );
    assert_eq!(lane_names(&h), ["Claude", "Codex", "Gemini"]);
    assert!(!h.dialog.window().get_dirty());

    assert!(press(EditorKey::Next));
    assert!(press(EditorKey::Right));
    assert!(label_text(&h, "claude").ends_with(" 94%"));
    assert_eq!(selected(), ["lane/claude/five_hour_left"]);
    assert!(press(EditorKey::Down));
    assert_eq!(selected(), ["hidden/claude/five_hour_left"]);
    assert!(press(EditorKey::Up));
    assert_eq!(selected(), ["lane/claude/five_hour_left"]);

    // Shift+Tab goes back, and then out of the editor.
    assert!(press(EditorKey::Previous));
    assert!(press(EditorKey::Previous));
    assert_eq!(selected(), ["lane/claude"]);
    assert!(!press(EditorKey::Previous));
    assert!(selected().is_empty());

    // A click selects the part in the lanes.
    drag(&h, "label/codex", handle(&h, "label/codex"));
    assert_eq!(selected(), ["lane/codex"]);
}

#[test]
fn reset_brings_back_the_first_layout_but_keeps_the_switch() {
    let mut h = open_taskbar_tab();
    let window = h.dialog.window();
    window.set_taskbar_enabled(false);
    window.invoke_form_edited();
    drag(&h, "lane/claude", after(&h, "lane/gemini"));
    drag(&h, "lane/codex", hidden_lane(&h));
    window.invoke_label_reset_clicked();
    assert_eq!(lane_names(&h), ["Claude", "Codex", "Gemini"]);
    assert!(label_text(&h, "codex").starts_with("94% ("));

    window.invoke_apply_clicked();
    h.dispatch_sent();
    let expected = TaskbarConfig {
        enabled: false,
        ..TaskbarConfig::default()
    };
    assert_eq!(h.state.config.taskbar, expected);
}

#[test]
fn a_provider_that_the_user_starts_to_track_is_in_the_editor_at_once() {
    let h = Harness::open_default();
    assert_eq!(lane_names(&h), ["Claude"]);
    let window = h.dialog.window();
    window.invoke_provider_selected(2);
    window.set_provider_enabled(true);
    window.invoke_form_edited();
    assert_eq!(lane_names(&h), ["Claude", "Gemini"]);
    drag(&h, "lane/gemini", before(&h, "lane/claude"));
    assert_eq!(lane_names(&h), ["Gemini", "Claude"]);
}

#[test]
fn cancel_and_moving_back_leave_no_taskbar_change() {
    let h = open_taskbar_tab();
    let swap = |h: &Harness| {
        let chips = editor_parts(h, "lane/claude/");
        drag(h, &chips[0].key, after(h, &chips[1].key));
    };
    swap(&h);
    assert!(h.dialog.window().get_dirty());
    swap(&h);
    assert!(!h.dialog.window().get_dirty());

    swap(&h);
    h.dialog.window().invoke_cancel_clicked();
    h.dialog.open(&h.state, None, None);
    assert!(label_text(&h, "claude").starts_with("94% ("));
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
    h.dialog.window().set_active_tab(USAGE_TAB);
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

/// Open the dialog on the Card tab with readings of Claude, as the application does.
fn open_card_tab() -> Harness {
    let mut h = Harness::open_default();
    let window = h.dialog.window();
    window.window().set_size(slint::PhysicalSize::new(820, 620));
    window.set_active_tab(CARD_TAB);
    update_timers_and_animations();
    h.dispatch(Msg::Fetched(reading(ProviderId::Claude)));
    h.dispatch_sent();
    h
}

/// Return the design with this place in the Card tab.
fn card_item(h: &Harness, index: usize) -> CardDesignItem {
    let designs = h.dialog.window().get_card_designs();
    designs.row_data(index).expect("a design")
}

/// Return the pixels of a picture.
fn picture_bytes(picture: &slint::Image) -> Vec<u8> {
    let buffer = picture.to_rgba8().expect("a picture with pixels");
    buffer.as_bytes().to_vec()
}

/// Choose a design, as a click on it does.
fn choose_design(h: &Harness, index: i32) {
    h.dialog.window().set_card_design_index(index);
    h.dialog.window().invoke_form_edited();
}

/// Return the design of the card that the application draws now.
fn drawn_design(h: &Harness) -> CardDesign {
    h.state.usage_card_view(Utc::now(), (12, 0)).design
}

#[test]
fn a_chosen_card_design_is_used_after_apply() {
    let mut h = open_card_tab();
    h.sent();
    let window_index = |h: &Harness| h.dialog.window().get_card_design_index();
    assert_eq!(window_index(&h), 1, "slim bars is the first choice");

    choose_design(&h, 2);
    assert!(h.dialog.window().get_dirty());
    assert_eq!(drawn_design(&h), CardDesign::SlimBars, "not applied yet");

    h.dialog.window().invoke_apply_clicked();
    h.dispatch_sent();
    assert!(!h.dialog.window().get_dirty());
    assert_eq!(h.state.config.card.design, CardDesign::Numbers);
    assert_eq!(drawn_design(&h), CardDesign::Numbers);

    h.dialog.close();
    h.dialog.open(&h.state, None, None);
    assert_eq!(window_index(&h), 2);
}

#[test]
fn cancel_drops_the_chosen_card_design() {
    let mut h = open_card_tab();
    h.sent();
    choose_design(&h, 0);
    h.dialog.window().invoke_cancel_clicked();
    h.dispatch_sent();
    assert_eq!(h.state.config.card.design, CardDesign::SlimBars);

    h.dialog.open(&h.state, None, None);
    assert_eq!(h.dialog.window().get_card_design_index(), 1);
    assert!(!h.dialog.window().get_dirty());
}

#[test]
fn the_card_tab_shows_a_picture_of_every_design() {
    let h = open_card_tab();
    assert_eq!(h.dialog.window().get_card_designs().row_count(), 3);
    for (index, design) in CardDesign::ALL.into_iter().enumerate() {
        let item = card_item(&h, index);
        assert_eq!(item.name, design.label());
        assert_eq!(item.description, design.description());
        let (full, small) = (item.picture.size(), item.thumbnail.size());
        assert_eq!(full.width, 344, "{design:?} is shown in its real size");
        let longest_side = small.width.max(small.height);
        assert!((60..100).contains(&longest_side), "{design:?}: {small:?}");
    }
    assert_ne!(
        picture_bytes(&card_item(&h, 0).picture),
        picture_bytes(&card_item(&h, 1).picture)
    );
}

#[test]
fn the_card_pictures_follow_the_readings_only_while_the_tab_is_open() {
    let mut h = open_card_tab();
    let picture = |h: &Harness| picture_bytes(&card_item(h, 1).picture);
    let first = picture(&h);

    let mut newer = reading(ProviderId::Claude);
    newer.five_hour.as_mut().unwrap().utilization_pct = 97.0;
    h.dispatch(Msg::Fetched(newer));
    let second = picture(&h);
    assert_ne!(first, second);

    h.dialog.window().set_active_tab(0);
    update_timers_and_animations();
    h.dispatch(Msg::Fetched(reading(ProviderId::Claude)));
    assert_eq!(picture(&h), second, "a hidden tab draws nothing");

    h.sent();
    h.dialog.window().set_active_tab(CARD_TAB);
    update_timers_and_animations();
    h.dispatch_sent();
    assert_ne!(picture(&h), second, "an opened tab is up to date");
}

#[test]
fn a_card_design_can_be_chosen_with_the_mouse_and_the_keys() {
    let h = open_card_tab();
    let window = h.dialog.window();
    let index = || window.get_card_design_index();

    // The third design is the last tile in the left column.
    let position = slint::LogicalPosition::new(180.0, 335.0);
    let button = slint::platform::PointerEventButton::Left;
    for event in [
        WindowEvent::PointerMoved { position },
        WindowEvent::PointerPressed { position, button },
        WindowEvent::PointerReleased { position, button },
    ] {
        window.window().dispatch_event(event);
    }
    assert_eq!(index(), 2);
    assert!(window.get_dirty());

    let press = |key: Key| {
        let text: slint::SharedString = key.into();
        window
            .window()
            .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
        window
            .window()
            .dispatch_event(WindowEvent::KeyReleased { text });
    };
    press(Key::DownArrow);
    assert_eq!(index(), 2, "the last design stays");
    press(Key::UpArrow);
    assert_eq!(index(), 1);
    assert!(!window.get_dirty(), "this is the design in use");
    press(Key::UpArrow);
    press(Key::UpArrow);
    assert_eq!(index(), 0, "the first design stays");
}
