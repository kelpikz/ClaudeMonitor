//! End-to-end contract and unit tests for T3-Code-style CLI usage sources
//! (`cli_session`, `ClaudeCliSource`, `CodexCliSource`).
#![cfg(windows)]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use chrono::{DateTime, TimeZone, Utc};
use claudemonitor_core::models::{FetchError, ProviderId};
use claudemonitor_core::time::{Clock, ObservedAt};
use claudemonitor_sources::claude::{
    self, ClaudeCliSource, classify_claude_error, claude_probe_args, claude_probe_env_changes,
    default_managed_mcp_paths, extract_control_response, get_usage_request_json,
    has_any_managed_mcp_config, has_managed_mcp_config, initialize_request_json,
    is_claude_unauthenticated, is_control_response_for, parse_get_usage_response,
    parse_usage_windows as parse_claude_usage_windows,
};
use claudemonitor_sources::cli_session::{
    EnvChange, JsonLineSession, MAX_CONSECUTIVE_STRAY_LINES, SessionError,
    read_matching_json_from_channel,
};
use claudemonitor_sources::codex::{
    self, CodexAccountKind, CodexCliSource, account_read_request_json, check_codex_account,
    classify_codex_rpc_error, codex_app_server_args, codex_probe_env_changes,
    config_read_request_json, extract_jsonrpc_result,
    initialize_request_json as codex_initialize_request_json, initialized_notification_json,
    is_jsonrpc_response_for, parse_app_server_rate_limits, rate_limits_read_request_json,
    routes_to_native_openai,
};
use claudemonitor_sources::{CliRunner, ProviderRegistry, ReadingSource};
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

fn fixed_time() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 28, 12, 0, 0).unwrap()
}

/// Escape a path for a PowerShell single-quoted string literal.
fn ps_quote(path: &Path) -> String {
    format!("'{}'", path.to_string_lossy().replace('\'', "''"))
}

/// Write a Windows `.cmd` fake CLI shim backed by a small PowerShell stdin/stdout
/// line-reader script so back-to-back NDJSON lines (such as `initialized` followed
/// immediately by `account/read`) are never dropped by `cmd.exe`'s `set /p` buffer.
///
/// Using raw UTF-8 `StreamReader` + `OpenStandardOutput` guarantees exact UTF-8 JSON
/// bytes and immediate flushing over anonymous pipes.
struct FakeCliScript {
    program: PathBuf,
    captured_stdin: PathBuf,
    captured_argv: PathBuf,
    captured_env: PathBuf,
}

fn write_fake_cli(dir: &Path, name: &str, steps: &[&[&str]], extra_tail: &str) -> FakeCliScript {
    let program = dir.join(format!("{name}.cmd"));
    let captured_stdin = dir.join(format!("{name}.stdin.jsonl"));
    let captured_argv = dir.join(format!("{name}.argv.txt"));
    let captured_env = dir.join(format!("{name}.env.txt"));

    let mut script = String::new();
    script.push_str("@echo off\r\n");
    script.push_str("setlocal EnableDelayedExpansion\r\n");
    script.push_str(&format!("echo %* >\"{}\"\r\n", captured_argv.display()));
    script.push_str(&format!(
        "(echo ENABLE_CLAUDEAI_MCP_SERVERS=!ENABLE_CLAUDEAI_MCP_SERVERS!&echo CLAUDE_CODE_AUTO_CONNECT_IDE=!CLAUDE_CODE_AUTO_CONNECT_IDE!&echo CLAUDE_CODE_IDE_SKIP_AUTO_INSTALL=!CLAUDE_CODE_IDE_SKIP_AUTO_INSTALL!&echo FORCE_CODE_TERMINAL=!FORCE_CODE_TERMINAL!&echo CLAUDECODE=!CLAUDECODE!&echo CODEX_INTERNAL_ORIGINATOR_OVERRIDE=!CODEX_INTERNAL_ORIGINATOR_OVERRIDE!)>\"{}\"\r\n",
        captured_env.display()
    ));

    if !steps.is_empty() {
        let ps_path = dir.join(format!("{name}.ps1"));
        let mut ps = String::new();
        ps.push_str("$ErrorActionPreference = 'Stop'\r\n");
        ps.push_str("$utf8 = New-Object System.Text.UTF8Encoding($false)\r\n");
        ps.push_str(
            "$stdin = New-Object System.IO.StreamReader([Console]::OpenStandardInput(), $utf8)\r\n",
        );
        ps.push_str("$stdout = [Console]::OpenStandardOutput()\r\n");
        ps.push_str(&format!("$stdinLog = {}\r\n", ps_quote(&captured_stdin)));

        for (step_idx, lines) in steps.iter().enumerate() {
            ps.push_str("$line = $stdin.ReadLine()\r\n");
            ps.push_str("if ($null -eq $line) { exit 0 }\r\n");
            ps.push_str("[System.IO.File]::AppendAllText($stdinLog, $line + \"`n\", $utf8)\r\n");
            for (line_idx, payload) in lines.iter().enumerate() {
                let file = dir.join(format!("{name}.s{step_idx}.l{line_idx}.txt"));
                fs::write(&file, format!("{payload}\n")).unwrap();
                ps.push_str(&format!(
                    "$bytes = [System.IO.File]::ReadAllBytes({})\r\n",
                    ps_quote(&file)
                ));
                ps.push_str("$stdout.Write($bytes, 0, $bytes.Length)\r\n");
                ps.push_str("$stdout.Flush()\r\n");
            }
        }
        fs::write(&ps_path, ps).unwrap();
        script.push_str(&format!(
            "powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File \"{}\"\r\n",
            ps_path.display()
        ));
    }

    if !extra_tail.is_empty() {
        script.push_str(extra_tail);
        script.push_str("\r\n");
    }

    fs::write(&program, script).unwrap();
    FakeCliScript {
        program,
        captured_stdin,
        captured_argv,
        captured_env,
    }
}

