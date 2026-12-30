//! Gemini usage from the Antigravity CLI (`agy`): the limits command and the local conversations.
#![cfg(windows)]

#[path = "../../claudemonitor-core/tests/protobuf_encoder/mod.rs"]
mod protobuf_encoder;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, TimeZone, Utc};
use claudemonitor_core::models::{FetchError, ProviderId, Reading, UsageWindow};
use claudemonitor_core::time::{Clock, ObservedAt, ResetsAt};
use claudemonitor_core::view::remaining_pct_floor;
use claudemonitor_sources::gemini::{
    GeminiCliSource, classify_gemini_error, extract_gemini_default_model, gemini_probe_env_changes,
    gemini_usage_args, parse_gemini_usage,
};
use claudemonitor_sources::session_store::gemini_conversation_roots_with;
use claudemonitor_sources::{CliRunner, EnvChange, ReadingSource, SessionHistoryStore};
use protobuf_encoder::{
    GenerationFixture, StepFixture, generation_blob, step_blob, trajectory_blob, usage_blob,
};
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use tempfile::tempdir;

struct FixedClock(DateTime<Utc>);

impl Clock for FixedClock {
    fn now_utc(&self) -> DateTime<Utc> {
        self.0
    }
    fn now_local_hm(&self) -> (u8, u8) {
        (12, 0)
    }
}

fn now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 30, 12, 0, 0).unwrap()
}

/// The reply of `agy usage --json` 1.6.4 with the given Gemini buckets.
fn usage_reply(gemini_buckets: Value) -> String {
    json!({
        "status": "SUCCESS",
        "command": {"name": "usage", "data": {"groups": [
            {"buckets": gemini_buckets},
            {"buckets": [
                {"id": "3p-weekly", "window": "weekly", "remaining_fraction": 0.0,
                 "reset_time": "2027-01-02T00:00:00Z"},
                {"id": "3p-5h", "window": "5h", "remaining_fraction": 1.0, "disabled": true}
            ]}
        ]}}
    })
    .to_string()
}

fn weekly(fraction: f64) -> Value {
    json!({"id": "gemini-weekly", "window": "weekly", "remaining_fraction": fraction,
           "reset_time": "2027-01-04T08:00:00Z"})
}

fn five_hour(fraction: f64) -> Value {
    json!({"id": "gemini-5h", "window": "5h", "remaining_fraction": fraction,
           "reset_time": "2026-12-30T15:00:00Z"})
}

fn window(used: f64, resets_at: DateTime<Utc>) -> UsageWindow {
    UsageWindow {
        utilization_pct: used,
        resets_at: Some(ResetsAt(resets_at)),
    }
}

fn weekly_reset() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2027, 1, 4, 8, 0, 0).unwrap()
}

/// Write a fake `agy.cmd` that saves its arguments, prints the texts, and exits with `code`.
fn write_fake_agy(dir: &Path, stdout: &str, stderr: &str, code: i32) -> PathBuf {
    let path = |name: &str| dir.join(name);
    fs::write(path("out.txt"), stdout).unwrap();
    fs::write(path("err.txt"), stderr).unwrap();
    let script = format!(
        "@echo off\r\necho %* >\"{}\"\r\necho %AGY_CLI_DISABLE_AUTO_UPDATE% >>\"{}\"\r\ntype \"{}\"\r\ntype \"{}\" 1>&2\r\nexit /b {code}\r\n",
        path("args.txt").display(),
        path("args.txt").display(),
        path("out.txt").display(),
        path("err.txt").display(),
    );
    fs::write(path("agy.cmd"), script).unwrap();
    path("agy.cmd")
}

fn source_for(program: &Path) -> GeminiCliSource {
    GeminiCliSource::new(Arc::new(CliRunner::new()))
        .with_program(program.to_string_lossy())
        .with_log_file(program.with_file_name("agy.log"))
        .with_clock(Arc::new(FixedClock(now())))
}

// ----- limits: command -> reading -----

#[test]
fn a_good_reply_becomes_a_reading_with_only_the_gemini_limits() {
    let dir = tempdir().unwrap();
    let reply = usage_reply(json!([weekly(0.25), five_hour(0.875)]));
    let program = write_fake_agy(dir.path(), &reply, "", 0);

    let reading = source_for(&program).fetch();
    assert_eq!(
        reading,
        Reading {
            provider: ProviderId::Gemini,
            observed_at: ObservedAt(now()),
            five_hour: Some(window(
                12.5,
                Utc.with_ymd_and_hms(2026, 12, 30, 15, 0, 0).unwrap()
            )),
            seven_day: Some(window(75.0, weekly_reset())),
            error: None,
            status_code: None,
            retry_after_seconds: None,
        }
    );
    let args = fs::read_to_string(dir.path().join("args.txt")).unwrap();
    assert!(args.starts_with("--log-file "), "{args}");
    assert!(args.contains("usage --json"), "{args}");
    assert!(args.contains("true"), "no update during a check: {args}");
}

