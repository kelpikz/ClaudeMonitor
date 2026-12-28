//! OpenAI Codex CLI usage source using `codex app-server` JSON-RPC 2.0 over stdio
//! (`initialize` -> `initialized` -> `account/read` -> `config/read` -> `account/rateLimits/read`),
//! matching T3 Code.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use claudemonitor_core::models::{FetchError, ProviderId, Reading, UsageWindow};
use claudemonitor_core::time::{Clock, ObservedAt, ResetsAt, SystemClock};
use serde_json::{Value, json};

use crate::claude::user_home_dir;
use crate::cli_runner::CliRunner;
use crate::cli_session::{EnvChange, JsonLineSession, SessionError};
use crate::source::ReadingSource;

/// Default Codex CLI executable name.
pub const DEFAULT_CODEX_PROGRAM: &str = "codex";

/// Default end-to-end timeout for a Codex `app-server` usage probe (matches T3 Code's 20s budget).
pub const DEFAULT_CODEX_TIMEOUT: Duration = Duration::from_secs(20);

/// Sub-deadline for optional `config/read` routing verification (matches T3 Code's 3s cap).
const CODEX_CONFIG_READ_TIMEOUT: Duration = Duration::from_secs(3);

/// Client identifier sent during `codex app-server` initialization.
const CODEX_CLIENT_NAME: &str = "ClaudeMonitor";

/// Minimum window duration in minutes treated as a weekly/monthly allowance window.
const WEEK_MINS: u64 = 7 * 24 * 60;

/// JSON-RPC request IDs used during a single probe session.
const REQ_INITIALIZE: u64 = 1;
const REQ_ACCOUNT_READ: u64 = 2;
const REQ_CONFIG_READ: u64 = 3;
const REQ_RATE_LIMITS_READ: u64 = 4;

/// Account classification returned by [`check_codex_account`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodexAccountKind {
    ChatGpt,
    OtherAuthenticated,
}

/// Locate Codex's home folder, honoring `CODEX_HOME` with fallback to `~/.codex`.
pub fn codex_home() -> PathBuf {
    match std::env::var_os("CODEX_HOME") {
        Some(val) if !val.is_empty() => PathBuf::from(val),
        _ => user_home_dir().join(".codex"),
    }
}

/// Build the argv for starting `codex app-server`, matching T3 Code's `codexAppServerArgs`.
pub fn codex_app_server_args() -> Vec<String> {
    vec![
        "app-server".to_string(),
        "-c".to_string(),
        "thread_unload_delay_secs=0".to_string(),
    ]
}

/// Build the environment overrides for `codex app-server`, preserving any user override.
pub fn codex_probe_env_changes() -> Vec<EnvChange> {
    if std::env::var_os("CODEX_INTERNAL_ORIGINATOR_OVERRIDE").is_some() {
        return Vec::new();
    }
    vec![EnvChange::Set(
        "CODEX_INTERNAL_ORIGINATOR_OVERRIDE".to_string(),
        CODEX_CLIENT_NAME.to_string(),
    )]
}

/// Build the JSON-RPC `initialize` request sent to `codex app-server`.
pub fn initialize_request_json(id: u64) -> Value {
    json!({
        "id": id,
        "method": "initialize",
        "params": {
            "clientInfo": {
                "name": CODEX_CLIENT_NAME,
                "title": CODEX_CLIENT_NAME,
                "version": env!("CARGO_PKG_VERSION")
            },
            "capabilities": {
                "experimentalApi": true
            }
        }
    })
}

/// Build the JSON-RPC `initialized` notification sent after `initialize` succeeds.
pub fn initialized_notification_json() -> Value {
    json!({
        "method": "initialized"
    })
}

/// Build the JSON-RPC `account/read` request.
pub fn account_read_request_json(id: u64) -> Value {
    json!({
        "id": id,
        "method": "account/read",
        "params": {}
    })
}

/// Build the JSON-RPC `config/read` request (`includeLayers: false`).
pub fn config_read_request_json(id: u64) -> Value {
    json!({
        "id": id,
        "method": "config/read",
        "params": {
            "includeLayers": false
        }
    })
}

/// Build the JSON-RPC `account/rateLimits/read` request (`params: null`).
pub fn rate_limits_read_request_json(id: u64) -> Value {
    json!({
        "id": id,
        "method": "account/rateLimits/read",
        "params": null
    })
}

