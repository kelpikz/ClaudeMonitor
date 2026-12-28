//! SQLite store (`allowance-history.sqlite3`) for API allowance poll observations.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use chrono::{DateTime, Utc};
use claudemonitor_core::models::{AllowanceObservation, FetchError, ProviderId, UsageWindow};
use claudemonitor_core::time::{ObservedAt, ResetsAt};
use rusqlite::{Connection, OpenFlags, Row, params};
use serde::Deserialize;

/// Retention window kept in SQLite: 8 days (7-day chart plus edge buffer).
pub const RETENTION_SECONDS: f64 = 8.0 * 24.0 * 60.0 * 60.0;

/// Current SQLite schema `user_version`.
pub const SCHEMA_VERSION: i32 = 2;

const SQLITE_BUSY_TIMEOUT: Duration = Duration::from_secs(1);

/// Interval given to a damaged row whose own interval cannot be read (the default poll interval).
const FALLBACK_INTERVAL_SECONDS: u64 = 60;

/// Errors returned by SQLite history stores.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("invalid poll interval: must be at least 1 second")]
    InvalidInterval,
    #[error("invalid time range: start must not be after end")]
    InvalidRange,
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("JSON serialization error: {0}")]
    Json(#[from] serde_json::Error),
}

/// Snapshot returned by [`AllowanceHistoryStore::read_snapshot`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AllowanceSnapshot {
    pub observations: Vec<AllowanceObservation>,
    pub latest: Vec<AllowanceObservation>,
    pub last_good: Vec<AllowanceObservation>,
    pub has_damaged_rows: bool,
}

/// Raw SQLite row fetched under the lock and decoded outside the lock.
///
/// `None` is a column with the wrong type or with invalid UTF-8.
struct RawObservationRow {
    provider_key: Option<String>,
    observed_at_secs: Option<f64>,
    interval_seconds: Option<i64>,
    payload: Option<String>,
}

impl RawObservationRow {
    /// Read the 4 standard columns one by one, so a bad one damages only this row.
    fn read(row: &Row<'_>) -> Self {
        Self {
            provider_key: row.get(0).ok(),
            observed_at_secs: row.get(1).ok(),
            interval_seconds: row.get(2).ok(),
            payload: row.get(3).ok(),
        }
    }
}

/// One stored window. The Python app names the percentage `utilization`.
#[derive(Deserialize)]
struct StoredWindow {
    #[serde(alias = "utilization")]
    utilization_pct: f64,
    resets_at: Option<ResetsAt>,
}

impl From<StoredWindow> for UsageWindow {
    fn from(window: StoredWindow) -> Self {
        Self {
            utilization_pct: window.utilization_pct,
            resets_at: window.resets_at,
        }
    }
}

/// The payload of one row, as this app or the Python app wrote it.
///
/// Python names the time `fetched_at`, and leaves the provider and interval to their columns.
#[derive(Deserialize)]
struct StoredPayload {
    provider: Option<ProviderId>,
    #[serde(alias = "fetched_at")]
    observed_at: Option<ObservedAt>,
    five_hour: Option<StoredWindow>,
    seven_day: Option<StoredWindow>,
    fetch_error: Option<FetchError>,
}

impl StoredPayload {
    /// Tell whether the payload holds anything a poll could have stored.
    fn has_content(&self) -> bool {
        self.observed_at.is_some()
            || self.five_hour.is_some()
            || self.seven_day.is_some()
            || self.fetch_error.is_some()
    }
}

/// Return the default `%APPDATA%\claudemonitor\allowance-history.sqlite3` path.
pub fn default_allowance_db_path() -> PathBuf {
    crate::config_store::app_data_dir().join("allowance-history.sqlite3")
}

/// Convert a UTC `DateTime` into fractional Unix seconds for SQLite storage.
fn datetime_to_unix_secs(dt: DateTime<Utc>) -> f64 {
    dt.timestamp() as f64 + (dt.timestamp_subsec_nanos() as f64 / 1_000_000_000.0)
}

