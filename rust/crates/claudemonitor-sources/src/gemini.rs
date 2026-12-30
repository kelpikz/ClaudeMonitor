//! Gemini usage source: runs `agy usage --json` (Antigravity CLI 1.5.22 or later), as T3 Code does.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use claudemonitor_core::models::{FetchError, ProviderId, Reading, UsageWindow};
use claudemonitor_core::time::{Clock, ObservedAt, ResetsAt, SystemClock};
use serde_json::Value;

use crate::claude::user_home_dir;
use crate::cli_runner::{CliProcessOutput, CliRunner, run_cli_process_with_env};
use crate::cli_session::EnvChange;
use crate::source::ReadingSource;

/// Default Antigravity CLI executable name.
pub const DEFAULT_GEMINI_PROGRAM: &str = "agy";

/// Default timeout for one usage check. The command needs about 7 seconds.
pub const DEFAULT_GEMINI_TIMEOUT: Duration = Duration::from_secs(30);

/// Log file for the checks. Without it, `agy` makes a new log file for each run.
const PROBE_LOG_FILE_NAME: &str = "claudemonitor-agy.log";

/// Five-hour and weekly limits, in this order.
type UsageWindows = (Option<UsageWindow>, Option<UsageWindow>);

/// Build the argv that prints the account limits as JSON. It sends no message to a model.
pub fn gemini_usage_args(log_file: &Path) -> Vec<String> {
    vec![
        "--log-file".to_string(),
        log_file.to_string_lossy().into_owned(),
        "usage".to_string(),
        "--json".to_string(),
    ]
}

/// Build the environment changes for a check: `agy` must not update itself each minute.
pub fn gemini_probe_env_changes() -> Vec<EnvChange> {
    vec![EnvChange::Set(
        "AGY_CLI_DISABLE_AUTO_UPDATE".to_string(),
        "true".to_string(),
    )]
}

/// Read the five-hour and weekly Gemini limits from the reply of `agy usage --json`.
///
/// Antigravity also has a limit for the Claude and GPT models (`3p-*`), which is left out.
pub fn parse_gemini_usage(stdout: &str) -> Result<UsageWindows, FetchError> {
    let reply: Value = serde_json::from_str(stdout).map_err(|_| FetchError::BadResponse)?;
    let is_usage_reply = reply["status"] == "SUCCESS" && reply["command"]["name"] == "usage";
    let groups = reply["command"]["data"]["groups"]
        .as_array()
        .filter(|_| is_usage_reply)
        .ok_or(FetchError::BadResponse)?;
    let gemini_buckets = groups
        .iter()
        .filter_map(|group| group["buckets"].as_array())
        .flatten()
        .filter(|bucket| {
            bucket["id"]
                .as_str()
                .is_some_and(|id| id.starts_with("gemini-"))
        });

    let mut five_hour = None;
    let mut seven_day = None;
    let mut is_five_hour_disabled = false;
    for bucket in gemini_buckets {
        let is_disabled = bucket["disabled"] == true;
        match bucket["window"].as_str() {
            Some("5h") if is_disabled => is_five_hour_disabled = true,
            Some("5h") => five_hour = parse_bucket(bucket)?,
            Some("weekly") if !is_disabled => seven_day = parse_bucket(bucket)?,
            _ => {}
        }
    }
    // The five-hour limit is off when the week is used up, so the weekly limit decides.
    if is_five_hour_disabled {
        five_hour.clone_from(&seven_day);
    }
    if five_hour.is_none() && seven_day.is_none() {
        return Err(FetchError::NoData);
    }
    Ok((five_hour, seven_day))
}

/// Read one limit. A bucket without a remaining part gives no limit.
fn parse_bucket(bucket: &Value) -> Result<Option<UsageWindow>, FetchError> {
    let remaining = &bucket["remaining_fraction"];
    if remaining.is_null() {
        return Ok(None);
    }
    let remaining = remaining.as_f64().ok_or(FetchError::BadResponse)?;
    Ok(Some(UsageWindow {
        utilization_pct: ((1.0 - remaining) * 100.0).clamp(0.0, 100.0),
        resets_at: parse_reset_time(&bucket["reset_time"])?,
    }))
}

/// Read a reset time. A missing time and the epoch both mean "no reset planned".
fn parse_reset_time(value: &Value) -> Result<Option<ResetsAt>, FetchError> {
    if value.is_null() {
        return Ok(None);
    }
    let time = value
        .as_str()
        .and_then(|text| DateTime::parse_from_rfc3339(text).ok())
        .ok_or(FetchError::BadResponse)?;
    Ok((time.timestamp() > 0).then(|| ResetsAt(time.with_timezone(&Utc))))
}

