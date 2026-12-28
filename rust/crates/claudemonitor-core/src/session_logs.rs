//! Pure Claude and Codex JSONL session log parsers and cross-file deduplication.

use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap, HashSet};

use chrono::{DateTime, Utc};
use serde_json::{Map, Value};

use crate::models::{ParsedLog, ProviderId, UsageRecord};

/// Return the total disjoint tokens processed in one [`UsageRecord`].
pub const fn record_total_tokens(record: &UsageRecord) -> u64 {
    record
        .input_tokens
        .saturating_add(record.output_tokens)
        .saturating_add(record.cache_read_tokens)
        .saturating_add(record.cache_write_tokens)
        .saturating_add(record.cache_write_long_tokens)
}

/// Parse Claude Code JSONL lines into deduplicated [`UsageRecord`]s, preferring main copies
/// over sidechain copies and extracting `cwd` as `project_path`.
pub fn parse_claude_log<'a>(
    lines: impl IntoIterator<Item = &'a str>,
    fallback_session: &str,
) -> ParsedLog {
    let mut skipped_lines = 0usize;
    let mut responses: HashMap<String, UsageRecord> = HashMap::new();
    let mut order: Vec<String> = Vec::new();

    for (line_idx, raw_line) in lines.into_iter().enumerate() {
        let Some(row) = parse_json_line(raw_line, &mut skipped_lines) else {
            continue;
        };
        if row.get("type").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let Some(record) = parse_claude_row(&row, fallback_session, line_idx) else {
            skipped_lines += 1;
            continue;
        };
        let key = record.response_id.clone();
        match responses.get(&key) {
            None => {
                order.push(key.clone());
                responses.insert(key, record);
            }
            Some(existing) => {
                if record.is_main_copy || !existing.is_main_copy {
                    responses.insert(key, record);
                }
            }
        }
    }

    let records = order
        .into_iter()
        .filter_map(|key| responses.remove(&key))
        .filter(|rec| record_total_tokens(rec) > 0)
        .collect();

    ParsedLog {
        records,
        skipped_lines,
        excluded_fork_replay: false,
    }
}

/// Parse Codex CLI JSONL lines into disjoint [`UsageRecord`]s, reconciling owned ledger
/// records with cumulative session counters, flagging fork replays, and extracting `cwd`.
pub fn parse_codex_log<'a>(
    lines: impl IntoIterator<Item = &'a str>,
    fallback_session: &str,
) -> ParsedLog {
    let mut skipped_lines = 0usize;
    let mut excluded_fork_replay = false;
    let mut ctx = CodexContext::new(fallback_session);
    let mut counter = CodexCounter::default();
    let mut legacy: Vec<UsageRecord> = Vec::new();
    let mut owned: HashMap<String, UsageRecord> = HashMap::new();
    let mut owned_order: Vec<String> = Vec::new();

    for raw_line in lines {
        let Some(row) = parse_json_line(raw_line, &mut skipped_lines) else {
            continue;
        };
        let kind = row.get("type").and_then(Value::as_str).unwrap_or("");
        let payload = row.get("payload").and_then(Value::as_object);

        if ctx.apply_context(kind, payload, fallback_session) {
            continue;
        }

        let is_owned = kind == "token_usage_record";
        let is_token_count = kind == "event_msg"
            && payload.and_then(|p| p.get("type")).and_then(Value::as_str) == Some("token_count");
        if !is_owned && !is_token_count {
            continue;
        }

        if ctx.is_fork {
            excluded_fork_replay = true;
            continue;
        }

        let Some(payload) = payload else {
            skipped_lines += 1;
            continue;
        };

        if !is_owned && payload.get("info").and_then(Value::as_object).is_none() {
            // Rate-limit notifications carry no token accounting.
            continue;
        }

        let Some(timestamp) = parse_rfc3339_utc(row.get("timestamp")) else {
            skipped_lines += 1;
            continue;
        };

        if is_owned {
            let response_id = non_blank_str(payload.get("response_id"));
            let counts = payload
                .get("usage")
                .and_then(Value::as_object)
                .and_then(parse_codex_counts);
            let (Some(resp_id), Some(counts)) = (response_id, counts) else {
                skipped_lines += 1;
                continue;
            };
            let key = format!("owned:{}:{resp_id}", ctx.session);
            let model_override = non_blank_str(payload.get("model"));
            let rec = ctx.build_record(counts, key.clone(), timestamp, model_override, true);
            if !owned.contains_key(&key) {
                owned_order.push(key.clone());
            }
            owned.insert(key, rec);
            continue;
        }

        let info = payload
            .get("info")
            .and_then(Value::as_object)
            .expect("checked is_some above");
        match counter.delta(info, &ctx, timestamp) {
            CounterOutcome::Delta(key, counts) => {
                legacy.push(ctx.build_record(counts, key, timestamp, None, false));
            }
            CounterOutcome::Skip => {}
            CounterOutcome::Invalid => {
                skipped_lines += 1;
            }
        }
    }

    let owned_vec: Vec<UsageRecord> = owned_order
        .into_iter()
        .filter_map(|k| owned.remove(&k))
        .collect();
    let records = reconcile_codex(legacy, owned_vec)
        .into_iter()
        .filter(|rec| record_total_tokens(rec) > 0)
        .collect();

    ParsedLog {
        records,
        skipped_lines,
        excluded_fork_replay,
    }
}

