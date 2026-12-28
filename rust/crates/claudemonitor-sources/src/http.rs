//! Shared HTTP JSON usage request helper and closed failure ladder.
//!
//! Nothing panics across this boundary: every transport, status, timeout, or
//! decode problem maps cleanly onto [`claudemonitor_core::models::FetchError`].

use std::io::ErrorKind;
use std::time::Duration;

use claudemonitor_core::models::{FetchError, ProviderId, Reading};
use claudemonitor_core::scheduler::MAX_RETRY_AFTER_SECONDS;
use claudemonitor_core::time::ObservedAt;
use serde_json::Value;

/// Default per-request HTTP timeout matching the Python fetcher.
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// Typed failure returned by the shared HTTP usage request helper.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{error:?}: {detail}")]
pub struct HttpFetchFailure {
    pub error: FetchError,
    pub status_code: Option<u16>,
    pub retry_after_seconds: Option<u64>,
    pub detail: String,
}

impl HttpFetchFailure {
    /// Construct a failure with no HTTP status code or Retry-After hint.
    pub fn transport(error: FetchError, detail: impl Into<String>) -> Self {
        Self {
            error,
            status_code: None,
            retry_after_seconds: None,
            detail: detail.into(),
        }
    }

    /// Construct a failure associated with an HTTP status code.
    pub fn status(
        error: FetchError,
        status_code: u16,
        retry_after_seconds: Option<u64>,
        detail: impl Into<String>,
    ) -> Self {
        Self {
            error,
            status_code: Some(status_code),
            retry_after_seconds,
            detail: detail.into(),
        }
    }

    /// Convert this failure into a normalized error [`Reading`].
    pub fn into_reading(self, provider: ProviderId, observed_at: ObservedAt) -> Reading {
        Reading {
            provider,
            observed_at,
            five_hour: None,
            seven_day: None,
            error: Some(self.error),
            status_code: self.status_code,
            retry_after_seconds: self.retry_after_seconds,
        }
    }
}

/// Parse a `Retry-After` header value as strictly positive integer seconds, at most one day.
pub fn parse_retry_after_seconds(raw: Option<&str>) -> Option<u64> {
    // Wider than u64, so an absurd value is clamped and not read as "no header".
    let seconds: u128 = raw?.trim().parse().ok()?;
    (seconds > 0).then_some(seconds.min(u128::from(MAX_RETRY_AFTER_SECONDS)) as u64)
}

/// Build a configured `ureq::Agent` with global timeout and non-throwing HTTP status codes.
///
/// Redirects are not followed: a usage API that redirects sends the client to a login page,
/// and its HTML would be reported as a bad response.
fn build_agent(timeout: Duration) -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(timeout))
        .http_status_as_error(false)
        .max_redirects(0)
        .build()
        .into()
}

/// Map a `ureq::Error` onto the closed [`FetchError`] failure ladder.
fn classify_ureq_error(err: ureq::Error) -> HttpFetchFailure {
    match err {
        ureq::Error::Timeout(kind) => HttpFetchFailure::transport(
            FetchError::Timeout,
            format!("request timed out ({kind:?})"),
        ),
        ureq::Error::Io(io_err)
            if matches!(io_err.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) =>
        {
            HttpFetchFailure::transport(FetchError::Timeout, format!("I/O timeout: {io_err}"))
        }
        ureq::Error::StatusCode(code) => classify_status_code(code, None),
        other => HttpFetchFailure::transport(FetchError::Offline, other.to_string()),
    }
}

/// Map a non-2xx HTTP status code onto the closed [`FetchError`] ladder.
fn classify_status_code(status_code: u16, retry_after: Option<&str>) -> HttpFetchFailure {
    match status_code {
        401 | 403 => HttpFetchFailure::status(
            FetchError::TokenExpired,
            status_code,
            None,
            format!("HTTP {status_code} (token expired or rejected)"),
        ),
        429 => {
            let retry_after_seconds = parse_retry_after_seconds(retry_after);
            HttpFetchFailure::status(
                FetchError::RateLimited,
                429,
                retry_after_seconds,
                format!("HTTP 429 rate limited (retry-after={retry_after_seconds:?})"),
            )
        }
        code => HttpFetchFailure::status(FetchError::Offline, code, None, format!("HTTP {code}")),
    }
}

/// Issue a GET request expecting a JSON body, returning the parsed JSON value.
pub fn get_json(
    url: &str,
    headers: &[(&str, &str)],
    timeout: Duration,
) -> Result<Value, HttpFetchFailure> {
    get_json_with_status(url, headers, timeout).map(|(_, value)| value)
}