/// Convert fractional Unix seconds back into a UTC `DateTime`, defaulting to epoch on overflow.
fn unix_secs_to_datetime(secs: f64) -> DateTime<Utc> {
    if !secs.is_finite() {
        return DateTime::<Utc>::UNIX_EPOCH;
    }
    let whole = secs.floor() as i64;
    let frac = ((secs - whole as f64) * 1_000_000_000.0).round() as u32;
    let (adj_secs, adj_nanos) = if frac >= 1_000_000_000 {
        (whole.saturating_add(1), frac - 1_000_000_000)
    } else {
        (whole, frac)
    };
    DateTime::from_timestamp(adj_secs, adj_nanos).unwrap_or(DateTime::<Utc>::UNIX_EPOCH)
}

/// Keep a window only when its utilization is a finite percentage in `[0.0, 100.0]`.
fn sanitize_window(window: &UsageWindow) -> Option<UsageWindow> {
    if window.utilization_pct.is_finite() && (0.0..=100.0).contains(&window.utilization_pct) {
        Some(window.clone())
    } else {
        None
    }
}

/// Normalize an observation before storage or after decode.
///
/// Drops invalid windows; if an invalid window left neither window intact, marks
/// the observation as `FetchError::BadResponse`. Error observations clear both windows.
fn normalize_observation(obs: &AllowanceObservation) -> AllowanceObservation {
    let mut invalid = false;
    let mut five_hour = obs.five_hour.as_ref().and_then(|w| {
        let valid = sanitize_window(w);
        if valid.is_none() {
            invalid = true;
        }
        valid
    });
    let mut seven_day = obs.seven_day.as_ref().and_then(|w| {
        let valid = sanitize_window(w);
        if valid.is_none() {
            invalid = true;
        }
        valid
    });

    let mut fetch_error = obs.fetch_error;
    if invalid && five_hour.is_none() && seven_day.is_none() {
        fetch_error = Some(FetchError::BadResponse);
    }
    if fetch_error.is_some() {
        five_hour = None;
        seven_day = None;
    }

    AllowanceObservation {
        provider: obs.provider,
        observed_at: obs.observed_at,
        poll_interval_seconds: obs.poll_interval_seconds.max(1),
        five_hour,
        seven_day,
        fetch_error,
    }
}

/// Decode one stored row, and tell whether it is damaged.
///
/// A damaged row becomes a `BadResponse` gap, so a chart does not draw across it. A row whose
/// provider or time cannot be read has no place on a chart, so it gives no observation.
fn decode_row(row: RawObservationRow) -> (Option<AllowanceObservation>, bool) {
    let (Some(provider_key), Some(observed_at_secs)) = (&row.provider_key, row.observed_at_secs)
    else {
        return (None, true);
    };
    let Some(provider) = ProviderId::from_key(provider_key) else {
        // A provider this version does not know is not damage.
        return (None, false);
    };
    let observed_at = ObservedAt(unix_secs_to_datetime(observed_at_secs));

    if let Some(observation) = decode_observation(provider, observed_at, &row) {
        return (Some(observation), false);
    }
    let gap = AllowanceObservation {
        provider,
        observed_at,
        poll_interval_seconds: row
            .interval_seconds
            .map_or(FALLBACK_INTERVAL_SECONDS, |seconds| seconds.max(1) as u64),
        five_hour: None,
        seven_day: None,
        fetch_error: Some(FetchError::BadResponse),
    };
    (Some(gap), true)
}

/// Decode a row's payload from either app, taking what it does not hold from the columns.
fn decode_observation(
    provider: ProviderId,
    observed_at: ObservedAt,
    row: &RawObservationRow,
) -> Option<AllowanceObservation> {
    let interval_seconds = row.interval_seconds?;
    let payload: StoredPayload = serde_json::from_str(row.payload.as_deref()?).ok()?;
    if !payload.has_content() || payload.provider.is_some_and(|stored| stored != provider) {
        return None;
    }
    Some(normalize_observation(&AllowanceObservation {
        provider,
        observed_at: payload.observed_at.unwrap_or(observed_at),
        poll_interval_seconds: interval_seconds.max(1) as u64,
        five_hour: payload.five_hour.map(UsageWindow::from),
        seven_day: payload.seven_day.map(UsageWindow::from),
        fetch_error: payload.fetch_error,
    }))
}

