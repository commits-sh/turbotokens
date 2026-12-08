//! `turbotokens chat import` — estimate token usage from ChatGPT and Claude
//! data exports (`conversations.json`) and optionally push ledger rows to
//! commits.sh (`POST /api/usage/chat`).
//!
//! No chat text, titles, or IDs ever leave the machine: output and uploads
//! contain only aggregated `(day, app, model)` ledger rows.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    env, fs, io,
    path::Path,
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    Context as _, Result,
    cli::ChatImportArgs,
    cli_error, format_number,
    http::{self, HttpPostResponse},
};

pub(crate) const DEFAULT_ENDPOINT: &str = "https://commits.sh/api/usage/chat";
pub(crate) const DEVICE_TOKEN_ENV: &str = "COMMITS_SH_DEVICE_TOKEN";
const IMAGE_INPUT_TOKENS: u64 = 1_000;
const MAX_ROWS_PER_PUSH: usize = 2_000;
const PUSH_BATCH_DELAY: Duration = Duration::from_secs(61);
const MAX_ROW_AGE_DAYS: i64 = 799;
const MAX_FUTURE_DAYS: i64 = 1;
const PAYLOAD_VERSION: u32 = 1;
const PAYLOAD_SOURCE: &str = "export";
const CLIENT_NAME: &str = "turbotokens";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ChatLedgerRow {
    pub day: String,
    pub app: String,
    pub model: String,
    pub input: u64,
    pub output: u64,
    pub messages: u64,
    pub conversations: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ChatUsageClient {
    pub name: String,
    pub version: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ChatUsagePayload {
    pub v: u32,
    pub source: String,
    pub client: ChatUsageClient,
    pub rows: Vec<ChatLedgerRow>,
}

#[derive(Debug, Default)]
struct RowAcc {
    input: u64,
    output: u64,
    messages: u64,
    conversations: u64,
    last_conv_idx: Option<usize>,
}

impl RowAcc {
    fn record(&mut self, input: u64, output: u64, conv_idx: usize) {
        self.input = self.input.saturating_add(input);
        self.output = self.output.saturating_add(output);
        self.messages = self.messages.saturating_add(1);
        if self.last_conv_idx != Some(conv_idx) {
            self.conversations = self.conversations.saturating_add(1);
            self.last_conv_idx = Some(conv_idx);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PushSummary {
    batches: usize,
    rows_sent: usize,
    stored: Option<u64>,
    preview: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct SkippedRows {
    pub older_count: usize,
    pub first_older_day: Option<String>,
    pub future_count: usize,
    pub last_future_day: Option<String>,
    pub invalid_count: usize,
}

impl SkippedRows {
    pub(crate) fn total(&self) -> usize {
        self.older_count + self.future_count + self.invalid_count
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.total() == 0
    }

    pub(crate) fn format_note(&self) -> Option<String> {
        let total = self.total();
        if total == 0 {
            return None;
        }
        let plural = |n: usize| if n == 1 { "row" } else { "rows" };

        if self.future_count == 0 && self.invalid_count == 0 {
            let first_day = self.first_older_day.as_deref().unwrap_or("unknown");
            return Some(format!(
                "skipped {} {} older than 800 days (first day {first_day})",
                self.older_count,
                plural(self.older_count)
            ));
        }

        if self.older_count == 0 && self.invalid_count == 0 {
            let last_day = self.last_future_day.as_deref().unwrap_or("unknown");
            return Some(format!(
                "skipped {} {} later than today+1 (last day {last_day})",
                self.future_count,
                plural(self.future_count)
            ));
        }

        if self.older_count == 0 && self.future_count == 0 {
            return Some(format!(
                "skipped {} {} with invalid day",
                self.invalid_count,
                plural(self.invalid_count)
            ));
        }

        let mut parts: Vec<String> = Vec::new();
        if self.older_count > 0 {
            let first_day = self.first_older_day.as_deref().unwrap_or("unknown");
            parts.push(format!(
                "{} older than 800 days, first day {first_day}",
                self.older_count
            ));
        }
        if self.future_count > 0 {
            let last_day = self.last_future_day.as_deref().unwrap_or("unknown");
            parts.push(format!(
                "{} later than today+1, last day {last_day}",
                self.future_count
            ));
        }
        if self.invalid_count > 0 {
            parts.push(format!("{} with invalid day", self.invalid_count));
        }

        Some(format!(
            "skipped {} {} outside upload window ({})",
            total,
            plural(total),
            parts.join("; ")
        ))
    }
}

pub(super) fn run(args: &ChatImportArgs) -> Result<()> {
    let mut stdout = io::stdout().lock();
    let mut stderr = io::stderr().lock();
    run_with_io(args, utc_today_days(), &mut stdout, &mut stderr)
}

fn run_with_io(
    args: &ChatImportArgs,
    today_days: i64,
    out: &mut dyn io::Write,
    err: &mut dyn io::Write,
) -> Result<()> {
    let all_rows = load_export_file(&args.path)?;
    let (payload, skipped) = build_windowed_payload(&all_rows, today_days);
    let skipped_note = skipped.format_note();

    if args.push {
        let token = resolve_token(args.token.as_deref())?;
        let endpoint = args.endpoint.as_deref().unwrap_or(DEFAULT_ENDPOINT);
        if let Some(note) = &skipped_note {
            writeln!(err, "{note}")?;
        }
        let summary = push_payload(&payload, endpoint, &token)?;
        if args.json {
            let mut msg = format!(
                "Pushed {} rows in {} batch{} to {endpoint}",
                summary.rows_sent,
                summary.batches,
                if summary.batches == 1 { "" } else { "es" }
            );
            if let Some(stored) = summary.stored {
                msg.push_str(&format!(" (stored: {stored})"));
            }
            if summary.preview {
                msg.push_str(" [preview]");
            }
            writeln!(err, "{msg}")?;
        } else {
            write!(out, "{}", format_human_summary(&all_rows, &skipped))?;
            writeln!(out)?;
            if summary.rows_sent == 0 {
                writeln!(out, "Nothing to push (0 rows).")?;
            } else {
                let mut msg = format!(
                    "Pushed {} rows in {} batch{} to {endpoint}",
                    format_number(summary.rows_sent as u64),
                    summary.batches,
                    if summary.batches == 1 { "" } else { "es" }
                );
                if let Some(stored) = summary.stored {
                    msg.push_str(&format!(" (stored: {})", format_number(stored)));
                }
                if summary.preview {
                    msg.push_str(" [preview: server accepted without writing]");
                }
                writeln!(out, "{msg}.")?;
            }
            return Ok(());
        }
    }

    if args.json {
        if !args.push
            && let Some(note) = &skipped_note
        {
            writeln!(err, "{note}")?;
        }
        writeln!(out, "{}", serde_json::to_string_pretty(&payload)?)?;
    } else {
        write!(out, "{}", format_human_summary(&all_rows, &skipped))?;
    }
    Ok(())
}

/// Deterministic token estimator shared across commits.sh clients (JS and Rust).
///
/// Walks the string by Unicode code point:
/// - a run of whitespace counts as ONE latin char
/// - a code point in U+3040..=U+30FF, U+3400..=U+4DBF, U+4E00..=U+9FFF,
///   U+AC00..=U+D7AF, or U+F900..=U+FAFF counts as one cjk
/// - anything else counts as one latin
///
/// Returns `cjk + ceil(latin / 4)`.
pub(crate) fn estimate_tokens(text: &str) -> u64 {
    let mut cjk: u64 = 0;
    let mut latin: u64 = 0;
    let mut in_whitespace = false;

    for ch in text.chars() {
        if ch.is_whitespace() {
            if !in_whitespace {
                latin += 1;
                in_whitespace = true;
            }
            continue;
        }
        in_whitespace = false;
        if is_cjk_codepoint(ch as u32) {
            cjk += 1;
        } else {
            latin += 1;
        }
    }

    cjk + latin.div_ceil(4)
}

fn is_cjk_codepoint(cp: u32) -> bool {
    matches!(
        cp,
        0x3040..=0x30FF
            | 0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xAC00..=0xD7AF
            | 0xF900..=0xFAFF
    )
}

fn build_payload(rows: Vec<ChatLedgerRow>) -> ChatUsagePayload {
    ChatUsagePayload {
        v: PAYLOAD_VERSION,
        source: PAYLOAD_SOURCE.to_string(),
        client: ChatUsageClient {
            name: CLIENT_NAME.to_string(),
            version: env!("TURBOTOKENS_VERSION").to_string(),
        },
        rows,
    }
}

fn build_windowed_payload(
    rows: &[ChatLedgerRow],
    today_days: i64,
) -> (ChatUsagePayload, SkippedRows) {
    let (kept, skipped) = filter_rows_for_window(rows, today_days);
    (build_payload(kept), skipped)
}

fn filter_rows_for_window(
    rows: &[ChatLedgerRow],
    today_days: i64,
) -> (Vec<ChatLedgerRow>, SkippedRows) {
    let min_day = today_days - MAX_ROW_AGE_DAYS;
    let max_day = today_days + MAX_FUTURE_DAYS;

    let mut kept = Vec::with_capacity(rows.len());
    let mut skipped = SkippedRows::default();
    let mut min_older_day_num: Option<i64> = None;
    let mut max_future_day_num: Option<i64> = None;

    for row in rows {
        let Some(day_num) = parse_iso_day(&row.day) else {
            skipped.invalid_count += 1;
            continue;
        };
        if day_num < min_day {
            skipped.older_count += 1;
            if min_older_day_num.is_none_or(|prev| day_num < prev) {
                min_older_day_num = Some(day_num);
                skipped.first_older_day = Some(row.day.clone());
            }
        } else if day_num > max_day {
            skipped.future_count += 1;
            if max_future_day_num.is_none_or(|prev| day_num > prev) {
                max_future_day_num = Some(day_num);
                skipped.last_future_day = Some(row.day.clone());
            }
        } else {
            kept.push(row.clone());
        }
    }

    (kept, skipped)
}

fn load_export_file(path: &Path) -> Result<Vec<ChatLedgerRow>> {
    if is_zip_extension(path) {
        return Err(cli_error(zip_unsupported_message(path)));
    }
    if path.is_dir() {
        return Err(cli_error(format!(
            "'{}' is a directory; pass the path to conversations.json",
            path.display()
        )));
    }
    let bytes = fs::read(path).context(format!("Failed to read {}", path.display()))?;
    if looks_like_zip_bytes(&bytes) {
        return Err(cli_error(zip_unsupported_message(path)));
    }
    let text = std::str::from_utf8(&bytes)
        .context(format!("{} is not valid UTF-8 JSON", path.display()))?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    parse_export_json(text)
}

fn is_zip_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("zip"))
}

fn looks_like_zip_bytes(bytes: &[u8]) -> bool {
    bytes.starts_with(b"PK\x03\x04")
        || bytes.starts_with(b"PK\x05\x06")
        || bytes.starts_with(b"PK\x07\x08")
}

fn zip_unsupported_message(path: &Path) -> String {
    format!(
        "Reading .zip archives directly is not supported ({}): no zip crate is linked in this build. Extract conversations.json from the export archive and pass its path instead.",
        path.display()
    )
}

pub(crate) fn parse_export_json(text: &str) -> Result<Vec<ChatLedgerRow>> {
    let value: Value = serde_json::from_str(text)
        .map_err(|err| cli_error(format!("Invalid export JSON: {err}")))?;
    parse_export_value(&value)
}

fn parse_export_value(value: &Value) -> Result<Vec<ChatLedgerRow>> {
    let Some(conversations) = value.as_array() else {
        return Err(cli_error(
            "Expected a JSON array of conversations (ChatGPT or Claude conversations.json)",
        ));
    };

    let mut buckets: BTreeMap<(String, &'static str, String), RowAcc> = BTreeMap::new();
    for (conv_idx, conv) in conversations.iter().enumerate() {
        let Some(obj) = conv.as_object() else {
            return Err(cli_error(
                "Unrecognized export format: expected conversation objects in top-level array",
            ));
        };
        if obj.get("mapping").is_some_and(Value::is_object) {
            process_chatgpt_conversation(obj, conv_idx, &mut buckets);
        } else if obj.get("chat_messages").is_some_and(Value::is_array) {
            process_claude_conversation(obj, conv_idx, &mut buckets);
        } else {
            return Err(cli_error(
                "Unrecognized export format: expected ChatGPT conversations (with 'mapping') or Claude conversations (with 'chat_messages')",
            ));
        }
    }

    Ok(buckets
        .into_iter()
        .map(|((day, app, model), acc)| ChatLedgerRow {
            day,
            app: app.to_string(),
            model,
            input: acc.input,
            output: acc.output,
            messages: acc.messages,
            conversations: acc.conversations,
        })
        .collect())
}

// ---------------------------------------------------------------------------
// ChatGPT export parser
// ---------------------------------------------------------------------------

struct ChatGptNode<'a> {
    parent: Option<&'a str>,
    is_assistant: bool,
    counts_as_ancestor: bool,
    text_tokens: u64,
    image_count: u64,
    day: Option<String>,
    model: String,
}

impl ChatGptNode<'_> {
    fn ancestor_contribution(&self) -> u64 {
        if !self.counts_as_ancestor {
            return 0;
        }
        self.text_tokens
            .saturating_add(self.image_count.saturating_mul(IMAGE_INPUT_TOKENS))
    }
}

fn process_chatgpt_conversation(
    conv: &serde_json::Map<String, Value>,
    conv_idx: usize,
    buckets: &mut BTreeMap<(String, &'static str, String), RowAcc>,
) {
    let Some(mapping) = conv.get("mapping").and_then(Value::as_object) else {
        return;
    };
    let conv_default_model = conv.get("default_model_slug").and_then(Value::as_str);
    let conv_fallback_day = utc_day_from_value(conv.get("create_time"))
        .or_else(|| utc_day_from_value(conv.get("update_time")));

    let mut nodes: HashMap<&str, ChatGptNode<'_>> = HashMap::with_capacity(mapping.len());
    for (node_id, node_val) in mapping {
        let Some(node_obj) = node_val.as_object() else {
            continue;
        };
        let parent = node_obj
            .get("parent")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let Some(message) = node_obj.get("message").and_then(Value::as_object) else {
            nodes.insert(
                node_id.as_str(),
                ChatGptNode {
                    parent,
                    is_assistant: false,
                    counts_as_ancestor: false,
                    text_tokens: 0,
                    image_count: 0,
                    day: None,
                    model: "unknown".to_string(),
                },
            );
            continue;
        };

        let role = message
            .get("author")
            .and_then(Value::as_object)
            .and_then(|author| author.get("role"))
            .and_then(Value::as_str);
        let metadata = message.get("metadata").and_then(Value::as_object);
        let hidden = metadata
            .and_then(|m| m.get("is_visually_hidden_from_conversation"))
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let is_system = matches!(role, Some("system"));
        let is_assistant = !hidden && matches!(role, Some("assistant"));
        let counts_as_ancestor = !hidden && !is_system && role.is_some();

        let (text_tokens, image_count) = if !hidden && !is_system {
            extract_chatgpt_message_usage(message, metadata)
        } else {
            (0, 0)
        };

        let day = utc_day_from_value(message.get("create_time"))
            .or_else(|| utc_day_from_value(message.get("update_time")))
            .or_else(|| conv_fallback_day.clone());

        let msg_model = metadata
            .and_then(|m| {
                m.get("model_slug")
                    .and_then(Value::as_str)
                    .or_else(|| m.get("default_model_slug").and_then(Value::as_str))
            })
            .or(conv_default_model);

        nodes.insert(
            node_id.as_str(),
            ChatGptNode {
                parent,
                is_assistant,
                counts_as_ancestor,
                text_tokens,
                image_count,
                day,
                model: normalize_model(msg_model),
            },
        );
    }

    // Memoized prefix sums: `chain_total[id]` is the token contribution of `id`
    // plus all of its ancestors. An assistant node's input is `chain_total[parent]`.
    let mut chain_total: HashMap<&str, u64> = HashMap::with_capacity(nodes.len());
    for node in nodes.values() {
        if !node.is_assistant || node.text_tokens == 0 {
            continue;
        }
        let Some(day) = node.day.as_deref() else {
            continue;
        };
        let input = node
            .parent
            .map(|parent_id| chatgpt_chain_total(parent_id, &nodes, &mut chain_total))
            .unwrap_or(0);
        let key = (day.to_string(), "chatgpt", node.model.clone());
        buckets
            .entry(key)
            .or_default()
            .record(input, node.text_tokens, conv_idx);
    }
}

fn chatgpt_chain_total<'a>(
    start: &'a str,
    nodes: &HashMap<&'a str, ChatGptNode<'a>>,
    memo: &mut HashMap<&'a str, u64>,
) -> u64 {
    if let Some(&cached) = memo.get(start) {
        return cached;
    }

    let mut path: Vec<&'a str> = Vec::new();
    let mut visiting: HashSet<&'a str> = HashSet::new();
    let mut cursor = Some(start);
    let mut acc: u64 = 0;

    while let Some(id) = cursor {
        if let Some(&cached) = memo.get(id) {
            acc = cached;
            break;
        }
        if !visiting.insert(id) {
            // Cycle guard: stop walking without panicking or looping forever.
            break;
        }
        let Some(node) = nodes.get(id) else {
            break;
        };
        path.push(id);
        cursor = node.parent;
    }

    for &id in path.iter().rev() {
        let contribution = nodes.get(id).map_or(0, ChatGptNode::ancestor_contribution);
        acc = acc.saturating_add(contribution);
        memo.insert(id, acc);
    }

    memo.get(start).copied().unwrap_or(0)
}

fn extract_chatgpt_message_usage(
    message: &serde_json::Map<String, Value>,
    metadata: Option<&serde_json::Map<String, Value>>,
) -> (u64, u64) {
    let mut text_tokens: u64 = 0;
    let mut part_images: u64 = 0;
    let mut seen_asset_pointers: Vec<String> = Vec::new();

    if let Some(content) = message.get("content").and_then(Value::as_object) {
        if let Some(parts) = content.get("parts").and_then(Value::as_array) {
            for part in parts {
                match part {
                    Value::String(text) => {
                        text_tokens = text_tokens.saturating_add(estimate_tokens(text));
                    }
                    Value::Object(obj) => {
                        if is_chatgpt_image_part(obj) {
                            part_images = part_images.saturating_add(1);
                            if let Some(ptr) = obj.get("asset_pointer").and_then(Value::as_str) {
                                seen_asset_pointers.push(ptr.to_string());
                            }
                        } else if let Some(text) = obj.get("text").and_then(Value::as_str) {
                            text_tokens = text_tokens.saturating_add(estimate_tokens(text));
                        } else if let Some(inner) = obj.get("content").and_then(Value::as_str) {
                            text_tokens = text_tokens.saturating_add(estimate_tokens(inner));
                        }
                    }
                    _ => {}
                }
            }
        }
        if let Some(text) = content.get("text").and_then(Value::as_str) {
            text_tokens = text_tokens.saturating_add(estimate_tokens(text));
        }
        if let Some(thoughts) = content.get("thoughts").and_then(Value::as_array) {
            for thought in thoughts {
                match thought {
                    Value::String(text) => {
                        text_tokens = text_tokens.saturating_add(estimate_tokens(text));
                    }
                    Value::Object(obj) => {
                        if let Some(summary) = obj.get("summary").and_then(Value::as_str) {
                            text_tokens = text_tokens.saturating_add(estimate_tokens(summary));
                        }
                        if let Some(body) = obj.get("content").and_then(Value::as_str) {
                            text_tokens = text_tokens.saturating_add(estimate_tokens(body));
                        }
                    }
                    _ => {}
                }
            }
        }
        if let Some(result) = content.get("result").and_then(Value::as_str) {
            text_tokens = text_tokens.saturating_add(estimate_tokens(result));
        }
        if let Some(body) = content.get("content").and_then(Value::as_str) {
            text_tokens = text_tokens.saturating_add(estimate_tokens(body));
        }
    }

    let mut extra_attachment_images: u64 = 0;
    if let Some(attachments) = metadata
        .and_then(|m| m.get("attachments"))
        .and_then(Value::as_array)
    {
        for att in attachments {
            let Some(att_obj) = att.as_object() else {
                continue;
            };
            if let Some(text) = att_obj
                .get("extracted_content")
                .and_then(Value::as_str)
                .or_else(|| att_obj.get("text").and_then(Value::as_str))
            {
                text_tokens = text_tokens.saturating_add(estimate_tokens(text));
            }
            if is_image_attachment_obj(att_obj) {
                let already_in_parts = att_obj
                    .get("id")
                    .and_then(Value::as_str)
                    .is_some_and(|id| seen_asset_pointers.iter().any(|ptr| ptr.contains(id)));
                if !already_in_parts && (part_images == 0 || att_obj.get("id").is_some()) {
                    extra_attachment_images = extra_attachment_images.saturating_add(1);
                }
            }
        }
    }

    (
        text_tokens,
        part_images.saturating_add(extra_attachment_images),
    )
}

fn is_chatgpt_image_part(obj: &serde_json::Map<String, Value>) -> bool {
    if let Some(ct) = obj.get("content_type").and_then(Value::as_str)
        && ct.eq_ignore_ascii_case("image_asset_pointer")
    {
        return true;
    }
    if let Some(ty) = obj.get("type").and_then(Value::as_str)
        && matches!(
            ty.to_ascii_lowercase().as_str(),
            "image" | "image_url" | "input_image"
        )
    {
        return true;
    }
    false
}

fn is_image_attachment_obj(obj: &serde_json::Map<String, Value>) -> bool {
    for key in ["mimeType", "mime_type", "file_type", "content_type"] {
        if let Some(mime) = obj.get(key).and_then(Value::as_str)
            && mime.to_ascii_lowercase().starts_with("image/")
        {
            return true;
        }
    }
    if let Some(kind) = obj.get("file_kind").and_then(Value::as_str)
        && kind.eq_ignore_ascii_case("image")
    {
        return true;
    }
    for key in ["name", "file_name"] {
        if let Some(name) = obj.get(key).and_then(Value::as_str)
            && has_image_extension(name)
        {
            return true;
        }
    }
    false
}

fn has_image_extension(name: &str) -> bool {
    let Some((_, ext)) = name.rsplit_once('.') else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "heic" | "heif" | "avif" | "tif" | "tiff"
    )
}

// ---------------------------------------------------------------------------
// Claude export parser
// ---------------------------------------------------------------------------

struct ClaudeMessageSummary<'a> {
    parent_uuid: Option<&'a str>,
    is_assistant: bool,
    counts_as_ancestor: bool,
    text_tokens: u64,
    image_count: u64,
    day: Option<String>,
    model: String,
}

impl ClaudeMessageSummary<'_> {
    fn ancestor_contribution(&self) -> u64 {
        if !self.counts_as_ancestor {
            return 0;
        }
        self.text_tokens
            .saturating_add(self.image_count.saturating_mul(IMAGE_INPUT_TOKENS))
    }
}

