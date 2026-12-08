//! `turbotokens chat import` — estimate token usage from ChatGPT and Claude
//! data exports (`conversations.json`) and optionally push ledger rows to
//! commits.sh (`POST /api/usage/chat`).
//!
//! No chat text, titles, or IDs ever leave the machine: output and uploads
//! contain only aggregated `(day, app, model)` ledger rows.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    env, fmt, fs,
    io::{self, BufRead},
    path::Path,
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde::{
    Deserialize, Deserializer, Serialize,
    de::{self, IgnoredAny, MapAccess, SeqAccess, Visitor},
};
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
const MAX_ROW_INPUT: u64 = 2_000_000_000;
const MAX_ROW_OUTPUT: u64 = 200_000_000;
const MAX_ROW_MESSAGES: u64 = 100_000;
const MAX_ROW_CONVERSATIONS: u64 = 10_000;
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
    let (payload, skipped, clamped_count) = prepare_windowed_payload(&all_rows, today_days);
    let skipped_note = skipped.format_note();
    let clamped_note = format_clamped_note(clamped_count);

    if args.push {
        let token = resolve_token(args.token.as_deref())?;
        let endpoint = args.endpoint.as_deref().unwrap_or(DEFAULT_ENDPOINT);
        if let Some(note) = &skipped_note {
            writeln!(err, "{note}")?;
        }
        if let Some(note) = &clamped_note {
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
            write!(
                out,
                "{}",
                format_human_summary(&all_rows, &skipped, clamped_count)
            )?;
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
        if !args.push {
            if let Some(note) = &skipped_note {
                writeln!(err, "{note}")?;
            }
            if let Some(note) = &clamped_note {
                writeln!(err, "{note}")?;
            }
        }
        writeln!(out, "{}", serde_json::to_string_pretty(&payload)?)?;
    } else {
        write!(
            out,
            "{}",
            format_human_summary(&all_rows, &skipped, clamped_count)
        )?;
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

fn clamp_row(row: &mut ChatLedgerRow) -> bool {
    let mut clamped = false;
    if row.input > MAX_ROW_INPUT {
        row.input = MAX_ROW_INPUT;
        clamped = true;
    }
    if row.output > MAX_ROW_OUTPUT {
        row.output = MAX_ROW_OUTPUT;
        clamped = true;
    }
    if row.messages > MAX_ROW_MESSAGES {
        row.messages = MAX_ROW_MESSAGES;
        clamped = true;
    }
    if row.conversations > MAX_ROW_CONVERSATIONS {
        row.conversations = MAX_ROW_CONVERSATIONS;
        clamped = true;
    }
    clamped
}

fn clamp_rows(rows: &mut [ChatLedgerRow]) -> usize {
    let mut clamped_count = 0usize;
    for row in rows {
        if clamp_row(row) {
            clamped_count += 1;
        }
    }
    clamped_count
}

fn format_clamped_note(clamped_count: usize) -> Option<String> {
    if clamped_count == 0 {
        return None;
    }
    let plural = if clamped_count == 1 { "row" } else { "rows" };
    Some(format!(
        "clamped {clamped_count} {plural} to upload contract caps"
    ))
}

fn prepare_windowed_payload(
    rows: &[ChatLedgerRow],
    today_days: i64,
) -> (ChatUsagePayload, SkippedRows, usize) {
    let (mut kept, skipped) = filter_rows_for_window(rows, today_days);
    let clamped_count = clamp_rows(&mut kept);
    (build_payload(kept), skipped, clamped_count)
}

#[cfg(test)]
fn build_windowed_payload(
    rows: &[ChatLedgerRow],
    today_days: i64,
) -> (ChatUsagePayload, SkippedRows) {
    let (payload, skipped, _) = prepare_windowed_payload(rows, today_days);
    (payload, skipped)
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
    let file = fs::File::open(path).context(format!("Failed to read {}", path.display()))?;
    let mut reader = io::BufReader::with_capacity(64 * 1024, file);
    {
        let buf = reader
            .fill_buf()
            .context(format!("Failed to read {}", path.display()))?;
        if looks_like_zip_bytes(buf) {
            return Err(cli_error(zip_unsupported_message(path)));
        }
        if buf.starts_with(b"\xef\xbb\xbf") {
            reader.consume(3);
        }
    }
    parse_export_reader(reader)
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
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut deserializer = serde_json::Deserializer::from_str(text);
    parse_export_deserializer(&mut deserializer)
}

fn parse_export_reader<R: io::Read>(reader: R) -> Result<Vec<ChatLedgerRow>> {
    let mut deserializer = serde_json::Deserializer::from_reader(reader);
    parse_export_deserializer(&mut deserializer)
}

fn parse_export_deserializer<'de, R>(
    deserializer: &mut serde_json::Deserializer<R>,
) -> Result<Vec<ChatLedgerRow>>
where
    R: serde_json::de::Read<'de>,
{
    let buckets = map_export_de_result(deserializer.deserialize_seq(ExportStreamVisitor))?;
    map_export_de_result(deserializer.end())?;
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

fn map_export_de_result<T>(res: std::result::Result<T, serde_json::Error>) -> Result<T> {
    res.map_err(|err| {
        let msg = err.to_string();
        if msg.contains("Unrecognized export format") || msg.contains("Expected a JSON array") {
            cli_error(msg)
        } else {
            cli_error(format!("Invalid export JSON: {msg}"))
        }
    })
}

struct ExportStreamVisitor;

impl<'de> Visitor<'de> for ExportStreamVisitor {
    type Value = BTreeMap<(String, &'static str, String), RowAcc>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a JSON array of conversations (ChatGPT or Claude conversations.json)")
    }

    fn visit_seq<A>(self, mut seq: A) -> std::result::Result<Self::Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        let mut buckets: BTreeMap<(String, &'static str, String), RowAcc> = BTreeMap::new();
        let mut conv_idx: usize = 0;

        // Stream one conversation at a time so peak memory is bounded by a single
        // conversation's lightweight node graph rather than the entire export file.
        while let Some(conv) = seq.next_element::<RawConversation>()? {
            if let Some(mapping) = conv.mapping {
                process_chatgpt_conversation(
                    mapping,
                    conv.default_model_slug.as_deref(),
                    conv.create_time.or(conv.update_time),
                    conv_idx,
                    &mut buckets,
                );
            } else if let Some(chat_messages) = conv.chat_messages {
                process_claude_conversation(
                    chat_messages,
                    conv.model.as_deref(),
                    conv.created_at.or(conv.updated_at),
                    conv_idx,
                    &mut buckets,
                );
            } else {
                return Err(de::Error::custom(
                    "Unrecognized export format: expected ChatGPT conversations (with 'mapping') or Claude conversations (with 'chat_messages')",
                ));
            }
            conv_idx += 1;
        }

        Ok(buckets)
    }
}

// ---------------------------------------------------------------------------
// Image identity & deduplication
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Clone)]
struct ImageRef {
    /// Explicit identifier: `file_uuid`, `file_id`, `uuid`, or `id` (non-empty).
    id: Option<String>,
    /// Normalized `asset_pointer` (non-empty).
    asset_pointer: Option<String>,
    /// Explicit content hash (`content_hash`/`sha256`/`hash`) or hash of inline base64 data.
    content_hash: Option<String>,
    /// Non-data URL (`url` or `image_url.url`).
    url: Option<String>,
}

impl ImageRef {
    fn has_identity(&self) -> bool {
        self.id.is_some()
            || self.asset_pointer.is_some()
            || self.content_hash.is_some()
            || self.url.is_some()
    }

    fn set_id(&mut self, value: &str) {
        if self.id.is_none() {
            self.id = normalize_non_empty(value);
        }
    }

    fn set_id_preferred(&mut self, value: &str) {
        if let Some(v) = normalize_non_empty(value) {
            self.id = Some(v);
        }
    }

    fn set_asset_pointer(&mut self, value: &str) {
        if self.asset_pointer.is_none() {
            self.asset_pointer = normalize_non_empty(value);
        }
    }

    fn set_content_hash(&mut self, value: &str) {
        if self.content_hash.is_none() {
            self.content_hash = normalize_non_empty(value);
        }
    }

    fn set_url_or_data(&mut self, value: &str) {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            return;
        }
        if trimmed.len() >= 5 && trimmed[..5].eq_ignore_ascii_case("data:") {
            let payload = trimmed
                .split_once(',')
                .map_or(trimmed, |(_, rest)| rest.trim());
            if !payload.is_empty() && self.content_hash.is_none() {
                self.content_hash = Some(hash_image_bytes(payload));
            }
        } else if self.url.is_none() {
            self.url = Some(trimmed.to_string());
        }
    }

    fn merge_from(&mut self, other: &Self) {
        if self.id.is_none() {
            self.id = other.id.clone();
        }
        if self.asset_pointer.is_none() {
            self.asset_pointer = other.asset_pointer.clone();
        }
        if self.content_hash.is_none() {
            self.content_hash = other.content_hash.clone();
        }
        if self.url.is_none() {
            self.url = other.url.clone();
        }
    }

    fn same_identity(&self, other: &Self) -> bool {
        if let (Some(a), Some(b)) = (&self.asset_pointer, &other.asset_pointer)
            && a == b
        {
            return true;
        }
        if let (Some(a), Some(b)) = (&self.id, &other.id)
            && a == b
        {
            return true;
        }
        if let (Some(ptr), Some(id)) = (&self.asset_pointer, &other.id)
            && asset_pointer_matches_id(ptr, id)
        {
            return true;
        }
        if let (Some(id), Some(ptr)) = (&self.id, &other.asset_pointer)
            && asset_pointer_matches_id(ptr, id)
        {
            return true;
        }
        if let (Some(a), Some(b)) = (&self.content_hash, &other.content_hash)
            && a == b
        {
            return true;
        }
        if let (Some(a), Some(b)) = (&self.url, &other.url)
            && a == b
        {
            return true;
        }
        false
    }
}

fn normalize_non_empty(s: &str) -> Option<String> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn canonical_asset_id(ptr: &str) -> Option<&str> {
    let trimmed = ptr.trim();
    if trimmed.is_empty() {
        return None;
    }
    let after_scheme = trimmed
        .split_once("://")
        .map_or(trimmed, |(_, rest)| rest)
        .trim_matches('/');
    if after_scheme.is_empty() {
        None
    } else {
        Some(after_scheme)
    }
}

fn asset_pointer_matches_id(ptr: &str, id: &str) -> bool {
    if id.is_empty() || ptr.is_empty() {
        return false;
    }
    if ptr == id {
        return true;
    }
    if let Some(after_scheme) = canonical_asset_id(ptr) {
        if after_scheme == id {
            return true;
        }
        if let Some(last_seg) = after_scheme.rsplit('/').next()
            && last_seg == id
        {
            return true;
        }
    }
    false
}

fn hash_image_bytes(data: &str) -> String {
    let bytes = data.as_bytes();
    let mut h1: u64 = 0xcbf2_9ce4_8422_2325;
    let mut h2: u64 = 0x8422_2325_cbf2_9ce4;
    for &b in bytes {
        h1 ^= u64::from(b);
        h1 = h1.wrapping_mul(0x0000_0100_0000_01b3);
        h2 = h2.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        h2 ^= u64::from(b).wrapping_add(0x517c_c1b7_2722_0a95);
    }
    format!("inline:{}:{h1:016x}{h2:016x}", bytes.len())
}

fn dedupe_within_source(refs: &[ImageRef]) -> Vec<ImageRef> {
    let mut out: Vec<ImageRef> = Vec::with_capacity(refs.len());
    for item in refs {
        if !item.has_identity() {
            out.push(item.clone());
            continue;
        }
        if let Some(existing) = out.iter_mut().find(|e| e.same_identity(item)) {
            existing.merge_from(item);
        } else {
            out.push(item.clone());
        }
    }
    out
}

/// Dedupe images across ChatGPT `content.parts[]` and `metadata.attachments[]`.
///
/// Within each source, duplicates sharing a stable identity (asset pointer, non-empty ID,
/// content hash, or URL) collapse to one; across sources, matching identities merge to one,
/// and unmatched entries fall back to `max(unmatched_parts, unmatched_attachments)` so
/// format mismatches (e.g. `sediment://` vs attachment `id` or `type: "input_image"`) never
/// double-count the same image.
fn dedupe_chatgpt_images(parts: &[ImageRef], attachments: &[ImageRef]) -> u64 {
    let p = dedupe_within_source(parts);
    let a = dedupe_within_source(attachments);

    let mut matched_a = vec![false; a.len()];
    let mut matched: u64 = 0;
    let mut unmatched_p: u64 = 0;

    for part in &p {
        if part.has_identity()
            && let Some(pos) = a
                .iter()
                .enumerate()
                .position(|(idx, att)| !matched_a[idx] && part.same_identity(att))
        {
            matched_a[pos] = true;
            matched = matched.saturating_add(1);
        } else {
            unmatched_p = unmatched_p.saturating_add(1);
        }
    }

    let unmatched_a = matched_a.iter().filter(|&&m| !m).count() as u64;
    matched.saturating_add(unmatched_p.max(unmatched_a))
}