/// Check whether a table named `name` already exists in the SQLite database.
fn table_exists(conn: &Connection, name: &str) -> Result<bool, rusqlite::Error> {
    let mut stmt =
        conn.prepare("SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1")?;
    let mut rows = stmt.query([name])?;
    Ok(rows.next()?.is_some())
}

/// Ensure the v2 schema exists, migrating v1 databases atomically inside one transaction.
fn ensure_schema(conn: &mut Connection) -> Result<(), rusqlite::Error> {
    let _ = conn.pragma_update(None, "journal_mode", "WAL");

    let tx = conn.transaction()?;
    let user_version: i32 = tx.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    let outdated = table_exists(&tx, "observations")? && user_version < SCHEMA_VERSION;

    if outdated {
        tx.execute("ALTER TABLE observations RENAME TO observations_v1", [])?;
        tx.execute("DROP INDEX IF EXISTS observation_time", [])?;
        tx.execute("DROP INDEX IF EXISTS provider_success", [])?;
    }

    tx.execute(
        "CREATE TABLE IF NOT EXISTS observations (
            provider TEXT NOT NULL,
            observed_at REAL NOT NULL,
            interval_seconds INTEGER NOT NULL,
            succeeded INTEGER NOT NULL,
            payload TEXT NOT NULL,
            UNIQUE(provider, observed_at)
        )",
        [],
    )?;
    tx.execute(
        "CREATE INDEX IF NOT EXISTS observation_time ON observations(observed_at)",
        [],
    )?;
    tx.execute(
        "CREATE INDEX IF NOT EXISTS provider_success ON observations(provider, succeeded, observed_at DESC)",
        [],
    )?;

    if outdated {
        tx.execute(
            "INSERT OR IGNORE INTO observations (provider, observed_at, interval_seconds, succeeded, payload)
             SELECT provider, observed_at, interval_seconds, succeeded, payload FROM observations_v1",
            [],
        )?;
        tx.execute("DROP TABLE observations_v1", [])?;
    }

    tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    tx.commit()?;
    Ok(())
}

/// Open an existing allowance database in read-only mode.
fn open_read_only(path: &Path) -> Result<Connection, rusqlite::Error> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(path, flags)?;
    conn.busy_timeout(SQLITE_BUSY_TIMEOUT)?;
    Ok(conn)
}

/// Query raw rows matching a SQL statement returning the 4 standard observation columns.
fn fetch_raw_rows<P: rusqlite::Params>(
    conn: &Connection,
    sql: &str,
    params: P,
) -> Result<Vec<RawObservationRow>, rusqlite::Error> {
    let mut stmt = conn.prepare(sql)?;
    stmt.query_map(params, |row| Ok(RawObservationRow::read(row)))?
        .collect()
}

/// Return the newest row (success or failure) of `provider` at or before `upper`.
fn newest_row(
    conn: &Connection,
    provider: ProviderId,
    upper: f64,
) -> Result<Option<RawObservationRow>, rusqlite::Error> {
    let rows = fetch_raw_rows(
        conn,
        "SELECT provider, observed_at, interval_seconds, payload
         FROM observations
         WHERE provider = ?1 AND observed_at <= ?2
         ORDER BY observed_at DESC, rowid DESC
         LIMIT 1",
        params![provider.key(), upper],
    )?;
    Ok(rows.into_iter().next())
}

/// Return the newest success of `provider` that still decodes, at or before `upper`.
///
/// Rows are read newest first and the reading stops at the first valid one.
fn newest_good_observation(
    conn: &Connection,
    provider: ProviderId,
    upper: f64,
) -> Result<Option<AllowanceObservation>, rusqlite::Error> {
    let mut stmt = conn.prepare(
        "SELECT provider, observed_at, interval_seconds, payload
         FROM observations
         WHERE provider = ?1 AND observed_at <= ?2 AND succeeded = 1
         ORDER BY observed_at DESC, rowid DESC",
    )?;
    let mut rows = stmt.query(params![provider.key(), upper])?;
    while let Some(row) = rows.next()? {
        if let (Some(observation), false) = decode_row(RawObservationRow::read(row))
            && observation.fetch_error.is_none()
        {
            return Ok(Some(observation));
        }
    }
    Ok(None)
}

