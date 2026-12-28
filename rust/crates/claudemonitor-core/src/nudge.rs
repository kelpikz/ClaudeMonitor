//! Unified automatic CLI nudge state machine for both providers.

use chrono::{DateTime, Duration, Utc};

use crate::config::ProviderConfig;
use crate::models::{FetchError, NudgeReason, Reading};
use crate::time::{ResetsAt, RunEndedAt};

/// Consecutive failed nudge attempts before the circuit breaker opens.
pub const MAX_CONSECUTIVE_FAILURES: u32 = 3;

/// Determine whether a reading warrants a CLI nudge, and why.
///
/// Triggers on [`FetchError::TokenExpired`] (`RenewToken`), or on a healthy `0%`
/// five-hour window (`WakeSession`), whether or not it shows a reset time. A window that
/// a run already started is left alone by [`NudgeStateMachine`], not by this rule.
pub fn nudge_reason(reading: &Reading) -> Option<NudgeReason> {
    if let Some(error) = reading.error {
        return (error == FetchError::TokenExpired).then_some(NudgeReason::RenewToken);
    }
    let window = reading.five_hour.as_ref()?;
    if window.utilization_pct > 0.0 {
        return None;
    }
    Some(NudgeReason::WakeSession)
}

/// Return the 5h window's reset time when it lies strictly after the reading's timestamp.
pub fn future_reset_time(reading: &Reading) -> Option<ResetsAt> {
    let resets_at = reading.five_hour.as_ref()?.resets_at?;
    (resets_at.0 > reading.observed_at.0).then_some(resets_at)
}

/// Pure per-provider state machine governing automatic token renewals and session wakes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NudgeStateMachine {
    max_consecutive_failures: u32,
    consecutive_failures: u32,
    last_attempt_at: Option<DateTime<Utc>>,
    awaiting_renewal_confirmation: bool,
    woken_at: Option<RunEndedAt>,
    window_ends_at: Option<ResetsAt>,
    in_flight: bool,
    active_reason: Option<NudgeReason>,
}

impl Default for NudgeStateMachine {
    fn default() -> Self {
        Self::new()
    }
}

impl NudgeStateMachine {
    /// Create a fresh nudger with the default 3-failure circuit breaker.
    pub fn new() -> Self {
        Self::with_max_failures(MAX_CONSECUTIVE_FAILURES)
    }

    /// Create a nudger with a custom consecutive-failure limit.
    pub fn with_max_failures(max_consecutive_failures: u32) -> Self {
        Self {
            max_consecutive_failures: max_consecutive_failures.max(1),
            consecutive_failures: 0,
            last_attempt_at: None,
            awaiting_renewal_confirmation: false,
            woken_at: None,
            window_ends_at: None,
            in_flight: false,
            active_reason: None,
        }
    }

    /// Return whether repeated failures have tripped the circuit breaker.
    pub fn is_exhausted(&self) -> bool {
        self.consecutive_failures >= self.max_consecutive_failures
    }

    /// Return the current consecutive failure count.
    pub fn consecutive_failures(&self) -> u32 {
        self.consecutive_failures
    }

    /// Return whether a CLI run (auto or manual) is currently in flight for this provider.
    pub fn is_in_flight(&self) -> bool {
        self.in_flight
    }

    /// Acquire the in-flight slot for a manual CLI run, returning `false` if already busy.
    pub fn try_start_manual(&mut self) -> bool {
        if self.in_flight {
            return false;
        }
        self.in_flight = true;
        true
    }

    /// Evaluate a newly fetched reading, update proof/breaker state, and optionally
    /// start an automatic nudge.
    ///
    /// A reading taken before the last successful run ended says nothing about that run,
    /// so it is ignored.
    pub fn evaluate(
        &mut self,
        reading: &Reading,
        cfg: &ProviderConfig,
        now: DateTime<Utc>,
    ) -> Option<NudgeReason> {
        if self.predates_last_run(reading) {
            return None;
        }
        let reason = nudge_reason(reading);
        if reading.error.is_none() && reason.is_none() {
            self.consecutive_failures = 0;
        }
        self.judge_last_renewal(reading, reason);
        self.judge_last_wake(reading, cfg.cooldown_seconds, now);

        let reason = reason?;
        if reason == NudgeReason::WakeSession && self.window_left_alone(reading.observed_at.0) {
            return None;
        }
        if !allows_reason(cfg, reason) {
            return None;
        }
        if self.is_exhausted() || self.within_cooldown(cfg.cooldown_seconds, now) {
            return None;
        }
        if self.in_flight {
            return None;
        }

        self.in_flight = true;
        self.last_attempt_at = Some(now);
        self.active_reason = Some(reason);
        Some(reason)
    }

    /// Record completion of an automatic or manual CLI run.
    pub fn on_nudge_finished(&mut self, manual: bool, succeeded: bool, finished_at: RunEndedAt) {
        self.in_flight = false;
        let reason = self.active_reason.take();
        if manual {
            return;
        }
        if succeeded {
            self.woken_at = Some(finished_at);
            self.window_ends_at = None;
            if reason == Some(NudgeReason::RenewToken) {
                self.awaiting_renewal_confirmation = true;
            }
        } else {
            self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        }
    }

    fn predates_last_run(&self, reading: &Reading) -> bool {
        self.woken_at
            .is_some_and(|ended| reading.observed_at.0 < ended.0)
    }

    fn judge_last_renewal(&mut self, reading: &Reading, reason: Option<NudgeReason>) {
        if !self.awaiting_renewal_confirmation {
            return;
        }
        if reason == Some(NudgeReason::RenewToken) {
            self.awaiting_renewal_confirmation = false;
            self.woken_at = None;
            self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        } else if reading.error.is_none() {
            self.awaiting_renewal_confirmation = false;
            self.consecutive_failures = 0;
        }
    }

    fn judge_last_wake(&mut self, reading: &Reading, grace_seconds: u64, now: DateTime<Utc>) {
        let Some(woken_at) = self.woken_at else {
            return;
        };
        if self.window_ends_at.is_some() {
            return;
        }
        if let Some(window_end) = future_reset_time(reading) {
            self.window_ends_at = Some(window_end);
            self.consecutive_failures = 0;
            return;
        }
        if reading
            .five_hour
            .as_ref()
            .is_some_and(|w| w.utilization_pct > 0.0)
        {
            self.woken_at = None;
            self.consecutive_failures = 0;
            return;
        }
        if reading.error.is_some() || now - woken_at.0 < Duration::seconds(grace_seconds as i64) {
            return;
        }
        self.woken_at = None;
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
    }

    fn window_left_alone(&mut self, observed_at: DateTime<Utc>) -> bool {
        if self.woken_at.is_none() {
            return false;
        }
        match self.window_ends_at {
            None => true,
            Some(end) if observed_at < end.0 => true,
            Some(_) => {
                self.woken_at = None;
                self.window_ends_at = None;
                false
            }
        }
    }

    fn within_cooldown(&self, cooldown_seconds: u64, now: DateTime<Utc>) -> bool {
        self.last_attempt_at
            .is_some_and(|last| now - last < Duration::seconds(cooldown_seconds as i64))
    }
}

fn allows_reason(cfg: &ProviderConfig, reason: NudgeReason) -> bool {
    match reason {
        NudgeReason::RenewToken => cfg.renew_token,
        NudgeReason::WakeSession => cfg.wake_session,
    }
}
