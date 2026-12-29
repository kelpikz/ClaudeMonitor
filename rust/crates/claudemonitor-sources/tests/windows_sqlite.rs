//! The stores use the SQLite that Windows supplies, so the executable does not carry its own copy.
#![cfg(windows)]

use chrono::{TimeZone, Utc};
use claudemonitor_core::models::{AllowanceObservation, ProviderId, UsageWindow};
use claudemonitor_core::time::ObservedAt;
use claudemonitor_sources::AllowanceHistoryStore;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::core::w;

#[test]
fn the_stores_run_on_the_sqlite_that_windows_supplies() {
    let folder = tempfile::tempdir().unwrap();
    let store = AllowanceHistoryStore::new(folder.path().join("allowance-history.sqlite3"));
    let now = Utc.with_ymd_and_hms(2026, 6, 20, 12, 0, 0).unwrap();
    let poll = AllowanceObservation {
        provider: ProviderId::Claude,
        observed_at: ObservedAt(now),
        poll_interval_seconds: 60,
        five_hour: Some(UsageWindow {
            utilization_pct: 42.0,
            resets_at: None,
        }),
        seven_day: None,
        fetch_error: None,
    };

    store.record(&poll).unwrap();

    assert_eq!(store.read_range(now, now).unwrap(), vec![poll]);
    // SAFETY: the name is a valid wide string. The call only looks the module up.
    let module = unsafe { GetModuleHandleW(w!("winsqlite3.dll")) };
    assert!(module.is_ok(), "winsqlite3.dll is not loaded");
}
