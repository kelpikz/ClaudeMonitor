//! Behaviour tests for the confirmed review findings, through the crate's public API only.
#![cfg(windows)]

use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use chrono::{DateTime, Duration as ChronoDuration, TimeZone, Utc};
use claudemonitor_core::config::Config;
use claudemonitor_core::models::{
    AllowanceObservation, EffortLevel, FetchError, ParsedLog, ProviderId, UsageRecord, UsageWindow,
};
use claudemonitor_core::scheduler::MAX_RETRY_AFTER_SECONDS;
use claudemonitor_core::session_logs::parse_claude_log;
use claudemonitor_core::time::ObservedAt;
use claudemonitor_sources::session_store::{SESSION_CACHE_VERSION, default_session_db_path};
use claudemonitor_sources::{
    AllowanceHistoryStore, ConfigStore, SessionHistoryStore, claude, codex, get_json, http,
    run_cli_process,
};
use rusqlite::{Connection, params};
use serde_json::json;
use tempfile::tempdir;

/// Fixed time that every stored poll in these tests is measured from.
fn base_time() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 6, 20, 12, 0, 0).unwrap()
}

// ---------------------------------------------------------------- C1: executable lookup

/// Puts a directory first on this process's `PATH` until it is dropped.
struct PathPrefix(std::ffi::OsString);

impl PathPrefix {
    /// Prepend `dir`, so every program that was found before is still found.
    fn new(dir: &Path) -> Self {
        let original = std::env::var_os("PATH").unwrap_or_default();
        let dirs = std::iter::once(dir.to_path_buf()).chain(std::env::split_paths(&original));
        let joined = std::env::join_paths(dirs).unwrap();
        // SAFETY: Windows locks its environment block, so a change cannot race a read.
        unsafe { std::env::set_var("PATH", joined) };
        Self(original)
    }
}

impl Drop for PathPrefix {
    fn drop(&mut self) {
        // SAFETY: as above.
        unsafe { std::env::set_var("PATH", &self.0) };
    }
}

#[test]
fn bare_name_runs_a_cmd_shim_that_is_only_on_path() {
    let tmp = tempdir().unwrap();
    fs::write(
        tmp.path().join("mytool.cmd"),
        "@echo off\r\necho shim got %1 and %2\r\nexit /b 3\r\n",
    )
    .unwrap();
    let _path = PathPrefix::new(tmp.path());

    let args = ["--json".to_string(), "two words".to_string()];
    let out = run_cli_process("mytool", &args, Duration::from_secs(20));

    assert_eq!(out.spawn_error, None);
    assert_eq!(out.exit_code, Some(3));
    assert!(out.stdout.contains("--json"), "stdout={:?}", out.stdout);
    assert!(out.stdout.contains("two words"), "stdout={:?}", out.stdout);
}

// ---------------------------------------------------------------- L4: helpers after a clean exit

#[test]
fn background_helper_survives_a_clean_cli_exit() {
    let tmp = tempdir().unwrap();
    let marker = tmp.path().join("updated.txt");
    let helper = tmp.path().join("helper.cmd");
    fs::write(
        &helper,
        format!(
            "@echo off\r\nping -n 3 127.0.0.1 >nul\r\necho done>\"{}\"\r\n",
            marker.display()
        ),
    )
    .unwrap();
    let shim = tmp.path().join("cli.cmd");
    fs::write(
        &shim,
        format!(
            "@echo off\r\necho reply\r\nstart \"\" /b cmd /c \"{}\"\r\nexit /b 0\r\n",
            helper.display()
        ),
    )
    .unwrap();

    let out = run_cli_process(&shim.to_string_lossy(), &[], Duration::from_secs(20));
    assert_eq!(out.exit_code, Some(0), "{out:?}");
    assert!(out.stdout.contains("reply"));

    let deadline = Instant::now() + Duration::from_secs(15);
    while !marker.exists() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(100));
    }
    assert!(marker.exists(), "the helper was killed with the CLI");
    // The helper's own cmd.exe lets go of the folder a moment after it writes the marker.
    thread::sleep(Duration::from_millis(300));
}

