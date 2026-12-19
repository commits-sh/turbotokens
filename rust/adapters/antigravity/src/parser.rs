use std::{
    collections::HashMap,
    fs,
    io::{BufRead, BufReader},
    path::Path,
    sync::Arc,
};

use jiff::tz::TimeZone as JiffTimeZone;
use serde::Deserialize;

use crate::{
    LoadedEntry, PricingMap, Result, TimestampMs, TokenUsageRaw, UsageEntry, UsageMessage,
    calculate_cost_for_usage_at, cli::CostMode, cli_error, format_date_tz,
    missing_pricing_model_for_candidates,
};

pub(super) const DEFAULT_MODEL: &str = "gemini-internal-model";
const PROVIDER_PREFIXES: [&str; 4] = ["google", "gemini", "vertex_ai", "openrouter/google"];
const API_PROVIDER_GOOGLE_VERTEX: u64 = 3;
pub(super) const API_PROVIDER_GOOGLE_GEMINI: u64 = 24;
const API_PROVIDER_GOOGLE_EVERGREEN: u64 = 30;

#[derive(Debug, Clone, PartialEq)]
pub(super) struct AntigravityUsageEvent {
    pub(super) timestamp: TimestampMs,
    timestamp_text: String,
    pub(super) session_id: String,
    pub(super) model: String,
    pub(super) provider: Option<u64>,
    pub(super) input_tokens: u64,
    pub(super) output_tokens: u64,
    pub(super) cache_creation_tokens: u64,
    pub(super) cache_read_tokens: u64,
    reasoning_tokens: u64,
    pub(super) total_output_tokens: u64,
    total_tokens: u64,
    message_id: Option<String>,
    pub(super) identities: Vec<String>,
    pub(super) timestamp_rank: u8,
    message_id_rank: u8,
}

#[derive(Debug, Default)]
struct GeneratorMetadata {
    model: Option<String>,
    model_id: Option<u64>,
    usage: Option<ModelUsage>,
    retry_usages: Vec<ModelUsage>,
    timestamp: Option<TimestampMs>,
}

#[derive(Debug, Default)]
struct StepMetadata {
    model: Option<String>,
    model_id: Option<u64>,
    provider: Option<u64>,
    usage: Option<ModelUsage>,
    retry_usages: Vec<ModelUsage>,
    timestamp: Option<TimestampMs>,
}

#[derive(Debug, Default)]
struct ModelUsage {
    model_id: Option<u64>,
    input_tokens: u64,
    total_output_tokens: u64,
    cache_creation_tokens: u64,
    cache_read_tokens: u64,
    reasoning_tokens: u64,
    visible_output_tokens: u64,
    provider: Option<u64>,
    message_id: Option<String>,
    response_id: Option<String>,
    provider_assigned_message_id: Option<String>,
}

impl ModelUsage {
    fn is_token_bearing(&self) -> bool {
        self.input_tokens > 0
            || self.total_output_tokens > 0
            || self.cache_creation_tokens > 0
            || self.cache_read_tokens > 0
            || self.reasoning_tokens > 0
            || self.visible_output_tokens > 0
    }

    fn identity_keys(&self) -> Vec<String> {
        [
            self.response_id
                .as_deref()
                .filter(|value| !value.is_empty())
                .map(|value| format!("response:{value}")),
            self.provider_assigned_message_id
                .as_deref()
                .filter(|value| !value.is_empty())
                .map(|value| format!("provider:{value}")),
            self.message_id
                .as_deref()
                .filter(|value| !value.is_empty())
                .map(|value| format!("message:{value}")),
        ]
        .into_iter()
        .flatten()
        .collect()
    }

    fn preferred_message_id(&self) -> (Option<String>, u8) {
        if let Some(value) = self
            .response_id
            .as_deref()
            .filter(|value| !value.is_empty())
        {
            return (Some(value.to_string()), 3);
        }
        if let Some(value) = self
            .provider_assigned_message_id
            .as_deref()
            .filter(|value| !value.is_empty())
        {
            return (Some(value.to_string()), 2);
        }
        (
            self.message_id
                .as_deref()
                .filter(|value| !value.is_empty())
                .map(ToString::to_string),
            1,
        )
    }
}

#[derive(Clone, Copy)]
enum ProtoValue<'a> {
    Varint(u64),
    Fixed64,
    Bytes(&'a [u8]),
    Fixed32,
}

#[derive(Clone, Copy)]
struct ProtoField<'a> {
    number: u32,
    value: ProtoValue<'a>,
}

type ProtoResult<T> = std::result::Result<T, &'static str>;

fn open_usage_snapshot(path: &Path) -> Result<sqlite::Connection> {
    let connection =
        sqlite::Connection::open_with_flags(path, sqlite::OpenFlags::new().with_read_only())
            .map_err(|error| {
                cli_error(format!(
                    "Failed to open Antigravity database '{}': {error}",
                    path.display()
                ))
            })?;
    // Keep timestamps, model IDs and usage on the same committed version even
    // if Antigravity updates multiple tables between queries. Closing this
    // read-only connection releases the snapshot on success and error.
    connection.execute("BEGIN DEFERRED").map_err(|error| {
        cli_error(format!(
            "Failed to start a read transaction on Antigravity database '{}': {error}",
            path.display()
        ))
    })?;
    Ok(connection)
}

/// Full reports must include every database. Give a writer a short chance
/// to finish saving before failing the report. Live and statusline readers
/// keep their immediate best-effort reads even across many locked files.
pub(super) fn parse_sqlite_report(path: &Path) -> Result<Vec<AntigravityUsageEvent>> {
    let mut connection = open_usage_snapshot(path)?;
    connection.set_busy_timeout(500).map_err(|error| {
        cli_error(format!(
            "Failed to set a read timeout for Antigravity database '{}': {error}",
            path.display()
        ))
    })?;
    parse_snapshot(path, connection)
}

pub(super) fn parse_sqlite_file(path: &Path) -> Result<Vec<AntigravityUsageEvent>> {
    parse_snapshot(path, open_usage_snapshot(path)?)
}

/// Parses one Antigravity conversation database in ascending generation order.
fn parse_snapshot(
    path: &Path,
    connection: sqlite::Connection,
) -> Result<Vec<AntigravityUsageEvent>> {
    let session_id = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("unknown")
        .to_string();
    let trajectory_timestamp = read_trajectory_timestamp(&connection, path)?;
    // The first read above may have waited for a save. Use the file time
    // after that wait so newly committed rows do not inherit the old date.
    let fallback_timestamp = file_modified_timestamp(path);
    let generation_rows = read_generation_rows(&connection, path)?;
    let step_rows = read_step_rows(&connection, path)?;
    drop(connection);
    let model_id_names = build_model_id_map(&generation_rows, &step_rows);
    let generation_model = generation_rows.iter().rev().find_map(|(_, metadata)| {
        db_row_model(
            metadata.model.as_deref(),
            metadata.model_id,
            metadata.usage.as_ref(),
            &model_id_names,
        )
    });

    let mut events = Vec::new();
    let mut identity_timestamps = HashMap::new();
    for (_idx, metadata) in step_rows {
        let model = db_row_model(
            metadata.model.as_deref(),
            metadata.model_id,
            metadata.usage.as_ref(),
            &model_id_names,
        )
        .or_else(|| generation_model.clone());
        let timestamp = metadata.timestamp.map(|timestamp| (timestamp, 3));
        if let Some(usage) = metadata.usage {
            append_usage_event(
                &mut events,
                &mut identity_timestamps,
                usage,
                EventContext {
                    model: model.as_deref(),
                    row_model_id: metadata.model_id,
                    model_id_names: &model_id_names,
                    provider: metadata.provider,
                    timestamp,
                    trajectory_timestamp,
                    fallback_timestamp,
                    session_id: &session_id,
                },
            );
        }
        for usage in metadata.retry_usages {
            append_usage_event(
                &mut events,
                &mut identity_timestamps,
                usage,
                EventContext {
                    model: model.as_deref(),
                    row_model_id: metadata.model_id,
                    model_id_names: &model_id_names,
                    provider: metadata.provider,
                    timestamp,
                    trajectory_timestamp,
                    fallback_timestamp,
                    session_id: &session_id,
                },
            );
        }
    }

    let mut current_model: Option<String> = None;
    for (_idx, metadata) in generation_rows {
        if let Some(model) = db_row_model(
            metadata.model.as_deref(),
            metadata.model_id,
            metadata.usage.as_ref(),
            &model_id_names,
        ) {
            current_model = Some(model);
        }
        let model = current_model.clone();
        if let Some(usage) = metadata.usage {
            append_usage_event(
                &mut events,
                &mut identity_timestamps,
                usage,
                EventContext {
                    model: model.as_deref(),
                    row_model_id: metadata.model_id,
                    model_id_names: &model_id_names,
                    provider: None,
                    timestamp: metadata.timestamp.map(|timestamp| (timestamp, 3)),
                    trajectory_timestamp,
                    fallback_timestamp,
                    session_id: &session_id,
                },
            );
        }
        for usage in metadata.retry_usages {
            append_usage_event(
                &mut events,
                &mut identity_timestamps,
                usage,
                EventContext {
                    model: model.as_deref(),
                    row_model_id: metadata.model_id,
                    model_id_names: &model_id_names,
                    provider: None,
                    timestamp: metadata.timestamp.map(|timestamp| (timestamp, 3)),
                    trajectory_timestamp,
                    fallback_timestamp,
                    session_id: &session_id,
                },
            );
        }
    }

    // Only an exact response can supersede a known numeric fallback. Read
    // the sibling once, and never import its counters a second time.
    if events
        .iter()
        .any(|event| is_unresolved_model_name(&event.model))
    {
        let labels = read_sibling_transcript_models(path, &session_id).unwrap_or_default();
        for event in &mut events {
            if !is_unresolved_model_name(&event.model) {
                continue;
            }
            if let Some(model) = event
                .identities
                .iter()
                .filter_map(|key| key.split_once(':'))
                .find_map(|(_, id)| labels.by_id.get(id))
            {
                event.model.clone_from(model);
            } else if let Some(model) = placeholder_fallback(&event.model) {
                event.model = model;
            } else if let Some(model) = &labels.unambiguous {
                event.model.clone_from(model);
            }
        }
    }
    Ok(events)
}