#[test]
fn cli_failures_become_the_matching_error() {
    let cases = [
        (
            "",
            "Error: Please sign in to view account usage.",
            1,
            FetchError::NoCredentials,
        ),
        (
            "",
            "Error: unexpected argument \"usage\"",
            2,
            FetchError::BadResponse,
        ),
        ("this is not json", "", 0, FetchError::BadResponse),
        ("", "", 3, FetchError::Unknown),
    ];
    for (stdout, stderr, code, expected) in cases {
        let dir = tempdir().unwrap();
        let program = write_fake_agy(dir.path(), stdout, stderr, code);
        let reading = source_for(&program).fetch();
        assert_eq!(reading.error, Some(expected), "{stderr}");
        assert_eq!((reading.five_hour, reading.seven_day), (None, None));
    }
}

/// Write a fake `agy.cmd` that asks for a login. It also writes `log_line` to its log file.
fn write_signed_out_agy(dir: &Path, log_line: Option<&str>) -> PathBuf {
    let write_log = log_line.map_or(String::new(), |line| format!("echo {line}>\"%~2\"\r\n"));
    let script = format!(
        "@echo off\r\n{write_log}echo Error: Please sign in to view account usage. 1>&2\r\nexit /b 1\r\n"
    );
    let path = dir.join("agy.cmd");
    fs::write(&path, script).unwrap();
    path
}

#[test]
fn a_refused_saved_login_is_an_expired_token_and_no_login_is_not() {
    // `agy` prints the same text for both. Only its log says that it had a saved login.
    let saved = "I1230 keyring.go:69] keyringAuth: loaded token, expiry=2026-12-30 expired=true";
    let refused = "W1230 token refresh failed: oauth2: invalid_grant";
    let offline =
        "W1230 token refresh failed: dial tcp: lookup oauth2.googleapis.com: no such host";
    let none = "E1230 errorreport.go:271] You are not logged into Antigravity.";
    for (log_line, expected) in [
        (Some(saved), FetchError::TokenExpired),
        (Some(refused), FetchError::TokenExpired),
        (Some(offline), FetchError::Offline),
        (Some(none), FetchError::NoCredentials),
        (None, FetchError::NoCredentials),
    ] {
        let dir = tempdir().unwrap();
        let program = write_signed_out_agy(dir.path(), log_line);
        let reading = source_for(&program).fetch();
        assert_eq!(reading.error, Some(expected), "{log_line:?}");
    }
}

#[test]
fn the_log_of_an_earlier_check_is_not_used() {
    let dir = tempdir().unwrap();
    let program = write_signed_out_agy(dir.path(), None);
    let old_log = "keyringAuth: loaded token, expired=false";
    fs::write(dir.path().join("agy.log"), old_log).unwrap();
    let reading = source_for(&program).fetch();
    assert_eq!(reading.error, Some(FetchError::NoCredentials));
}

#[test]
fn a_slow_or_missing_cli_is_an_error_and_not_a_panic() {
    let dir = tempdir().unwrap();
    let slow = dir.path().join("slow.cmd");
    fs::write(&slow, "@ping -n 20 127.0.0.1 >nul\r\n").unwrap();
    let reading = source_for(&slow)
        .with_timeout(Duration::from_millis(400))
        .fetch();
    assert_eq!(reading.error, Some(FetchError::Timeout));

    let missing = source_for(&dir.path().join("missing.exe")).fetch();
    assert_eq!(missing.error, Some(FetchError::Unknown));
}

// ----- limits: parser -----

#[test]
fn a_whole_percentage_is_not_shown_one_lower() {
    // `1.0 - 0.44` is a little more than 0.56, which must not become 43% left.
    for percent in 0..=100_u8 {
        let reply = format!(
            r#"{{"status":"SUCCESS","command":{{"name":"usage","data":{{"groups":[{{"buckets":[{{"id":"gemini-5h","window":"5h","remaining_fraction":{}}}]}}]}}}}}}"#,
            f64::from(percent) / 100.0
        );
        let (five_hour, _) = parse_gemini_usage(&reply).unwrap();
        let shown = remaining_pct_floor(five_hour.unwrap().utilization_pct);
        assert_eq!(shown, percent);
    }
}

