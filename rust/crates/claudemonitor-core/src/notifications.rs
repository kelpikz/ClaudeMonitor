//! Desktop notification tracking for low-allowance crossings, resets, and quiet hours.

use std::collections::BTreeMap;

use chrono::{DateTime, Duration, Utc};

use crate::config::AlertsConfig;
use crate::models::{AllowanceKind, NotificationEvent, ProviderId, Reading};
use crate::time::ResetsAt;
use crate::view::{headline_window, remaining_pct_floor};

/// Minimum remaining-percentage jump considered a window reset without a passed reset time.
const SHARP_RESET_JUMP_PCT: f64 = 25.0;
/// Reset timestamp jitter tolerated without counting as a new window.
const RESET_JITTER_SECONDS: i64 = 60;

/// Parse a 24-hour `"HH:MM"` or `"H:MM"` string into `(hour, minute)`.
pub fn parse_hhmm(value: &str) -> Option<(u8, u8)> {
    let (h_str, m_str) = value.trim().split_once(':')?;
    let is_number = |part: &str| part.bytes().all(|byte| byte.is_ascii_digit());
    if !(1..=2).contains(&h_str.len()) || m_str.len() != 2 {
        return None;
    }
    if !is_number(h_str) || !is_number(m_str) {
        return None;
    }
    let hour: u8 = h_str.parse().ok()?;
    let minute: u8 = m_str.parse().ok()?;
    (hour <= 23 && minute <= 59).then_some((hour, minute))
}

/// Return whether `local_hm` falls within the configured quiet-hours interval.
///
/// Supports both daytime spans (e.g. `13:00`–`15:00`) and overnight spans
/// wrapping midnight (e.g. `22:00`–`08:00`).
pub fn is_in_quiet_hours(local_hm: (u8, u8), alerts: &AlertsConfig) -> bool {
    if !alerts.quiet_hours_enabled {
        return false;
    }
    let (Some(start), Some(end)) = (
        parse_hhmm(&alerts.quiet_hours_start),
        parse_hhmm(&alerts.quiet_hours_end),
    ) else {
        return false;
    };
    let now_min = u16::from(local_hm.0) * 60 + u16::from(local_hm.1);
    let start_min = u16::from(start.0) * 60 + u16::from(start.1);
    let end_min = u16::from(end.0) * 60 + u16::from(end.1);
    if start_min == end_min {
        return false;
    }
    if start_min < end_min {
        now_min >= start_min && now_min < end_min
    } else {
        now_min >= start_min || now_min < end_min
    }
}

#[derive(Debug, Clone, Default)]
struct WindowAlertState {
    previous_remaining: Option<f64>,
    previous_resets_at: Option<ResetsAt>,
    had_active_usage: bool,
}

/// Return the name of a window at the start of a sentence and inside a title.
fn window_names(kind: AllowanceKind) -> (&'static str, &'static str) {
    match kind {
        AllowanceKind::FiveHour => ("5h", "5h"),
        AllowanceKind::SevenDay => ("Weekly", "weekly"),
    }
}

/// Stateful tracker that emits desktop notifications on threshold
/// downward crossings and window resets while respecting quiet hours.
///
/// Each window has its own baseline, so a change from one window to the other is no alert.
#[derive(Debug, Clone, Default)]
pub struct NotificationTracker {
    windows: BTreeMap<(ProviderId, AllowanceKind), WindowAlertState>,
}

impl NotificationTracker {
    /// Create a new tracker with no initial baselines.
    pub fn new() -> Self {
        Self::default()
    }

    /// Drop the baselines of `provider`, so its next healthy reading starts a new one.
    pub fn forget(&mut self, provider: ProviderId) {
        self.windows.retain(|(owner, _), _| *owner != provider);
    }

    /// Evaluate `reading` and emit any notifications warranted at `local_hm`.
    ///
    /// - Failed or missing-window readings preserve the existing baseline.
    /// - The first healthy reading establishes the baseline without notifying.
    /// - During quiet hours, baselines still advance so stale crossings never fire later.
    pub fn check(
        &mut self,
        reading: &Reading,
        alerts: &AlertsConfig,
        local_hm: (u8, u8),
    ) -> Vec<NotificationEvent> {
        if reading.error.is_some() {
            return Vec::new();
        }
        let Some((kind, window)) = headline_window(reading) else {
            return Vec::new();
        };
        if !window.utilization_pct.is_finite() {
            return Vec::new();
        }

        let used = window.utilization_pct.clamp(0.0, 100.0);
        let current_remaining = (100.0 - used).clamp(0.0, 100.0);
        let shown_remaining = remaining_pct_floor(used);
        let (sentence_name, title_name) = window_names(kind);
        let state = self.windows.entry((reading.provider, kind)).or_default();

        let Some(prev_remaining) = state.previous_remaining else {
            state.previous_remaining = Some(current_remaining);
            state.previous_resets_at = window.resets_at;
            state.had_active_usage = used > 0.0;
            return Vec::new();
        };

        let mut events = Vec::new();

        for &threshold in &alerts.low_thresholds {
            let bound = f64::from(threshold);
            if prev_remaining > bound && current_remaining <= bound {
                events.push(NotificationEvent {
                    provider: reading.provider,
                    title: format!("{} usage below {threshold}%", reading.provider.label()),
                    body: format!("{sentence_name} usage has {shown_remaining}% remaining."),
                });
            }
        }

        if alerts.reset_alerts
            && detect_window_reset(
                state.had_active_usage,
                prev_remaining,
                state.previous_resets_at,
                current_remaining,
                window.resets_at,
                reading.observed_at.0,
            )
        {
            events.push(NotificationEvent {
                provider: reading.provider,
                title: format!("{} {title_name} window reset", reading.provider.label()),
                body: format!("{sentence_name} allowance is back to {shown_remaining}% remaining."),
            });
        }

        state.previous_remaining = Some(current_remaining);
        state.previous_resets_at = window.resets_at;
        state.had_active_usage = used > 0.0;

        if is_in_quiet_hours(local_hm, alerts) {
            return Vec::new();
        }
        events
    }
}

/// Tell whether the used window ended between the previous reading and this one.
///
/// The proof is the old reset time: it has passed, and a later one (or an idle window)
/// replaced it. The new usage does not matter, because the new window can already be in
/// use. A sharp jump back to nearly full covers a reset that came early.
fn detect_window_reset(
    had_active_usage: bool,
    prev_remaining: f64,
    prev_resets_at: Option<ResetsAt>,
    current_remaining: f64,
    current_resets_at: Option<ResetsAt>,
    observed_at: DateTime<Utc>,
) -> bool {
    if !had_active_usage {
        return false;
    }
    let window_ended = prev_resets_at.is_some_and(|old| {
        old.0 <= observed_at
            && match current_resets_at {
                Some(new) => new.0 - old.0 > Duration::seconds(RESET_JITTER_SECONDS),
                None => current_remaining >= 99.5,
            }
    });
    let sharp_jump =
        (current_remaining - prev_remaining) >= SHARP_RESET_JUMP_PCT && current_remaining >= 90.0;
    window_ended || sharp_jump
}