fn build_model_id_map(
    generation_rows: &[(i64, GeneratorMetadata)],
    step_rows: &[(i64, StepMetadata)],
) -> HashMap<u64, String> {
    let mut map = HashMap::new();
    for (_, metadata) in generation_rows {
        let Some(model_id) = metadata
            .model_id
            .or_else(|| metadata.usage.as_ref()?.model_id)
        else {
            continue;
        };
        if let Some(model) = metadata
            .model
            .as_deref()
            .filter(|raw| !is_unresolved_model_name(raw.trim()))
            .and_then(normalize_antigravity_model)
            .filter(|model| !is_unresolved_model_name(model))
        {
            map.insert(model_id, model);
        }
    }
    for (_, metadata) in step_rows {
        let Some(model_id) = metadata
            .model_id
            .or_else(|| metadata.usage.as_ref()?.model_id)
        else {
            continue;
        };
        if let Some(model) = metadata
            .model
            .as_deref()
            .filter(|raw| !is_unresolved_model_name(raw.trim()))
            .and_then(normalize_antigravity_model)
            .filter(|model| !is_unresolved_model_name(model))
        {
            map.entry(model_id).or_insert(model);
        }
    }
    map
}

// Keep unresolved IDs intact until the exact turn and the conversation's
// label map have both been checked. Only absent labels inherit context.
fn db_row_model(
    raw: Option<&str>,
    model_id: Option<u64>,
    usage: Option<&ModelUsage>,
    names: &HashMap<u64, String>,
) -> Option<String> {
    let raw = raw.map(str::trim);
    let id = model_id
        .or_else(|| raw.and_then(parse_placeholder_model_id))
        .or_else(|| usage?.model_id);
    if let Some(label) = raw
        .filter(|label| !is_unresolved_model_name(label))
        .and_then(normalize_antigravity_model)
    {
        return Some(label);
    }
    id.map(|id| {
        names
            .get(&id)
            .cloned()
            .unwrap_or_else(|| model_name_from_id(id))
    })
    .or_else(|| raw.and_then(normalize_antigravity_model))
}

fn resolve_model_id(model_id: u64, model_id_names: &HashMap<u64, String>) -> Option<String> {
    if let Some(name) = model_id_names.get(&model_id) {
        return Some(name.clone());
    }
    normalize_antigravity_model(&model_name_from_id(model_id))
}

pub(super) fn is_unresolved_model_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower == DEFAULT_MODEL
        || lower.starts_with("model_placeholder_")
        || lower.starts_with("antigravity-model-")
}

/// Per-DB dynamic model-id map and fallback concrete model extracted from a
/// conversation SQLite database, shared with `live` and transcript parsing so
/// placeholder model ids and missing `model` fields resolve identically to DB
/// report loading.
#[derive(Debug, Default)]
pub(super) struct DbModelResolver {
    model_id_names: HashMap<u64, String>,
    fallback_model: Option<String>,
}

impl DbModelResolver {
    pub(super) fn from_db(path: &Path) -> Option<Self> {
        let connection = open_usage_snapshot(path).ok()?;
        let generation_rows = read_generation_rows(&connection, path).ok()?;
        let step_rows = read_step_rows(&connection, path).unwrap_or_default();
        drop(connection);
        let model_id_names = build_model_id_map(&generation_rows, &step_rows);
        let fallback_model = generation_rows
            .iter()
            .rev()
            .find_map(|(_, metadata)| {
                db_row_model(
                    metadata.model.as_deref(),
                    metadata.model_id,
                    metadata.usage.as_ref(),
                    &model_id_names,
                )
            })
            .or_else(|| {
                step_rows.iter().rev().find_map(|(_, metadata)| {
                    db_row_model(
                        metadata.model.as_deref(),
                        metadata.model_id,
                        metadata.usage.as_ref(),
                        &model_id_names,
                    )
                })
            })
            .and_then(|raw| normalize_antigravity_model(&raw));
        Some(Self {
            model_id_names,
            fallback_model,
        })
    }

    pub(super) fn resolve(&self, normalized_model: Option<&str>) -> Option<String> {
        if let Some(model) = normalized_model {
            if !is_unresolved_model_name(model) {
                return Some(model.to_string());
            }
            if let Some(model_id) = parse_placeholder_model_id(model) {
                return resolve_model_id(model_id, &self.model_id_names);
            }
        }
        self.fallback_model.clone()
    }
}

fn parse_placeholder_model_id(model: &str) -> Option<u64> {
    let lower = model.split('(').next()?.trim().to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("model_placeholder_m") {
        return rest.parse::<u64>().ok().map(|n| n.saturating_add(1_000));
    }
    if let Some(rest) = lower.strip_prefix("antigravity-model-") {
        return rest.parse::<u64>().ok();
    }
    None
}

#[derive(Debug, Deserialize)]
struct RawTranscriptLine {
    #[serde(rename = "type")]
    kind: Option<String>,
    step_index: Option<u64>,
    created_at: Option<String>,
    timestamp: Option<String>,
    model: Option<String>,
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cache_read_tokens: Option<u64>,
    cache_read_input_tokens: Option<u64>,
    cache_write_tokens: Option<u64>,
    cache_creation_input_tokens: Option<u64>,
    cache_creation_tokens: Option<u64>,
    response_id: Option<String>,
    message_id: Option<String>,
}

#[derive(Debug, Clone)]
pub(super) struct TranscriptUsageLine {
    pub(super) kind: String,
    pub(super) step_index: Option<u64>,
    pub(super) timed: bool,
    pub(super) timestamp: TimestampMs,
    pub(super) model: Option<String>,
    pub(super) input_tokens: u64,
    pub(super) output_tokens: u64,
    pub(super) cache_creation_tokens: u64,
    pub(super) cache_read_tokens: u64,
    pub(super) message_id: Option<String>,
}

/// Parses one JSONL line from an Antigravity `transcript.jsonl` file.
/// Returns `Some` only for token-bearing `PLANNER_RESPONSE` or `CHECKPOINT` lines.
pub(super) fn parse_transcript_line(
    line: &[u8],
    fallback_timestamp: TimestampMs,
) -> Option<TranscriptUsageLine> {
    if !line
        .windows(b"PLANNER_RESPONSE".len())
        .any(|w| w == b"PLANNER_RESPONSE")
        && !line
            .windows(b"CHECKPOINT".len())
            .any(|w| w == b"CHECKPOINT")
    {
        return None;
    }
    let parsed = serde_json::from_slice::<RawTranscriptLine>(line).ok()?;
    let kind = parsed.kind?;
    if !matches!(kind.as_str(), "PLANNER_RESPONSE" | "CHECKPOINT") {
        return None;
    }
    let input_tokens = parsed.input_tokens.unwrap_or(0);
    let output_tokens = parsed.output_tokens.unwrap_or(0);
    let cache_creation_tokens = parsed
        .cache_write_tokens
        .or(parsed.cache_creation_input_tokens)
        .or(parsed.cache_creation_tokens)
        .unwrap_or(0);
    let cache_read_tokens = parsed
        .cache_read_tokens
        .or(parsed.cache_read_input_tokens)
        .unwrap_or(0);
    if input_tokens == 0
        && output_tokens == 0
        && cache_creation_tokens == 0
        && cache_read_tokens == 0
    {
        return None;
    }
    let timestamp = parsed
        .created_at
        .as_deref()
        .and_then(crate::parse_ts_timestamp)
        .or_else(|| {
            parsed
                .timestamp
                .as_deref()
                .and_then(crate::parse_ts_timestamp)
        });
    let timed = timestamp.is_some();
    let timestamp = timestamp.unwrap_or(fallback_timestamp);
    // Keep the ID available to the sibling DB resolver before applying
    // the static table. Both live and historical paths share this parser.
    let model = parsed.model.as_deref().and_then(|raw| {
        if parse_placeholder_model_id(raw.trim()).is_some() {
            Some(raw.split('(').next()?.trim().to_ascii_lowercase())
        } else {
            normalize_antigravity_model(raw)
        }
    });
    let message_id = parsed
        .response_id
        .filter(|value| !value.is_empty())
        .or_else(|| parsed.message_id.filter(|value| !value.is_empty()));
    Some(TranscriptUsageLine {
        kind,
        step_index: parsed.step_index,
        timed,
        timestamp,
        model,
        input_tokens,
        output_tokens,
        cache_creation_tokens,
        cache_read_tokens,
        message_id,
    })
}

/// A backup may have the same step as a newer export but no response ID.
/// Bind that weak step key to only the first explicit ID. Two distinct
/// response IDs must never collapse just because their counts are equal.
#[derive(Default)]
pub(super) struct TranscriptKeys {
    steps: HashMap<String, String>,
}