/// Dedupe images across Claude `content[]`, `attachments[]`, and `files[]`.
///
/// Never dedupes by `file_name` (so multiple clipboard-pasted `"image.png"` files stay
/// distinct). Matching stable identities (`file_uuid`/`id`/content hash/URL) merge across
/// sources; distinct explicit file UUIDs across sources stay distinct; unidentified or
/// cross-namespace entries never double-count the same image across `content[]`/`attachments[]`/`files[]`.
fn dedupe_claude_images(content: &[ImageRef], attachments: &[ImageRef], files: &[ImageRef]) -> u64 {
    let sources = [
        dedupe_within_source(content),
        dedupe_within_source(attachments),
        dedupe_within_source(files),
    ];

    // Group entries that share a stable identity across sources.
    let mut groups: Vec<(ImageRef, [bool; 3])> = Vec::new();
    let mut ungrouped_other: [u64; 3] = [0; 3];

    for (src_idx, entries) in sources.iter().enumerate() {
        for item in entries {
            if !item.has_identity() {
                ungrouped_other[src_idx] = ungrouped_other[src_idx].saturating_add(1);
                continue;
            }
            if let Some((rep, seen_in)) = groups
                .iter_mut()
                .find(|(rep, seen_in)| !seen_in[src_idx] && rep.same_identity(item))
            {
                rep.merge_from(item);
                seen_in[src_idx] = true;
            } else {
                let mut seen_in = [false; 3];
                seen_in[src_idx] = true;
                groups.push((item.clone(), seen_in));
            }
        }
    }

    let mut matched_across: u64 = 0;
    let mut unmatched_strict_id: [u64; 3] = [0; 3];
    let mut unmatched_non_id = ungrouped_other;

    for (rep, seen_in) in groups {
        let src_count = seen_in.iter().filter(|&&b| b).count();
        if src_count >= 2 {
            matched_across = matched_across.saturating_add(1);
        } else if let Some(src_idx) = seen_in.iter().position(|&b| b) {
            if rep.id.is_some() {
                unmatched_strict_id[src_idx] = unmatched_strict_id[src_idx].saturating_add(1);
            } else {
                unmatched_non_id[src_idx] = unmatched_non_id[src_idx].saturating_add(1);
            }
        }
    }

    let total_strict_ids = unmatched_strict_id[0]
        .saturating_add(unmatched_strict_id[1])
        .saturating_add(unmatched_strict_id[2]);
    let mut max_extra_non_id: u64 = 0;
    for src_idx in 0..3 {
        let other_strict = total_strict_ids.saturating_sub(unmatched_strict_id[src_idx]);
        let extra = unmatched_non_id[src_idx].saturating_sub(other_strict);
        if extra > max_extra_non_id {
            max_extra_non_id = extra;
        }
    }

    matched_across
        .saturating_add(total_strict_ids)
        .saturating_add(max_extra_non_id)
}

fn is_mime_image(mime: &str) -> bool {
    let trimmed = mime.trim();
    trimmed.len() >= 6 && trimmed[..6].eq_ignore_ascii_case("image/")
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
// Streaming serde deserialization helpers (narrow typed structs, no DOM)
// ---------------------------------------------------------------------------

struct RawConversation {
    mapping: Option<BTreeMap<String, ChatGptNode>>,
    default_model_slug: Option<String>,
    create_time: Option<String>,
    update_time: Option<String>,
    chat_messages: Option<Vec<ClaudeMessageSummary>>,
    created_at: Option<String>,
    updated_at: Option<String>,
    model: Option<String>,
}

impl<'de> Deserialize<'de> for RawConversation {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct ConvVisitor;

        impl<'de> Visitor<'de> for ConvVisitor {
            type Value = RawConversation;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a conversation JSON object")
            }

            fn visit_map<A>(self, mut map: A) -> std::result::Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut conv = RawConversation {
                    mapping: None,
                    default_model_slug: None,
                    create_time: None,
                    update_time: None,
                    chat_messages: None,
                    created_at: None,
                    updated_at: None,
                    model: None,
                };

                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "mapping" => {
                            conv.mapping = map.next_value::<LossyChatGptMapping>()?.0;
                        }
                        "default_model_slug" => {
                            conv.default_model_slug = map.next_value::<LossyOptString>()?.0;
                        }
                        "create_time" => {
                            conv.create_time = map.next_value::<LossyUtcDay>()?.0;
                        }
                        "update_time" => {
                            conv.update_time = map.next_value::<LossyUtcDay>()?.0;
                        }
                        "chat_messages" => {
                            conv.chat_messages = map.next_value::<LossyClaudeMessages>()?.0;
                        }
                        "created_at" => {
                            conv.created_at = map.next_value::<LossyUtcDay>()?.0;
                        }
                        "updated_at" => {
                            conv.updated_at = map.next_value::<LossyUtcDay>()?.0;
                        }
                        "model" => {
                            conv.model = map.next_value::<LossyOptString>()?.0;
                        }
                        _ => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }

                Ok(conv)
            }
        }

        deserializer.deserialize_map(ConvVisitor)
    }
}

struct LossyOptString(Option<String>);

impl<'de> Deserialize<'de> for LossyOptString {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = LossyOptString;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("optional string")
            }
            fn visit_str<E: de::Error>(self, v: &str) -> std::result::Result<Self::Value, E> {
                Ok(LossyOptString(Some(v.to_string())))
            }
            fn visit_string<E: de::Error>(self, v: String) -> std::result::Result<Self::Value, E> {
                Ok(LossyOptString(Some(v)))
            }
            fn visit_unit<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyOptString(None))
            }
            fn visit_none<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyOptString(None))
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> std::result::Result<Self::Value, E> {
                Ok(LossyOptString(None))
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> std::result::Result<Self::Value, E> {
                Ok(LossyOptString(None))
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> std::result::Result<Self::Value, E> {
                Ok(LossyOptString(None))
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> std::result::Result<Self::Value, E> {
                Ok(LossyOptString(None))
            }
            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(LossyOptString(None))
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(LossyOptString(None))
            }
        }
        deserializer.deserialize_any(V)
    }
}

struct LossyBool(bool);

impl<'de> Deserialize<'de> for LossyBool {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = LossyBool;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("optional bool")
            }
            fn visit_bool<E: de::Error>(self, v: bool) -> std::result::Result<Self::Value, E> {
                Ok(LossyBool(v))
            }
            fn visit_unit<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyBool(false))
            }
            fn visit_none<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyBool(false))
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> std::result::Result<Self::Value, E> {
                Ok(LossyBool(false))
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> std::result::Result<Self::Value, E> {
                Ok(LossyBool(false))
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> std::result::Result<Self::Value, E> {
                Ok(LossyBool(false))
            }
            fn visit_str<E: de::Error>(self, _: &str) -> std::result::Result<Self::Value, E> {
                Ok(LossyBool(false))
            }
            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(LossyBool(false))
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(LossyBool(false))
            }
        }
        deserializer.deserialize_any(V)
    }
}

/// Immediately estimates tokens for a JSON string without retaining the text in memory.
struct TokenizedOptStr {
    present: bool,
    non_empty: bool,
    tokens: u64,
}

impl<'de> Deserialize<'de> for TokenizedOptStr {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = TokenizedOptStr;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("optional string")
            }
            fn visit_str<E: de::Error>(self, v: &str) -> std::result::Result<Self::Value, E> {
                Ok(TokenizedOptStr {
                    present: true,
                    non_empty: !v.is_empty(),
                    tokens: estimate_tokens(v),
                })
            }
            fn visit_unit<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(TokenizedOptStr {
                    present: false,
                    non_empty: false,
                    tokens: 0,
                })
            }
            fn visit_none<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(TokenizedOptStr {
                    present: false,
                    non_empty: false,
                    tokens: 0,
                })
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> std::result::Result<Self::Value, E> {
                Ok(TokenizedOptStr {
                    present: false,
                    non_empty: false,
                    tokens: 0,
                })
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> std::result::Result<Self::Value, E> {
                Ok(TokenizedOptStr {
                    present: false,
                    non_empty: false,
                    tokens: 0,
                })
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> std::result::Result<Self::Value, E> {
                Ok(TokenizedOptStr {
                    present: false,
                    non_empty: false,
                    tokens: 0,
                })
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> std::result::Result<Self::Value, E> {
                Ok(TokenizedOptStr {
                    present: false,
                    non_empty: false,
                    tokens: 0,
                })
            }
            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(TokenizedOptStr {
                    present: false,
                    non_empty: false,
                    tokens: 0,
                })
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(TokenizedOptStr {
                    present: false,
                    non_empty: false,
                    tokens: 0,
                })
            }
        }
        deserializer.deserialize_any(V)
    }
}

struct LossyUtcDay(Option<String>);

impl<'de> Deserialize<'de> for LossyUtcDay {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = LossyUtcDay;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("unix timestamp or RFC 3339 date")
            }
            fn visit_i64<E: de::Error>(self, v: i64) -> std::result::Result<Self::Value, E> {
                Ok(LossyUtcDay(Some(utc_day_from_unix_secs(v))))
            }
            fn visit_u64<E: de::Error>(self, v: u64) -> std::result::Result<Self::Value, E> {
                Ok(LossyUtcDay(
                    i64::try_from(v).ok().map(utc_day_from_unix_secs),
                ))
            }
            fn visit_f64<E: de::Error>(self, v: f64) -> std::result::Result<Self::Value, E> {
                Ok(LossyUtcDay(utc_day_from_unix_f64(v)))
            }
            fn visit_str<E: de::Error>(self, v: &str) -> std::result::Result<Self::Value, E> {
                let trimmed = v.trim();
                if trimmed.is_empty() {
                    return Ok(LossyUtcDay(None));
                }
                Ok(LossyUtcDay(utc_day_from_rfc3339(trimmed).or_else(|| {
                    trimmed.parse::<f64>().ok().and_then(utc_day_from_unix_f64)
                })))
            }
            fn visit_unit<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyUtcDay(None))
            }
            fn visit_none<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyUtcDay(None))
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> std::result::Result<Self::Value, E> {
                Ok(LossyUtcDay(None))
            }
            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(LossyUtcDay(None))
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(LossyUtcDay(None))
            }
        }
        deserializer.deserialize_any(V)
    }
}

/// Extracts URL or hashed inline data from either `"image_url": "..."` or `"image_url": { "url": "..." }`.
struct LossyImageUrlField(Option<String>);

impl<'de> Deserialize<'de> for LossyImageUrlField {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = LossyImageUrlField;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("image_url string or object")
            }
            fn visit_str<E: de::Error>(self, v: &str) -> std::result::Result<Self::Value, E> {
                Ok(LossyImageUrlField(normalize_non_empty(v)))
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut url = None;
                while let Some(key) = map.next_key::<String>()? {
                    if key == "url" {
                        url = map.next_value::<LossyOptString>()?.0;
                    } else {
                        let _ = map.next_value::<IgnoredAny>()?;
                    }
                }
                Ok(LossyImageUrlField(
                    url.as_deref().and_then(normalize_non_empty),
                ))
            }
            fn visit_unit<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyImageUrlField(None))
            }
            fn visit_none<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyImageUrlField(None))
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> std::result::Result<Self::Value, E> {
                Ok(LossyImageUrlField(None))
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> std::result::Result<Self::Value, E> {
                Ok(LossyImageUrlField(None))
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> std::result::Result<Self::Value, E> {
                Ok(LossyImageUrlField(None))
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> std::result::Result<Self::Value, E> {
                Ok(LossyImageUrlField(None))
            }
            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(LossyImageUrlField(None))
            }
        }
        deserializer.deserialize_any(V)
    }
}

/// Extracts stable image identity from a nested `"source": { ... }` object (e.g. Claude base64/file blocks).
struct LossyImageSource(ImageRef);

impl<'de> Deserialize<'de> for LossyImageSource {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = LossyImageSource;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("image source object")
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut img = ImageRef::default();
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "file_uuid" | "file_id" => {
                            if let Some(v) = map.next_value::<LossyOptString>()?.0 {
                                img.set_id_preferred(&v);
                            }
                        }
                        "uuid" | "id" => {
                            if let Some(v) = map.next_value::<LossyOptString>()?.0 {
                                img.set_id(&v);
                            }
                        }
                        "asset_pointer" => {
                            if let Some(v) = map.next_value::<LossyOptString>()?.0 {
                                img.set_asset_pointer(&v);
                            }
                        }
                        "content_hash" | "sha256" | "hash" => {
                            if let Some(v) = map.next_value::<LossyOptString>()?.0 {
                                img.set_content_hash(&v);
                            }
                        }
                        "data" => {
                            if let Some(hash) = map.next_value::<HashedOptStr>()?.0 {
                                img.set_content_hash(&hash);
                            }
                        }
                        "url" => {
                            if let Some(v) = map.next_value::<LossyOptString>()?.0 {
                                img.set_url_or_data(&v);
                            }
                        }
                        _ => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(LossyImageSource(img))
            }
            fn visit_unit<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyImageSource(ImageRef::default()))
            }
            fn visit_none<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyImageSource(ImageRef::default()))
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> std::result::Result<Self::Value, E> {
                Ok(LossyImageSource(ImageRef::default()))
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> std::result::Result<Self::Value, E> {
                Ok(LossyImageSource(ImageRef::default()))
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> std::result::Result<Self::Value, E> {
                Ok(LossyImageSource(ImageRef::default()))
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> std::result::Result<Self::Value, E> {
                Ok(LossyImageSource(ImageRef::default()))
            }
            fn visit_str<E: de::Error>(self, _: &str) -> std::result::Result<Self::Value, E> {
                Ok(LossyImageSource(ImageRef::default()))
            }
            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(LossyImageSource(ImageRef::default()))
            }
        }
        deserializer.deserialize_any(V)
    }
}

/// Hashes an inline base64 payload immediately during deserialization so it is never retained.
struct HashedOptStr(Option<String>);

impl<'de> Deserialize<'de> for HashedOptStr {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = HashedOptStr;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("optional base64 string")
            }
            fn visit_str<E: de::Error>(self, v: &str) -> std::result::Result<Self::Value, E> {
                let trimmed = v.trim();
                if trimmed.is_empty() {
                    Ok(HashedOptStr(None))
                } else {
                    Ok(HashedOptStr(Some(hash_image_bytes(trimmed))))
                }
            }
            fn visit_unit<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(HashedOptStr(None))
            }
            fn visit_none<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(HashedOptStr(None))
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> std::result::Result<Self::Value, E> {
                Ok(HashedOptStr(None))
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> std::result::Result<Self::Value, E> {
                Ok(HashedOptStr(None))
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> std::result::Result<Self::Value, E> {
                Ok(HashedOptStr(None))
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> std::result::Result<Self::Value, E> {
                Ok(HashedOptStr(None))
            }
            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(HashedOptStr(None))
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(HashedOptStr(None))
            }
        }
        deserializer.deserialize_any(V)
    }
}

// ---------------------------------------------------------------------------
// ChatGPT export parser
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChatGptContentKind {
    Message,
    Thoughts,
    Ignored,
}