/// Return true if `msg` is a JSON-RPC response carrying numeric `id`.
pub fn is_jsonrpc_response_for(msg: &Value, id: u64) -> bool {
    msg.get("id").and_then(Value::as_u64) == Some(id)
        && (msg.get("result").is_some() || msg.get("error").is_some())
}

/// Extract the `result` value from a JSON-RPC response, or `(code, message)` on error.
pub fn extract_jsonrpc_result(msg: &Value) -> Result<&Value, (Option<i64>, String)> {
    if let Some(err) = msg.get("error") {
        let code = err.get("code").and_then(Value::as_i64);
        let message = err
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("JSON-RPC request failed")
            .to_string();
        return Err((code, message));
    }
    msg.get("result")
        .ok_or_else(|| (None, "missing JSON-RPC result".to_string()))
}

/// Inspect Codex's `account/read` result, mirroring T3 Code's `CodexProvider.ts`.
///
/// Missing account with `requiresOpenaiAuth: true` returns `NoCredentials`;
/// API-key logins have no ChatGPT subscription allowance and return `NoData`.
pub fn check_codex_account(account_result: &Value) -> Result<CodexAccountKind, FetchError> {
    let obj = account_result.as_object().ok_or(FetchError::BadResponse)?;
    let requires_auth = obj
        .get("requiresOpenaiAuth")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    match obj.get("account") {
        None | Some(Value::Null) => {
            if requires_auth {
                Err(FetchError::NoCredentials)
            } else {
                Err(FetchError::NoData)
            }
        }
        Some(Value::Object(acc)) => match acc.get("type").and_then(Value::as_str) {
            Some("apiKey") => Err(FetchError::NoData),
            Some("chatgpt") => Ok(CodexAccountKind::ChatGpt),
            _ => Ok(CodexAccountKind::OtherAuthenticated),
        },
        Some(_) => Err(FetchError::BadResponse),
    }
}

/// Extract an optional trimmed base URL string field from a JSON object.
fn read_optional_url_field<'a>(
    obj: &'a serde_json::Map<String, Value>,
    key: &str,
) -> Result<Option<&'a str>, ()> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if s.trim().is_empty() => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.trim())),
        Some(_) => Err(()),
    }
}

/// Extract the effective base URL from Codex's `config/read` payload.
///
/// `Ok(None)` means Codex's built-in OpenAI default; `Err(())` means an unreadable route.
fn codex_route_base_url(config: &Value) -> Result<Option<&str>, ()> {
    let obj = config.as_object().ok_or(())?;
    let provider_id = match obj.get("model_provider") {
        None | Some(Value::Null) => "openai",
        Some(Value::String(s)) => s.as_str(),
        Some(_) => return Err(()),
    };
    if provider_id == "openai" {
        if let Some(url) = read_optional_url_field(obj, "openai_base_url")? {
            return Ok(Some(url));
        }
        if let Some(openai_provider) = obj
            .get("model_providers")
            .and_then(Value::as_object)
            .and_then(|providers| providers.get("openai"))
            .and_then(Value::as_object)
        {
            return read_optional_url_field(openai_provider, "base_url");
        }
        return Ok(None);
    }
    let providers = obj
        .get("model_providers")
        .and_then(Value::as_object)
        .ok_or(())?;
    let provider = providers
        .get(provider_id)
        .and_then(Value::as_object)
        .ok_or(())?;
    read_optional_url_field(provider, "base_url")
}

/// Return true if Codex's routing config targets native OpenAI (`api.openai.com` / `chatgpt.com`).
///
/// Matches T3 Code's `routesToNativeOpenai` in `CodexProvider.ts`.
pub fn routes_to_native_openai(config: &Value) -> bool {
    let Ok(base_url) = codex_route_base_url(config) else {
        return false;
    };
    let Some(url) = base_url else {
        return true;
    };
    let Some(scheme) = url.get(..8) else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("https://") {
        return false;
    }
    let rest = &url[8..];
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = authority
        .split('@')
        .next_back()
        .unwrap_or("")
        .split(':')
        .next()
        .unwrap_or("");
    host.eq_ignore_ascii_case("api.openai.com") || host.eq_ignore_ascii_case("chatgpt.com")
}

/// Convert a finite Unix-seconds float into a UTC timestamp.
fn timestamp_from_unix_seconds(secs: f64) -> Option<DateTime<Utc>> {
    if !secs.is_finite() {
        return None;
    }
    let whole = secs.floor() as i64;
    let frac = ((secs - (whole as f64)) * 1_000_000_000.0).round() as u32;
    let (adj_secs, adj_nanos) = if frac >= 1_000_000_000 {
        (whole.checked_add(1)?, frac - 1_000_000_000)
    } else {
        (whole, frac)
    };
    DateTime::from_timestamp(adj_secs, adj_nanos)
}