// ---------------------------------------------------------------- C2: session cache upgrade

/// One record whose only interesting value is its input token count.
fn record(session: &str, tokens: u64) -> UsageRecord {
    UsageRecord {
        provider: ProviderId::Claude,
        session_id: session.to_string(),
        response_id: "r1".to_string(),
        timestamp: base_time(),
        model: "claude-sonnet-4-5".to_string(),
        project_path: None,
        input_tokens: tokens,
        output_tokens: 0,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
        cache_write_long_tokens: 7,
        service_tier: Some("priority".to_string()),
        turn_id: Some("turn-1".to_string()),
        reconciled_mirror: false,
        is_main_copy: true,
    }
}

/// Parse a test log that holds one number: its input token count.
fn number_parser(content: &str, fallback: &str) -> ParsedLog {
    ParsedLog {
        records: vec![record(fallback, content.trim().parse().unwrap_or(0))],
        ..ParsedLog::default()
    }
}

/// Create the session cache table the Python app makes, holding one row.
fn create_python_session_db(path: &Path, user_version: i32) {
    let conn = Connection::open(path).unwrap();
    conn.execute(
        "CREATE TABLE files (path TEXT PRIMARY KEY, provider TEXT NOT NULL, stamp TEXT NOT NULL,
         payload TEXT NOT NULL, warnings TEXT NOT NULL)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO files VALUES ('C:\\old.jsonl', 'claude', '1:2:3:4:5', '[]', '[]')",
        [],
    )
    .unwrap();
    conn.pragma_update(None, "user_version", user_version)
        .unwrap();
}

#[test]
fn session_cache_has_its_own_file_name_and_version() {
    assert_eq!(
        default_session_db_path().file_name().unwrap(),
        "session-usage-rust.sqlite3"
    );
    assert_eq!(SESSION_CACHE_VERSION, 4);
}

#[test]
fn python_session_db_is_rebuilt_whatever_its_version_says() {
    // Python's own version, then the version this app writes: only the columns give that one away.
    for user_version in [2, SESSION_CACHE_VERSION] {
        let tmp = tempdir().unwrap();
        let db = tmp.path().join("session-usage.sqlite3");
        create_python_session_db(&db, user_version);
        let root = tmp.path().join("logs");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("a.jsonl"), "42\n").unwrap();

        let store = SessionHistoryStore::new(db);
        let roots = [root];
        let first = store
            .scan_roots_detailed(ProviderId::Claude, &roots, number_parser)
            .unwrap_or_else(|err| panic!("user_version {user_version}: {err}"));
        let second = store
            .scan_roots_detailed(ProviderId::Claude, &roots, number_parser)
            .unwrap();

        assert_eq!(first.records.len(), 1);
        assert_eq!(first.records[0].input_tokens, 42);
        assert_eq!(second.files_cached, 1);
        assert_eq!(
            second.records, first.records,
            "every field survives the cache"
        );
    }
}

// ---------------------------------------------------------------- M3 / M4: scanning logs

#[test]
fn oversized_line_is_skipped_and_the_lines_around_it_are_kept() {
    let tmp = tempdir().unwrap();
    let root = tmp.path().join("logs");
    fs::create_dir_all(&root).unwrap();
    let mut file = fs::File::create(root.join("big.jsonl")).unwrap();
    file.write_all(b"first\n").unwrap();
    file.write_all(&vec![b'x'; 20 * 1024 * 1024]).unwrap();
    file.write_all(b"\nlast\n").unwrap();
    drop(file);

    let store = SessionHistoryStore::new(tmp.path().join("cache.sqlite3"));
    store
        .scan_roots(ProviderId::Claude, &[root], |content, _| {
            let lines: Vec<&str> = content.lines().collect();
            assert_eq!(lines.len(), 3);
            assert_eq!((lines[0], lines[2]), ("first", "last"));
            assert!(lines[1].len() < 100);
            ParsedLog::default()
        })
        .unwrap();
}

