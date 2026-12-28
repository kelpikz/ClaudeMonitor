//! 30-day local session summaries (Providers tab) and per-project breakdowns (Projects tab).

use std::cmp::{Ordering, Reverse};
use std::collections::{BTreeMap, HashSet};

use chrono::{DateTime, Duration, Utc};

use crate::models::{
    LocalUsageReport, ProjectUsageRow, ProviderId, ProviderLocalSummary, UsageRecord,
};
use crate::session_logs::record_total_tokens;
use crate::session_pricing::{UsageCost, price_usage};
use crate::time::ObservedAt;

/// Rolling calendar-day window covered by local usage reports.
pub const SUMMARY_DAYS: i64 = 30;

/// Extract a human-readable short project folder name from a Windows or POSIX path.
pub fn project_display_name(project_path: &str) -> String {
    let trimmed = project_path.trim();
    if trimmed.is_empty() {
        return "Unknown project".to_string();
    }
    trimmed
        .split(['\\', '/'])
        .rev()
        .find(|part| !part.is_empty())
        .unwrap_or(trimmed)
        .to_string()
}

/// Trim a project path and its trailing separators, keeping the separator of a drive root.
fn trimmed_project_path(project_path: &str) -> &str {
    let trimmed = project_path.trim();
    let stripped = trimmed.trim_end_matches(['\\', '/']);
    if stripped.len() < trimmed.len() && (stripped.is_empty() || stripped.ends_with(':')) {
        return &trimmed[..stripped.len() + 1];
    }
    stripped
}

/// Return the key that groups every spelling of one Windows folder: lower case, backslashes,
/// no trailing separator.
fn project_key(project_path: &str) -> String {
    trimmed_project_path(project_path)
        .replace('/', "\\")
        .to_lowercase()
}

/// Rank one spelling of a path for display; the lowest is the cleanest. Backslashes come
/// first, then an upper-case drive letter, then the most capitals, because tools write a
/// path in lower case but no tool invents its capitals.
fn display_path_rank(path: &str) -> impl Ord + '_ {
    let capitals = path.chars().filter(|ch| ch.is_uppercase()).count();
    (
        path.contains('/'),
        !path.starts_with(|ch: char| ch.is_ascii_uppercase()),
        Reverse(capitals),
        path,
    )
}

/// Pick the cleanest spelling of the project path shared by `rows`.
fn display_project_path(rows: &[PricedRecord<'_>]) -> String {
    rows.iter()
        .filter_map(|(rec, _)| rec.project_path.as_deref())
        .map(trimmed_project_path)
        .min_by(|a, b| display_path_rank(a).cmp(&display_path_rank(b)))
        .unwrap_or_default()
        .to_string()
}

type PricedRecord<'a> = (&'a UsageRecord, Option<UsageCost>);

/// Aggregate local CLI [`UsageRecord`]s into per-provider 30-day summaries and
/// per-project breakdowns sorted by estimated cost then total tokens.
pub fn build_local_usage_report(
    records: &[UsageRecord],
    warnings: &[String],
    now: DateTime<Utc>,
) -> LocalUsageReport {
    let cutoff = now - Duration::days(SUMMARY_DAYS);
    let in_window: Vec<PricedRecord<'_>> = records
        .iter()
        .filter(|rec| rec.timestamp >= cutoff && rec.timestamp <= now)
        .map(|rec| (rec, price_usage(rec)))
        .collect();

    let mut provider_summaries = Vec::with_capacity(ProviderId::ALL.len());
    for provider in ProviderId::ALL {
        let rows: Vec<PricedRecord<'_>> = in_window
            .iter()
            .copied()
            .filter(|(rec, _)| rec.provider == provider)
            .collect();
        provider_summaries.push(aggregate_provider(provider, &rows, warnings));
    }

    let mut by_project: BTreeMap<(String, ProviderId), Vec<PricedRecord<'_>>> = BTreeMap::new();
    for &(rec, cost) in &in_window {
        let key_path = project_key(rec.project_path.as_deref().unwrap_or(""));
        by_project
            .entry((key_path, rec.provider))
            .or_default()
            .push((rec, cost));
    }

    let mut projects: Vec<ProjectUsageRow> = by_project
        .into_iter()
        .map(|((_, provider), rows)| {
            aggregate_project(display_project_path(&rows), provider, &rows)
        })
        .collect();

    projects.sort_by(compare_project_rows);

    LocalUsageReport {
        generated_at: ObservedAt(now),
        provider_summaries,
        projects,
    }
}

