//! SQLite file cache (`session-usage-rust.sqlite3`) and scanner for the local logs of every CLI:
//! JSONL files (Claude, Codex) and conversation databases (Gemini).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Utc};
use claudemonitor_core::gemini_log::{ConversationRows, IndexedBlob, parse_gemini_conversation};
use claudemonitor_core::models::{ParsedLog, ProviderId, UsageRecord};
use rusqlite::{Connection, ErrorCode, OpenFlags, OptionalExtension, params};

use crate::allowance_store::StoreError;
use crate::claude::user_home_dir;
use crate::codex::codex_home;

/// Cache schema revision; bumping rebuilds the disposable cache from local logs.
///
/// Version 4 added `reconciled_mirror` so Codex ledger records reconcile with counters only once.
pub const SESSION_CACHE_VERSION: i32 = 4;

/// Default file name. The Python app keeps a different table in `session-usage.sqlite3`.
const SESSION_DB_FILE_NAME: &str = "session-usage-rust.sqlite3";

/// Columns the `files` table must have; a table without one of them is rebuilt.
const CACHE_COLUMNS: [&str; 7] = [
    "path",
    "provider",
    "mtime_ns",
    "size",
    "parsed_records_json",
    "skipped_lines",
    "excluded_fork_replay",
];

/// Maximum bytes kept for a single JSONL line to prevent OOM on giant tool dumps.
const MAX_LINE_BYTES: usize = 8 * 1024 * 1024;

/// Text put in place of an oversized line: not valid JSON, so the parser counts it as skipped.
const OVERSIZED_LINE_TEXT: &str = "{oversized log line skipped\n";

/// Windows share mode combining `FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE` (1 | 2 | 4 = 7).
#[cfg(windows)]
const FILE_SHARE_ALL: u32 = 0x1 | 0x2 | 0x4;

const SQLITE_BUSY_TIMEOUT: Duration = Duration::from_secs(1);

/// Wait for a conversation database that `agy` is writing. The next scan tries again.
const CONVERSATION_BUSY_TIMEOUT: Duration = Duration::from_millis(100);

/// How to find, stamp, and read the log files of one provider.
struct LogFileFormat<'a> {
    extension: &'static str,
    /// Return the `(mtime_ns, size)` that changes when the log changes.
    stamp: fn(&Path) -> std::io::Result<(i64, u64)>,
    /// Read and parse one file. The second argument is its cache key.
    read: &'a dyn Fn(&Path, &str) -> Result<ParsedLog, StoreError>,
}

/// Diagnostics and records produced by one local log scan.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionScanResult {
    pub records: Vec<UsageRecord>,
    pub warnings: Vec<String>,
    pub files_parsed: usize,
    pub files_cached: usize,
}

/// Cached per-file entry stored in SQLite.
struct CachedFileEntry {
    mtime_ns: i64,
    size: u64,
    parsed_records_json: String,
    excluded_fork_replay: bool,
}

/// Return the default `%APPDATA%\claudemonitor\session-usage-rust.sqlite3` path.
pub fn default_session_db_path() -> PathBuf {
    crate::config_store::app_data_dir().join(SESSION_DB_FILE_NAME)
}

/// Expand a leading `~` segment using `home`.
fn expand_tilde(raw: &str, home: &Path) -> PathBuf {
    if raw == "~" {
        return home.to_path_buf();
    }
    if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\")) {
        return home.join(rest);
    }
    PathBuf::from(raw)
}

/// Return Claude Code's local JSONL project log roots, honoring `CLAUDE_CONFIG_DIR`.
pub fn claude_log_roots() -> Vec<PathBuf> {
    let env_dir = std::env::var("CLAUDE_CONFIG_DIR").ok();
    claude_log_roots_with(&user_home_dir(), env_dir.as_deref())
}

/// Pure helper computing Claude log roots from explicit `home` and optional `CLAUDE_CONFIG_DIR`.
pub fn claude_log_roots_with(home: &Path, claude_config_dir: Option<&str>) -> Vec<PathBuf> {
    if let Some(configured) = claude_config_dir.map(str::trim).filter(|s| !s.is_empty()) {
        return vec![expand_tilde(configured, home).join("projects")];
    }
    vec![
        home.join(".claude").join("projects"),
        home.join(".config").join("claude").join("projects"),
    ]
}