/// Insert one normalized observation and delete the rows that are too old to show.
fn insert_and_prune(
    conn: &mut Connection,
    observation: &AllowanceObservation,
    payload: &str,
) -> Result<(), rusqlite::Error> {
    let observed_at_secs = datetime_to_unix_secs(observation.observed_at.0);
    let succeeded = observation.fetch_error.is_none()
        && (observation.five_hour.is_some() || observation.seven_day.is_some());

    let tx = conn.transaction()?;
    tx.execute(
        "INSERT OR REPLACE INTO observations (provider, observed_at, interval_seconds, succeeded, payload)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            observation.provider.key(),
            observed_at_secs,
            observation.poll_interval_seconds as i64,
            succeeded,
            payload,
        ],
    )?;
    tx.execute(
        "DELETE FROM observations WHERE observed_at < ?1",
        params![observed_at_secs - RETENTION_SECONDS],
    )?;
    tx.commit()
}

/// What the store's mutex guards, besides access to the file itself.
#[derive(Default)]
struct StoreState {
    /// Set once this store has checked the schema, so a poll does not run the DDL again.
    schema_ready: bool,
}

/// WAL-backed SQLite store for timestamped provider allowance polls.
pub struct AllowanceHistoryStore {
    path: PathBuf,
    state: Mutex<StoreState>,
}