fn classify_chatgpt_content_type(content_type: Option<&str>) -> ChatGptContentKind {
    let Some(ct) = content_type.map(str::trim).filter(|s| !s.is_empty()) else {
        return ChatGptContentKind::Message;
    };
    match ct.to_ascii_lowercase().as_str() {
        "text" | "multimodal_text" | "code" | "execution_output" => ChatGptContentKind::Message,
        "thoughts" => ChatGptContentKind::Thoughts,
        // UI chrome & hidden/editable context (`reasoning_recap`, `user_editable_context`,
        // `model_editable_context`, `tether_browsing_display`, `tether_quote`,
        // `sonic_webpage`, `system_error`, `super_widget`, etc.).
        _ => ChatGptContentKind::Ignored,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChatGptNodeKind {
    AssistantReply,
    AssistantThoughts,
    Context,
    Ignored,
}

struct ChatGptNode {
    parent: Option<String>,
    kind: ChatGptNodeKind,
    text_tokens: u64,
    image_count: u64,
    day: Option<String>,
    model: Option<String>,
}

impl ChatGptNode {
    fn ancestor_contribution(&self) -> u64 {
        if self.kind == ChatGptNodeKind::Ignored {
            return 0;
        }
        self.text_tokens
            .saturating_add(self.image_count.saturating_mul(IMAGE_INPUT_TOKENS))
    }
}

struct LossyChatGptMapping(Option<BTreeMap<String, ChatGptNode>>);

impl<'de> Deserialize<'de> for LossyChatGptMapping {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = LossyChatGptMapping;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("ChatGPT mapping object")
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut nodes = BTreeMap::new();
                while let Some((node_id, node_opt)) =
                    map.next_entry::<String, LossyChatGptNode>()?
                {
                    if let Some(node) = node_opt.0 {
                        nodes.insert(node_id, node);
                    }
                }
                Ok(LossyChatGptMapping(Some(nodes)))
            }
            fn visit_unit<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptMapping(None))
            }
            fn visit_none<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptMapping(None))
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptMapping(None))
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptMapping(None))
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptMapping(None))
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptMapping(None))
            }
            fn visit_str<E: de::Error>(self, _: &str) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptMapping(None))
            }
            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(LossyChatGptMapping(None))
            }
        }
        deserializer.deserialize_any(V)
    }
}

struct LossyChatGptNode(Option<ChatGptNode>);

impl<'de> Deserialize<'de> for LossyChatGptNode {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = LossyChatGptNode;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("ChatGPT mapping node object")
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut parent: Option<String> = None;
                let mut message: Option<RawChatGptMessage> = None;

                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "parent" => {
                            parent = map
                                .next_value::<LossyOptString>()?
                                .0
                                .filter(|s| !s.is_empty());
                        }
                        "message" => {
                            message = map.next_value::<LossyChatGptMessage>()?.0;
                        }
                        _ => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }

                let Some(msg) = message else {
                    return Ok(LossyChatGptNode(Some(ChatGptNode {
                        parent,
                        kind: ChatGptNodeKind::Ignored,
                        text_tokens: 0,
                        image_count: 0,
                        day: None,
                        model: None,
                    })));
                };

                let role = msg.author_role.as_deref();
                let author_name = msg.author_name.as_deref();
                let recipient = msg.recipient.as_deref();
                let meta = msg.metadata.unwrap_or_default();
                let content = msg.content.unwrap_or_default();

                let hidden = meta.is_visually_hidden_from_conversation
                    || meta.is_user_system_message
                    || meta.is_hidden
                    || matches!(role, Some("system" | "developer"))
                    || author_name.is_some_and(|n| n.eq_ignore_ascii_case("bio"))
                    || recipient.is_some_and(|r| r.eq_ignore_ascii_case("bio"));

                let content_kind = classify_chatgpt_content_type(content.content_type.as_deref());

                let (kind, text_tokens, image_count) =
                    if hidden || role.is_none() || content_kind == ChatGptContentKind::Ignored {
                        (ChatGptNodeKind::Ignored, 0, 0)
                    } else if content_kind == ChatGptContentKind::Thoughts {
                        let tokens = content.thoughts_tokens.saturating_add(content.text_tokens);
                        if matches!(role, Some("assistant")) && tokens > 0 {
                            (ChatGptNodeKind::AssistantThoughts, tokens, 0)
                        } else {
                            (ChatGptNodeKind::Ignored, 0, 0)
                        }
                    } else {
                        let tokens = content.text_tokens.saturating_add(meta.att_text_tokens);
                        let images = dedupe_chatgpt_images(&content.part_images, &meta.att_images);
                        let kind = if matches!(role, Some("assistant")) {
                            if tokens > 0 || images > 0 {
                                ChatGptNodeKind::AssistantReply
                            } else {
                                ChatGptNodeKind::Ignored
                            }
                        } else {
                            ChatGptNodeKind::Context
                        };
                        (kind, tokens, images)
                    };

                Ok(LossyChatGptNode(Some(ChatGptNode {
                    parent,
                    kind,
                    text_tokens,
                    image_count,
                    day: msg.create_time.or(msg.update_time),
                    model: meta.model_slug.or(meta.default_model_slug),
                })))
            }
            fn visit_unit<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptNode(None))
            }
            fn visit_none<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptNode(None))
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptNode(None))
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptNode(None))
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptNode(None))
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptNode(None))
            }
            fn visit_str<E: de::Error>(self, _: &str) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptNode(None))
            }
            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(LossyChatGptNode(None))
            }
        }
        deserializer.deserialize_any(V)
    }
}

#[derive(Default)]
struct RawChatGptMessage {
    author_role: Option<String>,
    author_name: Option<String>,
    recipient: Option<String>,
    create_time: Option<String>,
    update_time: Option<String>,
    content: Option<RawChatGptContent>,
    metadata: Option<RawChatGptMetadata>,
}

struct LossyChatGptMessage(Option<RawChatGptMessage>);

impl<'de> Deserialize<'de> for LossyChatGptMessage {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = LossyChatGptMessage;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("ChatGPT message object")
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut msg = RawChatGptMessage::default();
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "author" => {
                            let author = map.next_value::<LossyChatGptAuthor>()?;
                            msg.author_role = author.role;
                            msg.author_name = author.name;
                        }
                        "recipient" => {
                            msg.recipient = map.next_value::<LossyOptString>()?.0;
                        }
                        "create_time" => {
                            msg.create_time = map.next_value::<LossyUtcDay>()?.0;
                        }
                        "update_time" => {
                            msg.update_time = map.next_value::<LossyUtcDay>()?.0;
                        }
                        "content" => {
                            msg.content = map.next_value::<LossyChatGptContent>()?.0;
                        }
                        "metadata" => {
                            msg.metadata = map.next_value::<LossyChatGptMetadata>()?.0;
                        }
                        _ => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(LossyChatGptMessage(Some(msg)))
            }
            fn visit_unit<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptMessage(None))
            }
            fn visit_none<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptMessage(None))
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptMessage(None))
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptMessage(None))
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptMessage(None))
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptMessage(None))
            }
            fn visit_str<E: de::Error>(self, _: &str) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptMessage(None))
            }
            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(LossyChatGptMessage(None))
            }
        }
        deserializer.deserialize_any(V)
    }
}

#[derive(Default)]
struct LossyChatGptAuthor {
    role: Option<String>,
    name: Option<String>,
}

impl<'de> Deserialize<'de> for LossyChatGptAuthor {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = LossyChatGptAuthor;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("ChatGPT author object")
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut author = LossyChatGptAuthor::default();
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "role" => author.role = map.next_value::<LossyOptString>()?.0,
                        "name" => author.name = map.next_value::<LossyOptString>()?.0,
                        _ => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(author)
            }
            fn visit_unit<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptAuthor::default())
            }
            fn visit_none<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptAuthor::default())
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptAuthor::default())
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptAuthor::default())
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptAuthor::default())
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptAuthor::default())
            }
            fn visit_str<E: de::Error>(self, _: &str) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptAuthor::default())
            }
            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(LossyChatGptAuthor::default())
            }
        }
        deserializer.deserialize_any(V)
    }
}

#[derive(Default)]
struct RawChatGptMetadata {
    model_slug: Option<String>,
    default_model_slug: Option<String>,
    is_visually_hidden_from_conversation: bool,
    is_user_system_message: bool,
    is_hidden: bool,
    att_text_tokens: u64,
    att_images: Vec<ImageRef>,
}

struct LossyChatGptMetadata(Option<RawChatGptMetadata>);

impl<'de> Deserialize<'de> for LossyChatGptMetadata {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = LossyChatGptMetadata;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("ChatGPT metadata object")
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut meta = RawChatGptMetadata::default();
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "model_slug" => {
                            meta.model_slug = map.next_value::<LossyOptString>()?.0;
                        }
                        "default_model_slug" => {
                            meta.default_model_slug = map.next_value::<LossyOptString>()?.0;
                        }
                        "is_visually_hidden_from_conversation" => {
                            meta.is_visually_hidden_from_conversation =
                                map.next_value::<LossyBool>()?.0;
                        }
                        "is_user_system_message" => {
                            meta.is_user_system_message = map.next_value::<LossyBool>()?.0;
                        }
                        "is_hidden" => {
                            meta.is_hidden = map.next_value::<LossyBool>()?.0;
                        }
                        "attachments" => {
                            let parsed = map.next_value::<LossyChatGptAttachments>()?;
                            meta.att_text_tokens =
                                meta.att_text_tokens.saturating_add(parsed.text_tokens);
                            meta.att_images.extend(parsed.images);
                        }
                        _ => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(LossyChatGptMetadata(Some(meta)))
            }
            fn visit_unit<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptMetadata(None))
            }
            fn visit_none<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptMetadata(None))
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptMetadata(None))
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptMetadata(None))
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptMetadata(None))
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptMetadata(None))
            }
            fn visit_str<E: de::Error>(self, _: &str) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptMetadata(None))
            }
            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(LossyChatGptMetadata(None))
            }
        }
        deserializer.deserialize_any(V)
    }
}

#[derive(Default)]
struct LossyChatGptAttachments {
    text_tokens: u64,
    images: Vec<ImageRef>,
}

impl<'de> Deserialize<'de> for LossyChatGptAttachments {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = LossyChatGptAttachments;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("ChatGPT attachments array")
            }
            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut out = LossyChatGptAttachments::default();
                while let Some(item) = seq.next_element::<LossyChatGptAttachmentItem>()? {
                    out.text_tokens = out.text_tokens.saturating_add(item.text_tokens);
                    if let Some(img) = item.image {
                        out.images.push(img);
                    }
                }
                Ok(out)
            }
            fn visit_unit<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptAttachments::default())
            }
            fn visit_none<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptAttachments::default())
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptAttachments::default())
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptAttachments::default())
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptAttachments::default())
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptAttachments::default())
            }
            fn visit_str<E: de::Error>(self, _: &str) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptAttachments::default())
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(LossyChatGptAttachments::default())
            }
        }
        deserializer.deserialize_any(V)
    }
}

#[derive(Default)]
struct LossyChatGptAttachmentItem {
    text_tokens: u64,
    image: Option<ImageRef>,
}

impl<'de> Deserialize<'de> for LossyChatGptAttachmentItem {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = LossyChatGptAttachmentItem;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("ChatGPT attachment object")
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut extracted: Option<u64> = None;
                let mut text: Option<u64> = None;
                let mut is_image = false;
                let mut img = ImageRef::default();

                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "extracted_content" => {
                            let tok = map.next_value::<TokenizedOptStr>()?;
                            if tok.present {
                                extracted = Some(tok.tokens);
                            }
                        }
                        "text" => {
                            let tok = map.next_value::<TokenizedOptStr>()?;
                            if tok.present {
                                text = Some(tok.tokens);
                            }
                        }
                        "mimeType" | "mime_type" | "file_type" | "content_type" => {
                            if let Some(mime) = map.next_value::<LossyOptString>()?.0
                                && is_mime_image(&mime)
                            {
                                is_image = true;
                            }
                        }
                        "file_kind" => {
                            if let Some(kind) = map.next_value::<LossyOptString>()?.0
                                && kind.eq_ignore_ascii_case("image")
                            {
                                is_image = true;
                            }
                        }
                        "name" | "file_name" => {
                            if let Some(name) = map.next_value::<LossyOptString>()?.0
                                && has_image_extension(&name)
                            {
                                is_image = true;
                            }
                        }
                        "file_uuid" | "file_id" => {
                            if let Some(v) = map.next_value::<LossyOptString>()?.0 {
                                img.set_id_preferred(&v);
                            }
                        }
                        "uuid" | "id" => {
                            if let Some(v) = map.next_value::<LossyOptString>()?.0 {
                                img.set_id(&v);
                            }
                        }
                        "asset_pointer" => {
                            if let Some(v) = map.next_value::<LossyOptString>()?.0 {
                                img.set_asset_pointer(&v);
                            }
                        }
                        "content_hash" | "sha256" | "hash" => {
                            if let Some(v) = map.next_value::<LossyOptString>()?.0 {
                                img.set_content_hash(&v);
                            }
                        }
                        "url" => {
                            if let Some(v) = map.next_value::<LossyOptString>()?.0 {
                                img.set_url_or_data(&v);
                            }
                        }
                        _ => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }

                Ok(LossyChatGptAttachmentItem {
                    text_tokens: extracted.or(text).unwrap_or(0),
                    image: is_image.then_some(img),
                })
            }
            fn visit_unit<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptAttachmentItem::default())
            }
            fn visit_none<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptAttachmentItem::default())
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptAttachmentItem::default())
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptAttachmentItem::default())
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptAttachmentItem::default())
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptAttachmentItem::default())
            }
            fn visit_str<E: de::Error>(self, _: &str) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptAttachmentItem::default())
            }
            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(LossyChatGptAttachmentItem::default())
            }
        }
        deserializer.deserialize_any(V)
    }
}

