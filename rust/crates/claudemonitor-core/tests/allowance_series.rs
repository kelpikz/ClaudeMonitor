//! How stored readings become the lines of the Usage chart: idle limits, stray readings,
//! gaps, and resets.

use chrono::{DateTime, Duration, TimeZone, Utc};
use claudemonitor_core::allowance::{RESET_TOLERANCE_SECONDS, build_allowance_report};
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

/// A reading without a reset time, taken `minutes_ago`.
fn reading_without_reset(minutes_ago: i64, used: f64) -> AllowanceObservation {
    AllowanceObservation {
        seven_day: Some(UsageWindow {
            utilization_pct: used,
            resets_at: None,
        }),
        ..reading(minutes_ago, used, now())
    }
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
fn an_early_reset_starts_a_new_line_and_is_marked() {
    let chart = codex_chart(&[
        reading(3, 50.0, now() + Duration::days(1)),
        idle_reading(2),
        idle_reading(1),
    ]);
    assert_eq!(segment_values(&chart), [vec![50.0], vec![0.0, 0.0]]);
    assert!(!chart.segments[1].continues_window);
    let resets: Vec<_> = chart.resets.iter().map(|r| r.timestamp).collect();
    assert_eq!(resets, [now() - Duration::minutes(2)]);
}

#[test]
fn an_early_reset_after_stray_idle_readings_is_marked_once() {
    let resets_at = now() + Duration::days(5);
    let chart = codex_chart(&[
        reading(6, 28.0, resets_at),
        idle_reading(5),
        reading(4, 28.0, resets_at),
        idle_reading(3),
        idle_reading(2),
        reading(1, 2.0, now() + Duration::days(7)),
    ]);
    let resets: Vec<_> = chart.resets.iter().map(|r| r.timestamp).collect();
    assert_eq!(resets, [now() - Duration::minutes(3)]);
}

#[test]
fn a_moved_reset_time_without_a_drop_in_usage_is_not_marked() {
    let chart = codex_chart(&[
        reading(2, 28.0, now() + Duration::days(3)),
        reading(1, 28.0, now() + Duration::days(5)),
    ]);
    assert!(chart.resets.is_empty());
}

#[test]
fn a_drop_in_usage_with_reset_time_jitter_is_not_marked() {
    let resets_at = now() + Duration::days(5);
    let jittered = resets_at + Duration::seconds(RESET_TOLERANCE_SECONDS);
    let chart = codex_chart(&[reading(2, 28.0, resets_at), reading(1, 27.0, jittered)]);
    assert!(chart.resets.is_empty());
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
    for idle in [idle_reading(900), reading_without_reset(900, 0.0)] {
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

#[test]
fn a_missing_reset_time_marks_an_early_reset_only_when_the_limit_is_idle() {
    let running = reading(2, 40.0, now() + Duration::hours(3));
    let still_used = codex_chart(&[running.clone(), reading_without_reset(1, 39.0)]);
    assert!(still_used.resets.is_empty());

    let idle = codex_chart(&[running, reading_without_reset(1, 0.0)]);
    let resets: Vec<_> = idle.resets.iter().map(|r| r.timestamp).collect();
    assert_eq!(resets, [now() - Duration::minutes(1)]);
}

#[test]
fn a_reset_at_the_start_of_the_period_uses_the_reading_before_it() {
    let week = 7 * 24 * 60;
    let chart = codex_chart(&[
        reading(week + 1, 50.0, now() - Duration::days(4)),
        idle_reading(week - 1),
    ]);
    assert_eq!(segment_values(&chart), [vec![0.0]]);
    let resets: Vec<_> = chart.resets.iter().map(|r| r.timestamp).collect();
    assert_eq!(resets, [now() - Duration::minutes(week - 1)]);
}

#[test]
fn a_reset_before_the_period_is_not_shown() {
    let week = 7 * 24 * 60;
    let chart = codex_chart(&[
        reading(week + 3, 50.0, now() - Duration::days(4)),
        idle_reading(week + 2),
        idle_reading(1),
    ]);
    assert_eq!(segment_values(&chart), [vec![0.0]]);
    assert!(chart.resets.is_empty());
}