impl AllowanceHistoryStore {
    /// Construct a store for `path`; does not open or create the file on disk.
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            state: Mutex::default(),
        }
    }

    /// Return the database file path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Take the store's lock, which outlives a panic in another thread.
    fn lock(&self) -> MutexGuard<'_, StoreState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Open the database to read it, or return `None` when nothing was recorded yet.
    fn open_for_read(&self) -> Result<Option<Connection>, StoreError> {
        if !self.path.exists() {
            return Ok(None);
        }
        let conn = open_read_only(&self.path)?;
        Ok(table_exists(&conn, "observations")?.then_some(conn))
    }

    /// Record one poll observation (success or failure) and prune entries older than 8 days.
    pub fn record(&self, observation: &AllowanceObservation) -> Result<(), StoreError> {
        if observation.poll_interval_seconds < 1 {
            return Err(StoreError::InvalidInterval);
        }

        let normalized = normalize_observation(observation);
        let payload = serde_json::to_string(&normalized)?;

        let mut state = self.lock();
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        // Opening creates a missing file, which then needs its schema whatever was done before.
        let schema_ready = state.schema_ready && self.path.exists();
        // Any failure below makes the next poll check the schema again.
        state.schema_ready = false;

        let mut conn = Connection::open(&self.path)?;
        conn.busy_timeout(SQLITE_BUSY_TIMEOUT)?;
        if !schema_ready {
            ensure_schema(&mut conn)?;
        }
        insert_and_prune(&mut conn, &normalized, &payload)?;
        state.schema_ready = true;
        Ok(())
    }

    /// Read all observations in `[since, until]` ordered chronologically.
    ///
    /// Damaged/corrupt stored rows are decoded as `FetchError::BadResponse` gaps.
    pub fn read_range(
        &self,
        since: DateTime<Utc>,
        until: DateTime<Utc>,
    ) -> Result<Vec<AllowanceObservation>, StoreError> {
        Ok(self.read_snapshot(since, until)?.observations)
    }

    /// Return the newest observation (success or failure) for `provider` at or before `up_to`.
    pub fn latest_for(
        &self,
        provider: ProviderId,
        up_to: DateTime<Utc>,
    ) -> Result<Option<AllowanceObservation>, StoreError> {
        let upper = datetime_to_unix_secs(up_to);
        let raw = {
            let _guard = self.lock();
            let Some(conn) = self.open_for_read()? else {
                return Ok(None);
            };
            newest_row(&conn, provider, upper)?
        };
        Ok(raw.and_then(|row| decode_row(row).0))
    }

    /// Return the newest valid non-error observation for `provider` at or before `up_to`.
    pub fn last_good_for(
        &self,
        provider: ProviderId,
        up_to: DateTime<Utc>,
    ) -> Result<Option<AllowanceObservation>, StoreError> {
        let upper = datetime_to_unix_secs(up_to);
        let _guard = self.lock();
        let Some(conn) = self.open_for_read()? else {
            return Ok(None);
        };
        Ok(newest_good_observation(&conn, provider, upper)?)
    }

    /// Read range observations along with per-provider `latest` and `last_good` lookups.
    ///
    /// The range is decoded outside the store mutex, so a poll never waits for all that JSON.
    pub fn read_snapshot(
        &self,
        since: DateTime<Utc>,
        until: DateTime<Utc>,
    ) -> Result<AllowanceSnapshot, StoreError> {
        if since > until {
            return Err(StoreError::InvalidRange);
        }
        let lower = datetime_to_unix_secs(since);
        let upper = datetime_to_unix_secs(until);

        let (raw_range, raw_latest, last_good) = {
            let _guard = self.lock();
            let Some(conn) = self.open_for_read()? else {
                return Ok(AllowanceSnapshot::default());
            };
            let range = fetch_raw_rows(
                &conn,
                "SELECT provider, observed_at, interval_seconds, payload
                 FROM observations
                 WHERE observed_at BETWEEN ?1 AND ?2
                 ORDER BY observed_at ASC, rowid ASC",
                params![lower, upper],
            )?;
            let mut latest = Vec::new();
            let mut last_good = Vec::new();
            for provider in ProviderId::ALL {
                latest.extend(newest_row(&conn, provider, upper)?);
                last_good.extend(newest_good_observation(&conn, provider, upper)?);
            }
            (range, latest, last_good)
        };

        let mut has_damaged_rows = false;
        let mut decode_all = |rows: Vec<RawObservationRow>| -> Vec<AllowanceObservation> {
            rows.into_iter()
                .filter_map(|row| {
                    let (observation, damaged) = decode_row(row);
                    has_damaged_rows |= damaged;
                    observation
                })
                .collect()
        };
        let observations = decode_all(raw_range);
        let latest = decode_all(raw_latest);

        Ok(AllowanceSnapshot {
            observations,
            latest,
            last_good,
            has_damaged_rows,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Duration as ChronoDuration, TimeZone};
    use claudemonitor_core::time::ResetsAt;
    use tempfile::tempdir;

    fn base_time() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 6, 20, 12, 0, 0).unwrap()
    }

    fn good_obs(provider: ProviderId, at: DateTime<Utc>, used_5h: f64) -> AllowanceObservation {
        AllowanceObservation {
            provider,
            observed_at: ObservedAt(at),
            poll_interval_seconds: 60,
            five_hour: Some(UsageWindow {
                utilization_pct: used_5h,
                resets_at: Some(ResetsAt(at + ChronoDuration::hours(3))),
            }),
            seven_day: Some(UsageWindow {
                utilization_pct: 25.0,
                resets_at: Some(ResetsAt(at + ChronoDuration::days(4))),
            }),
            fetch_error: None,
        }
    }

    fn err_obs(provider: ProviderId, at: DateTime<Utc>, err: FetchError) -> AllowanceObservation {
        AllowanceObservation {
            provider,
            observed_at: ObservedAt(at),
            poll_interval_seconds: 60,
            five_hour: None,
            seven_day: None,
            fetch_error: Some(err),
        }
    }

    #[test]
    fn unopened_store_does_not_create_database_file() {
        let tmp = tempdir().unwrap();
        let store = AllowanceHistoryStore::new(tmp.path().join("allowance-history.sqlite3"));
        let now = base_time();
        let rows = store
            .read_range(now - ChronoDuration::days(7), now)
            .unwrap();
        assert!(rows.is_empty());
        assert!(!store.path().exists());
    }

    #[test]
    fn records_persist_across_reopen_and_track_latest_and_last_good() {
        let tmp = tempdir().unwrap();
        let db = tmp.path().join("allowance-history.sqlite3");
        let now = base_time();

        let store = AllowanceHistoryStore::new(db.clone());
        store
            .record(&good_obs(ProviderId::Claude, now, 42.0))
            .unwrap();
        store
            .record(&good_obs(ProviderId::Codex, now, 18.0))
            .unwrap();
        let failed_at = now + ChronoDuration::minutes(1);
        store
            .record(&err_obs(ProviderId::Claude, failed_at, FetchError::Offline))
            .unwrap();

        let reopened = AllowanceHistoryStore::new(db);
        let snap = reopened
            .read_snapshot(now - ChronoDuration::days(7), failed_at)
            .unwrap();
        assert_eq!(snap.observations.len(), 3);
        assert!(!snap.has_damaged_rows);

        let latest_claude = reopened
            .latest_for(ProviderId::Claude, failed_at)
            .unwrap()
            .unwrap();
        assert_eq!(latest_claude.fetch_error, Some(FetchError::Offline));

        let last_good_claude = reopened
            .last_good_for(ProviderId::Claude, failed_at)
            .unwrap()
            .unwrap();
        assert_eq!(last_good_claude.five_hour.unwrap().utilization_pct, 42.0);
    }

    #[test]
    fn eight_day_retention_prunes_old_rows_and_deduplicates_same_timestamp() {
        let tmp = tempdir().unwrap();
        let store = AllowanceHistoryStore::new(tmp.path().join("allowance-history.sqlite3"));
        let now = base_time();

        store
            .record(&good_obs(
                ProviderId::Claude,
                now - ChronoDuration::days(9),
                10.0,
            ))
            .unwrap();
        store
            .record(&good_obs(ProviderId::Claude, now, 35.0))
            .unwrap();
        store
            .record(&good_obs(ProviderId::Claude, now, 40.0))
            .unwrap();

        let rows = store
            .read_range(now - ChronoDuration::days(30), now)
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].five_hour.as_ref().unwrap().utilization_pct, 40.0);
    }

    #[test]
    fn corrupt_payload_row_becomes_bad_response_gap_without_crashing() {
        let tmp = tempdir().unwrap();
        let db = tmp.path().join("allowance-history.sqlite3");
        let store = AllowanceHistoryStore::new(db.clone());
        let now = base_time();
        let earlier = now - ChronoDuration::seconds(30);

        store
            .record(&good_obs(ProviderId::Claude, earlier, 20.0))
            .unwrap();
        store
            .record(&good_obs(ProviderId::Claude, now, 50.0))
            .unwrap();

        // Corrupt the latest row's JSON payload directly in SQLite.
        let conn = Connection::open(&db).unwrap();
        conn.execute(
            "UPDATE observations SET payload = 'not-valid-json' WHERE observed_at = ?1",
            [now.timestamp() as f64],
        )
        .unwrap();
        drop(conn);

        let snap = store
            .read_snapshot(now - ChronoDuration::days(1), now)
            .unwrap();
        assert!(snap.has_damaged_rows);
        assert_eq!(snap.observations.len(), 2);
        assert_eq!(
            snap.observations[1].fetch_error,
            Some(FetchError::BadResponse)
        );
        assert!(snap.observations[1].five_hour.is_none());

        let last_good = store
            .last_good_for(ProviderId::Claude, now)
            .unwrap()
            .unwrap();
        assert_eq!(last_good.observed_at, ObservedAt(earlier));
        assert_eq!(last_good.five_hour.unwrap().utilization_pct, 20.0);
    }

    #[test]
    fn atomic_migration_upgrades_v1_schema_without_losing_rows() {
        let tmp = tempdir().unwrap();
        let db = tmp.path().join("allowance-history.sqlite3");
        let now = base_time();
        let earlier = now - ChronoDuration::seconds(30);

        let conn = Connection::open(&db).unwrap();
        conn.execute(
            "CREATE TABLE observations (
                provider TEXT NOT NULL,
                observed_at REAL NOT NULL,
                interval_seconds INTEGER NOT NULL,
                succeeded INTEGER NOT NULL,
                payload TEXT NOT NULL,
                UNIQUE(provider, observed_at, payload)
            )",
            [],
        )
        .unwrap();
        let v1_obs = good_obs(ProviderId::Claude, earlier, 33.0);
        let payload = serde_json::to_string(&v1_obs).unwrap();
        conn.execute(
            "INSERT INTO observations VALUES (?1, ?2, ?3, ?4, ?5)",
            params!["claude", earlier.timestamp() as f64, 60i64, 1i64, payload],
        )
        .unwrap();
        drop(conn);

        let store = AllowanceHistoryStore::new(db.clone());
        store
            .record(&good_obs(ProviderId::Claude, now, 55.0))
            .unwrap();

        let rows = store
            .read_range(now - ChronoDuration::days(1), now)
            .unwrap();
        assert_eq!(rows.len(), 2);

        let conn = Connection::open(&db).unwrap();
        let version: i32 = conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        let journal_mode: String = conn
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .unwrap();
        assert_eq!(journal_mode.to_ascii_lowercase(), "wal");
    }

    #[test]
    fn invalid_utilization_is_sanitized_and_zero_interval_rejected() {
        let tmp = tempdir().unwrap();
        let store = AllowanceHistoryStore::new(tmp.path().join("allowance-history.sqlite3"));
        let now = base_time();

        let mut zero_interval = good_obs(ProviderId::Claude, now, 20.0);
        zero_interval.poll_interval_seconds = 0;
        assert!(matches!(
            store.record(&zero_interval),
            Err(StoreError::InvalidInterval)
        ));

        let bad_pct = AllowanceObservation {
            provider: ProviderId::Claude,
            observed_at: ObservedAt(now),
            poll_interval_seconds: 60,
            five_hour: Some(UsageWindow {
                utilization_pct: f64::NAN,
                resets_at: None,
            }),
            seven_day: Some(UsageWindow {
                utilization_pct: 150.0,
                resets_at: None,
            }),
            fetch_error: None,
        };
        store.record(&bad_pct).unwrap();
        let latest = store.latest_for(ProviderId::Claude, now).unwrap().unwrap();
        assert_eq!(latest.fetch_error, Some(FetchError::BadResponse));
        assert!(
            store
                .last_good_for(ProviderId::Claude, now)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn inverted_range_returns_invalid_range_error() {
        let tmp = tempdir().unwrap();
        let store = AllowanceHistoryStore::new(tmp.path().join("allowance-history.sqlite3"));
        let now = base_time();
        assert!(matches!(
            store.read_range(now + ChronoDuration::minutes(1), now),
            Err(StoreError::InvalidRange)
        ));
    }

    #[test]
    fn one_invalid_window_preserves_the_other_valid_window() {
        let tmp = tempdir().unwrap();
        let store = AllowanceHistoryStore::new(tmp.path().join("allowance-history.sqlite3"));
        let now = base_time();

        let mixed = AllowanceObservation {
            provider: ProviderId::Claude,
            observed_at: ObservedAt(now),
            poll_interval_seconds: 60,
            five_hour: Some(UsageWindow {
                utilization_pct: f64::NAN,
                resets_at: None,
            }),
            seven_day: Some(UsageWindow {
                utilization_pct: 58.0,
                resets_at: None,
            }),
            fetch_error: None,
        };
        store.record(&mixed).unwrap();

        let latest = store.latest_for(ProviderId::Claude, now).unwrap().unwrap();
        assert_eq!(latest.fetch_error, None);
        assert!(latest.five_hour.is_none());
        assert_eq!(latest.seven_day.unwrap().utilization_pct, 58.0);
        assert!(
            store
                .last_good_for(ProviderId::Claude, now)
                .unwrap()
                .is_some()
        );
    }
}