#[derive(Default)]
struct RawChatGptContent {
    content_type: Option<String>,
    text_tokens: u64,
    thoughts_tokens: u64,
    part_images: Vec<ImageRef>,
}

struct LossyChatGptContent(Option<RawChatGptContent>);

impl<'de> Deserialize<'de> for LossyChatGptContent {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = LossyChatGptContent;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("ChatGPT content object")
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut content = RawChatGptContent::default();
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "content_type" => {
                            content.content_type = map.next_value::<LossyOptString>()?.0;
                        }
                        "parts" => {
                            let parsed = map.next_value::<LossyChatGptParts>()?;
                            content.text_tokens =
                                content.text_tokens.saturating_add(parsed.text_tokens);
                            content.part_images.extend(parsed.images);
                        }
                        "text" | "result" => {
                            let tok = map.next_value::<TokenizedOptStr>()?;
                            content.text_tokens = content.text_tokens.saturating_add(tok.tokens);
                        }
                        "thoughts" => {
                            let parsed = map.next_value::<LossyChatGptThoughts>()?;
                            content.thoughts_tokens =
                                content.thoughts_tokens.saturating_add(parsed.0);
                        }
                        // Intentionally do NOT read top-level `content.content` (used by
                        // `reasoning_recap` UI chrome such as "Thought for 12 seconds").
                        _ => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(LossyChatGptContent(Some(content)))
            }
            fn visit_unit<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptContent(None))
            }
            fn visit_none<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptContent(None))
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptContent(None))
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptContent(None))
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptContent(None))
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptContent(None))
            }
            fn visit_str<E: de::Error>(self, _: &str) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptContent(None))
            }
            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(LossyChatGptContent(None))
            }
        }
        deserializer.deserialize_any(V)
    }
}

#[derive(Default)]
struct LossyChatGptParts {
    text_tokens: u64,
    images: Vec<ImageRef>,
}

impl<'de> Deserialize<'de> for LossyChatGptParts {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = LossyChatGptParts;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("ChatGPT parts array")
            }
            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut out = LossyChatGptParts::default();
                while let Some(part) = seq.next_element::<LossyChatGptPart>()? {
                    out.text_tokens = out.text_tokens.saturating_add(part.text_tokens);
                    if let Some(img) = part.image {
                        out.images.push(img);
                    }
                }
                Ok(out)
            }
            fn visit_unit<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptParts::default())
            }
            fn visit_none<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptParts::default())
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptParts::default())
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptParts::default())
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptParts::default())
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptParts::default())
            }
            fn visit_str<E: de::Error>(self, _: &str) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptParts::default())
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(LossyChatGptParts::default())
            }
        }
        deserializer.deserialize_any(V)
    }
}

#[derive(Default)]
struct LossyChatGptPart {
    text_tokens: u64,
    image: Option<ImageRef>,
}

impl<'de> Deserialize<'de> for LossyChatGptPart {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = LossyChatGptPart;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("ChatGPT part string or object")
            }
            fn visit_str<E: de::Error>(self, v: &str) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptPart {
                    text_tokens: estimate_tokens(v),
                    image: None,
                })
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut content_type: Option<String> = None;
                let mut part_type: Option<String> = None;
                let mut text_tok: Option<u64> = None;
                let mut inner_content_tok: Option<u64> = None;
                let mut img = ImageRef::default();

                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "content_type" => {
                            content_type = map.next_value::<LossyOptString>()?.0;
                        }
                        "type" => {
                            part_type = map.next_value::<LossyOptString>()?.0;
                        }
                        "asset_pointer" => {
                            if let Some(v) = map.next_value::<LossyOptString>()?.0 {
                                img.set_asset_pointer(&v);
                            }
                        }
                        "file_uuid" | "file_id" => {
                            if let Some(v) = map.next_value::<LossyOptString>()?.0 {
                                img.set_id_preferred(&v);
                            }
                        }
                        "uuid" | "id" => {
                            if let Some(v) = map.next_value::<LossyOptString>()?.0 {
                                img.set_id(&v);
                            }
                        }
                        "content_hash" | "sha256" | "hash" => {
                            if let Some(v) = map.next_value::<LossyOptString>()?.0 {
                                img.set_content_hash(&v);
                            }
                        }
                        "url" => {
                            if let Some(v) = map.next_value::<LossyOptString>()?.0 {
                                img.set_url_or_data(&v);
                            }
                        }
                        "image_url" => {
                            if let Some(v) = map.next_value::<LossyImageUrlField>()?.0 {
                                img.set_url_or_data(&v);
                            }
                        }
                        "source" => {
                            let src = map.next_value::<LossyImageSource>()?.0;
                            img.merge_from(&src);
                        }
                        "text" => {
                            let tok = map.next_value::<TokenizedOptStr>()?;
                            if tok.present {
                                text_tok = Some(tok.tokens);
                            }
                        }
                        "content" => {
                            let tok = map.next_value::<TokenizedOptStr>()?;
                            if tok.present {
                                inner_content_tok = Some(tok.tokens);
                            }
                        }
                        _ => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }

                if is_chatgpt_image_part_fields(content_type.as_deref(), part_type.as_deref()) {
                    Ok(LossyChatGptPart {
                        text_tokens: 0,
                        image: Some(img),
                    })
                } else {
                    Ok(LossyChatGptPart {
                        text_tokens: text_tok.or(inner_content_tok).unwrap_or(0),
                        image: None,
                    })
                }
            }
            fn visit_unit<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptPart::default())
            }
            fn visit_none<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptPart::default())
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptPart::default())
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptPart::default())
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptPart::default())
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptPart::default())
            }
            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(LossyChatGptPart::default())
            }
        }
        deserializer.deserialize_any(V)
    }
}

fn is_chatgpt_image_part_fields(content_type: Option<&str>, part_type: Option<&str>) -> bool {
    if let Some(ct) = content_type
        && ct.eq_ignore_ascii_case("image_asset_pointer")
    {
        return true;
    }
    if let Some(ty) = part_type
        && matches!(
            ty.to_ascii_lowercase().as_str(),
            "image" | "image_url" | "input_image"
        )
    {
        return true;
    }
    false
}

struct LossyChatGptThoughts(u64);

impl<'de> Deserialize<'de> for LossyChatGptThoughts {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = LossyChatGptThoughts;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("ChatGPT thoughts array")
            }
            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut tokens: u64 = 0;
                while let Some(item) = seq.next_element::<LossyChatGptThoughtItem>()? {
                    tokens = tokens.saturating_add(item.0);
                }
                Ok(LossyChatGptThoughts(tokens))
            }
            fn visit_unit<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptThoughts(0))
            }
            fn visit_none<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptThoughts(0))
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptThoughts(0))
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptThoughts(0))
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptThoughts(0))
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptThoughts(0))
            }
            fn visit_str<E: de::Error>(self, _: &str) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptThoughts(0))
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(LossyChatGptThoughts(0))
            }
        }
        deserializer.deserialize_any(V)
    }
}

struct LossyChatGptThoughtItem(u64);

impl<'de> Deserialize<'de> for LossyChatGptThoughtItem {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = LossyChatGptThoughtItem;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("ChatGPT thought string or object")
            }
            fn visit_str<E: de::Error>(self, v: &str) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptThoughtItem(estimate_tokens(v)))
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut tokens: u64 = 0;
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "summary" | "content" => {
                            let tok = map.next_value::<TokenizedOptStr>()?;
                            tokens = tokens.saturating_add(tok.tokens);
                        }
                        _ => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(LossyChatGptThoughtItem(tokens))
            }
            fn visit_unit<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptThoughtItem(0))
            }
            fn visit_none<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptThoughtItem(0))
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptThoughtItem(0))
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptThoughtItem(0))
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptThoughtItem(0))
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptThoughtItem(0))
            }
            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(LossyChatGptThoughtItem(0))
            }
        }
        deserializer.deserialize_any(V)
    }
}

fn process_chatgpt_conversation(
    nodes: BTreeMap<String, ChatGptNode>,
    conv_default_model: Option<&str>,
    conv_fallback_day: Option<String>,
    conv_idx: usize,
    buckets: &mut BTreeMap<(String, &'static str, String), RowAcc>,
) {
    // Memoized prefix sums for cycle-free nodes only. Iterating `BTreeMap` guarantees
    // deterministic traversal order regardless of hash randomization.
    let mut chain_total: HashMap<&str, u64> = HashMap::with_capacity(nodes.len());

    for (node_id, node) in &nodes {
        if node.kind != ChatGptNodeKind::AssistantReply {
            continue;
        }

        // Merge immediately preceding same-turn `thoughts` nodes (passing through UI
        // chrome / ignored nodes such as `reasoning_recap`) into this turn's output so
        // thinking tokens count as output of the reply turn rather than extra turns or
        // self-billed input.
        let mut turn_output = node.text_tokens;
        let mut turn_visited: HashSet<&str> = HashSet::new();
        turn_visited.insert(node_id.as_str());

        let mut cursor = node.parent.as_deref();
        let turn_input_start: Option<&str> = loop {
            let Some(pid) = cursor else {
                break None;
            };
            if turn_visited.contains(pid) {
                break None;
            }
            let Some(pnode) = nodes.get(pid) else {
                break None;
            };
            match pnode.kind {
                ChatGptNodeKind::AssistantThoughts => {
                    turn_visited.insert(pid);
                    turn_output = turn_output.saturating_add(pnode.text_tokens);
                    cursor = pnode.parent.as_deref();
                }
                ChatGptNodeKind::Ignored => {
                    turn_visited.insert(pid);
                    cursor = pnode.parent.as_deref();
                }
                ChatGptNodeKind::Context | ChatGptNodeKind::AssistantReply => {
                    break Some(pid);
                }
            }
        };

        if turn_output == 0 && node.image_count == 0 {
            continue;
        }
        let Some(day) = node.day.as_deref().or(conv_fallback_day.as_deref()) else {
            continue;
        };
        let input = turn_input_start
            .map(|start| chatgpt_chain_total(start, &turn_visited, &nodes, &mut chain_total))
            .unwrap_or(0);
        let model = normalize_model(node.model.as_deref().or(conv_default_model));
        let key = (day.to_string(), "chatgpt", model);
        buckets
            .entry(key)
            .or_default()
            .record(input, turn_output, conv_idx);
    }
}

fn chatgpt_chain_total<'a>(
    start: &'a str,
    seed_visited: &HashSet<&'a str>,
    nodes: &'a BTreeMap<String, ChatGptNode>,
    memo: &mut HashMap<&'a str, u64>,
) -> u64 {
    if seed_visited.contains(start) {
        return 0;
    }
    if let Some(&cached) = memo.get(start) {
        return cached;
    }

    let mut path: Vec<&'a str> = Vec::new();
    let mut visiting: HashSet<&'a str> = seed_visited.clone();
    let mut cursor = Some(start);
    let mut acc: u64 = 0;
    let mut hit_cycle = false;

    while let Some(id) = cursor {
        if let Some(&cached) = memo.get(id) {
            acc = cached;
            break;
        }
        if !visiting.insert(id) {
            // Cycle guard: stop without self-counting and never poison `memo`.
            hit_cycle = true;
            break;
        }
        let Some(node) = nodes.get(id) else {
            break;
        };
        path.push(id);
        cursor = node.parent.as_deref();
    }

    for &id in path.iter().rev() {
        let contribution = nodes.get(id).map_or(0, ChatGptNode::ancestor_contribution);
        acc = acc.saturating_add(contribution);
        if !hit_cycle {
            memo.insert(id, acc);
        }
    }

    acc
}

// ---------------------------------------------------------------------------
// Claude export parser
// ---------------------------------------------------------------------------

struct ClaudeMessageSummary {
    uuid: Option<String>,
    parent_uuid: Option<String>,
    is_assistant: bool,
    counts_as_ancestor: bool,
    text_tokens: u64,
    image_count: u64,
    day: Option<String>,
    model: Option<String>,
}

impl ClaudeMessageSummary {
    fn ancestor_contribution(&self) -> u64 {
        if !self.counts_as_ancestor {
            return 0;
        }
        self.text_tokens
            .saturating_add(self.image_count.saturating_mul(IMAGE_INPUT_TOKENS))
    }
}

struct LossyClaudeMessages(Option<Vec<ClaudeMessageSummary>>);

impl<'de> Deserialize<'de> for LossyClaudeMessages {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = LossyClaudeMessages;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("Claude chat_messages array")
            }
            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut out = Vec::new();
                while let Some(item) = seq.next_element::<LossyClaudeMessage>()? {
                    if let Some(msg) = item.0 {
                        out.push(msg);
                    }
                }
                Ok(LossyClaudeMessages(Some(out)))
            }
            fn visit_unit<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyClaudeMessages(None))
            }
            fn visit_none<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyClaudeMessages(None))
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> std::result::Result<Self::Value, E> {
                Ok(LossyClaudeMessages(None))
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> std::result::Result<Self::Value, E> {
                Ok(LossyClaudeMessages(None))
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> std::result::Result<Self::Value, E> {
                Ok(LossyClaudeMessages(None))
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> std::result::Result<Self::Value, E> {
                Ok(LossyClaudeMessages(None))
            }
            fn visit_str<E: de::Error>(self, _: &str) -> std::result::Result<Self::Value, E> {
                Ok(LossyClaudeMessages(None))
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(LossyClaudeMessages(None))
            }
        }
        deserializer.deserialize_any(V)
    }
}

struct LossyClaudeMessage(Option<ClaudeMessageSummary>);