fn process_claude_conversation(
    conv: &serde_json::Map<String, Value>,
    conv_idx: usize,
    buckets: &mut BTreeMap<(String, &'static str, String), RowAcc>,
) {
    let Some(chat_messages) = conv.get("chat_messages").and_then(Value::as_array) else {
        return;
    };
    let conv_fallback_day = utc_day_from_value(conv.get("created_at"))
        .or_else(|| utc_day_from_value(conv.get("updated_at")));
    let conv_model = conv.get("model").and_then(Value::as_str);

    let mut messages: Vec<ClaudeMessageSummary<'_>> = Vec::with_capacity(chat_messages.len());
    let mut uuid_to_idx: HashMap<&str, usize> = HashMap::with_capacity(chat_messages.len());

    for msg_val in chat_messages {
        let Some(msg) = msg_val.as_object() else {
            continue;
        };
        let uuid = msg
            .get("uuid")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let parent_uuid = msg
            .get("parent_message_uuid")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let sender = msg.get("sender").and_then(Value::as_str);
        let is_system = matches!(sender, Some("system"));
        let is_assistant = matches!(sender, Some("assistant"));
        let counts_as_ancestor = !is_system && sender.is_some();

        let (text_tokens, image_count) = if !is_system {
            extract_claude_message_usage(msg)
        } else {
            (0, 0)
        };
        let day = utc_day_from_value(msg.get("created_at"))
            .or_else(|| utc_day_from_value(msg.get("updated_at")))
            .or_else(|| conv_fallback_day.clone());
        let model = normalize_model(msg.get("model").and_then(Value::as_str).or(conv_model));

        let idx = messages.len();
        if let Some(id) = uuid {
            uuid_to_idx.insert(id, idx);
        }
        messages.push(ClaudeMessageSummary {
            parent_uuid,
            is_assistant,
            counts_as_ancestor,
            text_tokens,
            image_count,
            day,
            model,
        });
    }

    // Use parent pointers when at least one message references another message's
    // UUID in this conversation; otherwise treat `chat_messages` as a linear chain.
    let use_tree = messages.iter().enumerate().any(|(idx, msg)| {
        msg.parent_uuid
            .and_then(|parent| uuid_to_idx.get(parent).copied())
            .is_some_and(|parent_idx| parent_idx != idx)
    });

    let parents: Vec<Option<usize>> = if use_tree {
        messages
            .iter()
            .enumerate()
            .map(|(idx, msg)| {
                msg.parent_uuid
                    .and_then(|parent| uuid_to_idx.get(parent).copied())
                    .filter(|&parent_idx| parent_idx != idx)
            })
            .collect()
    } else {
        (0..messages.len()).map(|idx| idx.checked_sub(1)).collect()
    };

    let mut memo: Vec<Option<u64>> = vec![None; messages.len()];
    for (idx, msg) in messages.iter().enumerate() {
        if !msg.is_assistant || msg.text_tokens == 0 {
            continue;
        }
        let Some(day) = msg.day.as_deref() else {
            continue;
        };
        let input = parents[idx]
            .map(|parent_idx| claude_chain_total(parent_idx, &messages, &parents, &mut memo))
            .unwrap_or(0);
        let key = (day.to_string(), "claude", msg.model.clone());
        buckets
            .entry(key)
            .or_default()
            .record(input, msg.text_tokens, conv_idx);
    }
}

fn claude_chain_total(
    start: usize,
    messages: &[ClaudeMessageSummary<'_>],
    parents: &[Option<usize>],
    memo: &mut [Option<u64>],
) -> u64 {
    if let Some(cached) = memo[start] {
        return cached;
    }

    let mut path: Vec<usize> = Vec::new();
    let mut visiting: HashSet<usize> = HashSet::new();
    let mut cursor = Some(start);
    let mut acc: u64 = 0;

    while let Some(idx) = cursor {
        if let Some(cached) = memo[idx] {
            acc = cached;
            break;
        }
        if !visiting.insert(idx) {
            break;
        }
        path.push(idx);
        cursor = parents[idx];
    }

    for &idx in path.iter().rev() {
        acc = acc.saturating_add(messages[idx].ancestor_contribution());
        memo[idx] = Some(acc);
    }

    memo[start].unwrap_or(0)
}

fn extract_claude_message_usage(msg: &serde_json::Map<String, Value>) -> (u64, u64) {
    let mut body_tokens: u64 = 0;
    let mut image_count: u64 = 0;

    if let Some(blocks) = msg.get("content").and_then(Value::as_array) {
        let (tokens, images) = extract_claude_content_blocks(blocks);
        body_tokens = body_tokens.saturating_add(tokens);
        image_count = image_count.saturating_add(images);
    }

    // Claude exports often carry both `content[]` and a flattened `text` mirror.
    // Use `text` only when `content[]` was absent/empty or produced no tokens/images.
    if body_tokens == 0
        && image_count == 0
        && let Some(text) = msg.get("text").and_then(Value::as_str)
    {
        body_tokens = estimate_tokens(text);
    }

    let mut text_tokens = body_tokens;
    let mut seen_image_names: HashSet<String> = HashSet::new();

    if let Some(attachments) = msg.get("attachments").and_then(Value::as_array) {
        for att in attachments {
            let Some(att_obj) = att.as_object() else {
                continue;
            };
            let extracted = att_obj.get("extracted_content").and_then(Value::as_str);
            if let Some(content) = extracted
                && !content.is_empty()
            {
                text_tokens = text_tokens.saturating_add(estimate_tokens(content));
                continue;
            }
            if is_image_attachment_obj(att_obj) {
                image_count = image_count.saturating_add(1);
                if let Some(name) = att_obj
                    .get("file_name")
                    .or_else(|| att_obj.get("name"))
                    .and_then(Value::as_str)
                {
                    seen_image_names.insert(name.to_ascii_lowercase());
                }
            }
        }
    }

    if let Some(files) = msg.get("files").and_then(Value::as_array) {
        for file in files {
            let Some(file_obj) = file.as_object() else {
                continue;
            };
            if let Some(content) = file_obj.get("extracted_content").and_then(Value::as_str)
                && !content.is_empty()
            {
                text_tokens = text_tokens.saturating_add(estimate_tokens(content));
            }
            if is_image_attachment_obj(file_obj) {
                let name_key = file_obj
                    .get("file_name")
                    .or_else(|| file_obj.get("name"))
                    .and_then(Value::as_str)
                    .map(str::to_ascii_lowercase);
                let duplicate = name_key
                    .as_ref()
                    .is_some_and(|key| !seen_image_names.insert(key.clone()));
                if !duplicate {
                    image_count = image_count.saturating_add(1);
                }
            }
        }
    }

    (text_tokens, image_count)
}

fn extract_claude_content_blocks(blocks: &[Value]) -> (u64, u64) {
    let mut text_tokens: u64 = 0;
    let mut image_count: u64 = 0;

    for block in blocks {
        match block {
            Value::String(text) => {
                text_tokens = text_tokens.saturating_add(estimate_tokens(text));
            }
            Value::Object(obj) => {
                let block_type = obj.get("type").and_then(Value::as_str).unwrap_or("");
                match block_type {
                    "text" => {
                        if let Some(text) = obj.get("text").and_then(Value::as_str) {
                            text_tokens = text_tokens.saturating_add(estimate_tokens(text));
                        }
                    }
                    "thinking" => {
                        if let Some(thinking) = obj
                            .get("thinking")
                            .and_then(Value::as_str)
                            .or_else(|| obj.get("text").and_then(Value::as_str))
                        {
                            text_tokens = text_tokens.saturating_add(estimate_tokens(thinking));
                        }
                    }
                    "tool_use" => {
                        if let Some(name) = obj.get("name").and_then(Value::as_str) {
                            text_tokens = text_tokens.saturating_add(estimate_tokens(name));
                        }
                        if let Some(input) = obj.get("input") {
                            text_tokens =
                                text_tokens.saturating_add(estimate_tool_input_tokens(input));
                        }
                        if let Some(message) = obj.get("message").and_then(Value::as_str) {
                            text_tokens = text_tokens.saturating_add(estimate_tokens(message));
                        }
                        if let Some(text) = obj.get("text").and_then(Value::as_str) {
                            text_tokens = text_tokens.saturating_add(estimate_tokens(text));
                        }
                    }
                    "tool_result" => {
                        if let Some(content) = obj.get("content") {
                            match content {
                                Value::String(text) => {
                                    text_tokens = text_tokens.saturating_add(estimate_tokens(text));
                                }
                                Value::Array(sub_blocks) => {
                                    let (sub_tokens, sub_images) =
                                        extract_claude_content_blocks(sub_blocks);
                                    text_tokens = text_tokens.saturating_add(sub_tokens);
                                    image_count = image_count.saturating_add(sub_images);
                                }
                                Value::Object(sub_obj) => {
                                    if let Some(text) = sub_obj.get("text").and_then(Value::as_str)
                                    {
                                        text_tokens =
                                            text_tokens.saturating_add(estimate_tokens(text));
                                    }
                                }
                                _ => {}
                            }
                        }
                        if let Some(text) = obj.get("text").and_then(Value::as_str) {
                            text_tokens = text_tokens.saturating_add(estimate_tokens(text));
                        }
                    }
                    "image" | "image_url" => {
                        image_count = image_count.saturating_add(1);
                    }
                    _ => {
                        if let Some(text) = obj.get("text").and_then(Value::as_str) {
                            text_tokens = text_tokens.saturating_add(estimate_tokens(text));
                        }
                    }
                }
            }
            _ => {}
        }
    }

    (text_tokens, image_count)
}

fn estimate_tool_input_tokens(input: &Value) -> u64 {
    match input {
        Value::Null => 0,
        Value::String(s) => estimate_tokens(s),
        Value::Object(map) if map.is_empty() => 0,
        other => serde_json::to_string(other)
            .map(|serialized| estimate_tokens(&serialized))
            .unwrap_or(0),
    }
}

// ---------------------------------------------------------------------------
// Normalization & UTC date parsing
// ---------------------------------------------------------------------------

fn normalize_model(raw: Option<&str>) -> String {
    let Some(raw) = raw else {
        return "unknown".to_string();
    };
    let candidate = raw.trim().to_ascii_lowercase();
    if is_valid_model_slug(&candidate) {
        candidate
    } else {
        "unknown".to_string()
    }
}

fn is_valid_model_slug(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 {
        return false;
    }
    if !bytes[0].is_ascii_lowercase() && !bytes[0].is_ascii_digit() {
        return false;
    }
    bytes[1..].iter().all(|b| {
        b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(*b, b'.' | b'_' | b':' | b'-')
    })
}

fn utc_day_from_value(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::Number(num) => num.as_f64().and_then(utc_day_from_unix_f64),
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return None;
            }
            utc_day_from_rfc3339(trimmed)
                .or_else(|| trimmed.parse::<f64>().ok().and_then(utc_day_from_unix_f64))
        }
        _ => None,
    }
}