/// Classify the error text of a failed `agy usage` run.
pub fn classify_gemini_error(detail: &str) -> FetchError {
    let detail = detail.to_ascii_lowercase();
    let has_any = |parts: &[&str]| parts.iter().any(|part| detail.contains(part));
    if has_any(&["sign in", "not signed in", "not logged in"]) {
        FetchError::NoCredentials
    } else if has_any(&["unexpected argument", "unknown command"]) {
        FetchError::BadResponse
    } else if has_any(&["429", "too many requests", "rate limit"]) {
        FetchError::RateLimited
    } else if has_any(&["timed out", "timeout", "deadline exceeded"]) {
        FetchError::Timeout
    } else if has_any(&[
        "no such host",
        "connection refused",
        "connection reset",
        "network",
        "offline",
        "dns",
    ]) {
        FetchError::Offline
    } else {
        FetchError::Unknown
    }
}

/// Turn one finished `agy usage` run into the limits or an error.
fn read_usage_output(output: &CliProcessOutput) -> Result<UsageWindows, FetchError> {
    if let Some(reason) = &output.spawn_error {
        tracing::warn!(%reason, "gemini CLI spawn failed");
        return Err(FetchError::Unknown);
    }
    if output.timed_out {
        tracing::warn!("gemini usage check timed out");
        return Err(FetchError::Timeout);
    }
    if output.exit_code != Some(0) {
        let detail = output.stderr.trim();
        let error = classify_gemini_error(detail);
        if error == FetchError::BadResponse {
            tracing::warn!(%detail, "gemini usage needs Antigravity CLI 1.5.22 or later");
        } else {
            tracing::warn!(%detail, exit_code = ?output.exit_code, "gemini usage check failed");
        }
        return Err(error);
    }
    parse_gemini_usage(&output.stdout).inspect_err(|error| {
        tracing::warn!(?error, "gemini usage reply has no usable limits");
    })
}

/// Read the `model` setting from the text of the Antigravity CLI `settings.json`.
pub fn extract_gemini_default_model(settings_json: &str) -> String {
    serde_json::from_str::<Value>(settings_json)
        .ok()
        .and_then(|settings| {
            settings["model"]
                .as_str()
                .map(|name| name.trim().to_string())
        })
        .unwrap_or_default()
}

/// Usage source for Google Gemini, backed by the Antigravity CLI.
pub struct GeminiCliSource {
    program: String,
    timeout: Duration,
    clock: Arc<dyn Clock>,
    cli_runner: Arc<CliRunner>,
}

impl GeminiCliSource {
    /// Create a source that shares `cli_runner`'s per-provider lock.
    pub fn new(cli_runner: Arc<CliRunner>) -> Self {
        Self {
            program: DEFAULT_GEMINI_PROGRAM.to_string(),
            timeout: DEFAULT_GEMINI_TIMEOUT,
            clock: Arc::new(SystemClock),
            cli_runner,
        }
    }

    /// Override the executable path or name (used by tests).
    pub fn with_program(mut self, program: impl Into<String>) -> Self {
        self.program = program.into();
        self
    }

    /// Override the timeout of one check.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Inject a fixed clock (used by tests).
    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }
}

impl ReadingSource for GeminiCliSource {
    fn provider(&self) -> ProviderId {
        ProviderId::Gemini
    }

    fn fetch(&self) -> Reading {
        let args = gemini_usage_args(&std::env::temp_dir().join(PROBE_LOG_FILE_NAME));
        let output = self.cli_runner.with_provider_lock(ProviderId::Gemini, || {
            run_cli_process_with_env(
                &self.program,
                &args,
                &gemini_probe_env_changes(),
                self.timeout,
            )
        });
        let (windows, error) = match read_usage_output(&output) {
            Ok(windows) => (windows, None),
            Err(error) => ((None, None), Some(error)),
        };
        Reading {
            provider: ProviderId::Gemini,
            observed_at: ObservedAt(self.clock.now_utc()),
            five_hour: windows.0,
            seven_day: windows.1,
            error,
            status_code: None,
            retry_after_seconds: None,
        }
    }

    fn default_model(&self) -> String {
        let settings = user_home_dir().join(".gemini/antigravity-cli/settings.json");
        std::fs::read_to_string(settings)
            .map(|text| extract_gemini_default_model(&text))
            .unwrap_or_default()
    }
}