/// Count each Claude response once when more than one log file holds a copy of it.
pub fn merge_claude_records(records: Vec<UsageRecord>) -> Vec<UsageRecord> {
    keep_best_copies(records, |rec| rec.response_id.clone())
}

/// Deduplicate and reconcile Codex records across live and archived session logs.
pub fn merge_codex_records(records: &[UsageRecord]) -> Vec<UsageRecord> {
    let unique = keep_best_copies(records.to_vec(), |rec| {
        (rec.session_id.clone(), rec.response_id.clone())
    });
    let mut by_session: BTreeMap<String, Vec<UsageRecord>> = BTreeMap::new();
    for rec in unique {
        by_session
            .entry(rec.session_id.clone())
            .or_default()
            .push(rec);
    }

    let mut merged = Vec::new();
    for mut rows in by_session.into_values() {
        rows.sort_by_key(|rec| rec.timestamp);
        let (owned, legacy) = rows.into_iter().partition(|rec| rec.is_main_copy);
        merged.extend(reconcile_codex(legacy, owned));
    }
    merged
}

/// Keep the best copy of the records that share a key, ordered by key, so the result
/// does not depend on the order the log files were read in.
fn keep_best_copies<K: Ord>(
    records: Vec<UsageRecord>,
    key_of: impl Fn(&UsageRecord) -> K,
) -> Vec<UsageRecord> {
    let mut best: BTreeMap<K, UsageRecord> = BTreeMap::new();
    for rec in records {
        let key = key_of(&rec);
        let is_better = best
            .get(&key)
            .is_none_or(|kept| copy_preference(&rec) > copy_preference(kept));
        if is_better {
            best.insert(key, rec);
        }
    }
    best.into_values().collect()
}

/// Rank one copy of a response: main thread first, then most tokens, then latest,
/// then one that already reconciled its counter mirror.
/// The session and the project only settle a tie, so equal copies always resolve the same way.
fn copy_preference(record: &UsageRecord) -> impl Ord + '_ {
    (
        record.is_main_copy,
        record_total_tokens(record),
        record.timestamp,
        record.reconciled_mirror.is_some(),
        Reverse((&record.session_id, &record.project_path)),
    )
}

fn parse_json_line(line: &str, skipped_lines: &mut usize) -> Option<Map<String, Value>> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    match serde_json::from_str::<Value>(trimmed) {
        Ok(Value::Object(map)) => Some(map),
        _ => {
            *skipped_lines += 1;
            None
        }
    }
}

