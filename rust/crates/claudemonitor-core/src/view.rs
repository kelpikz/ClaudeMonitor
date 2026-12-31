//! Single cleaned projection per provider shared by tray, taskbar label, and usage card.

use std::collections::HashMap;

use chrono::{DateTime, Duration, Utc};

use crate::config::{Config, ThresholdsConfig};
use crate::models::{
    AllowanceKind, CardDesign, FetchError, Forecast, IconColor, LabelSegment, ProviderId,
    ProviderView, RESET_LABEL_PREFIX, Reading, SurfaceFailureReason, SurfaceId, TaskbarItem,
    TaskbarLabelView, TrayView, UsageCardView, UsageWindow, WindowView,
};
use crate::time::ObservedAt;
use crate::wording::{
    LOADING_TASKBAR_TEXT, LOADING_TOOLTIP, MAX_TRAY_TOOLTIP_CHARS, NO_PROVIDER_MENU_STATUS,
    NO_PROVIDER_TOOLTIP, clamp_tooltip, error_display, format_countdown_compact,
    format_countdown_long, format_elapsed, format_updated_line, provider_heading,
};

/// Minimum age in seconds before a reading is flagged as stale.
pub const STALE_MIN_SECONDS: u64 = 300;
const FIVE_HOUR_WINDOW_SECONDS: f64 = 5.0 * 3_600.0;
const SEVEN_DAY_WINDOW_SECONDS: f64 = 7.0 * 86_400.0;
/// Part of a window that must pass before its burn rate says anything.
const MIN_FORECAST_ELAPSED_FRACTION: f64 = 0.05;
/// Room in the tray tooltip for a taskbar failure; the usage lines get the rest.
const MAX_FAILURE_LINE_CHARS: usize = 60;

/// Compute the unified staleness threshold in seconds: `max(300, 2 * poll_interval)`.
///
/// A reading is stale when strictly older than this threshold. Keeping one
/// function here guarantees the taskbar stale marker, tray, and usage card agree.
pub const fn stale_threshold_seconds(poll_interval_seconds: u64) -> u64 {
    let twice = poll_interval_seconds.saturating_mul(2);
    if twice > STALE_MIN_SECONDS {
        twice
    } else {
        STALE_MIN_SECONDS
    }
}

/// Clean and validate one raw [`Reading`] (clamping finite utilizations to `[0.0, 100.0]`
/// and dropping non-finite NaN windows so corrupted data never renders as `0%`).
pub fn clean_reading(reading: &Reading) -> Reading {
    let mut cleaned = reading.clone();
    cleaned.five_hour = reading.five_hour.as_ref().and_then(clean_window);
    cleaned.seven_day = reading.seven_day.as_ref().and_then(clean_window);
    cleaned
}

/// Return the window that speaks for a reading: the five-hour one, or the weekly one when
/// the account has no five-hour limit.
pub fn headline_window(reading: &Reading) -> Option<(AllowanceKind, &UsageWindow)> {
    let five_hour = reading.five_hour.as_ref();
    let seven_day = reading.seven_day.as_ref();
    five_hour
        .map(|window| (AllowanceKind::FiveHour, window))
        .or_else(|| seven_day.map(|window| (AllowanceKind::SevenDay, window)))
}

fn clean_window(window: &UsageWindow) -> Option<UsageWindow> {
    if window.utilization_pct.is_nan() {
        return None;
    }
    Some(UsageWindow {
        utilization_pct: window.utilization_pct.clamp(0.0, 100.0),
        resets_at: window.resets_at,
    })
}

/// Floor and clamp remaining percentage to `[0, 100]`, so `100` only means `0.0%` used.
pub fn remaining_pct_floor(utilization_pct: f64) -> u8 {
    if !utilization_pct.is_finite() {
        return 0;
    }
    let used = utilization_pct.clamp(0.0, 100.0);
    ((100.0 - used).clamp(0.0, 100.0).floor()) as u8
}