// =========================================================================
// Unit tests: cli_session
// =========================================================================

#[test]
fn cli_session_skips_stray_lines_and_returns_matching_json() {
    let (tx, rx) = std::sync::mpsc::channel();
    tx.send(claudemonitor_sources::cli_session::StdoutEvent::Line(
        "WARNING: non-json banner".into(),
    ))
    .unwrap();
    tx.send(claudemonitor_sources::cli_session::StdoutEvent::Line(
        "   ".into(),
    ))
    .unwrap();
    tx.send(claudemonitor_sources::cli_session::StdoutEvent::Line(
        r#"{"method":"account/updated"}"#.into(),
    ))
    .unwrap();
    tx.send(claudemonitor_sources::cli_session::StdoutEvent::Line(
        r#"{"id":4,"result":{"ok":true}}"#.into(),
    ))
    .unwrap();

    let matched =
        read_matching_json_from_channel(&rx, Instant::now() + Duration::from_secs(2), |v| {
            v.get("id").and_then(Value::as_u64) == Some(4)
        })
        .expect("matching response");

    assert_eq!(matched["result"]["ok"], true);
}

#[test]
fn cli_session_rejects_excessive_consecutive_stray_lines() {
    let (tx, rx) = std::sync::mpsc::channel();
    for i in 0..=MAX_CONSECUTIVE_STRAY_LINES {
        tx.send(claudemonitor_sources::cli_session::StdoutEvent::Line(
            format!("garbage line {i}"),
        ))
        .unwrap();
    }

    let err =
        read_matching_json_from_channel(&rx, Instant::now() + Duration::from_secs(2), |_| true)
            .unwrap_err();
    assert!(matches!(err, SessionError::TooManyStrayLines));
}

#[test]
fn cli_session_reports_timeout_and_eof() {
    let (_tx, rx_timeout) = std::sync::mpsc::channel();
    let err = read_matching_json_from_channel(
        &rx_timeout,
        Instant::now() + Duration::from_millis(50),
        |_| true,
    )
    .unwrap_err();
    assert!(matches!(err, SessionError::Timeout));

    let (tx_eof, rx_eof) = std::sync::mpsc::channel();
    tx_eof
        .send(claudemonitor_sources::cli_session::StdoutEvent::Eof)
        .unwrap();
    let err_eof =
        read_matching_json_from_channel(&rx_eof, Instant::now() + Duration::from_secs(2), |_| true)
            .unwrap_err();
    assert!(matches!(err_eof, SessionError::ProcessExited { .. }));
}

