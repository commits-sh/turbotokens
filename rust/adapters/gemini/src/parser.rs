use std::{collections::HashMap, fs, path::Path, sync::Arc};

use jiff::tz::TimeZone as JiffTimeZone;
use serde::Deserialize;
use serde_json::{Map, Value};

use crate::{
    LoadedEntry, PricingMap, Result, TimestampMs, TokenUsageRaw, UsageEntry, UsageMessage,
    apply_total_token_fallback, calculate_cost_for_usage_at, cli::CostMode, format_date_tz,
    missing_pricing_model_for_candidates, non_empty_json_string,
};
use turbotokens_adapter_common::jsonl;

const DEFAULT_MODEL: &str = "unknown";
const PROVIDER_PREFIXES: [&str; 4] = ["google", "gemini", "vertex_ai", "openrouter/google"];

/// A Gemini log record envelope, used both for whole-file JSON documents and for
/// individual JSONL lines. Only the fields turbotokens consumes are declared; serde
/// skips everything else.
///
/// Token counts are intentionally kept as raw [`Value`] trees (`tokens`,
/// `stats`, `result`) because [`parse_tokens`] accepts many key aliases and
/// truncates floating-point token counts, semantics that differ from the shared
/// integer-only [`jsonl::lenient_u64`] helper.
#[derive(Debug, Default, Deserialize)]
struct GeminiRecord {
    #[serde(default, deserialize_with = "lenient_str")]
    r#type: Option<String>,
    #[serde(default, deserialize_with = "jsonl::non_empty_string")]
    #[serde(rename = "sessionId")]
    session_id_camel: Option<String>,
    #[serde(default, deserialize_with = "jsonl::non_empty_string")]
    session_id: Option<String>,
    #[serde(default, deserialize_with = "jsonl::non_empty_string")]
    model: Option<String>,
    #[serde(default, deserialize_with = "jsonl::non_empty_string")]
    id: Option<String>,
    #[serde(default, deserialize_with = "lenient_str")]
    timestamp: Option<String>,
    #[serde(default, deserialize_with = "lenient_str")]
    created_at: Option<String>,
    #[serde(default, deserialize_with = "lenient_str")]
    #[serde(rename = "startTime")]
    start_time: Option<String>,
    #[serde(default, deserialize_with = "lenient_str")]
    #[serde(rename = "lastUpdated")]
    last_updated: Option<String>,
    messages: Option<Value>,
    tokens: Option<Value>,
    stats: Option<Value>,
    result: Option<Value>,
}

/// Deserialize a JSON value into an optional, untrimmed [`String`] with the same
/// rules as [`serde_json::Value::as_str`]: JSON strings are returned verbatim,
/// while numbers, nulls, and other types become `None` instead of failing the
/// line. Used for fields that the original code navigated with raw
/// `Value::as_str`: the `type` discriminator (compared exactly against
/// `"gemini"`, so it must not be trimmed) and the timestamp fields fed to
/// [`crate::parse_ts_timestamp`], whose strict length checks must see the raw,
/// untrimmed text.
fn lenient_str<'de, D>(deserializer: D) -> std::result::Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<Value>::deserialize(deserializer)?;
    Ok(value
        .as_ref()
        .and_then(Value::as_str)
        .map(ToString::to_string))
}

impl GeminiRecord {
    /// Resolve the session id, preferring `sessionId` then `session_id`,
    /// matching the original `string_at(record, "sessionId").or_else(...)`.
    fn session_id(&self) -> Option<String> {
        self.session_id_camel
            .clone()
            .or_else(|| self.session_id.clone())
    }