/// Return whether an allowance window has not started its first session (`0%` + null reset).
pub fn window_not_started(window: &UsageWindow) -> bool {
    window.utilization_pct == 0.0 && window.resets_at.is_none()
}

/// Map one window's utilization percentage to its severity [`IconColor`] using `thresholds`.
///
/// Matches the exact boundary convention:
/// `remaining > amber_below` => Green, `remaining >= red_below` => Amber, else Red.
pub fn icon_color_for_utilization(
    utilization_pct: f64,
    thresholds: &ThresholdsConfig,
) -> IconColor {
    let remaining = (100.0 - utilization_pct.clamp(0.0, 100.0)).clamp(0.0, 100.0);
    if remaining > thresholds.amber_below {
        IconColor::Green
    } else if remaining >= thresholds.red_below {
        IconColor::Amber
    } else {
        IconColor::Red
    }
}

/// Return the more severe color of the windows, because either one can stop the user.
fn worst_window_color(reading: &Reading, thresholds: &ThresholdsConfig) -> IconColor {
    [&reading.five_hour, &reading.seven_day]
        .into_iter()
        .flatten()
        .map(|window| icon_color_for_utilization(window.utilization_pct, thresholds))
        .fold(IconColor::Green, IconColor::worst)
}

/// Compute the burn-rate [`Forecast`] for one allowance window from the time it was read.
///
/// The rate uses `observed_at` and not the current time, so an old reading keeps its
/// forecast while no new one arrives.
pub fn forecast_window(
    window: &UsageWindow,
    kind: AllowanceKind,
    observed_at: DateTime<Utc>,
    local_offset_minutes: i32,
) -> Forecast {
    window_forecast_and_tte(window, kind, observed_at, local_offset_minutes).1
}

/// Return `(Option<seconds_to_empty>, Forecast)` for one window, both from `observed_at`.
fn window_forecast_and_tte(
    window: &UsageWindow,
    kind: AllowanceKind,
    observed_at: DateTime<Utc>,
    local_offset_minutes: i32,
) -> (Option<f64>, Forecast) {
    let used = window.utilization_pct.clamp(0.0, 100.0);
    if used >= 100.0 {
        let empty_now = Forecast::EmptyAt {
            at: observed_at,
            label: "Empty now".to_string(),
        };
        return (Some(0.0), empty_now);
    }

    let Some(resets_at) = window.resets_at else {
        return (None, Forecast::Unavailable);
    };
    let time_to_reset = (resets_at.0 - observed_at).num_seconds() as f64;
    let total_duration = match kind {
        AllowanceKind::FiveHour => FIVE_HOUR_WINDOW_SECONDS,
        AllowanceKind::SevenDay => SEVEN_DAY_WINDOW_SECONDS,
    };
    let elapsed = total_duration - time_to_reset;
    if time_to_reset <= 0.0 || elapsed < total_duration * MIN_FORECAST_ELAPSED_FRACTION {
        return (None, Forecast::Unavailable);
    }
    if used <= 0.0 {
        return (None, Forecast::LastsUntilReset);
    }

    let burn_rate_per_sec = used / elapsed;
    let seconds_to_empty = (100.0 - used) / burn_rate_per_sec;
    if seconds_to_empty < time_to_reset {
        let at = observed_at + Duration::seconds(seconds_to_empty.round() as i64);
        let label = format_empty_at(at, observed_at, local_offset_minutes);
        (Some(seconds_to_empty), Forecast::EmptyAt { at, label })
    } else {
        (None, Forecast::LastsUntilReset)
    }
}

/// Forecast a window for display at `now`: once its reset has passed, an old reading
/// says nothing about the window that followed.
fn current_forecast_and_tte(
    window: &UsageWindow,
    kind: AllowanceKind,
    observed_at: ObservedAt,
    ctx: ProviderViewContext<'_>,
) -> (Option<f64>, Forecast) {
    if window.resets_at.is_some_and(|reset| reset.0 <= ctx.now) {
        return (None, Forecast::Unavailable);
    }
    window_forecast_and_tte(window, kind, observed_at.0, ctx.local_offset_minutes)
}

