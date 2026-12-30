//! Decoder for the conversation databases of the Antigravity CLI (`agy`), which runs Gemini.
//!
//! One request can be saved more than once: as a generation row (it has the model) and as a
//! step row (it has the time). The request ids join the copies into one record.
//! The field numbers come from T3 Code's Antigravity usage reader.

use std::collections::{BTreeMap, HashMap};

use chrono::{DateTime, Utc};

use crate::models::{ProviderId, UsageRecord};
use crate::protobuf::{InvalidProtobuf, Message};

/// One database row: its index column and its protobuf blob.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexedBlob {
    pub index: i64,
    pub data: Vec<u8>,
}

/// The rows of one conversation database that hold token usage.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ConversationRows {
    pub generations: Vec<IndexedBlob>,
    pub steps: Vec<IndexedBlob>,
    pub trajectory: Option<Vec<u8>>,
}

/// Model number and name as saved in a row. Both can be missing (0 and empty).
#[derive(Debug, Clone, Default)]
struct SavedModel {
    id: u64,
    name: String,
}

/// One generation or step row: its model, its time, and its token counts.
struct UsageEntry<'a> {
    source: &'static str,
    index: i64,
    model: SavedModel,
    time: Option<DateTime<Utc>>,
    usages: Vec<Message<'a>>,
}

/// The joined copies of one request. `time` is empty until a copy names it.
struct JoinedRequest {
    record: UsageRecord,
    time: Option<DateTime<Utc>>,
}

/// Decode one conversation into one record for each request.
///
/// `file_time` is used for requests of a conversation that has no saved time.
pub fn parse_gemini_conversation(
    rows: &ConversationRows,
    session_id: &str,
    file_time: DateTime<Utc>,
) -> Result<Vec<UsageRecord>, InvalidProtobuf> {
    let trajectory = Message::parse(rows.trajectory.as_deref().unwrap_or_default())?;
    let fallback_time = timestamp(&trajectory.nested(2)?).unwrap_or(file_time);
    let project_path = project_path(&trajectory)?;

    let generations = rows
        .generations
        .iter()
        .map(parse_generation)
        .collect::<Result<Vec<_>, _>>()?;
    let generation_models: HashMap<i64, SavedModel> = generations
        .iter()
        .map(|entry| (entry.index, entry.model.clone()))
        .collect();
    let steps = rows
        .steps
        .iter()
        .map(parse_step)
        .collect::<Result<Vec<_>, _>>()?;

    let mut requests: Vec<JoinedRequest> = Vec::new();
    let mut request_of_key: HashMap<String, usize> = HashMap::new();
    for entry in generations.iter().chain(&steps) {
        for (usage_index, usage) in entry.usages.iter().enumerate() {
            let mut keys = request_keys(usage);
            if keys.is_empty() {
                keys.push(format!(
                    "antigravity:{session_id}:{}:{}:{usage_index}",
                    entry.source, entry.index
                ));
            }
            let mut record = usage_record(usage, session_id, &keys[0], fallback_time);
            if record.input_tokens
                + record.output_tokens
                + record.cache_read_tokens
                + record.cache_write_tokens
                == 0
            {
                continue;
            }
            record.model = entry_model_name(entry, usage.number(1), &generation_models);
            record.project_path.clone_from(&project_path);

            let known = keys.iter().find_map(|key| request_of_key.get(key).copied());
            let position = known.unwrap_or(requests.len());
            match requests.get_mut(position) {
                Some(request) => {
                    join_copy(&mut request.record, &record);
                    request.time = earliest(request.time, entry.time);
                }
                None => requests.push(JoinedRequest {
                    record,
                    time: entry.time,
                }),
            }
            for key in keys {
                request_of_key.entry(key).or_insert(position);
            }
        }
    }

    Ok(requests
        .into_iter()
        .map(|request| UsageRecord {
            timestamp: request.time.unwrap_or(fallback_time),
            ..request.record
        })
        .collect())
}

