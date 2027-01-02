//! Pure allowance history report builder and extrema-preserving series thinning.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Duration, Utc};

use crate::models::{
    AllowanceFilter, AllowanceFold, AllowanceKind, AllowanceObservation, AllowancePoint,
    AllowanceReport, AllowanceResetMarker, AllowanceSegment, ProviderAllowanceChart, ProviderId,
    UsageWindow,
};
use crate::time::ResetsAt;
use crate::view::stale_threshold_seconds;
use crate::wording::{error_display, format_countdown_long, format_elapsed};

/// Minimum elapsed seconds before a gap between readings is flagged as overdue.
pub const MIN_OVERDUE_SECONDS: u64 = 120;
/// Reset timestamp jitter tolerated without splitting a series into a new window.
pub const RESET_TOLERANCE_SECONDS: i64 = 60;
/// Shortest time without readings of any provider that the chart folds.
pub const MIN_FOLD_HOURS: i64 = 6;

/// Tell whether `elapsed_seconds` between two readings is a gap in the chart.
///
/// The age of the latest reading is judged by [`stale_threshold_seconds`] instead.
pub fn reading_overdue(elapsed_seconds: f64, interval_seconds: u64) -> bool {
    let limit = MIN_OVERDUE_SECONDS.max(interval_seconds.saturating_mul(3)) as f64;
    elapsed_seconds > limit
}

/// Tell whether two reset timestamps represent a real window change rather than API jitter.
pub fn reset_moved(before: Option<ResetsAt>, after: Option<ResetsAt>) -> bool {
    match (before, after) {
        (None, None) => false,
        (Some(_), None) | (None, Some(_)) => true,
        (Some(a), Some(b)) => (b.0 - a.0).abs() > Duration::seconds(RESET_TOLERANCE_SECONDS),
    }
}

/// Thin a dense series to at most 4 points per pixel column, preserving each column's
/// first, last, minimum, and maximum observations in chronological order.
pub fn reduce_points(
    points: &[AllowancePoint],
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    width: usize,
) -> Vec<AllowancePoint> {
    if points.is_empty() || width == 0 || end <= start {
        return Vec::new();
    }
    if points.len() <= width.saturating_mul(4) {
        return points.to_vec();
    }

    let duration_secs = (end - start).num_milliseconds() as f64 / 1000.0;
    let mut buckets: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for (idx, pt) in points.iter().enumerate() {
        let offset_secs = (pt.timestamp - start).num_milliseconds() as f64 / 1000.0;
        let raw_bucket = ((offset_secs / duration_secs) * (width as f64)).floor() as isize;
        let bucket = raw_bucket.clamp(0, (width - 1) as isize) as usize;
        buckets.entry(bucket).or_default().push(idx);
    }

    let mut selected = BTreeSet::new();
    for indices in buckets.values() {
        let first = indices[0];
        let last = *indices.last().expect("bucket non-empty");
        let min_idx = *indices
            .iter()
            .min_by(|&&a, &&b| points[a].used_pct.total_cmp(&points[b].used_pct))
            .expect("bucket non-empty");
        let max_idx = *indices
            .iter()
            .max_by(|&&a, &&b| points[a].used_pct.total_cmp(&points[b].used_pct))
            .expect("bucket non-empty");
        selected.insert(first);
        selected.insert(last);
        selected.insert(min_idx);
        selected.insert(max_idx);
    }

    selected.into_iter().map(|i| points[i].clone()).collect()
}

/// Build the full Usage tab [`AllowanceReport`] from persisted observations.
///
/// Observations from before the period are not drawn, but they show a reset at its start.
pub fn build_allowance_report(
    observations: &[AllowanceObservation],
    latest: &[AllowanceObservation],
    last_good: &[AllowanceObservation],
    filter: AllowanceFilter,
    now: DateTime<Utc>,
    enabled: &[ProviderId],
) -> AllowanceReport {
    let range_start = filter.period.start(now);

    let latest_map: BTreeMap<ProviderId, &AllowanceObservation> =
        latest.iter().map(|row| (row.provider, row)).collect();
    let good_map: BTreeMap<ProviderId, &AllowanceObservation> =
        last_good.iter().map(|row| (row.provider, row)).collect();

    let mut providers = Vec::with_capacity(ProviderId::ALL.len());
    for provider in ProviderId::ALL {
        let is_enabled = enabled.contains(&provider);
        let mut selected: Vec<&AllowanceObservation> = observations
            .iter()
            .filter(|row| row.provider == provider && row.observed_at.0 <= now)
            .collect();
        selected.sort_by_key(|row| row.observed_at.0);

        let (mut segments, mut resets) = build_series(&selected, filter.window);
        trim_to_start(&mut segments, &mut resets, range_start);
        let attempt = latest_map.get(&provider).copied();
        let success = good_map.get(&provider).copied();
        let chart = build_provider_chart(
            provider,
            attempt,
            success,
            filter.window,
            segments,
            resets,
            now,
            is_enabled,
        );
        providers.push(chart);
    }

    AllowanceReport {
        filter,
        range_start,
        range_end: now,
        folds: long_gaps(&providers),
        providers,
    }
}