/// Return Codex CLI's local session log roots (`sessions` and `archived_sessions`).
pub fn codex_log_roots() -> Vec<PathBuf> {
    codex_log_roots_for(&codex_home())
}

/// Pure helper computing Codex log roots under an explicit `codex_home_dir`.
pub fn codex_log_roots_for(codex_home_dir: &Path) -> Vec<PathBuf> {
    vec![
        codex_home_dir.join("sessions"),
        codex_home_dir.join("archived_sessions"),
    ]
}

/// Return the folders where Antigravity saves Gemini conversations, honoring
/// `ANTIGRAVITY_DATA_DIR`.
pub fn gemini_conversation_roots() -> Vec<PathBuf> {
    let env_dirs = std::env::var("ANTIGRAVITY_DATA_DIR").ok();
    gemini_conversation_roots_with(&user_home_dir(), env_dirs.as_deref())
}

/// Return the conversation folders for an explicit `home` and optional `ANTIGRAVITY_DATA_DIR`
/// (a comma-separated list).
///
/// T3 Code gives each of its Antigravity profiles a data folder of its own.
pub fn gemini_conversation_roots_with(home: &Path, data_dirs: Option<&str>) -> Vec<PathBuf> {
    let configured: Vec<PathBuf> = data_dirs
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|dir| !dir.is_empty())
        .map(|dir| conversations_folder(expand_tilde(dir, home)))
        .collect();
    if !configured.is_empty() {
        return configured;
    }

    let gemini = home.join(".gemini");
    let mut roots: Vec<PathBuf> = [
        gemini.join("antigravity"),
        gemini.join("antigravity-cli"),
        gemini.join("antigravity-ide"),
        gemini.join("antigravity-backup"),
        home.join(".config").join("antigravity"),
    ]
    .into_iter()
    .map(|app| app.join("conversations"))
    .collect();

    let t3_profiles = home.join(".t3/userdata/providers/antigravity");
    for profile in fs::read_dir(t3_profiles).into_iter().flatten().flatten() {
        let conversations = profile.path().join("antigravity-acp").join("conversations");
        if conversations.is_dir() {
            roots.push(conversations);
        }
    }
    roots
}

/// Return the `conversations` folder in `data_dir`, or `data_dir` itself if it has none.
fn conversations_folder(data_dir: PathBuf) -> PathBuf {
    let conversations = data_dir.join("conversations");
    if conversations.is_dir() {
        conversations
    } else {
        data_dir
    }
}

/// Open a file for reading with Windows share-delete (`FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE`).
///
/// Allows a running CLI to rotate, rename, or delete a session log while it is being scanned.
pub fn open_shared_read(path: &Path) -> std::io::Result<File> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_ALL)
            .open(path)
    }
    #[cfg(not(windows))]
    {
        OpenOptions::new().read(true).open(path)
    }
}

/// Read a JSONL file using share-delete, dropping giant lines and stripping a UTF-8 BOM.
///
/// The result is one string because the parsers in `claudemonitor-core` borrow every line for
/// as long as they run, so a line cannot be freed before the whole file is parsed.
fn read_bounded_jsonl_text(path: &Path) -> std::io::Result<String> {
    read_bounded_lines(BufReader::new(open_shared_read(path)?), MAX_LINE_BYTES)
}

/// Read all lines of `reader`, putting [`OVERSIZED_LINE_TEXT`] in place of each oversized one.
fn read_bounded_lines(mut reader: impl BufRead, max_line_bytes: usize) -> std::io::Result<String> {
    let mut output = String::new();
    let mut line = Vec::new();
    let mut is_first_line = true;

    while let Some(fits) = read_line_capped(&mut reader, &mut line, max_line_bytes)? {
        if fits {
            let decoded = String::from_utf8_lossy(&line);
            let text = match decoded.strip_prefix('\u{feff}') {
                Some(stripped) if is_first_line => stripped,
                _ => &decoded,
            };
            output.push_str(text);
        } else {
            output.push_str(OVERSIZED_LINE_TEXT);
        }
        is_first_line = false;
    }
    Ok(output)
}