fn parse_claude_row(
    row: &Map<String, Value>,
    fallback_session: &str,
    line_idx: usize,
) -> Option<UsageRecord> {
    let message = row.get("message").and_then(Value::as_object)?;
    let usage = message.get("usage").and_then(Value::as_object)?;
    if usage.is_empty() {
        return None;
    }
    let timestamp = parse_rfc3339_utc(row.get("timestamp"))?;
    let input_tokens = parse_token_field(usage, "input_tokens")?;
    let output_tokens = parse_token_field(usage, "output_tokens")?;
    let cache_read_tokens = parse_token_field(usage, "cache_read_input_tokens")?;
    let mut cache_write_tokens = parse_token_field(usage, "cache_creation_input_tokens")?;
    let mut cache_write_long_tokens = 0;

    if let Some(creation) = usage.get("cache_creation").and_then(Value::as_object)
        && !creation.is_empty()
    {
        let short = parse_token_field(creation, "ephemeral_5m_input_tokens")?;
        cache_write_long_tokens = parse_token_field(creation, "ephemeral_1h_input_tokens")?;
        // Some versions report only the breakdown, and some omit its 5-minute field.
        cache_write_tokens = short.max(cache_write_tokens.saturating_sub(cache_write_long_tokens));
    }

    let session_id =
        non_blank_str(row.get("sessionId")).unwrap_or_else(|| fallback_session.to_string());
    let message_id = non_blank_str(message.get("id"));
    let request_id =
        non_blank_str(row.get("requestId")).or_else(|| non_blank_str(row.get("request_id")));
    let response_id = match message_id {
        Some(mid) => format!(
            "response:{mid}:{}",
            request_id.as_deref().unwrap_or(&session_id)
        ),
        None => format!("line:{fallback_session}:{line_idx}"),
    };
    let model = non_blank_str(message.get("model")).unwrap_or_else(|| "unknown".to_string());
    let project_path =
        non_blank_str(row.get("cwd")).or_else(|| non_blank_str(row.get("projectPath")));
    let is_sidechain = row
        .get("isSidechain")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    Some(UsageRecord {
        provider: ProviderId::Claude,
        session_id,
        response_id,
        timestamp,
        model,
        project_path,
        input_tokens,
        output_tokens,
        cache_read_tokens,
        cache_write_tokens,
        cache_write_long_tokens,
        service_tier: claude_service_tier(message, usage),
        turn_id: None,
        reconciled_mirror: None,
        is_main_copy: !is_sidechain,
    })
}

/// Read the tier that sets a Claude request's price: a non-standard `speed` (fast mode),
/// else `service_tier`, else the standard speed.
fn claude_service_tier(message: &Map<String, Value>, usage: &Map<String, Value>) -> Option<String> {
    let speed = non_blank_str(usage.get("speed")).or_else(|| non_blank_str(message.get("speed")));
    match speed {
        Some(speed) if speed != "standard" => Some(speed),
        standard => non_blank_str(usage.get("service_tier")).or(standard),
    }
}

fn parse_token_field(map: &Map<String, Value>, key: &str) -> Option<u64> {
    let Some(value) = map.get(key) else {
        return Some(0);
    };
    if value.is_boolean() {
        return None;
    }
    let count = value.as_u64()?;
    (count <= i64::MAX as u64).then_some(count)
}

fn non_blank_str(value: Option<&Value>) -> Option<String> {
    let s = value?.as_str()?.trim();
    (!s.is_empty()).then(|| s.to_string())
}