/// Make a directory junction, which needs no administrator rights.
fn make_junction(link: &Path, target: &Path) {
    let status = Command::new("cmd.exe")
        .args(["/c", "mklink", "/J"])
        .arg(link)
        .arg(target)
        .stdout(std::process::Stdio::null())
        .status()
        .unwrap();
    assert!(status.success());
}

#[test]
fn a_linked_root_is_scanned_but_a_link_inside_a_root_is_not() {
    let tmp = tempdir().unwrap();
    let real = tmp.path().join("real");
    let outside = tmp.path().join("outside");
    fs::create_dir_all(real.join("proj")).unwrap();
    fs::create_dir_all(&outside).unwrap();
    let line = |id: &str| {
        json!({
            "type": "assistant", "timestamp": "2026-06-20T12:00:00Z", "sessionId": id,
            "message": {"id": id, "usage": {"input_tokens": 5}}
        })
        .to_string()
    };
    fs::write(real.join("proj").join("a.jsonl"), line("inside")).unwrap();
    fs::write(outside.join("b.jsonl"), line("outside")).unwrap();
    let linked_root = tmp.path().join("linked");
    make_junction(&linked_root, &real);
    make_junction(&real.join("nested"), &outside);

    let records = SessionHistoryStore::new(tmp.path().join("cache.sqlite3"))
        .scan_roots(ProviderId::Claude, &[linked_root], |content, fallback| {
            parse_claude_log(content.lines(), fallback)
        })
        .unwrap();

    let sessions: Vec<&str> = records.iter().map(|r| r.session_id.as_str()).collect();
    assert_eq!(sessions, ["inside"]);
}

// ---------------------------------------------------------------- H1 / L6 / M5: allowance history

/// Create the history table exactly as the Python app does (schema version 2).
fn create_python_allowance_db(path: &Path) -> Connection {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(
        "CREATE TABLE observations (provider TEXT NOT NULL, observed_at REAL NOT NULL,
            interval_seconds INTEGER NOT NULL, succeeded INTEGER NOT NULL, payload TEXT NOT NULL,
            UNIQUE(provider, observed_at));
         CREATE INDEX observation_time ON observations(observed_at);
         CREATE INDEX provider_success ON observations(provider, succeeded, observed_at DESC);
         PRAGMA user_version = 2;",
    )
    .unwrap();
    conn
}

/// Insert one row as given, with no check on the payload.
fn insert_row(
    conn: &Connection,
    provider: &str,
    at: DateTime<Utc>,
    succeeded: bool,
    payload: &str,
) {
    conn.execute(
        "INSERT INTO observations VALUES (?1, ?2, ?3, ?4, ?5)",
        params![provider, at.timestamp() as f64, 120, succeeded, payload],
    )
    .unwrap();
}

/// A successful poll with only a five-hour window.
fn good_observation(at: DateTime<Utc>, used: f64) -> AllowanceObservation {
    AllowanceObservation {
        provider: ProviderId::Claude,
        observed_at: ObservedAt(at),
        poll_interval_seconds: 60,
        five_hour: Some(UsageWindow {
            utilization_pct: used,
            resets_at: None,
        }),
        seven_day: None,
        fetch_error: None,
    }
}