/// Write the local time a window runs out, with its weekday when that is not the day of
/// the reading.
fn format_empty_at(
    at: DateTime<Utc>,
    observed_at: DateTime<Utc>,
    local_offset_minutes: i32,
) -> String {
    let offset = Duration::minutes(i64::from(local_offset_minutes));
    let local_at = at + offset;
    if local_at.date_naive() == (observed_at + offset).date_naive() {
        format!("Empty at {}", local_at.format("%H:%M"))
    } else {
        format!("Empty {}", local_at.format("%a %H:%M"))
    }
}

/// Extra context needed to project one provider's reading into a [`ProviderView`].
#[derive(Debug, Clone, Copy)]
pub struct ProviderViewContext<'a> {
    pub config: &'a Config,
    pub last_good: Option<&'a Reading>,
    pub refresh_exhausted: bool,
    pub retry_after_at: Option<DateTime<Utc>>,
    pub now: DateTime<Utc>,
    pub local_offset_minutes: i32,
}

/// Build the single cleaned [`ProviderView`] shared by every UI surface.
pub fn build_provider_view(raw_reading: &Reading, ctx: ProviderViewContext<'_>) -> ProviderView {
    let reading = clean_reading(raw_reading);

    if reading.error == Some(FetchError::RateLimited)
        && let Some(last_good_raw) = ctx.last_good
    {
        let last_good = clean_reading(last_good_raw);
        if let Some(headline) = headline_window(&last_good) {
            return build_usable_view(&last_good, headline, ctx, true);
        }
    }

    if reading.error.is_none()
        && let Some(headline) = headline_window(&reading)
    {
        return build_usable_view(&reading, headline, ctx, false);
    }

    build_error_view(&reading, ctx)
}

/// Build a loading placeholder [`ProviderView`] before a provider's first fetch arrives.
pub fn build_loading_provider_view(provider: ProviderId, now: DateTime<Utc>) -> ProviderView {
    ProviderView {
        provider,
        icon_color: IconColor::Grey,
        five_hour: empty_window_view(AllowanceKind::FiveHour),
        seven_day: empty_window_view(AllowanceKind::SevenDay),
        is_stale: false,
        limiting_window: None,
        limiting_remaining_pct: None,
        forecast: Forecast::Unavailable,
        taskbar_text: LOADING_TASKBAR_TEXT.to_string(),
        tray_line: LOADING_TASKBAR_TEXT.to_string(),
        tooltip: LOADING_TOOLTIP.to_string(),
        menu_status_line: "Loading…".to_string(),
        error_summary: None,
        retry_after_at: None,
        last_updated_label: "Not updated yet".to_string(),
        observed_at: Some(ObservedAt(now)),
    }
}

/// Combine enabled provider views into one [`TrayView`], and say in its tooltip when the
/// taskbar label cannot be shown.
pub fn build_tray_view(
    views: &[ProviderView],
    surface_failures: &HashMap<SurfaceId, SurfaceFailureReason>,
) -> TrayView {
    if views.is_empty() {
        return TrayView {
            icon_color: IconColor::Grey,
            badge_remaining_pct: None,
            tooltip: clamp_tooltip(NO_PROVIDER_TOOLTIP, MAX_TRAY_TOOLTIP_CHARS),
            status_lines: vec![NO_PROVIDER_MENU_STATUS.to_string()],
        };
    }

    let icon_color = views
        .iter()
        .map(|v| v.icon_color)
        .fold(IconColor::Green, IconColor::worst);

    let badge_remaining_pct = views
        .iter()
        .filter_map(|v| {
            let rem = v.limiting_remaining_pct?;
            let rank = match &v.forecast {
                Forecast::EmptyAt { at, .. } => (0u8, at.timestamp(), rem),
                Forecast::LastsUntilReset | Forecast::Unavailable => (1u8, i64::MAX, rem),
            };
            Some((rank, rem))
        })
        .min_by_key(|(rank, _)| *rank)
        .map(|(_, rem)| rem);

    let raw_tooltip = views
        .iter()
        .map(|v| format!("{}  {}", v.provider.label(), v.tray_line))
        .collect::<Vec<_>>()
        .join("\n");

    let status_lines = views
        .iter()
        .map(|v| format!("{} — {}", v.provider.label(), v.menu_status_line))
        .collect();

    TrayView {
        icon_color,
        badge_remaining_pct,
        tooltip: tray_tooltip(&raw_tooltip, surface_failures.get(&SurfaceId::TaskbarLabel)),
        status_lines,
    }
}

