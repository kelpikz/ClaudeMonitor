//! Closed wording tables, countdown/age formatting, and manual CLI run formatting.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::models::{CliReply, FetchError, ProviderId};
use crate::time::{ObservedAt, ResetsAt};

/// Taskbar label shown before the first fetch completes.
pub const LOADING_TASKBAR_TEXT: &str = "loading...";
/// Tooltip shown before the first fetch completes.
pub const LOADING_TOOLTIP: &str = "Claude Monitor — loading…";
/// Tooltip shown when every provider is disabled.
pub const NO_PROVIDER_TOOLTIP: &str =
    "Claude Monitor — no provider tracked. Turn one on in Settings.";
/// Tray menu status line shown when every provider is disabled.
pub const NO_PROVIDER_MENU_STATUS: &str = "No provider tracked";
/// Windows NOTIFYICONDATAW tooltip character limit (128 UTF-16 units including NUL).
pub const MAX_TRAY_TOOLTIP_CHARS: usize = 127;

/// All variants of [`FetchError`] in canonical table order.
pub const ALL_FETCH_ERRORS: [FetchError; 8] = [
    FetchError::NoCredentials,
    FetchError::TokenExpired,
    FetchError::RateLimited,
    FetchError::Timeout,
    FetchError::Offline,
    FetchError::BadResponse,
    FetchError::NoData,
    FetchError::Unknown,
];

/// Display wording for one fetch failure across all UI surfaces.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErrorWording {
    pub short_taskbar_label: &'static str,
    pub menu_status_prefix: &'static str,
    pub tooltip_sentence: String,
}

/// Phase of a provider's manual CLI action in the Settings window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ManualRunPhase {
    #[default]
    Idle,
    Copied,
    Running,
    Finished,
}

/// Last manual copy or run state for a provider's CLI nudge command.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ManualRunState {
    pub phase: ManualRunPhase,
    pub command: String,
    pub reply: Option<CliReply>,
}

struct ProviderCopy {
    heading: &'static str,
    token_expired: &'static str,
    missing_credentials: &'static str,
    sign_in_needed: &'static str,
}

const fn provider_copy(provider: ProviderId) -> ProviderCopy {
    match provider {
        ProviderId::Claude => ProviderCopy {
            heading: "Claude usage",
            token_expired: "Claude token expired — start Claude Code to refresh",
            missing_credentials: "Claude credentials not found — log in via Claude Code",
            sign_in_needed: "Claude sign-in needed — run: claude /login",
        },
        ProviderId::Codex => ProviderCopy {
            heading: "Codex usage",
            token_expired: "Codex token expired — start Codex to refresh",
            missing_credentials: "Codex credentials not found — log in via Codex",
            sign_in_needed: "Codex sign-in needed — run: codex login",
        },
        ProviderId::Gemini => ProviderCopy {
            heading: "Gemini usage",
            token_expired: "Gemini token expired — start Antigravity to refresh",
            missing_credentials: "Gemini credentials not found — run agy and log in",
            sign_in_needed: "Gemini login needed — run agy and log in",
        },
    }
}

/// Return the tooltip section heading for `provider`.
pub const fn provider_heading(provider: ProviderId) -> &'static str {
    provider_copy(provider).heading
}

