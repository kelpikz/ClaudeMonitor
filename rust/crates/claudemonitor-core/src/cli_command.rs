//! Lean CLI nudge argument builders, PowerShell-safe quoting, and CLI reply parsers.

use serde_json::Value;

use crate::models::{CliReply, EffortLevel, ProviderId};

/// Minimal system prompt passed to the Claude and Codex CLIs during a nudge.
pub const NUDGE_INSTRUCTIONS: &str = "Reply briefly.";
/// Default reasoning effort requested when the user leaves effort blank.
pub const DEFAULT_NUDGE_EFFORT: &str = "low";

const CODEX_LEAN_PROMPT_OVERRIDES: [&str; 9] = [
    "project_doc_max_bytes=0",
    "include_permissions_instructions=false",
    "include_apps_instructions=false",
    "include_environment_context=false",
    "include_collaboration_mode_instructions=false",
    "skills.include_instructions=false",
    "agents.enabled=false",
    "web_search=disabled",
    "notify=[]",
];

const CODEX_UNNEEDED_FEATURES: [&str; 17] = [
    "plugins",
    "apps",
    "hooks",
    "shell_tool",
    "unified_exec",
    "view_image",
    "multi_agent",
    "goals",
    "image_generation",
    "browser_use",
    "browser_use_external",
    "computer_use",
    "sleep_tool",
    "tool_suggest",
    "skill_search",
    "code_mode_host",
    "workspace_dependencies",
];

/// Return the effective effort flag value, mapping blank/default to `"low"`.
fn effective_effort(effort: EffortLevel) -> &'static str {
    let raw = effort.as_str();
    if raw.is_empty() {
        DEFAULT_NUDGE_EFFORT
    } else {
        raw
    }
}