/// Parse Codex's `resetsAt` field (Unix seconds number/numeric string, RFC3339 string, or null).
fn parse_resets_at(value: &Value) -> Result<Option<ResetsAt>, FetchError> {
    if value.is_null() {
        return Ok(None);
    }
    if let Some(secs) = value.as_f64() {
        if secs <= 0.0 {
            return Ok(None);
        }
        return timestamp_from_unix_seconds(secs)
            .map(|dt| Some(ResetsAt(dt)))
            .ok_or(FetchError::BadResponse);
    }
    if let Some(s) = value.as_str() {
        let trimmed = s.trim();
        if let Ok(secs) = trimmed.parse::<f64>() {
            if secs <= 0.0 {
                return Ok(None);
            }
            return timestamp_from_unix_seconds(secs)
                .map(|dt| Some(ResetsAt(dt)))
                .ok_or(FetchError::BadResponse);
        }
        if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
            return Ok(Some(ResetsAt(dt.with_timezone(&Utc))));
        }
    }
    Err(FetchError::BadResponse)
}

/// Read a finite percentage from a JSON number or numeric string, clamped to `[0.0, 100.0]`.
fn parse_percent(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_str()?.trim().parse().ok())
        .filter(|percent| percent.is_finite())
        .map(|percent| percent.clamp(0.0, 100.0))
}

/// Parse one Codex `app-server` rate-limit window (`usedPercent`, `resetsAt`, `windowDurationMins`).
fn parse_app_server_window(raw: &Value) -> Result<Option<(UsageWindow, Option<u64>)>, FetchError> {
    if raw.is_null() {
        return Ok(None);
    }
    let obj = raw.as_object().ok_or(FetchError::BadResponse)?;
    if obj.is_empty() {
        return Ok(None);
    }
    let utilization_pct = obj
        .get("usedPercent")
        .and_then(parse_percent)
        .ok_or(FetchError::BadResponse)?;
    let resets_at = match obj.get("resetsAt") {
        None | Some(Value::Null) => None,
        Some(raw_reset) => parse_resets_at(raw_reset)?,
    };
    let duration_mins = obj.get("windowDurationMins").and_then(Value::as_u64);
    Ok(Some((
        UsageWindow {
            utilization_pct,
            resets_at,
        },
        duration_mins,
    )))
}

/// Parse Codex `app-server` `account/rateLimits/read` result into `(five_hour, seven_day)`.
///
/// Mirrors T3 Code's `codexUsageLimits.ts`: prefers `rateLimitsByLimitId["codex"]` over
/// top-level `rateLimits`, ignores non-`"codex"` `limitId` snapshots, and maps `primary` /
/// `secondary` windows onto ClaudeMonitor's 5h/7d slots.
pub fn parse_app_server_rate_limits(
    result: &Value,
) -> Result<(Option<UsageWindow>, Option<UsageWindow>), FetchError> {
    let obj = result.as_object().ok_or(FetchError::BadResponse)?;

    let by_id = obj
        .get("rateLimitsByLimitId")
        .and_then(Value::as_object)
        .and_then(|map| map.get("codex"))
        .filter(|val| !val.is_null());

    let snapshot_val = by_id.or_else(|| obj.get("rateLimits").filter(|val| !val.is_null()));
    let Some(snapshot_val) = snapshot_val else {
        return Err(FetchError::NoData);
    };
    let snapshot = snapshot_val.as_object().ok_or(FetchError::BadResponse)?;

    // Keep model-specific limits out of main allowance rows; older CLIs omit limitId.
    if let Some(limit_id) = snapshot.get("limitId").and_then(Value::as_str)
        && !limit_id.is_empty()
        && limit_id != "codex"
    {
        return Err(FetchError::NoData);
    }

    let primary = match snapshot.get("primary") {
        Some(val) => parse_app_server_window(val)?,
        None => None,
    };
    let secondary = match snapshot.get("secondary") {
        Some(val) => parse_app_server_window(val)?,
        None => None,
    };

    let (five_hour, seven_day) = match (primary, secondary) {
        (None, None) => return Err(FetchError::NoData),
        (Some((p_win, Some(mins))), None) if mins >= WEEK_MINS => (None, Some(p_win)),
        (Some((p_win, _)), Some((s_win, _))) => (Some(p_win), Some(s_win)),
        (Some((p_win, _)), None) => (Some(p_win), None),
        (None, Some((s_win, _))) => (None, Some(s_win)),
    };

    Ok((five_hour, seven_day))
}

