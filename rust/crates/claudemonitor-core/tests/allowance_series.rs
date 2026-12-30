//! How stored readings become the lines of the Usage chart: idle limits, stray readings,
//! gaps, and resets.

use chrono::{DateTime, Duration, TimeZone, Utc};
use claudemonitor_core::allowance::build_allowance_report;
use claudemonitor_core::models::{
    AllowanceFilter, AllowanceKind, AllowanceObservation, AllowancePeriod, FetchError,
    ProviderAllowanceChart, ProviderId, UsageWindow,
};
use claudemonitor_core::time::{ObservedAt, ResetsAt};

/// The moment the report is built.
fn now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 30, 12, 0, 0).unwrap()
}

/// A successful Codex reading of the weekly limit, taken `minutes_ago`.
fn reading(minutes_ago: i64, used: f64, resets_at: DateTime<Utc>) -> AllowanceObservation {
    AllowanceObservation {
        provider: ProviderId::Codex,
        observed_at: ObservedAt(now() - Duration::minutes(minutes_ago)),
        poll_interval_seconds: 60,
        five_hour: None,
        seven_day: Some(UsageWindow {
            utilization_pct: used,
            resets_at: Some(ResetsAt(resets_at)),
        }),
        fetch_error: None,
    }
}

/// A 0% reading of a limit that has not started: its reset is always a full week away.
fn idle_reading(minutes_ago: i64) -> AllowanceObservation {
    let observed_at = now() - Duration::minutes(minutes_ago);
    reading(minutes_ago, 0.0, observed_at + Duration::days(7))
}

/// A failed reading, taken `minutes_ago`.
fn failure(minutes_ago: i64) -> AllowanceObservation {
    AllowanceObservation {
        seven_day: None,
        fetch_error: Some(FetchError::Timeout),
        ..reading(minutes_ago, 0.0, now())
    }
}

/// Build the Codex weekly chart of `rows`.
fn codex_chart(rows: &[AllowanceObservation]) -> ProviderAllowanceChart {
    let filter = AllowanceFilter {
        window: AllowanceKind::SevenDay,
        period: AllowancePeriod::Days7,
    };
    build_allowance_report(rows, &[], &[], filter, now(), &[ProviderId::Codex])
        .providers
        .into_iter()
        .find(|chart| chart.provider == ProviderId::Codex)
        .expect("codex chart")
}

/// Return the used percentages of each segment.
fn segment_values(chart: &ProviderAllowanceChart) -> Vec<Vec<f64>> {
    chart
        .segments
        .iter()
        .map(|segment| segment.points.iter().map(|p| p.used_pct).collect())
        .collect()
}

#[test]
fn an_idle_limit_is_one_line_although_its_reset_time_moves() {
    let started = now() + Duration::days(7);
    let chart = codex_chart(&[
        idle_reading(8),
        idle_reading(6),
        idle_reading(4),
        reading(2, 3.0, started),
        reading(1, 5.0, started),
    ]);
    assert_eq!(segment_values(&chart), [vec![0.0, 0.0, 0.0, 3.0, 5.0]]);
    assert!(chart.resets.is_empty());
}

#[test]
fn a_stray_idle_reading_inside_a_running_window_is_left_out() {
    let resets_at = now() + Duration::days(5);
    let chart = codex_chart(&[
        reading(5, 28.0, resets_at),
        idle_reading(4),
        idle_reading(3),
        reading(2, 28.0, resets_at + Duration::seconds(1)),
        reading(1, 29.0, resets_at),
    ]);
    assert_eq!(segment_values(&chart), [vec![28.0, 28.0, 29.0]]);
}

#[test]
fn an_early_reset_still_starts_a_new_line() {
    let chart = codex_chart(&[
        reading(3, 50.0, now() + Duration::days(1)),
        idle_reading(2),
        idle_reading(1),
    ]);
    assert_eq!(segment_values(&chart), [vec![50.0], vec![0.0, 0.0]]);
    assert!(!chart.segments[1].continues_window);
}

#[test]
fn a_gap_or_a_failure_in_the_same_window_continues_it() {
    let resets_at = now() + Duration::days(5);
    let chart = codex_chart(&[
        reading(60, 10.0, resets_at),
        reading(30, 14.0, resets_at),
        failure(29),
        reading(28, 15.0, resets_at),
    ]);
    assert_eq!(segment_values(&chart), [vec![10.0], vec![14.0], vec![15.0]]);
    let continues: Vec<bool> = chart.segments.iter().map(|s| s.continues_window).collect();
    assert_eq!(continues, [false, true, true]);
}

#[test]
fn a_confirmed_reset_does_not_continue_the_window_before_it() {
    let reset = now() - Duration::seconds(90);
    let chart = codex_chart(&[reading(2, 80.0, reset), idle_reading(1)]);
    assert_eq!(segment_values(&chart), [vec![80.0], vec![0.0]]);
    assert!(!chart.segments[1].continues_window);
    assert_eq!(chart.resets.len(), 1);
    assert_eq!(chart.resets[0].timestamp, reset);
}

#[test]
fn a_gap_between_an_idle_limit_and_a_new_window_is_not_bridged() {
    let without_reset = AllowanceObservation {
        seven_day: Some(UsageWindow {
            utilization_pct: 0.0,
            resets_at: None,
        }),
        ..idle_reading(900)
    };
    for idle in [idle_reading(900), without_reset] {
        let chart = codex_chart(&[idle, reading(1, 40.0, now() + Duration::days(3))]);
        assert_eq!(segment_values(&chart), [vec![0.0], vec![40.0]]);
        assert!(!chart.segments[1].continues_window);
    }
}

#[test]
fn a_real_drop_to_zero_inside_a_window_stays() {
    let resets_at = now() + Duration::days(5);
    let chart = codex_chart(&[
        reading(4, 28.0, resets_at),
        reading(3, 0.0, resets_at),
        reading(2, 0.0, resets_at),
        reading(1, 1.0, resets_at),
    ]);
    assert_eq!(segment_values(&chart), [vec![28.0, 0.0, 0.0, 1.0]]);
}

#[test]
fn a_failure_next_to_a_stray_reading_is_still_a_gap() {
    let resets_at = now() + Duration::days(5);
    let chart = codex_chart(&[
        reading(4, 28.0, resets_at),
        failure(3),
        idle_reading(2),
        reading(1, 28.0, resets_at),
    ]);
    assert_eq!(segment_values(&chart), [vec![28.0], vec![28.0]]);
    assert!(chart.segments[1].continues_window);
}