/// Clamp the usage lines to the tooltip limit, keeping room for the taskbar failure line.
fn tray_tooltip(usage_lines: &str, taskbar_failure: Option<&SurfaceFailureReason>) -> String {
    let Some(failure) = taskbar_failure else {
        return clamp_tooltip(usage_lines, MAX_TRAY_TOOLTIP_CHARS);
    };
    let failure_line = clamp_tooltip(&failure.display_reason(), MAX_FAILURE_LINE_CHARS);
    let room = MAX_TRAY_TOOLTIP_CHARS - failure_line.chars().count() - 1;
    format!("{}\n{failure_line}", clamp_tooltip(usage_lines, room))
}

/// Combine enabled provider views into one stacked [`TaskbarLabelView`].
pub fn build_taskbar_label_view(views: &[ProviderView]) -> TaskbarLabelView {
    if views.is_empty() {
        return TaskbarLabelView {
            segments: Vec::new(),
            tooltip: NO_PROVIDER_TOOLTIP.to_string(),
        };
    }
    let segments = views
        .iter()
        .map(|v| LabelSegment {
            provider: v.provider,
            text: v.taskbar_text.clone(),
            is_stale: v.is_stale,
            color: v.icon_color,
        })
        .collect();
    let tooltip = views
        .iter()
        .map(|v| v.tooltip.as_str())
        .collect::<Vec<_>>()
        .join("\n\n");
    TaskbarLabelView { segments, tooltip }
}

/// Build the left-click [`UsageCardView`] for all enabled providers.
pub fn build_usage_card_view(
    views: Vec<ProviderView>,
    design: CardDesign,
    now: DateTime<Utc>,
) -> UsageCardView {
    UsageCardView {
        design,
        providers: views,
        generated_at: ObservedAt(now),
    }
}

