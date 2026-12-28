//! Offline, versioned API list-price estimates for local CLI usage records.

use crate::models::UsageRecord;

/// Snapshot date of the embedded API list-price table.
pub const PRICING_DATE: &str = "2026-10-25";

/// Disjoint token cost breakdown and cache-read savings in US dollars.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct UsageCost {
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_write: f64,
    pub cache_savings: f64,
}

impl UsageCost {
    /// Sum all independently billed token cost categories.
    pub fn total(&self) -> f64 {
        self.input + self.output + self.cache_read + self.cache_write
    }
}

#[derive(Debug, Clone, Copy)]
struct ModelRates {
    input: f64,
    output: f64,
    read: f64,
    write: f64,
    long_write: f64,
    long_threshold: Option<u64>,
    long_input_multiplier: f64,
    long_output_multiplier: f64,
}

/// Strip recognized trailing date suffixes (`-YYYYMMDD` or `-YYYY-MM-DD`) from a model name.
pub fn normalize_model(model: &str) -> String {
    let lower = model.trim().to_ascii_lowercase();
    if let Some(stripped) = strip_iso_date_suffix(&lower) {
        return stripped.to_string();
    }
    if let Some(stripped) = strip_compact_date_suffix(&lower) {
        return stripped.to_string();
    }
    lower
}

fn strip_iso_date_suffix(s: &str) -> Option<&str> {
    // Matches `-YYYY-MM-DD` (11 ASCII bytes)
    if s.len() <= 11 {
        return None;
    }
    let split_at = s.len() - 11;
    let suffix = s.as_bytes().get(split_at..)?;
    if suffix[0] == b'-'
        && suffix[1..5].iter().all(u8::is_ascii_digit)
        && suffix[5] == b'-'
        && suffix[6..8].iter().all(u8::is_ascii_digit)
        && suffix[8] == b'-'
        && suffix[9..11].iter().all(u8::is_ascii_digit)
    {
        return s.get(..split_at);
    }
    None
}

fn strip_compact_date_suffix(s: &str) -> Option<&str> {
    // Matches `-YYYYMMDD` (9 ASCII bytes)
    if s.len() <= 9 {
        return None;
    }
    let split_at = s.len() - 9;
    let suffix = s.as_bytes().get(split_at..)?;
    if suffix[0] == b'-' && suffix[1..9].iter().all(u8::is_ascii_digit) {
        return s.get(..split_at);
    }
    None
}

/// Estimate API list cost for one [`UsageRecord`] at its own cache-write durations and
/// service tier; returns `None` for unlisted models and tiers (never `0`).
pub fn price_usage(record: &UsageRecord) -> Option<UsageCost> {
    price_usage_with_details(
        record,
        record.cache_write_long_tokens,
        record.service_tier.as_deref().unwrap_or("standard"),
    )
}

/// Estimate API list cost with explicit one-hour cache write tokens and service tier.
///
/// `cache_write_long` is added to the record's 5-minute `cache_write_tokens`, and replaces
/// the record's own `cache_write_long_tokens`.
pub fn price_usage_with_details(
    record: &UsageRecord,
    cache_write_long: u64,
    tier: &str,
) -> Option<UsageCost> {
    let model = normalize_model(&record.model);
    let rates = lookup_rates(&model)?;

    let tier = tier.trim().to_ascii_lowercase();
    let tier_multiplier = match tier.as_str() {
        "" | "standard" | "default" | "auto" => 1.0,
        "fast"
            if matches!(
                model.as_str(),
                "claude-opus-5-5" | "claude-opus-5" | "claude-opus-4-8"
            ) =>
        {
            2.0
        }
        _ => return None,
    };

    let short_write = record.cache_write_tokens;
    let prompt_tokens = record
        .input_tokens
        .saturating_add(record.cache_read_tokens)
        .saturating_add(short_write)
        .saturating_add(cache_write_long);

    let is_long_context = rates
        .long_threshold
        .is_some_and(|threshold| prompt_tokens > threshold);
    let input_mult = if is_long_context {
        rates.long_input_multiplier
    } else {
        1.0
    };
    let output_mult = if is_long_context {
        rates.long_output_multiplier
    } else {
        1.0
    };

    let scale = tier_multiplier / 1_000_000.0;
    Some(UsageCost {
        input: (record.input_tokens as f64) * rates.input * input_mult * scale,
        output: (record.output_tokens as f64) * rates.output * output_mult * scale,
        cache_read: (record.cache_read_tokens as f64) * rates.read * input_mult * scale,
        cache_write: ((short_write as f64) * rates.write
            + (cache_write_long as f64) * rates.long_write)
            * input_mult
            * scale,
        cache_savings: (record.cache_read_tokens as f64)
            * (rates.input - rates.read)
            * input_mult
            * scale,
    })
}