/// Join the copies of a request that is in more than one database, such as a backup.
pub fn merge_gemini_records(records: Vec<UsageRecord>) -> Vec<UsageRecord> {
    let mut by_request: BTreeMap<String, UsageRecord> = BTreeMap::new();
    for record in records {
        match by_request.get_mut(&record.response_id) {
            Some(kept) => {
                join_copy(kept, &record);
                kept.timestamp = kept.timestamp.min(record.timestamp);
            }
            None => {
                by_request.insert(record.response_id.clone(), record);
            }
        }
    }
    by_request.into_values().collect()
}

/// Read one `gen_metadata` blob. The metadata message is required.
fn parse_generation(row: &IndexedBlob) -> Result<UsageEntry<'_>, InvalidProtobuf> {
    let root = Message::parse(&row.data)?;
    let data = Message::parse(root.bytes(1).ok_or(InvalidProtobuf)?)?;
    Ok(UsageEntry {
        source: "generation",
        index: row.index,
        model: SavedModel {
            id: data.number(3),
            name: first_text(&data, [19, 21]),
        },
        time: timestamp(&data.nested(9)?.nested(4)?),
        usages: usage_messages(&data, 4, 17)?,
    })
}

/// Read one `steps.metadata` blob.
fn parse_step(row: &IndexedBlob) -> Result<UsageEntry<'_>, InvalidProtobuf> {
    let data = Message::parse(&row.data)?;
    let model = data.nested(24)?;
    Ok(UsageEntry {
        source: "step",
        index: row.index,
        model: SavedModel {
            id: model.number(1),
            name: first_text(&model, [12, 8]),
        },
        time: timestamp(&data.nested(8)?).or(timestamp(&data.nested(1)?)),
        usages: usage_messages(&data, 9, 28)?,
    })
}

/// Collect the usage message of a row and of each of its retries.
fn usage_messages<'a>(
    data: &Message<'a>,
    usage_field: u64,
    retry_field: u64,
) -> Result<Vec<Message<'a>>, InvalidProtobuf> {
    let mut usages = vec![data.nested(usage_field)?];
    for retry in data.repeated(retry_field) {
        usages.push(Message::parse(retry)?.nested(2)?);
    }
    Ok(usages)
}

/// Return the first of two text fields that is not empty.
fn first_text(message: &Message<'_>, fields: [u64; 2]) -> String {
    fields
        .into_iter()
        .map(|field| message.text(field))
        .find(|text| !text.is_empty())
        .unwrap_or_default()
}

/// Read a protobuf timestamp (seconds and nanoseconds). Zero means "not set".
fn timestamp(message: &Message<'_>) -> Option<DateTime<Utc>> {
    let seconds = i64::try_from(message.number(1)).ok().filter(|s| *s > 0)?;
    let nanos = u32::try_from(message.number(2)).unwrap_or(0);
    DateTime::from_timestamp(seconds, nanos)
}

/// Return the earlier of two optional times.
fn earliest(a: Option<DateTime<Utc>>, b: Option<DateTime<Utc>>) -> Option<DateTime<Utc>> {
    a.into_iter().chain(b).min()
}

/// Return the ids that name this request, best one first.
fn request_keys(usage: &Message<'_>) -> Vec<String> {
    [11, 12, 7]
        .into_iter()
        .map(|field| (field, usage.text(field)))
        .filter(|(_, id)| !id.is_empty())
        .map(|(field, id)| format!("antigravity:{field}:{id}"))
        .collect()
}

/// Read the token counts of one request.
fn usage_record(
    usage: &Message<'_>,
    session_id: &str,
    response_id: &str,
    timestamp: DateTime<Utc>,
) -> UsageRecord {
    let output_parts = usage.number(9).saturating_add(usage.number(10));
    UsageRecord {
        provider: ProviderId::Gemini,
        session_id: session_id.to_string(),
        response_id: response_id.to_string(),
        timestamp,
        model: String::new(),
        project_path: None,
        input_tokens: usage.number(2),
        output_tokens: usage.number(3).max(output_parts),
        cache_read_tokens: usage.number(5),
        cache_write_tokens: usage.number(4),
        cache_write_long_tokens: 0,
        service_tier: None,
        turn_id: None,
        reconciled_mirror: None,
        is_main_copy: true,
    }
}

