//! Claude CLI usage source using the Claude Code stream-json control protocol
//! (`initialize` + `get_usage` with `skip_behaviors: true`), matching T3 Code.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use claudemonitor_core::models::{FetchError, ProviderId, Reading, UsageWindow};
use claudemonitor_core::time::{Clock, ObservedAt, ResetsAt, SystemClock};
use serde_json::{Value, json};

use crate::cli_runner::CliRunner;
use crate::cli_session::{EnvChange, JsonLineSession, SessionError};
use crate::source::ReadingSource;

/// Default Claude CLI executable name.
pub const DEFAULT_CLAUDE_PROGRAM: &str = "claude";

/// Default end-to-end timeout for a Claude CLI usage probe (matches T3 Code's probe budget).
pub const DEFAULT_CLAUDE_TIMEOUT: Duration = Duration::from_secs(20);

/// Request ID used for the `initialize` control request.
const INIT_REQUEST_ID: &str = "cm-init";

/// Request ID used for the `get_usage` control request.
const USAGE_REQUEST_ID: &str = "cm-usage";

/// Inline `--settings` JSON disabling all hooks so polling never fires `SessionStart` hooks.
const DISABLE_HOOKS_SETTINGS_JSON: &str = r#"{"disableAllHooks":true}"#;

/// Host Claude session variables stripped so a probe never joins a parent Claude session.
const CLAUDE_HOST_SESSION_VARS: &[&str] = &[
    "CLAUDECODE",
    "CLAUDE_CODE_SESSION_ID",
    "CLAUDE_CODE_HOST_SESSION_ID",
    "CLAUDE_CODE_CHILD_SESSION",
    "CLAUDE_CODE_SESSION_ATTENDED",
    "CLAUDE_CODE_MESSAGING_SOCKET",
    "CLAUDE_CODE_MESSAGING_TOKEN",
    "CLAUDE_CODE_EXECPATH",
    "CLAUDE_CODE_DESKTOP_APP_VERSION",
    "CLAUDE_EFFORT",
    "CLAUDE_PID",
    "CLAUDE_AGENT_SDK_VERSION",
];