fn utc_day_from_unix_f64(seconds: f64) -> Option<String> {
    if !seconds.is_finite() {
        return None;
    }
    let floored = seconds.floor();
    if floored < i64::MIN as f64 || floored > i64::MAX as f64 {
        return None;
    }
    Some(utc_day_from_unix_secs(floored as i64))
}

fn utc_day_from_unix_secs(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}")
}

fn utc_day_from_rfc3339(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    if bytes.len() < 19 {
        return None;
    }
    if bytes[4] != b'-'
        || bytes[7] != b'-'
        || !matches!(bytes[10], b'T' | b't' | b' ')
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }
    let year = parse_ascii_u32(&bytes[0..4])? as i32;
    let month = parse_ascii_u32(&bytes[5..7])?;
    let day = parse_ascii_u32(&bytes[8..10])?;
    let hour = parse_ascii_u32(&bytes[11..13])?;
    let minute = parse_ascii_u32(&bytes[14..16])?;
    let second = parse_ascii_u32(&bytes[17..19])?;

    if !(1..=12).contains(&month)
        || day == 0
        || day > days_in_month(year, month)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }
    let second = second.min(59);

    let mut pos = 19;
    if bytes.get(pos) == Some(&b'.') {
        pos += 1;
        let frac_start = pos;
        while bytes.get(pos).is_some_and(u8::is_ascii_digit) {
            pos += 1;
        }
        if pos == frac_start {
            return None;
        }
    }

    let tz_bytes = &bytes[pos..];
    let offset_secs: i64 = if tz_bytes.is_empty() || tz_bytes == b"Z" || tz_bytes == b"z" {
        0
    } else if matches!(tz_bytes[0], b'+' | b'-') {
        let (tz_h, tz_m) = if tz_bytes.len() == 6 && tz_bytes[3] == b':' {
            (
                parse_ascii_u32(&tz_bytes[1..3])?,
                parse_ascii_u32(&tz_bytes[4..6])?,
            )
        } else if tz_bytes.len() == 5 {
            (
                parse_ascii_u32(&tz_bytes[1..3])?,
                parse_ascii_u32(&tz_bytes[3..5])?,
            )
        } else {
            return None;
        };
        if tz_h > 23 || tz_m > 59 {
            return None;
        }
        let magnitude = i64::from(tz_h) * 3_600 + i64::from(tz_m) * 60;
        if tz_bytes[0] == b'+' {
            magnitude
        } else {
            -magnitude
        }
    } else {
        return None;
    };

    let local_secs = days_from_civil(year, month, day)
        .checked_mul(86_400)?
        .checked_add(i64::from(hour) * 3_600 + i64::from(minute) * 60 + i64::from(second))?;
    let utc_secs = local_secs.checked_sub(offset_secs)?;
    Some(utc_day_from_unix_secs(utc_secs))
}