/// Issue a GET request expecting a JSON body, returning `(status_code, json_value)`.
pub fn get_json_with_status(
    url: &str,
    headers: &[(&str, &str)],
    timeout: Duration,
) -> Result<(u16, Value), HttpFetchFailure> {
    let agent = build_agent(timeout);
    let mut request = agent.get(url);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }

    let mut response = request.call().map_err(classify_ureq_error)?;
    let status = response.status().as_u16();

    if !(200..=299).contains(&status) {
        let retry_after = response
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        return Err(classify_status_code(status, retry_after.as_deref()));
    }

    let body_text = response
        .body_mut()
        .read_to_string()
        .map_err(classify_ureq_error)?;

    let parsed: Value = serde_json::from_str(&body_text).map_err(|err| {
        HttpFetchFailure::status(
            FetchError::BadResponse,
            status,
            None,
            format!("invalid JSON body: {err}"),
        )
    })?;

    Ok((status, parsed))
}

#[cfg(test)]
pub(crate) mod test_server {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::Duration;

    /// Captured request metadata from the local loopback test server.
    #[derive(Debug, Clone, Default)]
    pub struct CapturedRequest {
        pub request_line: String,
        pub headers: Vec<(String, String)>,
    }

    /// Canned HTTP response served by [`spawn_one_shot`].
    pub struct MockResponse {
        pub status_line: String,
        pub headers: Vec<(String, String)>,
        pub body: String,
        pub delay: Duration,
    }

    impl MockResponse {
        pub fn json(status_line: &str, body: &str) -> Self {
            Self {
                status_line: status_line.to_string(),
                headers: vec![("Content-Type".to_string(), "application/json".to_string())],
                body: body.to_string(),
                delay: Duration::ZERO,
            }
        }
    }

    /// Spawn a one-shot loopback HTTP/1.1 server and return its base URL, captured request, and join handle.
    pub fn spawn_one_shot(
        response: MockResponse,
    ) -> (
        String,
        Arc<Mutex<Option<CapturedRequest>>>,
        thread::JoinHandle<()>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let captured = Arc::new(Mutex::new(None));
        let captured_clone = Arc::clone(&captured);

        let handle = thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
                let mut request_line = String::new();
                let _ = reader.read_line(&mut request_line);
                let mut req_headers = Vec::new();
                loop {
                    let mut line = String::new();
                    match reader.read_line(&mut line) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {
                            let trimmed = line.trim_end_matches(['\r', '\n']);
                            if trimmed.is_empty() {
                                break;
                            }
                            if let Some((k, v)) = trimmed.split_once(':') {
                                req_headers
                                    .push((k.trim().to_ascii_lowercase(), v.trim().to_string()));
                            }
                        }
                    }
                }
                *captured_clone.lock().unwrap() = Some(CapturedRequest {
                    request_line: request_line.trim().to_string(),
                    headers: req_headers,
                });

                if !response.delay.is_zero() {
                    thread::sleep(response.delay);
                }

                let mut raw = format!("HTTP/1.1 {}\r\n", response.status_line);
                raw.push_str(&format!("Content-Length: {}\r\n", response.body.len()));
                raw.push_str("Connection: close\r\n");
                for (k, v) in &response.headers {
                    raw.push_str(&format!("{k}: {v}\r\n"));
                }
                raw.push_str("\r\n");
                raw.push_str(&response.body);
                let _ = stream.write_all(raw.as_bytes());
                let _ = stream.flush();
            }
        });

        (format!("http://{addr}/usage"), captured, handle)
    }
}

#[cfg(test)]
mod tests {
    use super::test_server::{MockResponse, spawn_one_shot};
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn parse_retry_after_accepts_only_positive_integers() {
        assert_eq!(parse_retry_after_seconds(Some("224")), Some(224));
        assert_eq!(parse_retry_after_seconds(Some(" 45 ")), Some(45));
        assert_eq!(parse_retry_after_seconds(Some("0")), None);
        assert_eq!(parse_retry_after_seconds(Some("-5")), None);
        assert_eq!(parse_retry_after_seconds(Some("abc")), None);
        assert_eq!(parse_retry_after_seconds(None), None);
    }