/// Resolve the current user's home directory on Windows and Unix.
pub(crate) fn user_home_dir() -> PathBuf {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Return all default administrator `managed-mcp.json` paths for the current OS.
pub fn default_managed_mcp_paths() -> Vec<PathBuf> {
    #[cfg(windows)]
    {
        vec![
            PathBuf::from(r"C:\Program Files\ClaudeCode\managed-mcp.json"),
            PathBuf::from(r"C:\ProgramData\ClaudeCode\managed-mcp.json"),
        ]
    }
    #[cfg(target_os = "macos")]
    {
        vec![PathBuf::from(
            "/Library/Application Support/ClaudeCode/managed-mcp.json",
        )]
    }
    #[cfg(all(not(windows), not(target_os = "macos")))]
    {
        vec![PathBuf::from("/etc/claude-code/managed-mcp.json")]
    }
}

/// Return the primary administrator `managed-mcp.json` path for the current OS.
pub fn default_managed_mcp_path() -> PathBuf {
    default_managed_mcp_paths()
        .into_iter()
        .next()
        .unwrap_or_default()
}

/// Return true when an administrator `managed-mcp.json` exists at `path`.
///
/// Claude Code forbids `--strict-mcp-config` when `managed-mcp.json` is present.
pub fn has_managed_mcp_config(path: &Path) -> bool {
    path.is_file()
}

/// Return true when any candidate administrator `managed-mcp.json` path exists.
pub fn has_any_managed_mcp_config(paths: &[PathBuf]) -> bool {
    paths.iter().any(|path| has_managed_mcp_config(path))
}

/// Build the lean Claude CLI argv for a stream-json control-protocol usage probe.
///
/// Never passes `--bare` (which disables OAuth). Omits `--strict-mcp-config` when
/// `has_managed_mcp` is true, matching T3 Code's `ClaudeProvider.ts`.
pub fn claude_probe_args(has_managed_mcp: bool) -> Vec<String> {
    let mut args = vec![
        "-p".to_string(),
        "--input-format".to_string(),
        "stream-json".to_string(),
        "--output-format".to_string(),
        "stream-json".to_string(),
        "--verbose".to_string(),
        "--no-session-persistence".to_string(),
        "--tools=".to_string(),
        "--setting-sources=".to_string(),
        "--settings".to_string(),
        DISABLE_HOOKS_SETTINGS_JSON.to_string(),
    ];
    if !has_managed_mcp {
        args.push("--strict-mcp-config".to_string());
    }
    args
}

/// Build the environment overrides applied to Claude CLI probes, matching T3 Code.
pub fn claude_probe_env_changes() -> Vec<EnvChange> {
    let mut changes = vec![
        EnvChange::Set(
            "ENABLE_CLAUDEAI_MCP_SERVERS".to_string(),
            "false".to_string(),
        ),
        EnvChange::Set("CLAUDE_CODE_AUTO_CONNECT_IDE".to_string(), "0".to_string()),
        EnvChange::Set(
            "CLAUDE_CODE_IDE_SKIP_AUTO_INSTALL".to_string(),
            "1".to_string(),
        ),
        // Avoids a Windows `tasklist | findstr` process tree on every refresh.
        EnvChange::Remove("FORCE_CODE_TERMINAL".to_string()),
        EnvChange::Remove("ELECTRON_RUN_AS_NODE".to_string()),
    ];
    for var in CLAUDE_HOST_SESSION_VARS {
        changes.push(EnvChange::Remove((*var).to_string()));
    }
    changes
}

/// Build the `initialize` control request payload sent on stdin.
pub fn initialize_request_json(request_id: &str) -> Value {
    json!({
        "type": "control_request",
        "request_id": request_id,
        "request": {
            "subtype": "initialize"
        }
    })
}

/// Build the `get_usage` control request payload with `skip_behaviors: true`.
pub fn get_usage_request_json(request_id: &str) -> Value {
    json!({
        "type": "control_request",
        "request_id": request_id,
        "request": {
            "subtype": "get_usage",
            "skip_behaviors": true
        }
    })
}

/// Return true if `msg` is a `control_response` matching `request_id`.
pub fn is_control_response_for(msg: &Value, request_id: &str) -> bool {
    msg.get("type").and_then(Value::as_str) == Some("control_response")
        && msg
            .get("response")
            .and_then(|resp| resp.get("request_id"))
            .and_then(Value::as_str)
            == Some(request_id)
}

/// Extract the payload from a `control_response` message, or its error text on failure.
pub fn extract_control_response(msg: &Value) -> Result<&Value, String> {
    let resp = msg
        .get("response")
        .and_then(Value::as_object)
        .ok_or_else(|| "missing control_response.response object".to_string())?;
    let subtype = resp.get("subtype").and_then(Value::as_str).unwrap_or("");
    if subtype == "success" {
        resp.get("response")
            .ok_or_else(|| "missing success response payload".to_string())
    } else {
        let err = resp
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("control request failed");
        Err(err.to_string())
    }
}

/// Return whether Claude's `initialize` account object explicitly proves unauthenticated state.
///
/// Mirrors T3 Code's `claudeAuthStatus`: only first-party `tokenSource: "none"` with no
/// `apiKeySource`, `email`, or `subscriptionType` disproves authentication.
pub fn is_claude_unauthenticated(account: Option<&Value>) -> bool {
    let Some(obj) = account.and_then(Value::as_object) else {
        return false;
    };
    let api_provider = obj.get("apiProvider").and_then(Value::as_str);
    if api_provider.is_some_and(|provider| provider != "firstParty") {
        return false;
    }
    let token_source = obj.get("tokenSource").and_then(Value::as_str);
    if token_source != Some("none") {
        return false;
    }
    let has_api_key = obj
        .get("apiKeySource")
        .and_then(Value::as_str)
        .is_some_and(|src| !src.is_empty() && src != "none");
    let has_email = obj
        .get("email")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty());
    let has_subscription = obj
        .get("subscriptionType")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty());

    !(has_api_key || has_email || has_subscription)
}

/// Parse an optional RFC3339 `resets_at` timestamp field.
fn parse_resets_at(raw: Option<&Value>) -> Result<Option<ResetsAt>, FetchError> {
    match raw {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => {
            let parsed = DateTime::parse_from_rfc3339(s).map_err(|_| FetchError::BadResponse)?;
            Ok(Some(ResetsAt(parsed.with_timezone(&Utc))))
        }
        Some(_) => Err(FetchError::BadResponse),
    }
}