/// Build the view of a reading with limits. `headline` is its [`headline_window`].
fn build_usable_view(
    reading: &Reading,
    headline: (AllowanceKind, &UsageWindow),
    ctx: ProviderViewContext<'_>,
    rate_limited: bool,
) -> ProviderView {
    let age_seconds = (ctx.now - reading.observed_at.0).num_seconds().max(0);
    let stale_limit = stale_threshold_seconds(ctx.config.polling.interval_seconds);
    let is_stale = (age_seconds as u64) > stale_limit;
    let elapsed_str = format_elapsed(age_seconds);

    let forecast_of = |window: Option<&UsageWindow>, kind| {
        window.map_or((None, Forecast::Unavailable), |window| {
            current_forecast_and_tte(window, kind, reading.observed_at, ctx)
        })
    };
    let (five_tte, five_forecast) =
        forecast_of(reading.five_hour.as_ref(), AllowanceKind::FiveHour);
    let (seven_tte, seven_forecast) =
        forecast_of(reading.seven_day.as_ref(), AllowanceKind::SevenDay);

    let mut five_view =
        build_window_view(AllowanceKind::FiveHour, reading.five_hour.as_ref(), ctx.now);
    let mut seven_view =
        build_window_view(AllowanceKind::SevenDay, reading.seven_day.as_ref(), ctx.now);

    let limiting_kind =
        choose_limiting_window(&five_view, five_tte, &seven_view, seven_tte, ctx.now);

    let (limiting_remaining_pct, forecast) = match limiting_kind {
        AllowanceKind::SevenDay => {
            seven_view.is_limiting = true;
            (seven_view.remaining_pct, seven_forecast)
        }
        AllowanceKind::FiveHour => {
            five_view.is_limiting = true;
            (five_view.remaining_pct, five_forecast)
        }
    };

    let (pct_str, compact_reset) = usage_text_parts(headline.1, ctx.now);
    let shown_items = ctx.config.taskbar.items(reading.provider);
    let taskbar_values = taskbar_row_values(reading, shown_items, ctx.now);
    let taskbar_text = join_taskbar_values(&taskbar_values, is_stale);
    let base_tray = format!("{pct_str} ({compact_reset})");
    let tray_line = match headline.0 {
        AllowanceKind::FiveHour => tray_line_with_week(&base_tray, reading.seven_day.as_ref()),
        AllowanceKind::SevenDay => format!("week {base_tray}"),
    };

    let mut lines = usage_tooltip_lines(reading, ctx.now);
    let (menu_status_line, error_summary, last_updated_label) = if rate_limited {
        lines.push(format!("Unable to fetch recent data ({elapsed_str} ago)"));
        (
            format!("Rate limited — last update {elapsed_str} ago"),
            Some("Rate limited — too many requests, will retry".to_string()),
            format!("Last seen {elapsed_str} ago"),
        )
    } else {
        lines.push(format_updated_line(reading.observed_at, ctx.now));
        let prefix = if is_stale { "Last seen" } else { "Updated" };
        (
            format!("Updated {elapsed_str} ago"),
            None,
            format!("{prefix} {elapsed_str} ago"),
        )
    };

    ProviderView {
        provider: reading.provider,
        icon_color: worst_window_color(reading, &ctx.config.thresholds),
        five_hour: five_view,
        seven_day: seven_view,
        is_stale,
        limiting_window: Some(limiting_kind),
        limiting_remaining_pct,
        forecast,
        taskbar_text,
        tray_line,
        tooltip: lines.join("\n"),
        menu_status_line,
        error_summary,
        retry_after_at: if rate_limited {
            ctx.retry_after_at
        } else {
            None
        },
        last_updated_label,
        observed_at: Some(reading.observed_at),
    }
}

fn build_error_view(reading: &Reading, ctx: ProviderViewContext<'_>) -> ProviderView {
    let age_seconds = (ctx.now - reading.observed_at.0).num_seconds().max(0);
    let elapsed_str = format_elapsed(age_seconds);
    let stale_limit = stale_threshold_seconds(ctx.config.polling.interval_seconds);
    let is_stale = (age_seconds as u64) > stale_limit;

    let (taskbar_text, menu_status_line, tooltip, error_summary) =
        if let Some(error) = reading.error {
            let row = error_display(error, reading.provider, &elapsed_str, ctx.refresh_exhausted);
            let tooltip = format!(
                "{}\n{}",
                row.tooltip_sentence,
                format_updated_line(reading.observed_at, ctx.now)
            );
            let menu = format!("{} — last update {elapsed_str} ago", row.menu_status_prefix);
            (
                row.short_taskbar_label.to_string(),
                menu,
                tooltip,
                Some(row.tooltip_sentence),
            )
        } else {
            let row = error_display(
                FetchError::NoData,
                reading.provider,
                &elapsed_str,
                ctx.refresh_exhausted,
            );
            let heading = provider_heading(reading.provider);
            let tooltip = format!(
                "{heading}\nNo usage data available\n{}",
                format_updated_line(reading.observed_at, ctx.now)
            );
            let menu = format!("Updated {elapsed_str} ago");
            (
                row.short_taskbar_label.to_string(),
                menu,
                tooltip,
                Some(row.tooltip_sentence),
            )
        };

    ProviderView {
        provider: reading.provider,
        icon_color: IconColor::Grey,
        five_hour: empty_window_view(AllowanceKind::FiveHour),
        seven_day: empty_window_view(AllowanceKind::SevenDay),
        is_stale,
        limiting_window: None,
        limiting_remaining_pct: None,
        forecast: Forecast::Unavailable,
        taskbar_text: taskbar_text.clone(),
        tray_line: taskbar_text,
        tooltip,
        menu_status_line,
        error_summary,
        retry_after_at: ctx.retry_after_at,
        last_updated_label: format!("Last seen {elapsed_str} ago"),
        observed_at: Some(reading.observed_at),
    }
}

