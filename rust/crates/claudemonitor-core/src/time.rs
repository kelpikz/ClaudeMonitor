//! Named timestamp wrappers and injected clock abstraction.
//!
//! Naming each timestamp prevents comparing two unrelated kinds of time
//! (for example, comparing a monotonic run end against a wall-clock fetch time).

use chrono::{DateTime, Local, Timelike, Utc};
use serde::{Deserialize, Serialize};

/// When a provider reading was observed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ObservedAt(pub DateTime<Utc>);

/// When a provider allowance window resets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ResetsAt(pub DateTime<Utc>);

/// When the next scheduled poll for a provider becomes due.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct NextPollAt(pub DateTime<Utc>);

/// When a CLI nudge run finished.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RunEndedAt(pub DateTime<Utc>);

/// Clock abstraction injected into pure domain logic and tests.
pub trait Clock: Send + Sync {
    /// Return the current UTC timestamp.
    fn now_utc(&self) -> DateTime<Utc>;

    /// Return the current local `(hour, minute)` in 24-hour time for quiet-hours checks.
    fn now_local_hm(&self) -> (u8, u8);
}

/// Production clock backed by the operating system.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_utc(&self) -> DateTime<Utc> {
        Utc::now()
    }

    fn now_local_hm(&self) -> (u8, u8) {
        let local = Local::now();
        (local.hour() as u8, local.minute() as u8)
    }
}
