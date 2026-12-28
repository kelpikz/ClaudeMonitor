//! OpenAI Codex HTTP usage source reading `$CODEX_HOME/auth.json` and `config.toml`.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use claudemonitor_core::models::{FetchError, ProviderId, Reading, UsageWindow};
use claudemonitor_core::time::{Clock, ObservedAt, ResetsAt, SystemClock};
use serde_json::Value;

use crate::claude::user_home_dir;
use crate::http::{DEFAULT_REQUEST_TIMEOUT, get_json_with_status};
use crate::source::ReadingSource;

/// ChatGPT backend usage endpoint URL used by Codex CLI.
pub const CODEX_USAGE_URL: &str = "https://chatgpt.com/backend-api/wham/usage";

/// User-Agent header sent to the ChatGPT usage endpoint.
pub const CODEX_USER_AGENT: &str = "ClaudeMonitor/0.1";

/// Parsed Codex credentials from `auth.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodexCredentials {
    pub access_token: String,
    pub account_id: Option<String>,
    pub expires_at: Option<DateTime<Utc>>,
}

/// Locate Codex's home folder, honoring `CODEX_HOME` with fallback to `~/.codex`.
pub fn codex_home() -> PathBuf {
    match std::env::var_os("CODEX_HOME") {
        Some(val) if !val.is_empty() => PathBuf::from(val),
        _ => user_home_dir().join(".codex"),
    }
}

/// Decode a single base64url alphabet byte to its 6-bit value.
fn b64url_value(byte: u8) -> Option<u8> {
    match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a' + 26),
        b'0'..=b'9' => Some(byte - b'0' + 52),
        b'-' => Some(62),
        b'_' => Some(63),
        _ => None,
    }
}

/// Decode base64url bytes (with or without `=` padding) for JWT payload inspection.
fn decode_base64url(input: &str) -> Option<Vec<u8>> {
    let trimmed = input.trim_end_matches('=');
    let bytes = trimmed.as_bytes();
    if bytes.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity((bytes.len() * 3) / 4);
    for chunk in bytes.chunks(4) {
        let v0 = b64url_value(chunk[0])? as u32;
        let v1 = b64url_value(chunk[1])? as u32;
        out.push(((v0 << 2) | (v1 >> 4)) as u8);
        if chunk.len() > 2 {
            let v2 = b64url_value(chunk[2])? as u32;
            out.push((((v1 & 0x0f) << 4) | (v2 >> 2)) as u8);
            if chunk.len() > 3 {
                let v3 = b64url_value(chunk[3])? as u32;
                out.push((((v2 & 0x03) << 6) | v3) as u8);
            }
        }
    }
    Some(out)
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

/// Extract an optional `exp` timestamp from a JWT without verifying it.
///
/// Opaque or malformed tokens return `None` so they are still sent to the server.
pub fn token_expiry(access_token: &str) -> Option<DateTime<Utc>> {
    let mut parts = access_token.split('.');
    let _header = parts.next()?;
    let payload_b64 = parts.next()?;
    let _sig = parts.next()?;
    if parts.next().is_some() {
        return None;
    }

    let payload_bytes = decode_base64url(payload_b64)?;
    let claims: Value = serde_json::from_slice(&payload_bytes).ok()?;
    let exp = claims.get("exp")?.as_f64()?;
    timestamp_from_unix_seconds(exp)
}

/// Parse Codex `auth.json` payload into credentials.
pub fn parse_credentials(payload: &Value) -> Option<CodexCredentials> {
    let tokens = payload.get("tokens")?.as_object()?;
    let access_token = tokens.get("access_token")?.as_str()?.trim();
    if access_token.is_empty() {
        return None;
    }

    let account_id = tokens
        .get("account_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let expires_at = token_expiry(access_token);
    Some(CodexCredentials {
        access_token: access_token.to_string(),
        account_id,
        expires_at,
    })
}

/// Read and parse Codex `auth.json` from disk, returning `NoCredentials` if unavailable.
fn read_credentials_file(path: &Path) -> Result<CodexCredentials, FetchError> {
    let raw = fs::read_to_string(path).map_err(|err| {
        tracing::warn!(path = %path.display(), error = %err, "codex credentials unavailable");
        FetchError::NoCredentials
    })?;
    let payload: Value = serde_json::from_str(&raw).map_err(|err| {
        tracing::warn!(path = %path.display(), error = %err, "codex auth.json invalid");
        FetchError::NoCredentials
    })?;
    parse_credentials(&payload).ok_or_else(|| {
        tracing::warn!(path = %path.display(), "codex auth.json missing access_token");
        FetchError::NoCredentials
    })
}

/// Parse Codex's `reset_at` field (Unix seconds number or numeric string, or null).
fn parse_reset_at(value: &Value) -> Result<Option<ResetsAt>, FetchError> {
    if value.is_null() {
        return Ok(None);
    }
    if let Some(secs) = value.as_f64() {
        return timestamp_from_unix_seconds(secs)
            .map(|dt| Some(ResetsAt(dt)))
            .ok_or(FetchError::BadResponse);
    }
    if let Some(s) = value.as_str() {
        if let Ok(secs) = s.trim().parse::<f64>() {
            return timestamp_from_unix_seconds(secs)
                .map(|dt| Some(ResetsAt(dt)))
                .ok_or(FetchError::BadResponse);
        }
        if let Ok(dt) = DateTime::parse_from_rfc3339(s.trim()) {
            return Ok(Some(ResetsAt(dt.with_timezone(&Utc))));
        }
    }
    Err(FetchError::BadResponse)
}

/// Read a finite percentage from a JSON number or a numeric string.
fn parse_percent(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_str()?.trim().parse().ok())
        .filter(|percent| percent.is_finite())
}

/// Parse one Codex rate-limit window (`used_percent`, optional `reset_at`).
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
    let utilization_pct = obj
        .get("used_percent")
        .and_then(parse_percent)
        .ok_or(FetchError::BadResponse)?;

    let resets_at = match obj.get("reset_at") {
        None | Some(Value::Null) => None,
        Some(raw_reset) => parse_reset_at(raw_reset)?,
    };

    Ok(Some(UsageWindow {
        utilization_pct,
        resets_at,
    }))
}