impl TranscriptKeys {
    pub(super) fn resolve(&mut self, session: &str, line: &TranscriptUsageLine) -> Option<String> {
        let id = line
            .message_id
            .as_deref()
            .map(|id| format!("transcript-id:{id}"));
        let Some(step) = line.step_index else {
            return id;
        };
        let weak = format!(
            "transcript-step:{session}:{step}:{}:{}:{}:{}:{}",
            line.kind,
            line.input_tokens,
            line.cache_creation_tokens,
            line.cache_read_tokens,
            line.output_tokens
        );
        // The strong response keys are added independently below. Always return
        // the *current* weak key as well when it belongs to this response. A
        // revision may be the missing link between two already imported copies.
        if let Some(id) = id {
            let owner = self.steps.entry(weak.clone()).or_insert_with(|| id.clone());
            if owner != &id {
                return Some(id);
            }
        }
        Some(weak)
    }
}

pub(super) fn parse_transcript_file(
    path: &Path,
    keys: &mut TranscriptKeys,
) -> Result<Vec<AntigravityUsageEvent>> {
    let bytes = fs::read(path)?;
    let session_id = super::paths::transcript_session_id(path);
    let fallback_timestamp = file_modified_timestamp(path);
    let mut db_resolver: Option<Option<DbModelResolver>> = None;
    let mut last_model: Option<String> = None;
    let mut events = Vec::new();
    let mut anonymous = HashMap::<String, usize>::new();
    for line in crate::fast::byte_lines(&bytes) {
        let Some(usage) = parse_transcript_line(line, fallback_timestamp) else {
            continue;
        };
        let model = resolve_transcript_line_model(
            path,
            usage.model.as_deref(),
            &mut last_model,
            &mut db_resolver,
        );
        events.push(transcript_event(
            &session_id,
            model,
            usage,
            keys,
            &mut anonymous,
        ));
    }
    Ok(events)
}

pub(super) fn transcript_event(
    session_id: &str,
    model: String,
    usage: TranscriptUsageLine,
    keys: &mut TranscriptKeys,
    anonymous: &mut HashMap<String, usize>,
) -> AntigravityUsageEvent {
    let provider = infer_provider_for_model(&model);
    let total_tokens = usage
        .input_tokens
        .saturating_add(usage.cache_creation_tokens)
        .saturating_add(usage.cache_read_tokens)
        .saturating_add(usage.output_tokens);
    let mut identities = Vec::new();
    if let Some(identity) = keys.resolve(session_id, &usage) {
        identities.push(identity);
    } else {
        let key = format!(
            "transcript-anon:{session_id}:{}:{}:{}:{}:{}:{}",
            if usage.timed {
                usage.timestamp.as_millis()
            } else {
                0
            },
            usage.kind,
            usage.input_tokens,
            usage.cache_creation_tokens,
            usage.cache_read_tokens,
            usage.output_tokens
        );
        let count = anonymous.entry(key.clone()).or_default();
        *count += 1;
        identities.push(format!("{key}:{count}"));
    }
    if let Some(id) = &usage.message_id {
        identities.extend([
            format!("response:{id}"),
            format!("message:{id}"),
            format!("provider:{id}"),
        ]);
    }
    AntigravityUsageEvent {
        timestamp: usage.timestamp,
        timestamp_text: crate::format_rfc3339_millis(usage.timestamp),
        session_id: session_id.to_string(),
        model,
        provider,
        input_tokens: usage.input_tokens,
        output_tokens: usage.output_tokens,
        cache_creation_tokens: usage.cache_creation_tokens,
        cache_read_tokens: usage.cache_read_tokens,
        reasoning_tokens: 0,
        total_output_tokens: usage.output_tokens,
        total_tokens,
        message_id: usage.message_id,
        identities,
        timestamp_rank: if usage.timed { 3 } else { 0 },
        message_id_rank: 1,
    }
}

fn resolve_transcript_line_model(
    transcript_path: &Path,
    line_model: Option<&str>,
    last_model: &mut Option<String>,
    db_resolver: &mut Option<Option<DbModelResolver>>,
) -> String {
    if let Some(model) = line_model
        && !is_unresolved_model_name(model)
    {
        *last_model = Some(model.to_string());
        return model.to_string();
    }
    if line_model.is_none()
        && let Some(previous) = last_model.as_deref()
    {
        return previous.to_string();
    }
    let resolver = db_resolver.get_or_insert_with(|| {
        super::paths::sibling_db_path_for_transcript(transcript_path)
            .and_then(|db_path| DbModelResolver::from_db(&db_path))
    });
    if let Some(resolved) = resolver
        .as_ref()
        .and_then(|resolver| resolver.resolve(line_model))
    {
        *last_model = Some(resolved.clone());
        return resolved;
    }
    let model = line_model
        .and_then(placeholder_fallback)
        .unwrap_or_else(|| line_model.unwrap_or(DEFAULT_MODEL).to_string());
    *last_model = Some(model.clone());
    model
}

pub(super) fn placeholder_fallback(model: &str) -> Option<String> {
    let id = parse_placeholder_model_id(model)?;
    normalize_antigravity_model(&model_name_from_id(id))
        .filter(|name| !is_unresolved_model_name(name))
}

pub(super) fn infer_provider_for_model(model: &str) -> Option<u64> {
    let lower = model.to_ascii_lowercase();
    (lower.starts_with("gemini-") || lower.starts_with("gemma-"))
        .then_some(API_PROVIDER_GOOGLE_GEMINI)
}

#[derive(Default)]
struct TranscriptModels {
    by_id: HashMap<String, String>,
    unambiguous: Option<String>,
}

fn read_sibling_transcript_models(db_path: &Path, session_id: &str) -> Option<TranscriptModels> {
    let conversations_dir = db_path.parent()?;
    if conversations_dir.file_name() != Some(std::ffi::OsStr::new("conversations")) {
        return None;
    }
    let transcript_path = conversations_dir
        .parent()?
        .join("brain")
        .join(session_id)
        .join(".system_generated")
        .join("logs")
        .join("transcript.jsonl");
    let file = fs::File::open(&transcript_path).ok()?;
    let reader = BufReader::new(file);
    let mut labels = TranscriptModels::default();
    let mut mixed = false;
    for line in reader.lines().map_while(std::result::Result::ok) {
        if !line.contains("\"model\"") {
            continue;
        }
        let Ok(row) = serde_json::from_str::<RawTranscriptLine>(&line) else {
            continue;
        };
        if !matches!(row.kind.as_deref(), Some("PLANNER_RESPONSE" | "CHECKPOINT")) {
            continue;
        }
        let Some(raw) = row.model.as_deref() else {
            continue;
        };
        if is_unresolved_model_name(raw.trim()) {
            mixed = true;
            continue;
        }
        let Some(model) = normalize_antigravity_model(raw) else {
            continue;
        };
        if labels
            .unambiguous
            .as_ref()
            .is_some_and(|name| name != &model)
        {
            mixed = true;
        }
        labels.unambiguous = Some(model.clone());
        for id in [row.response_id, row.message_id]
            .into_iter()
            .flatten()
            .filter(|id| !id.is_empty())
        {
            labels.by_id.insert(id, model.clone());
        }
    }
    // Legacy transcripts without response IDs can only supply a single
    // session label. An identified parent cannot label a different retry.
    if mixed || !labels.by_id.is_empty() {
        labels.unambiguous = None;
    }
    Some(labels)
}

fn read_generation_rows(
    connection: &sqlite::Connection,
    path: &Path,
) -> Result<Vec<(i64, GeneratorMetadata)>> {
    let mut statement = connection
        .prepare("SELECT idx, data FROM gen_metadata ORDER BY idx ASC")
        .map_err(|error| {
            cli_error(format!(
                "Failed to query Antigravity database '{}': {error}",
                path.display()
            ))
        })?;
    let mut rows = Vec::new();
    while let sqlite::State::Row = statement.next().map_err(|error| {
        cli_error(format!(
            "Failed to iterate Antigravity database '{}': {error}",
            path.display()
        ))
    })? {
        let idx = statement.read::<i64, _>(0).map_err(|error| {
            cli_error(format!(
                "Failed to read Antigravity row index in '{}': {error}",
                path.display()
            ))
        })?;
        let blob = statement.read::<Vec<u8>, _>(1).map_err(|error| {
            cli_error(format!(
                "Failed to read Antigravity metadata row {idx} in '{}': {error}",
                path.display()
            ))
        })?;
        let metadata = parse_generator_metadata(&blob).map_err(|error| {
            cli_error(format!(
                "Failed to parse Antigravity metadata row {idx} in '{}': {error}",
                path.display()
            ))
        })?;
        rows.push((idx, metadata));
    }
    Ok(rows)
}