fn aggregate_provider(
    provider: ProviderId,
    rows: &[(&UsageRecord, Option<UsageCost>)],
    warnings: &[String],
) -> ProviderLocalSummary {
    let mut sessions = HashSet::new();
    let mut total_tokens = 0u64;
    let mut uncached_input_tokens = 0u64;
    let mut output_tokens = 0u64;
    let mut cache_read_tokens = 0u64;
    let mut cache_write_tokens = 0u64;
    let mut cost_sum = 0.0_f64;
    let mut savings_sum = 0.0_f64;
    let mut priced_count = 0usize;
    let mut unpriced_count = 0usize;

    for &(rec, cost) in rows {
        sessions.insert(rec.session_id.as_str());
        total_tokens = total_tokens.saturating_add(record_total_tokens(rec));
        uncached_input_tokens = uncached_input_tokens.saturating_add(rec.input_tokens);
        output_tokens = output_tokens.saturating_add(rec.output_tokens);
        cache_read_tokens = cache_read_tokens.saturating_add(rec.cache_read_tokens);
        cache_write_tokens = cache_write_tokens
            .saturating_add(rec.cache_write_tokens)
            .saturating_add(rec.cache_write_long_tokens);
        match cost {
            Some(c) => {
                cost_sum += c.total();
                savings_sum += c.cache_savings;
                priced_count += 1;
            }
            None => unpriced_count += 1,
        }
    }

    let has_unpriced_usage = unpriced_count > 0;
    let (estimated_cost_usd, cache_savings_usd) = if priced_count > 0 {
        (Some(cost_sum), Some(savings_sum))
    } else {
        (None, None)
    };

    let status_note = format_provider_status_note(rows.is_empty(), unpriced_count, warnings);

    ProviderLocalSummary {
        provider,
        estimated_cost_usd,
        has_unpriced_usage,
        sessions: sessions.len(),
        total_tokens,
        uncached_input_tokens,
        output_tokens,
        cache_read_tokens,
        cache_write_tokens,
        cache_savings_usd,
        status_note,
    }
}

fn aggregate_project(
    project_path: String,
    provider: ProviderId,
    rows: &[(&UsageRecord, Option<UsageCost>)],
) -> ProjectUsageRow {
    let mut sessions = HashSet::new();
    let mut total_tokens = 0u64;
    let mut input_tokens = 0u64;
    let mut output_tokens = 0u64;
    let mut cache_read_tokens = 0u64;
    let mut cache_write_tokens = 0u64;
    let mut cost_sum = 0.0_f64;
    let mut priced_count = 0usize;
    let mut unpriced_count = 0usize;

    for &(rec, cost) in rows {
        sessions.insert(rec.session_id.as_str());
        total_tokens = total_tokens.saturating_add(record_total_tokens(rec));
        input_tokens = input_tokens.saturating_add(rec.input_tokens);
        output_tokens = output_tokens.saturating_add(rec.output_tokens);
        cache_read_tokens = cache_read_tokens.saturating_add(rec.cache_read_tokens);
        cache_write_tokens = cache_write_tokens
            .saturating_add(rec.cache_write_tokens)
            .saturating_add(rec.cache_write_long_tokens);
        match cost {
            Some(c) => {
                cost_sum += c.total();
                priced_count += 1;
            }
            None => unpriced_count += 1,
        }
    }

    let project_name = project_display_name(&project_path);
    ProjectUsageRow {
        project_path,
        project_name,
        provider,
        sessions: sessions.len(),
        total_tokens,
        input_tokens,
        output_tokens,
        cache_read_tokens,
        cache_write_tokens,
        estimated_cost_usd: (priced_count > 0).then_some(cost_sum),
        has_unpriced_usage: unpriced_count > 0,
    }
}

fn compare_project_rows(a: &ProjectUsageRow, b: &ProjectUsageRow) -> Ordering {
    let cost_cmp = match (a.estimated_cost_usd, b.estimated_cost_usd) {
        (Some(ca), Some(cb)) => cb.total_cmp(&ca),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    };
    cost_cmp
        .then_with(|| b.total_tokens.cmp(&a.total_tokens))
        .then_with(|| a.project_name.cmp(&b.project_name))
        .then_with(|| a.provider.cmp(&b.provider))
}

fn format_provider_status_note(
    is_empty: bool,
    unpriced_count: usize,
    warnings: &[String],
) -> String {
    let mut lines = Vec::new();
    let mut details: Vec<String> = Vec::new();
    for w in warnings {
        if !details.contains(w) {
            details.push(w.clone());
        }
    }

    if is_empty {
        if details.is_empty() {
            lines.push(format!(
                "No local usage records for this provider in the last {SUMMARY_DAYS} days."
            ));
        } else {
            lines.push("Local history unavailable or incomplete for this provider.".to_string());
        }
    }
    if unpriced_count > 0 {
        details.push(format!(
            "{unpriced_count} unpriced requests (unknown model/tier)"
        ));
    }
    if !details.is_empty() {
        lines.push(format!("Partial history/pricing: {}", details.join("; ")));
    }
    lines.join("\n")
}