/// Return the long times between two readings in which no provider has a reading.
fn long_gaps(providers: &[ProviderAllowanceChart]) -> Vec<AllowanceFold> {
    let mut times: Vec<DateTime<Utc>> = providers
        .iter()
        .flat_map(|provider| &provider.segments)
        .flat_map(|segment| &segment.points)
        .map(|point| point.timestamp)
        .collect();
    times.sort_unstable();
    times
        .windows(2)
        .filter(|pair| pair[1] - pair[0] >= Duration::hours(MIN_FOLD_HOURS))
        .map(|pair| AllowanceFold {
            start: pair[0],
            end: pair[1],
        })
        .collect()
}

fn select_window(obs: &AllowanceObservation, kind: AllowanceKind) -> Option<&UsageWindow> {
    match kind {
        AllowanceKind::FiveHour => obs.five_hour.as_ref(),
        AllowanceKind::SevenDay => obs.seven_day.as_ref(),
    }
}

/// One successful reading of the limit that the chart shows.
#[derive(Clone, Copy)]
struct LimitReading {
    observed_at: DateTime<Utc>,
    poll_interval_seconds: u64,
    used_pct: f64,
    resets_at: Option<ResetsAt>,
    /// A fetch failed between the reading before this one and this one.
    after_failure: bool,
}

/// Take the successful readings of one limit from `observations`.
fn limit_readings(
    observations: &[&AllowanceObservation],
    kind: AllowanceKind,
) -> Vec<LimitReading> {
    let mut readings = Vec::with_capacity(observations.len());
    let mut after_failure = false;
    for obs in observations {
        let window = select_window(obs, kind)
            .filter(|window| obs.fetch_error.is_none() && window.utilization_pct.is_finite());
        let Some(window) = window else {
            after_failure = true;
            continue;
        };
        readings.push(LimitReading {
            observed_at: obs.observed_at.0,
            poll_interval_seconds: obs.poll_interval_seconds,
            used_pct: window.utilization_pct.clamp(0.0, 100.0),
            resets_at: window.resets_at,
            after_failure,
        });
        after_failure = false;
    }
    readings
}

/// Tell whether the reset times prove that two readings belong to the same limit window.
fn is_same_window(a: &LimitReading, b: &LimitReading) -> bool {
    a.resets_at.is_some() && !reset_moved(a.resets_at, b.resets_at)
}

/// Leave out 0% readings of another window that a provider sent while a window was running.
///
/// A later reading of the running window proves that it never ended.
fn without_stray_idle_readings(readings: Vec<LimitReading>) -> Vec<LimitReading> {
    let mut kept: Vec<LimitReading> = Vec::with_capacity(readings.len());
    let mut last_used: Option<usize> = None;
    for mut reading in readings {
        if reading.used_pct > 0.0 {
            if let Some(idx) = last_used
                && is_same_window(&kept[idx], &reading)
            {
                let running = kept[idx];
                let (same_window, stray): (Vec<_>, Vec<_>) = kept
                    .drain(idx + 1..)
                    .partition(|idle| is_same_window(&running, idle));
                reading.after_failure |= stray.iter().any(|idle| idle.after_failure);
                kept.extend(same_window);
            }
            last_used = Some(kept.len());
        }
        kept.push(reading);
    }
    kept
}

/// Tell whether `new` belongs to a later limit window than `old`.
///
/// The reset time of an unused limit moves with every reading, so it proves nothing.
fn starts_new_window(old: &LimitReading, new: &LimitReading) -> bool {
    let reset_passed = old.resets_at.is_some_and(|r| r.0 <= new.observed_at);
    let dropped = new.used_pct < old.used_pct;
    old.used_pct > 0.0 && (reset_moved(old.resets_at, new.resets_at) || (reset_passed && dropped))
}

/// Return where to mark a reset between `old` and `new`, when the readings confirm one.
///
/// The exact time of an early reset is not known, so the first reading after it stands for it.
fn reset_mark(old: &LimitReading, new: &LimitReading) -> Option<DateTime<Utc>> {
    let planned = old.resets_at?.0;
    if old.used_pct <= 0.0 || !reset_moved(old.resets_at, new.resets_at) {
        return None;
    }
    if planned > new.observed_at {
        let dropped = new.used_pct < old.used_pct;
        // A used limit without a reset time is an incomplete reading, not a new window.
        let is_complete = new.resets_at.is_some() || new.used_pct == 0.0;
        return (dropped && is_complete).then_some(new.observed_at);
    }
    let replaced = new.resets_at.is_none_or(|next| planned < next.0);
    (old.observed_at <= planned && replaced).then_some(planned)
}