fn read_step_rows(
    connection: &sqlite::Connection,
    path: &Path,
) -> Result<Vec<(i64, StepMetadata)>> {
    if !table_exists(connection, "steps", path)? {
        return Ok(Vec::new());
    }
    let mut statement = connection
        .prepare(
            "SELECT idx, metadata FROM steps \
             WHERE metadata IS NOT NULL ORDER BY idx ASC",
        )
        .map_err(|error| {
            cli_error(format!(
                "Failed to query Antigravity steps in '{}': {error}",
                path.display()
            ))
        })?;
    let mut rows = Vec::new();
    while let sqlite::State::Row = statement.next().map_err(|error| {
        cli_error(format!(
            "Failed to iterate Antigravity steps in '{}': {error}",
            path.display()
        ))
    })? {
        let idx = statement.read::<i64, _>(0).map_err(|error| {
            cli_error(format!(
                "Failed to read Antigravity step index in '{}': {error}",
                path.display()
            ))
        })?;
        let blob = statement.read::<Vec<u8>, _>(1).map_err(|error| {
            cli_error(format!(
                "Failed to read Antigravity step metadata {idx} in '{}': {error}",
                path.display()
            ))
        })?;
        let metadata = parse_step_metadata(&blob).map_err(|error| {
            cli_error(format!(
                "Failed to parse Antigravity step metadata row {idx} in '{}': {error}",
                path.display()
            ))
        })?;
        rows.push((idx, metadata));
    }
    Ok(rows)
}

fn read_trajectory_timestamp(
    connection: &sqlite::Connection,
    path: &Path,
) -> Result<Option<TimestampMs>> {
    if !table_exists(connection, "trajectory_metadata_blob", path)? {
        return Ok(None);
    }
    let mut statement = connection
        .prepare("SELECT data FROM trajectory_metadata_blob ORDER BY rowid ASC")
        .map_err(|error| {
            cli_error(format!(
                "Failed to query Antigravity trajectory metadata in '{}': {error}",
                path.display()
            ))
        })?;
    let mut timestamp = None;
    while let sqlite::State::Row = statement.next().map_err(|error| {
        cli_error(format!(
            "Failed to iterate Antigravity trajectory metadata in '{}': {error}",
            path.display()
        ))
    })? {
        let blob = statement.read::<Vec<u8>, _>(0).map_err(|error| {
            cli_error(format!(
                "Failed to read Antigravity trajectory metadata in '{}': {error}",
                path.display()
            ))
        })?;
        let candidate = parse_trajectory_timestamp(&blob).map_err(|error| {
            cli_error(format!(
                "Failed to parse Antigravity trajectory metadata in '{}': {error}",
                path.display()
            ))
        })?;
        if timestamp.is_none() {
            timestamp = candidate;
        }
    }
    Ok(timestamp)
}

fn table_exists(connection: &sqlite::Connection, table: &str, path: &Path) -> Result<bool> {
    let mut statement = connection
        .prepare("SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1 LIMIT 1")
        .map_err(|error| {
            cli_error(format!(
                "Failed to inspect Antigravity database '{}': {error}",
                path.display()
            ))
        })?;
    statement.bind((1, table)).map_err(|error| {
        cli_error(format!(
            "Failed to inspect Antigravity database '{}': {error}",
            path.display()
        ))
    })?;
    Ok(matches!(
        statement.next().map_err(|error| {
            cli_error(format!(
                "Failed to inspect Antigravity database '{}': {error}",
                path.display()
            ))
        })?,
        sqlite::State::Row
    ))
}

#[derive(Clone, Copy)]
struct EventContext<'a> {
    model: Option<&'a str>,
    row_model_id: Option<u64>,
    model_id_names: &'a HashMap<u64, String>,
    provider: Option<u64>,
    timestamp: Option<(TimestampMs, u8)>,
    trajectory_timestamp: Option<TimestampMs>,
    fallback_timestamp: TimestampMs,
    session_id: &'a str,
}

fn append_usage_event(
    events: &mut Vec<AntigravityUsageEvent>,
    identity_timestamps: &mut HashMap<String, (TimestampMs, u8)>,
    usage: ModelUsage,
    context: EventContext<'_>,
) {
    if !usage.is_token_bearing() {
        return;
    }
    let (timestamp, timestamp_rank) = context
        .timestamp
        .or_else(|| {
            usage
                .identity_keys()
                .into_iter()
                .find_map(|identity| identity_timestamps.get(&identity).copied())
        })
        .or_else(|| context.trajectory_timestamp.map(|timestamp| (timestamp, 1)))
        .unwrap_or((context.fallback_timestamp, 0));
    let total_output_tokens = usage.total_output_tokens.max(
        usage
            .visible_output_tokens
            .saturating_add(usage.reasoning_tokens),
    );
    let output_tokens = usage
        .visible_output_tokens
        .max(total_output_tokens.saturating_sub(usage.reasoning_tokens));
    let reasoning_tokens = usage
        .reasoning_tokens
        .max(total_output_tokens.saturating_sub(output_tokens));
    // A retry can have a different ID from its parent. Do not substitute
    // the parent model for an explicit, unresolved ID on the retry.
    let model = match usage.model_id {
        Some(id) => context
            .model_id_names
            .get(&id)
            .cloned()
            .or_else(|| {
                (context.row_model_id == Some(id))
                    .then_some(context.model)
                    .flatten()
                    .map(str::to_string)
            })
            .unwrap_or_else(|| model_name_from_id(id)),
        None => context.model.unwrap_or(DEFAULT_MODEL).to_string(),
    };
    let provider = usage.provider.or(context.provider);
    let (message_id, message_id_rank) = usage.preferred_message_id();
    let identities = usage.identity_keys();
    let timestamp_value = timestamp;
    for identity in &identities {
        let should_update =
            identity_timestamps
                .get(identity)
                .is_none_or(|(old_timestamp, old_rank)| {
                    timestamp_rank > *old_rank
                        || (timestamp_rank == *old_rank && timestamp_value < *old_timestamp)
                });
        if should_update {
            identity_timestamps.insert(identity.clone(), (timestamp_value, timestamp_rank));
        }
    }
    events.push(AntigravityUsageEvent {
        timestamp,
        timestamp_text: crate::format_rfc3339_millis(timestamp),
        session_id: context.session_id.to_string(),
        model,
        provider,
        input_tokens: usage.input_tokens,
        output_tokens,
        cache_creation_tokens: usage.cache_creation_tokens,
        cache_read_tokens: usage.cache_read_tokens,
        reasoning_tokens,
        total_output_tokens,
        total_tokens: usage
            .input_tokens
            .saturating_add(usage.cache_creation_tokens)
            .saturating_add(usage.cache_read_tokens)
            .saturating_add(total_output_tokens),
        message_id,
        identities,
        timestamp_rank,
        message_id_rank,
    });
}

pub(super) fn merge_usage_event(
    target: &mut AntigravityUsageEvent,
    duplicate: AntigravityUsageEvent,
) {
    target.input_tokens = target.input_tokens.max(duplicate.input_tokens);
    // Transcript output already includes reasoning. A matching SQLite
    // record splits it out. Do not add reasoning twice when the two meet.
    let transcript =
        |e: &AntigravityUsageEvent| e.identities.iter().any(|k| k.starts_with("transcript-"));
    let combined_output = (transcript(target) || transcript(&duplicate)).then(|| {
        target
            .total_output_tokens
            .max(duplicate.total_output_tokens)
    });
    target.output_tokens = target.output_tokens.max(duplicate.output_tokens);
    target.cache_creation_tokens = target
        .cache_creation_tokens
        .max(duplicate.cache_creation_tokens);
    target.cache_read_tokens = target.cache_read_tokens.max(duplicate.cache_read_tokens);
    target.reasoning_tokens = target.reasoning_tokens.max(duplicate.reasoning_tokens);
    target.total_output_tokens = target
        .total_output_tokens
        .max(duplicate.total_output_tokens)
        .max(target.output_tokens.saturating_add(target.reasoning_tokens));
    if let Some(output) = combined_output {
        target.total_output_tokens = output;
        target.output_tokens = output.saturating_sub(target.reasoning_tokens);
    }
    target.total_tokens = target
        .input_tokens
        .saturating_add(target.cache_creation_tokens)
        .saturating_add(target.cache_read_tokens)
        .saturating_add(target.total_output_tokens);
    if is_unresolved_model_name(&target.model) && !is_unresolved_model_name(&duplicate.model) {
        target.model = duplicate.model.clone();
    }
    if target.provider.is_none() {
        target.provider = duplicate.provider;
    }
    let use_duplicate_timestamp = duplicate.timestamp_rank > target.timestamp_rank
        || (duplicate.timestamp_rank == target.timestamp_rank
            && duplicate.timestamp < target.timestamp);
    if use_duplicate_timestamp {
        target.timestamp = duplicate.timestamp;
        target.timestamp_text = duplicate.timestamp_text.clone();
        target.timestamp_rank = duplicate.timestamp_rank;
    }
    if duplicate.message_id_rank > target.message_id_rank {
        target.message_id = duplicate.message_id;
        target.message_id_rank = duplicate.message_id_rank;
    }
    for identity in duplicate.identities {
        if !target.identities.contains(&identity) {
            target.identities.push(identity);
        }
    }
}

fn preferred_label(first: Option<String>, second: Option<String>) -> Option<String> {
    // A known placeholder is still weaker evidence than a concrete label.
    let concrete = |raw: &String| {
        !is_unresolved_model_name(raw.trim())
            && normalize_antigravity_model(raw).is_some_and(|name| !is_unresolved_model_name(&name))
    };
    if first.as_ref().is_some_and(concrete) || !second.as_ref().is_some_and(concrete) {
        first.or(second)
    } else {
        second
    }
}