/// Classify a Codex `app-server` JSON-RPC error or stderr diagnostic into a [`FetchError`].
pub fn classify_codex_rpc_error(_code: Option<i64>, message: &str) -> FetchError {
    let lower = message.to_ascii_lowercase();
    if lower.contains("429")
        || lower.contains("too many requests")
        || lower.contains("rate limit exceeded")
        || lower.contains("rate_limit_exceeded")
        || lower.contains("rate limited")
        || lower.contains("rate-limited")
    {
        return FetchError::RateLimited;
    }
    if lower.contains("codex login")
        || lower.contains("not signed in")
        || lower.contains("not logged in")
        || lower.contains("login required")
        || lower.contains("no credentials")
    {
        return FetchError::NoCredentials;
    }
    if lower.contains("401")
        || lower.contains("403")
        || lower.contains("unauthorized")
        || lower.contains("token expired")
        || lower.contains("expired")
        || lower.contains("refresh token")
    {
        return FetchError::TokenExpired;
    }
    if lower.contains("timed out") || lower.contains("timeout") {
        return FetchError::Timeout;
    }
    if lower.contains("connection")
        || lower.contains("network")
        || lower.contains("offline")
        || lower.contains("dns")
        || lower.contains("econnrefused")
        || lower.contains("enotfound")
    {
        return FetchError::Offline;
    }
    FetchError::Unknown
}

/// Map a [`SessionError`] from `codex app-server` onto [`FetchError`].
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
                classify_codex_rpc_error(None, stderr_tail)
            }
        }
        SessionError::SpawnFailed(_) | SessionError::WriteFailed(_) => FetchError::Unknown,
    }
}

/// Read Codex's `config.toml` into a TOML table, returning `None` if missing or invalid.
fn read_codex_config_table(config_path: &Path) -> Option<toml::map::Map<String, toml::Value>> {
    let text = fs::read_to_string(config_path).ok()?;
    let parsed: toml::Value = text.parse().ok()?;
    parsed.as_table().cloned()
}

/// Read Codex's default model from `config.toml` (honoring active `profile` override).
pub fn default_model_from_config(config_path: &Path) -> String {
    let Some(table) = read_codex_config_table(config_path) else {
        return String::new();
    };
    let mut model = table.get("model").and_then(toml::Value::as_str);
    if let (Some(profile_name), Some(profiles)) = (
        table.get("profile").and_then(toml::Value::as_str),
        table.get("profiles").and_then(toml::Value::as_table),
    ) && let Some(profile_table) = profiles.get(profile_name).and_then(toml::Value::as_table)
        && let Some(profile_model) = profile_table.get("model").and_then(toml::Value::as_str)
    {
        model = Some(profile_model);
    }
    model.unwrap_or("").to_string()
}