fn parse_rfc3339_utc(value: Option<&Value>) -> Option<DateTime<Utc>> {
    let raw = value?.as_str()?.trim();
    let parsed = DateTime::parse_from_rfc3339(raw).ok()?;
    Some(parsed.with_timezone(&Utc))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct CodexCounts {
    input: u64,
    cached: u64,
    output: u64,
    write: u64,
}

impl CodexCounts {
    fn is_consistent(self) -> bool {
        self.cached.saturating_add(self.write) <= self.input
    }
}

fn parse_codex_counts(usage: &Map<String, Value>) -> Option<CodexCounts> {
    let counts = CodexCounts {
        input: parse_token_field(usage, "input_tokens")?,
        cached: parse_token_field(usage, "cached_input_tokens")?,
        output: parse_token_field(usage, "output_tokens")?,
        write: parse_token_field(usage, "cache_creation_tokens")?,
    };
    counts.is_consistent().then_some(counts)
}

struct CodexContext {
    session: String,
    model: String,
    service_tier: Option<String>,
    turn: Option<String>,
    project_path: Option<String>,
    is_fork: bool,
}

impl CodexContext {
    fn new(fallback_session: &str) -> Self {
        Self {
            session: fallback_session.to_string(),
            model: "unknown".to_string(),
            service_tier: None,
            turn: None,
            project_path: None,
            is_fork: false,
        }
    }

    fn apply_context(
        &mut self,
        kind: &str,
        payload: Option<&Map<String, Value>>,
        fallback_session: &str,
    ) -> bool {
        let Some(payload) = payload else {
            return false;
        };
        if kind == "session_meta" {
            self.session =
                non_blank_str(payload.get("id")).unwrap_or_else(|| fallback_session.to_string());
            self.is_fork = has_truthy_field(payload.get("forked_from_id"))
                || has_truthy_field(payload.get("forked_from"));
            if let Some(cwd) = non_blank_str(payload.get("cwd")) {
                self.project_path = Some(cwd);
            }
            return true;
        }
        if kind == "turn_context" {
            self.model =
                non_blank_str(payload.get("model")).unwrap_or_else(|| "unknown".to_string());
            self.turn = non_blank_str(payload.get("turn_id"));
            if let Some(tier) = non_blank_str(payload.get("service_tier")) {
                self.service_tier = Some(tier);
            }
            if let Some(cwd) = non_blank_str(payload.get("cwd")) {
                self.project_path = Some(cwd);
            }
            return true;
        }
        if kind == "event_msg"
            && payload.get("type").and_then(Value::as_str) == Some("thread_settings_applied")
        {
            self.service_tier = payload
                .get("thread_settings")
                .and_then(Value::as_object)
                .and_then(|settings| non_blank_str(settings.get("service_tier")));
            return true;
        }
        false
    }

    fn build_record(
        &self,
        counts: CodexCounts,
        response_id: String,
        timestamp: DateTime<Utc>,
        model_override: Option<String>,
        owned: bool,
    ) -> UsageRecord {
        let uncached_input = counts
            .input
            .saturating_sub(counts.cached)
            .saturating_sub(counts.write);
        UsageRecord {
            provider: ProviderId::Codex,
            session_id: self.session.clone(),
            response_id,
            timestamp,
            model: model_override.unwrap_or_else(|| self.model.clone()),
            project_path: self.project_path.clone(),
            input_tokens: uncached_input,
            output_tokens: counts.output,
            cache_read_tokens: counts.cached,
            cache_write_tokens: counts.write,
            cache_write_long_tokens: 0,
            service_tier: self.service_tier.clone(),
            turn_id: self.turn.clone(),
            reconciled_mirror: None,
            is_main_copy: owned,
        }
    }
}

fn has_truthy_field(val: Option<&Value>) -> bool {
    match val {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => !s.trim().is_empty(),
        _ => true,
    }
}

enum CounterOutcome {
    Delta(String, CodexCounts),
    Skip,
    Invalid,
}

#[derive(Default)]
struct CodexCounter {
    previous: Option<CodexCounts>,
    epoch: u64,
    seen: HashSet<String>,
}

impl CodexCounter {
    fn delta(
        &mut self,
        info: &Map<String, Value>,
        ctx: &CodexContext,
        timestamp: DateTime<Utc>,
    ) -> CounterOutcome {
        let totals_raw = info.get("total_token_usage").and_then(Value::as_object);
        let last_raw = info.get("last_token_usage").and_then(Value::as_object);

        let totals = match totals_raw {
            Some(map) if !map.is_empty() => match parse_codex_counts(map) {
                Some(c) => Some(c),
                None => return CounterOutcome::Invalid,
            },
            _ => None,
        };
        let last = match last_raw {
            Some(map) if !map.is_empty() => match parse_codex_counts(map) {
                Some(c) => Some(c),
                None => return CounterOutcome::Invalid,
            },
            _ => None,
        };

        let (key, counts) = match totals {
            None => {
                let Some(last_counts) = last else {
                    return CounterOutcome::Skip;
                };
                let key = format!(
                    "last:{}:{}:{}:{},{},{},{}",
                    ctx.session,
                    ctx.turn.as_deref().unwrap_or(""),
                    timestamp.to_rfc3339(),
                    last_counts.input,
                    last_counts.cached,
                    last_counts.output,
                    last_counts.write
                );
                (key, last_counts)
            }
            Some(totals_counts) => {
                if self.previous == Some(totals_counts) {
                    return CounterOutcome::Skip;
                }
                let delta = match self.since_previous(totals_counts, last) {
                    Some(c) => c,
                    None => {
                        self.previous = Some(totals_counts);
                        return CounterOutcome::Invalid;
                    }
                };
                self.previous = Some(totals_counts);
                let key = format!(
                    "counter:{}:{}:{},{},{},{}",
                    ctx.session,
                    self.epoch,
                    totals_counts.input,
                    totals_counts.cached,
                    totals_counts.output,
                    totals_counts.write
                );
                (key, delta)
            }
        };

        if !self.seen.insert(key.clone()) {
            return CounterOutcome::Skip;
        }
        if !counts.is_consistent() {
            return CounterOutcome::Invalid;
        }
        CounterOutcome::Delta(key, counts)
    }

    fn since_previous(
        &mut self,
        totals: CodexCounts,
        last: Option<CodexCounts>,
    ) -> Option<CodexCounts> {
        let Some(prev) = self.previous else {
            return Some(totals);
        };
        if totals.input < prev.input
            || totals.cached < prev.cached
            || totals.output < prev.output
            || totals.write < prev.write
        {
            self.epoch += 1;
            return last;
        }
        Some(CodexCounts {
            input: totals.input - prev.input,
            cached: totals.cached - prev.cached,
            output: totals.output - prev.output,
            write: totals.write - prev.write,
        })
    }
}

/// What a counter row and its ledger mirror have in common: the turn and the token counts.
type MirrorKey = (Option<String>, u64, u64, u64, u64, u64);

fn mirror_key(rec: &UsageRecord) -> MirrorKey {
    (
        rec.turn_id.clone(),
        rec.input_tokens,
        rec.output_tokens,
        rec.cache_read_tokens,
        rec.cache_write_tokens,
        rec.cache_write_long_tokens,
    )
}

/// Remove each counter row that mirrors a ledger row of the same turn within five seconds,
/// one for one, and return the remaining rows followed by the ledger rows.
///
/// Ledger rows that already consumed a counter carry its `response_id` in `reconciled_mirror`:
/// any duplicate copy of that claimed counter from another file is dropped first, and those
/// ledger rows will not consume a second distinct counter.
fn reconcile_codex(legacy: Vec<UsageRecord>, mut owned: Vec<UsageRecord>) -> Vec<UsageRecord> {
    let claimed: HashSet<String> = owned
        .iter()
        .filter_map(|own| own.reconciled_mirror.clone())
        .collect();
    let legacy: Vec<UsageRecord> = legacy
        .into_iter()
        .filter(|rec| !claimed.contains(&rec.response_id))
        .collect();

    let mut candidates: HashMap<MirrorKey, Vec<usize>> = HashMap::new();
    for (idx, rec) in legacy.iter().enumerate() {
        candidates.entry(mirror_key(rec)).or_default().push(idx);
    }

    let mut removed = HashSet::new();
    for own in &mut owned {
        if own.reconciled_mirror.is_some() {
            continue;
        }
        let Some(indices) = candidates.get(&mirror_key(own)) else {
            continue;
        };
        for &idx in indices.iter().rev() {
            let diff_ms = (legacy[idx].timestamp - own.timestamp)
                .num_milliseconds()
                .abs();
            if !removed.contains(&idx) && diff_ms <= 5_000 {
                removed.insert(idx);
                own.reconciled_mirror = Some(legacy[idx].response_id.clone());
                break;
            }
        }
    }

    let mut result: Vec<UsageRecord> = legacy
        .into_iter()
        .enumerate()
        .filter_map(|(i, rec)| (!removed.contains(&i)).then_some(rec))
        .collect();
    result.extend(owned);
    result
}