/// Return true if `name` is a bare TOML key safe to embed unquoted in `-c` overrides.
fn is_bare_toml_key(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Build the lean Claude Code argv for one authenticated nudge.
///
/// Never uses `--bare` (which disables OAuth). Uses `--setting-sources=` and `--tools=`
/// with attached empty values so PowerShell 5.1 never drops empty arguments.
pub fn claude_cli_arguments(model: &str, effort: EffortLevel) -> Vec<String> {
    let trimmed_model = model.trim();
    let mut args = vec![
        "-p".to_string(),
        "--output-format".to_string(),
        "json".to_string(),
        "--no-session-persistence".to_string(),
        "--tools=".to_string(),
        "--strict-mcp-config".to_string(),
        "--disable-slash-commands".to_string(),
        "--setting-sources=".to_string(),
        "--system-prompt".to_string(),
        NUDGE_INSTRUCTIONS.to_string(),
    ];
    if !trimmed_model.is_empty() {
        args.push("--model".to_string());
        args.push(trimmed_model.to_string());
    }
    args.push("--effort".to_string());
    args.push(effective_effort(effort).to_string());
    args.push("hi".to_string());
    args
}

/// Build the lean Codex CLI argv for one authenticated nudge.
///
/// Disables features with `-c features.<name>=false` (never `--disable`) and
/// disables each configured bare-key MCP server individually with no inner quotes.
pub fn codex_cli_arguments(
    model: &str,
    effort: EffortLevel,
    configured_mcp_servers: &[String],
) -> Vec<String> {
    let trimmed_model = model.trim();
    let mut args = vec![
        "exec".to_string(),
        "--json".to_string(),
        "--ephemeral".to_string(),
        "--skip-git-repo-check".to_string(),
        "--sandbox".to_string(),
        "read-only".to_string(),
    ];
    if !trimmed_model.is_empty() {
        args.push("-m".to_string());
        args.push(trimmed_model.to_string());
    }

    push_override(
        &mut args,
        format!("model_reasoning_effort={}", effective_effort(effort)),
    );
    push_override(&mut args, format!("instructions={NUDGE_INSTRUCTIONS}"));
    for setting in CODEX_LEAN_PROMPT_OVERRIDES {
        push_override(&mut args, setting.to_string());
    }
    for feature in CODEX_UNNEEDED_FEATURES {
        push_override(&mut args, format!("features.{feature}=false"));
    }
    for server in configured_mcp_servers {
        if is_bare_toml_key(server) {
            push_override(&mut args, format!("mcp_servers.{server}.enabled=false"));
        }
    }
    args.push("hi".to_string());
    args
}

/// Build the Antigravity CLI argv for one authenticated Gemini nudge.
///
/// `agy` has no lean mode: `--mode plan` stops file changes and `--no-server` stops the
/// background server. `--effort` is passed only when chosen, because some models reject it.
pub fn gemini_cli_arguments(model: &str, effort: EffortLevel) -> Vec<String> {
    let mut args = vec![
        "--output-format",
        "json",
        "--mode",
        "plan",
        "--disable-slash-commands",
        "--no-server",
    ];
    let trimmed_model = model.trim();
    if !trimmed_model.is_empty() {
        args.extend(["--model", trimmed_model]);
    }
    if effort != EffortLevel::Default {
        args.extend(["--effort", effort.as_str()]);
    }
    args.extend(["--print", "hi"]);
    args.into_iter().map(str::to_string).collect()
}

fn push_override(args: &mut Vec<String>, setting: String) {
    args.push("-c".to_string());
    args.push(setting);
}

/// Build the lean CLI argv for any supported provider.
pub fn cli_arguments(
    provider: ProviderId,
    model: &str,
    effort: EffortLevel,
    codex_mcp_servers: &[String],
) -> Vec<String> {
    match provider {
        ProviderId::Claude => claude_cli_arguments(model, effort),
        ProviderId::Codex => codex_cli_arguments(model, effort, codex_mcp_servers),
        ProviderId::Gemini => gemini_cli_arguments(model, effort),
    }
}

/// Format a provider's nudge command as a single copy-pasteable PowerShell 5.1-safe line.
pub fn format_command_line(
    provider: ProviderId,
    model: &str,
    effort: EffortLevel,
    codex_mcp_servers: &[String],
) -> String {
    let mut full = Vec::new();
    full.push(provider.cli_executable().to_string());
    full.extend(cli_arguments(provider, model, effort, codex_mcp_servers));
    quote_command_line(&full)
}

/// Quote an argument vector into a single Windows/PowerShell-safe command line
/// matching Python's `subprocess.list2cmdline`.
pub fn quote_command_line(args: &[String]) -> String {
    let mut result = String::new();
    for (idx, arg) in args.iter().enumerate() {
        if idx > 0 {
            result.push(' ');
        }
        let need_quote = arg.is_empty() || arg.contains(' ') || arg.contains('\t');
        if need_quote {
            result.push('"');
        }
        let mut backslashes = 0usize;
        for ch in arg.chars() {
            if ch == '\\' {
                backslashes += 1;
            } else if ch == '"' {
                for _ in 0..(backslashes * 2 + 1) {
                    result.push('\\');
                }
                result.push('"');
                backslashes = 0;
            } else {
                for _ in 0..backslashes {
                    result.push('\\');
                }
                backslashes = 0;
                result.push(ch);
            }
        }
        if backslashes > 0 {
            let count = if need_quote {
                backslashes * 2
            } else {
                backslashes
            };
            for _ in 0..count {
                result.push('\\');
            }
        }
        if need_quote {
            result.push('"');
        }
    }
    result
}

/// Parse the JSON result printed by `claude -p --output-format json`.
pub fn parse_claude_cli_reply(exit_code: i32, stdout: &str, stderr: &str) -> CliReply {
    let Some(obj) = parse_json_object(stdout) else {
        let detail = if exit_code != 0 {
            exit_detail("Claude", exit_code, stderr)
        } else {
            "The Claude CLI printed a reply that could not be read.".to_string()
        };
        return failed_reply(detail);
    };

    let is_error = obj
        .get("is_error")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if is_error || exit_code != 0 {
        let reason = obj
            .get("result")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| exit_detail("Claude", exit_code, stderr));
        return failed_reply(reason);
    }

    let reply_text = obj
        .get("result")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    let cost_usd = obj.get("total_cost_usd").and_then(json_f64);
    let (input_tokens, output_tokens) = claude_token_counts(obj.get("usage"));

    CliReply {
        succeeded: true,
        detail: String::new(),
        input_tokens,
        output_tokens,
        reply_text,
        cost_usd,
        duration_seconds: None,
    }
}