    #[test]
    fn get_json_returns_parsed_value_and_forwards_headers() {
        let (url, captured, handle) =
            spawn_one_shot(MockResponse::json("200 OK", r#"{"ok":true,"count":3}"#));

        let result = get_json(
            &url,
            &[("Authorization", "Bearer tok"), ("X-Custom", "abc")],
            Duration::from_secs(2),
        )
        .expect("200 JSON should succeed");
        handle.join().unwrap();

        assert_eq!(result["ok"], true);
        assert_eq!(result["count"], 3);
        let req = captured.lock().unwrap().clone().expect("request captured");
        assert!(req.request_line.starts_with("GET /usage "));
        assert!(
            req.headers
                .contains(&("authorization".into(), "Bearer tok".into()))
        );
        assert!(req.headers.contains(&("x-custom".into(), "abc".into())));
    }

    #[test]
    fn status_401_and_403_map_to_token_expired() {
        for (line, code) in [("401 Unauthorized", 401), ("403 Forbidden", 403)] {
            let (url, _, handle) = spawn_one_shot(MockResponse::json(line, r#"{"error":"nope"}"#));
            let err = get_json(&url, &[], Duration::from_secs(2)).unwrap_err();
            handle.join().unwrap();
            assert_eq!(err.error, FetchError::TokenExpired);
            assert_eq!(err.status_code, Some(code));
        }
    }

    #[test]
    fn status_429_maps_to_rate_limited_with_and_without_retry_after() {
        let mut resp = MockResponse::json("429 Too Many Requests", "{}");
        resp.headers.push(("Retry-After".into(), "120".into()));
        let (url, _, handle) = spawn_one_shot(resp);
        let err = get_json(&url, &[], Duration::from_secs(2)).unwrap_err();
        handle.join().unwrap();
        assert_eq!(err.error, FetchError::RateLimited);
        assert_eq!(err.status_code, Some(429));
        assert_eq!(err.retry_after_seconds, Some(120));

        let (url2, _, handle2) = spawn_one_shot(MockResponse::json("429 Too Many Requests", "{}"));
        let err2 = get_json(&url2, &[], Duration::from_secs(2)).unwrap_err();
        handle2.join().unwrap();
        assert_eq!(err2.error, FetchError::RateLimited);
        assert_eq!(err2.retry_after_seconds, None);
    }

    #[test]
    fn server_503_maps_to_offline_with_status_code() {
        let (url, _, handle) = spawn_one_shot(MockResponse::json("503 Service Unavailable", "{}"));
        let err = get_json(&url, &[], Duration::from_secs(2)).unwrap_err();
        handle.join().unwrap();
        assert_eq!(err.error, FetchError::Offline);
        assert_eq!(err.status_code, Some(503));
    }

    #[test]
    fn invalid_json_on_200_maps_to_bad_response() {
        let (url, _, handle) =
            spawn_one_shot(MockResponse::json("200 OK", "<html>not json</html>"));
        let err = get_json(&url, &[], Duration::from_secs(2)).unwrap_err();
        handle.join().unwrap();
        assert_eq!(err.error, FetchError::BadResponse);
        assert_eq!(err.status_code, Some(200));
    }

    #[test]
    fn slow_server_maps_to_timeout() {
        let mut resp = MockResponse::json("200 OK", "{}");
        resp.delay = Duration::from_millis(600);
        let (url, _, handle) = spawn_one_shot(resp);
        let err = get_json(&url, &[], Duration::from_millis(120)).unwrap_err();
        let _ = handle.join();
        assert_eq!(err.error, FetchError::Timeout);
        assert_eq!(err.status_code, None);
    }

    #[test]
    fn refused_connection_maps_to_offline() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);

        // Windows loopback TCP SYN retries take ~2s before reporting ECONNREFUSED.
        let url = format!("http://{addr}/usage");
        let err = get_json(&url, &[], Duration::from_secs(6)).unwrap_err();
        assert_eq!(err.error, FetchError::Offline);
        assert_eq!(err.status_code, None);
    }

    #[test]
    fn abrupt_connection_drop_maps_to_offline() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            if let Ok((stream, _)) = listener.accept() {
                drop(stream);
            }
        });

        let url = format!("http://{addr}/usage");
        let err = get_json(&url, &[], Duration::from_secs(2)).unwrap_err();
        handle.join().unwrap();
        assert_eq!(err.error, FetchError::Offline);
        assert_eq!(err.status_code, None);
    }

    #[test]
    fn invalid_url_returns_offline_without_panicking() {
        let err = get_json("not a valid url://[", &[], Duration::from_secs(1)).unwrap_err();
        assert_eq!(err.error, FetchError::Offline);
        assert_eq!(err.status_code, None);
    }
}