#[test]
fn python_rows_are_read_as_real_observations() {
    let tmp = tempdir().unwrap();
    let db = tmp.path().join("allowance-history.sqlite3");
    let now = base_time();
    let failed_at = now + ChronoDuration::minutes(2);
    let conn = create_python_allowance_db(&db);
    insert_row(
        &conn,
        "claude",
        now,
        true,
        r#"{"five_hour":{"utilization":25.0,"resets_at":"2026-06-20T14:00:00Z"},"seven_day":{"utilization":61.5,"resets_at":null},"fetch_error":null,"status_code":200,"retry_after_seconds":null,"fetched_at":"2026-06-20T12:00:00Z"}"#,
    );
    insert_row(
        &conn,
        "codex",
        failed_at,
        false,
        r#"{"five_hour":null,"seven_day":null,"fetch_error":"rate_limited","status_code":429,"retry_after_seconds":30,"fetched_at":"2026-06-20T12:02:00Z"}"#,
    );
    drop(conn);

    let store = AllowanceHistoryStore::new(db);
    let snapshot = store
        .read_snapshot(now - ChronoDuration::days(1), failed_at)
        .unwrap();

    assert!(!snapshot.has_damaged_rows);
    assert_eq!(snapshot.observations.len(), 2);
    let claude_row = &snapshot.observations[0];
    assert_eq!(claude_row.provider, ProviderId::Claude);
    assert_eq!(claude_row.observed_at, ObservedAt(now));
    assert_eq!(claude_row.poll_interval_seconds, 120);
    let five_hour = claude_row.five_hour.as_ref().unwrap();
    assert_eq!(five_hour.utilization_pct, 25.0);
    assert_eq!(
        five_hour.resets_at.unwrap().0,
        now + ChronoDuration::hours(2)
    );
    assert_eq!(claude_row.seven_day.as_ref().unwrap().utilization_pct, 61.5);
    assert_eq!(
        snapshot.observations[1].fetch_error,
        Some(FetchError::RateLimited)
    );
    assert_eq!(snapshot.last_good, vec![claude_row.clone()]);

    // The same file keeps working once this app writes to it.
    store.record(&good_observation(failed_at, 30.0)).unwrap();
    let rows = store.read_range(now, failed_at).unwrap();
    assert_eq!(rows.len(), 3);
}

#[test]
fn a_payload_that_says_nothing_is_damaged() {
    let tmp = tempdir().unwrap();
    let db = tmp.path().join("allowance-history.sqlite3");
    let now = base_time();
    let conn = create_python_allowance_db(&db);
    insert_row(&conn, "claude", now, true, "{}");
    drop(conn);

    let snapshot = AllowanceHistoryStore::new(db)
        .read_snapshot(now, now)
        .unwrap();
    assert!(snapshot.has_damaged_rows);
    assert!(snapshot.last_good.is_empty());
}

#[test]
fn unreadable_columns_damage_only_their_own_row() {
    let tmp = tempdir().unwrap();
    let db = tmp.path().join("allowance-history.sqlite3");
    let now = base_time();
    let store = AllowanceHistoryStore::new(db.clone());
    let minute = |n: i64| now + ChronoDuration::minutes(n);
    for n in 0..5 {
        store
            .record(&good_observation(minute(n), 10.0 + n as f64))
            .unwrap();
    }
    let conn = Connection::open(&db).unwrap();
    let damage = |assignment: &str, at: DateTime<Utc>| {
        let sql = format!("UPDATE observations SET {assignment} WHERE observed_at = ?1");
        assert_eq!(conn.execute(&sql, [at.timestamp() as f64]).unwrap(), 1);
    };
    damage("payload = X'00FF'", minute(1));
    damage("payload = CAST(X'FFFE' AS TEXT)", minute(2));
    damage("interval_seconds = 'soon'", minute(3));
    damage("provider = CAST(X'FFFE' AS TEXT)", minute(4));
    drop(conn);

    let snapshot = store.read_snapshot(now, minute(10)).unwrap();
    assert!(snapshot.has_damaged_rows);
    let errors: Vec<_> = snapshot
        .observations
        .iter()
        .map(|o| o.fetch_error)
        .collect();
    let bad = Some(FetchError::BadResponse);
    assert_eq!(errors, [None, bad, bad, bad]);
    assert_eq!(snapshot.last_good[0].observed_at, ObservedAt(now));

    let last_good = store.last_good_for(ProviderId::Claude, minute(10)).unwrap();
    assert_eq!(last_good.unwrap().observed_at, ObservedAt(now));
    let latest = store.latest_for(ProviderId::Claude, minute(10)).unwrap();
    assert_eq!(latest.unwrap().fetch_error, bad);
}

