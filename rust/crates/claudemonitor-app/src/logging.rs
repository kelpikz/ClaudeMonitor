//! Rotating log file writer (`1 MB × 3` backups) and reading log formatters.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use claudemonitor_core::models::{CliReply, NudgeReason, ProviderId, Reading};
use claudemonitor_sources::config_store::app_data_dir;
use tracing::level_filters::LevelFilter;
use tracing_subscriber::filter::Targets;
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

/// Maximum size of the active log file before rotation (1 MiB).
pub const MAX_LOG_BYTES: u64 = 1024 * 1024;

/// Number of rotated backup files retained (`.1`, `.2`, `.3`).
pub const LOG_BACKUP_COUNT: usize = 3;

/// Return the default log directory `%APPDATA%\claudemonitor`.
pub fn default_log_dir() -> PathBuf {
    app_data_dir()
}

/// Return the default active log file path `%APPDATA%\claudemonitor\claudemonitor.log`.
pub fn default_log_path() -> PathBuf {
    default_log_dir().join("claudemonitor.log")
}

/// File writer that rotates `path` -> `path.1` -> ... -> `path.<max_backups>` when it reaches `max_bytes`.
pub struct RotatingFileWriter {
    path: PathBuf,
    max_bytes: u64,
    max_backups: usize,
    file: Option<File>,
    written: u64,
}

impl RotatingFileWriter {
    /// Open or create `path` for appending, rotating whenever size reaches `max_bytes`.
    pub fn new(path: PathBuf, max_bytes: u64, max_backups: usize) -> io::Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let file = open_for_append(&path)?;
        let written = file.metadata().map(|m| m.len()).unwrap_or(0);
        Ok(Self {
            path,
            max_bytes: max_bytes.max(1),
            max_backups,
            file: Some(file),
            written,
        })
    }

    /// Perform file rotation if writing `incoming` bytes would exceed `max_bytes`.
    ///
    /// When another program holds the log, it cannot be renamed. The same file is then used
    /// further, and rotation is tried again after another `max_bytes`.
    fn rotate_if_needed(&mut self, incoming: u64) -> io::Result<()> {
        if self.written == 0 || self.written.saturating_add(incoming) <= self.max_bytes {
            return Ok(());
        }
        if let Some(mut file) = self.file.take() {
            file.flush()?;
            // Drop `file` before renaming on Windows so `fs::rename` can move it cleanly.
        }
        self.written = 0;
        let _ = rotate_files(&self.path, self.max_backups);
        self.file = Some(open_for_append(&self.path)?);
        Ok(())
    }
}

impl Write for RotatingFileWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.rotate_if_needed(buf.len() as u64)?;
        let file = match self.file.as_mut() {
            Some(file) => file,
            // The last rotation could not open the log again.
            None => self.file.insert(open_for_append(&self.path)?),
        };
        let n = file.write(buf)?;
        self.written = self.written.saturating_add(n as u64);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        if let Some(file) = self.file.as_mut() {
            file.flush()?;
        }
        Ok(())
    }
}

/// Open or create the log so that every write goes to its end.
fn open_for_append(path: &Path) -> io::Result<File> {
    OpenOptions::new().create(true).append(true).open(path)
}

/// Make `path.1` free, then move `path` to it. With no backups, `path` is emptied.
///
/// Backups move up only as far as the first free number, so a rotation that failed at its
/// last step does not lose one more backup each time it is tried again.
fn rotate_files(path: &Path, max_backups: usize) -> io::Result<()> {
    if max_backups == 0 {
        return File::create(path).map(drop);
    }
    let first_free = (1..max_backups)
        .find(|&idx| !backup_path(path, idx).exists())
        .unwrap_or(max_backups);
    for idx in (1..first_free).rev() {
        // On Windows too, `rename` replaces an existing target.
        fs::rename(backup_path(path, idx), backup_path(path, idx + 1))?;
    }
    fs::rename(path, backup_path(path, 1))
}

/// Compute `<path>.<index>` (e.g. `claudemonitor.log.1`).
fn backup_path(path: &Path, index: usize) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(format!(".{index}"));
    PathBuf::from(os)
}

/// `tracing_subscriber::fmt::MakeWriter` backed by a shared [`RotatingFileWriter`].
#[derive(Clone)]
pub struct SharedRotatingWriter {
    inner: Arc<Mutex<RotatingFileWriter>>,
}

impl SharedRotatingWriter {
    /// Wrap a [`RotatingFileWriter`] for concurrent `tracing` subscribers.
    pub fn new(writer: RotatingFileWriter) -> Self {
        Self {
            inner: Arc::new(Mutex::new(writer)),
        }
    }
}

/// Guard implementing [`Write`] for one `tracing` event.
pub struct SharedRotatingGuard {
    inner: Arc<Mutex<RotatingFileWriter>>,
}

impl Write for SharedRotatingGuard {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.flush()
    }
}