/// Read the next line into `line`, which never holds more than `max_line_bytes + 1` bytes.
///
/// Returns whether the line fits, or `None` at the end of the file. The rest of a line that
/// does not fit is skipped without being stored.
fn read_line_capped(
    reader: &mut impl BufRead,
    line: &mut Vec<u8>,
    max_line_bytes: usize,
) -> std::io::Result<Option<bool>> {
    line.clear();
    let limit = max_line_bytes as u64 + 1;
    if reader.by_ref().take(limit).read_until(b'\n', line)? == 0 {
        return Ok(None);
    }
    if line.len() <= max_line_bytes {
        return Ok(Some(true));
    }
    if line.last() != Some(&b'\n') {
        reader.skip_until(b'\n')?;
    }
    Ok(Some(false))
}

/// Extract `(mtime_ns, size)` metadata stamp for cache invalidation.
fn file_stamp(path: &Path) -> std::io::Result<(i64, u64)> {
    let meta = fs::metadata(path)?;
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos().min(i64::MAX as u128) as i64)
        .unwrap_or(0);
    Ok((mtime_ns, meta.len()))
}

/// Stamp a conversation database together with its `-wal` file, which holds the newest rows.
fn database_stamp(path: &Path) -> std::io::Result<(i64, u64)> {
    let (mtime_ns, size) = file_stamp(path)?;
    let mut wal_path = path.as_os_str().to_owned();
    wal_path.push("-wal");
    Ok(match file_stamp(Path::new(&wal_path)) {
        Ok((wal_mtime_ns, wal_size)) if wal_size > 0 => {
            (mtime_ns.max(wal_mtime_ns), size.saturating_add(wal_size))
        }
        _ => (mtime_ns, size),
    })
}

/// Read and decode one Gemini conversation database without changing it.
fn read_gemini_conversation(path: &Path) -> Result<ParsedLog, StoreError> {
    let db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    db.busy_timeout(CONVERSATION_BUSY_TIMEOUT)?;
    let rows = load_conversation_rows(&db)?;
    let session_id = path.file_stem().unwrap_or_default().to_string_lossy();
    let file_time: DateTime<Utc> = fs::metadata(path)?.modified()?.into();
    let records = parse_gemini_conversation(&rows, &session_id, file_time).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "conversation row is damaged",
        )
    })?;
    Ok(ParsedLog {
        records,
        ..ParsedLog::default()
    })
}