/// Add what another copy of the same request knows: larger counts, a better model name, a project.
fn join_copy(kept: &mut UsageRecord, copy: &UsageRecord) {
    kept.input_tokens = kept.input_tokens.max(copy.input_tokens);
    kept.output_tokens = kept.output_tokens.max(copy.output_tokens);
    kept.cache_read_tokens = kept.cache_read_tokens.max(copy.cache_read_tokens);
    kept.cache_write_tokens = kept.cache_write_tokens.max(copy.cache_write_tokens);
    if model_name_quality(&copy.model) > model_name_quality(&kept.model) {
        kept.model.clone_from(&copy.model);
    }
    if kept.project_path.is_none() {
        kept.project_path.clone_from(&copy.project_path);
    }
}

/// Rank a model name: public name, then another name, then a placeholder.
fn model_name_quality(name: &str) -> u8 {
    if is_public_model_name(name) {
        2
    } else {
        u8::from(!name.starts_with("antigravity-"))
    }
}

/// Name the model of one usage. A row without a model takes it from the generation row with
/// the same index, if the model numbers agree.
fn entry_model_name(
    entry: &UsageEntry<'_>,
    usage_model_id: u64,
    generation_models: &HashMap<i64, SavedModel>,
) -> String {
    let row_has_model = entry.model.id != 0 || !entry.model.name.is_empty();
    let model = if row_has_model {
        &entry.model
    } else {
        generation_models
            .get(&entry.index)
            .filter(|model| usage_model_id == 0 || usage_model_id == model.id)
            .unwrap_or(&entry.model)
    };
    let id = if usage_model_id == 0 {
        model.id
    } else {
        usage_model_id
    };
    resolve_model_name(id, &model.name)
}

/// Choose the best name: a public name, the name of a known number, another name, the number.
fn resolve_model_name(id: u64, saved_name: &str) -> String {
    let name = normalize_model_name(saved_name);
    if is_public_model_name(&name) {
        return name;
    }
    if let Some(known) = known_model_name(id) {
        return known.to_string();
    }
    let is_internal_code = name.starts_with("model_") || name.starts_with("model-");
    if !name.is_empty() && !is_internal_code {
        return name;
    }
    match id {
        0 => "antigravity-unknown".to_string(),
        _ => format!("antigravity-model-{id}"),
    }
}