#[test]
fn a_disabled_five_hour_limit_leaves_only_the_weekly_limit() {
    // `agy` turns the 5-hour bucket off when the week is used up, and still says "100% left".
    let disabled = json!({"id": "gemini-5h", "window": "5h", "remaining_fraction": 1.0,
                          "disabled": true});
    let used_up = window(100.0, weekly_reset());
    let parsed = parse_gemini_usage(&usage_reply(json!([disabled, weekly(0.0)])));
    assert_eq!(parsed, Ok((None, Some(used_up))));

    let alone = parse_gemini_usage(&usage_reply(json!([disabled])));
    assert_eq!(alone, Err(FetchError::NoData));
}

#[test]
fn odd_buckets_are_read_safely() {
    let read = |bucket: Value| parse_gemini_usage(&usage_reply(json!([bucket])));
    let base = |fraction: Value, reset: Value| {
        json!({"id": "gemini-weekly", "window": "weekly",
               "remaining_fraction": fraction, "reset_time": reset})
    };
    let only_weekly = |used: f64| {
        Ok((
            None,
            Some(UsageWindow {
                utilization_pct: used,
                resets_at: None,
            }),
        ))
    };
    assert_eq!(
        read(base(json!(1), json!("1970-01-01T00:00:00Z"))),
        only_weekly(0.0),
        "the epoch means no reset time"
    );
    assert_eq!(read(base(json!(-0.5), Value::Null)), only_weekly(100.0));
    assert_eq!(
        read(base(Value::Null, Value::Null)),
        Err(FetchError::NoData)
    );
    assert_eq!(
        read(base(json!("half"), Value::Null)),
        Err(FetchError::BadResponse)
    );
    assert_eq!(
        read(base(json!(0.5), json!("tomorrow"))),
        Err(FetchError::BadResponse)
    );
}

#[test]
fn replies_with_a_wrong_shape_are_bad_responses() {
    for reply in [
        "",
        "[]",
        r#"{"status":"ERROR","command":{"name":"usage","data":{"groups":[]}}}"#,
        r#"{"status":"SUCCESS","command":{"name":"model","data":{"groups":[]}}}"#,
        r#"{"status":"SUCCESS","command":{"name":"usage","data":{}}}"#,
    ] {
        assert_eq!(
            parse_gemini_usage(reply),
            Err(FetchError::BadResponse),
            "{reply}"
        );
    }
    let no_groups = r#"{"status":"SUCCESS","command":{"name":"usage","data":{"groups":[]}}}"#;
    assert_eq!(parse_gemini_usage(no_groups), Err(FetchError::NoData));
}