impl<'de> Deserialize<'de> for LossyClaudeMessage {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = LossyClaudeMessage;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("Claude message object")
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut uuid: Option<String> = None;
                let mut parent_uuid: Option<String> = None;
                let mut sender: Option<String> = None;
                let mut created_at: Option<String> = None;
                let mut updated_at: Option<String> = None;
                let mut model: Option<String> = None;
                let mut top_text_tokens: u64 = 0;
                let mut content_blocks = LossyClaudeContentBlocks::default();
                let mut attachments = LossyClaudeAttachments::default();
                let mut files = LossyClaudeFiles::default();

                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "uuid" => {
                            uuid = map
                                .next_value::<LossyOptString>()?
                                .0
                                .filter(|s| !s.is_empty());
                        }
                        "parent_message_uuid" => {
                            parent_uuid = map
                                .next_value::<LossyOptString>()?
                                .0
                                .filter(|s| !s.is_empty());
                        }
                        "sender" => {
                            sender = map.next_value::<LossyOptString>()?.0;
                        }
                        "created_at" => {
                            created_at = map.next_value::<LossyUtcDay>()?.0;
                        }
                        "updated_at" => {
                            updated_at = map.next_value::<LossyUtcDay>()?.0;
                        }
                        "model" => {
                            model = map.next_value::<LossyOptString>()?.0;
                        }
                        "text" => {
                            let tok = map.next_value::<TokenizedOptStr>()?;
                            top_text_tokens = tok.tokens;
                        }
                        "content" => {
                            let parsed = map.next_value::<LossyClaudeContentBlocks>()?;
                            content_blocks.text_tokens = content_blocks
                                .text_tokens
                                .saturating_add(parsed.text_tokens);
                            content_blocks.images.extend(parsed.images);
                        }
                        "attachments" => {
                            let parsed = map.next_value::<LossyClaudeAttachments>()?;
                            attachments.text_tokens =
                                attachments.text_tokens.saturating_add(parsed.text_tokens);
                            attachments.images.extend(parsed.images);
                        }
                        "files" => {
                            let parsed = map.next_value::<LossyClaudeFiles>()?;
                            files.text_tokens =
                                files.text_tokens.saturating_add(parsed.text_tokens);
                            files.images.extend(parsed.images);
                        }
                        _ => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }

                let is_system = matches!(sender.as_deref(), Some("system"));
                let is_assistant = matches!(sender.as_deref(), Some("assistant"));
                let counts_as_ancestor = !is_system && sender.is_some();

                let (text_tokens, image_count) = if is_system {
                    (0, 0)
                } else {
                    // Claude exports often carry both `content[]` and a flattened `text` mirror.
                    // Use `text` only when `content[]` was absent/empty or produced no tokens/images.
                    let body_tokens =
                        if content_blocks.text_tokens == 0 && content_blocks.images.is_empty() {
                            top_text_tokens
                        } else {
                            content_blocks.text_tokens
                        };
                    let total_text = body_tokens
                        .saturating_add(attachments.text_tokens)
                        .saturating_add(files.text_tokens);
                    let total_images = dedupe_claude_images(
                        &content_blocks.images,
                        &attachments.images,
                        &files.images,
                    );
                    (total_text, total_images)
                };

                Ok(LossyClaudeMessage(Some(ClaudeMessageSummary {
                    uuid,
                    parent_uuid,
                    is_assistant,
                    counts_as_ancestor,
                    text_tokens,
                    image_count,
                    day: created_at.or(updated_at),
                    model,
                })))
            }
            fn visit_unit<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyClaudeMessage(None))
            }
            fn visit_none<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyClaudeMessage(None))
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> std::result::Result<Self::Value, E> {
                Ok(LossyClaudeMessage(None))
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> std::result::Result<Self::Value, E> {
                Ok(LossyClaudeMessage(None))
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> std::result::Result<Self::Value, E> {
                Ok(LossyClaudeMessage(None))
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> std::result::Result<Self::Value, E> {
                Ok(LossyClaudeMessage(None))
            }
            fn visit_str<E: de::Error>(self, _: &str) -> std::result::Result<Self::Value, E> {
                Ok(LossyClaudeMessage(None))
            }
            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(LossyClaudeMessage(None))
            }
        }
        deserializer.deserialize_any(V)
    }
}

#[derive(Default)]
struct LossyClaudeContentBlocks {
    text_tokens: u64,
    images: Vec<ImageRef>,
}

impl<'de> Deserialize<'de> for LossyClaudeContentBlocks {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = LossyClaudeContentBlocks;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("Claude content block array")
            }
            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut out = LossyClaudeContentBlocks::default();
                while let Some(block) = seq.next_element::<LossyClaudeContentBlock>()? {
                    out.text_tokens = out.text_tokens.saturating_add(block.text_tokens);
                    out.images.extend(block.images);
                }
                Ok(out)
            }
            fn visit_unit<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyClaudeContentBlocks::default())
            }
            fn visit_none<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyClaudeContentBlocks::default())
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> std::result::Result<Self::Value, E> {
                Ok(LossyClaudeContentBlocks::default())
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> std::result::Result<Self::Value, E> {
                Ok(LossyClaudeContentBlocks::default())
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> std::result::Result<Self::Value, E> {
                Ok(LossyClaudeContentBlocks::default())
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> std::result::Result<Self::Value, E> {
                Ok(LossyClaudeContentBlocks::default())
            }
            fn visit_str<E: de::Error>(self, _: &str) -> std::result::Result<Self::Value, E> {
                Ok(LossyClaudeContentBlocks::default())
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(LossyClaudeContentBlocks::default())
            }
        }
        deserializer.deserialize_any(V)
    }
}

#[derive(Default)]
struct LossyClaudeContentBlock {
    text_tokens: u64,
    images: Vec<ImageRef>,
}

impl<'de> Deserialize<'de> for LossyClaudeContentBlock {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = LossyClaudeContentBlock;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("Claude content block")
            }
            fn visit_str<E: de::Error>(self, v: &str) -> std::result::Result<Self::Value, E> {
                Ok(LossyClaudeContentBlock {
                    text_tokens: estimate_tokens(v),
                    images: Vec::new(),
                })
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut block_type: Option<String> = None;
                let mut text_tok: u64 = 0;
                let mut thinking_tok: Option<u64> = None;
                let mut name_tok: u64 = 0;
                let mut message_tok: u64 = 0;
                let mut input_tok: u64 = 0;
                let mut sub_content = LossyClaudeToolResultContent::default();
                let mut img = ImageRef::default();

                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "type" => {
                            block_type = map.next_value::<LossyOptString>()?.0;
                        }
                        "text" => {
                            text_tok = map.next_value::<TokenizedOptStr>()?.tokens;
                        }
                        "thinking" => {
                            let tok = map.next_value::<TokenizedOptStr>()?;
                            if tok.present {
                                thinking_tok = Some(tok.tokens);
                            }
                        }
                        "name" => {
                            name_tok = map.next_value::<TokenizedOptStr>()?.tokens;
                        }
                        "message" => {
                            message_tok = map.next_value::<TokenizedOptStr>()?.tokens;
                        }
                        "input" => {
                            let val = map.next_value::<Value>()?;
                            input_tok = estimate_tool_input_tokens(&val);
                        }
                        "content" => {
                            sub_content = map.next_value::<LossyClaudeToolResultContent>()?;
                        }
                        "file_uuid" | "file_id" => {
                            if let Some(v) = map.next_value::<LossyOptString>()?.0 {
                                img.set_id_preferred(&v);
                            }
                        }
                        "uuid" | "id" => {
                            if let Some(v) = map.next_value::<LossyOptString>()?.0 {
                                img.set_id(&v);
                            }
                        }
                        "asset_pointer" => {
                            if let Some(v) = map.next_value::<LossyOptString>()?.0 {
                                img.set_asset_pointer(&v);
                            }
                        }
                        "content_hash" | "sha256" | "hash" => {
                            if let Some(v) = map.next_value::<LossyOptString>()?.0 {
                                img.set_content_hash(&v);
                            }
                        }
                        "url" => {
                            if let Some(v) = map.next_value::<LossyOptString>()?.0 {
                                img.set_url_or_data(&v);
                            }
                        }
                        "image_url" => {
                            if let Some(v) = map.next_value::<LossyImageUrlField>()?.0 {
                                img.set_url_or_data(&v);
                            }
                        }
                        "source" => {
                            let src = map.next_value::<LossyImageSource>()?.0;
                            img.merge_from(&src);
                        }
                        _ => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }

                let mut out = LossyClaudeContentBlock::default();
                match block_type.as_deref().unwrap_or("") {
                    "text" => {
                        out.text_tokens = text_tok;
                    }
                    "thinking" => {
                        out.text_tokens = thinking_tok.unwrap_or(text_tok);
                    }
                    "tool_use" => {
                        out.text_tokens = name_tok
                            .saturating_add(input_tok)
                            .saturating_add(message_tok)
                            .saturating_add(text_tok);
                    }
                    "tool_result" => {
                        out.text_tokens = sub_content.text_tokens.saturating_add(text_tok);
                        out.images = sub_content.images;
                    }
                    "image" | "image_url" => {
                        out.images.push(img);
                    }
                    _ => {
                        out.text_tokens = text_tok;
                    }
                }
                Ok(out)
            }
            fn visit_unit<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyClaudeContentBlock::default())
            }
            fn visit_none<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyClaudeContentBlock::default())
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> std::result::Result<Self::Value, E> {
                Ok(LossyClaudeContentBlock::default())
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> std::result::Result<Self::Value, E> {
                Ok(LossyClaudeContentBlock::default())
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> std::result::Result<Self::Value, E> {
                Ok(LossyClaudeContentBlock::default())
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> std::result::Result<Self::Value, E> {
                Ok(LossyClaudeContentBlock::default())
            }
            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(LossyClaudeContentBlock::default())
            }
        }
        deserializer.deserialize_any(V)
    }
}

#[derive(Default)]
struct LossyClaudeToolResultContent {
    text_tokens: u64,
    images: Vec<ImageRef>,
}

impl<'de> Deserialize<'de> for LossyClaudeToolResultContent {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = LossyClaudeToolResultContent;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("tool_result content")
            }
            fn visit_str<E: de::Error>(self, v: &str) -> std::result::Result<Self::Value, E> {
                Ok(LossyClaudeToolResultContent {
                    text_tokens: estimate_tokens(v),
                    images: Vec::new(),
                })
            }
            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut out = LossyClaudeToolResultContent::default();
                while let Some(block) = seq.next_element::<LossyClaudeContentBlock>()? {
                    out.text_tokens = out.text_tokens.saturating_add(block.text_tokens);
                    out.images.extend(block.images);
                }
                Ok(out)
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut tokens: u64 = 0;
                while let Some(key) = map.next_key::<String>()? {
                    if key == "text" {
                        tokens = tokens.saturating_add(map.next_value::<TokenizedOptStr>()?.tokens);
                    } else {
                        let _ = map.next_value::<IgnoredAny>()?;
                    }
                }
                Ok(LossyClaudeToolResultContent {
                    text_tokens: tokens,
                    images: Vec::new(),
                })
            }
            fn visit_unit<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyClaudeToolResultContent::default())
            }
            fn visit_none<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyClaudeToolResultContent::default())
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> std::result::Result<Self::Value, E> {
                Ok(LossyClaudeToolResultContent::default())
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> std::result::Result<Self::Value, E> {
                Ok(LossyClaudeToolResultContent::default())
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> std::result::Result<Self::Value, E> {
                Ok(LossyClaudeToolResultContent::default())
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> std::result::Result<Self::Value, E> {
                Ok(LossyClaudeToolResultContent::default())
            }
        }
        deserializer.deserialize_any(V)
    }
}

#[derive(Default)]
struct LossyClaudeAttachments {
    text_tokens: u64,
    images: Vec<ImageRef>,
}

impl<'de> Deserialize<'de> for LossyClaudeAttachments {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = LossyClaudeAttachments;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("Claude attachments array")
            }
            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut out = LossyClaudeAttachments::default();
                while let Some(item) = seq.next_element::<LossyClaudeFileOrAttachment<true>>()? {
                    out.text_tokens = out.text_tokens.saturating_add(item.text_tokens);
                    if let Some(img) = item.image {
                        out.images.push(img);
                    }
                }
                Ok(out)
            }
            fn visit_unit<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyClaudeAttachments::default())
            }
            fn visit_none<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyClaudeAttachments::default())
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> std::result::Result<Self::Value, E> {
                Ok(LossyClaudeAttachments::default())
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> std::result::Result<Self::Value, E> {
                Ok(LossyClaudeAttachments::default())
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> std::result::Result<Self::Value, E> {
                Ok(LossyClaudeAttachments::default())
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> std::result::Result<Self::Value, E> {
                Ok(LossyClaudeAttachments::default())
            }
            fn visit_str<E: de::Error>(self, _: &str) -> std::result::Result<Self::Value, E> {
                Ok(LossyClaudeAttachments::default())
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(LossyClaudeAttachments::default())
            }
        }
        deserializer.deserialize_any(V)
    }
}

#[derive(Default)]
struct LossyClaudeFiles {
    text_tokens: u64,
    images: Vec<ImageRef>,
}

impl<'de> Deserialize<'de> for LossyClaudeFiles {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = LossyClaudeFiles;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("Claude files array")
            }
            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut out = LossyClaudeFiles::default();
                while let Some(item) = seq.next_element::<LossyClaudeFileOrAttachment<false>>()? {
                    out.text_tokens = out.text_tokens.saturating_add(item.text_tokens);
                    if let Some(img) = item.image {
                        out.images.push(img);
                    }
                }
                Ok(out)
            }
            fn visit_unit<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyClaudeFiles::default())
            }
            fn visit_none<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyClaudeFiles::default())
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> std::result::Result<Self::Value, E> {
                Ok(LossyClaudeFiles::default())
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> std::result::Result<Self::Value, E> {
                Ok(LossyClaudeFiles::default())
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> std::result::Result<Self::Value, E> {
                Ok(LossyClaudeFiles::default())
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> std::result::Result<Self::Value, E> {
                Ok(LossyClaudeFiles::default())
            }
            fn visit_str<E: de::Error>(self, _: &str) -> std::result::Result<Self::Value, E> {
                Ok(LossyClaudeFiles::default())
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(LossyClaudeFiles::default())
            }
        }
        deserializer.deserialize_any(V)
    }
}

