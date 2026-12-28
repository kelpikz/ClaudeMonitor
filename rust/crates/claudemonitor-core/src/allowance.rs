//! Pure allowance history report builder and extrema-preserving series thinning.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Duration, Utc};

use crate::models::{
    AllowanceFilter, AllowanceKind, AllowanceObservation, AllowancePeriod, AllowancePoint,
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
pub fn build_allowance_report(
    observations: &[AllowanceObservation],
    latest: &[AllowanceObservation],
    last_good: &[AllowanceObservation],
    filter: AllowanceFilter,
    now: DateTime<Utc>,
    enabled: &[ProviderId],
) -> AllowanceReport {
    let range_start = match filter.period {
        AllowancePeriod::Hours24 => now - Duration::hours(24),
        AllowancePeriod::Days7 => now - Duration::days(7),
    };

    let latest_map: BTreeMap<ProviderId, &AllowanceObservation> =
        latest.iter().map(|row| (row.provider, row)).collect();
    let good_map: BTreeMap<ProviderId, &AllowanceObservation> =
        last_good.iter().map(|row| (row.provider, row)).collect();

    let mut providers = Vec::with_capacity(ProviderId::ALL.len());
    for provider in ProviderId::ALL {
        let is_enabled = enabled.contains(&provider);
        let mut selected: Vec<&AllowanceObservation> = observations
            .iter()
            .filter(|row| {
                row.provider == provider
                    && row.observed_at.0 >= range_start
                    && row.observed_at.0 <= now
            })
            .collect();
        selected.sort_by_key(|row| row.observed_at.0);

        let (segments, resets) = build_series(&selected, filter.window);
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
        providers,
    }
}

fn select_window(obs: &AllowanceObservation, kind: AllowanceKind) -> Option<&UsageWindow> {
    match kind {
        AllowanceKind::FiveHour => obs.five_hour.as_ref(),
        AllowanceKind::SevenDay => obs.seven_day.as_ref(),
    }
}

fn build_series(
    observations: &[&AllowanceObservation],
    kind: AllowanceKind,
) -> (Vec<AllowanceSegment>, Vec<AllowanceResetMarker>) {
    let mut segments: Vec<Vec<AllowancePoint>> = Vec::new();
    let mut resets: Vec<DateTime<Utc>> = Vec::new();
    let mut previous: Option<(&AllowanceObservation, &UsageWindow)> = None;

    for &obs in observations {
        let window = select_window(obs, kind);
        if obs.fetch_error.is_some() || window.is_none() {
            previous = None;
            continue;
        }
        let window = window.expect("checked is_some");
        if !window.utilization_pct.is_finite() {
            previous = None;
            continue;
        }
        let used = window.utilization_pct.clamp(0.0, 100.0);

        let split = match previous {
            None => true,
            Some((old, old_window)) => {
                let elapsed =
                    (obs.observed_at.0 - old.observed_at.0).num_milliseconds() as f64 / 1000.0;
                // A row's interval is the wait after it, so only the earlier row's applies.
                let gap = reading_overdue(elapsed, old.poll_interval_seconds);
                let changed = reset_moved(old_window.resets_at, window.resets_at);
                let reset_passed = old_window
                    .resets_at
                    .is_some_and(|r| r.0 <= obs.observed_at.0);

                if changed
                    && reset_passed
                    && let Some(old_reset) = old_window.resets_at
                    && old.observed_at.0 <= old_reset.0
                    && window.resets_at.is_none_or(|new_r| old_reset.0 < new_r.0)
                    && !resets.contains(&old_reset.0)
                {
                    resets.push(old_reset.0);
                }

                let old_used = old_window.utilization_pct.clamp(0.0, 100.0);
                gap || changed || (reset_passed && used < old_used)
            }
        };

        if split {
            segments.push(Vec::new());
        }
        if let Some(seg) = segments.last_mut() {
            seg.push(AllowancePoint {
                timestamp: obs.observed_at.0,
                used_pct: used,
            });
        }
        previous = Some((obs, window));
    }

    let segment_models = segments
        .into_iter()
        .map(|points| AllowanceSegment { points })
        .collect();
    let reset_models = resets
        .into_iter()
        .map(|timestamp| AllowanceResetMarker { timestamp })
        .collect();
    (segment_models, reset_models)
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