/// Change a display name such as `Gemini 3.8 Flash (High)` to `gemini-3.8-flash-high`.
fn normalize_model_name(saved_name: &str) -> String {
    let name = saved_name
        .to_lowercase()
        .replace(['(', ')'], " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join("-");
    if !name.starts_with("claude-") {
        return name;
    }
    let mut parts: Vec<&str> = name.split('-').collect();
    if parts.len() >= 3 && starts_with_digit(parts[1]) && is_claude_family(parts[2]) {
        parts.swap(1, 2);
    }
    parts.join("-").replace('.', "-")
}

/// Return true for a name that says which public model answered.
fn is_public_model_name(name: &str) -> bool {
    // These names are routes: the model behind them is known only by its number.
    let is_route = matches!(name, "gemini-3-flash-a" | "gemini-3-flash-b")
        || name.starts_with("gemini-3-flash-agent");
    if is_route {
        return false;
    }
    if let Some(version) = name.strip_prefix("gemini-") {
        return starts_with_digit(version);
    }
    if let Some((family, version)) = name
        .strip_prefix("claude-")
        .and_then(|rest| rest.split_once('-'))
    {
        return is_claude_family(family) && starts_with_digit(version);
    }
    name.starts_with("gpt-")
}

fn is_claude_family(word: &str) -> bool {
    matches!(word, "sonnet" | "opus" | "haiku")
}

fn starts_with_digit(text: &str) -> bool {
    text.starts_with(|c: char| c.is_ascii_digit())
}

/// Names of the model numbers that Antigravity saves.
fn known_model_name(id: u64) -> Option<&'static str> {
    Some(match id {
        246 => "gemini-2.5-pro",
        281 | 282 => "claude-sonnet-4",
        290 | 291 => "claude-opus-4",
        312 => "gemini-2.5-flash",
        313 | 329 => "gemini-2.5-flash-thinking",
        330 => "gemini-2.5-flash-lite",
        333 | 334 => "claude-sonnet-4-5",
        340 | 341 => "claude-haiku-4-5",
        342 => "gpt-oss-120b-medium",
        1016 | 1036 | 1037 => "gemini-3.1-pro",
        1018 | 1047 | 1084 => "gemini-3-flash-preview",
        1020 => "gemini-3.5-flash-medium",
        1021 => "gemini-3.1-flash-image",
        1026 => "claude-opus-4-6",
        1035 => "claude-sonnet-4-6",
        1050 => "gemini-3.1-flash-lite",
        1071 => "gemini-3.6-flash-high",
        1072 => "gemini-3.6-flash-medium",
        1073 => "gemini-3.6-flash-low",
        1132 | 1133 => "gemini-3.5-flash-high",
        1187 => "gemini-3.5-flash-extra-low",
        1196 | 1266 => "gemini-3.6-flash",
        1298 => "gemini-3.7-flash-high",
        1299 => "gemini-3.7-flash-medium",
        1300 => "gemini-3.7-flash-low",
        1301 => "gemini-3.7-flash-tiered",
        1318 => "gemini-3.8-flash-high",
        1319 => "gemini-3.8-flash-medium",
        1320 => "gemini-3.8-flash-low",
        1322 => "gemini-3.8-flash-tiered",
        1402 => "claude-opus-5-5",
        1417..=1419 => "gemini-4-argon",
        1427 | 1437 => "gemini-4-carbon",
        1525..=1527 => "gemini-4-hydrogen",
        1532 | 1533 => "gemini-4-neon",
        1537 => "gemini-pro-orchestrator-neon",
        1667 => "gemini-pro-orchestrator",
        1669 => "gemini-4-hydrogen-orchestrator",
        1681 => "gemini-pro-orchestrator-argon",
        _ => return None,
    })
}

/// Return the folder the conversation ran in, if it is a local folder.
fn project_path(trajectory: &Message<'_>) -> Result<Option<String>, InvalidProtobuf> {
    let mut uri = trajectory.text(7);
    if uri.is_empty() {
        uri = trajectory.nested(1)?.text(1);
    }
    Ok(file_uri_to_path(&uri))
}

/// Change a `file:` URI to a local path. Other URIs give `None`.
pub fn file_uri_to_path(uri: &str) -> Option<String> {
    let path = percent_decode(uri.strip_prefix("file://")?);
    let without_slash = path.strip_prefix('/').unwrap_or(&path);
    let mut chars = without_slash.chars();
    if let (Some(drive), Some(':')) = (chars.next(), chars.next())
        && drive.is_ascii_alphabetic()
    {
        let rest = chars.as_str().replace('/', "\\");
        return Some(format!("{}:{rest}", drive.to_ascii_uppercase()));
    }
    if path.starts_with('/') {
        return Some(path);
    }
    (!path.is_empty()).then(|| format!("\\\\{}", path.replace('/', "\\")))
}

/// Decode `%XX` parts. A `%` that is not followed by two hex digits stays as it is.
fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let hex_digit = |at: usize| bytes.get(at).and_then(|b| char::from(*b).to_digit(16));
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] == b'%'
            && let (Some(high), Some(low)) = (hex_digit(at + 1), hex_digit(at + 2))
        {
            decoded.push((high * 16 + low) as u8);
            at += 3;
        } else {
            decoded.push(bytes[at]);
            at += 1;
        }
    }
    String::from_utf8_lossy(&decoded).into_owned()
}