/// Parse the JSONL event stream printed by `codex exec --json`.
pub fn parse_codex_cli_reply(exit_code: i32, stdout: &str, stderr: &str) -> CliReply {
    let events: Vec<serde_json::Map<String, Value>> =
        stdout.lines().filter_map(parse_json_object).collect();

    if exit_code == 0
        && let Some(completed) = events
            .iter()
            .rev()
            .find(|ev| ev.get("type").and_then(Value::as_str) == Some("turn.completed"))
    {
        let usage = completed.get("usage").and_then(Value::as_object);
        let input_tokens = usage.and_then(|u| json_u64(u.get("input_tokens")));
        let output_tokens = usage.and_then(|u| json_u64(u.get("output_tokens")));
        return CliReply {
            succeeded: true,
            detail: String::new(),
            input_tokens,
            output_tokens,
            reply_text: codex_reply_text(&events),
            cost_usd: None,
            duration_seconds: None,
        };
    }

    failed_reply(codex_failure_detail(&events, exit_code, stderr))
}

/// Parse the JSON envelope printed by `agy --output-format json --print`.
pub fn parse_gemini_cli_reply(exit_code: i32, stdout: &str, stderr: &str) -> CliReply {
    let Some(envelope) = parse_json_object(stdout) else {
        return failed_reply(if exit_code != 0 {
            exit_detail("Gemini", exit_code, stderr)
        } else {
            "The Gemini CLI printed a reply that could not be read.".to_string()
        });
    };
    let text = |key: &str| {
        envelope
            .get(key)
            .and_then(Value::as_str)
            .map_or("", str::trim)
    };
    if exit_code != 0 || text("status") != "SUCCESS" {
        return failed_reply(match text("error") {
            "" => exit_detail("Gemini", exit_code, stderr),
            reason => reason.to_string(),
        });
    }

    let usage = envelope.get("usage").and_then(Value::as_object);
    CliReply {
        succeeded: true,
        detail: String::new(),
        input_tokens: usage.and_then(|u| json_u64(u.get("input_tokens"))),
        output_tokens: usage.and_then(|u| json_u64(u.get("output_tokens"))),
        reply_text: text("response").to_string(),
        cost_usd: None,
        duration_seconds: None,
    }
}

/// Parse the CLI reply for any supported provider.
pub fn parse_cli_reply(
    provider: ProviderId,
    exit_code: i32,
    stdout: &str,
    stderr: &str,
) -> CliReply {
    match provider {
        ProviderId::Claude => parse_claude_cli_reply(exit_code, stdout, stderr),
        ProviderId::Codex => parse_codex_cli_reply(exit_code, stdout, stderr),
        ProviderId::Gemini => parse_gemini_cli_reply(exit_code, stdout, stderr),
    }
}

/// Extract bare-key MCP server names from a Codex `config.toml` document.
pub fn extract_codex_mcp_servers_from_toml(toml_text: &str) -> Vec<String> {
    let Ok(val) = toml_text.parse::<toml::Value>() else {
        return Vec::new();
    };
    let Some(servers) = val.get("mcp_servers").and_then(toml::Value::as_table) else {
        return Vec::new();
    };
    servers
        .keys()
        .filter(|name| is_bare_toml_key(name))
        .cloned()
        .collect()
}