    /// Resolve the `stats` value, preferring the top-level `stats` then the
    /// nested `result.stats`, matching the original lookup order.
    fn stats(&self) -> Option<&Value> {
        self.stats
            .as_ref()
            .or_else(|| self.result.as_ref().and_then(|result| result.get("stats")))
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct GeminiTokens {
    input: u64,
    output: u64,
    cached: u64,
    thoughts: u64,
    tool: u64,
    total: Option<u64>,
}

#[derive(Debug, Clone)]
pub(super) struct GeminiUsageEvent {
    pub(super) timestamp: TimestampMs,
    pub(super) timestamp_text: String,
    pub(super) has_explicit_timestamp: bool,
    session_id: String,
    model: String,
    input_tokens: u64,
    output_tokens: u64,
    cache_read_tokens: u64,
    reasoning_tokens: u64,
    total_tokens: u64,
    pub(super) message_id: Option<String>,
    pub(super) live_key: Option<String>,
}

pub(super) enum JsonParseOutcome {
    Parsed(Vec<GeminiUsageEvent>),
    /// Complete valid JSON that is not a Gemini usage session (for example
    /// `logs.json` arrays or unrelated configuration JSON objects).
    NonSession,
    /// Truncated or syntactically incomplete JSON (for example a session file
    /// caught mid-rewrite by `turbotokens live`) that should be retried next tick.
    Incomplete,
}

pub(super) fn parse_json_file(path: &Path) -> Result<Vec<GeminiUsageEvent>> {
    let fallback_timestamp = file_modified_timestamp(path);
    let content = fs::read_to_string(path)?;
    Ok(
        match parse_json_content(path, &content, fallback_timestamp) {
            JsonParseOutcome::Parsed(events) => events,
            JsonParseOutcome::NonSession | JsonParseOutcome::Incomplete => Vec::new(),
        },
    )
}

/// Parses a whole-file Gemini JSON session document, distinguishing valid
/// non-session JSON from truncated/mid-write JSON so `turbotokens live` can
/// cache stamps for unrelated files without skipping mid-write retries.
pub(super) fn parse_json_content(
    path: &Path,
    content: &str,
    fallback_timestamp: TimestampMs,
) -> JsonParseOutcome {
    let record = match serde_json::from_str::<GeminiRecord>(content) {
        Ok(record) => record,
        Err(err) if err.is_data() => return JsonParseOutcome::NonSession,
        Err(_) => return JsonParseOutcome::Incomplete,
    };
    let session_id = record.session_id().unwrap_or_else(|| {
        path.file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or("unknown")
            .to_string()
    });
    let explicit_session_timestamp = record
        .start_time
        .as_deref()
        .and_then(crate::parse_ts_timestamp)
        .or_else(|| {
            record
                .last_updated
                .as_deref()
                .and_then(crate::parse_ts_timestamp)
        });
    if let Some(messages) = record.messages.as_ref().and_then(Value::as_array) {
        return JsonParseOutcome::Parsed(
            messages
                .iter()
                .filter_map(Value::as_object)
                .filter(|message| message.get("type").and_then(Value::as_str) == Some("gemini"))
                .filter_map(|message| {
                    parse_direct_event(
                        message,
                        None,
                        &session_id,
                        explicit_session_timestamp,
                        fallback_timestamp,
                    )
                })
                .collect(),
        );
    }
    if record.r#type.as_deref() == Some("gemini") {
        return JsonParseOutcome::Parsed(
            parse_direct_event_record(&record, None, &session_id, fallback_timestamp)
                .into_iter()
                .collect(),
        );
    }
    if record.stats().is_some() {
        let explicit_ts = record
            .timestamp
            .as_deref()
            .and_then(crate::parse_ts_timestamp);
        return JsonParseOutcome::Parsed(parse_stats_events(
            record.stats(),
            record.model.as_deref(),
            &session_id,
            explicit_ts.unwrap_or(fallback_timestamp),
            explicit_ts.is_some(),
        ));
    }
    JsonParseOutcome::NonSession
}

pub(super) struct GeminiJsonlCursorState {
    session_id: String,
    current_model: Option<String>,
    fallback_timestamp: TimestampMs,
}

impl GeminiJsonlCursorState {
    pub(super) fn new(path: &Path) -> Self {
        let session_id = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or("unknown")
            .to_string();
        Self {
            session_id,
            current_model: None,
            fallback_timestamp: file_modified_timestamp(path),
        }
    }