fn empty_window_view(kind: AllowanceKind) -> WindowView {
    WindowView {
        kind,
        used_pct: None,
        remaining_pct: None,
        resets_at: None,
        reset_label: "Unavailable".to_string(),
        is_limiting: false,
    }
}

fn build_window_view(
    kind: AllowanceKind,
    window: Option<&UsageWindow>,
    now: DateTime<Utc>,
) -> WindowView {
    let Some(w) = window else {
        return empty_window_view(kind);
    };
    let used = w.utilization_pct.clamp(0.0, 100.0);
    let remaining = remaining_pct_floor(used);
    let reset_label = if window_not_started(w) {
        "Not started".to_string()
    } else {
        match w.resets_at {
            None => "Reset unknown".to_string(),
            Some(r) if r.0 <= now => "Reset pending".to_string(),
            Some(r) => format!(
                "{RESET_LABEL_PREFIX}{}",
                format_countdown_long(Some(r), now)
            ),
        }
    };

    WindowView {
        kind,
        used_pct: Some(used),
        remaining_pct: Some(remaining),
        resets_at: w.resets_at,
        reset_label,
        is_limiting: false,
    }
}

/// Return the window that stops the user first. At least one window must exist.
fn choose_limiting_window(
    five: &WindowView,
    five_tte: Option<f64>,
    seven: &WindowView,
    seven_tte: Option<f64>,
    now: DateTime<Utc>,
) -> AllowanceKind {
    let Some(five_rem) = five.remaining_pct else {
        return AllowanceKind::SevenDay;
    };
    let Some(seven_rem) = seven.remaining_pct else {
        return AllowanceKind::FiveHour;
    };

    match (five_tte, seven_tte) {
        (Some(a), Some(b)) => {
            if b < a {
                AllowanceKind::SevenDay
            } else {
                AllowanceKind::FiveHour
            }
        }
        (Some(_), None) => AllowanceKind::FiveHour,
        (None, Some(_)) => AllowanceKind::SevenDay,
        (None, None) => {
            if seven_rem < five_rem {
                AllowanceKind::SevenDay
            } else if five_rem < seven_rem {
                AllowanceKind::FiveHour
            } else {
                let five_left = five
                    .resets_at
                    .map(|r| (r.0 - now).num_seconds())
                    .unwrap_or(i64::MAX);
                let seven_left = seven
                    .resets_at
                    .map(|r| (r.0 - now).num_seconds())
                    .unwrap_or(i64::MAX);
                if seven_left < five_left {
                    AllowanceKind::SevenDay
                } else {
                    AllowanceKind::FiveHour
                }
            }
        }
    }
}

fn usage_text_parts(window: &UsageWindow, now: DateTime<Utc>) -> (String, String) {
    if window_not_started(window) {
        return ("100%".to_string(), "not started".to_string());
    }
    let rem = remaining_pct_floor(window.utilization_pct);
    (
        format!("{rem}%"),
        format_countdown_compact(window.resets_at, now),
    )
}

/// Write the chosen values of one taskbar row. The list is empty when the reading has no limits.
pub fn taskbar_row_values(
    reading: &Reading,
    items: &[TaskbarItem],
    now: DateTime<Utc>,
) -> Vec<(TaskbarItem, String)> {
    let values = taskbar_values(reading, items, now);
    if !values.is_empty() {
        return values;
    }
    // The account has none of the chosen values, so the row shows the limit it has.
    let Some((kind, window)) = headline_window(reading) else {
        return values;
    };
    let (left, reset) = usage_text_parts(window, now);
    let (left_item, reset_item) = match kind {
        AllowanceKind::FiveHour => (TaskbarItem::FiveHourLeft, TaskbarItem::FiveHourReset),
        AllowanceKind::SevenDay => (TaskbarItem::WeekLeft, TaskbarItem::WeekReset),
    };
    vec![(left_item, left), (reset_item, format!("({reset})"))]
}