fn lookup_rates(model: &str) -> Option<ModelRates> {
    if let Some((input, output, read)) = claude_base_rates(model) {
        let (long_threshold, long_in, long_out) = match model {
            "claude-haiku-5-5" => (Some(100_000), 5.0, 5.0),
            "claude-sonnet-4" | "claude-sonnet-4-5" => (Some(200_000), 2.0, 1.5),
            _ => (None, 1.0, 1.0),
        };
        return Some(ModelRates {
            input,
            output,
            read,
            write: input * 1.25,
            long_write: input * 2.0,
            long_threshold,
            long_input_multiplier: long_in,
            long_output_multiplier: long_out,
        });
    }

    if let Some((input, output, read)) = openai_base_rates(model) {
        let explicit_write = matches!(
            model,
            "gpt-6.1-sol"
                | "gpt-6-sol"
                | "gpt-6-astra"
                | "gpt-6-luna"
                | "gpt-5.6-sol"
                | "gpt-5.6-cyber"
        );
        let write = if explicit_write { input * 1.25 } else { input };
        let long_write = if explicit_write { input * 2.5 } else { input };
        let (long_threshold, long_in, long_out) = if matches!(
            model,
            "gpt-5.4" | "gpt-5.6-sol" | "gpt-6.1-sol" | "gpt-6-sol" | "gpt-6-astra" | "gpt-6-luna"
        ) {
            (Some(272_000), 2.0, 1.5)
        } else {
            (None, 1.0, 1.0)
        };
        return Some(ModelRates {
            input,
            output,
            read,
            write,
            long_write,
            long_threshold,
            long_input_multiplier: long_in,
            long_output_multiplier: long_out,
        });
    }

    None
}

fn claude_base_rates(model: &str) -> Option<(f64, f64, f64)> {
    Some(match model {
        "claude-opus-4" | "claude-opus-4-1" => (15.0, 75.0, 1.5),
        "claude-opus-4-5" | "claude-opus-4-6" | "claude-opus-4-7" | "claude-opus-4-8"
        | "claude-opus-5" => (5.0, 25.0, 0.5),
        "claude-opus-5-5" => (4.0, 20.0, 0.2),
        "claude-sonnet-4" | "claude-sonnet-4-5" | "claude-sonnet-4-6" => (3.0, 15.0, 0.3),
        "claude-sonnet-5" => (2.0, 10.0, 0.2),
        "claude-sonnet-5-5" => (2.0, 10.0, 0.1),
        "claude-haiku-4-5" => (1.0, 5.0, 0.1),
        "claude-haiku-3-5" | "claude-3-5-haiku" => (0.8, 4.0, 0.08),
        "claude-haiku-5-5" => (0.1, 0.5, 0.01),
        "claude-mythos-5" | "claude-fable-5" => (10.0, 50.0, 1.0),
        "claude-mythos-5-1" | "claude-fable-5-1" => (10.0, 50.0, 0.25),
        _ => return None,
    })
}

fn openai_base_rates(model: &str) -> Option<(f64, f64, f64)> {
    Some(match model {
        "gpt-5" | "gpt-5-codex" | "gpt-5.1" | "gpt-5.1-codex" | "gpt-5.1-codex-max" => {
            (1.25, 10.0, 0.125)
        }
        "gpt-5-mini" | "gpt-5.1-codex-mini" => (0.25, 2.0, 0.025),
        "gpt-5-nano" => (0.05, 0.4, 0.005),
        "gpt-5.2" | "gpt-5.2-codex" | "gpt-5.3-codex" => (1.75, 14.0, 0.175),
        "gpt-5.4" => (2.5, 15.0, 0.25),
        "gpt-5.4-mini" => (0.75, 4.5, 0.075),
        "gpt-5.4-nano" => (0.2, 1.25, 0.02),
        "gpt-5.6-sol" => (4.0, 20.0, 0.4),
        "gpt-5.6-cyber" => (12.5, 75.0, 1.25),
        "gpt-6.1-sol" => (2.0, 10.0, 0.1),
        "gpt-6-sol" => (2.0, 10.0, 0.2),
        "gpt-6-astra" => (10.0, 50.0, 1.0),
        "gpt-6-luna" => (0.1, 0.5, 0.01),
        _ => return None,
    })
}