    pub(super) fn parse_line(&mut self, line: &[u8]) -> Vec<GeminiUsageEvent> {
        let Ok(record) = serde_json::from_slice::<GeminiRecord>(line) else {
            return Vec::new();
        };
        if let Some(value) = record.session_id() {
            self.session_id = value;
        }
        if let Some(model) = record.model.clone() {
            self.current_model = Some(model);
        }
        if record.r#type.as_deref() == Some("gemini") {
            return parse_direct_event_record(
                &record,
                self.current_model.as_deref(),
                &self.session_id,
                self.fallback_timestamp,
            )
            .into_iter()
            .collect();
        }
        let stats = record.stats();
        if stats.is_some() {
            let explicit_ts = record
                .timestamp
                .as_deref()
                .and_then(crate::parse_ts_timestamp);
            return parse_stats_events(
                stats,
                self.current_model.as_deref(),
                &self.session_id,
                explicit_ts.unwrap_or(self.fallback_timestamp),
                explicit_ts.is_some(),
            );
        }
        Vec::new()
    }
}

pub(super) fn parse_jsonl_file(path: &Path) -> Result<Vec<GeminiUsageEvent>> {
    let mut cursor = GeminiJsonlCursorState::new(path);
    let mut events = Vec::new();
    let mut direct_event_indexes = HashMap::<String, usize>::new();
    let content = fs::read(path)?;
    for record in jsonl::records::<GeminiRecord>(&content, None) {
        if let Some(value) = record.session_id() {
            cursor.session_id = value;
        }
        if let Some(model) = record.model.clone() {
            cursor.current_model = Some(model);
        }
        if record.r#type.as_deref() == Some("gemini") {
            let Some(event) = parse_direct_event_record(
                &record,
                cursor.current_model.as_deref(),
                &cursor.session_id,
                cursor.fallback_timestamp,
            ) else {
                continue;
            };
            if let Some(id) = record.id.clone() {
                if let Some(index) = direct_event_indexes.get(&id).copied() {
                    events[index] = event;
                } else {
                    direct_event_indexes.insert(id, events.len());
                    events.push(event);
                }
            } else {
                events.push(event);
            }
            continue;
        }
        let stats = record.stats();
        if stats.is_some() {
            let explicit_ts = record
                .timestamp
                .as_deref()
                .and_then(crate::parse_ts_timestamp);
            events.extend(parse_stats_events(
                stats,
                cursor.current_model.as_deref(),
                &cursor.session_id,
                explicit_ts.unwrap_or(cursor.fallback_timestamp),
                explicit_ts.is_some(),
            ));
        }
    }
    Ok(events)
}

fn parse_direct_event(
    record: &Map<String, Value>,
    model_hint: Option<&str>,
    session_id: &str,
    session_timestamp: Option<TimestampMs>,
    fallback_timestamp: TimestampMs,
) -> Option<GeminiUsageEvent> {
    let tokens = parse_tokens(record.get("tokens"))?;
    let explicit_ts = timestamp_at(record, "timestamp")
        .or_else(|| timestamp_at(record, "created_at"))
        .or(session_timestamp);
    let message_id = string_at(record, "id");
    build_event(
        string_at(record, "model").as_deref().or(model_hint),
        session_id,
        explicit_ts.unwrap_or(fallback_timestamp),
        explicit_ts.is_some(),
        tokens,
        normalize_session_input,
        message_id.clone(),
        message_id,
    )
}