/// Extract a finite utilization percentage, preferring `utilization_precise` over `utilization`.
fn read_utilization_pct(
    obj: &serde_json::Map<String, Value>,
    precise_key: &str,
    coarse_key: &str,
) -> Result<f64, FetchError> {
    if let Some(val) = obj.get(precise_key)
        && !val.is_null()
    {
        return val
            .as_f64()
            .filter(|v| v.is_finite())
            .map(|v| v.clamp(0.0, 100.0))
            .ok_or(FetchError::BadResponse);
    }
    obj.get(coarse_key)
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite())
        .map(|v| v.clamp(0.0, 100.0))
        .ok_or(FetchError::BadResponse)
}

/// Parse one Claude allowance window object (`utilization` / `utilization_precise`, `resets_at`).
///
/// A null or empty object means the account has no such window.
fn parse_window(raw: &Value) -> Result<Option<UsageWindow>, FetchError> {
    if raw.is_null() {
        return Ok(None);
    }
    let obj = raw.as_object().ok_or(FetchError::BadResponse)?;
    if obj.is_empty() {
        return Ok(None);
    }
    let utilization_pct = read_utilization_pct(obj, "utilization_precise", "utilization")?;
    let resets_at = parse_resets_at(obj.get("resets_at"))?;
    Ok(Some(UsageWindow {
        utilization_pct,
        resets_at,
    }))
}

/// Fallback parser reading `rate_limits.limits` entries (`kind == "session"` / `"weekly_all"`).
fn parse_limits_array(
    limits: &[Value],
) -> Result<(Option<UsageWindow>, Option<UsageWindow>), FetchError> {
    let mut five_hour = None;
    let mut seven_day = None;

    for entry in limits {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let kind = obj.get("kind").and_then(Value::as_str).unwrap_or("");
        let target = match kind {
            "session" => &mut five_hour,
            "weekly_all" => &mut seven_day,
            _ => continue,
        };
        let utilization_pct = read_utilization_pct(obj, "percent_precise", "percent")?;
        let resets_at = parse_resets_at(obj.get("resets_at"))?;
        *target = Some(UsageWindow {
            utilization_pct,
            resets_at,
        });
    }

    Ok((five_hour, seven_day))
}

/// Parse a Claude `rate_limits` JSON object into `(five_hour, seven_day)` windows.
///
/// Checks `five_hour` and `seven_day` first (matching T3 Code), falling back to the
/// `limits` array (`session` / `weekly_all`) if both top-level keys are absent.
pub fn parse_usage_windows(
    body: &Value,
) -> Result<(Option<UsageWindow>, Option<UsageWindow>), FetchError> {
    let obj = body.as_object().ok_or(FetchError::BadResponse)?;
    let mut five_hour = match obj.get("five_hour") {
        Some(val) => parse_window(val)?,
        None => None,
    };
    let mut seven_day = match obj.get("seven_day") {
        Some(val) => parse_window(val)?,
        None => None,
    };

    if five_hour.is_none()
        && seven_day.is_none()
        && let Some(limits) = obj.get("limits").and_then(Value::as_array)
    {
        (five_hour, seven_day) = parse_limits_array(limits)?;
    }

    if five_hour.is_none() && seven_day.is_none() {
        return Err(FetchError::NoData);
    }
    Ok((five_hour, seven_day))
}

/// Parse the `response` payload of Claude's `get_usage` control response.
pub fn parse_get_usage_response(
    payload: &Value,
) -> Result<(Option<UsageWindow>, Option<UsageWindow>), FetchError> {
    let obj = payload.as_object().ok_or(FetchError::BadResponse)?;
    let available = obj
        .get("rate_limits_available")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !available {
        return Err(FetchError::NoData);
    }
    match obj.get("rate_limits") {
        None | Some(Value::Null) => Err(FetchError::NoData),
        Some(rate_limits) => parse_usage_windows(rate_limits),
    }
}

