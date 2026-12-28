//! Claude OAuth usage source reading `~/.claude/.credentials.json` and Anthropic's usage endpoint.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use claudemonitor_core::models::{FetchError, ProviderId, Reading, UsageWindow};
use claudemonitor_core::time::{Clock, ObservedAt, ResetsAt, SystemClock};
use serde_json::Value;

use crate::http::{DEFAULT_REQUEST_TIMEOUT, get_json_with_status};
use crate::source::ReadingSource;

/// Anthropic OAuth usage endpoint URL.
pub const CLAUDE_USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";

/// Required `anthropic-beta` header for the OAuth usage endpoint.
pub const CLAUDE_OAUTH_BETA_HEADER: &str = "oauth-2025-04-20";

/// Parsed Claude OAuth credentials from `.credentials.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaudeCredentials {
    pub access_token: String,
    pub expires_at: Option<DateTime<Utc>>,
}

/// Return the default Claude credentials file path (`~/.claude/.credentials.json`).
pub fn default_credentials_path() -> PathBuf {
    user_home_dir().join(".claude").join(".credentials.json")
}

/// Resolve the current user's home directory on Windows and Unix.
pub(crate) fn user_home_dir() -> PathBuf {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Parse an optional Unix-millisecond JSON value into a UTC timestamp.
fn parse_millis_timestamp(value: &Value) -> Option<DateTime<Utc>> {
    if let Some(ms) = value.as_i64() {
        return DateTime::from_timestamp_millis(ms);
    }
    let ms_f64 = value.as_f64()?;
    if !ms_f64.is_finite() {
        return None;
    }
    DateTime::from_timestamp_millis(ms_f64.trunc() as i64)
}

/// Parse Claude credentials JSON into an access token and optional UTC expiry.
pub fn parse_credentials(payload: &Value) -> Option<ClaudeCredentials> {
    let oauth = payload.get("claudeAiOauth")?.as_object()?;
    let access_token = oauth.get("accessToken")?.as_str()?.trim();
    if access_token.is_empty() {
        return None;
    }

    let expires_at = match oauth.get("expiresAt") {
        None | Some(Value::Null) => None,
        Some(raw) => Some(parse_millis_timestamp(raw)?),
    };

    Some(ClaudeCredentials {
        access_token: access_token.to_string(),
        expires_at,
    })
}

/// Read and parse Claude credentials from disk, returning `NoCredentials` if unavailable.
fn read_credentials_file(path: &Path) -> Result<ClaudeCredentials, FetchError> {
    let raw = fs::read_to_string(path).map_err(|err| {
        tracing::warn!(path = %path.display(), error = %err, "claude credentials unavailable");
        FetchError::NoCredentials
    })?;
    let payload: Value = serde_json::from_str(&raw).map_err(|err| {
        tracing::warn!(path = %path.display(), error = %err, "claude credentials JSON invalid");
        FetchError::NoCredentials
    })?;
    parse_credentials(&payload).ok_or_else(|| {
        tracing::warn!(path = %path.display(), "claude credentials missing accessToken");
        FetchError::NoCredentials
    })
}

/// Parse one Anthropic allowance window object (`utilization`, optional RFC3339 `resets_at`).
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
        .get("utilization")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite())
        .ok_or(FetchError::BadResponse)?;

    let resets_at = match obj.get("resets_at") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => {
            let parsed = DateTime::parse_from_rfc3339(s).map_err(|_| FetchError::BadResponse)?;
            Some(ResetsAt(parsed.with_timezone(&Utc)))
        }
        Some(_) => return Err(FetchError::BadResponse),
    };

    Ok(Some(UsageWindow {
        utilization_pct,
        resets_at,
    }))
}

/// Parse Anthropic's usage response JSON into `(five_hour, seven_day)` windows.
///
/// Missing both windows returns `Err(FetchError::NoData)`; malformed shapes or
/// non-numeric utilizations return `Err(FetchError::BadResponse)`.
pub fn parse_usage_windows(
    body: &Value,
) -> Result<(Option<UsageWindow>, Option<UsageWindow>), FetchError> {
    let obj = body.as_object().ok_or(FetchError::BadResponse)?;
    let five_hour = match obj.get("five_hour") {
        Some(val) => parse_window(val)?,
        None => None,
    };
    let seven_day = match obj.get("seven_day") {
        Some(val) => parse_window(val)?,
        None => None,
    };

    if five_hour.is_none() && seven_day.is_none() {
        return Err(FetchError::NoData);
    }
    Ok((five_hour, seven_day))
}