fn parse_generator_metadata(blob: &[u8]) -> ProtoResult<GeneratorMetadata> {
    let root = decode_fields(blob)?;
    let chat_model = field_bytes(&root, 1).ok_or("missing chat model field 1")?;
    let chat_model_fields = decode_fields(chat_model)?;
    let usage = field_bytes(&chat_model_fields, 4)
        .map(parse_model_usage)
        .transpose()?;
    let retry_usages = field_bytes_all(&chat_model_fields, 17)
        .into_iter()
        .map(parse_retry_info)
        .collect::<ProtoResult<Vec<_>>>()?
        .into_iter()
        .flatten()
        .collect();
    let timestamp = field_bytes(&chat_model_fields, 9)
        .map(parse_generation_info_timestamp)
        .transpose()?
        .flatten();
    let candidate_19 = field_text(&chat_model_fields, 19);
    let candidate_21 = field_text(&chat_model_fields, 21);
    let model = preferred_label(candidate_19, candidate_21);
    let model_id = field_varint(&chat_model_fields, 3).filter(|value| *value != 0);
    Ok(GeneratorMetadata {
        model,
        model_id,
        usage,
        retry_usages,
        timestamp,
    })
}

fn parse_step_metadata(blob: &[u8]) -> ProtoResult<StepMetadata> {
    let fields = decode_fields(blob)?;
    let usage = field_bytes(&fields, 9).map(parse_model_usage).transpose()?;
    let retry_usages = field_bytes_all(&fields, 28)
        .into_iter()
        .map(parse_retry_info)
        .collect::<ProtoResult<Vec<_>>>()?
        .into_iter()
        .flatten()
        .collect();
    let model_info = field_bytes(&fields, 24)
        .map(parse_model_info)
        .transpose()?
        .unwrap_or_default();
    let timestamp = field_bytes(&fields, 8)
        .or_else(|| field_bytes(&fields, 1))
        .map(parse_timestamp_message)
        .transpose()?
        .flatten();
    Ok(StepMetadata {
        model: model_info.model,
        model_id: model_info.model_id,
        provider: model_info.provider,
        usage,
        retry_usages,
        timestamp,
    })
}

#[derive(Debug, Default)]
struct ModelInfo {
    model: Option<String>,
    model_id: Option<u64>,
    provider: Option<u64>,
}

fn parse_model_info(blob: &[u8]) -> ProtoResult<ModelInfo> {
    let fields = decode_fields(blob)?;
    Ok(ModelInfo {
        model: preferred_label(field_text(&fields, 12), field_text(&fields, 8)),
        model_id: field_varint(&fields, 1).filter(|value| *value != 0),
        provider: field_varint(&fields, 7).filter(|value| *value != 0),
    })
}

fn parse_retry_info(blob: &[u8]) -> ProtoResult<Option<ModelUsage>> {
    let fields = decode_fields(blob)?;
    field_bytes(&fields, 2).map(parse_model_usage).transpose()
}

fn parse_model_usage(blob: &[u8]) -> ProtoResult<ModelUsage> {
    let fields = decode_fields(blob)?;
    Ok(ModelUsage {
        model_id: field_varint(&fields, 1).filter(|value| *value != 0),
        input_tokens: field_varint(&fields, 2).unwrap_or(0),
        total_output_tokens: field_varint(&fields, 3).unwrap_or(0),
        cache_creation_tokens: field_varint(&fields, 4).unwrap_or(0),
        cache_read_tokens: field_varint(&fields, 5).unwrap_or(0),
        reasoning_tokens: field_varint(&fields, 9).unwrap_or(0),
        visible_output_tokens: field_varint(&fields, 10).unwrap_or(0),
        provider: field_varint(&fields, 6).filter(|value| *value != 0),
        message_id: field_text(&fields, 7),
        response_id: field_text(&fields, 11),
        provider_assigned_message_id: field_text(&fields, 12),
    })
}

fn parse_generation_info_timestamp(blob: &[u8]) -> ProtoResult<Option<TimestampMs>> {
    let generation_info = decode_fields(blob)?;
    let Some(timestamp_message) = field_bytes(&generation_info, 4) else {
        return Ok(None);
    };
    parse_timestamp_message(timestamp_message)
}

fn parse_trajectory_timestamp(blob: &[u8]) -> ProtoResult<Option<TimestampMs>> {
    let fields = decode_fields(blob)?;
    field_bytes(&fields, 2)
        .map(parse_timestamp_message)
        .transpose()
        .map(Option::flatten)
}

fn parse_timestamp_message(blob: &[u8]) -> ProtoResult<Option<TimestampMs>> {
    let timestamp_fields = decode_fields(blob)?;
    let Some(seconds) = field_varint(&timestamp_fields, 1)
        .and_then(|value| i64::try_from(value).ok())
        .filter(|seconds| *seconds > 0)
    else {
        return Ok(None);
    };
    let nanos = field_varint(&timestamp_fields, 2)
        .unwrap_or(0)
        .min(999_999_999);
    let milliseconds = seconds
        .saturating_mul(1_000)
        .saturating_add((nanos / 1_000_000) as i64);
    Ok(Some(TimestampMs::from_millis(milliseconds)))
}

fn decode_fields(mut blob: &[u8]) -> ProtoResult<Vec<ProtoField<'_>>> {
    let mut fields = Vec::new();
    while !blob.is_empty() {
        let tag = read_varint(&mut blob)?;
        let number = u32::try_from(tag >> 3).map_err(|_| "protobuf field number overflow")?;
        if number == 0 {
            return Err("protobuf field number is zero");
        }
        let wire = tag & 7;
        let value = match wire {
            0 => ProtoValue::Varint(read_varint(&mut blob)?),
            1 => {
                take_bytes(&mut blob, 8)?;
                ProtoValue::Fixed64
            }
            2 => ProtoValue::Bytes(take_length_delimited(&mut blob)?),
            5 => {
                take_bytes(&mut blob, 4)?;
                ProtoValue::Fixed32
            }
            _ => return Err("unsupported protobuf wire type"),
        };
        fields.push(ProtoField { number, value });
    }
    Ok(fields)
}

fn read_varint(blob: &mut &[u8]) -> ProtoResult<u64> {
    let mut value = 0_u64;
    for shift in (0..10).map(|index| index * 7) {
        let byte = *blob.first().ok_or("truncated protobuf varint")?;
        *blob = &blob[1..];
        let payload = u64::from(byte & 0x7f);
        if shift == 63 && payload > 1 {
            return Err("protobuf varint overflow");
        }
        value |= payload << shift;
        if byte & 0x80 == 0 {
            return Ok(value);
        }
        if shift == 63 {
            return Err("protobuf varint overflow");
        }
    }
    Err("protobuf varint overflow")
}

fn take_bytes<'a>(blob: &mut &'a [u8], length: usize) -> ProtoResult<&'a [u8]> {
    if blob.len() < length {
        return Err("truncated protobuf fixed-width value");
    }
    let (value, rest) = blob.split_at(length);
    *blob = rest;
    Ok(value)
}

fn take_length_delimited<'a>(blob: &mut &'a [u8]) -> ProtoResult<&'a [u8]> {
    let length = usize::try_from(read_varint(blob)?).map_err(|_| "protobuf length overflow")?;
    take_bytes(blob, length)
}