/// Classify a Claude CLI control error or stderr diagnostic into a [`FetchError`].
pub fn classify_claude_error(detail: &str) -> FetchError {
    let lower = detail.to_ascii_lowercase();
    if lower.contains("429")
        || lower.contains("too many requests")
        || lower.contains("rate limit exceeded")
        || lower.contains("rate_limit_exceeded")
        || lower.contains("rate limited")
        || lower.contains("rate-limited")
    {
        return FetchError::RateLimited;
    }
    if lower.contains("not logged in")
        || lower.contains("not signed in")
        || lower.contains("claude auth login")
        || lower.contains("claude /login")
        || lower.contains("no credentials")
    {
        return FetchError::NoCredentials;
    }
    if lower.contains("401")
        || lower.contains("403")
        || lower.contains("unauthorized")
        || lower.contains("token expired")
        || lower.contains("expired")
        || lower.contains("invalid_grant")
    {
        return FetchError::TokenExpired;
    }
    if lower.contains("timed out") || lower.contains("timeout") {
        return FetchError::Timeout;
    }
    if lower.contains("econnrefused")
        || lower.contains("enotfound")
        || lower.contains("econnreset")
        || lower.contains("network")
        || lower.contains("offline")
        || lower.contains("dns")
    {
        return FetchError::Offline;
    }
    FetchError::Unknown
}

/// Map a [`SessionError`] from the Claude CLI subprocess onto [`FetchError`].
fn classify_session_error(err: &SessionError) -> FetchError {
    match err {
        SessionError::Timeout => FetchError::Timeout,
        SessionError::TooManyStrayLines | SessionError::InvalidProtocol(_) => {
            FetchError::BadResponse
        }
        SessionError::ProcessExited { stderr_tail, .. } => {
            if stderr_tail.is_empty() {
                FetchError::Unknown
            } else {
                classify_claude_error(stderr_tail)
            }
        }
        SessionError::SpawnFailed(_) | SessionError::WriteFailed(_) => FetchError::Unknown,
    }
}

/// Build an error [`Reading`] for Claude.
fn error_reading(observed_at: ObservedAt, error: FetchError) -> Reading {
    Reading {
        provider: ProviderId::Claude,
        observed_at,
        five_hour: None,
        seven_day: None,
        error: Some(error),
        status_code: None,
        retry_after_seconds: None,
    }
}

/// Usage source for Anthropic Claude backed by the Claude CLI stream-json control protocol.
pub struct ClaudeCliSource {
    program: String,
    timeout: Duration,
    clock: Arc<dyn Clock>,
    cli_runner: Arc<CliRunner>,
    managed_mcp_paths: Vec<PathBuf>,
    default_model_override: Option<String>,
}

impl Default for ClaudeCliSource {
    fn default() -> Self {
        Self::new(Arc::new(CliRunner::new()))
    }
}

impl ClaudeCliSource {
    /// Create a Claude CLI usage source sharing `cli_runner`'s per-provider lock.
    pub fn new(cli_runner: Arc<CliRunner>) -> Self {
        Self {
            program: DEFAULT_CLAUDE_PROGRAM.to_string(),
            timeout: DEFAULT_CLAUDE_TIMEOUT,
            clock: Arc::new(SystemClock),
            cli_runner,
            managed_mcp_paths: default_managed_mcp_paths(),
            default_model_override: None,
        }
    }

    /// Override the Claude executable path/name (used by tests).
    pub fn with_program(mut self, program: impl Into<String>) -> Self {
        self.program = program.into();
        self
    }

    /// Override the end-to-end probe timeout.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Inject a deterministic clock (used by tests).
    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// Override the `managed-mcp.json` probe path (used by tests).
    pub fn with_managed_mcp_path(mut self, path: PathBuf) -> Self {
        self.managed_mcp_paths = vec![path];
        self
    }

    /// Override `ANTHROPIC_MODEL` reading for deterministic tests.
    pub fn with_default_model_env(mut self, value: Option<String>) -> Self {
        self.default_model_override = Some(value.unwrap_or_default());
        self
    }

    /// Execute the `initialize` + `get_usage` control exchange against the Claude CLI.
    fn fetch_via_cli(&self) -> Result<(Option<UsageWindow>, Option<UsageWindow>), FetchError> {
        let deadline = Instant::now() + self.timeout;
        let args = claude_probe_args(has_any_managed_mcp_config(&self.managed_mcp_paths));
        let env_changes = claude_probe_env_changes();

        let mut session =
            JsonLineSession::spawn(&self.program, &args, &env_changes).map_err(|err| {
                tracing::warn!(program = %self.program, error = %err, "claude CLI spawn failed");
                classify_session_error(&err)
            })?;

        let result = self.run_control_exchange(&mut session, deadline);
        session.close();
        result
    }