/// Look up the single authoritative wording row for `error` across every surface.
///
/// Every variant of [`FetchError`] owns exactly one row producing its short
/// taskbar label, tray menu prefix, and tooltip sentence so surfaces never drift.
pub fn error_display(
    error: FetchError,
    provider: ProviderId,
    elapsed_label: &str,
    refresh_exhausted: bool,
) -> ErrorWording {
    let copy = provider_copy(provider);
    if error == FetchError::TokenExpired && refresh_exhausted {
        return ErrorWording {
            short_taskbar_label: "sign in",
            menu_status_prefix: "Sign-in needed",
            tooltip_sentence: copy.sign_in_needed.to_string(),
        };
    }
    match error {
        FetchError::NoCredentials => ErrorWording {
            short_taskbar_label: "not logged in",
            menu_status_prefix: "Not logged in",
            tooltip_sentence: copy.missing_credentials.to_string(),
        },
        FetchError::TokenExpired => ErrorWording {
            short_taskbar_label: "token expired",
            menu_status_prefix: "Token expired",
            tooltip_sentence: copy.token_expired.to_string(),
        },
        FetchError::RateLimited => ErrorWording {
            short_taskbar_label: "rate limited",
            menu_status_prefix: "Rate limited",
            tooltip_sentence: "Rate limited — too many requests, will retry".to_string(),
        },
        FetchError::Timeout | FetchError::Offline => ErrorWording {
            short_taskbar_label: "offline",
            menu_status_prefix: "Offline",
            tooltip_sentence: format!("Offline — last update {elapsed_label} ago"),
        },
        FetchError::BadResponse => ErrorWording {
            short_taskbar_label: "bad response",
            menu_status_prefix: "Error",
            tooltip_sentence: "Unexpected API response — see log for details".to_string(),
        },
        FetchError::NoData => ErrorWording {
            short_taskbar_label: "no data",
            menu_status_prefix: "Error",
            tooltip_sentence: "No usage data yet".to_string(),
        },
        FetchError::Unknown => ErrorWording {
            short_taskbar_label: "unavailable",
            menu_status_prefix: "Error",
            tooltip_sentence: "Internal error — see log".to_string(),
        },
    }
}

/// Format a reset countdown for tooltips and detailed cards (e.g. `2h 15m`, `3d 4h`, `45s`).
pub fn format_countdown_long(resets_at: Option<ResetsAt>, now: DateTime<Utc>) -> String {
    let Some(resets_at) = resets_at else {
        return "unknown".to_string();
    };
    let remaining = (resets_at.0 - now).num_seconds().max(0);
    let days = remaining / 86_400;
    let rem = remaining % 86_400;
    let hours = rem / 3_600;
    let rem = rem % 3_600;
    let minutes = rem / 60;
    let seconds = rem % 60;

    if days > 0 {
        format!("{days}d {hours}h")
    } else if hours > 0 {
        format!("{hours}h {minutes}m")
    } else if minutes > 0 {
        format!("{minutes}m {seconds}s")
    } else {
        format!("{seconds}s")
    }
}

/// Format a compact reset countdown for the taskbar label (e.g. `3d 4h`, `2h 15m`, `12m`).
pub fn format_countdown_compact(resets_at: Option<ResetsAt>, now: DateTime<Utc>) -> String {
    let Some(resets_at) = resets_at else {
        return "unknown".to_string();
    };
    let seconds = (resets_at.0 - now).num_seconds().max(0);
    let hours = seconds / 3_600;
    let minutes = (seconds % 3_600) / 60;
    if hours >= 24 {
        format!("{}d {}h", hours / 24, hours % 24)
    } else if hours > 0 {
        format!("{hours}h {minutes}m")
    } else if minutes > 0 {
        format!("{minutes}m")
    } else {
        "under a minute".to_string()
    }
}

/// Format an elapsed duration in seconds into a compact age string (`15s`, `2m`, `3h`).
pub fn format_elapsed(seconds: i64) -> String {
    let seconds = seconds.max(0);
    if seconds < 60 {
        return format!("{seconds}s");
    }
    let minutes = seconds / 60;
    if minutes < 60 {
        return format!("{minutes}m");
    }
    let hours = minutes / 60;
    format!("{hours}h")
}

/// Format the trailing tooltip line showing whole seconds since the last fetch.
pub fn format_updated_line(observed_at: ObservedAt, now: DateTime<Utc>) -> String {
    let elapsed = (now - observed_at.0).num_seconds().max(0);
    format!("Updated ({elapsed} seconds ago)")
}

/// Clamp a tooltip string to at most `max_chars` Unicode scalar values, appending `…` if cut.
pub fn clamp_tooltip(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    if max_chars == 1 {
        return "…".to_string();
    }
    let mut out: String = text.chars().take(max_chars - 1).collect();
    out.push('…');
    out
}