#[derive(Default)]
struct LossyClaudeFileOrAttachment<const SKIP_IMAGE_IF_EXTRACTED: bool> {
    text_tokens: u64,
    image: Option<ImageRef>,
}

impl<'de, const SKIP_IMAGE_IF_EXTRACTED: bool> Deserialize<'de>
    for LossyClaudeFileOrAttachment<SKIP_IMAGE_IF_EXTRACTED>
{
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct V<const SKIP_IMAGE_IF_EXTRACTED: bool>;
        impl<'de, const SKIP_IMAGE_IF_EXTRACTED: bool> Visitor<'de> for V<SKIP_IMAGE_IF_EXTRACTED> {
            type Value = LossyClaudeFileOrAttachment<SKIP_IMAGE_IF_EXTRACTED>;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("Claude file or attachment object")
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut extracted_tokens: u64 = 0;
                let mut has_extracted = false;
                let mut is_image = false;
                let mut img = ImageRef::default();

                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "extracted_content" => {
                            let tok = map.next_value::<TokenizedOptStr>()?;
                            if tok.non_empty {
                                extracted_tokens = tok.tokens;
                                has_extracted = true;
                            }
                        }
                        "mimeType" | "mime_type" | "file_type" | "content_type" => {
                            if let Some(mime) = map.next_value::<LossyOptString>()?.0
                                && is_mime_image(&mime)
                            {
                                is_image = true;
                            }
                        }
                        "file_kind" => {
                            if let Some(kind) = map.next_value::<LossyOptString>()?.0
                                && kind.eq_ignore_ascii_case("image")
                            {
                                is_image = true;
                            }
                        }
                        "name" | "file_name" => {
                            if let Some(name) = map.next_value::<LossyOptString>()?.0
                                && has_image_extension(&name)
                            {
                                is_image = true;
                            }
                        }
                        "file_uuid" | "file_id" => {
                            if let Some(v) = map.next_value::<LossyOptString>()?.0 {
                                img.set_id_preferred(&v);
                            }
                        }
                        "uuid" | "id" => {
                            if let Some(v) = map.next_value::<LossyOptString>()?.0 {
                                img.set_id(&v);
                            }
                        }
                        "asset_pointer" => {
                            if let Some(v) = map.next_value::<LossyOptString>()?.0 {
                                img.set_asset_pointer(&v);
                            }
                        }
                        "content_hash" | "sha256" | "hash" => {
                            if let Some(v) = map.next_value::<LossyOptString>()?.0 {
                                img.set_content_hash(&v);
                            }
                        }
                        "url" => {
                            if let Some(v) = map.next_value::<LossyOptString>()?.0 {
                                img.set_url_or_data(&v);
                            }
                        }
                        "source" => {
                            let src = map.next_value::<LossyImageSource>()?.0;
                            img.merge_from(&src);
                        }
                        _ => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }

                let include_image = is_image && !(SKIP_IMAGE_IF_EXTRACTED && has_extracted);
                Ok(LossyClaudeFileOrAttachment {
                    text_tokens: extracted_tokens,
                    image: include_image.then_some(img),
                })
            }
            fn visit_unit<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyClaudeFileOrAttachment::default())
            }
            fn visit_none<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyClaudeFileOrAttachment::default())
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> std::result::Result<Self::Value, E> {
                Ok(LossyClaudeFileOrAttachment::default())
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> std::result::Result<Self::Value, E> {
                Ok(LossyClaudeFileOrAttachment::default())
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> std::result::Result<Self::Value, E> {
                Ok(LossyClaudeFileOrAttachment::default())
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> std::result::Result<Self::Value, E> {
                Ok(LossyClaudeFileOrAttachment::default())
            }
            fn visit_str<E: de::Error>(self, _: &str) -> std::result::Result<Self::Value, E> {
                Ok(LossyClaudeFileOrAttachment::default())
            }
            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(LossyClaudeFileOrAttachment::default())
            }
        }
        deserializer.deserialize_any(V::<SKIP_IMAGE_IF_EXTRACTED>)
    }
}

