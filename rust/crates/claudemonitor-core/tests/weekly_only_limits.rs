//! Accounts that have a weekly limit and no five-hour limit, from the reading to every view.

use chrono::{DateTime, Duration, TimeZone, Utc};
use claudemonitor_core::config::{AlertsConfig, Config};
use claudemonitor_core::models::{
    AllowanceKind, FetchError, Forecast, IconColor, ProviderId, ProviderView, Reading, UsageWindow,
};
use claudemonitor_core::notifications::NotificationTracker;
use claudemonitor_core::time::{ObservedAt, ResetsAt};
use claudemonitor_core::view::{ProviderViewContext, build_provider_view, headline_window};

const NOON: (u8, u8) = (12, 0);

fn now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 30, 12, 0, 0).unwrap()
}

/// A window with this part used that resets after `hours`.
fn window(used: f64, hours: i64) -> Option<UsageWindow> {
    Some(UsageWindow {
        utilization_pct: used,
        resets_at: Some(ResetsAt(now() + Duration::hours(hours))),
    })
}

fn reading(five_hour: Option<UsageWindow>, seven_day: Option<UsageWindow>) -> Reading {
    Reading {
        provider: ProviderId::Gemini,
        observed_at: ObservedAt(now()),
        five_hour,
        seven_day,
        error: None,
        status_code: None,
        retry_after_seconds: None,
    }
}

fn view_of(reading: &Reading, last_good: Option<&Reading>) -> ProviderView {
    build_provider_view(
        reading,
        ProviderViewContext {
            config: &Config::default(),
            last_good,
            refresh_exhausted: false,
            retry_after_at: None,
            now: now(),
            local_offset_minutes: 0,
        },
    )
}

/// Check that a view shows a weekly limit with 10% left and no five-hour value.
fn assert_shows_the_week(view: &ProviderView) {
    assert_eq!(view.icon_color, IconColor::Red);
    assert_eq!(view.limiting_window, Some(AllowanceKind::SevenDay));
    assert_eq!(view.limiting_remaining_pct, Some(10));
    assert_eq!(view.five_hour.remaining_pct, None);
    assert!(!view.five_hour.is_limiting);
    assert_eq!(view.seven_day.remaining_pct, Some(10));
    assert!(view.seven_day.is_limiting);
    assert!(
        view.taskbar_text.starts_with("10% ("),
        "{}",
        view.taskbar_text
    );
    assert!(
        view.tray_line.starts_with("week 10% ("),
        "{}",
        view.tray_line
    );
    assert!(view.tooltip.contains("Week: 10% left"), "{}", view.tooltip);
    assert!(!view.tooltip.contains("5h"), "{}", view.tooltip);
    assert!(matches!(view.forecast, Forecast::EmptyAt { .. }));
}

#[test]
fn a_weekly_limit_alone_is_shown_everywhere() {
    let view = view_of(&reading(None, window(90.0, 72)), None);
    assert_shows_the_week(&view);
    assert_eq!(view.error_summary, None);
}

#[test]
fn the_last_weekly_reading_stays_during_a_rate_limit() {
    let last_good = reading(None, window(90.0, 72));
    let mut limited = reading(None, None);
    limited.error = Some(FetchError::RateLimited);
    let view = view_of(&limited, Some(&last_good));
    assert_shows_the_week(&view);
    assert!(view.error_summary.is_some());
}

#[test]
fn a_reading_without_any_limit_is_still_no_data() {
    let view = view_of(&reading(None, None), None);
    assert_eq!(view.taskbar_text, "no data");
    assert_eq!(view.icon_color, IconColor::Grey);
}

#[test]
fn the_five_hour_limit_is_the_headline_when_it_exists() {
    let kind_of = |reading: &Reading| headline_window(reading).map(|(kind, _)| kind);
    let week = window(90.0, 72);
    assert_eq!(
        kind_of(&reading(window(1.0, 3), week.clone())),
        Some(AllowanceKind::FiveHour)
    );
    assert_eq!(kind_of(&reading(None, week)), Some(AllowanceKind::SevenDay));
    assert_eq!(kind_of(&reading(None, None)), None);
}

#[test]
fn alerts_of_a_weekly_limit_name_the_week() {
    let alerts = AlertsConfig {
        low_thresholds: vec![20],
        reset_alerts: true,
        ..AlertsConfig::default()
    };
    let mut tracker = NotificationTracker::new();
    let mut check = |reading: Reading| tracker.check(&reading, &alerts, NOON);

    assert!(check(reading(None, window(70.0, 72))).is_empty());
    let low = check(reading(None, window(85.0, 72)));
    assert_eq!(low.len(), 1);
    assert_eq!(low[0].title, "Gemini usage below 20%");
    assert_eq!(low[0].body, "Weekly usage has 15% remaining.");

    let reset = check(reading(None, window(0.0, 168)));
    assert_eq!(reset.len(), 1);
    assert_eq!(reset[0].title, "Gemini weekly window reset");
    assert_eq!(reset[0].body, "Weekly allowance is back to 100% remaining.");
}

#[test]
fn a_change_between_the_two_limits_is_not_an_alert() {
    let alerts = AlertsConfig {
        low_thresholds: vec![20],
        reset_alerts: true,
        ..AlertsConfig::default()
    };
    let mut tracker = NotificationTracker::new();
    let mut check = |reading: Reading| tracker.check(&reading, &alerts, NOON);

    // The week is used up, so the provider switches the five-hour limit off, and later on.
    assert!(check(reading(window(50.0, 3), window(99.0, 72))).is_empty());
    assert!(check(reading(None, window(100.0, 72))).is_empty());
    assert!(check(reading(window(55.0, 3), window(1.0, 168))).is_empty());
}