fn field_varint(fields: &[ProtoField<'_>], number: u32) -> Option<u64> {
    fields.iter().rev().find_map(|field| match field {
        ProtoField {
            number: field_number,
            value: ProtoValue::Varint(value),
        } if *field_number == number => Some(*value),
        _ => None,
    })
}

fn field_bytes<'a>(fields: &'a [ProtoField<'a>], number: u32) -> Option<&'a [u8]> {
    fields.iter().find_map(|field| match field {
        ProtoField {
            number: field_number,
            value: ProtoValue::Bytes(value),
        } if *field_number == number => Some(*value),
        _ => None,
    })
}

fn field_bytes_all<'a>(fields: &'a [ProtoField<'a>], number: u32) -> Vec<&'a [u8]> {
    fields
        .iter()
        .filter_map(|field| match field {
            ProtoField {
                number: field_number,
                value: ProtoValue::Bytes(value),
            } if *field_number == number => Some(*value),
            _ => None,
        })
        .collect()
}

fn field_text(fields: &[ProtoField<'_>], number: u32) -> Option<String> {
    fields
        .iter()
        .rev()
        .find_map(|field| match field {
            ProtoField {
                number: field_number,
                value: ProtoValue::Bytes(value),
            } if *field_number == number => Some(*value),
            _ => None,
        })
        .and_then(|value| std::str::from_utf8(value).ok())
        .filter(|value| !value.trim().is_empty())
        .map(ToString::to_string)
}

fn model_name_from_id(model_id: u64) -> String {
    match model_id {
        246 => "gemini-2.5-pro".to_string(),
        312 => "gemini-2.5-flash".to_string(),
        313 | 329 => "gemini-2.5-flash-thinking".to_string(),
        330 => "gemini-2.5-flash-lite".to_string(),
        281 | 282 => "claude-4-sonnet".to_string(),
        290 | 291 => "claude-4-opus".to_string(),
        333 | 334 => "claude-4.5-sonnet".to_string(),
        340 | 341 => "claude-4.5-haiku".to_string(),
        342 => "gpt-oss-120b-medium".to_string(),
        1_000.. => format!("model_placeholder_m{}", model_id - 1_000),
        _ => format!("antigravity-model-{model_id}"),
    }
}

pub(super) fn normalize_antigravity_model(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    match lower.as_str() {
        "orchestrator (neon)" => return Some("gemini-pro-orchestrator-neon".to_string()),
        "orchestrator (carbon)" => return Some("gemini-pro-orchestrator".to_string()),
        "orchestrator (argon)" => return Some("gemini-pro-orchestrator-argon".to_string()),
        _ => {}
    }
    let base = lower
        .find('(')
        .map_or(lower.as_str(), |index| lower[..index].trim());
    let normalized = match base {
        "gemini 4 argon" => "gemini-4-argon",
        "gemini 4 carbon" => "gemini-4-carbon",
        "gemini 4 neon" => "gemini-4-neon",
        "gemini 4 hydrogen"
        | "gemini-4-hydrogen-tiered-high"
        | "gemini-4-hydrogen-tiered-xhigh" => "gemini-4-hydrogen",
        "gemini 4 live" => "gemini-4-live",
        "gemini 3.8 flash" | "gemini 3.8 flash thinking" => "gemini-3.8-flash",
        "gemini 3.7 flash" | "gemini 3.7 flash thinking" => "gemini-3.7-flash",
        "gemini 3.7 pro" | "gemini 3.7 pro thinking" => "gemini-3.7-pro",
        "gemini 3.6 flash" | "gemini 3 flash" => "gemini-3.6-flash",
        "gemini 3.6 pro" => "gemini-3.6-pro",
        "gemini 3.5 flash" | "gemini 3.5 flash thinking" => "gemini-3.5-flash",
        "gemini 3.5 flash-lite" | "gemini 3.5 flash lite" => "gemini-3.5-flash-lite",
        "gemini 3.1 pro" | "gemini 3.1 pro thinking" => "gemini-3.1-pro",
        "gemini 3.1 flash-lite" | "gemini 3.1 flash lite" => "gemini-3.1-flash-lite",
        "gemini 3 pro" | "gemini 3 pro thinking" => "gemini-3-pro",
        "gemini 2.5 flash" => "gemini-2.5-flash",
        "gemini 2.5 pro" => "gemini-2.5-pro",
        "gemini 2.0 flash" | "gemini 2 flash" => "gemini-2.0-flash",
        "gemini 2.0 pro" => "gemini-2.0-pro",
        "gemini 1.5 flash" => "gemini-1.5-flash",
        "gemini 1.5 pro" => "gemini-1.5-pro",
        "model_placeholder_m26" => "claude-opus-4-6",
        "model_placeholder_m35" => "claude-sonnet-4-6",
        "model_placeholder_m36" | "model_placeholder_m37" | "model_placeholder_m16" => {
            "gemini-3.1-pro"
        }
        "model_placeholder_m18" | "model_placeholder_m84" | "model_placeholder_m47" => {
            "gemini-3-flash-preview"
        }
        "model_placeholder_m132" | "model_placeholder_m133" => "gemini-3.5-flash-high",
        "model_placeholder_m187" => "gemini-3.5-flash-extra-low",
        "model_placeholder_m20" => "gemini-3.5-flash-medium",
        "model_placeholder_m318" => "gemini-3.8-flash",
        "model_placeholder_m402" => "claude-opus-5-5",
        "model_placeholder_m417" => "gemini-4-argon",
        // Exact fallback IDs confirmed against generator/step model labels.
        // resolve_model_id consults the conversation's map first.
        "model_placeholder_m427" => "gemini-4-carbon",
        "model_placeholder_m525" | "model_placeholder_m530" | "model_placeholder_m531" => {
            "gemini-4-hydrogen"
        }
        "model_placeholder_m532"
        | "model_placeholder_m533"
        | "model_placeholder_m534"
        | "model_placeholder_m535" => "gemini-4-neon",
        "model_openai_gpt_oss_120b_medium" => "gpt-oss-120b-medium",
        "gemini-pro-default" | "gemini-pro-agent" => "gemini-3.1-pro",
        "gemini-3-flash-agent"
        | "gemini-3-flash-agent-a"
        | "gemini-3-flash-agent-b"
        | "gemini-3-flash-a"
        | "gemini-3-flash-b" => "gemini-3.5-flash-high",
        "gemini-3-flash-c" | "gemini-3-flash" => "gemini-3-flash-preview",
        "gemini-3.5-flash-low" => "gemini-3.5-flash-medium",
        "gemini-3.1-pro-high" | "gemini-3.1-pro-low" => "gemini-3.1-pro",
        "gemini-3-pro-high" | "gemini-3-pro-low" => "gemini-3-pro",
        "claude opus 5.5" => "claude-opus-5-5",
        "claude sonnet 5.5" => "claude-sonnet-5-5",
        "claude 3.7 sonnet" | "claude 3.7 sonnet thinking" => "claude-3-7-sonnet",
        "claude 3.5 sonnet" => "claude-3-5-sonnet",
        "claude 3.5 haiku" => "claude-3-5-haiku",
        "claude 3 opus" => "claude-3-opus",
        _ => {
            if lower.starts_with("model_placeholder_") || lower.starts_with("antigravity-model-") {
                return Some(lower);
            }
            let converted = base.replace(' ', "-");
            if converted.starts_with("gemini-")
                || converted.starts_with("gemma-")
                || converted.starts_with("claude-")
                || converted.starts_with("gpt-")
            {
                let stripped = strip_antigravity_variant_suffix(&converted);
                let canonical = match stripped {
                    "claude-opus-5.5" => "claude-opus-5-5",
                    "claude-sonnet-5.5" => "claude-sonnet-5-5",
                    other => other,
                };
                return Some(canonical.to_string());
            }
            return Some(trimmed.to_string());
        }
    };
    Some(normalized.to_string())
}

fn strip_antigravity_variant_suffix(model: &str) -> &str {
    let mut current = model;
    if current.starts_with("gemini-4-") {
        loop {
            let mut changed = false;
            for suffix in ["-xhigh", "-high", "-medium", "-low", "-max", "-trial"] {
                if let Some(stripped) = current.strip_suffix(suffix) {
                    current = stripped;
                    changed = true;
                    break;
                }
            }
            if !changed {
                break;
            }
        }
        return current;
    }
    if current.starts_with("claude-") {
        for suffix in ["-xhigh", "-high", "-medium", "-low", "-max"] {
            if let Some(stripped) = current.strip_suffix(suffix)
                && (stripped.ends_with("-5-5") || stripped.ends_with("-5.5"))
            {
                return stripped;
            }
        }
    }
    current
}

pub(super) fn event_to_loaded(
    event: AntigravityUsageEvent,
    timezone: Option<&JiffTimeZone>,
    mode: CostMode,
    pricing: &PricingMap,
) -> LoadedEntry {
    let usage = TokenUsageRaw {
        input_tokens: event.input_tokens,
        output_tokens: event.output_tokens,
        cache_creation_input_tokens: event.cache_creation_tokens,
        cache_read_input_tokens: event.cache_read_tokens,
        speed: None,
        cache_creation: None,
    };
    let cost_usage = TokenUsageRaw {
        output_tokens: event.total_output_tokens,
        cache_creation: None,
        ..usage
    };
    let extra_total_tokens = event
        .total_output_tokens
        .saturating_sub(event.output_tokens);
    let cost = calculate_antigravity_cost(
        &event.model,
        event.provider,
        cost_usage,
        mode,
        pricing,
        event.timestamp,
    );
    let missing_pricing_model =
        missing_antigravity_pricing(&event.model, event.provider, cost_usage, mode, pricing);
    let data = UsageEntry {
        session_id: Some(event.session_id.clone()),
        timestamp: event.timestamp_text,
        version: None,
        message: UsageMessage {
            usage,
            model: Some(event.model.clone()),
            id: event.message_id,
        },
        cost_usd: None,
        request_id: None,
        is_api_error_message: None,
        is_sidechain: None,
    };
    LoadedEntry {
        date: format_date_tz(event.timestamp, timezone),
        timestamp: event.timestamp,
        project: Arc::from("antigravity"),
        session_id: Arc::from(event.session_id),
        project_path: Arc::from("Antigravity"),
        cost,
        extra_total_tokens,
        credits: None,
        message_count: None,
        model: Some(event.model),
        usage_limit_reset_time: None,
        missing_pricing_model,
        data,
    }
}

pub(super) fn calculate_antigravity_cost(
    model: &str,
    provider: Option<u64>,
    usage: TokenUsageRaw,
    mode: CostMode,
    pricing: &PricingMap,
    timestamp: TimestampMs,
) -> f64 {
    match mode {
        CostMode::Display => 0.0,
        CostMode::Auto | CostMode::Calculate => model_candidates(model, provider)
            .into_iter()
            .find_map(|candidate| {
                pricing.find(&candidate).map(|_| {
                    calculate_cost_for_usage_at(
                        Some(&candidate),
                        usage,
                        None,
                        CostMode::Calculate,
                        Some(pricing),
                        Some(timestamp),
                    )
                })
            })
            .unwrap_or(0.0),
    }
}

fn missing_antigravity_pricing(
    model: &str,
    provider: Option<u64>,
    usage: TokenUsageRaw,
    mode: CostMode,
    pricing: &PricingMap,
) -> Option<String> {
    if mode == CostMode::Display {
        return None;
    }
    let total_tokens = usage
        .input_tokens
        .saturating_add(usage.output_tokens)
        .saturating_add(usage.cache_creation_token_count())
        .saturating_add(usage.cache_read_input_tokens);
    missing_pricing_model_for_candidates(
        model,
        model_candidates(model, provider),
        total_tokens,
        Some(pricing),
    )
}

fn model_candidates(model: &str, provider: Option<u64>) -> Vec<String> {
    let mut candidates = vec![model.to_string()];
    if matches!(
        provider,
        Some(
            API_PROVIDER_GOOGLE_VERTEX | API_PROVIDER_GOOGLE_GEMINI | API_PROVIDER_GOOGLE_EVERGREEN
        )
    ) {
        candidates.extend(
            PROVIDER_PREFIXES
                .into_iter()
                .map(|prefix| format!("{prefix}/{model}")),
        );
    }
    let mut seen = std::collections::HashSet::new();
    candidates.retain(|candidate| seen.insert(candidate.clone()));
    candidates
}

pub(super) fn file_modified_timestamp(path: &Path) -> TimestampMs {
    fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|modified| modified.duration_since(std::time::UNIX_EPOCH).ok())
        .and_then(|duration| i64::try_from(duration.as_millis()).ok())
        .map(TimestampMs::from_millis)
        .unwrap_or(TimestampMs::UNIX_EPOCH)
}

#[cfg(test)]
pub(super) mod test_support {
    use std::path::Path;

    #[derive(Clone, Copy, Debug, Default)]
    pub(crate) struct UsageFixture {
        pub(crate) model_id: Option<u64>,
        pub(crate) input_tokens: u64,
        pub(crate) total_output_tokens: u64,
        pub(crate) cache_creation_tokens: u64,
        pub(crate) cache_read_tokens: u64,
        pub(crate) reasoning_tokens: u64,
        pub(crate) visible_output_tokens: u64,
        pub(crate) provider: Option<u64>,
        pub(crate) message_id: Option<&'static str>,
        pub(crate) response_id: Option<&'static str>,
        pub(crate) provider_assigned_message_id: Option<&'static str>,
    }

    fn encode_varint(mut value: u64, output: &mut Vec<u8>) {
        while value >= 0x80 {
            output.push((value as u8 & 0x7f) | 0x80);
            value >>= 7;
        }
        output.push(value as u8);
    }

    fn field_varint(number: u64, value: u64, output: &mut Vec<u8>) {
        encode_varint(number << 3, output);
        encode_varint(value, output);
    }

    fn field_bytes(number: u64, value: &[u8], output: &mut Vec<u8>) {
        encode_varint((number << 3) | 2, output);
        encode_varint(value.len() as u64, output);
        output.extend_from_slice(value);
    }

    fn model_usage_blob(usage: UsageFixture) -> Vec<u8> {
        let mut output = Vec::new();
        if let Some(model_id) = usage.model_id {
            field_varint(1, model_id, &mut output);
        }
        for (field, value) in [
            (2, usage.input_tokens),
            (3, usage.total_output_tokens),
            (4, usage.cache_creation_tokens),
            (5, usage.cache_read_tokens),
            (9, usage.reasoning_tokens),
            (10, usage.visible_output_tokens),
        ] {
            if value > 0 {
                field_varint(field, value, &mut output);
            }
        }
        if let Some(provider) = usage.provider {
            field_varint(6, provider, &mut output);
        }
        if let Some(message_id) = usage.message_id {
            field_bytes(7, message_id.as_bytes(), &mut output);
        }
        if let Some(response_id) = usage.response_id {
            field_bytes(11, response_id.as_bytes(), &mut output);
        }
        if let Some(provider_assigned_message_id) = usage.provider_assigned_message_id {
            field_bytes(12, provider_assigned_message_id.as_bytes(), &mut output);
        }
        output
    }

    fn retry_info_blob(usage: UsageFixture) -> Vec<u8> {
        let usage_blob = model_usage_blob(usage);
        let mut retry_info = Vec::new();
        field_bytes(2, &usage_blob, &mut retry_info);
        retry_info
    }

    fn timestamp_blob(seconds: u64, nanos: u64) -> Vec<u8> {
        let mut timestamp = Vec::new();
        field_varint(1, seconds, &mut timestamp);
        field_varint(2, nanos, &mut timestamp);
        timestamp
    }

    pub(crate) fn metadata_blob(
        model: Option<&str>,
        usage: Option<UsageFixture>,
        timestamp: Option<(u64, u64)>,
        retries: &[UsageFixture],
    ) -> Vec<u8> {
        let mut chat_model = Vec::new();
        if let Some(usage) = usage {
            if let Some(model_id) = usage.model_id {
                field_varint(3, model_id, &mut chat_model);
            }
            let usage_blob = model_usage_blob(usage);
            field_bytes(4, &usage_blob, &mut chat_model);
        }
        if let Some((seconds, nanos)) = timestamp {
            let timestamp_message = timestamp_blob(seconds, nanos);
            let mut generation_info = Vec::new();
            field_bytes(4, &timestamp_message, &mut generation_info);
            field_bytes(9, &generation_info, &mut chat_model);
        }
        for retry in retries {
            let retry_info = retry_info_blob(*retry);
            field_bytes(17, &retry_info, &mut chat_model);
        }
        if let Some(model) = model {
            field_bytes(19, model.as_bytes(), &mut chat_model);
        }

        let mut metadata = Vec::new();
        field_bytes(1, &chat_model, &mut metadata);
        metadata
    }

    pub(crate) fn step_metadata_blob(
        model: Option<&str>,
        usage: Option<UsageFixture>,
        timestamp: Option<(u64, u64)>,
        retries: &[UsageFixture],
        provider: Option<u64>,
    ) -> Vec<u8> {
        let mut metadata = Vec::new();
        if let Some((seconds, nanos)) = timestamp {
            let timestamp_message = timestamp_blob(seconds, nanos);
            field_bytes(8, &timestamp_message, &mut metadata);
        }
        if let Some(usage) = usage {
            let usage_blob = model_usage_blob(usage);
            field_bytes(9, &usage_blob, &mut metadata);
        }
        if model.is_some() || provider.is_some() {
            let mut model_info = Vec::new();
            if let Some(usage) = usage
                && let Some(model_id) = usage.model_id
            {
                field_varint(1, model_id, &mut model_info);
            }
            if let Some(provider) = provider {
                field_varint(7, provider, &mut model_info);
            }
            if let Some(model) = model {
                field_bytes(12, model.as_bytes(), &mut model_info);
            }
            field_bytes(24, &model_info, &mut metadata);
        }
        for retry in retries {
            let retry_info = retry_info_blob(*retry);
            field_bytes(28, &retry_info, &mut metadata);
        }
        metadata
    }

    pub(crate) fn trajectory_metadata_blob(seconds: u64, nanos: u64) -> Vec<u8> {
        let timestamp = timestamp_blob(seconds, nanos);
        let mut metadata = Vec::new();
        field_bytes(2, &timestamp, &mut metadata);
        metadata
    }

    pub(crate) fn create_database(
        path: &Path,
        generation_rows: &[(i64, Vec<u8>)],
        step_rows: &[(i64, Vec<u8>)],
        trajectory_rows: &[Vec<u8>],
    ) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        let connection = sqlite::open(path).unwrap();
        connection
            .execute("CREATE TABLE gen_metadata (idx INTEGER PRIMARY KEY, data BLOB NOT NULL);")
            .unwrap();
        connection
            .execute("CREATE TABLE steps (idx INTEGER PRIMARY KEY, metadata BLOB);")
            .unwrap();
        connection
            .execute("CREATE TABLE trajectory_metadata_blob (data BLOB);")
            .unwrap();
        let mut generation_statement = connection
            .prepare("INSERT INTO gen_metadata (idx, data) VALUES (?1, ?2)")
            .unwrap();
        for (idx, data) in generation_rows {
            generation_statement.bind((1, *idx)).unwrap();
            generation_statement.bind((2, data.as_slice())).unwrap();
            generation_statement.next().unwrap();
            generation_statement.reset().unwrap();
        }
        let mut step_statement = connection
            .prepare("INSERT INTO steps (idx, metadata) VALUES (?1, ?2)")
            .unwrap();
        for (idx, data) in step_rows {
            step_statement.bind((1, *idx)).unwrap();
            step_statement.bind((2, data.as_slice())).unwrap();
            step_statement.next().unwrap();
            step_statement.reset().unwrap();
        }
        let mut trajectory_statement = connection
            .prepare("INSERT INTO trajectory_metadata_blob (data) VALUES (?1)")
            .unwrap();
        for data in trajectory_rows {
            trajectory_statement.bind((1, data.as_slice())).unwrap();
            trajectory_statement.next().unwrap();
            trajectory_statement.reset().unwrap();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{UsageFixture, create_database, metadata_blob, step_metadata_blob};
    use super::{
        API_PROVIDER_GOOGLE_GEMINI, ProtoField, ProtoValue, field_bytes, field_bytes_all,
        field_text, field_varint, missing_antigravity_pricing, model_candidates,
        normalize_antigravity_model, parse_step_metadata, resolve_model_id,
    };
    use crate::{PricingMap, TokenUsageRaw, cli::CostMode};
    use std::collections::HashMap;
    use turbotokens_test_support::Fixture;

    #[test]
    fn generation_and_step_reads_share_one_snapshot_during_a_wal_commit() {
        let fixture = Fixture::new();
        let path = fixture.path("snapshot.db");
        let usage = |input_tokens| {
            Some(UsageFixture {
                input_tokens,
                ..Default::default()
            })
        };
        let model = Some("gemini-4-neon");
        let generation = metadata_blob(model, usage(100), None, &[]);
        let step = step_metadata_blob(model, usage(200), None, &[], None);
        create_database(&path, &[(1, generation)], &[], &[]);
        let writer = sqlite::open(&path).unwrap();
        writer.execute("PRAGMA journal_mode=WAL").unwrap();

        let reader = super::open_usage_snapshot(&path).unwrap();
        let generations = super::read_generation_rows(&reader, &path).unwrap();
        assert_eq!(generations[0].1.usage.as_ref().unwrap().input_tokens, 100);

        // Neither committed state contains both records.
        writer
            .execute("BEGIN IMMEDIATE; DELETE FROM gen_metadata")
            .unwrap();
        {
            let mut insert = writer.prepare("INSERT INTO steps VALUES (1, ?1)").unwrap();
            insert.bind((1, step.as_slice())).unwrap();
            assert_eq!(insert.next().unwrap(), sqlite::State::Done);
        }
        writer.execute("COMMIT").unwrap();

        assert!(super::read_step_rows(&reader, &path).unwrap().is_empty());
        drop(reader);
        let next = super::parse_sqlite_file(&path).unwrap();
        assert_eq!(next.len(), 1);
        assert_eq!(next[0].input_tokens, 200);
    }

    #[test]
    fn protobuf_scalars_use_last_duplicate_and_messages_keep_merge_order() {
        let first_text = b"first";
        let last_text = b"last";
        let first_message = b"message-first";
        let second_message = b"message-second";
        let fields = [
            ProtoField {
                number: 1,
                value: ProtoValue::Varint(1),
            },
            ProtoField {
                number: 1,
                value: ProtoValue::Varint(2),
            },
            ProtoField {
                number: 2,
                value: ProtoValue::Bytes(first_text),
            },
            ProtoField {
                number: 2,
                value: ProtoValue::Bytes(last_text),
            },
            ProtoField {
                number: 3,
                value: ProtoValue::Bytes(first_message),
            },
            ProtoField {
                number: 3,
                value: ProtoValue::Bytes(second_message),
            },
        ];

        assert_eq!(field_varint(&fields, 1), Some(2));
        assert_eq!(field_text(&fields, 2).as_deref(), Some("last"));
        assert_eq!(field_bytes(&fields, 3), Some(first_message.as_slice()));
        assert_eq!(
            field_bytes_all(&fields, 3),
            vec![first_message.as_slice(), second_message.as_slice()]
        );
    }

    #[test]
    fn parses_production_step_retry_info_from_field_28() {
        let retry = UsageFixture {
            input_tokens: 11,
            total_output_tokens: 22,
            visible_output_tokens: 20,
            response_id: Some("production-step-retry"),
            ..UsageFixture::default()
        };
        let metadata = parse_step_metadata(&step_metadata_blob(
            None,
            None,
            None,
            &[retry],
            Some(API_PROVIDER_GOOGLE_GEMINI),
        ))
        .unwrap();

        assert_eq!(metadata.retry_usages.len(), 1);
        assert_eq!(metadata.retry_usages[0].input_tokens, 11);
        assert_eq!(
            metadata.retry_usages[0].response_id.as_deref(),
            Some("production-step-retry")
        );
    }

    #[test]
    fn only_google_providers_receive_google_model_candidates() {
        let bare = "gemini-unpriced".to_string();
        assert_eq!(
            model_candidates("gemini-unpriced", Some(26)),
            vec![bare.clone()]
        );
        assert_eq!(
            model_candidates("gemini-unpriced", None),
            vec![bare.clone()]
        );
        assert_eq!(
            model_candidates("gemini-unpriced", Some(API_PROVIDER_GOOGLE_GEMINI)),
            vec![
                bare,
                "google/gemini-unpriced".to_string(),
                "gemini/gemini-unpriced".to_string(),
                "vertex_ai/gemini-unpriced".to_string(),
                "openrouter/google/gemini-unpriced".to_string(),
            ]
        );
    }

    #[test]
    fn missing_pricing_token_total_saturates() {
        let pricing = PricingMap::default();
        let result = std::panic::catch_unwind(|| {
            missing_antigravity_pricing(
                "antigravity-unpriced",
                None,
                TokenUsageRaw {
                    input_tokens: u64::MAX,
                    output_tokens: u64::MAX,
                    cache_creation_input_tokens: u64::MAX,
                    cache_read_input_tokens: u64::MAX,
                    speed: None,
                    cache_creation: None,
                },
                CostMode::Calculate,
                &pricing,
            )
        });

        assert!(result.is_ok());
        assert!(result.unwrap().is_some());
    }

    #[test]
    fn normalizes_google_gemini_4_gemma_orchestrator_claude_55_and_placeholders() {
        for (raw, expected) in [
            ("Gemini 4 Argon (High)", "gemini-4-argon"),
            ("Gemini 4 Carbon", "gemini-4-carbon"),
            ("Gemini 4 Neon (XHigh)", "gemini-4-neon"),
            ("Gemini 4 Hydrogen (Medium)", "gemini-4-hydrogen"),
            ("gemini-4-argon-trial", "gemini-4-argon"),
            ("gemini-4-hydrogen-tiered-xhigh", "gemini-4-hydrogen"),
            ("gemini-4-hydrogen-tiered-high", "gemini-4-hydrogen"),
            ("gemini-4-neon-xhigh", "gemini-4-neon"),
            ("Gemini 3.8 Flash", "gemini-3.8-flash"),
            ("Gemini 3.5 Flash", "gemini-3.5-flash"),
            ("Gemini 3.5 Flash-Lite", "gemini-3.5-flash-lite"),
            ("Gemini 3.1 Pro", "gemini-3.1-pro"),
            ("Gemini 3.1 Flash-Lite", "gemini-3.1-flash-lite"),
            ("Orchestrator (Neon)", "gemini-pro-orchestrator-neon"),
            ("Orchestrator (Carbon)", "gemini-pro-orchestrator"),
            ("Orchestrator (Argon)", "gemini-pro-orchestrator-argon"),
            ("Gemma 4 26B A4B IT", "gemma-4-26b-a4b-it"),
            ("gemma-4-31b-it", "gemma-4-31b-it"),
            ("claude-opus-5-5-high", "claude-opus-5-5"),
            ("claude-sonnet-5-5-xhigh", "claude-sonnet-5-5"),
            ("Claude Opus 5.5", "claude-opus-5-5"),
            ("Claude Sonnet 5.5", "claude-sonnet-5-5"),
            ("model_placeholder_m318", "gemini-3.8-flash"),
            ("model_placeholder_m402", "claude-opus-5-5"),
            ("model_placeholder_m417", "gemini-4-argon"),
            ("model_placeholder_m427", "gemini-4-carbon"),
            ("model_placeholder_m525", "gemini-4-hydrogen"),
            ("model_placeholder_m530", "gemini-4-hydrogen"),
            ("MODEL_PLACEHOLDER_M531", "gemini-4-hydrogen"),
            ("model_placeholder_m532", "gemini-4-neon"),
            ("model_placeholder_m533", "gemini-4-neon"),
            ("model_placeholder_m534", "gemini-4-neon"),
            ("model_placeholder_m535", "gemini-4-neon"),
            ("model_placeholder_m536", "model_placeholder_m536"),
        ] {
            assert_eq!(
                normalize_antigravity_model(raw).as_deref(),
                Some(expected),
                "raw={raw}"
            );
        }
    }

    #[test]
    fn per_conversation_model_label_wins_over_placeholder_fallback() {
        let placeholder = "MODEL_PLACEHOLDER_M532";
        let actual = "Gemini 4 Carbon (High)";
        assert_eq!(
            super::preferred_label(Some(placeholder.into()), Some(actual.into())).as_deref(),
            Some(actual)
        );
        let rows = [(
            0,
            super::GeneratorMetadata {
                model: Some(placeholder.into()),
                model_id: Some(1532),
                ..Default::default()
            },
        )];
        let steps = [(
            0,
            super::StepMetadata {
                model: Some(actual.into()),
                model_id: Some(1532),
                ..Default::default()
            },
        )];
        assert_eq!(
            super::build_model_id_map(&rows, &steps)
                .get(&1532)
                .map(String::as_str),
            Some("gemini-4-carbon")
        );
        assert_eq!(
            super::placeholder_fallback(placeholder).as_deref(),
            Some("gemini-4-neon")
        );
        let labels = HashMap::from([(1532, "gemini-4-carbon".to_string())]);
        assert_eq!(
            resolve_model_id(1532, &labels).as_deref(),
            Some("gemini-4-carbon")
        );
        assert_eq!(
            resolve_model_id(1532, &HashMap::new()).as_deref(),
            Some("gemini-4-neon")
        );
    }

    #[test]
    fn bills_gemini_3_8_flash_across_jan_2027_cutover() {
        let pricing = PricingMap::load_embedded();
        let before = crate::parse_ts_timestamp("2026-12-31T23:59:59.999Z").unwrap();
        let after = crate::parse_ts_timestamp("2027-01-01T00:00:00.000Z").unwrap();
        let usage = TokenUsageRaw {
            input_tokens: 1_000_000,
            output_tokens: 1_000_000,
            cache_creation_input_tokens: 1_000_000,
            cache_read_input_tokens: 1_000_000,
            ..TokenUsageRaw::default()
        };

        let dec = super::calculate_antigravity_cost(
            "gemini-3.8-flash",
            Some(API_PROVIDER_GOOGLE_GEMINI),
            usage,
            CostMode::Calculate,
            &pricing,
            before,
        );
        let jan = super::calculate_antigravity_cost(
            "gemini-3.8-flash",
            Some(API_PROVIDER_GOOGLE_GEMINI),
            usage,
            CostMode::Calculate,
            &pricing,
            after,
        );

        assert!((dec - 5.325).abs() < 1e-12, "dec={dec}");
        assert!((jan - 10.65).abs() < 1e-12, "jan={jan}");
    }
}