fn parse_ascii_u32(bytes: &[u8]) -> Option<u32> {
    let mut val: u32 = 0;
    for &b in bytes {
        if !b.is_ascii_digit() {
            return None;
        }
        val = val.checked_mul(10)?.checked_add(u32::from(b - b'0'))?;
    }
    Some(val)
}

fn days_in_month(year: i32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 => 29,
        2 => 28,
        _ => 0,
    }
}

fn days_from_civil(year: i32, month: u32, day: u32) -> i64 {
    let year = i64::from(year) - i64::from(month <= 2);
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let month_prime = i64::from(month) + if month > 2 { -3 } else { 9 };
    let day_of_year = (153 * month_prime + 2) / 5 + i64::from(day) - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

fn utc_today_days() -> i64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(dur) => (dur.as_secs() / 86_400) as i64,
        Err(err) => {
            let secs = err.duration().as_secs() as i64;
            (-secs).div_euclid(86_400)
        }
    }
}

fn parse_iso_day(day: &str) -> Option<i64> {
    let bytes = day.as_bytes();
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    let year = parse_ascii_u32(&bytes[0..4])? as i32;
    let month = parse_ascii_u32(&bytes[5..7])?;
    let day_num = parse_ascii_u32(&bytes[8..10])?;
    if !(1..=12).contains(&month) || day_num == 0 || day_num > days_in_month(year, month) {
        return None;
    }
    Some(days_from_civil(year, month, day_num))
}