/// Build a direct Gemini usage event from a typed [`GeminiRecord`].
///
/// Mirrors [`parse_direct_event`] for the top-level-record code paths where the
/// envelope is already deserialized into a struct.
fn parse_direct_event_record(
    record: &GeminiRecord,
    model_hint: Option<&str>,
    session_id: &str,
    fallback_timestamp: TimestampMs,
) -> Option<GeminiUsageEvent> {
    let tokens = parse_tokens(record.tokens.as_ref())?;
    let explicit_ts = record
        .timestamp
        .as_deref()
        .and_then(crate::parse_ts_timestamp)
        .or_else(|| {
            record
                .created_at
                .as_deref()
                .and_then(crate::parse_ts_timestamp)
        });
    let message_id = record.id.clone();
    build_event(
        record.model.as_deref().or(model_hint),
        session_id,
        explicit_ts.unwrap_or(fallback_timestamp),
        explicit_ts.is_some(),
        tokens,
        normalize_session_input,
        message_id.clone(),
        message_id,
    )
}

fn parse_stats_events(
    stats: Option<&Value>,
    model_hint: Option<&str>,
    session_id: &str,
    timestamp: TimestampMs,
    has_explicit_timestamp: bool,
) -> Vec<GeminiUsageEvent> {
    let Some(stats) = stats.and_then(Value::as_object) else {
        return Vec::new();
    };
    if let Some(models) = stats.get("models").and_then(Value::as_object) {
        let events = models
            .iter()
            .filter_map(|(model, data)| {
                let data = data.as_object()?;
                let tokens = parse_tokens(data.get("tokens"))?;
                build_event(
                    Some(model),
                    session_id,
                    timestamp,
                    has_explicit_timestamp,
                    tokens,
                    subtract_cached_overlap_tokens,
                    None,
                    Some(format!("stats:{model}")),
                )
            })
            .collect::<Vec<_>>();
        if !events.is_empty() {
            return events;
        }
    }
    let Some(tokens) = parse_tokens(Some(&Value::Object(stats.clone()))) else {
        return Vec::new();
    };
    let model = model_hint.or(Some(DEFAULT_MODEL));
    build_event(
        model,
        session_id,
        timestamp,
        has_explicit_timestamp,
        tokens,
        subtract_cached_overlap_tokens,
        None,
        model.map(|name| format!("stats:{name}")),
    )
    .into_iter()
    .collect()
}

#[allow(clippy::too_many_arguments)]
fn build_event(
    model: Option<&str>,
    session_id: &str,
    timestamp: TimestampMs,
    has_explicit_timestamp: bool,
    tokens: GeminiTokens,
    normalize_input: fn(GeminiTokens) -> (u64, u64),
    message_id: Option<String>,
    live_key: Option<String>,
) -> Option<GeminiUsageEvent> {
    let model = model.filter(|model| !model.trim().is_empty())?;
    let (input_without_cache, cache_read_tokens) = normalize_input(tokens);
    let input_tokens = input_without_cache + tokens.tool;
    let total_tokens = tokens
        .total
        .unwrap_or(input_tokens + tokens.output + cache_read_tokens + tokens.thoughts);
    let display_usage = TokenUsageRaw {
        input_tokens,
        output_tokens: tokens.output,
        cache_creation_input_tokens: 0,
        cache_read_input_tokens: cache_read_tokens,
        speed: None,
        cache_creation: None,
    };
    let (display_usage, extra_total_tokens) =
        apply_total_token_fallback(display_usage, tokens.thoughts, total_tokens);
    if display_usage.input_tokens == 0
        && display_usage.output_tokens == 0
        && display_usage.cache_read_input_tokens == 0
        && extra_total_tokens == 0
    {
        return None;
    }
    Some(GeminiUsageEvent {
        timestamp,
        timestamp_text: crate::format_rfc3339_millis(timestamp),
        has_explicit_timestamp,
        session_id: session_id.to_string(),
        model: model.to_string(),
        input_tokens: display_usage.input_tokens,
        output_tokens: display_usage.output_tokens,
        cache_read_tokens: display_usage.cache_read_input_tokens,
        reasoning_tokens: extra_total_tokens,
        total_tokens,
        message_id,
        live_key,
    })
}

