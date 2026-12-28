//! Dedicated condition-variable scheduler thread that posts `Msg::Due` and `Msg::StaleCheck`
//! without busy-polling.

use std::collections::BTreeMap;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration as StdDuration, Instant};

use chrono::{DateTime, Utc};
use claudemonitor_core::models::ProviderId;
use claudemonitor_core::state::{AppState, Msg};
use claudemonitor_core::time::Clock;

use crate::inbox::Inbox;

/// Default interval between periodic staleness checks (60 seconds).
pub const DEFAULT_STALE_TICK: StdDuration = StdDuration::from_secs(60);

/// Compute the active next-poll deadline for each enabled provider that is not currently in flight.
pub fn poll_deadlines(state: &AppState, now: DateTime<Utc>) -> BTreeMap<ProviderId, DateTime<Utc>> {
    let mut map = BTreeMap::new();
    for provider in ProviderId::ALL {
        if !state.config.provider(provider).enabled {
            continue;
        }
        let sched = state.scheduler.get(provider);
        if sched.in_flight() {
            continue;
        }
        if let Some(next) = sched.next_poll_at() {
            let effective = match sched.retry_after_until() {
                Some(retry) if retry > next.0 => retry,
                _ => next.0,
            };
            let _ = now;
            map.insert(provider, effective);
        }
    }
    map
}

struct TimerShared {
    deadlines: BTreeMap<ProviderId, DateTime<Utc>>,
    stopped: bool,
    /// When a stale check asked for by [`TimerHandle`] is due.
    early_stale: Option<Instant>,
}

type SharedTimer = Arc<(Mutex<TimerShared>, Condvar)>;

/// Handle that asks a running [`ScheduleTimer`] for an earlier stale check.
#[derive(Clone)]
pub struct TimerHandle {
    shared: SharedTimer,
}

impl TimerHandle {
    /// Post one `Msg::StaleCheck` after `delay`. A new call before that restarts the delay,
    /// so many calls in a row give one message.
    pub fn request_stale_check(&self, delay: StdDuration) {
        let (lock, cvar) = &*self.shared;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        guard.early_stale = Some(Instant::now() + delay);
        cvar.notify_one();
    }
}

/// Background timer thread waking strictly at the earliest provider deadline or stale tick.
pub struct ScheduleTimer {
    shared: SharedTimer,
    handle: Option<JoinHandle<()>>,
}

impl ScheduleTimer {
    /// Start the timer thread posting into `inbox` using `clock` and `stale_interval`.
    pub fn start(inbox: Inbox, clock: Arc<dyn Clock>, stale_interval: StdDuration) -> Self {
        let shared = Arc::new((
            Mutex::new(TimerShared {
                deadlines: BTreeMap::new(),
                stopped: false,
                early_stale: None,
            }),
            Condvar::new(),
        ));
        let thread_shared = Arc::clone(&shared);
        let handle = thread::Builder::new()
            .name("claudemonitor-timer".to_string())
            .spawn(move || timer_loop(thread_shared, inbox, clock, stale_interval))
            .expect("spawn timer thread");

        Self {
            shared,
            handle: Some(handle),
        }
    }

    /// Return a handle that can outlive a borrow of the timer.
    pub fn handle(&self) -> TimerHandle {
        TimerHandle {
            shared: Arc::clone(&self.shared),
        }
    }

    /// Replace the map of pending provider deadlines and wake the timer thread to recompute sleep.
    pub fn set_deadlines(&self, deadlines: BTreeMap<ProviderId, DateTime<Utc>>) {
        let (lock, cvar) = &*self.shared;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        guard.deadlines = deadlines;
        cvar.notify_one();
    }

    /// Signal the timer thread to exit and wait for it to finish.
    pub fn stop(&mut self) {
        {
            let (lock, cvar) = &*self.shared;
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            guard.stopped = true;
            cvar.notify_one();
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for ScheduleTimer {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Main loop of the dedicated timer thread.
fn timer_loop(
    shared: SharedTimer,
    inbox: Inbox,
    clock: Arc<dyn Clock>,
    stale_interval: StdDuration,
) {
    let (lock, cvar) = &*shared;
    let mut next_stale = Instant::now() + stale_interval;

    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        if guard.stopped {
            return;
        }

        let now_utc = clock.now_utc();
        let mut due_providers = Vec::new();
        let mut earliest_wait: Option<StdDuration> = None;

        for (&provider, &deadline) in &guard.deadlines {
            if deadline <= now_utc {
                due_providers.push(provider);
            } else if let Ok(dur) = (deadline - now_utc).to_std() {
                earliest_wait = Some(match earliest_wait {
                    Some(cur) => cur.min(dur),
                    None => dur,
                });
            }
        }

        for provider in &due_providers {
            guard.deadlines.remove(provider);
        }

        let now_mono = Instant::now();
        let stale_at = guard
            .early_stale
            .map_or(next_stale, |early| early.min(next_stale));
        let stale_due = now_mono >= stale_at;
        if stale_due {
            guard.early_stale = None;
            next_stale = now_mono + stale_interval;
        }

        if !due_providers.is_empty() || stale_due {
            drop(guard);
            for provider in due_providers {
                inbox.send(Msg::Due(provider));
            }
            if stale_due {
                inbox.send(Msg::StaleCheck);
            }
            guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            continue;
        }

        let stale_wait = stale_at.saturating_duration_since(now_mono);
        let sleep_for = match earliest_wait {
            Some(w) => w.min(stale_wait),
            None => stale_wait,
        };

        let (next_guard, _) = cvar
            .wait_timeout(guard, sleep_for)
            .unwrap_or_else(|e| e.into_inner());
        guard = next_guard;
    }
}
