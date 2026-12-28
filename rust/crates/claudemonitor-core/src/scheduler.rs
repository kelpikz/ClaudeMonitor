//! Per-provider polling schedule and HTTP 429 backoff state machine.

use std::collections::BTreeMap;

use chrono::{DateTime, Duration, Utc};

use crate::models::{FetchError, ProviderId, Reading};
use crate::time::NextPollAt;

/// Seconds subtracted from a backed-off interval on each HTTP 200 recovery.
pub const RECOVERY_STEP_SECONDS: u64 = 5;
/// Multiplier applied to the current interval on a headerless HTTP 429.
pub const BACKOFF_FACTOR: u64 = 2;
/// Maximum interval reached by headerless exponential backoff (unless baseline is larger).
pub const BACKOFF_CAP_SECONDS: u64 = 600;
/// Longest `Retry-After` wait honored; a larger server value is a mistake (24 hours).
pub const MAX_RETRY_AFTER_SECONDS: u64 = 86_400;

/// Independent polling and rate-limit state for one provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderSchedule {
    baseline_seconds: u64,
    current_interval_seconds: u64,
    next_poll_at: Option<NextPollAt>,
    retry_after_until: Option<DateTime<Utc>>,
    in_flight: bool,
}

impl ProviderSchedule {
    /// Create a fresh schedule due immediately using `baseline_seconds`.
    pub fn new(baseline_seconds: u64) -> Self {
        let baseline = baseline_seconds.max(1);
        Self {
            baseline_seconds: baseline,
            current_interval_seconds: baseline,
            next_poll_at: None,
            retry_after_until: None,
            in_flight: false,
        }
    }

    /// Update the baseline poll interval and reset any exponential backoff to it.
    ///
    /// A pending poll further away than the new interval moves earlier, but never to a
    /// time inside an active `Retry-After` wait.
    pub fn set_baseline(&mut self, baseline_seconds: u64, now: DateTime<Utc>) {
        let baseline = baseline_seconds.max(1);
        self.baseline_seconds = baseline;
        self.current_interval_seconds = baseline;

        let earliest = self.next_poll_after(baseline, now);
        if self.next_poll_at.is_some_and(|due| due > earliest) {
            self.next_poll_at = Some(earliest);
        }
    }

    /// Return the time `wait_seconds` from `now`, or the end of the `Retry-After` wait if later.
    fn next_poll_after(&self, wait_seconds: u64, now: DateTime<Utc>) -> NextPollAt {
        let due = now + Duration::seconds(wait_seconds as i64);
        NextPollAt(self.retry_after_until.map_or(due, |until| due.max(until)))
    }

    /// Return the current interval in seconds between polls.
    pub fn current_interval_seconds(&self) -> u64 {
        self.current_interval_seconds
    }

    /// Return when the next poll is due, if scheduled.
    pub fn next_poll_at(&self) -> Option<NextPollAt> {
        self.next_poll_at
    }

    /// Return the active `Retry-After` deadline, if any.
    pub fn retry_after_until(&self) -> Option<DateTime<Utc>> {
        self.retry_after_until
    }

    /// Return whether a fetch is currently in flight for this provider.
    pub fn in_flight(&self) -> bool {
        self.in_flight
    }

    /// Return whether an explicit `Retry-After` wait is currently active.
    pub fn is_in_retry_after(&self, now: DateTime<Utc>) -> bool {
        self.retry_after_until.is_some_and(|until| now < until)
    }

    /// Return whether this provider is due for an automatic poll at `now`.
    pub fn is_due(&self, now: DateTime<Utc>) -> bool {
        !self.in_flight && self.next_poll_at.is_none_or(|due| now >= due.0)
    }

    /// Mark a fetch as started, returning `false` if one is already in flight.
    pub fn mark_started(&mut self) -> bool {
        if self.in_flight {
            return false;
        }
        self.in_flight = true;
        true
    }