fn parse_tokens(value: Option<&Value>) -> Option<GeminiTokens> {
    let record = value?.as_object()?;
    Some(GeminiTokens {
        input: token_number(
            record,
            &["input", "prompt", "input_tokens", "prompt_tokens"],
        ),
        output: token_number(
            record,
            &["output", "candidates", "output_tokens", "candidates_tokens"],
        ),
        cached: token_number(record, &["cached", "cached_tokens"]),
        thoughts: token_number(
            record,
            &[
                "thoughts",
                "reasoning",
                "thoughts_tokens",
                "reasoning_tokens",
            ],
        ),
        tool: token_number(record, &["tool", "tool_tokens"]),
        total: value_u64(record.get("total").or_else(|| record.get("total_tokens"))),
    })
}

fn token_number(record: &Map<String, Value>, keys: &[&str]) -> u64 {
    keys.iter()
        .find_map(|key| value_u64(record.get(*key)))
        .unwrap_or(0)
}

fn value_u64(value: Option<&Value>) -> Option<u64> {
    let value = value?.as_f64()?;
    if !value.is_finite() {
        return None;
    }
    Some(value.max(0.0).trunc() as u64)
}

fn subtract_cached_overlap_tokens(tokens: GeminiTokens) -> (u64, u64) {
    let cache_read = tokens.cached;
    let cached_portion = tokens.input.min(cache_read);
    (tokens.input.saturating_sub(cached_portion), cache_read)
}

fn normalize_session_input(tokens: GeminiTokens) -> (u64, u64) {
    let inclusive_total = tokens.input + tokens.output + tokens.thoughts + tokens.tool;
    let exclusive_total = inclusive_total + tokens.cached;
    if tokens.cached > 0
        && tokens.total == Some(inclusive_total)
        && tokens.total != Some(exclusive_total)
    {
        return subtract_cached_overlap_tokens(tokens);
    }
    (tokens.input, tokens.cached)
}

fn timestamp_at(record: &Map<String, Value>, key: &str) -> Option<TimestampMs> {
    timestamp_from_value(record.get(key)?)
}

fn timestamp_from_value(value: &Value) -> Option<TimestampMs> {
    let raw = value.as_str()?;
    crate::parse_ts_timestamp(raw)
}