/// Load the usage rows of a conversation. A table that is not there gives no rows.
fn load_conversation_rows(db: &Connection) -> Result<ConversationRows, rusqlite::Error> {
    let tables: HashSet<String> = db
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table'")?
        .query_map([], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    let blobs_of = |table: &str, sql: &str| {
        if tables.contains(table) {
            load_indexed_blobs(db, sql)
        } else {
            Ok(Vec::new())
        }
    };
    let trajectory = if tables.contains("trajectory_metadata_blob") {
        db.query_row(
            "SELECT data FROM trajectory_metadata_blob WHERE data IS NOT NULL LIMIT 1",
            [],
            |row| row.get(0),
        )
        .optional()?
    } else {
        None
    };
    Ok(ConversationRows {
        generations: blobs_of(
            "gen_metadata",
            "SELECT idx, data FROM gen_metadata WHERE data IS NOT NULL ORDER BY idx",
        )?,
        steps: blobs_of(
            "steps",
            "SELECT idx, metadata FROM steps WHERE metadata IS NOT NULL ORDER BY idx",
        )?,
        trajectory,
    })
}

/// Load rows of an index column and a blob column.
fn load_indexed_blobs(db: &Connection, sql: &str) -> Result<Vec<IndexedBlob>, rusqlite::Error> {
    db.prepare(sql)?
        .query_map([], |row| {
            Ok(IndexedBlob {
                index: row.get(0)?,
                data: row.get(1)?,
            })
        })?
        .collect()
}

/// Deterministic fallback session identifier derived from a file's normalized path.
fn fallback_session_id(path_key: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in path_key.as_bytes() {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{hash:016x}")
}

/// Recursively discover files that end with `extension` under `roots`.
///
/// A root can itself be a link, because users move their log folder to another drive. Links
/// inside a root are not followed, so a scan cannot leave the root or loop.
fn discover_log_files(
    provider: ProviderId,
    roots: &[PathBuf],
    extension: &str,
    warnings: &mut Vec<String>,
) -> (BTreeMap<String, PathBuf>, bool) {
    let mut files = BTreeMap::new();
    let mut had_error = false;
    let mut noted_compressed = false;

    for root in roots {
        match fs::metadata(root) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => continue,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => {
                tracing::warn!(provider = provider.key(), root = %root.display(), error = %err, "log root unreadable");
                had_error = true;
                continue;
            }
        }

        let mut stack = vec![root.clone()];
        while let Some(dir) = stack.pop() {
            let entries = match fs::read_dir(&dir) {
                Ok(entries) => entries,
                Err(err) => {
                    tracing::warn!(provider = provider.key(), dir = %dir.display(), error = %err, "log directory unreadable");
                    had_error = true;
                    continue;
                }
            };
            for entry_res in entries {
                let entry = match entry_res {
                    Ok(e) => e,
                    Err(_) => {
                        had_error = true;
                        continue;
                    }
                };
                let path = entry.path();
                let Ok(file_type) = entry.file_type() else {
                    had_error = true;
                    continue;
                };
                if file_type.is_symlink() {
                    continue;
                }
                if file_type.is_dir() {
                    stack.push(path);
                    continue;
                }
                if file_type.is_file() {
                    let name = entry.file_name();
                    let name_str = name.to_string_lossy();
                    if name_str.ends_with(extension) {
                        let key = fs::canonicalize(&path)
                            .unwrap_or_else(|_| path.clone())
                            .to_string_lossy()
                            .into_owned();
                        files.insert(key, path);
                    } else if (name_str.ends_with(".jsonl.zst") || name_str.ends_with(".jsonl.gz"))
                        && !noted_compressed
                    {
                        noted_compressed = true;
                        warnings.push(format!(
                            "{}: compressed logs are not supported (partial history)",
                            provider.key()
                        ));
                    }
                }
            }
        }
    }

    if had_error {
        warnings.push(format!(
            "{}: some log folders are unreadable; cached history retained",
            provider.key()
        ));
    }

    (files, had_error)
}

/// Check if a `rusqlite::Error` indicates a corrupt or non-SQLite database file.
fn is_corrupt_sqlite_error(err: &rusqlite::Error) -> bool {
    matches!(
        err.sqlite_error_code(),
        Some(ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase)
    )
}

/// Tell whether the `files` table exists with every column this app reads and writes.
fn has_cache_columns(conn: &Connection) -> Result<bool, rusqlite::Error> {
    let mut stmt = conn.prepare("SELECT name FROM pragma_table_info('files')")?;
    let columns: HashSet<String> = stmt
        .query_map([], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    Ok(CACHE_COLUMNS.iter().all(|name| columns.contains(*name)))
}

/// Initialize or reset the disposable cache schema on `conn`.
///
/// The columns are checked as well as the version: the Python app numbers its own schema with
/// the same `user_version`, so a file of its can carry any number.
fn init_cache_schema(conn: &mut Connection) -> Result<(), rusqlite::Error> {
    conn.busy_timeout(SQLITE_BUSY_TIMEOUT)?;
    let _ = conn.pragma_update(None, "journal_mode", "WAL");
    let version: i32 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if version != SESSION_CACHE_VERSION || !has_cache_columns(conn)? {
        conn.execute("DROP TABLE IF EXISTS files", [])?;
        conn.pragma_update(None, "user_version", SESSION_CACHE_VERSION)?;
    }
    conn.execute(
        "CREATE TABLE IF NOT EXISTS files (
            path TEXT PRIMARY KEY,
            provider TEXT NOT NULL,
            mtime_ns INTEGER NOT NULL,
            size INTEGER NOT NULL,
            parsed_records_json TEXT NOT NULL,
            skipped_lines INTEGER NOT NULL DEFAULT 0,
            excluded_fork_replay INTEGER NOT NULL DEFAULT 0
        )",
        [],
    )?;
    Ok(())
}

/// Rename a corrupt SQLite cache file aside so a fresh cache can be rebuilt from local logs.
fn quarantine_corrupt_db(path: &Path) -> std::io::Result<()> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(SESSION_DB_FILE_NAME);
    let backup = path.with_file_name(format!("{file_name}.corrupt-{nanos}"));
    fs::rename(path, backup)
}

/// SQLite-backed per-file cache for local CLI session logs.
pub struct SessionHistoryStore {
    path: PathBuf,
    scan_lock: Mutex<()>,
}

