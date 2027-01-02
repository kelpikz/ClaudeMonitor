//! How stored readings become the lines of the Usage chart: idle limits, stray readings,
//! gaps, and resets.

use chrono::{DateTime, Duration, TimeZone, Utc};
use claudemonitor_core::allowance::{RESET_TOLERANCE_SECONDS, build_allowance_report};
use claudemonitor_core::models::{
    AllowanceFilter, AllowanceKind, AllowanceObservation, AllowancePeriod, AllowanceReport,
    FetchError, ProviderAllowanceChart, ProviderId, UsageWindow,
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

/// Build the weekly report of `rows`.
fn weekly_report(rows: &[AllowanceObservation]) -> AllowanceReport {
    let filter = AllowanceFilter {
        window: AllowanceKind::SevenDay,
        period: AllowancePeriod::Days7,
    };
    build_allowance_report(rows, &[], &[], filter, now(), &[ProviderId::Codex])
}

/// Build the Codex weekly chart of `rows`.
fn codex_chart(rows: &[AllowanceObservation]) -> ProviderAllowanceChart {
    weekly_report(rows)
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
fn a_gap_or_a_failure_in_the_same_window_splits_the_line() {
    let resets_at = now() + Duration::days(5);
    let chart = codex_chart(&[
        reading(60, 10.0, resets_at),
        reading(30, 14.0, resets_at),
        failure(29),
        reading(28, 15.0, resets_at),
    ]);
    assert_eq!(segment_values(&chart), [vec![10.0], vec![14.0], vec![15.0]]);
}

#[test]
fn a_confirmed_reset_starts_a_new_line() {
    let reset = now() - Duration::seconds(90);
    let chart = codex_chart(&[reading(2, 80.0, reset), idle_reading(1)]);
    assert_eq!(segment_values(&chart), [vec![80.0], vec![0.0]]);
    assert_eq!(chart.resets.len(), 1);
    assert_eq!(chart.resets[0].timestamp, reset);
}

#[test]
fn a_gap_between_an_idle_limit_and_a_new_window_splits_the_line() {
    for idle in [idle_reading(900), reading_without_reset(900, 0.0)] {
        let chart = codex_chart(&[idle, reading(1, 40.0, now() + Duration::days(3))]);
        assert_eq!(segment_values(&chart), [vec![0.0], vec![40.0]]);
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

/// Return the folds of the weekly report of `rows` as minutes before now.
fn folds_in_minutes_ago(rows: &[AllowanceObservation]) -> Vec<(i64, i64)> {
    let minutes_ago = |at: DateTime<Utc>| (now() - at).num_minutes();
    weekly_report(rows)
        .folds
        .iter()
        .map(|fold| (minutes_ago(fold.start), minutes_ago(fold.end)))
        .collect()
}

/// The same reading, but of Claude.
fn of_claude(row: AllowanceObservation) -> AllowanceObservation {
    AllowanceObservation {
        provider: ProviderId::Claude,
        ..row
    }
}

#[test]
fn only_a_gap_of_six_hours_or_more_is_folded() {
    assert_eq!(
        folds_in_minutes_ago(&[idle_reading(361), idle_reading(1)]),
        [(361, 1)]
    );
    assert!(folds_in_minutes_ago(&[idle_reading(360), idle_reading(1)]).is_empty());
}

#[test]
fn every_long_gap_is_its_own_fold() {
    let day = 24 * 60;
    let rows: Vec<_> = [3 * day, 3 * day - 600, 2 * day, 2 * day - 600, 1]
        .map(idle_reading)
        .to_vec();
    assert_eq!(
        folds_in_minutes_ago(&rows),
        [
            (3 * day, 3 * day - 600),
            (3 * day - 600, 2 * day),
            (2 * day, 2 * day - 600),
            (2 * day - 600, 1)
        ]
    );
}

#[test]
fn a_gap_is_folded_only_where_every_provider_has_no_readings() {
    let rows = [
        idle_reading(900),
        of_claude(idle_reading(880)),
        of_claude(idle_reading(20)),
        idle_reading(1),
    ];
    assert_eq!(folds_in_minutes_ago(&rows), [(880, 20)]);

    let mut covered = rows.to_vec();
    covered.extend((1..=5).map(|step| of_claude(idle_reading(20 + step * 150))));
    assert!(folds_in_minutes_ago(&covered).is_empty());
}

#[test]
fn failed_fetches_do_not_stop_a_fold() {
    let rows = [
        idle_reading(600),
        failure(400),
        failure(200),
        idle_reading(1),
    ];
    assert_eq!(folds_in_minutes_ago(&rows), [(600, 1)]);
}

#[test]
fn time_before_the_first_and_after_the_last_reading_is_not_folded() {
    assert!(folds_in_minutes_ago(&[]).is_empty());
    assert!(folds_in_minutes_ago(&[idle_reading(1000)]).is_empty());
}