/// Split the readings of one limit into chart lines, and collect its resets.
fn build_series(
    observations: &[&AllowanceObservation],
    kind: AllowanceKind,
) -> (Vec<AllowanceSegment>, Vec<AllowanceResetMarker>) {
    let readings = without_stray_idle_readings(limit_readings(observations, kind));
    let mut segments: Vec<AllowanceSegment> = Vec::new();
    let mut resets: Vec<AllowanceResetMarker> = Vec::new();
    let mut previous: Option<&LimitReading> = None;

    for reading in &readings {
        let new_window = previous.is_none_or(|old| starts_new_window(old, reading));
        let readings_missing = previous.is_some_and(|old| {
            let elapsed =
                (reading.observed_at - old.observed_at).num_milliseconds() as f64 / 1000.0;
            // A row's interval is the wait after it, so only the earlier row's applies.
            reading.after_failure || reading_overdue(elapsed, old.poll_interval_seconds)
        });
        if new_window || readings_missing {
            segments.push(AllowanceSegment { points: Vec::new() });
        }
        if let Some(segment) = segments.last_mut() {
            segment.points.push(AllowancePoint {
                timestamp: reading.observed_at,
                used_pct: reading.used_pct,
            });
        }
        if let Some(timestamp) = previous.and_then(|old| reset_mark(old, reading)) {
            resets.push(AllowanceResetMarker { timestamp });
        }
        previous = Some(reading);
    }
    (segments, resets)
}

/// Leave out the points and resets from before `start`.
fn trim_to_start(
    segments: &mut Vec<AllowanceSegment>,
    resets: &mut Vec<AllowanceResetMarker>,
    start: DateTime<Utc>,
) {
    for segment in segments.iter_mut() {
        segment.points.retain(|point| point.timestamp >= start);
    }
    segments.retain(|segment| !segment.points.is_empty());
    resets.retain(|reset| reset.timestamp >= start);
}

#[allow(clippy::too_many_arguments)]
fn build_provider_chart(
    provider: ProviderId,
    latest: Option<&AllowanceObservation>,
    last_good: Option<&AllowanceObservation>,
    selected_kind: AllowanceKind,
    segments: Vec<AllowanceSegment>,
    resets: Vec<AllowanceResetMarker>,
    now: DateTime<Utc>,
    enabled: bool,
) -> ProviderAllowanceChart {
    let source = match latest {
        Some(obs) if obs.fetch_error.is_some() => last_good,
        other => other,
    };
    let error = latest.and_then(|obs| obs.fetch_error);

    let mut detail = if latest.is_some() {
        String::new()
    } else {
        "No usage data yet".to_string()
    };
    let mut freshness = "Not updated yet".to_string();
    let mut stale = false;

    if let Some(src) = source {
        let elapsed = (now - src.observed_at.0).num_seconds().max(0);
        if let Some(interval) = latest.map(|obs| obs.poll_interval_seconds) {
            stale = elapsed.unsigned_abs() > stale_threshold_seconds(interval);
        }
        let prefix = if error.is_some() || stale || !enabled {
            "Last seen"
        } else {
            "Updated"
        };
        freshness = format!("{prefix} {} ago", format_elapsed(elapsed));
    }

    if let Some(err) = error {
        detail = error_display(err, provider, "0s", false)
            .menu_status_prefix
            .to_string();
    }
    if stale {
        if !detail.is_empty() {
            detail.push_str(" · ");
        }
        detail.push_str("Stale reading");
    }
    if !enabled {
        detail = "Tracking disabled".to_string();
    }

    let latest_used_pct = source
        .and_then(|s| select_window(s, selected_kind))
        .filter(|w| w.utilization_pct.is_finite())
        .map(|w| w.utilization_pct.clamp(0.0, 100.0));

    ProviderAllowanceChart {
        provider,
        segments,
        resets,
        latest_used_pct,
        five_hour_label: format_used_window(source.and_then(|s| s.five_hour.as_ref())),
        seven_day_label: format_used_window(source.and_then(|s| s.seven_day.as_ref())),
        reset_label: format_window_reset(source.and_then(|s| s.five_hour.as_ref()), now),
        weekly_reset_label: format_window_reset(source.and_then(|s| s.seven_day.as_ref()), now),
        freshness_label: freshness,
        detail_label: detail,
    }
}

fn format_used_window(window: Option<&UsageWindow>) -> String {
    let Some(w) = window.filter(|w| w.utilization_pct.is_finite()) else {
        return "Unavailable".to_string();
    };
    let val = w.utilization_pct.clamp(0.0, 100.0);
    if (val - val.round()).abs() < 1e-9 {
        format!("{:.0}% used", val.round())
    } else {
        format!("{val:.1}% used")
    }
}

fn format_window_reset(window: Option<&UsageWindow>, now: DateTime<Utc>) -> String {
    let Some(w) = window else {
        return "Reset unavailable".to_string();
    };
    match w.resets_at {
        None => {
            if w.utilization_pct == 0.0 {
                "Window not started".to_string()
            } else {
                "Reset unavailable".to_string()
            }
        }
        Some(r) if r.0 <= now => "Reset pending".to_string(),
        Some(r) => format!("Resets in {}", format_countdown_long(Some(r), now)),
    }
}