#[test]
fn schema_is_checked_once_and_again_when_the_file_is_gone() {
    let tmp = tempdir().unwrap();
    let db = tmp.path().join("allowance-history.sqlite3");
    let now = base_time();
    let store = AllowanceHistoryStore::new(db.clone());
    store.record(&good_observation(now, 10.0)).unwrap();

    let conn = Connection::open(&db).unwrap();
    conn.execute("DROP INDEX observation_time", []).unwrap();
    store
        .record(&good_observation(now + ChronoDuration::minutes(1), 11.0))
        .unwrap();
    let indexes: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE name = 'observation_time'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(indexes, 0, "a second poll must not run the DDL again");
    drop(conn);

    fs::remove_file(&db).unwrap();
    let later = now + ChronoDuration::minutes(2);
    store.record(&good_observation(later, 12.0)).unwrap();
    assert_eq!(store.read_range(now, later).unwrap().len(), 1);
}

// ---------------------------------------------------------------- H3: config.toml

/// A config that differs from the default in every field.
fn changed_config() -> Config {
    let mut config = Config::default();
    config.polling.interval_seconds = 120;
    config.thresholds.amber_below = 45.0;
    config.thresholds.red_below = 12.5;
    config.alerts.low_thresholds = vec![40, 5];
    config.alerts.reset_alerts = false;
    config.alerts.quiet_hours_enabled = true;
    config.alerts.quiet_hours_start = "21:30".to_string();
    config.alerts.quiet_hours_end = "07:15".to_string();
    config.taskbar.enabled = false;
    for provider in [&mut config.claude, &mut config.codex] {
        provider.enabled = !provider.enabled;
        provider.renew_token = false;
        provider.wake_session = false;
        provider.cooldown_seconds = 1234;
        provider.model = "custom \"model\"".to_string();
        provider.effort = EffortLevel::XHigh;
    }
    config
}

#[test]
fn save_keeps_comments_and_unknown_keys() {
    let tmp = tempdir().unwrap();
    let path = tmp.path().join("config.toml");
    let original = "# my notes\n\n[polling]\n# poll slowly\ninterval_seconds = 60   # one minute\nmy_key = \"mine\"\n\n[thresholds]\namber_below = 50\nred_below = 20\n\n[custom.tool]\nanswer = 42 # keep\n\n[session_refresh]\nenabled = false\n";
    fs::write(&path, original).unwrap();
    let store = ConfigStore::new(path.clone());

    let mut config = store.load_or_seed();
    config.polling.interval_seconds = 90;
    store.save(&config).unwrap();

    let saved = fs::read_to_string(&path).unwrap();
    let expected = original.replace("interval_seconds = 60 ", "interval_seconds = 90 ");
    assert!(saved.starts_with(&expected), "saved:\n{saved}");
    assert_eq!(store.load_or_seed(), config);
}

#[test]
fn every_field_survives_a_save_over_each_kind_of_file() {
    let config = changed_config();
    let starts = [
        None,
        Some(claudemonitor_core::config::DEFAULT_TOML),
        Some(""),
        Some("polling = 5\nclaude = { enabled = true, extra = 1 }\ntaskbar.enabled = true\n"),
    ];
    for start in starts {
        let tmp = tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        if let Some(text) = start {
            fs::write(&path, text).unwrap();
        }
        let store = ConfigStore::new(path.clone());
        store.save(&config).unwrap();
        assert_eq!(store.load_or_seed(), config, "started from {start:?}");
        assert!(!path.with_file_name("config.toml.bad").exists());
    }
}

