//! The design of the usage card: from `config.toml` to the card that the app draws.

use chrono::{DateTime, TimeZone, Utc};
use claudemonitor_core::config::{Config, DEFAULT_TOML};
use claudemonitor_core::models::{AllowanceKind, CardDesign, UsageCardView, WindowView};
use claudemonitor_core::state::{AppState, Effect, Msg, reduce};

const NOON: (u8, u8) = (12, 0);

fn now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 31, 12, 0, 0).unwrap()
}

/// Return the design that this text of the config file gives.
fn design_in(text: &str) -> CardDesign {
    Config::from_toml_lenient(text).card.design
}

/// Return the card that the app draws after `msg`.
fn drawn_card(state: &mut AppState, msg: Msg) -> Option<UsageCardView> {
    reduce(state, msg, now(), NOON)
        .into_iter()
        .find_map(|effect| match effect {
            Effect::RenderUsageCard(view) => Some(view),
            _ => None,
        })
}

#[test]
fn each_design_has_a_name_in_the_config_file() {
    for (text, design) in [
        ("boxes", CardDesign::Boxes),
        ("slim_bars", CardDesign::SlimBars),
        ("numbers", CardDesign::Numbers),
    ] {
        assert_eq!(design_in(&format!("[card]\ndesign = \"{text}\"\n")), design);
        let mut config = Config::default();
        config.card.design = design;
        let saved = toml::to_string(&config).unwrap();
        assert_eq!(design_in(&saved), design, "a saved design comes back");
    }
}

#[test]
fn a_missing_or_wrong_design_gives_slim_bars_and_keeps_the_other_settings() {
    assert_eq!(design_in(""), CardDesign::SlimBars);
    assert_eq!(design_in(DEFAULT_TOML), CardDesign::SlimBars);
    assert_eq!(Config::default().card.design, CardDesign::SlimBars);
    for wrong in ["\"rings\"", "3", "[]"] {
        let text = format!("[card]\ndesign = {wrong}\n[polling]\ninterval_seconds = 90\n");
        let config = Config::from_toml_lenient(&text);
        assert_eq!(config.card.design, CardDesign::SlimBars, "{wrong}");
        assert_eq!(config.polling.interval_seconds, 90);
    }
}

#[test]
fn the_card_has_the_chosen_design_and_an_open_card_changes_at_once() {
    let mut state = AppState::new(Config::from_toml_lenient("[card]\ndesign = \"boxes\"\n"));
    let opened = drawn_card(&mut state, Msg::OpenCard).expect("card");
    assert_eq!(opened.design, CardDesign::Boxes);

    let mut config = state.config.clone();
    config.card.design = CardDesign::Numbers;
    let changed = drawn_card(&mut state, Msg::SettingsApplied(Box::new(config))).expect("card");
    assert_eq!(changed.design, CardDesign::Numbers);
}

#[test]
fn the_short_reset_text_has_no_words_before_the_time() {
    let short = |label: &str| {
        let window = WindowView {
            kind: AllowanceKind::FiveHour,
            used_pct: None,
            remaining_pct: None,
            resets_at: None,
            reset_label: label.to_string(),
            is_limiting: false,
        };
        window.short_reset_label().to_string()
    };
    assert_eq!(short("Resets in 3h 41m"), "3h 41m");
    assert_eq!(short("Not started"), "Not started");
    assert_eq!(short("Unavailable"), "Unavailable");
    assert_eq!(short(""), "");
}