fn civil_from_days(days: i64) -> (i32, u32, u32) {
    let days = days + 719_468;
    let era = days.div_euclid(146_097);
    let day_of_era = days - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let mut year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = month_prime + if month_prime < 10 { 3 } else { -9 };
    year += i64::from(month <= 2);
    (year as i32, month as u32, day as u32)
}

// ---------------------------------------------------------------------------
// Human summary & HTTP push
// ---------------------------------------------------------------------------

struct AppSummary {
    input: u64,
    output: u64,
    messages: u64,
    rows: u64,
    first_day: String,
    last_day: String,
}

fn format_human_summary(rows: &[ChatLedgerRow], skipped: &SkippedRows) -> String {
    if rows.is_empty() {
        return "No assistant messages found in export (0 rows, ≈ estimated).\n".to_string();
    }

    let mut per_app: BTreeMap<&str, AppSummary> = BTreeMap::new();
    for row in rows {
        per_app
            .entry(row.app.as_str())
            .and_modify(|summary| {
                summary.input = summary.input.saturating_add(row.input);
                summary.output = summary.output.saturating_add(row.output);
                summary.messages = summary.messages.saturating_add(row.messages);
                summary.rows += 1;
                if row.day < summary.first_day {
                    summary.first_day = row.day.clone();
                }
                if row.day > summary.last_day {
                    summary.last_day = row.day.clone();
                }
            })
            .or_insert_with(|| AppSummary {
                input: row.input,
                output: row.output,
                messages: row.messages,
                rows: 1,
                first_day: row.day.clone(),
                last_day: row.day.clone(),
            });
    }

    let mut out = String::from("Chat export summary (≈ estimated)\n");
    for (app, summary) in per_app {
        let range = if summary.first_day == summary.last_day {
            summary.first_day.clone()
        } else {
            format!("{} .. {}", summary.first_day, summary.last_day)
        };
        out.push_str(&format!(
            "\n  {app} ({range})\n    input:    ≈ {} tokens\n    output:   ≈ {} tokens\n    messages: {} ({} rows)\n",
            format_number(summary.input),
            format_number(summary.output),
            format_number(summary.messages),
            format_number(summary.rows),
        ));
    }
    if let Some(note) = skipped.format_note() {
        out.push('\n');
        out.push_str(&note);
        out.push('\n');
    }
    out
}

fn resolve_token(cli_token: Option<&str>) -> Result<String> {
    if let Some(token) = cli_token.map(str::trim).filter(|t| !t.is_empty()) {
        return Ok(token.to_string());
    }
    if let Ok(token) = env::var(DEVICE_TOKEN_ENV) {
        let trimmed = token.trim();
        if !trimmed.is_empty() {
            return Ok(trimmed.to_string());
        }
    }
    Err(cli_error(format!(
        "Missing device token for --push. Pass --token <token> or set {DEVICE_TOKEN_ENV}."
    )))
}

fn push_payload(payload: &ChatUsagePayload, endpoint: &str, token: &str) -> Result<PushSummary> {
    push_payload_with(
        payload,
        endpoint,
        token,
        http::post_json_with_bearer,
        thread::sleep,
    )
}

fn push_payload_with<P, S>(
    payload: &ChatUsagePayload,
    endpoint: &str,
    token: &str,
    mut post: P,
    mut sleep: S,
) -> Result<PushSummary>
where
    P: FnMut(&str, &str, &str) -> std::io::Result<HttpPostResponse>,
    S: FnMut(Duration),
{
    if payload.rows.is_empty() {
        return Ok(PushSummary {
            batches: 0,
            rows_sent: 0,
            stored: Some(0),
            preview: false,
        });
    }

    let total_batches = payload.rows.len().div_ceil(MAX_ROWS_PER_PUSH);
    let mut total_stored: u64 = 0;
    let mut saw_stored = false;
    let mut preview = false;

    for (batch_idx, chunk) in payload.rows.chunks(MAX_ROWS_PER_PUSH).enumerate() {
        if batch_idx > 0 {
            eprintln!(
                "Waiting {}s before pushing batch {}/{}...",
                PUSH_BATCH_DELAY.as_secs(),
                batch_idx + 1,
                total_batches
            );
            sleep(PUSH_BATCH_DELAY);
        }

        let batch_payload = ChatUsagePayload {
            v: payload.v,
            source: payload.source.clone(),
            client: payload.client.clone(),
            rows: chunk.to_vec(),
        };
        let body = serde_json::to_string(&batch_payload)?;
        let response = post(endpoint, token, &body).map_err(|err| {
            cli_error(format!(
                "Failed to POST chat usage batch {}/{} to {endpoint}: {err}",
                batch_idx + 1,
                total_batches
            ))
        })?;

        match response.status {
            200 | 202 => {
                if response.status == 202 {
                    preview = true;
                }
                if let Ok(reply) = serde_json::from_str::<Value>(&response.body) {
                    if let Some(stored) = reply.get("stored").and_then(Value::as_u64) {
                        total_stored = total_stored.saturating_add(stored);
                        saw_stored = true;
                    }
                    if reply.get("preview").and_then(Value::as_bool) == Some(true) {
                        preview = true;
                    }
                }
            }
            429 => {
                let retry = response
                    .retry_after
                    .as_deref()
                    .map(|value| format!(" (Retry-After: {value}s)"))
                    .unwrap_or_default();
                return Err(cli_error(format!(
                    "Rate limited by {endpoint} on batch {}/{} (HTTP 429){retry}",
                    batch_idx + 1,
                    total_batches
                )));
            }
            status => {
                let detail = extract_safe_error_detail(&response.body, token);
                return Err(cli_error(format!(
                    "Push failed on batch {}/{} to {endpoint}: HTTP {status}{detail}",
                    batch_idx + 1,
                    total_batches
                )));
            }
        }
    }

    Ok(PushSummary {
        batches: total_batches,
        rows_sent: payload.rows.len(),
        stored: saw_stored.then_some(total_stored),
        preview,
    })
}

fn extract_safe_error_detail(body: &str, token: &str) -> String {
    let Ok(json) = serde_json::from_str::<Value>(body) else {
        return String::new();
    };
    let Some(message) = json
        .get("error")
        .or_else(|| json.get("message"))
        .and_then(Value::as_str)
    else {
        return String::new();
    };
    if (!token.is_empty() && message.contains(token)) || message.trim().is_empty() {
        return String::new();
    }
    let truncated: String = message.trim().chars().take(160).collect();
    format!(" ({truncated})")
}

#[cfg(test)]
mod tests {
    use std::{
        io::{Read, Write},
        net::TcpListener,
        sync::{Arc, Mutex},
    };

    use serde_json::json;
    use turbotokens_test_support::{EnvVarGuard, EnvVarsGuard, fs_fixture};

    use super::*;

    // Exact five test cases from CHAT-USAGE.md.
    #[test]
    fn estimator_matches_contract_test_cases() {
        assert_eq!(estimate_tokens(""), 0);
        assert_eq!(estimate_tokens("hello world"), 3);
        assert_eq!(estimate_tokens("a  \n\t b"), 1);
        assert_eq!(estimate_tokens("你好世界"), 4);
        assert_eq!(estimate_tokens("hi 你好"), 3);
    }

    #[test]
    fn estimator_handles_all_cjk_ranges_and_whitespace() {
        // Hiragana (U+3042), Katakana (U+30A2), Ext A (U+3400), Hangul (U+AC00), Compat (U+F900)
        assert_eq!(estimate_tokens("あア㐀가豈"), 5);
        assert_eq!(estimate_tokens("   \t\n  "), 1);
        assert_eq!(estimate_tokens("abcd"), 1);
        assert_eq!(estimate_tokens("abcde"), 2);
    }