impl SessionHistoryStore {
    /// Construct a store at `path` (creates the file lazily on first scan).
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            scan_lock: Mutex::new(()),
        }
    }

    /// Return the SQLite cache file path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Scan `roots` for `.jsonl` files, reusing cached parsed records for unchanged files.
    pub fn scan_roots<F>(
        &self,
        provider: ProviderId,
        roots: &[PathBuf],
        parse_fn: F,
    ) -> Result<Vec<UsageRecord>, StoreError>
    where
        F: Fn(&str, &str) -> ParsedLog,
    {
        Ok(self.scan_roots_detailed(provider, roots, parse_fn)?.records)
    }

    /// Scan `roots` and return records alongside cache hit/miss counters and warnings.
    pub fn scan_roots_detailed<F>(
        &self,
        provider: ProviderId,
        roots: &[PathBuf],
        parse_fn: F,
    ) -> Result<SessionScanResult, StoreError>
    where
        F: Fn(&str, &str) -> ParsedLog,
    {
        let read_jsonl = |path: &Path, path_key: &str| {
            let content = read_bounded_jsonl_text(path)?;
            Ok(parse_fn(&content, &fallback_session_id(path_key)))
        };
        self.scan_files(
            provider,
            roots,
            &LogFileFormat {
                extension: ".jsonl",
                stamp: file_stamp,
                read: &read_jsonl,
            },
        )
    }

    /// Scan `roots` for Gemini conversation databases, reusing the cache for unchanged files.
    pub fn scan_gemini_conversations(
        &self,
        roots: &[PathBuf],
    ) -> Result<SessionScanResult, StoreError> {
        self.scan_files(
            ProviderId::Gemini,
            roots,
            &LogFileFormat {
                extension: ".db",
                stamp: database_stamp,
                read: &|path, _| read_gemini_conversation(path),
            },
        )
    }

    /// Scan the files of one format, and rebuild the cache database if it is damaged.
    fn scan_files(
        &self,
        provider: ProviderId,
        roots: &[PathBuf],
        format: &LogFileFormat<'_>,
    ) -> Result<SessionScanResult, StoreError> {
        let _guard = self.scan_lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }

        match self.scan_once(provider, roots, format) {
            Ok(result) => Ok(result),
            Err(StoreError::Sqlite(ref err)) if is_corrupt_sqlite_error(err) => {
                tracing::warn!(path = %self.path.display(), error = %err, "rebuilding corrupt session cache");
                quarantine_corrupt_db(&self.path)?;
                let mut rebuilt = self.scan_once(provider, roots, format)?;
                rebuilt
                    .warnings
                    .push("Damaged usage cache rebuilt from available local logs.".to_string());
                Ok(rebuilt)
            }
            Err(err) => Err(err),
        }
    }

    /// Run one transactional scan against the cache database.
    fn scan_once(
        &self,
        provider: ProviderId,
        roots: &[PathBuf],
        format: &LogFileFormat<'_>,
    ) -> Result<SessionScanResult, StoreError> {
        let mut conn = Connection::open(&self.path)?;
        init_cache_schema(&mut conn)?;

        let cached = load_provider_cache(&conn, provider)?;
        let mut warnings = Vec::new();
        let (discovered, had_walk_error) =
            discover_log_files(provider, roots, format.extension, &mut warnings);

        let tx = conn.transaction()?;
        let mut records = Vec::new();
        let mut files_parsed = 0usize;
        let mut files_cached = 0usize;
        let mut seen_keys = HashSet::with_capacity(discovered.len());

        for (path_key, file_path) in &discovered {
            seen_keys.insert(path_key.as_str());
            let cached_entry = cached.get(path_key);
            let cached_records: Vec<UsageRecord> = cached_entry
                .and_then(|entry| serde_json::from_str(&entry.parsed_records_json).ok())
                .unwrap_or_default();

            let (mtime_ns, size) = match (format.stamp)(file_path) {
                Ok(stamp) => stamp,
                Err(err) => {
                    tracing::warn!(path = %file_path.display(), error = %err, "failed to stat log file; keeping cache");
                    records.extend(cached_records);
                    warnings.push(format!(
                        "{}: some logs are unreadable; cached history retained",
                        provider.key()
                    ));
                    continue;
                }
            };

            if let Some(entry) = cached_entry
                && entry.mtime_ns == mtime_ns
                && entry.size == size
                && let Ok(decoded) =
                    serde_json::from_str::<Vec<UsageRecord>>(&entry.parsed_records_json)
            {
                if entry.excluded_fork_replay {
                    warnings.push(format!(
                        "{}: forked session replay excluded (partial history)",
                        provider.key()
                    ));
                }
                records.extend(decoded);
                files_cached += 1;
                continue;
            }

            let parsed = match (format.read)(file_path, path_key) {
                Ok(parsed) => parsed,
                Err(err) => {
                    tracing::warn!(path = %file_path.display(), error = %err, "failed to read log file; keeping cache");
                    records.extend(cached_records);
                    warnings.push(format!(
                        "{}: some logs are unreadable; cached history retained",
                        provider.key()
                    ));
                    continue;
                }
            };

            if parsed.excluded_fork_replay {
                warnings.push(format!(
                    "{}: forked session replay excluded (partial history)",
                    provider.key()
                ));
            }
            let encoded = serde_json::to_string(&parsed.records)?;
            tx.execute(
                "INSERT OR REPLACE INTO files
                 (path, provider, mtime_ns, size, parsed_records_json, skipped_lines, excluded_fork_replay)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    path_key,
                    provider.key(),
                    mtime_ns,
                    size as i64,
                    encoded,
                    parsed.skipped_lines as i64,
                    i64::from(parsed.excluded_fork_replay),
                ],
            )?;

            records.extend(parsed.records);
            files_parsed += 1;
        }

        for (cached_path, entry) in &cached {
            if !seen_keys.contains(cached_path.as_str()) {
                if had_walk_error {
                    if let Ok(decoded) =
                        serde_json::from_str::<Vec<UsageRecord>>(&entry.parsed_records_json)
                    {
                        records.extend(decoded);
                    }
                } else {
                    tx.execute("DELETE FROM files WHERE path = ?1", params![cached_path])?;
                }
            }
        }

        tx.commit()?;
        warnings.sort();
        warnings.dedup();

        Ok(SessionScanResult {
            records,
            warnings,
            files_parsed,
            files_cached,
        })
    }
}