impl<'a> MakeWriter<'a> for SharedRotatingWriter {
    type Writer = SharedRotatingGuard;

    fn make_writer(&'a self) -> Self::Writer {
        SharedRotatingGuard {
            inner: Arc::clone(&self.inner),
        }
    }
}

/// Initialize the global `tracing` subscriber writing to the rotating log file.
pub fn init_logging(log_path: PathBuf) -> io::Result<()> {
    let writer = RotatingFileWriter::new(log_path, MAX_LOG_BYTES, LOG_BACKUP_COUNT)?;
    let make_writer = SharedRotatingWriter::new(writer);
    let directives = std::env::var("RUST_LOG").ok();
    let file_layer = tracing_subscriber::fmt::layer()
        .with_ansi(false)
        .with_target(false)
        .with_writer(make_writer);

    let _ = tracing_subscriber::registry()
        .with(log_filter(directives.as_deref()))
        .with(file_layer)
        .try_init();
    Ok(())
}

/// Read `RUST_LOG` directives such as `warn,claudemonitor_app=debug`.
/// Without valid directives, log INFO and above.
pub fn log_filter(directives: Option<&str>) -> Targets {
    directives
        .and_then(|text| text.parse().ok())
        .unwrap_or_else(|| Targets::new().with_default(LevelFilter::INFO))
}

/// Log every panic before the usual handler sees it.
///
/// The release build has no console, so without this a panic would leave no trace.
pub fn install_panic_hook() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current();
        tracing::error!(thread = thread.name().unwrap_or("unnamed"), "{info}");
        previous(info);
    }));
}

/// Format one reading into `(is_error, message)` matching the `fetched <provider> 5h=.. 7d=..` convention.
pub fn format_reading_log(reading: &Reading) -> (bool, String) {
    let provider = reading.provider.key();
    if let Some(error) = reading.error {
        let mut detail = format!("fetch {provider} failed: {error:?}");
        if let Some(code) = reading.status_code {
            detail.push_str(&format!(" (status={code})"));
        }
        if let Some(retry) = reading.retry_after_seconds {
            detail.push_str(&format!(" (retry_after={retry}s)"));
        }
        return (true, detail);
    }

    let fmt_pct = |win: &Option<claudemonitor_core::models::UsageWindow>| -> String {
        win.as_ref()
            .map(|w| format!("{}%", w.utilization_pct.round() as i64))
            .unwrap_or_else(|| "—".to_string())
    };
    let line = format!(
        "fetched {provider} 5h={} 7d={}",
        fmt_pct(&reading.five_hour),
        fmt_pct(&reading.seven_day)
    );
    (false, line)
}

/// Emit one INFO line for a successful fetch or one WARNING line for a failed fetch.
pub fn log_reading(reading: &Reading) {
    let (is_error, line) = format_reading_log(reading);
    if is_error {
        tracing::warn!("{line}");
    } else {
        tracing::info!("{line}");
    }
}

/// Format one CLI nudge outcome into `(is_error, message)` naming the provider, reason,
/// token counts/cost on success, or the CLI's failure detail on failure.
pub fn format_nudge_log(
    provider: ProviderId,
    reason: Option<NudgeReason>,
    manual: bool,
    reply: &CliReply,
) -> (bool, String) {
    let kind = if manual { "manual" } else { "auto" };
    let reason_label = match reason {
        Some(NudgeReason::RenewToken) => "renew_token",
        Some(NudgeReason::WakeSession) => "wake_session",
        None => "run_now",
    };
    let duration = reply
        .duration_seconds
        .map(|s| format!(" duration={s:.1}s"))
        .unwrap_or_default();

    if reply.succeeded {
        let mut parts = Vec::new();
        if let Some(input) = reply.input_tokens {
            parts.push(format!("in={input}"));
        }
        if let Some(output) = reply.output_tokens {
            parts.push(format!("out={output}"));
        }
        if let Some(cost) = reply.cost_usd {
            parts.push(format!("cost=${cost:.4}"));
        }
        let metrics = if parts.is_empty() {
            "tokens=unknown".to_string()
        } else {
            parts.join(" ")
        };
        let line = format!(
            "nudge {} ({kind}, {reason_label}) succeeded: {metrics}{duration}",
            provider.key()
        );
        (false, line)
    } else {
        let detail = if reply.detail.trim().is_empty() {
            "unknown failure"
        } else {
            reply.detail.trim()
        };
        let line = format!(
            "nudge {} ({kind}, {reason_label}) failed: {detail}{duration}",
            provider.key()
        );
        (true, line)
    }
}

/// Emit one INFO line on a successful CLI nudge or one WARNING line on a failed CLI nudge.
pub fn log_nudge_result(
    provider: ProviderId,
    reason: Option<NudgeReason>,
    manual: bool,
    reply: &CliReply,
) {
    let (is_error, line) = format_nudge_log(provider, reason, manual, reply);
    if is_error {
        tracing::warn!("{line}");
    } else {
        tracing::info!("{line}");
    }
}