    #[test]
    fn chatgpt_branching_regeneration_image_cjk_and_utc_boundary() {
        // 2026-12-07T23:59:59.900Z -> 2026-12-07
        let day1_ts = 1_796_687_999.9_f64;
        // 2026-12-08T00:00:00.100Z -> 2026-12-08
        let day2_ts = 1_796_688_000.1_f64;

        let export = json!([
            {
                "title": "Secret Chat Title Must Not Leak",
                "create_time": day1_ts,
                "default_model_slug": "GPT-5",
                "mapping": {
                    "root": {
                        "id": "root",
                        "message": null,
                        "parent": null,
                        "children": ["sys"]
                    },
                    "sys": {
                        "id": "sys",
                        "parent": "root",
                        "children": ["u1"],
                        "message": {
                            "author": { "role": "system" },
                            "create_time": day1_ts,
                            "content": { "content_type": "text", "parts": ["hidden system prompt ignored"] }
                        }
                    },
                    "u1": {
                        "id": "u1",
                        "parent": "sys",
                        "children": ["a1", "a2"],
                        "message": {
                            "author": { "role": "user" },
                            "create_time": day1_ts,
                            "content": {
                                "content_type": "multimodal_text",
                                "parts": [
                                    "hi 你好",
                                    {
                                        "content_type": "image_asset_pointer",
                                        "asset_pointer": "file-service://file-IMG1"
                                    }
                                ]
                            },
                            "metadata": {
                                "attachments": [
                                    {
                                        "id": "file-IMG1",
                                        "name": "photo.png",
                                        "mimeType": "image/png"
                                    }
                                ]
                            }
                        }
                    },
                    "a1": {
                        "id": "a1",
                        "parent": "u1",
                        "children": [],
                        "message": {
                            "author": { "role": "assistant" },
                            "create_time": day1_ts,
                            "content": { "content_type": "text", "parts": ["hello world"] },
                            "metadata": { "model_slug": "gpt-5" }
                        }
                    },
                    "a2": {
                        "id": "a2",
                        "parent": "u1",
                        "children": ["u2"],
                        "message": {
                            "author": { "role": "assistant" },
                            "create_time": day1_ts,
                            "content": { "content_type": "text", "parts": ["你好世界"] },
                            "metadata": { "model_slug": "GPT-5" }
                        }
                    },
                    "u2": {
                        "id": "u2",
                        "parent": "a2",
                        "children": ["a3"],
                        "message": {
                            "author": { "role": "user" },
                            "create_time": day2_ts,
                            "content": { "content_type": "text", "parts": ["a  \n\t b"] }
                        }
                    },
                    "a3": {
                        "id": "a3",
                        "parent": "u2",
                        "children": [],
                        "message": {
                            "author": { "role": "assistant" },
                            "create_time": day2_ts,
                            "content": { "content_type": "text", "parts": ["hello world"] }
                        }
                    }
                }
            }
        ]);

        let rows = parse_export_value(&export).unwrap();
        // u1 = estimate("hi 你好") (3) + 1 image (1000) = 1003 (deduped against metadata.attachments)
        // a1 (day1): input = 1003, output = estimate("hello world") = 3
        // a2 (day1, regeneration sibling of a1): input = 1003 (does NOT include a1!), output = estimate("你好世界") = 4
        //   -> day1 totals: input = 2006, output = 7, messages = 2, conversations = 1
        // u2 = estimate("a  \n\t b") = 1
        // a3 (day2, child of u2 -> a2 -> u1): input = 1003 + 4 + 1 = 1008, output = 3
        //   -> day2 totals (uses default_model_slug "GPT-5" -> "gpt-5"): input = 1008, output = 3, messages = 1, conversations = 1
        assert_eq!(
            rows,
            vec![
                ChatLedgerRow {
                    day: "2026-12-07".to_string(),
                    app: "chatgpt".to_string(),
                    model: "gpt-5".to_string(),
                    input: 2_006,
                    output: 7,
                    messages: 2,
                    conversations: 1,
                },
                ChatLedgerRow {
                    day: "2026-12-08".to_string(),
                    app: "chatgpt".to_string(),
                    model: "gpt-5".to_string(),
                    input: 1_008,
                    output: 3,
                    messages: 1,
                    conversations: 1,
                },
            ]
        );

        let payload = build_payload(rows.clone());
        let payload_json = serde_json::to_string(&payload).unwrap();
        assert!(!payload_json.contains("Secret Chat Title"));
        assert!(!payload_json.contains("hello world"));
        assert!(!payload_json.contains("file-IMG1"));

        let summary = format_human_summary(&rows, &SkippedRows::default());
        assert!(summary.contains("≈ estimated"));
        assert!(summary.contains("chatgpt"));
        assert!(summary.contains("2026-12-07 .. 2026-12-08"));
        assert!(summary.contains("3,014"));
        assert!(summary.contains("10"));
    }

    #[test]
    fn claude_linear_chain_thinking_tools_attachments_image_and_utc_offset() {
        let export = json!([
            {
                "uuid": "conv-1",
                "name": "Private Claude Conversation",
                "created_at": "2026-12-08T22:00:00-05:00",
                "chat_messages": [
                    {
                        "uuid": "m1",
                        "sender": "human",
                        "created_at": "2026-12-08T22:00:01-05:00",
                        "text": "hi 你好",
                        "content": [
                            { "type": "text", "text": "hi 你好" }
                        ],
                        "attachments": [
                            {
                                "file_name": "snippet.txt",
                                "extracted_content": "hello world"
                            }
                        ],
                        "files": [
                            { "file_name": "diagram.png" },
                            { "file_name": "opaque.pdf" }
                        ]
                    },
                    {
                        "uuid": "m2",
                        "sender": "assistant",
                        "created_at": "2026-12-08T22:00:05-05:00",
                        "text": "hello world",
                        "content": [
                            { "type": "thinking", "thinking": "你好世界" },
                            { "type": "tool_use", "name": "calc", "input": { "x": 1 } },
                            {
                                "type": "tool_result",
                                "content": [{ "type": "text", "text": "a  \n\t b" }]
                            },
                            { "type": "text", "text": "hello world" }
                        ]
                    },
                    {
                        "uuid": "m3",
                        "sender": "human",
                        "created_at": "2026-12-08T22:01:00-05:00",
                        "text": "a  \n\t b"
                    },
                    {
                        "uuid": "m4",
                        "sender": "assistant",
                        "created_at": "2026-12-08T22:01:10-05:00",
                        "text": "你好世界"
                    }
                ]
            },
            {
                "uuid": "conv-2",
                "created_at": "2026-12-09T01:00:00.123456Z",
                "chat_messages": [
                    {
                        "uuid": "c2-m1",
                        "sender": "human",
                        "created_at": "2026-12-09T01:00:00.123456Z",
                        "text": "hello world"
                    },
                    {
                        "uuid": "c2-m2",
                        "sender": "assistant",
                        "created_at": "2026-12-09T01:00:02.654321Z",
                        "text": "a  \n\t b"
                    }
                ]
            }
        ]);

        let rows = parse_export_value(&export).unwrap();
        // conv-1: 2026-12-08T22:00:05-05:00 is 2026-12-09T03:00:05Z -> day "2026-12-09"!
        // m1: content "hi 你好" (3) + attachment "hello world" (3) + 1 image (1000) + opaque.pdf (0) = 1006
        //     (top-level `text` NOT double-counted because `content` was present)
        // m2: thinking "你好世界" (4) + tool_use name "calc" (1) + input "{\"x\":1}" (ceil(7/4)=2)
        //     + tool_result "a  \n\t b" (1) + text "hello world" (3) = 11
        //     m2 input = 1006, output = 11
        // m3: fallback to top-level `text` "a  \n\t b" = 1
        // m4: input = 1006 + 11 + 1 = 1018, output = 4
        // conv-2 (also 2026-12-09): c2-m2 input = 3, output = 1
        // Combined (2026-12-09, claude, unknown):
        //   input = 1006 + 1018 + 3 = 2027
        //   output = 11 + 4 + 1 = 16
        //   messages = 3
        //   conversations = 2
        assert_eq!(
            rows,
            vec![ChatLedgerRow {
                day: "2026-12-09".to_string(),
                app: "claude".to_string(),
                model: "unknown".to_string(),
                input: 2_027,
                output: 16,
                messages: 3,
                conversations: 2,
            }]
        );
    }