/// Write one value of the taskbar label on its own, or `None` when the account does not have it.
pub fn taskbar_item_text(
    reading: &Reading,
    item: TaskbarItem,
    now: DateTime<Utc>,
) -> Option<String> {
    let window = match item {
        TaskbarItem::FiveHourLeft | TaskbarItem::FiveHourReset => &reading.five_hour,
        TaskbarItem::WeekLeft | TaskbarItem::WeekReset => &reading.seven_day,
    };
    let (left, reset) = usage_text_parts(window.as_ref()?, now);
    Some(match item {
        TaskbarItem::FiveHourLeft | TaskbarItem::WeekLeft => left,
        TaskbarItem::FiveHourReset | TaskbarItem::WeekReset => reset,
    })
}

/// Write the chosen values of one taskbar row, without those that the account does not have.
///
/// Weekly values say "week". A reset time directly after the percentage of its own window is
/// in parentheses and needs no name.
fn taskbar_values(
    reading: &Reading,
    items: &[TaskbarItem],
    now: DateTime<Utc>,
) -> Vec<(TaskbarItem, String)> {
    let mut values = Vec::with_capacity(items.len());
    let mut previous = None;
    for &item in items {
        let Some(text) = taskbar_item_text(reading, item, now) else {
            continue;
        };
        let text = match (previous, item) {
            (Some(TaskbarItem::FiveHourLeft), TaskbarItem::FiveHourReset)
            | (Some(TaskbarItem::WeekLeft), TaskbarItem::WeekReset) => format!("({text})"),
            (_, TaskbarItem::FiveHourLeft | TaskbarItem::FiveHourReset) => text,
            (_, TaskbarItem::WeekLeft | TaskbarItem::WeekReset) => format!("week {text}"),
        };
        values.push((item, text));
        previous = Some(item);
    }
    values
}

/// Join the values of one taskbar row, and mark an old reading after the first value.
fn join_taskbar_values(values: &[(TaskbarItem, String)], is_stale: bool) -> String {
    let mut text = String::new();
    for (index, (_, value)) in values.iter().enumerate() {
        if index > 0 {
            text.push_str(if value.starts_with('(') { " " } else { " · " });
        }
        text.push_str(value);
        if index == 0 && is_stale {
            text.push_str(" *");
        }
    }
    text
}

fn tray_line_with_week(five_hour_text: &str, seven_day: Option<&UsageWindow>) -> String {
    let Some(week) = seven_day else {
        return five_hour_text.to_string();
    };
    if window_not_started(week) {
        return five_hour_text.to_string();
    }
    let week_remaining = remaining_pct_floor(week.utilization_pct);
    format!("{five_hour_text} · week {week_remaining}%")
}

fn usage_tooltip_lines(reading: &Reading, now: DateTime<Utc>) -> Vec<String> {
    let heading = provider_heading(reading.provider).to_string();
    if let Some(seven) = &reading.seven_day
        && window_not_started(seven)
    {
        return vec![
            heading,
            "Week: send a message to start the session".to_string(),
        ];
    }

    let mut lines = vec![heading];
    if let Some(five) = &reading.five_hour {
        lines.push(if window_not_started(five) {
            "5h: send a message to start the session".to_string()
        } else {
            let five_rem = remaining_pct_floor(five.utilization_pct);
            let five_reset = format_countdown_long(five.resets_at, now);
            format!("5h:   {five_rem}% left · resets in {five_reset}")
        });
    }
    if let Some(seven) = &reading.seven_day {
        let week_rem = remaining_pct_floor(seven.utilization_pct);
        let week_reset = format_countdown_long(seven.resets_at, now);
        lines.push(format!("Week: {week_rem}% left · resets in {week_reset}"));
    }
    lines
}