/// Format an integer token count with thousands separators (e.g. `1,234`).
pub fn format_tokens_with_commas(count: u64) -> String {
    let digits = count.to_string();
    let len = digits.len();
    let mut out = String::with_capacity(len + len / 3);
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (len - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// Format a token count in compact K/M/B decimal notation.
pub fn format_compact_tokens(count: u64) -> String {
    for (divisor, suffix) in [
        (1_000_000_000.0_f64, "B"),
        (1_000_000.0_f64, "M"),
        (1_000.0_f64, "K"),
    ] {
        if (count as f64) >= divisor {
            let formatted = format!("{:.2}", (count as f64) / divisor);
            let trimmed = formatted.trim_end_matches('0').trim_end_matches('.');
            return format!("{trimmed}{suffix}");
        }
    }
    count.to_string()
}

/// Format an estimated USD amount, distinguishing unpriced, sub-cent, and exact amounts.
pub fn format_money(cost_usd: Option<f64>) -> String {
    let Some(cost) = cost_usd else {
        return "Unpriced".to_string();
    };
    if cost > 0.0 && cost < 0.01 {
        return "<$0.01".to_string();
    }
    let fixed = format!("{cost:.2}");
    let Some((whole, frac)) = fixed.split_once('.') else {
        return format!("${fixed}");
    };
    let (sign, digits) = match whole.strip_prefix('-') {
        Some(rest) => ("-", rest),
        None => ("", whole),
    };
    let len = digits.len();
    let mut grouped = String::with_capacity(len + len / 3);
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (len - i).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(ch);
    }
    format!("{sign}${grouped}.{frac}")
}

/// Format the Settings window's read-only "Last run" output box text.
pub fn format_manual_run_text(provider: ProviderId, state: &ManualRunState) -> String {
    match state.phase {
        ManualRunPhase::Idle => String::new(),
        ManualRunPhase::Copied => format!("Command copied to the clipboard:\n{}", state.command),
        ManualRunPhase::Running => format!("Running…\n{}", state.command),
        ManualRunPhase::Finished => {
            let Some(reply) = &state.reply else {
                return String::new();
            };
            let mut lines = run_result_lines(provider, reply);
            lines.push(String::new());
            lines.push("Command:".to_string());
            lines.push(state.command.clone());
            lines.join("\n")
        }
    }
}

fn run_result_lines(provider: ProviderId, reply: &CliReply) -> Vec<String> {
    if !reply.succeeded {
        return vec![
            format_outcome("Failed after", reply.duration_seconds),
            reply.detail.clone(),
        ];
    }
    let single_line = collapse_lines(&reply.reply_text);
    let reply_display = if single_line.is_empty() {
        "(empty)".to_string()
    } else {
        single_line
    };
    vec![
        format_outcome("Succeeded in", reply.duration_seconds),
        format!("Reply: {reply_display}"),
        format!(
            "Tokens: {}",
            format_token_pair(reply.input_tokens, reply.output_tokens)
        ),
        format!("Cost: {}", format_cli_cost(provider, reply.cost_usd)),
    ]
}

fn format_outcome(words: &str, seconds: Option<f64>) -> String {
    match seconds {
        None => format!("{}.", words.split_whitespace().next().unwrap_or(words)),
        Some(s) => format!("{words} {s:.1} s."),
    }
}

fn collapse_lines(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn format_token_pair(input_tokens: Option<u64>, output_tokens: Option<u64>) -> String {
    if input_tokens.is_none() && output_tokens.is_none() {
        return "not reported".to_string();
    }
    let inp = input_tokens
        .map(format_tokens_with_commas)
        .unwrap_or_else(|| "unknown".to_string());
    let out = output_tokens
        .map(format_tokens_with_commas)
        .unwrap_or_else(|| "unknown".to_string());
    format!("{inp} in, {out} out")
}

fn format_cli_cost(provider: ProviderId, cost_usd: Option<f64>) -> String {
    match cost_usd {
        None => format!("not reported by the {} CLI", provider.label()),
        Some(cost) => format!("${cost:.4}"),
    }
}