    #[test]
    fn claude_parent_message_uuid_branches_independently() {
        let export = json!([
            {
                "uuid": "conv-branch",
                "created_at": "2026-12-08T10:00:00Z",
                "chat_messages": [
                    {
                        "uuid": "h1",
                        "parent_message_uuid": "00000000-0000-4000-8000-000000000000",
                        "sender": "human",
                        "created_at": "2026-12-08T10:00:00Z",
                        "text": "hello world"
                    },
                    {
                        "uuid": "a1",
                        "parent_message_uuid": "h1",
                        "sender": "assistant",
                        "created_at": "2026-12-08T10:00:01Z",
                        "text": "你好世界"
                    },
                    {
                        "uuid": "a2",
                        "parent_message_uuid": "h1",
                        "sender": "assistant",
                        "created_at": "2026-12-08T10:00:02Z",
                        "text": "a  \n\t b"
                    }
                ]
            }
        ]);

        let rows = parse_export_value(&export).unwrap();
        // Both a1 and a2 branch off h1 (3 tokens each), so input = 3 + 3 = 6 (NOT 3 + 7).
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].input, 6);
        assert_eq!(rows[0].output, 5);
        assert_eq!(rows[0].messages, 2);
        assert_eq!(rows[0].conversations, 1);
    }

    #[test]
    fn rejects_zip_files_with_clear_message() {
        let fixture = fs_fixture!({
            "export.zip": "not even needed",
            "disguised.json": "PK\x03\x04fakezip",
        });

        let err1 = load_export_file(&fixture.path("export.zip")).unwrap_err();
        assert!(err1.to_string().contains("conversations.json"));
        assert!(err1.to_string().contains(".zip"));

        let err2 = load_export_file(&fixture.path("disguised.json")).unwrap_err();
        assert!(err2.to_string().contains("conversations.json"));
    }

    #[test]
    fn normalizes_and_validates_model_slugs() {
        assert_eq!(normalize_model(Some("GPT-5")), "gpt-5");
        assert_eq!(normalize_model(Some("claude-opus-4-5")), "claude-opus-4-5");
        assert_eq!(normalize_model(Some("bad model/name")), "unknown");
        assert_eq!(normalize_model(Some("-leading-dash")), "unknown");
        assert_eq!(normalize_model(Some(&"a".repeat(65))), "unknown");
        assert_eq!(normalize_model(Some(&"a".repeat(64))), "a".repeat(64));
        assert_eq!(normalize_model(None), "unknown");
    }

    #[test]
    fn resolves_token_from_flag_or_env() {
        {
            let _guard = EnvVarGuard::set(DEVICE_TOKEN_ENV, "env-secret-token");
            assert_eq!(resolve_token(Some("flag-secret")).unwrap(), "flag-secret");
            assert_eq!(resolve_token(None).unwrap(), "env-secret-token");
        }
        {
            let _empty = EnvVarsGuard::set_many([(DEVICE_TOKEN_ENV, None)]);
            let err = resolve_token(None).unwrap_err().to_string();
            assert!(err.contains(DEVICE_TOKEN_ENV));
        }
    }

    #[test]
    fn push_chunks_over_2000_rows_with_61s_delay() {
        let rows: Vec<ChatLedgerRow> = (0..2_500)
            .map(|i| ChatLedgerRow {
                day: "2026-12-08".to_string(),
                app: "chatgpt".to_string(),
                model: format!("m-{i}"),
                input: 10,
                output: 5,
                messages: 1,
                conversations: 1,
            })
            .collect();
        let payload = build_payload(rows);

        let mut posted_sizes: Vec<usize> = Vec::new();
        let mut sleeps: Vec<Duration> = Vec::new();

        let summary = push_payload_with(
            &payload,
            "https://example.test/api/usage/chat",
            "tok-never-printed",
            |_url, token, body| {
                assert_eq!(token, "tok-never-printed");
                let parsed: ChatUsagePayload = serde_json::from_str(body).unwrap();
                assert_eq!(parsed.v, 1);
                assert_eq!(parsed.source, "export");
                assert_eq!(parsed.client.name, "turbotokens");
                posted_sizes.push(parsed.rows.len());
                Ok(HttpPostResponse {
                    status: 200,
                    body: format!(r#"{{"ok":true,"stored":{}}}"#, parsed.rows.len()),
                    retry_after: None,
                })
            },
            |dur| sleeps.push(dur),
        )
        .unwrap();

        assert_eq!(posted_sizes, vec![2_000, 500]);
        assert_eq!(sleeps, vec![Duration::from_secs(61)]);
        assert_eq!(
            summary,
            PushSummary {
                batches: 2,
                rows_sent: 2_500,
                stored: Some(2_500),
                preview: false,
            }
        );
    }

    #[test]
    fn push_sends_bearer_auth_and_contract_json_over_http() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let captured = Arc::new(Mutex::new(String::new()));
        let captured_server = Arc::clone(&captured);

        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut buf = [0u8; 8192];
            let n = stream.read(&mut buf).unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            *captured_server.lock().unwrap() = req;
            let body = r#"{"ok":true,"stored":1,"total":{"input":10,"output":5}}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(resp.as_bytes()).unwrap();
        });

        let payload = build_payload(vec![ChatLedgerRow {
            day: "2026-12-08".to_string(),
            app: "claude".to_string(),
            model: "unknown".to_string(),
            input: 10,
            output: 5,
            messages: 1,
            conversations: 1,
        }]);
        let endpoint = format!("http://{addr}/api/usage/chat");
        let summary = push_payload(&payload, &endpoint, "super-secret-device-token").unwrap();
        server.join().unwrap();

        assert_eq!(summary.batches, 1);
        assert_eq!(summary.rows_sent, 1);
        assert_eq!(summary.stored, Some(1));
        assert!(!summary.preview);

        let req = captured.lock().unwrap();
        assert!(req.starts_with("POST /api/usage/chat HTTP/1.1"));
        assert!(
            req.to_ascii_lowercase()
                .contains("authorization: bearer super-secret-device-token")
        );
        let (_, json_body) = req.split_once("\r\n\r\n").unwrap();
        let parsed: ChatUsagePayload = serde_json::from_str(json_body).unwrap();
        assert_eq!(parsed, payload);
    }

    #[test]
    fn push_handles_202_preview_and_never_leaks_token_on_error() {
        let payload = build_payload(vec![ChatLedgerRow {
            day: "2026-12-08".to_string(),
            app: "chatgpt".to_string(),
            model: "gpt-5".to_string(),
            input: 10,
            output: 5,
            messages: 1,
            conversations: 1,
        }]);

        let summary = push_payload_with(
            &payload,
            "https://preview.test/api/usage/chat",
            "secret-tok-xyz",
            |_, _, _| {
                Ok(HttpPostResponse {
                    status: 202,
                    body: r#"{"ok":true,"stored":0,"preview":true}"#.to_string(),
                    retry_after: None,
                })
            },
            |_| {},
        )
        .unwrap();
        assert!(summary.preview);
        assert_eq!(summary.stored, Some(0));

        let err = push_payload_with(
            &payload,
            "https://example.test/api/usage/chat",
            "secret-tok-xyz",
            |_, _, _| {
                Ok(HttpPostResponse {
                    status: 401,
                    body: r#"{"error":"bad token secret-tok-xyz"}"#.to_string(),
                    retry_after: None,
                })
            },
            |_| {},
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("HTTP 401"));
        assert!(!err.contains("secret-tok-xyz"));
    }

    #[test]
    fn handles_empty_export_cycles_and_unrecognized_shapes() {
        assert!(parse_export_json("[]").unwrap().is_empty());
        assert!(parse_export_json("{}").is_err());
        assert!(parse_export_json(r#"[{"foo": 1}]"#).is_err());

        // Malformed ChatGPT parent cycle must not infinite-loop.
        let cyclic = json!([
            {
                "create_time": 1_796_688_000.0,
                "default_model_slug": "gpt-5",
                "mapping": {
                    "n1": {
                        "parent": "n2",
                        "message": {
                            "author": { "role": "user" },
                            "create_time": 1_796_688_000.0,
                            "content": { "content_type": "text", "parts": ["hello world"] }
                        }
                    },
                    "n2": {
                        "parent": "n1",
                        "message": {
                            "author": { "role": "assistant" },
                            "create_time": 1_796_688_001.0,
                            "content": {
                                "content_type": "thoughts",
                                "thoughts": [{ "summary": "hi", "content": "你好世界" }]
                            }
                        }
                    }
                }
            }
        ]);
        let rows = parse_export_value(&cyclic).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].output, 5); // "hi" (1) + "你好世界" (4)
        assert_eq!(rows[0].messages, 1);
    }

    fn make_row(day: &str, app: &str, input: u64, output: u64) -> ChatLedgerRow {
        ChatLedgerRow {
            day: day.to_string(),
            app: app.to_string(),
            model: "unknown".to_string(),
            input,
            output,
            messages: 1,
            conversations: 1,
        }
    }

    #[test]
    fn window_filter_exact_edges_with_injectable_today() {
        let today = parse_iso_day("2026-12-08").unwrap();
        // Verify exact calendar edges relative to 2026-12-08 UTC:
        //   today - 800 = 2024-09-29 (dropped)
        //   today - 799 = 2024-09-30 (kept)
        //   today + 1   = 2026-12-09 (kept)
        //   today + 2   = 2026-12-10 (dropped)
        assert_eq!(utc_day_from_unix_secs((today - 800) * 86_400), "2024-09-29");
        assert_eq!(utc_day_from_unix_secs((today - 799) * 86_400), "2024-09-30");
        assert_eq!(utc_day_from_unix_secs((today + 1) * 86_400), "2026-12-09");
        assert_eq!(utc_day_from_unix_secs((today + 2) * 86_400), "2026-12-10");

        let rows = vec![
            make_row("2024-09-29", "chatgpt", 10, 1), // today - 800 -> dropped
            make_row("2024-09-30", "chatgpt", 20, 2), // today - 799 -> kept
            make_row("2026-12-08", "chatgpt", 30, 3), // today       -> kept
            make_row("2026-12-09", "chatgpt", 40, 4), // today + 1   -> kept
            make_row("2026-12-10", "chatgpt", 50, 5), // today + 2   -> dropped
        ];
        let (payload, skipped) = build_windowed_payload(&rows, today);
        let kept_days: Vec<&str> = payload.rows.iter().map(|r| r.day.as_str()).collect();
        assert_eq!(kept_days, vec!["2024-09-30", "2026-12-08", "2026-12-09"]);
        assert_eq!(
            skipped,
            SkippedRows {
                older_count: 1,
                first_older_day: Some("2024-09-29".to_string()),
                future_count: 1,
                last_future_day: Some("2026-12-10".to_string()),
                invalid_count: 0,
            }
        );
        let combined_note = skipped.format_note().unwrap();
        assert!(!combined_note.contains('\n'));
        assert!(combined_note.contains("1 older than 800 days, first day 2024-09-29"));
        assert!(combined_note.contains("1 later than today+1, last day 2026-12-10"));

        // Older-only singular & plural (even when unsorted).
        let (kept_one_old, skipped_one_old) = filter_rows_for_window(
            &[
                make_row("2024-09-29", "claude", 10, 1),
                make_row("2024-09-30", "claude", 20, 2),
            ],
            today,
        );
        assert_eq!(kept_one_old.len(), 1);
        assert_eq!(kept_one_old[0].day, "2024-09-30");
        assert_eq!(
            skipped_one_old.format_note().as_deref(),
            Some("skipped 1 row older than 800 days (first day 2024-09-29)")
        );

        let (kept_two_old, skipped_two_old) = filter_rows_for_window(
            &[
                make_row("2024-09-29", "claude", 10, 1),
                make_row("2024-09-24", "claude", 15, 2),
                make_row("2024-09-30", "claude", 20, 3),
            ],
            today,
        );
        assert_eq!(kept_two_old.len(), 1);
        assert_eq!(
            skipped_two_old.format_note().as_deref(),
            Some("skipped 2 rows older than 800 days (first day 2024-09-24)")
        );

        // Future-only edge (today + 2 dropped, today + 1 kept).
        let (kept_future, skipped_future) = filter_rows_for_window(
            &[
                make_row("2026-12-09", "chatgpt", 40, 4),
                make_row("2026-12-10", "chatgpt", 50, 5),
            ],
            today,
        );
        assert_eq!(kept_future.len(), 1);
        assert_eq!(kept_future[0].day, "2026-12-09");
        assert_eq!(
            skipped_future.format_note().as_deref(),
            Some("skipped 1 row later than today+1 (last day 2026-12-10)")
        );

        // In-window only -> no skipped note.
        let (kept_all, skipped_none) = filter_rows_for_window(
            &[
                make_row("2024-09-30", "chatgpt", 20, 2),
                make_row("2026-12-09", "chatgpt", 40, 4),
            ],
            today,
        );
        assert_eq!(kept_all.len(), 2);
        assert!(skipped_none.is_empty());
        assert_eq!(skipped_none.format_note(), None);
    }

    #[test]
    fn human_summary_keeps_full_export_totals_and_appends_skipped_note() {
        let today = parse_iso_day("2026-12-08").unwrap();
        let all_rows = vec![
            make_row("2024-09-28", "claude", 100, 10), // today - 801 -> skipped
            make_row("2024-09-29", "claude", 200, 20), // today - 800 -> skipped
            make_row("2024-09-30", "claude", 300, 30), // today - 799 -> kept
            make_row("2026-12-09", "claude", 400, 40), // today + 1   -> kept
        ];
        let (kept, skipped) = filter_rows_for_window(&all_rows, today);
        assert_eq!(kept.len(), 2);

        let summary = format_human_summary(&all_rows, &skipped);
        // Per-app totals reflect ALL 4 rows found in the export (not only the 2 kept rows).
        assert!(summary.contains("claude (2024-09-28 .. 2026-12-09)"));
        assert!(summary.contains("1,000 tokens"));
        assert!(summary.contains("100 tokens"));
        assert!(summary.contains("4 (4 rows)"));
        assert!(summary.contains("skipped 2 rows older than 800 days (first day 2024-09-28)"));
    }

    #[test]
    fn json_and_push_drop_out_of_window_rows_and_log_skip_on_stderr() {
        let today = parse_iso_day("2026-12-08").unwrap();
        let export = json!([
            {
                "uuid": "c-old-1",
                "created_at": "2024-09-28T12:00:00Z",
                "chat_messages": [
                    { "uuid": "m1", "sender": "human", "created_at": "2024-09-28T12:00:00Z", "text": "hello world" },
                    { "uuid": "m2", "sender": "assistant", "created_at": "2024-09-28T12:00:05Z", "text": "hello world" }
                ]
            },
            {
                "uuid": "c-old-2",
                "created_at": "2024-09-29T12:00:00Z",
                "chat_messages": [
                    { "uuid": "m3", "sender": "human", "created_at": "2024-09-29T12:00:00Z", "text": "hello world" },
                    { "uuid": "m4", "sender": "assistant", "created_at": "2024-09-29T12:00:05Z", "text": "hello world" }
                ]
            },
            {
                "uuid": "c-edge-in-low",
                "created_at": "2024-09-30T12:00:00Z",
                "chat_messages": [
                    { "uuid": "m5", "sender": "human", "created_at": "2024-09-30T12:00:00Z", "text": "hello world" },
                    { "uuid": "m6", "sender": "assistant", "created_at": "2024-09-30T12:00:05Z", "text": "hello world" }
                ]
            },
            {
                "uuid": "c-edge-in-high",
                "created_at": "2026-12-09T12:00:00Z",
                "chat_messages": [
                    { "uuid": "m7", "sender": "human", "created_at": "2026-12-09T12:00:00Z", "text": "hello world" },
                    { "uuid": "m8", "sender": "assistant", "created_at": "2026-12-09T12:00:05Z", "text": "hello world" }
                ]
            }
        ]);
        let fixture = fs_fixture!({
            "conversations.json": serde_json::to_string(&export).unwrap(),
        });
        let path = fixture.path("conversations.json");

        // 1) Default human mode: full export totals + skipped note on stdout, empty stderr.
        let mut out = Vec::new();
        let mut err = Vec::new();
        run_with_io(
            &ChatImportArgs {
                path: path.clone(),
                json: false,
                push: false,
                token: None,
                endpoint: None,
            },
            today,
            &mut out,
            &mut err,
        )
        .unwrap();
        let stdout = String::from_utf8(out).unwrap();
        let stderr = String::from_utf8(err).unwrap();
        assert!(stdout.contains("claude (2024-09-28 .. 2026-12-09)"));
        assert!(stdout.contains("4 (4 rows)"));
        assert!(stdout.contains("skipped 2 rows older than 800 days (first day 2024-09-28)"));
        assert!(stderr.is_empty());

        // 2) --json mode: filtered payload on stdout, skipped line on stderr.
        let mut out = Vec::new();
        let mut err = Vec::new();
        run_with_io(
            &ChatImportArgs {
                path: path.clone(),
                json: true,
                push: false,
                token: None,
                endpoint: None,
            },
            today,
            &mut out,
            &mut err,
        )
        .unwrap();
        let payload: ChatUsagePayload = serde_json::from_slice(&out).unwrap();
        let json_days: Vec<&str> = payload.rows.iter().map(|r| r.day.as_str()).collect();
        assert_eq!(json_days, vec!["2024-09-30", "2026-12-09"]);
        assert_eq!(
            String::from_utf8(err).unwrap(),
            "skipped 2 rows older than 800 days (first day 2024-09-28)\n"
        );

        // 3) --push (human mode): filtered payload POSTed, skipped line on stderr, full summary on stdout.
        let spawn_capture_server = || {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let captured = Arc::new(Mutex::new(String::new()));
            let captured_server = Arc::clone(&captured);
            let handle = thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut buf = [0u8; 8192];
                let n = stream.read(&mut buf).unwrap();
                *captured_server.lock().unwrap() = String::from_utf8_lossy(&buf[..n]).to_string();
                let body = r#"{"ok":true,"stored":2}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                stream.write_all(resp.as_bytes()).unwrap();
            });
            (format!("http://{addr}/api/usage/chat"), captured, handle)
        };

        let (endpoint, captured, server) = spawn_capture_server();
        let mut out = Vec::new();
        let mut err = Vec::new();
        run_with_io(
            &ChatImportArgs {
                path: path.clone(),
                json: false,
                push: true,
                token: Some("test-tok".to_string()),
                endpoint: Some(endpoint),
            },
            today,
            &mut out,
            &mut err,
        )
        .unwrap();
        server.join().unwrap();

        let req = captured.lock().unwrap().clone();
        let (_, json_body) = req.split_once("\r\n\r\n").unwrap();
        let pushed: ChatUsagePayload = serde_json::from_str(json_body).unwrap();
        let pushed_days: Vec<&str> = pushed.rows.iter().map(|r| r.day.as_str()).collect();
        assert_eq!(pushed_days, vec!["2024-09-30", "2026-12-09"]);

        let stdout = String::from_utf8(out).unwrap();
        let stderr = String::from_utf8(err).unwrap();
        assert_eq!(
            stderr,
            "skipped 2 rows older than 800 days (first day 2024-09-28)\n"
        );
        assert!(stdout.contains("claude (2024-09-28 .. 2026-12-09)"));
        assert!(stdout.contains("4 (4 rows)"));
        assert!(stdout.contains("skipped 2 rows older than 800 days (first day 2024-09-28)"));
        assert!(stdout.contains("Pushed 2 rows in 1 batch"));

        // 4) --push --json: filtered payload POSTed and on stdout; skipped line emitted ONCE on stderr.
        let (endpoint, captured, server) = spawn_capture_server();
        let mut out = Vec::new();
        let mut err = Vec::new();
        run_with_io(
            &ChatImportArgs {
                path,
                json: true,
                push: true,
                token: Some("test-tok".to_string()),
                endpoint: Some(endpoint),
            },
            today,
            &mut out,
            &mut err,
        )
        .unwrap();
        server.join().unwrap();

        let req = captured.lock().unwrap().clone();
        let (_, json_body) = req.split_once("\r\n\r\n").unwrap();
        let pushed: ChatUsagePayload = serde_json::from_str(json_body).unwrap();
        let stdout_payload: ChatUsagePayload = serde_json::from_slice(&out).unwrap();
        assert_eq!(pushed, stdout_payload);
        assert_eq!(pushed.rows.len(), 2);

        let stderr = String::from_utf8(err).unwrap();
        let skip_lines: Vec<&str> = stderr
            .lines()
            .filter(|line| line.starts_with("skipped "))
            .collect();
        assert_eq!(
            skip_lines,
            vec!["skipped 2 rows older than 800 days (first day 2024-09-28)"]
        );
        assert!(stderr.contains("Pushed 2 rows in 1 batch"));
    }
}