#[test]
fn command_environment_errors_and_default_model_unit_rules() {
    assert_eq!(
        gemini_usage_args(Path::new(r"C:\t\agy.log")),
        ["--log-file", r"C:\t\agy.log", "usage", "--json"]
    );
    assert_eq!(
        gemini_probe_env_changes(),
        [EnvChange::Set(
            "AGY_CLI_DISABLE_AUTO_UPDATE".into(),
            "true".into()
        )]
    );
    for (text, expected) in [
        ("429 Too Many Requests", FetchError::RateLimited),
        ("dial tcp: lookup host: no such host", FetchError::Offline),
        ("context deadline exceeded", FetchError::Timeout),
        ("oauth2: \"invalid_grant\"", FetchError::TokenExpired),
        ("401 Unauthorized", FetchError::TokenExpired),
        (
            "Your token has expired. Please sign in.",
            FetchError::TokenExpired,
        ),
        ("something new", FetchError::Unknown),
    ] {
        assert_eq!(classify_gemini_error(text), expected, "{text}");
    }
    assert_eq!(
        extract_gemini_default_model(r#"{"model":" gemini-4-neon "}"#),
        "gemini-4-neon"
    );
    assert_eq!(extract_gemini_default_model("{}"), "");
    assert_eq!(extract_gemini_default_model("broken"), "");
}

// ----- local conversations -----

/// Create a conversation database like the ones `agy` makes, and return its open connection.
fn create_conversation(path: &Path) -> Connection {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let db = Connection::open(path).unwrap();
    db.pragma_update(None, "journal_mode", "WAL").unwrap();
    db.execute_batch(
        "CREATE TABLE gen_metadata (idx INTEGER PRIMARY KEY, data BLOB);
         CREATE TABLE steps (idx INTEGER PRIMARY KEY, metadata BLOB);
         CREATE TABLE trajectory_metadata_blob (id TEXT PRIMARY KEY, data BLOB);",
    )
    .unwrap();
    db.execute(
        "INSERT INTO trajectory_metadata_blob VALUES ('main', ?1)",
        [trajectory_blob(1_798_500_000, "file:///C:/work/app")],
    )
    .unwrap();
    db
}

/// Save one request in both tables, as `agy` does.
fn add_request(db: &Connection, index: i64, request_id: &str) {
    let usage = usage_blob(1532, 100, 40, 500, request_id);
    let generation = generation_blob(&GenerationFixture {
        model_id: 1532,
        model_name: "gemini-4-neon",
        usage: usage.clone(),
        retries: Vec::new(),
    });
    let step = step_blob(&StepFixture {
        seconds: 1_798_600_000,
        usage,
    });
    db.execute(
        "INSERT INTO gen_metadata VALUES (?1, ?2)",
        params![index, generation],
    )
    .unwrap();
    db.execute(
        "INSERT INTO steps VALUES (?1, NULL), (?2, ?3)",
        params![index * 2, index * 2 + 1, step],
    )
    .unwrap();
}

#[test]
fn conversations_are_read_once_and_read_again_after_a_change() {
    let dir = tempdir().unwrap();
    let root = dir.path().join("conversations");
    let database = root.join("chat-1.db");
    let db = create_conversation(&database);
    add_request(&db, 0, "r1");

    let store = SessionHistoryStore::new(dir.path().join("cache.sqlite3"));
    let scan = || {
        store
            .scan_gemini_conversations(std::slice::from_ref(&root))
            .unwrap()
    };
    let first = scan();
    assert_eq!((first.files_parsed, first.files_cached), (1, 0));
    assert!(first.warnings.is_empty(), "{:?}", first.warnings);
    assert_eq!(first.records.len(), 1);
    let record = &first.records[0];
    assert_eq!(record.session_id, "chat-1");
    assert_eq!(record.model, "gemini-4-neon");
    assert_eq!(record.timestamp.timestamp(), 1_798_600_000);
    assert_eq!(record.project_path.as_deref(), Some(r"C:\work\app"));

    assert_eq!(scan().files_cached, 1, "no change, so the cache is used");

    // The connection stays open, so this change is only in the `-wal` file.
    add_request(&db, 1, "r2");
    let changed = scan();
    assert_eq!(changed.files_parsed, 1);
    assert_eq!(changed.records.len(), 2);
}

#[test]
fn a_bad_database_gives_a_warning_and_the_others_still_count() {
    let dir = tempdir().unwrap();
    let root = dir.path().join("conversations");
    add_request(&create_conversation(&root.join("good.db")), 0, "r1");
    fs::write(root.join("text.db"), "not a database").unwrap();
    let damaged = create_conversation(&root.join("damaged.db"));
    damaged
        .execute("INSERT INTO gen_metadata VALUES (0, X'0AFF')", [])
        .unwrap();
    let other = Connection::open(root.join("other.db")).unwrap();
    other.execute_batch("CREATE TABLE notes (id)").unwrap();

    let store = SessionHistoryStore::new(dir.path().join("cache.sqlite3"));
    let result = store.scan_gemini_conversations(&[root]).unwrap();
    assert_eq!(result.records.len(), 1);
    assert_eq!(result.warnings.len(), 1, "{:?}", result.warnings);
    assert!(result.warnings[0].starts_with("gemini:"));
}

#[test]
fn conversation_folders_include_antigravity_and_t3_code() {
    let home = tempdir().unwrap();
    let profile = home
        .path()
        .join(r".t3\userdata\providers\antigravity\profile-1\antigravity-acp\conversations");
    fs::create_dir_all(&profile).unwrap();

    let roots = gemini_conversation_roots_with(home.path(), None);
    let gemini = home.path().join(".gemini");
    for app in [
        "antigravity",
        "antigravity-cli",
        "antigravity-ide",
        "antigravity-backup",
    ] {
        let expected = gemini.join(app).join("conversations");
        assert!(roots.contains(&expected), "{app}");
    }
    assert!(roots.contains(&profile));

    let custom = home.path().join("custom");
    fs::create_dir_all(custom.join("conversations")).unwrap();
    assert_eq!(
        gemini_conversation_roots_with(home.path(), Some(r"~\custom, D:\chats ,")),
        [custom.join("conversations"), PathBuf::from(r"D:\chats")]
    );
}
