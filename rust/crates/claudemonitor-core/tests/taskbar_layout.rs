//! The taskbar label that the user arranged: from `config.toml` and readings to the label text.

use chrono::{DateTime, Duration, TimeZone, Utc};
use claudemonitor_core::config::{Config, DEFAULT_TOML, TaskbarConfig};
use claudemonitor_core::models::{FetchError, ProviderId, Reading, TaskbarItem, UsageWindow};
use claudemonitor_core::state::{AppState, Msg, reduce};
use claudemonitor_core::time::{ObservedAt, ResetsAt};
use claudemonitor_core::view::{taskbar_item_text, taskbar_row_values};

use ProviderId::{Claude, Codex, Gemini};
use TaskbarItem::{FiveHourLeft, FiveHourReset, WeekLeft, WeekReset};

const NOON: (u8, u8) = (12, 0);

fn now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 31, 12, 0, 0).unwrap()
}

/// A window with this part used that resets after `minutes`.
fn window(used: f64, minutes: i64) -> Option<UsageWindow> {
    Some(UsageWindow {
        utilization_pct: used,
        resets_at: Some(ResetsAt(now() + Duration::minutes(minutes))),
    })
}

/// A reading with 94% left for 4h 31m, and 64% left for 3d 2h.
fn reading(provider: ProviderId) -> Reading {
    Reading {
        provider,
        observed_at: ObservedAt(now()),
        five_hour: window(6.0, 4 * 60 + 31),
        seven_day: window(36.0, 74 * 60),
        error: None,
        status_code: None,
        retry_after_seconds: None,
    }
}

/// Tracks all providers, with this text in the `[taskbar]` section.
fn config(taskbar: &str) -> Config {
    Config::from_toml_lenient(&format!(
        "[taskbar]\n{taskbar}\n[codex]\nenabled = true\n[gemini]\nenabled = true\n"
    ))
}

/// Return `(provider, text)` of every row, after the app got these readings.
fn label(config: Config, readings: Vec<Reading>) -> Vec<(ProviderId, String)> {
    let mut state = AppState::new(config);
    for reading in readings {
        reduce(&mut state, Msg::Fetched(reading), now(), NOON);
    }
    state
        .taskbar_label_view(now(), NOON)
        .segments
        .into_iter()
        .map(|segment| (segment.provider, segment.text))
        .collect()
}

/// Return the text of the Claude row for these items.
fn claude_text(items: &str, reading: Reading) -> String {
    let rows = label(config(&format!("claude_items = {items}")), vec![reading]);
    rows.into_iter().find(|row| row.0 == Claude).unwrap().1
}

#[test]
fn the_default_label_did_not_change() {
    let rows = label(config(""), ProviderId::ALL.map(reading).to_vec());
    let expected = ProviderId::ALL.map(|provider| (provider, "94% (4h 31m)".to_string()));
    assert_eq!(rows, expected);
}

#[test]
fn the_providers_have_the_chosen_order_and_hidden_ones_are_left_out() {
    let config = config("providers = [\"gemini\", \"codex\", \"claude\"]\ncodex_items = []");
    let rows = label(config, ProviderId::ALL.map(reading).to_vec());
    assert_eq!(
        rows.iter().map(|row| row.0).collect::<Vec<_>>(),
        [Gemini, Claude]
    );
}

#[test]
fn a_provider_that_is_not_tracked_is_never_in_the_label() {
    let config = Config::from_toml_lenient("[taskbar]\nproviders = [\"codex\", \"claude\"]\n");
    assert_eq!(AppState::new(config).taskbar_providers(), [Claude]);
}

#[test]
fn hiding_a_provider_keeps_it_in_the_tray_and_the_card() {
    let state = AppState::new(config("claude_items = []"));
    assert_eq!(state.usage_card_view(now(), NOON).providers.len(), 3);
    assert_eq!(state.tray_view(now(), NOON).status_lines.len(), 3);
    assert_eq!(state.taskbar_label_view(now(), NOON).segments.len(), 2);
}