/// Return true if `key` is a valid unquoted TOML bare key (`[A-Za-z0-9_-]+`).
fn is_toml_bare_key(key: &str) -> bool {
    !key.is_empty()
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Read configured bare-key MCP server names from `[mcp_servers.<name>]` in `config.toml`.
pub fn configured_mcp_servers_from_config(config_path: &Path) -> Vec<String> {
    let Some(table) = read_codex_config_table(config_path) else {
        return Vec::new();
    };
    let Some(servers) = table.get("mcp_servers").and_then(toml::Value::as_table) else {
        return Vec::new();
    };
    let mut names: Vec<String> = servers
        .keys()
        .filter(|name| is_toml_bare_key(name))
        .cloned()
        .collect();
    names.sort();
    names
}

/// Build an error [`Reading`] for Codex.
fn error_reading(observed_at: ObservedAt, error: FetchError) -> Reading {
    Reading {
        provider: ProviderId::Codex,
        observed_at,
        five_hour: None,
        seven_day: None,
        error: Some(error),
        status_code: None,
        retry_after_seconds: None,
    }
}

/// Send one JSON-RPC request and wait for its matching response before `deadline`.
fn rpc_call(
    session: &mut JsonLineSession,
    id: u64,
    request: &Value,
    deadline: Instant,
) -> Result<Value, RpcCallError> {
    session
        .send_json(request)
        .map_err(RpcCallError::Session)?;
    let response = session
        .recv_json_until(deadline, |msg| is_jsonrpc_response_for(msg, id))
        .map_err(RpcCallError::Session)?;
    extract_jsonrpc_result(&response)
        .cloned()
        .map_err(|(code, message)| RpcCallError::JsonRpc { code, message })
}

/// Error returned by a single JSON-RPC request/response round-trip.
enum RpcCallError {
    Session(SessionError),
    JsonRpc { code: Option<i64>, message: String },
}

impl RpcCallError {
    /// Convert this RPC or transport failure into a normalized [`FetchError`].
    fn to_fetch_error(&self) -> FetchError {
        match self {
            RpcCallError::Session(err) => classify_session_error(err),
            RpcCallError::JsonRpc { code, message } => classify_codex_rpc_error(*code, message),
        }
    }
}

/// Usage source for OpenAI Codex backed by `codex app-server` JSON-RPC 2.0.
pub struct CodexCliSource {
    program: String,
    config_path: PathBuf,
    timeout: Duration,
    config_read_timeout: Duration,
    clock: Arc<dyn Clock>,
    cli_runner: Arc<CliRunner>,
}

impl Default for CodexCliSource {
    fn default() -> Self {
        Self::new(Arc::new(CliRunner::new()))
    }
}

impl CodexCliSource {
    /// Create a Codex CLI usage source rooted at [`codex_home`] and sharing `cli_runner`.
    pub fn new(cli_runner: Arc<CliRunner>) -> Self {
        Self::from_codex_home(codex_home(), cli_runner)
    }

    /// Create a Codex CLI usage source rooted at `codex_home_dir` and sharing `cli_runner`.
    pub fn from_codex_home(codex_home_dir: PathBuf, cli_runner: Arc<CliRunner>) -> Self {
        Self {
            program: DEFAULT_CODEX_PROGRAM.to_string(),
            config_path: codex_home_dir.join("config.toml"),
            timeout: DEFAULT_CODEX_TIMEOUT,
            config_read_timeout: CODEX_CONFIG_READ_TIMEOUT,
            clock: Arc::new(SystemClock),
            cli_runner,
        }
    }

    /// Override the Codex executable path/name (used by tests).
    pub fn with_program(mut self, program: impl Into<String>) -> Self {
        self.program = program.into();
        self
    }

    /// Override the end-to-end probe timeout.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Override the optional `config/read` sub-timeout (used by tests).
    pub fn with_config_read_timeout(mut self, timeout: Duration) -> Self {
        self.config_read_timeout = timeout;
        self
    }

    /// Inject a deterministic clock (used by tests).
    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// Return configured `[mcp_servers.<name>]` names from this source's `config.toml`.
    pub fn configured_mcp_servers(&self) -> Vec<String> {
        configured_mcp_servers_from_config(&self.config_path)
    }

    /// Spawn `codex app-server` and run the JSON-RPC usage probe.
    fn fetch_via_app_server(&self) -> Result<(Option<UsageWindow>, Option<UsageWindow>), FetchError> {
        let deadline = Instant::now() + self.timeout;
        let args = codex_app_server_args();
        let env_changes = codex_probe_env_changes();

        let mut session = JsonLineSession::spawn(&self.program, &args, &env_changes).map_err(|err| {
            tracing::warn!(program = %self.program, error = %err, "codex app-server spawn failed");
            classify_session_error(&err)
        })?;

        let outcome = self.run_rpc_exchange(&mut session, deadline);
        session.close();
        outcome
    }

    /// Run `initialize` -> `initialized` -> `account/read` -> `config/read` -> `account/rateLimits/read`.
    fn run_rpc_exchange(
        &self,
        session: &mut JsonLineSession,
        deadline: Instant,
    ) -> Result<(Option<UsageWindow>, Option<UsageWindow>), FetchError> {
        rpc_call(
            session,
            REQ_INITIALIZE,
            &initialize_request_json(REQ_INITIALIZE),
            deadline,
        )
        .map_err(|err| {
            tracing::warn!("codex app-server initialize failed");
            err.to_fetch_error()
        })?;

        session
            .send_json(&initialized_notification_json())
            .map_err(|err| {
                tracing::warn!(error = %err, "codex initialized notification failed");
                classify_session_error(&err)
            })?;

        let account_result = rpc_call(
            session,
            REQ_ACCOUNT_READ,
            &account_read_request_json(REQ_ACCOUNT_READ),
            deadline,
        )
        .map_err(|err| {
            tracing::warn!("codex account/read failed");
            err.to_fetch_error()
        })?;
        check_codex_account(&account_result)?;

        let config_deadline = deadline.min(Instant::now() + self.config_read_timeout);
        match rpc_call(
            session,
            REQ_CONFIG_READ,
            &config_read_request_json(REQ_CONFIG_READ),
            config_deadline,
        ) {
            Ok(config_result) => {
                let effective_config = config_result.get("config").unwrap_or(&config_result);
                if !routes_to_native_openai(effective_config) {
                    tracing::info!("codex routes to a custom endpoint; skipping native quota read");
                    return Err(FetchError::NoData);
                }
            }
            Err(RpcCallError::JsonRpc { code, message }) => {
                tracing::debug!(?code, %message, "codex config/read rejected; continuing");
            }
            Err(RpcCallError::Session(SessionError::Timeout)) if Instant::now() < deadline => {
                tracing::warn!("codex config/read timed out before overall deadline; continuing");
            }
            Err(RpcCallError::Session(err)) => {
                tracing::warn!(error = %err, "codex config/read session error");
                return Err(classify_session_error(&err));
            }
        }

        let rate_limits_result = rpc_call(
            session,
            REQ_RATE_LIMITS_READ,
            &rate_limits_read_request_json(REQ_RATE_LIMITS_READ),
            deadline,
        )
        .map_err(|err| {
            tracing::warn!("codex account/rateLimits/read failed");
            err.to_fetch_error()
        })?;

        parse_app_server_rate_limits(&rate_limits_result)
    }
}

impl ReadingSource for CodexCliSource {
    fn provider(&self) -> ProviderId {
        ProviderId::Codex
    }

    fn fetch(&self) -> Reading {
        let observed_at = ObservedAt(self.clock.now_utc());
        let outcome = self
            .cli_runner
            .with_provider_lock(ProviderId::Codex, || self.fetch_via_app_server());

        match outcome {
            Ok((five_hour, seven_day)) => {
                tracing::info!(
                    five_hour = ?five_hour.as_ref().map(|w| w.utilization_pct),
                    seven_day = ?seven_day.as_ref().map(|w| w.utilization_pct),
                    "fetched codex usage via app-server"
                );
                Reading {
                    provider: ProviderId::Codex,
                    observed_at,
                    five_hour,
                    seven_day,
                    error: None,
                    status_code: None,
                    retry_after_seconds: None,
                }
            }
            Err(err) => {
                tracing::warn!(error = ?err, "codex app-server usage fetch failed");
                error_reading(observed_at, err)
            }
        }
    }

    fn default_model(&self) -> String {
        default_model_from_config(&self.config_path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn default_model_reads_top_level_and_active_profile() {
        let tmp = tempdir().unwrap();
        let cfg = tmp.path().join("config.toml");

        assert_eq!(default_model_from_config(&cfg), "");

        fs::write(&cfg, "model = \"gpt-5.4\"\n").unwrap();
        assert_eq!(default_model_from_config(&cfg), "gpt-5.4");

        fs::write(
            &cfg,
            "model = \"gpt-5.4\"\nprofile = \"fast\"\n\n[profiles.fast]\nmodel = \"gpt-5-mini\"\n",
        )
        .unwrap();
        assert_eq!(default_model_from_config(&cfg), "gpt-5-mini");

        fs::write(
            &cfg,
            "model = \"gpt-5.4\"\nprofile = \"fast\"\n\n[profiles.fast]\nmodel_reasoning_effort = \"low\"\n",
        )
        .unwrap();
        assert_eq!(default_model_from_config(&cfg), "gpt-5.4");

        fs::write(&cfg, "model = = broken\n").unwrap();
        assert_eq!(default_model_from_config(&cfg), "");
    }

    #[test]
    fn configured_mcp_servers_returns_only_bare_keys() {
        let tmp = tempdir().unwrap();
        let cfg = tmp.path().join("config.toml");
        fs::write(
            &cfg,
            r#"
[mcp_servers.github]
command = "npx"

[mcp_servers.my-server_1]
command = "node"

[mcp_servers."needs quotes"]
command = "python"
"#,
        )
        .unwrap();

        let source = CodexCliSource::from_codex_home(
            tmp.path().to_path_buf(),
            Arc::new(CliRunner::new()),
        );
        let servers = source.configured_mcp_servers();
        assert_eq!(
            servers,
            vec!["github".to_string(), "my-server_1".to_string()]
        );
    }
}