/// Parse ChatGPT `/wham/usage` response JSON into `(five_hour, seven_day)` windows.
pub fn parse_usage_windows(
    body: &Value,
) -> Result<(Option<UsageWindow>, Option<UsageWindow>), FetchError> {
    let obj = body.as_object().ok_or(FetchError::BadResponse)?;
    let rate_limit = match obj.get("rate_limit") {
        None | Some(Value::Null) => return Err(FetchError::NoData),
        Some(val) => val.as_object().ok_or(FetchError::BadResponse)?,
    };

    let five_hour = match rate_limit.get("primary_window") {
        Some(val) => parse_window(val)?,
        None => None,
    };
    let seven_day = match rate_limit.get("secondary_window") {
        Some(val) => parse_window(val)?,
        None => None,
    };

    if five_hour.is_none() && seven_day.is_none() {
        return Err(FetchError::NoData);
    }
    Ok((five_hour, seven_day))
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

/// Build an error [`Reading`] for Codex with optional status code.
fn error_reading(observed_at: ObservedAt, error: FetchError, status_code: Option<u16>) -> Reading {
    Reading {
        provider: ProviderId::Codex,
        observed_at,
        five_hour: None,
        seven_day: None,
        error: Some(error),
        status_code,
        retry_after_seconds: None,
    }
}

/// Usage source for OpenAI Codex accounts.
pub struct CodexHttpSource {
    auth_path: PathBuf,
    config_path: PathBuf,
    usage_url: String,
    timeout: Duration,
    clock: Arc<dyn Clock>,
}

impl Default for CodexHttpSource {
    fn default() -> Self {
        Self::from_codex_home(codex_home())
    }
}

impl CodexHttpSource {
    /// Create a Codex usage source rooted at `codex_home_dir`.
    pub fn from_codex_home(codex_home_dir: PathBuf) -> Self {
        Self {
            auth_path: codex_home_dir.join("auth.json"),
            config_path: codex_home_dir.join("config.toml"),
            usage_url: CODEX_USAGE_URL.to_string(),
            timeout: DEFAULT_REQUEST_TIMEOUT,
            clock: Arc::new(SystemClock),
        }
    }

    /// Create a Codex usage source with explicit `auth.json` and `config.toml` paths.
    pub fn new(auth_path: PathBuf, config_path: PathBuf) -> Self {
        Self {
            auth_path,
            config_path,
            usage_url: CODEX_USAGE_URL.to_string(),
            timeout: DEFAULT_REQUEST_TIMEOUT,
            clock: Arc::new(SystemClock),
        }
    }

    /// Override the usage endpoint URL (used by contract tests).
    pub fn with_usage_url(mut self, url: impl Into<String>) -> Self {
        self.usage_url = url.into();
        self
    }

    /// Override the HTTP request timeout.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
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

    /// Return the configured `auth.json` path.
    pub fn auth_path(&self) -> &Path {
        &self.auth_path
    }
}

impl ReadingSource for CodexHttpSource {
    fn provider(&self) -> ProviderId {
        ProviderId::Codex
    }

    fn fetch(&self) -> Reading {
        let now = self.clock.now_utc();
        let observed_at = ObservedAt(now);

        let credentials = match read_credentials_file(&self.auth_path) {
            Ok(creds) => creds,
            Err(err) => return error_reading(observed_at, err, None),
        };

        if let Some(expires_at) = credentials.expires_at
            && expires_at <= now
        {
            tracing::warn!(
                %expires_at,
                "codex JWT expired on disk — skipping HTTP request"
            );
            return error_reading(observed_at, FetchError::TokenExpired, None);
        }

        let auth_header = format!("Bearer {}", credentials.access_token);
        let mut headers: Vec<(&str, &str)> = vec![
            ("Authorization", auth_header.as_str()),
            ("User-Agent", CODEX_USER_AGENT),
            ("Accept", "application/json"),
        ];
        if let Some(ref account_id) = credentials.account_id {
            headers.push(("ChatGPT-Account-Id", account_id.as_str()));
        }

        let (status, body) = match get_json_with_status(&self.usage_url, &headers, self.timeout) {
            Ok(ok) => ok,
            Err(failure) => {
                tracing::warn!(error = ?failure.error, status = ?failure.status_code, detail = %failure.detail, "codex fetch failed");
                return failure.into_reading(ProviderId::Codex, observed_at);
            }
        };

        match parse_usage_windows(&body) {
            Ok((five_hour, seven_day)) => {
                tracing::info!(
                    five_hour = ?five_hour.as_ref().map(|w| w.utilization_pct),
                    seven_day = ?seven_day.as_ref().map(|w| w.utilization_pct),
                    "fetched codex usage"
                );
                Reading {
                    provider: ProviderId::Codex,
                    observed_at,
                    five_hour,
                    seven_day,
                    error: None,
                    status_code: Some(status),
                    retry_after_seconds: None,
                }
            }
            Err(err) => {
                tracing::warn!(error = ?err, status, "codex response shape rejected");
                error_reading(observed_at, err, Some(status))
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
    use crate::http::test_server::{MockResponse, spawn_one_shot};
    use chrono::{Duration as ChronoDuration, TimeZone};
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

    fn encode_b64url(bytes: &[u8]) -> String {
        const TABLE: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
        let mut out = String::new();
        for chunk in bytes.chunks(3) {
            let b0 = chunk[0] as u32;
            let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
            let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
            let n = (b0 << 16) | (b1 << 8) | b2;
            out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
            out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
            if chunk.len() > 1 {
                out.push(TABLE[((n >> 6) & 0x3f) as usize] as char);
            }
            if chunk.len() > 2 {
                out.push(TABLE[(n & 0x3f) as usize] as char);
            }
        }
        out
    }

    fn fake_jwt(exp: Option<i64>) -> String {
        let payload = match exp {
            Some(ts) => format!(r#"{{"exp":{ts}}}"#),
            None => "{}".to_string(),
        };
        format!(
            "eyJhbGciOiJub25lIn0.{}.sig",
            encode_b64url(payload.as_bytes())
        )
    }

    fn write_auth(dir: &Path, json: &str) {
        fs::write(dir.join("auth.json"), json).unwrap();
    }

    #[test]
    fn contract_200_maps_both_windows_and_sends_account_header() {
        let now = Utc.with_ymd_and_hms(2026, 6, 20, 12, 0, 0).unwrap();
        let tmp = tempdir().unwrap();
        write_auth(
            tmp.path(),
            r#"{"tokens":{"access_token":"opaque-token-not-jwt","account_id":"acct-123"}}"#,
        );

        let body = r#"{
            "plan_type": "plus",
            "rate_limit": {
                "allowed": true,
                "primary_window": {"used_percent": 12.5, "reset_at": 1787860125},
                "secondary_window": {"used_percent": 64.0, "reset_at": 1788272951}
            }
        }"#;
        let (url, captured, handle) = spawn_one_shot(MockResponse::json("200 OK", body));

        let source = CodexHttpSource::from_codex_home(tmp.path().to_path_buf())
            .with_usage_url(url)
            .with_clock(Arc::new(FixedClock(now)));

        let reading = source.fetch();
        handle.join().unwrap();

        assert_eq!(reading.provider, ProviderId::Codex);
        assert_eq!(reading.error, None);
        assert_eq!(reading.status_code, Some(200));
        let fh = reading.five_hour.expect("five_hour");
        assert_eq!(fh.utilization_pct, 12.5);
        assert_eq!(fh.resets_at.unwrap().0.timestamp(), 1787860125);
        let sd = reading.seven_day.expect("seven_day");
        assert_eq!(sd.utilization_pct, 64.0);
        assert_eq!(sd.resets_at.unwrap().0.timestamp(), 1788272951);

        let req = captured.lock().unwrap().clone().expect("request captured");
        assert!(
            req.headers
                .contains(&("authorization".into(), "Bearer opaque-token-not-jwt".into()))
        );
        assert!(
            req.headers
                .contains(&("chatgpt-account-id".into(), "acct-123".into()))
        );
        assert!(
            req.headers
                .contains(&("user-agent".into(), CODEX_USER_AGENT.into()))
        );
    }

    #[test]
    fn opaque_token_without_account_id_omits_account_header() {
        let now = Utc.with_ymd_and_hms(2026, 6, 20, 12, 0, 0).unwrap();
        let tmp = tempdir().unwrap();
        write_auth(tmp.path(), r#"{"tokens":{"access_token":"opaque-tok"}}"#);

        let body = r#"{"rate_limit":{"primary_window":{"used_percent":0,"reset_at":null}}}"#;
        let (url, captured, handle) = spawn_one_shot(MockResponse::json("200 OK", body));

        let reading = CodexHttpSource::from_codex_home(tmp.path().to_path_buf())
            .with_usage_url(url)
            .with_clock(Arc::new(FixedClock(now)))
            .fetch();
        handle.join().unwrap();

        assert_eq!(reading.error, None);
        assert_eq!(reading.five_hour.unwrap().utilization_pct, 0.0);
        let req = captured.lock().unwrap().clone().expect("request captured");
        assert!(!req.headers.iter().any(|(k, _)| k == "chatgpt-account-id"));
    }

    #[test]
    fn expired_jwt_skips_http_request() {
        let now = Utc.with_ymd_and_hms(2026, 6, 20, 12, 0, 0).unwrap();
        let expired = (now - ChronoDuration::minutes(5)).timestamp();
        let tmp = tempdir().unwrap();
        let jwt = fake_jwt(Some(expired));
        write_auth(
            tmp.path(),
            &format!(r#"{{"tokens":{{"access_token":"{jwt}"}}}}"#),
        );

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}/usage", listener.local_addr().unwrap());

        let reading = CodexHttpSource::from_codex_home(tmp.path().to_path_buf())
            .with_usage_url(url)
            .with_clock(Arc::new(FixedClock(now)))
            .fetch();

        assert_eq!(reading.error, Some(FetchError::TokenExpired));
        assert_eq!(reading.status_code, None);
        assert!(listener.accept().is_err());
    }

    #[test]
    fn contract_403_and_bad_window_and_missing_windows() {
        let now = Utc.with_ymd_and_hms(2026, 6, 20, 12, 0, 0).unwrap();
        let tmp = tempdir().unwrap();
        write_auth(tmp.path(), r#"{"tokens":{"access_token":"tok"}}"#);

        let (url, _, h1) = spawn_one_shot(MockResponse::json("403 Forbidden", "{}"));
        let r1 = CodexHttpSource::from_codex_home(tmp.path().to_path_buf())
            .with_usage_url(url)
            .with_clock(Arc::new(FixedClock(now)))
            .fetch();
        h1.join().unwrap();
        assert_eq!(r1.error, Some(FetchError::TokenExpired));
        assert_eq!(r1.status_code, Some(403));

        let (url2, _, h2) = spawn_one_shot(MockResponse::json(
            "200 OK",
            r#"{"rate_limit":{"primary_window":{"used_percent":"lots"}}}"#,
        ));
        let r2 = CodexHttpSource::from_codex_home(tmp.path().to_path_buf())
            .with_usage_url(url2)
            .with_clock(Arc::new(FixedClock(now)))
            .fetch();
        h2.join().unwrap();
        assert_eq!(r2.error, Some(FetchError::BadResponse));

        let (url3, _, h3) = spawn_one_shot(MockResponse::json(
            "200 OK",
            r#"{"rate_limit":{"primary_window":null,"secondary_window":null}}"#,
        ));
        let r3 = CodexHttpSource::from_codex_home(tmp.path().to_path_buf())
            .with_usage_url(url3)
            .with_clock(Arc::new(FixedClock(now)))
            .fetch();
        h3.join().unwrap();
        assert_eq!(r3.error, Some(FetchError::NoData));

        let mut resp429 = MockResponse::json("429 Too Many Requests", "{}");
        resp429.headers.push(("Retry-After".into(), "90".into()));
        let (url4, _, h4) = spawn_one_shot(resp429);
        let r4 = CodexHttpSource::from_codex_home(tmp.path().to_path_buf())
            .with_usage_url(url4)
            .with_clock(Arc::new(FixedClock(now)))
            .fetch();
        h4.join().unwrap();
        assert_eq!(r4.error, Some(FetchError::RateLimited));
        assert_eq!(r4.retry_after_seconds, Some(90));
    }

    #[test]
    fn missing_or_malformed_auth_returns_no_credentials() {
        let now = Utc.with_ymd_and_hms(2026, 6, 20, 12, 0, 0).unwrap();
        let tmp = tempdir().unwrap();

        let missing = CodexHttpSource::from_codex_home(tmp.path().to_path_buf())
            .with_clock(Arc::new(FixedClock(now)))
            .fetch();
        assert_eq!(missing.error, Some(FetchError::NoCredentials));

        write_auth(tmp.path(), "{broken");
        let broken = CodexHttpSource::from_codex_home(tmp.path().to_path_buf())
            .with_clock(Arc::new(FixedClock(now)))
            .fetch();
        assert_eq!(broken.error, Some(FetchError::NoCredentials));
    }

    #[test]
    fn token_expiry_parses_jwt_and_ignores_opaque_tokens() {
        let ts = Utc.with_ymd_and_hms(2026, 9, 4, 16, 4, 44).unwrap();
        assert_eq!(token_expiry(&fake_jwt(Some(ts.timestamp()))), Some(ts));
        assert_eq!(token_expiry(&fake_jwt(None)), None);
        assert_eq!(token_expiry("not-a-jwt"), None);
        assert_eq!(token_expiry("a.b.c"), None);
        assert_eq!(token_expiry(""), None);
    }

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

        let source = CodexHttpSource::from_codex_home(tmp.path().to_path_buf());
        let servers = source.configured_mcp_servers();
        assert_eq!(
            servers,
            vec!["github".to_string(), "my-server_1".to_string()]
        );
    }
}