#[test]
fn an_unparseable_file_is_backed_up_before_it_is_rewritten() {
    let not_utf8: &[u8] = b"[polling]\ninterval_seconds = 60 # \xff\xfe\n";
    for broken in [&b"[polling\ninterval_seconds = ??\n"[..], not_utf8] {
        let tmp = tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        fs::write(&path, broken).unwrap();
        let store = ConfigStore::new(path.clone());

        assert_eq!(store.load_or_seed(), Config::default());
        assert_eq!(fs::read(&path).unwrap(), broken, "a load must not write");

        store.save(&changed_config()).unwrap();
        let backup = path.with_file_name("config.toml.bad");
        assert_eq!(fs::read(backup).unwrap(), broken);
        let saved = fs::read_to_string(&path).unwrap();
        assert!(
            saved.contains("# ClaudeMonitor config"),
            "seed comments are back"
        );
        assert_eq!(store.load_or_seed(), changed_config());
    }
}

#[test]
fn a_locked_file_is_never_overwritten() {
    /// Lets others replace or delete the file, but not read it.
    const FILE_SHARE_DELETE: u32 = 4;
    let tmp = tempdir().unwrap();
    let path = tmp.path().join("config.toml");
    let original = "[polling]\ninterval_seconds = 300\n";
    fs::write(&path, original).unwrap();
    let store = ConfigStore::new(path.clone());

    let lock = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_DELETE)
        .open(&path)
        .unwrap();
    assert_eq!(store.load_or_seed(), Config::default());
    assert!(store.save(&changed_config()).is_err());
    drop(lock);

    assert_eq!(fs::read_to_string(&path).unwrap(), original);
    let names: Vec<PathBuf> = fs::read_dir(tmp.path())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(names, [path]);
}

// ---------------------------------------------------------------- L1 / L2 / L7: HTTP and parsers

#[test]
fn retry_after_is_clamped_to_one_day() {
    let max = Some(MAX_RETRY_AFTER_SECONDS);
    let parse = http::parse_retry_after_seconds;
    assert_eq!(parse(Some("86400")), max);
    assert_eq!(parse(Some("86401")), max);
    assert_eq!(parse(Some("99999999999999999999999")), max);
    assert_eq!(parse(Some("86399")), Some(86_399));
}

#[test]
fn a_redirect_is_offline_and_is_not_followed() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let location = format!("{base}/login");
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut request = [0u8; 2048];
        let _ = stream.read(&mut request);
        write!(
            stream,
            "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        drop(stream);
        // A client that follows the redirect would connect a second time.
        listener.set_nonblocking(true).unwrap();
        thread::sleep(Duration::from_millis(300));
        listener.accept().is_ok()
    });

    let failure = get_json(&format!("{base}/usage"), &[], Duration::from_secs(3)).unwrap_err();
    assert_eq!(failure.error, FetchError::Offline);
    assert_eq!(failure.status_code, Some(302));
    assert!(!server.join().unwrap(), "the redirect was followed");
}

#[test]
fn an_empty_window_object_is_an_absent_window() {
    let (five_hour, seven_day) =
        claude::parse_usage_windows(&json!({"five_hour": {}, "seven_day": {"utilization": 7}}))
            .unwrap();
    assert!(five_hour.is_none());
    assert_eq!(seven_day.unwrap().utilization_pct, 7.0);
    assert_eq!(
        claude::parse_usage_windows(&json!({"five_hour": {}, "seven_day": {}})),
        Err(FetchError::NoData)
    );

    let (primary, secondary) = codex::parse_usage_windows(
        &json!({"rate_limit": {"primary_window": {"used_percent": 3}, "secondary_window": {}}}),
    )
    .unwrap();
    assert_eq!(primary.unwrap().utilization_pct, 3.0);
    assert!(secondary.is_none());
}

#[test]
fn codex_accepts_a_numeric_string_percentage() {
    let parse = |percent: &str| {
        codex::parse_usage_windows(
            &json!({"rate_limit": {"primary_window": {"used_percent": percent}}}),
        )
    };
    assert_eq!(parse("42.5").unwrap().0.unwrap().utilization_pct, 42.5);
    for bad in ["lots", "", "NaN", "inf"] {
        assert_eq!(parse(bad), Err(FetchError::BadResponse), "{bad:?}");
    }
}