#[test]
fn cli_session_spawn_and_roundtrip_and_tree_cleanup_on_timeout() {
    let tmp = tempdir().unwrap();
    let fake = write_fake_cli(
        tmp.path(),
        "echo-session",
        &[&[r#"{"type":"pong","value":42}"#]],
        "",
    );

    let mut session = JsonLineSession::spawn(
        &fake.program.to_string_lossy(),
        &[],
        &[EnvChange::Set("CM_TEST_FLAG".into(), "1".into())],
    )
    .expect("spawn fake cli");
    session
        .send_json(&json!({"type": "ping"}))
        .expect("send ping");
    let reply = session
        .recv_json_until(Instant::now() + Duration::from_secs(5), |v| {
            v.get("type").and_then(Value::as_str) == Some("pong")
        })
        .expect("receive pong");
    assert_eq!(reply["value"], 42);
    session.close();

    // Hanging grandchild must be killed cleanly when session closes after timeout.
    let hanging = write_fake_cli(
        tmp.path(),
        "hang-session",
        &[],
        "cmd.exe /c for /L %%i in (1,0,2) do @rem",
    );
    let started = Instant::now();
    let mut hang_session =
        JsonLineSession::spawn(&hanging.program.to_string_lossy(), &[], &[]).unwrap();
    let err = hang_session
        .recv_json_until(Instant::now() + Duration::from_millis(250), |_| true)
        .unwrap_err();
    assert!(matches!(err, SessionError::Timeout));
    hang_session.close();
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "hanging grandchild was not terminated cleanly"
    );
}

// =========================================================================
// Unit tests: Claude control protocol helpers
// =========================================================================

#[test]
fn claude_probe_args_toggle_strict_mcp_based_on_managed_config() {
    let without_managed = claude_probe_args(false);
    assert!(without_managed.contains(&"-p".to_string()));
    assert!(without_managed.contains(&"stream-json".to_string()));
    assert!(without_managed.contains(&"--no-session-persistence".to_string()));
    assert!(without_managed.contains(&"--tools=".to_string()));
    assert!(without_managed.contains(&"--setting-sources=".to_string()));
    assert!(without_managed.contains(&"--strict-mcp-config".to_string()));
    assert!(
        !without_managed.contains(&"--bare".to_string()),
        "must never pass --bare because it disables OAuth"
    );

    let with_managed = claude_probe_args(true);
    assert!(!with_managed.contains(&"--strict-mcp-config".to_string()));
}

#[test]
fn has_managed_mcp_config_checks_path_existence() {
    let tmp = tempdir().unwrap();
    let missing = tmp.path().join("managed-mcp.json");
    let present = tmp.path().join("programdata-managed-mcp.json");
    assert!(!has_managed_mcp_config(&missing));
    assert!(!has_any_managed_mcp_config(&[
        missing.clone(),
        present.clone()
    ]));
    fs::write(&present, "{}").unwrap();
    assert!(has_managed_mcp_config(&present));
    assert!(has_any_managed_mcp_config(&[missing, present]));

    let defaults = default_managed_mcp_paths();
    assert!(
        defaults.iter().any(|p| p
            .to_string_lossy()
            .eq_ignore_ascii_case(r"C:\Program Files\ClaudeCode\managed-mcp.json")),
        "defaults={defaults:?}"
    );
    assert!(
        defaults.iter().any(|p| p
            .to_string_lossy()
            .eq_ignore_ascii_case(r"C:\ProgramData\ClaudeCode\managed-mcp.json")),
        "defaults={defaults:?}"
    );
}

#[test]
fn claude_probe_env_sets_lean_flags_and_strips_host_session_vars() {
    let changes = claude_probe_env_changes();
    assert!(changes.contains(&EnvChange::Set(
        "ENABLE_CLAUDEAI_MCP_SERVERS".into(),
        "false".into()
    )));
    assert!(changes.contains(&EnvChange::Set(
        "CLAUDE_CODE_AUTO_CONNECT_IDE".into(),
        "0".into()
    )));
    assert!(changes.contains(&EnvChange::Set(
        "CLAUDE_CODE_IDE_SKIP_AUTO_INSTALL".into(),
        "1".into()
    )));
    assert!(changes.contains(&EnvChange::Remove("FORCE_CODE_TERMINAL".into())));
    assert!(changes.contains(&EnvChange::Remove("CLAUDECODE".into())));
    assert!(changes.contains(&EnvChange::Remove("ELECTRON_RUN_AS_NODE".into())));
}

#[test]
fn claude_control_request_builders_and_response_extractors() {
    let init = initialize_request_json("cm-init");
    assert_eq!(init["type"], "control_request");
    assert_eq!(init["request_id"], "cm-init");
    assert_eq!(init["request"]["subtype"], "initialize");

    let usage = get_usage_request_json("cm-usage");
    assert_eq!(usage["type"], "control_request");
    assert_eq!(usage["request_id"], "cm-usage");
    assert_eq!(usage["request"]["subtype"], "get_usage");
    assert_eq!(usage["request"]["skip_behaviors"], true);

    let ok_msg = json!({
        "type": "control_response",
        "response": {
            "subtype": "success",
            "request_id": "cm-usage",
            "response": {"rate_limits_available": true}
        }
    });
    assert!(is_control_response_for(&ok_msg, "cm-usage"));
    assert!(!is_control_response_for(&ok_msg, "cm-init"));
    assert_eq!(
        extract_control_response(&ok_msg).unwrap()["rate_limits_available"],
        true
    );

    let err_msg = json!({
        "type": "control_response",
        "response": {
            "subtype": "error",
            "request_id": "cm-usage",
            "error": "HTTP 429 rate limited"
        }
    });
    assert_eq!(
        extract_control_response(&err_msg).unwrap_err(),
        "HTTP 429 rate limited"
    );
}

#[test]
fn claude_auth_status_matches_t3code_rules() {
    assert!(!is_claude_unauthenticated(None));
    assert!(!is_claude_unauthenticated(Some(&json!({
        "email": "user@example.com",
        "subscriptionType": "Claude Pro",
        "apiProvider": "firstParty"
    }))));
    assert!(is_claude_unauthenticated(Some(&json!({
        "tokenSource": "none",
        "apiKeySource": "none",
        "apiProvider": "firstParty"
    }))));
    assert!(!is_claude_unauthenticated(Some(&json!({
        "tokenSource": "none",
        "apiKeySource": "env",
        "apiProvider": "firstParty"
    }))));
    assert!(!is_claude_unauthenticated(Some(&json!({
        "tokenSource": "none",
        "apiProvider": "bedrock"
    }))));
}

#[test]
fn claude_parse_get_usage_response_handles_precise_fallback_and_errors() {
    let live_shape = json!({
        "rate_limits_available": true,
        "rate_limits": {
            "five_hour": {
                "utilization": 8,
                "utilization_precise": 7.8,
                "resets_at": "2026-12-28T15:20:00+00:00"
            },
            "seven_day": {
                "utilization": 36,
                "utilization_precise": 35.6,
                "resets_at": "2026-12-31T22:00:00+00:00"
            }
        }
    });
    let (fh, sd) = parse_get_usage_response(&live_shape).unwrap();
    assert_eq!(fh.unwrap().utilization_pct, 7.8);
    assert_eq!(sd.unwrap().utilization_pct, 35.6);

    // Without utilization_precise, uses utilization.
    let basic = json!({
        "rate_limits_available": true,
        "rate_limits": {
            "five_hour": {"utilization": 54, "resets_at": "2026-12-28T14:39:00Z"},
            "seven_day": null
        }
    });
    let (fh2, sd2) = parse_get_usage_response(&basic).unwrap();
    assert_eq!(fh2.unwrap().utilization_pct, 54.0);
    assert!(sd2.is_none());

    // Fallback to `limits` array when top-level five_hour/seven_day are omitted.
    let limits_only = json!({
        "rate_limits_available": true,
        "rate_limits": {
            "limits": [
                {"kind": "session", "percent": 12, "percent_precise": 11.4, "resets_at": "2026-12-28T15:00:00Z"},
                {"kind": "weekly_all", "percent": 40, "resets_at": "2026-12-31T22:00:00Z"}
            ]
        }
    });
    let (fh3, sd3) = parse_get_usage_response(&limits_only).unwrap();
    assert_eq!(fh3.unwrap().utilization_pct, 11.4);
    assert_eq!(sd3.unwrap().utilization_pct, 40.0);

    // Unavailable or null rate_limits -> NoData.
    assert_eq!(
        parse_get_usage_response(&json!({"rate_limits_available": false, "rate_limits": null})),
        Err(FetchError::NoData)
    );
    assert_eq!(
        parse_get_usage_response(&json!({"rate_limits_available": true, "rate_limits": null})),
        Err(FetchError::NoData)
    );
    assert_eq!(
        parse_claude_usage_windows(&json!({"five_hour": {"utilization": "lots"}})),
        Err(FetchError::BadResponse)
    );
}

#[test]
fn claude_error_classifier_maps_common_cli_failures() {
    assert_eq!(
        classify_claude_error("HTTP 401 unauthorized"),
        FetchError::TokenExpired
    );
    assert_eq!(
        classify_claude_error("OAuth token expired"),
        FetchError::TokenExpired
    );
    assert_eq!(
        classify_claude_error("Failed to fetch rate limits: 401 Unauthorized"),
        FetchError::TokenExpired
    );
    assert_eq!(
        classify_claude_error("rate limits request timed out"),
        FetchError::Timeout
    );
    assert_eq!(
        classify_claude_error("failed to read rate limits: network unreachable"),
        FetchError::Offline
    );
    assert_eq!(
        classify_claude_error("not logged in — run claude auth login"),
        FetchError::NoCredentials
    );
    assert_eq!(
        classify_claude_error("HTTP 429 too many requests"),
        FetchError::RateLimited
    );
    assert_eq!(
        classify_claude_error("rate limit exceeded"),
        FetchError::RateLimited
    );
    assert_eq!(
        classify_claude_error("rate_limit_exceeded"),
        FetchError::RateLimited
    );
    assert_eq!(
        classify_claude_error("request was rate-limited"),
        FetchError::RateLimited
    );
    assert_eq!(
        classify_claude_error("request timed out"),
        FetchError::Timeout
    );
    assert_eq!(
        classify_claude_error("ECONNREFUSED network error"),
        FetchError::Offline
    );
    assert_eq!(
        classify_claude_error("synthetic failure"),
        FetchError::Unknown
    );
}

// =========================================================================
// Unit tests: Codex app-server JSON-RPC helpers
// =========================================================================

#[test]
fn codex_app_server_request_builders_and_routing_checks() {
    let args = codex_app_server_args();
    assert_eq!(args, vec!["app-server", "-c", "thread_unload_delay_secs=0"]);

    let init = codex_initialize_request_json(1);
    assert_eq!(init["id"], 1);
    assert_eq!(init["method"], "initialize");
    assert_eq!(init["params"]["capabilities"]["experimentalApi"], true);

    let notif = initialized_notification_json();
    assert_eq!(notif["method"], "initialized");
    assert!(notif.get("id").is_none());

    let acc = account_read_request_json(2);
    assert_eq!(acc["method"], "account/read");

    let cfg = config_read_request_json(3);
    assert_eq!(cfg["method"], "config/read");
    assert_eq!(cfg["params"]["includeLayers"], false);

    let rl = rate_limits_read_request_json(4);
    assert_eq!(rl["method"], "account/rateLimits/read");
    assert!(rl["params"].is_null());

    assert!(is_jsonrpc_response_for(&json!({"id": 4, "result": {}}), 4));
    assert!(!is_jsonrpc_response_for(&json!({"id": 3, "result": {}}), 4));
    assert!(!is_jsonrpc_response_for(
        &json!({"method": "skills/changed"}),
        4
    ));

    assert!(extract_jsonrpc_result(&json!({"id": 4, "result": {"ok": 1}})).is_ok());
    let (code, msg) =
        extract_jsonrpc_result(&json!({"id": 4, "error": {"code": -32000, "message": "HTTP 429"}}))
            .unwrap_err();
    assert_eq!(code, Some(-32000));
    assert_eq!(msg, "HTTP 429");

    // Native OpenAI routing checks matching T3 Code.
    assert!(routes_to_native_openai(&json!({})));
    assert!(routes_to_native_openai(
        &json!({"model_provider": "openai", "openai_base_url": null})
    ));
    assert!(routes_to_native_openai(
        &json!({"model_provider": "openai", "openai_base_url": "https://api.openai.com/v1"})
    ));
    assert!(routes_to_native_openai(
        &json!({"model_provider": "openai", "openai_base_url": "HTTPS://api.openai.com/v1"})
    ));
    assert!(routes_to_native_openai(
        &json!({"model_provider": "openai", "openai_base_url": "https://chatgpt.com/backend-api"})
    ));
    assert!(!routes_to_native_openai(
        &json!({"model_provider": "openai", "openai_base_url": "https://proxy.example.com/v1"})
    ));
    assert!(!routes_to_native_openai(&json!({
        "model_provider": "openai",
        "openai_base_url": null,
        "model_providers": {"openai": {"base_url": "https://proxy.example.com/v1"}}
    })));
    assert!(routes_to_native_openai(&json!({
        "model_provider": "openai",
        "model_providers": {"openai": {"base_url": "HTTPS://api.openai.com/v1"}}
    })));
    assert!(!routes_to_native_openai(
        &json!({"model_provider": "custom", "model_providers": {"custom": {"base_url": "http://localhost:8080"}}})
    ));
    assert!(!routes_to_native_openai(
        &json!({"model_provider": "missing"})
    ));

    let env = codex_probe_env_changes();
    assert!(
        env.is_empty()
            || env.iter().any(|e| matches!(
                e,
                EnvChange::Set(k, _) if k == "CODEX_INTERNAL_ORIGINATOR_OVERRIDE"
            ))
    );
}

#[test]
fn codex_account_check_and_rate_limits_parser_match_t3code() {
    assert_eq!(
        check_codex_account(&json!({"account": null, "requiresOpenaiAuth": true})),
        Err(FetchError::NoCredentials)
    );
    assert_eq!(
        check_codex_account(&json!({"account": {"type": "apiKey"}, "requiresOpenaiAuth": true})),
        Err(FetchError::NoData)
    );
    assert_eq!(
        check_codex_account(
            &json!({"account": {"type": "chatgpt", "planType": "plus"}, "requiresOpenaiAuth": true})
        ),
        Ok(CodexAccountKind::ChatGpt)
    );

    // Prefers rateLimitsByLimitId.codex over top-level rateLimits.
    let response = json!({
        "rateLimits": {
            "limitId": "codex_other_model",
            "primary": {"usedPercent": 99, "windowDurationMins": 300, "resetsAt": 1798478142}
        },
        "rateLimitsByLimitId": {
            "codex": {
                "limitId": "codex",
                "planType": "plus",
                "primary": {"usedPercent": 6, "windowDurationMins": 300, "resetsAt": 1798478142},
                "secondary": {"usedPercent": 7, "windowDurationMins": 10080, "resetsAt": 1799028030}
            }
        }
    });
    let (fh, sd) = parse_app_server_rate_limits(&response).unwrap();
    assert_eq!(fh.as_ref().unwrap().utilization_pct, 6.0);
    assert_eq!(
        fh.as_ref().unwrap().resets_at.unwrap().0.timestamp(),
        1798478142
    );
    assert_eq!(sd.as_ref().unwrap().utilization_pct, 7.0);
    assert_eq!(
        sd.as_ref().unwrap().resets_at.unwrap().0.timestamp(),
        1799028030
    );

    // Non-codex limitId without rateLimitsByLimitId.codex is ignored -> NoData.
    let model_scoped_only = json!({
        "rateLimits": {
            "limitId": "gpt-5-codex-spark",
            "primary": {"usedPercent": 50, "windowDurationMins": 300, "resetsAt": 1798478142}
        }
    });
    assert_eq!(
        parse_app_server_rate_limits(&model_scoped_only),
        Err(FetchError::NoData)
    );

    // Monthly/weekly single primary window without secondary maps to seven_day.
    let weekly_only = json!({
        "rateLimits": {
            "limitId": "codex",
            "planType": "free",
            "primary": {"usedPercent": 45, "windowDurationMins": 10080, "resetsAt": 1799028030},
            "secondary": null
        }
    });
    let (fh_w, sd_w) = parse_app_server_rate_limits(&weekly_only).unwrap();
    assert!(fh_w.is_none());
    assert_eq!(sd_w.unwrap().utilization_pct, 45.0);

    // Malformed usedPercent -> BadResponse.
    assert_eq!(
        parse_app_server_rate_limits(&json!({
            "rateLimits": {"primary": {"usedPercent": "not-a-number"}}
        })),
        Err(FetchError::BadResponse)
    );

    assert_eq!(
        classify_codex_rpc_error(Some(-32000), "HTTP 401 unauthorized"),
        FetchError::TokenExpired
    );
    assert_eq!(
        classify_codex_rpc_error(
            Some(-32000),
            "Failed to fetch rate limits: 401 Unauthorized"
        ),
        FetchError::TokenExpired
    );
    assert_eq!(
        classify_codex_rpc_error(Some(-32000), "rate limits request timed out"),
        FetchError::Timeout
    );
    assert_eq!(
        classify_codex_rpc_error(Some(-32000), "failed to read rate limits: connection reset"),
        FetchError::Offline
    );
    assert_eq!(
        classify_codex_rpc_error(Some(-32000), "HTTP 429 too many requests"),
        FetchError::RateLimited
    );
    assert_eq!(
        classify_codex_rpc_error(Some(-32000), "rate limit exceeded"),
        FetchError::RateLimited
    );
    assert_eq!(
        classify_codex_rpc_error(Some(-32000), "Please run codex login"),
        FetchError::NoCredentials
    );
    assert_eq!(
        classify_codex_rpc_error(Some(-32000), "connection reset by peer"),
        FetchError::Offline
    );
}

// =========================================================================
// Subprocess contract tests: ClaudeCliSource
// =========================================================================

#[test]
fn claude_cli_source_fetches_usage_via_control_protocol() {
    let tmp = tempdir().unwrap();
    let fake = write_fake_cli(
        tmp.path(),
        "fake-claude",
        &[
            &[
                r#"{"type":"system","subtype":"status"}"#,
                r#"{"type":"control_response","response":{"subtype":"success","request_id":"cm-init","response":{"account":{"email":"a@b.com","subscriptionType":"Claude Pro","apiProvider":"firstParty"}}}}"#,
            ],
            &[
                r#"{"type":"control_response","response":{"subtype":"success","request_id":"cm-usage","response":{"rate_limits_available":true,"rate_limits":{"five_hour":{"utilization":12,"utilization_precise":12.4,"resets_at":"2026-12-28T15:00:00Z"},"seven_day":{"utilization":44,"utilization_precise":44.2,"resets_at":"2026-12-31T22:00:00Z"}}}}}"#,
            ],
        ],
        "",
    );

    let source = ClaudeCliSource::new(Arc::new(CliRunner::new()))
        .with_program(fake.program.to_string_lossy().into_owned())
        .with_managed_mcp_path(tmp.path().join("no-managed-mcp.json"))
        .with_clock(Arc::new(FixedClock(fixed_time())));

    let reading = source.fetch();
    assert_eq!(reading.provider, ProviderId::Claude);
    assert_eq!(reading.observed_at, ObservedAt(fixed_time()));
    assert_eq!(reading.error, None);
    assert_eq!(reading.five_hour.as_ref().unwrap().utilization_pct, 12.4);
    assert_eq!(reading.seven_day.as_ref().unwrap().utilization_pct, 44.2);

    let argv = fs::read_to_string(&fake.captured_argv).unwrap();
    assert!(argv.contains("--input-format stream-json"), "argv={argv}");
    assert!(argv.contains("--output-format stream-json"), "argv={argv}");
    assert!(argv.contains("--strict-mcp-config"), "argv={argv}");
    assert!(!argv.contains("--bare"), "argv={argv}");

    let env = fs::read_to_string(&fake.captured_env).unwrap();
    assert!(
        env.contains("ENABLE_CLAUDEAI_MCP_SERVERS=false"),
        "env={env}"
    );
    assert!(env.contains("CLAUDE_CODE_AUTO_CONNECT_IDE=0"), "env={env}");

    let stdin_lines: Vec<Value> = fs::read_to_string(&fake.captured_stdin)
        .unwrap()
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(stdin_lines.len(), 2);
    assert_eq!(stdin_lines[0]["request"]["subtype"], "initialize");
    assert_eq!(stdin_lines[1]["request"]["subtype"], "get_usage");
    assert_eq!(stdin_lines[1]["request"]["skip_behaviors"], true);
}

#[test]
fn claude_cli_source_maps_unauthenticated_rate_limit_timeout_and_missing_binary() {
    let tmp = tempdir().unwrap();

    // Unauthenticated during initialize -> skips get_usage and returns NoCredentials.
    let unauth = write_fake_cli(
        tmp.path(),
        "claude-unauth",
        &[&[
            r#"{"type":"control_response","response":{"subtype":"success","request_id":"cm-init","response":{"account":{"tokenSource":"none","apiKeySource":"none","apiProvider":"firstParty"}}}}"#,
        ]],
        "",
    );
    let r_unauth = ClaudeCliSource::new(Arc::new(CliRunner::new()))
        .with_program(unauth.program.to_string_lossy().into_owned())
        .with_clock(Arc::new(FixedClock(fixed_time())))
        .fetch();
    assert_eq!(r_unauth.error, Some(FetchError::NoCredentials));

    // get_usage control error 429 -> RateLimited.
    let rate_limited = write_fake_cli(
        tmp.path(),
        "claude-429",
        &[
            &[
                r#"{"type":"control_response","response":{"subtype":"success","request_id":"cm-init","response":{"account":{"email":"a@b.com"}}}}"#,
            ],
            &[
                r#"{"type":"control_response","response":{"subtype":"error","request_id":"cm-usage","error":"HTTP 429 Too Many Requests"}}"#,
            ],
        ],
        "",
    );
    let r_429 = ClaudeCliSource::new(Arc::new(CliRunner::new()))
        .with_program(rate_limited.program.to_string_lossy().into_owned())
        .with_clock(Arc::new(FixedClock(fixed_time())))
        .fetch();
    assert_eq!(r_429.error, Some(FetchError::RateLimited));

    // Timeout -> Timeout.
    let slow = write_fake_cli(tmp.path(), "claude-slow", &[], "ping -n 10 127.0.0.1 >nul");
    let r_timeout = ClaudeCliSource::new(Arc::new(CliRunner::new()))
        .with_program(slow.program.to_string_lossy().into_owned())
        .with_timeout(Duration::from_millis(300))
        .with_clock(Arc::new(FixedClock(fixed_time())))
        .fetch();
    assert_eq!(r_timeout.error, Some(FetchError::Timeout));

    // Missing executable -> Unknown (never panics).
    let r_missing = ClaudeCliSource::new(Arc::new(CliRunner::new()))
        .with_program("nonexistent-claude-cli-xyz")
        .with_clock(Arc::new(FixedClock(fixed_time())))
        .fetch();
    assert_eq!(r_missing.error, Some(FetchError::Unknown));
}

// =========================================================================
// Subprocess contract tests: CodexCliSource
// =========================================================================

#[test]
fn codex_cli_source_fetches_usage_via_app_server_jsonrpc() {
    let tmp = tempdir().unwrap();
    let fake = write_fake_cli(
        tmp.path(),
        "fake-codex",
        &[
            &[
                "WARNING: benign banner line",
                r#"{"id":1,"result":{"userAgent":"codex-cli/0.180.0","codexHome":"C:\\codex"}}"#,
            ],
            // Notification `initialized` has no response, so step 1 consumes `initialized`
            // and emits an unsolicited notification.
            &[r#"{"method":"account/updated","params":{}}"#],
            &[
                r#"{"id":2,"result":{"account":{"type":"chatgpt","email":"a@b.com","planType":"plus"},"requiresOpenaiAuth":true}}"#,
            ],
            &[r#"{"id":3,"result":{"config":{"model_provider":"openai","openai_base_url":null}}}"#],
            &[
                r#"{"method":"skills/changed"}"#,
                r#"{"id":4,"result":{"rateLimits":{"limitId":"codex","planType":"plus","primary":{"usedPercent":15,"windowDurationMins":300,"resetsAt":1798478142},"secondary":{"usedPercent":28,"windowDurationMins":10080,"resetsAt":1799028030}},"rateLimitsByLimitId":{"codex":{"limitId":"codex","planType":"plus","primary":{"usedPercent":15,"windowDurationMins":300,"resetsAt":1798478142},"secondary":{"usedPercent":28,"windowDurationMins":10080,"resetsAt":1799028030}}}}}"#,
            ],
        ],
        "",
    );

    let source =
        CodexCliSource::from_codex_home(tmp.path().to_path_buf(), Arc::new(CliRunner::new()))
            .with_program(fake.program.to_string_lossy().into_owned())
            .with_clock(Arc::new(FixedClock(fixed_time())));

    let reading = source.fetch();
    assert_eq!(reading.provider, ProviderId::Codex);
    assert_eq!(reading.observed_at, ObservedAt(fixed_time()));
    assert_eq!(reading.error, None);
    assert_eq!(reading.five_hour.as_ref().unwrap().utilization_pct, 15.0);
    assert_eq!(reading.seven_day.as_ref().unwrap().utilization_pct, 28.0);

    let argv = fs::read_to_string(&fake.captured_argv).unwrap();
    assert!(argv.contains("app-server"), "argv={argv}");
    assert!(argv.contains("thread_unload_delay_secs=0"), "argv={argv}");

    let stdin_lines: Vec<Value> = fs::read_to_string(&fake.captured_stdin)
        .unwrap()
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(stdin_lines.len(), 5);
    assert_eq!(stdin_lines[0]["method"], "initialize");
    assert_eq!(stdin_lines[1]["method"], "initialized");
    assert_eq!(stdin_lines[2]["method"], "account/read");
    assert_eq!(stdin_lines[3]["method"], "config/read");
    assert_eq!(stdin_lines[4]["method"], "account/rateLimits/read");
}

#[test]
fn codex_cli_source_maps_unauthenticated_custom_endpoint_and_rpc_errors() {
    let tmp = tempdir().unwrap();

    // Unauthenticated -> NoCredentials.
    let unauth = write_fake_cli(
        tmp.path(),
        "codex-unauth",
        &[
            &[r#"{"id":1,"result":{"userAgent":"codex-cli/0.180.0"}}"#],
            &[],
            &[r#"{"id":2,"result":{"account":null,"requiresOpenaiAuth":true}}"#],
        ],
        "",
    );
    let r_unauth =
        CodexCliSource::from_codex_home(tmp.path().to_path_buf(), Arc::new(CliRunner::new()))
            .with_program(unauth.program.to_string_lossy().into_owned())
            .with_clock(Arc::new(FixedClock(fixed_time())))
            .fetch();
    assert_eq!(r_unauth.error, Some(FetchError::NoCredentials));

    // Non-native proxy endpoint -> NoData (unsupported).
    let custom_route = write_fake_cli(
        tmp.path(),
        "codex-proxy",
        &[
            &[r#"{"id":1,"result":{"userAgent":"codex-cli/0.180.0"}}"#],
            &[],
            &[r#"{"id":2,"result":{"account":{"type":"chatgpt"},"requiresOpenaiAuth":true}}"#],
            &[
                r#"{"id":3,"result":{"config":{"model_provider":"openai","openai_base_url":"https://my-proxy.internal/v1"}}}"#,
            ],
        ],
        "",
    );
    let r_proxy =
        CodexCliSource::from_codex_home(tmp.path().to_path_buf(), Arc::new(CliRunner::new()))
            .with_program(custom_route.program.to_string_lossy().into_owned())
            .with_clock(Arc::new(FixedClock(fixed_time())))
            .fetch();
    assert_eq!(r_proxy.error, Some(FetchError::NoData));

    // JSON-RPC token expired error on account/rateLimits/read -> TokenExpired.
    let expired = write_fake_cli(
        tmp.path(),
        "codex-expired",
        &[
            &[r#"{"id":1,"result":{"userAgent":"codex-cli/0.180.0"}}"#],
            &[],
            &[r#"{"id":2,"result":{"account":{"type":"chatgpt"},"requiresOpenaiAuth":true}}"#],
            &[r#"{"id":3,"result":{"config":{"model_provider":"openai"}}}"#],
            &[r#"{"id":4,"error":{"code":-32000,"message":"HTTP 401 token expired"}}"#],
        ],
        "",
    );
    let r_expired =
        CodexCliSource::from_codex_home(tmp.path().to_path_buf(), Arc::new(CliRunner::new()))
            .with_program(expired.program.to_string_lossy().into_owned())
            .with_clock(Arc::new(FixedClock(fixed_time())))
            .fetch();
    assert_eq!(r_expired.error, Some(FetchError::TokenExpired));
}

#[test]
fn codex_cli_source_serializes_with_shared_cli_runner_lock() {
    let tmp = tempdir().unwrap();
    let fake = write_fake_cli(
        tmp.path(),
        "codex-lock",
        &[
            &[r#"{"id":1,"result":{"userAgent":"codex-cli/0.180.0"}}"#],
            &[],
            &[r#"{"id":2,"result":{"account":{"type":"chatgpt"},"requiresOpenaiAuth":true}}"#],
            &[r#"{"id":3,"result":{"config":{}}}"#],
            &[
                r#"{"id":4,"result":{"rateLimits":{"limitId":"codex","primary":{"usedPercent":10,"windowDurationMins":300,"resetsAt":1798478142}}}}"#,
            ],
        ],
        "",
    );

    let runner = Arc::new(CliRunner::new());
    let source = Arc::new(
        CodexCliSource::from_codex_home(tmp.path().to_path_buf(), Arc::clone(&runner))
            .with_program(fake.program.to_string_lossy().into_owned())
            .with_clock(Arc::new(FixedClock(fixed_time()))),
    );

    let lock = runner.lock_for(ProviderId::Codex);
    let guard = lock.lock().unwrap();
    let finished = Arc::new(AtomicBool::new(false));
    let finished_clone = Arc::clone(&finished);
    let source_clone = Arc::clone(&source);

    let handle = thread::spawn(move || {
        let reading = source_clone.fetch();
        finished_clone.store(true, Ordering::SeqCst);
        reading
    });

    thread::sleep(Duration::from_millis(150));
    assert!(
        !finished.load(Ordering::SeqCst),
        "fetch must wait while CliRunner holds Codex's exclusive lock"
    );
    drop(guard);

    let reading = handle.join().unwrap();
    assert_eq!(reading.error, None);
    assert_eq!(reading.five_hour.unwrap().utilization_pct, 10.0);
}

#[test]
fn provider_registry_with_cli_runner_registers_both_cli_sources() {
    let runner = Arc::new(CliRunner::new());
    let registry = ProviderRegistry::with_cli_runner(runner);
    assert_eq!(
        registry.providers(),
        vec![ProviderId::Claude, ProviderId::Codex]
    );
    // Sanity check default_model on Codex still reads config.toml.
    let tmp = tempdir().unwrap();
    fs::write(tmp.path().join("config.toml"), "model = \"gpt-5.4\"\n").unwrap();
    let codex =
        CodexCliSource::from_codex_home(tmp.path().to_path_buf(), Arc::new(CliRunner::new()));
    assert_eq!(codex.default_model(), "gpt-5.4");
    assert!(claude::DEFAULT_CLAUDE_PROGRAM == "claude");
    assert!(codex::DEFAULT_CODEX_PROGRAM == "codex");
}

#[test]
fn claude_cli_source_omits_strict_mcp_config_when_managed_mcp_exists() {
    let tmp = tempdir().unwrap();
    let managed_mcp = tmp.path().join("managed-mcp.json");
    fs::write(&managed_mcp, "{}").unwrap();
    let fake = write_fake_cli(
        tmp.path(),
        "fake-claude-managed",
        &[
            &[
                r#"{"type":"control_response","response":{"subtype":"success","request_id":"cm-init","response":{"account":{"email":"a@b.com"}}}}"#,
            ],
            &[
                r#"{"type":"control_response","response":{"subtype":"success","request_id":"cm-usage","response":{"rate_limits_available":true,"rate_limits":{"five_hour":{"utilization":5,"resets_at":"2026-12-28T15:00:00Z"}}}}}"#,
            ],
        ],
        "",
    );

    let reading = ClaudeCliSource::new(Arc::new(CliRunner::new()))
        .with_program(fake.program.to_string_lossy().into_owned())
        .with_managed_mcp_path(managed_mcp)
        .with_clock(Arc::new(FixedClock(fixed_time())))
        .fetch();
    assert_eq!(reading.error, None);
    assert_eq!(reading.five_hour.unwrap().utilization_pct, 5.0);

    let argv = fs::read_to_string(&fake.captured_argv).unwrap();
    assert!(
        !argv.contains("--strict-mcp-config"),
        "expected --strict-mcp-config omitted when managed-mcp.json exists, argv={argv}"
    );
}

#[test]
fn cli_early_exit_captures_stderr_diagnostic_on_both_providers() {
    let tmp = tempdir().unwrap();

    // Child prints auth failure to stderr and exits immediately (before answering stdin).
    let claude_crash = write_fake_cli(
        tmp.path(),
        "claude-crash",
        &[],
        "echo HTTP 401 unauthorized token expired 1>&2\r\nexit /b 1",
    );
    let r_claude = ClaudeCliSource::new(Arc::new(CliRunner::new()))
        .with_program(claude_crash.program.to_string_lossy().into_owned())
        .with_managed_mcp_path(tmp.path().join("none.json"))
        .with_clock(Arc::new(FixedClock(fixed_time())))
        .fetch();
    assert_eq!(r_claude.error, Some(FetchError::TokenExpired));

    // Codex child prints login error to stderr and exits after initialize.
    let codex_crash = write_fake_cli(
        tmp.path(),
        "codex-crash",
        &[&[r#"{"id":1,"result":{"userAgent":"codex-cli/0.180.0"}}"#]],
        "echo Please run codex login 1>&2\r\nexit /b 1",
    );
    let r_codex =
        CodexCliSource::from_codex_home(tmp.path().to_path_buf(), Arc::new(CliRunner::new()))
            .with_program(codex_crash.program.to_string_lossy().into_owned())
            .with_clock(Arc::new(FixedClock(fixed_time())))
            .fetch();
    assert_eq!(r_codex.error, Some(FetchError::NoCredentials));

    // Writing to a child that already exited with stderr returns ProcessExited (not WriteFailed).
    let dead_child = write_fake_cli(
        tmp.path(),
        "dead-child",
        &[],
        "echo HTTP 401 unauthorized 1>&2\r\nexit /b 7",
    );
    let mut session =
        JsonLineSession::spawn(&dead_child.program.to_string_lossy(), &[], &[]).unwrap();
    thread::sleep(Duration::from_millis(250));
    let send_err = session.send_json(&json!({"type": "ping"})).unwrap_err();
    match send_err {
        SessionError::ProcessExited {
            exit_code,
            stderr_tail,
        } => {
            assert_eq!(exit_code, Some(7));
            assert!(
                stderr_tail.contains("401 unauthorized"),
                "stderr_tail={stderr_tail:?}"
            );
        }
        other => panic!("expected ProcessExited with stderr, got {other:?}"),
    }
    session.close();
}

#[test]
fn codex_cli_source_continues_when_config_read_rejects_or_times_out() {
    let tmp = tempdir().unwrap();

    // 1) config/read returns JSON-RPC error -> still succeeds via account/rateLimits/read.
    let rpc_err = write_fake_cli(
        tmp.path(),
        "codex-cfg-err",
        &[
            &[r#"{"id":1,"result":{"userAgent":"codex-cli/0.180.0"}}"#],
            &[],
            &[r#"{"id":2,"result":{"account":{"type":"chatgpt"},"requiresOpenaiAuth":true}}"#],
            &[r#"{"id":3,"error":{"code":-32601,"message":"method not found"}}"#],
            &[
                r#"{"id":4,"result":{"rateLimits":{"limitId":"codex","primary":{"usedPercent":22,"windowDurationMins":300,"resetsAt":1798478142}}}}"#,
            ],
        ],
        "",
    );
    let r_err =
        CodexCliSource::from_codex_home(tmp.path().to_path_buf(), Arc::new(CliRunner::new()))
            .with_program(rpc_err.program.to_string_lossy().into_owned())
            .with_clock(Arc::new(FixedClock(fixed_time())))
            .fetch();
    assert_eq!(r_err.error, None);
    assert_eq!(r_err.five_hour.unwrap().utilization_pct, 22.0);

    // 2) config/read times out before overall deadline -> still succeeds via account/rateLimits/read.
    let cfg_timeout = write_fake_cli(
        tmp.path(),
        "codex-cfg-timeout",
        &[
            &[r#"{"id":1,"result":{"userAgent":"codex-cli/0.180.0"}}"#],
            &[],
            &[r#"{"id":2,"result":{"account":{"type":"chatgpt"},"requiresOpenaiAuth":true}}"#],
            &[],
            &[
                r#"{"id":4,"result":{"rateLimits":{"limitId":"codex","primary":{"usedPercent":31,"windowDurationMins":300,"resetsAt":1798478142}}}}"#,
            ],
        ],
        "",
    );
    let r_timeout =
        CodexCliSource::from_codex_home(tmp.path().to_path_buf(), Arc::new(CliRunner::new()))
            .with_program(cfg_timeout.program.to_string_lossy().into_owned())
            .with_timeout(Duration::from_secs(10))
            .with_config_read_timeout(Duration::from_millis(250))
            .with_clock(Arc::new(FixedClock(fixed_time())))
            .fetch();
    assert_eq!(r_timeout.error, None);
    assert_eq!(r_timeout.five_hour.unwrap().utilization_pct, 31.0);
}