    /// Request an immediate user-initiated refresh, honoring active `Retry-After`
    /// waits and preventing duplicate in-flight fetches.
    pub fn request_user_refresh(&mut self, now: DateTime<Utc>) -> bool {
        if self.in_flight || self.is_in_retry_after(now) {
            return false;
        }
        self.in_flight = true;
        true
    }

    /// Record a completed reading, update backoff, and schedule the next poll.
    /// Returns the seconds until that poll.
    ///
    /// A `Retry-After` header delays one poll only. It does not change the interval, so
    /// the first success after it returns to the normal rate.
    pub fn on_reading(&mut self, reading: &Reading, now: DateTime<Utc>) -> u64 {
        self.in_flight = false;

        let is_rate_limited =
            reading.status_code == Some(429) || reading.error == Some(FetchError::RateLimited);
        let is_ok_200 = reading.error.is_none() && reading.status_code.unwrap_or(200) == 200;

        self.retry_after_until = None;
        let mut wait = self.current_interval_seconds;
        if is_rate_limited {
            if let Some(retry_after) = reading.retry_after_seconds.filter(|&s| s > 0) {
                let clamped = retry_after.min(MAX_RETRY_AFTER_SECONDS);
                self.retry_after_until = Some(now + Duration::seconds(clamped as i64));
                wait = self.baseline_seconds;
            } else {
                let cap = BACKOFF_CAP_SECONDS.max(self.baseline_seconds);
                self.current_interval_seconds = self
                    .current_interval_seconds
                    .saturating_mul(BACKOFF_FACTOR)
                    .min(cap)
                    .max(self.baseline_seconds);
                wait = self.current_interval_seconds;
            }
        } else if is_ok_200 {
            self.current_interval_seconds = self
                .current_interval_seconds
                .saturating_sub(RECOVERY_STEP_SECONDS)
                .max(self.baseline_seconds);
            wait = self.current_interval_seconds;
        }

        let next = self.next_poll_after(wait, now);
        self.next_poll_at = Some(next);
        (next.0 - now).num_seconds().unsigned_abs()
    }
}

/// Collection of independent schedules keyed by [`ProviderId`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PollScheduler {
    schedules: BTreeMap<ProviderId, ProviderSchedule>,
}

impl PollScheduler {
    /// Create independent schedules for every supported provider.
    pub fn new(baseline_seconds: u64) -> Self {
        let mut schedules = BTreeMap::new();
        for provider in ProviderId::ALL {
            schedules.insert(provider, ProviderSchedule::new(baseline_seconds));
        }
        Self { schedules }
    }

    /// Update the baseline interval across every provider and move later polls earlier.
    pub fn set_baseline(&mut self, baseline_seconds: u64, now: DateTime<Utc>) {
        for schedule in self.schedules.values_mut() {
            schedule.set_baseline(baseline_seconds, now);
        }
    }

    /// Return a reference to one provider's schedule.
    pub fn get(&self, provider: ProviderId) -> &ProviderSchedule {
        self.schedules
            .get(&provider)
            .expect("all providers initialized in PollScheduler")
    }

    /// Return a mutable reference to one provider's schedule.
    pub fn get_mut(&mut self, provider: ProviderId) -> &mut ProviderSchedule {
        self.schedules
            .get_mut(&provider)
            .expect("all providers initialized in PollScheduler")
    }

    /// Return all enabled providers due for a poll at `now` in canonical order.
    pub fn due_providers<F>(&self, is_enabled: F, now: DateTime<Utc>) -> Vec<ProviderId>
    where
        F: Fn(ProviderId) -> bool,
    {
        ProviderId::ALL
            .into_iter()
            .filter(|&p| is_enabled(p) && self.get(p).is_due(now))
            .collect()
    }

    /// Return the earliest scheduled `NextPollAt` across enabled providers.
    pub fn earliest_next_poll<F>(&self, is_enabled: F) -> Option<NextPollAt>
    where
        F: Fn(ProviderId) -> bool,
    {
        ProviderId::ALL
            .into_iter()
            .filter(|&p| is_enabled(p))
            .filter_map(|p| self.get(p).next_poll_at())
            .min()
    }
}