fn process_claude_conversation(
    messages: Vec<ClaudeMessageSummary>,
    conv_model: Option<&str>,
    conv_fallback_day: Option<String>,
    conv_idx: usize,
    buckets: &mut BTreeMap<(String, &'static str, String), RowAcc>,
) {
    let mut uuid_to_idx: HashMap<&str, usize> = HashMap::with_capacity(messages.len());
    for (idx, msg) in messages.iter().enumerate() {
        if let Some(id) = msg.uuid.as_deref() {
            uuid_to_idx.insert(id, idx);
        }
    }

    // Use parent pointers when at least one message references another message's
    // UUID in this conversation; otherwise treat `chat_messages` as a linear chain.
    let use_tree = messages.iter().enumerate().any(|(idx, msg)| {
        msg.parent_uuid
            .as_deref()
            .and_then(|parent| uuid_to_idx.get(parent).copied())
            .is_some_and(|parent_idx| parent_idx != idx)
    });

    let parents: Vec<Option<usize>> = if use_tree {
        messages
            .iter()
            .enumerate()
            .map(|(idx, msg)| {
                msg.parent_uuid
                    .as_deref()
                    .and_then(|parent| uuid_to_idx.get(parent).copied())
                    .filter(|&parent_idx| parent_idx != idx)
            })
            .collect()
    } else {
        (0..messages.len()).map(|idx| idx.checked_sub(1)).collect()
    };

    let mut memo: Vec<Option<u64>> = vec![None; messages.len()];
    for (idx, msg) in messages.iter().enumerate() {
        if !msg.is_assistant || (msg.text_tokens == 0 && msg.image_count == 0) {
            continue;
        }
        let Some(day) = msg.day.as_deref().or(conv_fallback_day.as_deref()) else {
            continue;
        };
        let input = parents[idx]
            .map(|parent_idx| claude_chain_total(idx, parent_idx, &messages, &parents, &mut memo))
            .unwrap_or(0);
        let model = normalize_model(msg.model.as_deref().or(conv_model));
        let key = (day.to_string(), "claude", model);
        buckets
            .entry(key)
            .or_default()
            .record(input, msg.text_tokens, conv_idx);
    }
}

fn claude_chain_total(
    self_idx: usize,
    start: usize,
    messages: &[ClaudeMessageSummary],
    parents: &[Option<usize>],
    memo: &mut [Option<u64>],
) -> u64 {
    if start == self_idx {
        return 0;
    }
    if let Some(cached) = memo[start] {
        return cached;
    }

    let mut path: Vec<usize> = Vec::new();
    let mut visiting: HashSet<usize> = HashSet::new();
    visiting.insert(self_idx);
    let mut cursor = Some(start);
    let mut acc: u64 = 0;
    let mut hit_cycle = false;

    while let Some(idx) = cursor {
        if let Some(cached) = memo[idx] {
            acc = cached;
            break;
        }
        if !visiting.insert(idx) {
            hit_cycle = true;
            break;
        }
        path.push(idx);
        cursor = parents[idx];
    }

    for &idx in path.iter().rev() {
        acc = acc.saturating_add(messages[idx].ancestor_contribution());
        if !hit_cycle {
            memo[idx] = Some(acc);
        }
    }

    acc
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

fn format_human_summary(
    rows: &[ChatLedgerRow],
    skipped: &SkippedRows,
    clamped_count: usize,
) -> String {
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
    let skipped_note = skipped.format_note();
    let clamped_note = format_clamped_note(clamped_count);
    if skipped_note.is_some() || clamped_note.is_some() {
        out.push('\n');
        if let Some(note) = skipped_note {
            out.push_str(&note);
            out.push('\n');
        }
        if let Some(note) = clamped_note {
            out.push_str(&note);
            out.push('\n');
        }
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

        let mut batch_rows = chunk.to_vec();
        clamp_rows(&mut batch_rows);
        let batch_payload = ChatUsagePayload {
            v: payload.v,
            source: payload.source.clone(),
            client: payload.client.clone(),
            rows: batch_rows,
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
                    .and_then(|value| format_safe_retry_after(value, token))
                    .unwrap_or_default();
                let detail = extract_safe_error_detail(&response.body, token);
                return Err(cli_error(format!(
                    "Rate limited by {endpoint} on batch {}/{} (HTTP 429){retry}{detail}",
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

fn format_safe_retry_after(raw: &str, token: &str) -> Option<String> {
    let trimmed = sanitize_error_text(raw, token)?;
    if trimmed.bytes().all(|b| b.is_ascii_digit()) {
        Some(format!(" (Retry-After: {trimmed}s)"))
    } else {
        Some(format!(" (Retry-After: {trimmed})"))
    }
}

fn extract_safe_error_detail(body: &str, token: &str) -> String {
    let extracted = match serde_json::from_str::<Value>(body) {
        Ok(Value::Object(map)) => extract_json_error_message(&map).or_else(|| {
            if map.is_empty() {
                None
            } else {
                serde_json::to_string(&map).ok()
            }
        }),
        Ok(Value::String(s)) => Some(s),
        Ok(other) => serde_json::to_string(&other).ok(),
        Err(_) => Some(body.to_string()),
    };

    let Some(raw) = extracted else {
        return String::new();
    };
    let Some(sanitized) = sanitize_error_text(&raw, token) else {
        return String::new();
    };
    format!(" ({sanitized})")
}

fn extract_json_error_message(map: &serde_json::Map<String, Value>) -> Option<String> {
    for key in ["error", "message", "detail"] {
        if let Some(s) = map.get(key).and_then(Value::as_str)
            && !s.trim().is_empty()
        {
            return Some(s.to_string());
        }
    }
    if let Some(err_obj) = map.get("error").and_then(Value::as_object) {
        for key in ["message", "detail", "error"] {
            if let Some(s) = err_obj.get(key).and_then(Value::as_str)
                && !s.trim().is_empty()
            {
                return Some(s.to_string());
            }
        }
    }
    if let Some(errors) = map.get("errors").and_then(Value::as_array) {
        let mut parts: Vec<String> = Vec::new();
        for item in errors {
            match item {
                Value::String(s) if !s.trim().is_empty() => parts.push(s.trim().to_string()),
                Value::Object(obj) => {
                    if let Some(s) = obj
                        .get("message")
                        .and_then(Value::as_str)
                        .or_else(|| obj.get("error").and_then(Value::as_str))
                        .or_else(|| obj.get("detail").and_then(Value::as_str))
                        .filter(|s| !s.trim().is_empty())
                    {
                        parts.push(s.trim().to_string());
                    } else if let Ok(serialized) = serde_json::to_string(obj) {
                        parts.push(serialized);
                    }
                }
                other => {
                    if let Ok(serialized) = serde_json::to_string(other) {
                        parts.push(serialized);
                    }
                }
            }
        }
        if !parts.is_empty() {
            return Some(parts.join("; "));
        }
    }
    None
}

fn sanitize_error_text(raw: &str, token: &str) -> Option<String> {
    if !token.is_empty() && raw.contains(token) {
        return None;
    }
    let mut cleaned = String::with_capacity(raw.len().min(160));
    let mut prev_space = true;
    for ch in raw.chars() {
        if ch.is_control() || ch.is_whitespace() {
            if !prev_space {
                cleaned.push(' ');
                prev_space = true;
            }
        } else {
            cleaned.push(ch);
            prev_space = false;
        }
        if cleaned.chars().count() >= 160 {
            break;
        }
    }
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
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

    fn parse_export_value(value: &Value) -> Result<Vec<ChatLedgerRow>> {
        let text = serde_json::to_string(value)?;
        parse_export_json(&text)
    }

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

        let summary = format_human_summary(&rows, &SkippedRows::default(), 0);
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

        // Malformed ChatGPT parent cycle must not infinite-loop or self-count.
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
                                "content_type": "text",
                                "parts": ["hi 你好世界"]
                            }
                        }
                    }
                }
            }
        ]);
        let rows = parse_export_value(&cyclic).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].input, 3); // ONLY n1 ("hello world"), never n2's own output!
        assert_eq!(rows[0].output, 5); // "hi " (ceil(3/4)=1) + "你好世界" (4)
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

        let summary = format_human_summary(&all_rows, &skipped, 0);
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

    #[test]
    fn claude_image_dedup_keeps_same_name_pastes_and_dedupes_across_sources() {
        let export = json!([
            {
                "uuid": "c-pastes",
                "created_at": "2026-12-08T10:00:00Z",
                "chat_messages": [
                    {
                        // 2 distinct clipboard pastes both named "image.png" (no UUID) -> 2,000 tokens
                        "uuid": "h1",
                        "sender": "human",
                        "created_at": "2026-12-08T10:00:00Z",
                        "text": "hi 你好",
                        "files": [
                            { "file_name": "image.png" },
                            { "file_name": "image.png" }
                        ]
                    },
                    {
                        "uuid": "a1",
                        "sender": "assistant",
                        "created_at": "2026-12-08T10:00:05Z",
                        "text": "hello world"
                    }
                ]
            },
            {
                "uuid": "c-cross-uuid",
                "created_at": "2026-12-08T11:00:00Z",
                "chat_messages": [
                    {
                        // Same image in content[], attachments[], and files[] by file_uuid -> 1,000 tokens
                        "uuid": "h2",
                        "sender": "human",
                        "created_at": "2026-12-08T11:00:00Z",
                        "content": [
                            { "type": "text", "text": "hello world" },
                            { "type": "image", "source": { "type": "file", "file_id": "img-uuid-1" } }
                        ],
                        "attachments": [
                            { "file_uuid": "img-uuid-1", "file_name": "photo.png", "file_type": "image/png" }
                        ],
                        "files": [
                            { "file_uuid": "img-uuid-1", "file_name": "photo.png" }
                        ]
                    },
                    {
                        "uuid": "a2",
                        "sender": "assistant",
                        "created_at": "2026-12-08T11:00:05Z",
                        "text": "a  \n\t b"
                    }
                ]
            },
            {
                "uuid": "c-cross-hash-and-unid",
                "created_at": "2026-12-08T12:00:00Z",
                "chat_messages": [
                    {
                        // Duplicate base64 image in content[] (collapsed by content hash) + files[] entry -> 1,000 tokens
                        "uuid": "h3",
                        "sender": "human",
                        "created_at": "2026-12-08T12:00:00Z",
                        "content": [
                            { "type": "image", "source": { "type": "base64", "data": "iVBORw0KGgoAAAANS" } },
                            { "type": "image", "source": { "type": "base64", "data": "iVBORw0KGgoAAAANS" } }
                        ],
                        "files": [
                            { "file_uuid": "img-uuid-2", "file_name": "diagram.png" }
                        ]
                    },
                    {
                        "uuid": "a3",
                        "sender": "assistant",
                        "created_at": "2026-12-08T12:00:05Z",
                        "text": "你好世界"
                    }
                ]
            },
            {
                "uuid": "c-distinct-uuids",
                "created_at": "2026-12-08T13:00:00Z",
                "chat_messages": [
                    {
                        // Two distinct file_uuids across attachments[] and files[] -> 2,000 tokens
                        "uuid": "h4",
                        "sender": "human",
                        "created_at": "2026-12-08T13:00:00Z",
                        "attachments": [
                            { "file_uuid": "img-uuid-a", "file_name": "image.png", "file_type": "image/png" }
                        ],
                        "files": [
                            { "file_uuid": "img-uuid-b", "file_name": "image.png" }
                        ]
                    },
                    {
                        "uuid": "a4",
                        "sender": "assistant",
                        "created_at": "2026-12-08T13:00:05Z",
                        "text": "a  \n\t b"
                    }
                ]
            }
        ]);

        let rows = parse_export_value(&export).unwrap();
        assert_eq!(rows.len(), 1);
        // c-pastes: 3 + 2000 = 2003
        // c-cross-uuid: 3 + 1000 = 1003
        // c-cross-hash-and-unid: 0 + 1000 = 1000
        // c-distinct-uuids: 0 + 2000 = 2000
        // Total input = 6006, output = 3 + 1 + 4 + 1 = 9, messages = 4, conversations = 4
        assert_eq!(rows[0].input, 6_006);
        assert_eq!(rows[0].output, 9);
        assert_eq!(rows[0].messages, 4);
        assert_eq!(rows[0].conversations, 4);
    }

    #[test]
    fn chatgpt_image_dedup_handles_pointers_empty_ids_and_unmatched_attachments() {
        let ts = 1_796_688_000.0_f64;
        let export = json!([
            {
                "create_time": ts,
                "default_model_slug": "gpt-5",
                "mapping": {
                    // 1) Duplicate asset_pointer in parts[] + matching attachment -> 1 image (1,000)
                    "u1": {
                        "parent": null,
                        "message": {
                            "author": { "role": "user" },
                            "create_time": ts,
                            "content": {
                                "content_type": "multimodal_text",
                                "parts": [
                                    { "content_type": "image_asset_pointer", "asset_pointer": "file-service://file-DUP1" },
                                    { "content_type": "image_asset_pointer", "asset_pointer": "file-service://file-DUP1" }
                                ]
                            },
                            "metadata": {
                                "attachments": [
                                    { "id": "file-DUP1", "name": "a.png", "mimeType": "image/png" }
                                ]
                            }
                        }
                    },
                    "a1": {
                        "parent": "u1",
                        "message": {
                            "author": { "role": "assistant" },
                            "create_time": ts,
                            "content": { "content_type": "text", "parts": ["a  \n\t b"] }
                        }
                    },
                    // 2) input_image part (no asset_pointer) + attachment with id -> 1 image (NOT 2,000)
                    "u2": {
                        "parent": null,
                        "message": {
                            "author": { "role": "user" },
                            "create_time": ts,
                            "content": {
                                "content_type": "multimodal_text",
                                "parts": [
                                    { "type": "input_image", "image_url": "https://cdn.example/1.png" }
                                ]
                            },
                            "metadata": {
                                "attachments": [
                                    { "id": "file-INP1", "name": "pic.png", "mimeType": "image/png" }
                                ]
                            }
                        }
                    },
                    "a2": {
                        "parent": "u2",
                        "message": {
                            "author": { "role": "assistant" },
                            "create_time": ts,
                            "content": { "content_type": "text", "parts": ["a  \n\t b"] }
                        }
                    },
                    // 3) sediment:// pointer whose ID doesn't contain attachment.id -> 1 image (max fallback)
                    "u3": {
                        "parent": null,
                        "message": {
                            "author": { "role": "user" },
                            "create_time": ts,
                            "content": {
                                "content_type": "multimodal_text",
                                "parts": [
                                    { "content_type": "image_asset_pointer", "asset_pointer": "sediment://opaque_999" }
                                ]
                            },
                            "metadata": {
                                "attachments": [
                                    { "id": "file-XYZ", "name": "pic.png", "mimeType": "image/png" }
                                ]
                            }
                        }
                    },
                    "a3": {
                        "parent": "u3",
                        "message": {
                            "author": { "role": "assistant" },
                            "create_time": ts,
                            "content": { "content_type": "text", "parts": ["a  \n\t b"] }
                        }
                    },
                    // 4) Two distinct parts[] images + attachment with empty id "" -> 2 images (never dropped)
                    "u4": {
                        "parent": null,
                        "message": {
                            "author": { "role": "user" },
                            "create_time": ts,
                            "content": {
                                "content_type": "multimodal_text",
                                "parts": [
                                    { "content_type": "image_asset_pointer", "asset_pointer": "file-service://file-A" },
                                    { "content_type": "image_asset_pointer", "asset_pointer": "file-service://file-B" }
                                ]
                            },
                            "metadata": {
                                "attachments": [
                                    { "id": "", "name": "image.png", "mimeType": "image/png" }
                                ]
                            }
                        }
                    },
                    "a4": {
                        "parent": "u4",
                        "message": {
                            "author": { "role": "assistant" },
                            "create_time": ts,
                            "content": { "content_type": "text", "parts": ["a  \n\t b"] }
                        }
                    },
                    // 5) 1 matching part + 2 attachments (1 matching, 1 extra) -> 2 images (2,000)
                    "u5": {
                        "parent": null,
                        "message": {
                            "author": { "role": "user" },
                            "create_time": ts,
                            "content": {
                                "content_type": "multimodal_text",
                                "parts": [
                                    { "content_type": "image_asset_pointer", "asset_pointer": "file-service://file-M1" }
                                ]
                            },
                            "metadata": {
                                "attachments": [
                                    { "id": "file-M1", "name": "image.png", "mimeType": "image/png" },
                                    { "id": "file-M2", "name": "image.png", "mimeType": "image/png" }
                                ]
                            }
                        }
                    },
                    "a5": {
                        "parent": "u5",
                        "message": {
                            "author": { "role": "assistant" },
                            "create_time": ts,
                            "content": { "content_type": "text", "parts": ["a  \n\t b"] }
                        }
                    }
                }
            }
        ]);

        let rows = parse_export_value(&export).unwrap();
        assert_eq!(rows.len(), 1);
        // u1(1000) + u2(1000) + u3(1000) + u4(2000) + u5(2000) = 7000
        assert_eq!(rows[0].input, 7_000);
        assert_eq!(rows[0].output, 5);
        assert_eq!(rows[0].messages, 5);
    }

    #[test]
    fn parent_cycles_never_self_count_or_poison_memo_and_stay_deterministic() {
        let ts = 1_796_688_000.0_f64;
        // Asymmetric 3-cycle in ChatGPT: a1 (output 4) -> u1 (3) -> a2 (output 1) -> a1
        // Neither a1 nor a2 may count itself in its own input, and cycle-broken partial
        // sums must never be cached in memo (tested with both key orderings).
        let chatgpt_order_1 = r#"[{
            "create_time": 1796688000.0,
            "default_model_slug": "gpt-5",
            "mapping": {
                "a1": { "parent": "u1", "message": { "author": { "role": "assistant" }, "create_time": 1796688001.0, "content": { "content_type": "text", "parts": ["你好世界"] } } },
                "u1": { "parent": "a2", "message": { "author": { "role": "user" }, "create_time": 1796688000.0, "content": { "content_type": "text", "parts": ["hello world"] } } },
                "a2": { "parent": "a1", "message": { "author": { "role": "assistant" }, "create_time": 1796688002.0, "content": { "content_type": "text", "parts": ["a  \n\t b"] } } }
            }
        }]"#;
        let chatgpt_order_2 = r#"[{
            "create_time": 1796688000.0,
            "default_model_slug": "gpt-5",
            "mapping": {
                "a2": { "parent": "a1", "message": { "author": { "role": "assistant" }, "create_time": 1796688002.0, "content": { "content_type": "text", "parts": ["a  \n\t b"] } } },
                "u1": { "parent": "a2", "message": { "author": { "role": "user" }, "create_time": 1796688000.0, "content": { "content_type": "text", "parts": ["hello world"] } } },
                "a1": { "parent": "u1", "message": { "author": { "role": "assistant" }, "create_time": 1796688001.0, "content": { "content_type": "text", "parts": ["你好世界"] } } }
            }
        }]"#;

        let rows1 = parse_export_json(chatgpt_order_1).unwrap();
        let rows2 = parse_export_json(chatgpt_order_2).unwrap();
        // a1 input = u1(3) + a2(1) = 4; a2 input = a1(4) + u1(3) = 7 -> total input = 11, output = 5
        assert_eq!(rows1, rows2);
        assert_eq!(rows1.len(), 1);
        assert_eq!(rows1[0].input, 11);
        assert_eq!(rows1[0].output, 5);
        assert_eq!(rows1[0].messages, 2);

        // Claude 2-cycle & asymmetric 3-cycle: never self-count, never cache cycle-broken sums.
        let claude_cyclic = json!([
            {
                "uuid": "c-cyc-2",
                "created_at": "2026-12-08T10:00:00Z",
                "chat_messages": [
                    { "uuid": "h1", "parent_message_uuid": "a1", "sender": "human", "created_at": "2026-12-08T10:00:00Z", "text": "hello world" },
                    { "uuid": "a1", "parent_message_uuid": "h1", "sender": "assistant", "created_at": "2026-12-08T10:00:01Z", "text": "你好世界" }
                ]
            },
            {
                "uuid": "c-cyc-3",
                "created_at": "2026-12-08T11:00:00Z",
                "chat_messages": [
                    { "uuid": "a1", "parent_message_uuid": "h1", "sender": "assistant", "created_at": "2026-12-08T11:00:01Z", "text": "你好世界" },
                    { "uuid": "h1", "parent_message_uuid": "a2", "sender": "human", "created_at": "2026-12-08T11:00:00Z", "text": "hello world" },
                    { "uuid": "a2", "parent_message_uuid": "a1", "sender": "assistant", "created_at": "2026-12-08T11:00:02Z", "text": "a  \n\t b" }
                ]
            }
        ]);
        let claude_rows = parse_export_value(&claude_cyclic).unwrap();
        assert_eq!(claude_rows.len(), 1);
        // c-cyc-2: a1 input = 3 (NOT 7), output = 4
        // c-cyc-3: a1 input = 3 + 1 = 4, a2 input = 4 + 3 = 7 -> input = 11, output = 5
        // Combined: input = 14, output = 9, messages = 3, conversations = 2
        assert_eq!(claude_rows[0].input, 14);
        assert_eq!(claude_rows[0].output, 9);
        assert_eq!(claude_rows[0].messages, 3);
        assert_eq!(claude_rows[0].conversations, 2);
        let _ = ts;
    }

    #[test]
    fn chatgpt_filters_chrome_developer_hidden_and_merges_thoughts_into_turn() {
        let ts = 1_796_688_000.0_f64;
        let export = json!([
            {
                "create_time": ts,
                "default_model_slug": "gpt-5",
                "mapping": {
                    "root": { "parent": null, "message": null },
                    "dev": {
                        "parent": "root",
                        "message": {
                            "author": { "role": "developer" },
                            "create_time": ts,
                            "content": { "content_type": "text", "parts": ["secret developer instructions ignored"] }
                        }
                    },
                    "custom_profile": {
                        "parent": "dev",
                        "message": {
                            "author": { "role": "user" },
                            "create_time": ts,
                            "content": { "content_type": "user_editable_context", "parts": ["custom instructions ignored"] },
                            "metadata": { "is_user_system_message": true }
                        }
                    },
                    "model_mem": {
                        "parent": "custom_profile",
                        "message": {
                            "author": { "role": "assistant" },
                            "create_time": ts,
                            "content": { "content_type": "model_editable_context", "parts": ["saved memory ignored"] }
                        }
                    },
                    "u1": {
                        "parent": "model_mem",
                        "message": {
                            "author": { "role": "user" },
                            "create_time": ts,
                            "content": { "content_type": "text", "parts": ["hello world"] }
                        }
                    },
                    // Hidden internal bio call & tool output must be skipped completely
                    "bio_call": {
                        "parent": "u1",
                        "message": {
                            "author": { "role": "assistant" },
                            "recipient": "bio",
                            "create_time": ts,
                            "content": { "content_type": "text", "parts": ["remember user likes rust"] }
                        }
                    },
                    "hidden_tool": {
                        "parent": "bio_call",
                        "message": {
                            "author": { "role": "tool", "name": "web" },
                            "create_time": ts,
                            "content": { "content_type": "text", "parts": ["internal hidden payload"] },
                            "metadata": { "is_visually_hidden_from_conversation": true }
                        }
                    },
                    // Single reasoning turn: thoughts -> reasoning_recap (UI chrome) -> final text reply
                    "t1": {
                        "parent": "hidden_tool",
                        "message": {
                            "author": { "role": "assistant" },
                            "create_time": ts,
                            "content": {
                                "content_type": "thoughts",
                                "thoughts": [{ "summary": "hi", "content": "你好世界" }]
                            }
                        }
                    },
                    "recap1": {
                        "parent": "t1",
                        "message": {
                            "author": { "role": "assistant" },
                            "create_time": ts,
                            "content": {
                                "content_type": "reasoning_recap",
                                "content": "Thought for 12 seconds"
                            }
                        }
                    },
                    "a1": {
                        "parent": "recap1",
                        "message": {
                            "author": { "role": "assistant" },
                            "create_time": ts,
                            "content": { "content_type": "text", "parts": ["hi 你好"] }
                        }
                    },
                    // Follow-up turn using assistant code + visible tool execution_output + thoughts + reply
                    "u2": {
                        "parent": "a1",
                        "message": {
                            "author": { "role": "user" },
                            "create_time": ts,
                            "content": { "content_type": "text", "parts": ["a  \n\t b"] }
                        }
                    },
                    "code1": {
                        "parent": "u2",
                        "message": {
                            "author": { "role": "assistant" },
                            "recipient": "python",
                            "create_time": ts,
                            "content": { "content_type": "code", "text": "abcd" }
                        }
                    },
                    "exec1": {
                        "parent": "code1",
                        "message": {
                            "author": { "role": "tool", "name": "python" },
                            "create_time": ts,
                            "content": { "content_type": "execution_output", "text": "hello world" }
                        }
                    },
                    "t2": {
                        "parent": "exec1",
                        "message": {
                            "author": { "role": "assistant" },
                            "create_time": ts,
                            "content": {
                                "content_type": "thoughts",
                                "thoughts": ["abcd"]
                            }
                        }
                    },
                    "recap2": {
                        "parent": "t2",
                        "message": {
                            "author": { "role": "assistant" },
                            "create_time": ts,
                            "content": {
                                "content_type": "reasoning_recap",
                                "content": "Thought for 4 seconds"
                            }
                        }
                    },
                    "a2": {
                        "parent": "recap2",
                        "message": {
                            "author": { "role": "assistant" },
                            "create_time": ts,
                            "content": { "content_type": "text", "parts": ["你好世界"] }
                        }
                    }
                }
            }
        ]);

        let rows = parse_export_value(&export).unwrap();
        assert_eq!(rows.len(), 1);
        // u1 = 3
        // Turn 1 (a1 merges t1, skips recap1/hidden/bio/dev/custom/model_mem):
        //   input = 3, output = t1(1+4=5) + a1(3) = 8, messages = 1
        // u2 = 1
        // Turn 2 (code1):
        //   input = 3 + 5 + 3 + 1 = 12, output = 1, messages = 1
        // exec1 (tool execution_output) = 3 (ancestor context, not an assistant turn)
        // Turn 3 (a2 merges t2, skips recap2):
        //   input = 12 + 1 + 3 = 16, output = t2(1) + a2(4) = 5, messages = 1
        // Totals: input = 3 + 12 + 16 = 31, output = 8 + 1 + 5 = 14, messages = 3
        assert_eq!(rows[0].input, 31);
        assert_eq!(rows[0].output, 14);
        assert_eq!(rows[0].messages, 3);
        assert_eq!(rows[0].conversations, 1);
    }

    #[test]
    fn keeps_image_only_assistant_turns_for_chatgpt_and_claude() {
        let ts = 1_796_688_000.0_f64;
        let chatgpt = json!([
            {
                "create_time": ts,
                "default_model_slug": "gpt-4o",
                "mapping": {
                    "u1": {
                        "parent": null,
                        "message": {
                            "author": { "role": "user" },
                            "create_time": ts,
                            "content": { "content_type": "text", "parts": ["hello world"] }
                        }
                    },
                    "a1": {
                        "parent": "u1",
                        "message": {
                            "author": { "role": "assistant" },
                            "create_time": ts,
                            "content": {
                                "content_type": "multimodal_text",
                                "parts": [
                                    { "content_type": "image_asset_pointer", "asset_pointer": "file-service://file-GEN1" }
                                ]
                            }
                        }
                    },
                    "u2": {
                        "parent": "a1",
                        "message": {
                            "author": { "role": "user" },
                            "create_time": ts,
                            "content": { "content_type": "text", "parts": ["a  \n\t b"] }
                        }
                    },
                    "a2": {
                        "parent": "u2",
                        "message": {
                            "author": { "role": "assistant" },
                            "create_time": ts,
                            "content": { "content_type": "text", "parts": ["你好世界"] }
                        }
                    }
                }
            }
        ]);
        let cg_rows = parse_export_value(&chatgpt).unwrap();
        assert_eq!(cg_rows.len(), 1);
        // a1 (image-only): input = 3, output = 0, messages += 1
        // a2: input = u1(3) + a1_img(1000) + u2(1) = 1004, output = 4, messages += 1
        assert_eq!(cg_rows[0].input, 1_007);
        assert_eq!(cg_rows[0].output, 4);
        assert_eq!(cg_rows[0].messages, 2);
        assert_eq!(cg_rows[0].conversations, 1);

        let claude = json!([
            {
                "uuid": "c-img-only",
                "created_at": "2026-12-08T10:00:00Z",
                "chat_messages": [
                    { "uuid": "h1", "sender": "human", "created_at": "2026-12-08T10:00:00Z", "text": "hello world" },
                    {
                        "uuid": "a1",
                        "sender": "assistant",
                        "created_at": "2026-12-08T10:00:02Z",
                        "text": "",
                        "content": [{ "type": "image", "file_uuid": "out-img-1" }]
                    },
                    { "uuid": "h2", "sender": "human", "created_at": "2026-12-08T10:00:05Z", "text": "a  \n\t b" },
                    { "uuid": "a2", "sender": "assistant", "created_at": "2026-12-08T10:00:07Z", "text": "你好世界" }
                ]
            }
        ]);
        let cl_rows = parse_export_value(&claude).unwrap();
        assert_eq!(cl_rows.len(), 1);
        assert_eq!(cl_rows[0].input, 1_007);
        assert_eq!(cl_rows[0].output, 4);
        assert_eq!(cl_rows[0].messages, 2);
        assert_eq!(cl_rows[0].conversations, 1);
    }

    #[test]
    fn clamps_rows_to_contract_caps_with_summary_note_and_surfaces_422_429_bodies() {
        let today = parse_iso_day("2026-12-08").unwrap();
        let over_cap = vec![ChatLedgerRow {
            day: "2026-12-08".to_string(),
            app: "chatgpt".to_string(),
            model: "gpt-5".to_string(),
            input: MAX_ROW_INPUT + 123,
            output: MAX_ROW_OUTPUT + 45,
            messages: MAX_ROW_MESSAGES + 6,
            conversations: MAX_ROW_CONVERSATIONS + 7,
        }];

        let (payload, skipped, clamped_count) = prepare_windowed_payload(&over_cap, today);
        assert!(skipped.is_empty());
        assert_eq!(clamped_count, 1);
        assert_eq!(payload.rows[0].input, MAX_ROW_INPUT);
        assert_eq!(payload.rows[0].output, MAX_ROW_OUTPUT);
        assert_eq!(payload.rows[0].messages, MAX_ROW_MESSAGES);
        assert_eq!(payload.rows[0].conversations, MAX_ROW_CONVERSATIONS);

        let summary = format_human_summary(&over_cap, &skipped, clamped_count);
        assert!(summary.contains("clamped 1 row to upload contract caps"));

        // Direct push_payload_with also defensively clamps unclamped rows before POSTing.
        let unclamped_payload = build_payload(over_cap);
        let mut sent_body = String::new();
        push_payload_with(
            &unclamped_payload,
            "https://example.test/api/usage/chat",
            "tok-secret-422",
            |_, _, body| {
                sent_body = body.to_string();
                Ok(HttpPostResponse {
                    status: 200,
                    body: r#"{"ok":true,"stored":1}"#.to_string(),
                    retry_after: None,
                })
            },
            |_| {},
        )
        .unwrap();
        let posted: ChatUsagePayload = serde_json::from_str(&sent_body).unwrap();
        assert_eq!(posted.rows[0].input, MAX_ROW_INPUT);
        assert_eq!(posted.rows[0].output, MAX_ROW_OUTPUT);
        assert_eq!(posted.rows[0].messages, MAX_ROW_MESSAGES);
        assert_eq!(posted.rows[0].conversations, MAX_ROW_CONVERSATIONS);

        // 422 with {"error": true, "message": "..."} must surface message (not swallow it).
        let err_bool_error = push_payload_with(
            &payload,
            "https://example.test/api/usage/chat",
            "tok-secret-422",
            |_, _, _| {
                Ok(HttpPostResponse {
                    status: 422,
                    body: r#"{"error":true,"message":"row 0 input exceeds cap"}"#.to_string(),
                    retry_after: None,
                })
            },
            |_| {},
        )
        .unwrap_err()
        .to_string();
        assert!(err_bool_error.contains("HTTP 422"));
        assert!(err_bool_error.contains("row 0 input exceeds cap"));

        // 422 with {"errors": [...]} and plain-text body both surface sanitized details.
        let err_errors_array = push_payload_with(
            &payload,
            "https://example.test/api/usage/chat",
            "tok-secret-422",
            |_, _, _| {
                Ok(HttpPostResponse {
                    status: 422,
                    body: r#"{"errors":["row 0: bad day",{"message":"row 1: bad model"}]}"#
                        .to_string(),
                    retry_after: None,
                })
            },
            |_| {},
        )
        .unwrap_err()
        .to_string();
        assert!(err_errors_array.contains("row 0: bad day; row 1: bad model"));

        let err_plain_text = push_payload_with(
            &payload,
            "https://example.test/api/usage/chat",
            "tok-secret-422",
            |_, _, _| {
                Ok(HttpPostResponse {
                    status: 422,
                    body: "Unprocessable Entity:\n invalid row 2\n".to_string(),
                    retry_after: None,
                })
            },
            |_| {},
        )
        .unwrap_err()
        .to_string();
        assert!(err_plain_text.contains("HTTP 422 (Unprocessable Entity: invalid row 2)"));

        // 429 surfaces Retry-After AND safe response body detail without leaking token.
        let err_429 = push_payload_with(
            &payload,
            "https://example.test/api/usage/chat",
            "tok-secret-429",
            |_, _, _| {
                Ok(HttpPostResponse {
                    status: 429,
                    body: r#"{"error":true,"message":"rate limit exceeded, try again soon"}"#
                        .to_string(),
                    retry_after: Some("45".to_string()),
                })
            },
            |_| {},
        )
        .unwrap_err()
        .to_string();
        assert!(err_429.contains("HTTP 429"));
        assert!(err_429.contains("Retry-After: 45s"));
        assert!(err_429.contains("rate limit exceeded, try again soon"));

        let err_429_redacted = push_payload_with(
            &payload,
            "https://example.test/api/usage/chat",
            "tok-secret-429",
            |_, _, _| {
                Ok(HttpPostResponse {
                    status: 429,
                    body: "too many requests for tok-secret-429".to_string(),
                    retry_after: Some("Wed, 09 Dec 2026 00:00:00 GMT".to_string()),
                })
            },
            |_| {},
        )
        .unwrap_err()
        .to_string();
        assert!(err_429_redacted.contains("Retry-After: Wed, 09 Dec 2026 00:00:00 GMT"));
        assert!(!err_429_redacted.contains("tok-secret-429"));
    }

    #[test]
    fn streams_top_level_conversations_array_via_reader_and_bom() {
        // Custom streaming reader that generates 50 conversations on the fly in tiny 19-byte
        // chunks so the full JSON never needs to exist in a single contiguous buffer.
        struct ChunkedConversationsReader {
            total: usize,
            index: usize,
            buf: Vec<u8>,
            pos: usize,
            reads: usize,
        }

        impl ChunkedConversationsReader {
            fn new(total: usize) -> Self {
                Self {
                    total,
                    index: 0,
                    buf: b"[".to_vec(),
                    pos: 0,
                    reads: 0,
                }
            }

            fn refill(&mut self) {
                self.pos = 0;
                self.buf.clear();
                if self.index < self.total {
                    if self.index > 0 {
                        self.buf.push(b',');
                    }
                    let item = format!(
                        r#"{{"uuid":"c-{i}","created_at":"2026-12-08T10:00:00Z","unused_blob":"ignored","chat_messages":[{{"uuid":"h","sender":"human","created_at":"2026-12-08T10:00:00Z","text":"hello world"}},{{"uuid":"a","sender":"assistant","created_at":"2026-12-08T10:00:01Z","text":"你好世界"}}]}}"#,
                        i = self.index
                    );
                    self.buf.extend_from_slice(item.as_bytes());
                    self.index += 1;
                } else if self.index == self.total {
                    self.buf.push(b']');
                    self.index += 1;
                }
            }
        }

        impl Read for ChunkedConversationsReader {
            fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
                if self.pos >= self.buf.len() {
                    self.refill();
                }
                if self.pos >= self.buf.len() {
                    return Ok(0);
                }
                let n = out.len().min(19).min(self.buf.len() - self.pos);
                out[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
                self.pos += n;
                self.reads += 1;
                Ok(n)
            }
        }

        let mut stream = ChunkedConversationsReader::new(50);
        let rows = parse_export_reader(&mut stream).unwrap();
        assert!(stream.reads > 100);
        assert_eq!(
            rows,
            vec![ChatLedgerRow {
                day: "2026-12-08".to_string(),
                app: "claude".to_string(),
                model: "unknown".to_string(),
                input: 150,
                output: 200,
                messages: 50,
                conversations: 50,
            }]
        );

        // Trailing garbage after top-level array is rejected.
        assert!(parse_export_json("[] trailing").is_err());

        // File loader strips UTF-8 BOM while streaming through BufReader.
        let bom_json = "\u{feff}[{\"uuid\":\"c-bom\",\"created_at\":\"2026-12-08T10:00:00Z\",\"chat_messages\":[{\"uuid\":\"h\",\"sender\":\"human\",\"created_at\":\"2026-12-08T10:00:00Z\",\"text\":\"hello world\"},{\"uuid\":\"a\",\"sender\":\"assistant\",\"created_at\":\"2026-12-08T10:00:01Z\",\"text\":\"a  \\n\\t b\"}]}]";
        let fixture = fs_fixture!({
            "conversations.json": bom_json,
        });
        let bom_rows = load_export_file(&fixture.path("conversations.json")).unwrap();
        assert_eq!(bom_rows.len(), 1);
        assert_eq!(bom_rows[0].input, 3);
        assert_eq!(bom_rows[0].output, 1);
    }
}