/// Build an error [`Reading`] for Claude with optional status code.
fn error_reading(observed_at: ObservedAt, error: FetchError, status_code: Option<u16>) -> Reading {
    Reading {
        provider: ProviderId::Claude,
        observed_at,
        five_hour: None,
        seven_day: None,
        error: Some(error),
        status_code,
        retry_after_seconds: None,
    }
}

/// Usage source for Anthropic Claude OAuth accounts.
pub struct ClaudeOAuthSource {
    credentials_path: PathBuf,
    usage_url: String,
    timeout: Duration,
    clock: Arc<dyn Clock>,
    default_model_override: Option<String>,
}

impl Default for ClaudeOAuthSource {
    fn default() -> Self {
        Self::new(default_credentials_path())
    }
}

impl ClaudeOAuthSource {
    /// Create a Claude usage source pointing at `credentials_path` and the production URL.
    pub fn new(credentials_path: PathBuf) -> Self {
        Self {
            credentials_path,
            usage_url: CLAUDE_USAGE_URL.to_string(),
            timeout: DEFAULT_REQUEST_TIMEOUT,
            clock: Arc::new(SystemClock),
            default_model_override: None,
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

    /// Override `ANTHROPIC_MODEL` reading for deterministic tests.
    pub fn with_default_model_env(mut self, value: Option<String>) -> Self {
        self.default_model_override = Some(value.unwrap_or_default());
        self
    }

    /// Return the configured credentials file path.
    pub fn credentials_path(&self) -> &Path {
        &self.credentials_path
    }
}

impl ReadingSource for ClaudeOAuthSource {
    fn provider(&self) -> ProviderId {
        ProviderId::Claude
    }

    fn fetch(&self) -> Reading {
        let now = self.clock.now_utc();
        let observed_at = ObservedAt(now);

        let credentials = match read_credentials_file(&self.credentials_path) {
            Ok(creds) => creds,
            Err(err) => return error_reading(observed_at, err, None),
        };

        if let Some(expires_at) = credentials.expires_at
            && expires_at <= now
        {
            tracing::warn!(
                %expires_at,
                "claude token expired on disk — skipping HTTP request"
            );
            return error_reading(observed_at, FetchError::TokenExpired, None);
        }

        let auth_header = format!("Bearer {}", credentials.access_token);
        let headers = [
            ("Authorization", auth_header.as_str()),
            ("anthropic-beta", CLAUDE_OAUTH_BETA_HEADER),
        ];

        let (status, body) = match get_json_with_status(&self.usage_url, &headers, self.timeout) {
            Ok(ok) => ok,
            Err(failure) => {
                tracing::warn!(error = ?failure.error, status = ?failure.status_code, detail = %failure.detail, "claude fetch failed");
                return failure.into_reading(ProviderId::Claude, observed_at);
            }
        };

        match parse_usage_windows(&body) {
            Ok((five_hour, seven_day)) => {
                tracing::info!(
                    five_hour = ?five_hour.as_ref().map(|w| w.utilization_pct),
                    seven_day = ?seven_day.as_ref().map(|w| w.utilization_pct),
                    "fetched claude usage"
                );
                Reading {
                    provider: ProviderId::Claude,
                    observed_at,
                    five_hour,
                    seven_day,
                    error: None,
                    status_code: Some(status),
                    retry_after_seconds: None,
                }
            }
            Err(err) => {
                tracing::warn!(error = ?err, status, "claude response shape rejected");
                error_reading(observed_at, err, Some(status))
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

    fn write_creds(dir: &Path, json: &str) -> PathBuf {
        let path = dir.join(".credentials.json");
        fs::write(&path, json).unwrap();
        path
    }

    fn valid_creds_json(expires_at_ms: Option<i64>) -> String {
        match expires_at_ms {
            Some(ms) => {
                format!(r#"{{"claudeAiOauth":{{"accessToken":"sk-ant-test","expiresAt":{ms}}}}}"#)
            }
            None => r#"{"claudeAiOauth":{"accessToken":"sk-ant-test"}}"#.to_string(),
        }
    }

    #[test]
    fn contract_200_maps_both_windows_and_sends_required_headers() {
        let now = Utc.with_ymd_and_hms(2026, 6, 20, 12, 0, 0).unwrap();
        let future_ms = (now + ChronoDuration::hours(1)).timestamp_millis();
        let tmp = tempdir().unwrap();
        let creds = write_creds(tmp.path(), &valid_creds_json(Some(future_ms)));

        let body = r#"{
            "five_hour": {"utilization": 30.5, "resets_at": "2026-06-20T14:00:00Z"},
            "seven_day": {"utilization": 10.0, "resets_at": "2026-06-23T14:00:00Z"}
        }"#;
        let (url, captured, handle) = spawn_one_shot(MockResponse::json("200 OK", body));

        let source = ClaudeOAuthSource::new(creds)
            .with_usage_url(url)
            .with_clock(Arc::new(FixedClock(now)));

        let reading = source.fetch();
        handle.join().unwrap();

        assert_eq!(reading.provider, ProviderId::Claude);
        assert_eq!(reading.observed_at, ObservedAt(now));
        assert_eq!(reading.error, None);
        assert_eq!(reading.status_code, Some(200));
        let fh = reading.five_hour.expect("five_hour window");
        assert_eq!(fh.utilization_pct, 30.5);
        assert_eq!(
            fh.resets_at.unwrap().0,
            Utc.with_ymd_and_hms(2026, 6, 20, 14, 0, 0).unwrap()
        );
        let sd = reading.seven_day.expect("seven_day window");
        assert_eq!(sd.utilization_pct, 10.0);

        let req = captured.lock().unwrap().clone().expect("request captured");
        assert!(
            req.headers
                .contains(&("authorization".into(), "Bearer sk-ant-test".into()))
        );
        assert!(
            req.headers
                .contains(&("anthropic-beta".into(), CLAUDE_OAUTH_BETA_HEADER.into()))
        );
    }

    #[test]
    fn contract_401_and_403_return_token_expired() {
        let now = Utc.with_ymd_and_hms(2026, 6, 20, 12, 0, 0).unwrap();
        let tmp = tempdir().unwrap();
        let creds = write_creds(tmp.path(), &valid_creds_json(None));

        for (status_line, code) in [("401 Unauthorized", 401), ("403 Forbidden", 403)] {
            let (url, _, handle) = spawn_one_shot(MockResponse::json(status_line, "{}"));
            let source = ClaudeOAuthSource::new(creds.clone())
                .with_usage_url(url)
                .with_clock(Arc::new(FixedClock(now)));
            let reading = source.fetch();
            handle.join().unwrap();
            assert_eq!(reading.error, Some(FetchError::TokenExpired));
            assert_eq!(reading.status_code, Some(code));
        }
    }

    #[test]
    fn contract_429_with_and_without_retry_after() {
        let now = Utc.with_ymd_and_hms(2026, 6, 20, 12, 0, 0).unwrap();
        let tmp = tempdir().unwrap();
        let creds = write_creds(tmp.path(), &valid_creds_json(None));

        let mut resp = MockResponse::json("429 Too Many Requests", "{}");
        resp.headers.push(("Retry-After".into(), "224".into()));
        let (url, _, handle) = spawn_one_shot(resp);
        let r1 = ClaudeOAuthSource::new(creds.clone())
            .with_usage_url(url)
            .with_clock(Arc::new(FixedClock(now)))
            .fetch();
        handle.join().unwrap();
        assert_eq!(r1.error, Some(FetchError::RateLimited));
        assert_eq!(r1.status_code, Some(429));
        assert_eq!(r1.retry_after_seconds, Some(224));

        let (url2, _, handle2) = spawn_one_shot(MockResponse::json("429 Too Many Requests", "{}"));
        let r2 = ClaudeOAuthSource::new(creds)
            .with_usage_url(url2)
            .with_clock(Arc::new(FixedClock(now)))
            .fetch();
        handle2.join().unwrap();
        assert_eq!(r2.error, Some(FetchError::RateLimited));
        assert_eq!(r2.retry_after_seconds, None);
    }

    #[test]
    fn contract_malformed_json_and_invalid_numbers_return_bad_response() {
        let now = Utc.with_ymd_and_hms(2026, 6, 20, 12, 0, 0).unwrap();
        let tmp = tempdir().unwrap();
        let creds = write_creds(tmp.path(), &valid_creds_json(None));

        let (url, _, handle) = spawn_one_shot(MockResponse::json("200 OK", "{not json"));
        let r1 = ClaudeOAuthSource::new(creds.clone())
            .with_usage_url(url)
            .with_clock(Arc::new(FixedClock(now)))
            .fetch();
        handle.join().unwrap();
        assert_eq!(r1.error, Some(FetchError::BadResponse));
        assert_eq!(r1.status_code, Some(200));

        let (url2, _, handle2) = spawn_one_shot(MockResponse::json(
            "200 OK",
            r#"{"five_hour":{"utilization":"lots"}}"#,
        ));
        let r2 = ClaudeOAuthSource::new(creds)
            .with_usage_url(url2)
            .with_clock(Arc::new(FixedClock(now)))
            .fetch();
        handle2.join().unwrap();
        assert_eq!(r2.error, Some(FetchError::BadResponse));
        assert_eq!(r2.status_code, Some(200));
    }

    #[test]
    fn contract_missing_both_windows_returns_no_data() {
        let now = Utc.with_ymd_and_hms(2026, 6, 20, 12, 0, 0).unwrap();
        let tmp = tempdir().unwrap();
        let creds = write_creds(tmp.path(), &valid_creds_json(None));

        let (url, _, handle) = spawn_one_shot(MockResponse::json("200 OK", "{}"));
        let reading = ClaudeOAuthSource::new(creds)
            .with_usage_url(url)
            .with_clock(Arc::new(FixedClock(now)))
            .fetch();
        handle.join().unwrap();
        assert_eq!(reading.error, Some(FetchError::NoData));
        assert_eq!(reading.status_code, Some(200));
        assert!(reading.five_hour.is_none());
        assert!(reading.seven_day.is_none());
    }

    #[test]
    fn contract_expired_token_on_disk_skips_http_request() {
        let now = Utc.with_ymd_and_hms(2026, 6, 20, 12, 0, 0).unwrap();
        let expired_ms = (now - ChronoDuration::minutes(5)).timestamp_millis();
        let tmp = tempdir().unwrap();
        let creds = write_creds(tmp.path(), &valid_creds_json(Some(expired_ms)));

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}/usage", listener.local_addr().unwrap());

        let reading = ClaudeOAuthSource::new(creds)
            .with_usage_url(url)
            .with_clock(Arc::new(FixedClock(now)))
            .fetch();

        assert_eq!(reading.error, Some(FetchError::TokenExpired));
        assert_eq!(reading.status_code, None);
        assert!(
            listener.accept().is_err(),
            "expired token must not trigger any HTTP request"
        );
    }

    #[test]
    fn missing_or_invalid_credentials_return_no_credentials() {
        let now = Utc.with_ymd_and_hms(2026, 6, 20, 12, 0, 0).unwrap();
        let tmp = tempdir().unwrap();

        let missing = ClaudeOAuthSource::new(tmp.path().join("missing.json"))
            .with_clock(Arc::new(FixedClock(now)))
            .fetch();
        assert_eq!(missing.error, Some(FetchError::NoCredentials));

        let invalid = write_creds(tmp.path(), "{not json");
        let r_invalid = ClaudeOAuthSource::new(invalid)
            .with_clock(Arc::new(FixedClock(now)))
            .fetch();
        assert_eq!(r_invalid.error, Some(FetchError::NoCredentials));

        let no_token = write_creds(tmp.path(), r#"{"claudeAiOauth":{}}"#);
        let r_no_token = ClaudeOAuthSource::new(no_token)
            .with_clock(Arc::new(FixedClock(now)))
            .fetch();
        assert_eq!(r_no_token.error, Some(FetchError::NoCredentials));
    }

    #[test]
    fn default_model_trims_or_returns_empty() {
        let tmp = tempdir().unwrap();
        let set = ClaudeOAuthSource::new(tmp.path().join("c.json"))
            .with_default_model_env(Some("  claude-sonnet-5  ".into()));
        assert_eq!(set.default_model(), "claude-sonnet-5");

        let unset = ClaudeOAuthSource::new(tmp.path().join("c.json")).with_default_model_env(None);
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