fn string_at(record: &Map<String, Value>, key: &str) -> Option<String> {
    non_empty_json_string(record.get(key))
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

pub(super) fn event_to_loaded(
    event: GeminiUsageEvent,
    tz: Option<&JiffTimeZone>,
    mode: CostMode,
    pricing: &PricingMap,
) -> LoadedEntry {
    let usage = TokenUsageRaw {
        input_tokens: event.input_tokens,
        output_tokens: event.output_tokens,
        cache_creation_input_tokens: 0,
        cache_read_input_tokens: event.cache_read_tokens,
        speed: None,
        cache_creation: None,
    };
    let cost_usage = TokenUsageRaw {
        output_tokens: event.output_tokens + event.reasoning_tokens,
        cache_creation: None,
        ..usage
    };
    let extra_total_tokens = event
        .total_tokens
        .saturating_sub(event.input_tokens + event.output_tokens + event.cache_read_tokens);
    let cost = calculate_gemini_cost(&event.model, cost_usage, mode, pricing, event.timestamp);
    let missing_pricing_model = missing_gemini_pricing(&event.model, cost_usage, mode, pricing);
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
        date: format_date_tz(event.timestamp, tz),
        timestamp: event.timestamp,
        project: Arc::from("gemini"),
        session_id: Arc::from(event.session_id),
        project_path: Arc::from("Gemini"),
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

fn calculate_gemini_cost(
    model: &str,
    usage: TokenUsageRaw,
    mode: CostMode,
    pricing: &PricingMap,
    timestamp: TimestampMs,
) -> f64 {
    match mode {
        CostMode::Display => 0.0,
        CostMode::Auto | CostMode::Calculate => {
            let trimmed = model.trim();
            let bare = strip_google_model_prefix(trimmed);
            for explicit in [trimmed, bare] {
                if pricing.has_override(explicit) {
                    return calculate_cost_for_usage_at(
                        Some(explicit),
                        usage,
                        None,
                        CostMode::Calculate,
                        Some(pricing),
                        Some(timestamp),
                    );
                }
            }
            for candidate in model_candidates(model) {
                if pricing.find(&candidate).is_some() {
                    return calculate_cost_for_usage_at(
                        Some(&candidate),
                        usage,
                        None,
                        CostMode::Calculate,
                        Some(pricing),
                        Some(timestamp),
                    );
                }
            }
            0.0
        }
    }
}

fn missing_gemini_pricing(
    model: &str,
    usage: TokenUsageRaw,
    mode: CostMode,
    pricing: &PricingMap,
) -> Option<String> {
    if mode == CostMode::Display {
        return None;
    }
    missing_pricing_model_for_candidates(
        model,
        model_candidates(model),
        crate::total_usage_tokens(usage),
        Some(pricing),
    )
}

fn strip_google_model_prefix(model: &str) -> &str {
    let mut current = model.trim();
    loop {
        let next = [
            "openrouter/google/",
            "vertex_ai/google/",
            "vertex_ai/",
            "google/",
            "gemini/",
            "models/",
        ]
        .into_iter()
        .find_map(|prefix| current.strip_prefix(prefix).filter(|rest| !rest.is_empty()));
        match next {
            Some(rest) => current = rest,
            None => return current,
        }
    }
}

fn model_candidates(model: &str) -> Vec<String> {
    let trimmed = model.trim();
    let bare = strip_google_model_prefix(trimmed);
    let mut candidates = Vec::with_capacity(PROVIDER_PREFIXES.len() + 2);
    if bare != trimmed {
        candidates.push(trimmed.to_string());
    }
    candidates.extend(
        PROVIDER_PREFIXES
            .iter()
            .map(|prefix| format!("{prefix}/{bare}")),
    );
    candidates.push(bare.to_string());
    let mut seen = std::collections::HashSet::new();
    candidates.retain(|candidate| seen.insert(candidate.clone()));
    candidates
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn falls_back_to_total_tokens_when_gemini_parts_are_missing() {
        let event = build_event(
            Some("gemini-test"),
            "session-a",
            TimestampMs::UNIX_EPOCH,
            false,
            GeminiTokens {
                total: Some(654),
                ..GeminiTokens::default()
            },
            normalize_session_input,
            None,
            None,
        )
        .unwrap();

        assert_eq!(event.output_tokens, 654);
        assert_eq!(event.reasoning_tokens, 0);
    }

    #[test]
    fn type_discriminator_is_untrimmed_and_tolerates_non_strings() {
        // Exact match still works.
        let exact = serde_json::from_str::<GeminiRecord>(r#"{"type":"gemini"}"#).unwrap();
        assert_eq!(exact.r#type.as_deref(), Some("gemini"));

        // Surrounding whitespace must NOT be trimmed, so a padded value does not
        // spuriously match the "gemini" discriminator. This mirrors the original
        // raw `Value::as_str` comparison rather than the trimming
        // `non_empty_string` helper.
        let padded = serde_json::from_str::<GeminiRecord>(r#"{"type":" gemini "}"#).unwrap();
        assert_eq!(padded.r#type.as_deref(), Some(" gemini "));
        assert_ne!(padded.r#type.as_deref(), Some("gemini"));

        // A non-string type becomes None without failing the line, so the record
        // still falls through to stats parsing.
        let numeric = serde_json::from_str::<GeminiRecord>(r#"{"type":5,"stats":{}}"#).unwrap();
        assert_eq!(numeric.r#type, None);
        assert!(numeric.stats.is_some());
    }

    #[test]
    fn normalizes_google_prefixes_in_model_candidates_and_prices_offline() {
        assert_eq!(
            model_candidates("models/gemini-2.5-pro"),
            vec![
                "models/gemini-2.5-pro",
                "google/gemini-2.5-pro",
                "gemini/gemini-2.5-pro",
                "vertex_ai/gemini-2.5-pro",
                "openrouter/google/gemini-2.5-pro",
                "gemini-2.5-pro",
            ]
        );
        assert_eq!(
            model_candidates("google/gemini-3-flash-preview"),
            vec![
                "google/gemini-3-flash-preview",
                "gemini/gemini-3-flash-preview",
                "vertex_ai/gemini-3-flash-preview",
                "openrouter/google/gemini-3-flash-preview",
                "gemini-3-flash-preview",
            ]
        );
        assert_eq!(
            model_candidates("gemini/gemini-4-neon"),
            vec![
                "gemini/gemini-4-neon",
                "google/gemini-4-neon",
                "vertex_ai/gemini-4-neon",
                "openrouter/google/gemini-4-neon",
                "gemini-4-neon",
            ]
        );
        assert_eq!(
            model_candidates("vertex_ai/gemini-4-argon"),
            vec![
                "vertex_ai/gemini-4-argon",
                "google/gemini-4-argon",
                "gemini/gemini-4-argon",
                "openrouter/google/gemini-4-argon",
                "gemini-4-argon",
            ]
        );

        let pricing = PricingMap::load_embedded();
        let usage = TokenUsageRaw {
            input_tokens: 1_000_000,
            output_tokens: 100_000,
            ..TokenUsageRaw::default()
        };
        for model in [
            "models/gemini-2.5-pro",
            "google/gemini-3-flash-preview",
            "gemini/gemini-4-neon",
            "vertex_ai/gemini-4-argon",
            "vertex_ai/gemma-4-26b-a4b-it",
        ] {
            let cost = calculate_gemini_cost(
                model,
                usage,
                CostMode::Calculate,
                &pricing,
                TimestampMs::UNIX_EPOCH,
            );
            assert!(cost > 0.0, "expected non-zero offline cost for {model}");
            assert!(
                missing_gemini_pricing(model, usage, CostMode::Calculate, &pricing).is_none(),
                "expected pricing found for {model}"
            );
        }
    }

    #[test]
    fn bills_gemini_3_8_flash_across_jan_2027_cutover_and_honors_user_override() {
        let pricing = PricingMap::load_embedded();
        let before = crate::parse_ts_timestamp("2026-12-31T23:59:59.999Z").unwrap();
        let after = crate::parse_ts_timestamp("2027-01-01T00:00:00.000Z").unwrap();
        let usage = TokenUsageRaw {
            input_tokens: 1_000_000,
            output_tokens: 1_000_000,
            cache_read_input_tokens: 1_000_000,
            ..TokenUsageRaw::default()
        };

        let dec = calculate_gemini_cost(
            "gemini-3.8-flash",
            usage,
            CostMode::Calculate,
            &pricing,
            before,
        );
        let jan = calculate_gemini_cost(
            "gemini-3.8-flash",
            usage,
            CostMode::Calculate,
            &pricing,
            after,
        );
        assert!((dec - 4.575).abs() < 1e-12, "dec={dec}");
        assert!((jan - 9.15).abs() < 1e-12, "jan={jan}");

        let mut overrides = std::collections::BTreeMap::new();
        overrides.insert(
            "gemini-3.8-flash".to_string(),
            crate::cli::PricingOverride {
                input_cost_per_token: Some(2.0e-6),
                output_cost_per_token: Some(10.0e-6),
                cache_read_input_token_cost: Some(0.5e-6),
                ..Default::default()
            },
        );
        let custom_pricing = PricingMap::load_with_overrides(true, false, overrides.iter());
        let custom_jan = calculate_gemini_cost(
            "gemini-3.8-flash",
            usage,
            CostMode::Calculate,
            &custom_pricing,
            after,
        );
        assert!((custom_jan - 12.5).abs() < 1e-12, "custom_jan={custom_jan}");
    }
}