/// Extract the default model name (honoring active profile) from a Codex `config.toml` document.
pub fn extract_codex_default_model_from_toml(toml_text: &str) -> String {
    let Ok(val) = toml_text.parse::<toml::Value>() else {
        return String::new();
    };
    let Some(root) = val.as_table() else {
        return String::new();
    };
    let mut model = root.get("model").and_then(toml::Value::as_str);
    if let (Some(profiles), Some(profile_name)) = (
        root.get("profiles").and_then(toml::Value::as_table),
        root.get("profile").and_then(toml::Value::as_str),
    ) && let Some(profile_model) = profiles
        .get(profile_name)
        .and_then(toml::Value::as_table)
        .and_then(|p| p.get("model"))
        .and_then(toml::Value::as_str)
    {
        model = Some(profile_model);
    }
    model.unwrap_or("").to_string()
}

fn failed_reply(detail: String) -> CliReply {
    CliReply {
        succeeded: false,
        detail,
        input_tokens: None,
        output_tokens: None,
        reply_text: String::new(),
        cost_usd: None,
        duration_seconds: None,
    }
}

fn parse_json_object(text: &str) -> Option<serde_json::Map<String, Value>> {
    match serde_json::from_str::<Value>(text).ok()? {
        Value::Object(map) => Some(map),
        _ => None,
    }
}

fn json_u64(val: Option<&Value>) -> Option<u64> {
    val?.as_u64()
}

fn json_f64(val: &Value) -> Option<f64> {
    if val.is_boolean() {
        return None;
    }
    val.as_f64().filter(|v| v.is_finite())
}

fn claude_token_counts(usage: Option<&Value>) -> (Option<u64>, Option<u64>) {
    let Some(map) = usage.and_then(Value::as_object) else {
        return (None, None);
    };
    let parts = [
        "input_tokens",
        "cache_creation_input_tokens",
        "cache_read_input_tokens",
    ];
    let mut sum = 0u64;
    let mut any = false;
    for key in parts {
        if let Some(n) = json_u64(map.get(key)) {
            sum = sum.saturating_add(n);
            any = true;
        }
    }
    let input = any.then_some(sum);
    let output = json_u64(map.get("output_tokens"));
    (input, output)
}

fn codex_reply_text(events: &[serde_json::Map<String, Value>]) -> String {
    for ev in events.iter().rev() {
        if ev.get("type").and_then(Value::as_str) != Some("item.completed") {
            continue;
        }
        let Some(item) = ev.get("item").and_then(Value::as_object) else {
            continue;
        };
        if item.get("type").and_then(Value::as_str) == Some("agent_message")
            && let Some(text) = item
                .get("text")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
        {
            return text.to_string();
        }
    }
    String::new()
}

fn codex_failure_detail(
    events: &[serde_json::Map<String, Value>],
    exit_code: i32,
    stderr: &str,
) -> String {
    for ev in events.iter().rev() {
        if let Some(msg) = codex_event_message(ev) {
            return unwrap_json_error_message(&msg);
        }
    }
    if let Some(line) = last_non_blank_line(stderr) {
        return line.to_string();
    }
    if exit_code != 0 {
        return format!("The Codex CLI exited with code {exit_code}.");
    }
    "The Codex CLI finished without a reply.".to_string()
}

fn codex_event_message(ev: &serde_json::Map<String, Value>) -> Option<String> {
    match ev.get("type").and_then(Value::as_str)? {
        "turn.failed" => ev
            .get("error")
            .and_then(Value::as_object)
            .and_then(|e| e.get("message"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        "error" => ev
            .get("message")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        _ => None,
    }
}

fn unwrap_json_error_message(message: &str) -> String {
    let Some(obj) = parse_json_object(message) else {
        return message.trim().to_string();
    };
    if let Some(inner) = obj
        .get("error")
        .and_then(Value::as_object)
        .and_then(|e| e.get("message"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return inner.to_string();
    }
    obj.get("message")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| message.trim().to_string())
}

fn last_non_blank_line(text: &str) -> Option<&str> {
    text.lines().rev().map(str::trim).find(|l| !l.is_empty())
}

fn exit_detail(label: &str, exit_code: i32, stderr: &str) -> String {
    last_non_blank_line(stderr)
        .map(str::to_string)
        .unwrap_or_else(|| format!("The {label} CLI exited with code {exit_code}."))
}