/// Load all cached file entries currently stored for `provider`.
fn load_provider_cache(
    conn: &Connection,
    provider: ProviderId,
) -> Result<HashMap<String, CachedFileEntry>, rusqlite::Error> {
    let mut stmt = conn.prepare(
        "SELECT path, mtime_ns, size, parsed_records_json, excluded_fork_replay
         FROM files
         WHERE provider = ?1",
    )?;
    let rows = stmt.query_map([provider.key()], |row| {
        let size_i64: i64 = row.get(2)?;
        let excluded: i64 = row.get(4)?;
        Ok((
            row.get::<_, String>(0)?,
            CachedFileEntry {
                mtime_ns: row.get(1)?,
                size: size_i64.max(0) as u64,
                parsed_records_json: row.get(3)?,
                excluded_fork_replay: excluded != 0,
            },
        ))
    })?;
    let mut map = HashMap::new();
    for item in rows {
        let (path, entry) = item?;
        map.insert(path, entry);
    }
    Ok(map)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{TimeZone, Utc};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tempfile::tempdir;

    fn sample_record(
        provider: ProviderId,
        session: &str,
        response: &str,
        tokens: u64,
    ) -> UsageRecord {
        UsageRecord {
            provider,
            session_id: session.to_string(),
            response_id: response.to_string(),
            timestamp: Utc.with_ymd_and_hms(2026, 6, 20, 12, 0, 0).unwrap(),
            model: "claude-sonnet-4-5".to_string(),
            project_path: Some("C:\\repo".to_string()),
            input_tokens: tokens,
            output_tokens: 10,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            cache_write_long_tokens: 0,
            service_tier: None,
            turn_id: None,
            reconciled_mirror: None,
            is_main_copy: true,
        }
    }

    #[test]
    fn log_roots_match_python_conventions() {
        let tmp = tempdir().unwrap();
        assert_eq!(
            claude_log_roots_with(tmp.path(), Some("C:\\custom-claude")),
            vec![PathBuf::from("C:\\custom-claude").join("projects")]
        );
        assert_eq!(
            claude_log_roots_with(tmp.path(), None),
            vec![
                tmp.path().join(".claude").join("projects"),
                tmp.path().join(".config").join("claude").join("projects"),
            ]
        );
        assert_eq!(
            codex_log_roots_for(&tmp.path().join("cx")),
            vec![
                tmp.path().join("cx").join("sessions"),
                tmp.path().join("cx").join("archived_sessions"),
            ]
        );
    }

    #[test]
    fn open_shared_read_allows_rename_and_delete_while_open() {
        let tmp = tempdir().unwrap();
        let original = tmp.path().join("live.jsonl");
        let rotated = tmp.path().join("archived.jsonl");
        fs::write(&original, "line1\nline2\n").unwrap();

        let mut file = open_shared_read(&original).expect("open with share-delete");
        fs::rename(&original, &rotated).expect("rename while open must succeed");

        let mut content = String::new();
        file.read_to_string(&mut content).unwrap();
        assert_eq!(content, "line1\nline2\n");
    }

    #[test]
    fn capped_lines_never_hold_more_than_the_limit() {
        let mut reader = BufReader::new(&b"1234\n12345\n123456789\nab"[..]);
        let mut line = Vec::new();
        let mut seen = Vec::new();
        while let Some(fits) = read_line_capped(&mut reader, &mut line, 5).unwrap() {
            assert!(line.len() <= 6);
            seen.push((fits, line.first().copied()));
        }
        let expected = [
            (true, Some(b'1')),
            (false, Some(b'1')),
            (false, Some(b'1')),
            (true, Some(b'a')),
        ];
        assert_eq!(seen, expected);
    }

    #[test]
    fn bounded_lines_keep_order_and_strip_only_a_leading_bom() {
        let text = "\u{feff}ab\n0123456789\n\u{feff}c\n0123456789";
        let read = read_bounded_lines(text.as_bytes(), 6).unwrap();
        assert_eq!(
            read,
            format!("ab\n{OVERSIZED_LINE_TEXT}\u{feff}c\n{OVERSIZED_LINE_TEXT}")
        );
        assert_eq!(read_bounded_lines(&b""[..], 6).unwrap(), "");
    }

    #[test]
    fn scan_roots_caches_unchanged_files_and_reparses_on_change() {
        let tmp = tempdir().unwrap();
        let root = tmp.path().join("logs");
        let nested = root.join("proj");
        fs::create_dir_all(&nested).unwrap();
        let log_file = nested.join("s1.jsonl");
        fs::write(&log_file, "100\n").unwrap();

        let store = SessionHistoryStore::new(tmp.path().join("session-usage.sqlite3"));
        let parse_calls = AtomicUsize::new(0);

        let parser = |content: &str, fallback: &str| {
            parse_calls.fetch_add(1, Ordering::SeqCst);
            let tokens: u64 = content.trim().parse().unwrap_or(0);
            ParsedLog {
                records: vec![sample_record(ProviderId::Claude, fallback, "r1", tokens)],
                skipped_lines: 0,
                excluded_fork_replay: false,
            }
        };

        let r1 = store
            .scan_roots_detailed(ProviderId::Claude, std::slice::from_ref(&root), parser)
            .unwrap();
        assert_eq!(r1.files_parsed, 1);
        assert_eq!(r1.files_cached, 0);
        assert_eq!(r1.records.len(), 1);
        assert_eq!(r1.records[0].input_tokens, 100);

        let r2 = store
            .scan_roots_detailed(ProviderId::Claude, std::slice::from_ref(&root), parser)
            .unwrap();
        assert_eq!(r2.files_parsed, 0);
        assert_eq!(r2.files_cached, 1);
        assert_eq!(parse_calls.load(Ordering::SeqCst), 1);
        assert_eq!(r2.records[0].input_tokens, 100);

        fs::write(&log_file, "2500\n").unwrap();
        let r3 = store
            .scan_roots_detailed(ProviderId::Claude, std::slice::from_ref(&root), parser)
            .unwrap();
        assert_eq!(r3.files_parsed, 1);
        assert_eq!(r3.records[0].input_tokens, 2500);

        fs::remove_file(&log_file).unwrap();
        let r4 = store
            .scan_roots(ProviderId::Claude, std::slice::from_ref(&root), parser)
            .unwrap();
        assert!(r4.is_empty());
    }

    #[test]
    fn corrupt_cache_database_is_rebuilt_from_logs() {
        let tmp = tempdir().unwrap();
        let root = tmp.path().join("logs");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("a.jsonl"), "77\n").unwrap();

        let db = tmp.path().join("session-usage.sqlite3");
        fs::write(&db, b"not a sqlite file").unwrap();

        let store = SessionHistoryStore::new(db);
        let res = store
            .scan_roots_detailed(ProviderId::Claude, &[root], |content, fallback| ParsedLog {
                records: vec![sample_record(
                    ProviderId::Claude,
                    fallback,
                    "r1",
                    content.trim().parse().unwrap_or(0),
                )],
                skipped_lines: 0,
                excluded_fork_replay: false,
            })
            .unwrap();

        assert_eq!(res.records.len(), 1);
        assert_eq!(res.records[0].input_tokens, 77);
        assert!(!res.warnings.is_empty());
    }

    #[test]
    fn transient_read_failure_retains_cached_records() {
        let tmp = tempdir().unwrap();
        let root = tmp.path().join("logs");
        fs::create_dir_all(&root).unwrap();
        let log_file = root.join("locked.jsonl");
        fs::write(&log_file, "321\n").unwrap();

        let store = SessionHistoryStore::new(tmp.path().join("session-usage.sqlite3"));
        let parser = |content: &str, fallback: &str| ParsedLog {
            records: vec![sample_record(
                ProviderId::Claude,
                fallback,
                "r1",
                content.trim().parse().unwrap_or(0),
            )],
            skipped_lines: 0,
            excluded_fork_replay: false,
        };

        // Populate cache on first scan.
        let initial = store
            .scan_roots(ProviderId::Claude, std::slice::from_ref(&root), parser)
            .unwrap();
        assert_eq!(initial.len(), 1);
        assert_eq!(initial[0].input_tokens, 321);

        // Modify file size and hold an exclusive lock (share_mode(0)) to force a transient read error.
        #[cfg(windows)]
        {
            use std::io::Write;
            use std::os::windows::fs::OpenOptionsExt;

            let mut exclusive = OpenOptions::new()
                .read(true)
                .write(true)
                .share_mode(0)
                .open(&log_file)
                .unwrap();
            exclusive.write_all(b"999999\n").unwrap();
            exclusive.flush().unwrap();

            let res = store
                .scan_roots_detailed(ProviderId::Claude, std::slice::from_ref(&root), parser)
                .unwrap();
            assert_eq!(res.records.len(), 1);
            assert_eq!(res.records[0].input_tokens, 321);
            assert!(!res.warnings.is_empty());
        }
    }

    #[test]
    fn bom_is_stripped_and_providers_stay_isolated_in_shared_cache() {
        let tmp = tempdir().unwrap();
        let claude_root = tmp.path().join("claude");
        let codex_root = tmp.path().join("codex");
        fs::create_dir_all(&claude_root).unwrap();
        fs::create_dir_all(&codex_root).unwrap();

        // Write UTF-8 BOM before payload.
        fs::write(claude_root.join("c.jsonl"), "\u{feff}444\n").unwrap();
        fs::write(codex_root.join("x.jsonl"), "555\n").unwrap();

        let store = SessionHistoryStore::new(tmp.path().join("session-usage.sqlite3"));

        let c_records = store
            .scan_roots(
                ProviderId::Claude,
                std::slice::from_ref(&claude_root),
                |content, fb| {
                    assert!(!content.starts_with('\u{feff}'));
                    ParsedLog {
                        records: vec![sample_record(
                            ProviderId::Claude,
                            fb,
                            "c1",
                            content.trim().parse().unwrap(),
                        )],
                        skipped_lines: 0,
                        excluded_fork_replay: false,
                    }
                },
            )
            .unwrap();
        assert_eq!(c_records.len(), 1);
        assert_eq!(c_records[0].input_tokens, 444);

        let x_records = store
            .scan_roots(
                ProviderId::Codex,
                std::slice::from_ref(&codex_root),
                |content, fb| ParsedLog {
                    records: vec![sample_record(
                        ProviderId::Codex,
                        fb,
                        "x1",
                        content.trim().parse().unwrap(),
                    )],
                    skipped_lines: 0,
                    excluded_fork_replay: false,
                },
            )
            .unwrap();
        assert_eq!(x_records.len(), 1);
        assert_eq!(x_records[0].input_tokens, 555);

        // Rescanning Claude still hits cache (Codex scan did not evict Claude rows).
        let c_rescan = store
            .scan_roots_detailed(ProviderId::Claude, &[claude_root], |_, _| {
                panic!("claude file should still be cached")
            })
            .unwrap();
        assert_eq!(c_rescan.files_cached, 1);
        assert_eq!(c_rescan.records[0].input_tokens, 444);
    }
}