#[test]
fn a_row_shows_the_chosen_values_in_the_chosen_order() {
    for (items, expected) in [
        (r#"["five_hour_left"]"#, "94%"),
        (r#"["five_hour_reset"]"#, "4h 31m"),
        (r#"["week_left"]"#, "week 64%"),
        (r#"["week_reset"]"#, "week 3d 2h"),
        (r#"["five_hour_left", "week_left"]"#, "94% · week 64%"),
        (r#"["week_left", "five_hour_left"]"#, "week 64% · 94%"),
        (r#"["five_hour_reset", "five_hour_left"]"#, "4h 31m · 94%"),
        (r#"["five_hour_left", "week_reset"]"#, "94% · week 3d 2h"),
        (
            r#"["week_left", "week_reset", "five_hour_left", "five_hour_reset"]"#,
            "week 64% (3d 2h) · 94% (4h 31m)",
        ),
        (
            r#"["five_hour_left", "week_left", "five_hour_reset", "week_reset"]"#,
            "94% · week 64% · 4h 31m · week 3d 2h",
        ),
    ] {
        assert_eq!(claude_text(items, reading(Claude)), expected, "{items}");
    }
}

#[test]
fn a_value_that_the_account_does_not_have_is_left_out() {
    let mut weekly_only = reading(Claude);
    weekly_only.five_hour = None;
    let all = r#"["five_hour_left", "five_hour_reset", "week_left", "week_reset"]"#;
    assert_eq!(claude_text(all, weekly_only.clone()), "week 64% (3d 2h)");

    // With nothing left to show, the row falls back to the limit that the account has.
    let five_hour = r#"["five_hour_left", "five_hour_reset"]"#;
    assert_eq!(claude_text(five_hour, weekly_only), "64% (3d 2h)");

    let mut no_week = reading(Claude);
    no_week.seven_day = None;
    assert_eq!(claude_text(r#"["week_left"]"#, no_week), "94% (4h 31m)");
}

#[test]
fn a_window_that_did_not_start_says_so() {
    let mut idle = reading(Claude);
    idle.five_hour = Some(UsageWindow {
        utilization_pct: 0.0,
        resets_at: None,
    });
    assert_eq!(
        claude_text(
            r#"["five_hour_left", "five_hour_reset", "week_left"]"#,
            idle
        ),
        "100% (not started) · week 64%"
    );
}

#[test]
fn an_old_reading_has_one_marker_after_its_first_value() {
    let old = |provider| {
        let mut old = reading(provider);
        old.observed_at = ObservedAt(now() - Duration::minutes(10));
        old
    };
    let text = |items| claude_text(items, old(Claude));
    assert_eq!(
        text(r#"["five_hour_left", "five_hour_reset"]"#),
        "94% * (4h 31m)"
    );
    assert_eq!(
        text(r#"["week_left", "five_hour_left"]"#),
        "week 64% * · 94%"
    );
}

#[test]
fn an_error_is_shown_whatever_the_user_chose() {
    let mut failed = reading(Claude);
    failed.five_hour = None;
    failed.seven_day = None;
    failed.error = Some(FetchError::NoData);
    assert_eq!(claude_text(r#"["week_reset"]"#, failed), "no data");
}

#[test]
fn the_seeded_file_has_the_default_layout() {
    let seeded = Config::from_toml_lenient(DEFAULT_TOML).taskbar;
    assert_eq!(seeded, TaskbarConfig::default());
    assert_eq!(seeded.providers, ProviderId::ALL);
    for provider in ProviderId::ALL {
        assert_eq!(seeded.items(provider), [FiveHourLeft, FiveHourReset]);
    }
    assert_eq!(
        Config::from_toml_lenient("[taskbar]\nenabled = true\n").taskbar,
        seeded
    );
}

#[test]
fn a_hand_written_layout_is_completed_and_cleaned() {
    let taskbar = config(
        "providers = [\"codex\", \"codex\", \"copilot\", 7]\ncodex_items = [\"week_left\", \"nonsense\", \"week_left\"]",
    )
    .taskbar;
    assert_eq!(taskbar.providers, [Codex, Claude, Gemini]);
    assert_eq!(taskbar.items(Codex), [WeekLeft]);
    assert_eq!(taskbar.items(Claude), [FiveHourLeft, FiveHourReset]);
}

#[test]
fn an_invalid_layout_keeps_the_rest_of_the_section() {
    let taskbar =
        config("enabled = false\nproviders = \"codex\"\nclaude_items = 3\ncodex_items = [\"x\"]")
            .taskbar;
    assert!(!taskbar.enabled);
    assert_eq!(taskbar.providers, ProviderId::ALL);
    assert_eq!(taskbar.items(Claude), [FiveHourLeft, FiveHourReset]);
    assert_eq!(taskbar.items(Codex), [FiveHourLeft, FiveHourReset]);
}

#[test]
fn every_provider_shows_its_own_values() {
    let config = config("claude_items = [\"week_left\"]\ncodex_items = [\"five_hour_reset\"]");
    let rows = label(config, ProviderId::ALL.map(reading).to_vec());
    let texts: Vec<&str> = rows.iter().map(|row| row.1.as_str()).collect();
    assert_eq!(texts, ["week 64%", "4h 31m", "94% (4h 31m)"]);
}

#[test]
fn a_provider_without_values_is_not_in_the_label() {
    let state = AppState::new(config("codex_items = []"));
    assert_eq!(state.taskbar_providers(), [Claude, Gemini]);
    assert_eq!(state.tray_view(now(), NOON).status_lines.len(), 3);
}

#[test]
fn a_changed_layout_goes_into_the_file_and_comes_back() {
    let mut taskbar = TaskbarConfig::default();
    taskbar.move_provider(Gemini, 0, &ProviderId::ALL);
    taskbar.hide_provider(Claude);
    taskbar.move_item(Codex, WeekLeft, Some(1));
    taskbar.move_item(Gemini, FiveHourLeft, None);
    let text = toml::to_string(&Config {
        taskbar: taskbar.clone(),
        ..Config::default()
    })
    .unwrap();
    assert_eq!(Config::from_toml_lenient(&text).taskbar, taskbar);
    assert_eq!(taskbar.visible_providers(), [Gemini, Codex]);
}

#[test]
fn every_item_has_its_own_key_and_label() {
    for item in TaskbarItem::ALL {
        assert_eq!(TaskbarItem::from_key(item.key()), Some(item));
        assert_eq!(serde_json::to_value(item).unwrap(), item.key());
        assert!(!item.label().is_empty());
    }
    assert_eq!(TaskbarItem::from_key("nonsense"), None);
}

#[test]
fn the_editor_gets_the_same_texts_as_the_label() {
    let mut claude = reading(Claude);
    let texts = TaskbarItem::ALL.map(|item| taskbar_item_text(&claude, item, now()).unwrap());
    assert_eq!(texts, ["94%", "4h 31m", "64%", "3d 2h"]);
    let row = |reading: &Reading, items: &[TaskbarItem]| -> Vec<(TaskbarItem, String)> {
        taskbar_row_values(reading, items, now())
    };
    let entry = |item, text: &str| (item, text.to_string());
    assert_eq!(
        row(&claude, &[WeekLeft, WeekReset, FiveHourLeft]),
        [
            entry(WeekLeft, "week 64%"),
            entry(WeekReset, "(3d 2h)"),
            entry(FiveHourLeft, "94%"),
        ]
    );

    claude.five_hour = None;
    assert_eq!(taskbar_item_text(&claude, FiveHourLeft, now()), None);
    assert_eq!(
        row(&claude, &[FiveHourLeft]),
        [entry(WeekLeft, "64%"), entry(WeekReset, "(3d 2h)")],
        "the limit that the account has"
    );
    claude.seven_day = None;
    assert_eq!(row(&claude, &[FiveHourLeft]), []);
}

/// Move a provider in the default layout and return the new order.
fn moved(provider: ProviderId, place: usize, listed: &[ProviderId]) -> Vec<ProviderId> {
    let mut taskbar = TaskbarConfig::default();
    taskbar.move_provider(provider, place, listed);
    taskbar.providers
}

#[test]
fn a_provider_moves_to_its_place_among_the_others() {
    for (provider, place, expected) in [
        (Claude, 2, [Codex, Gemini, Claude]),
        (Gemini, 0, [Gemini, Claude, Codex]),
        (Codex, 1, [Claude, Codex, Gemini]),
        (Claude, 9, [Codex, Gemini, Claude]),
    ] {
        let after = moved(provider, place, &ProviderId::ALL);
        assert_eq!(after, expected, "{provider:?} {place}");
    }
}

#[test]
fn a_provider_that_the_editor_does_not_list_does_not_count() {
    assert_eq!(moved(Gemini, 0, &[Codex, Gemini]), [Claude, Gemini, Codex]);
    assert_eq!(moved(Gemini, 0, &[Gemini]), ProviderId::ALL, "the only one");
}

#[test]
fn a_hidden_provider_has_no_values_and_keeps_its_place() {
    let mut taskbar = TaskbarConfig::default();
    taskbar.hide_provider(Codex);
    assert_eq!(taskbar.items(Codex), []);
    assert_eq!(taskbar.visible_providers(), [Claude, Gemini]);
    taskbar.move_item(Codex, WeekLeft, Some(0));
    assert_eq!(taskbar.visible_providers(), ProviderId::ALL);
}

#[test]
fn a_value_moves_in_its_own_provider_only() {
    let mut taskbar = TaskbarConfig::default();
    taskbar.move_item(Claude, FiveHourLeft, Some(1));
    assert_eq!(taskbar.items(Claude), [FiveHourReset, FiveHourLeft]);
    taskbar.move_item(Claude, WeekLeft, Some(9));
    assert_eq!(
        taskbar.items(Claude),
        [FiveHourReset, FiveHourLeft, WeekLeft]
    );
    taskbar.move_item(Claude, FiveHourReset, None);
    taskbar.move_item(Claude, WeekReset, None);
    assert_eq!(taskbar.items(Claude), [FiveHourLeft, WeekLeft]);
    assert_eq!(taskbar.items(Codex), [FiveHourLeft, FiveHourReset]);
}