    /// Send `initialize`, verify auth status, then send `get_usage` and parse rate limits.
    fn run_control_exchange(
        &self,
        session: &mut JsonLineSession,
        deadline: Instant,
    ) -> Result<(Option<UsageWindow>, Option<UsageWindow>), FetchError> {
        session
            .send_json(&initialize_request_json(INIT_REQUEST_ID))
            .map_err(|err| {
                tracing::warn!(error = %err, "claude initialize write failed");
                classify_session_error(&err)
            })?;

        let init_msg = session
            .recv_json_until(deadline, |msg| {
                is_control_response_for(msg, INIT_REQUEST_ID)
            })
            .map_err(|err| {
                tracing::warn!(error = %err, "claude initialize response failed");
                classify_session_error(&err)
            })?;

        let init_payload = extract_control_response(&init_msg).map_err(|detail| {
            tracing::warn!(%detail, "claude initialize control error");
            classify_claude_error(&detail)
        })?;

        if is_claude_unauthenticated(init_payload.get("account")) {
            tracing::warn!("claude CLI reported unauthenticated account");
            return Err(FetchError::NoCredentials);
        }

        session
            .send_json(&get_usage_request_json(USAGE_REQUEST_ID))
            .map_err(|err| {
                tracing::warn!(error = %err, "claude get_usage write failed");
                classify_session_error(&err)
            })?;

        let usage_msg = session
            .recv_json_until(deadline, |msg| {
                is_control_response_for(msg, USAGE_REQUEST_ID)
            })
            .map_err(|err| {
                tracing::warn!(error = %err, "claude get_usage response failed");
                classify_session_error(&err)
            })?;

        let usage_payload = extract_control_response(&usage_msg).map_err(|detail| {
            tracing::warn!(%detail, "claude get_usage control error");
            classify_claude_error(&detail)
        })?;

        parse_get_usage_response(usage_payload)
    }
}

impl ReadingSource for ClaudeCliSource {
    fn provider(&self) -> ProviderId {
        ProviderId::Claude
    }

    fn fetch(&self) -> Reading {
        let observed_at = ObservedAt(self.clock.now_utc());
        let outcome = self
            .cli_runner
            .with_provider_lock(ProviderId::Claude, || self.fetch_via_cli());

        match outcome {
            Ok((five_hour, seven_day)) => {
                tracing::info!(
                    five_hour = ?five_hour.as_ref().map(|w| w.utilization_pct),
                    seven_day = ?seven_day.as_ref().map(|w| w.utilization_pct),
                    "fetched claude usage via CLI control protocol"
                );
                Reading {
                    provider: ProviderId::Claude,
                    observed_at,
                    five_hour,
                    seven_day,
                    error: None,
                    status_code: None,
                    retry_after_seconds: None,
                }
            }
            Err(err) => {
                tracing::warn!(error = ?err, "claude CLI usage fetch failed");
                error_reading(observed_at, err)
            }
        }
    }

    fn default_model(&self) -> String {
        if let Some(ref overridden) = self.default_model_override {
            return overridden.trim().to_string();
        }
        std::env::var("ANTHROPIC_MODEL")
            .unwrap_or_default()
            .trim()
            .to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_model_trims_or_returns_empty() {
        let set =
            ClaudeCliSource::default().with_default_model_env(Some("  claude-sonnet-5  ".into()));
        assert_eq!(set.default_model(), "claude-sonnet-5");

        let unset = ClaudeCliSource::default().with_default_model_env(None);
        assert_eq!(unset.default_model(), "");
    }

    #[test]
    fn single_window_response_succeeds_and_bad_resets_at_is_rejected() {
        let single: Value = serde_json::from_str(
            r#"{"five_hour":{"utilization":0.0,"resets_at":null},"seven_day":null}"#,
        )
        .unwrap();
        let (fh, sd) = parse_usage_windows(&single).expect("single window is valid");
        assert_eq!(fh.unwrap().utilization_pct, 0.0);
        assert!(sd.is_none());

        let bad_reset: Value = serde_json::from_str(
            r#"{"five_hour":{"utilization":12.0,"resets_at":"not-a-timestamp"}}"#,
        )
        .unwrap();
        assert_eq!(
            parse_usage_windows(&bad_reset),
            Err(FetchError::BadResponse)
        );
    }
}
