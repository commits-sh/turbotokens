//! `turbotokens chat import` — estimate token usage from ChatGPT, Claude,
//! DeepSeek, and Grok data exports and optionally push ledger rows to
//! commits.sh (`POST /api/usage/chat`).
//!
//! No chat text, titles, or IDs ever leave the machine: output and uploads
//! contain only aggregated `(day, app, model)` ledger rows.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    env, fmt, fs, io,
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
const LEGACY_VERSION: u32 = 1;
const CURRENT_VERSION: u32 = 2;
const CURRENT_RULE: u32 = 2;
const RETENTION_DAYS: i64 = 400;
const MAX_ROW_CACHE_READ: u64 = 20_000_000_000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Estimate {
    rule: u32,
    cache_read: u64,
}
const PAYLOAD_SOURCE: &str = "export";
const CLIENT_NAME: &str = "turbotokens";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ChatLedgerRow {
    #[serde(flatten)]
    estimate: Option<Estimate>,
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
    cache_read: u64,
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

    fn record_thoughts(&mut self, output: u64) {
        self.output = self.output.saturating_add(output);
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
    current: bool,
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

    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.total() == 0
    }

    pub(crate) fn format_note(&self) -> Option<String> {
        let total = self.total();
        if total == 0 {
            return None;
        }
        let age = if self.current {
            RETENTION_DAYS
        } else {
            MAX_ROW_AGE_DAYS + 1
        };
        let plural = |n: usize| if n == 1 { "row" } else { "rows" };

        if self.future_count == 0 && self.invalid_count == 0 {
            let first_day = self.first_older_day.as_deref().unwrap_or("unknown");
            return Some(format!(
                "skipped {} {} older than {age} days (first day {first_day})",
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
                "{} older than {age} days, first day {first_day}",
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
    // Bare --json is consumed by existing local scripts. Only that mode
    // keeps the original wire format and historical estimates.
    let current = args.v2 || args.push || !args.json;
    let all_rows = load_export_file(&args.path, current)?;
    let (payload, skipped, clamped_count) =
        prepare_windowed_payload(current, &all_rows, today_days);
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
                "Pushed {} row{} in {} batch{} to {endpoint}",
                summary.rows_sent,
                if summary.rows_sent == 1 { "" } else { "s" },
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
                    "Pushed {} row{} in {} batch{} to {endpoint}",
                    format_number(summary.rows_sent as u64),
                    if summary.rows_sent == 1 { "" } else { "s" },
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

fn build_payload(current: bool, rows: Vec<ChatLedgerRow>) -> ChatUsagePayload {
    ChatUsagePayload {
        v: if current {
            CURRENT_VERSION
        } else {
            LEGACY_VERSION
        },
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
    if let Some(estimate) = &mut row.estimate
        && estimate.cache_read > MAX_ROW_CACHE_READ
    {
        estimate.cache_read = MAX_ROW_CACHE_READ;
        clamped = true;
    }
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
    current: bool,
    rows: &[ChatLedgerRow],
    today_days: i64,
) -> (ChatUsagePayload, SkippedRows, usize) {
    let (mut kept, skipped) = filter_rows_for_window(current, rows, today_days);
    let clamped_count = clamp_rows(&mut kept);
    (build_payload(current, kept), skipped, clamped_count)
}

#[cfg(test)]
fn build_windowed_payload(
    rows: &[ChatLedgerRow],
    today_days: i64,
) -> (ChatUsagePayload, SkippedRows) {
    let (payload, skipped, _) = prepare_windowed_payload(false, rows, today_days);
    (payload, skipped)
}

fn filter_rows_for_window(
    current: bool,
    rows: &[ChatLedgerRow],
    today_days: i64,
) -> (Vec<ChatLedgerRow>, SkippedRows) {
    let min_day = today_days
        - if current {
            RETENTION_DAYS
        } else {
            MAX_ROW_AGE_DAYS
        };
    let max_day = today_days + MAX_FUTURE_DAYS;

    let mut kept = Vec::with_capacity(rows.len());
    let mut skipped = SkippedRows {
        current,
        ..Default::default()
    };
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

fn load_export_file(path: &Path, current: bool) -> Result<Vec<ChatLedgerRow>> {
    if is_zip_extension(path) {
        return Err(cli_error(zip_unsupported_message(path)));
    }
    if path.is_dir() {
        return Err(cli_error(format!(
            "'{}' is a directory; pass the path to conversations.json or prod-grok-backend.json",
            path.display()
        )));
    }
    let file = fs::File::open(path).context(format!("Failed to read {}", path.display()))?;
    let reader = io::BufReader::with_capacity(64 * 1024, file);
    load_export_reader(path, reader, current)
}

fn load_export_reader<R: io::Read>(
    path: &Path,
    mut reader: R,
    current: bool,
) -> Result<Vec<ChatLedgerRow>> {
    let mut magic = [0u8; 4];
    let n = read_prefix(&mut reader, &mut magic)
        .context(format!("Failed to read {}", path.display()))?;
    if looks_like_zip_bytes(&magic[..n]) {
        return Err(cli_error(zip_unsupported_message(path)));
    }
    parse_export_reader(PrefixReader::new(&magic[..n], reader), current)
}

fn read_prefix<R: io::Read>(reader: &mut R, buf: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    Ok(filled)
}

struct PrefixReader<R> {
    prefix: [u8; 4],
    pos: usize,
    len: usize,
    inner: R,
}

impl<R> PrefixReader<R> {
    fn new(bytes: &[u8], inner: R) -> Self {
        let mut prefix = [0u8; 4];
        let len = bytes.len().min(prefix.len());
        prefix[..len].copy_from_slice(&bytes[..len]);
        Self {
            prefix,
            pos: 0,
            len,
            inner,
        }
    }
}

impl<R: io::Read> io::Read for PrefixReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pos < self.len {
            let avail = self.len - self.pos;
            let n = avail.min(buf.len());
            buf[..n].copy_from_slice(&self.prefix[self.pos..self.pos + n]);
            self.pos += n;
            return Ok(n);
        }
        self.inner.read(buf)
    }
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
        "Reading .zip archives directly is not supported ({}): no zip crate is linked in this build. Extract conversations.json (or prod-grok-backend.json for Grok) from the export archive and pass its path instead.",
        path.display()
    )
}

#[cfg(test)]
pub(crate) fn parse_export_json(text: &str) -> Result<Vec<ChatLedgerRow>> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut deserializer = serde_json::Deserializer::from_str(text);
    parse_export_deserializer(&mut deserializer, false)
}

fn parse_export_reader<R: io::Read>(mut reader: R, current: bool) -> Result<Vec<ChatLedgerRow>> {
    let mut bom = [0u8; 3];
    let n = read_prefix(&mut reader, &mut bom)
        .map_err(|err| cli_error(format!("Invalid export JSON: {err}")))?;
    if &bom[..n] == b"\xef\xbb\xbf" {
        let mut deserializer = serde_json::Deserializer::from_reader(reader);
        parse_export_deserializer(&mut deserializer, current)
    } else {
        let mut deserializer =
            serde_json::Deserializer::from_reader(PrefixReader::new(&bom[..n], reader));
        parse_export_deserializer(&mut deserializer, current)
    }
}

fn parse_export_deserializer<'de, R>(
    deserializer: &mut serde_json::Deserializer<R>,
    current: bool,
) -> Result<Vec<ChatLedgerRow>>
where
    R: serde_json::de::Read<'de>,
{
    let buckets =
        map_export_de_result(deserializer.deserialize_any(ExportStreamVisitor { current }))?;
    map_export_de_result(deserializer.end())?;
    Ok(buckets
        .into_iter()
        .map(|((day, app, model), acc)| ChatLedgerRow {
            estimate: current.then_some(Estimate {
                rule: CURRENT_RULE,
                cache_read: acc.cache_read,
            }),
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
        if msg.contains("Unrecognized export format")
            || msg.contains("Expected a JSON array")
            || msg.contains(estimator::INCOMPLETE)
        {
            cli_error(msg)
        } else {
            cli_error(format!("Invalid export JSON: {msg}"))
        }
    })
}

struct ExportStreamVisitor {
    current: bool,
}

impl ExportStreamVisitor {
    fn grok(
        &self,
        nodes: Vec<GrokNode>,
        day: Option<String>,
        model: Option<&str>,
        index: usize,
        buckets: &mut BTreeMap<(String, &'static str, String), RowAcc>,
    ) -> std::result::Result<(), &'static str> {
        if self.current {
            return estimator::grok(nodes, day, model, index, buckets);
        }
        process_grok_conversation(nodes, day, index, buckets);
        Ok(())
    }
}

impl<'de> Visitor<'de> for ExportStreamVisitor {
    type Value = BTreeMap<(String, &'static str, String), RowAcc>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(
            "a JSON array of conversations (ChatGPT, Claude, or DeepSeek) or a Grok export object",
        )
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
            if self.current {
                estimator::export(conv, conv_idx, &mut buckets).map_err(de::Error::custom)?;
                conv_idx += 1;
                continue;
            }
            match conv.mapping {
                Some(RawMapping::ChatGpt(mapping)) => {
                    process_chatgpt_conversation(
                        mapping,
                        conv.default_model_slug.as_deref(),
                        conv.create_time.or(conv.update_time),
                        conv_idx,
                        &mut buckets,
                    );
                }
                Some(RawMapping::DeepSeek(mapping)) => {
                    process_deepseek_conversation(
                        mapping,
                        conv.default_model_slug.as_deref().or(conv.model.as_deref()),
                        conv.inserted_at.or(conv.updated_at).or(conv.create_time),
                        conv_idx,
                        &mut buckets,
                    );
                }
                None => {
                    if let Some(chat_messages) = conv.chat_messages {
                        process_claude_conversation(
                            chat_messages,
                            conv.model.as_deref(),
                            conv.created_at.or(conv.updated_at),
                            conv_idx,
                            &mut buckets,
                        );
                    } else if let Some(responses) = conv.grok_responses {
                        process_grok_conversation(
                            responses,
                            conv.grok_meta_day.or(conv.create_time).or(conv.created_at),
                            conv_idx,
                            &mut buckets,
                        );
                    } else {
                        return Err(de::Error::custom(
                            "Unrecognized export format: expected ChatGPT or DeepSeek conversations (with 'mapping'), Claude conversations (with 'chat_messages'), or Grok conversations (with 'responses')",
                        ));
                    }
                }
            }
            conv_idx += 1;
        }

        Ok(buckets)
    }

    fn visit_map<A>(self, mut map: A) -> std::result::Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        // Grok's official download (`prod-grok-backend.json`) is a top-level
        // object: `{conversations, projects, tasks, media_posts}`.
        let mut buckets: BTreeMap<(String, &'static str, String), RowAcc> = BTreeMap::new();
        let mut conv_idx: usize = 0;
        let mut saw_conversations = false;
        let mut single_responses: Option<Vec<GrokNode>> = None;
        let mut single_fallback_day: Option<String> = None;
        let mut single_model = None;

        while let Some(key) = map.next_key::<String>()? {
            match key.as_str() {
                "conversations" => {
                    saw_conversations = true;
                    let conversations = map.next_value::<LossyGrokConversationList>()?.0;
                    for conversation in conversations {
                        self.grok(
                            conversation.nodes,
                            conversation.fallback_day,
                            conversation.model.as_deref(),
                            conv_idx,
                            &mut buckets,
                        )
                        .map_err(de::Error::custom)?;
                        conv_idx += 1;
                    }
                }
                "responses" => {
                    single_responses = Some(map.next_value::<LossyGrokResponses>()?.0);
                }
                "model" => single_model = map.next_value::<LossyOptString>()?.0,
                "create_time" | "created_at" | "createTime" if single_fallback_day.is_none() => {
                    single_fallback_day = map.next_value::<LossyGrokDay>()?.0;
                }
                "create_time" | "created_at" | "createTime" => {
                    let _ = map.next_value::<IgnoredAny>()?;
                }
                _ => {
                    let _ = map.next_value::<IgnoredAny>()?;
                }
            }
        }

        if let Some(responses) = single_responses {
            if saw_conversations {
                return Err(de::Error::custom(
                    "Unrecognized export format: Grok export has both 'conversations' and top-level 'responses'",
                ));
            }
            self.grok(
                responses,
                single_fallback_day,
                single_model.as_deref(),
                conv_idx,
                &mut buckets,
            )
            .map_err(de::Error::custom)?;
            return Ok(buckets);
        }
        if !saw_conversations {
            return Err(de::Error::custom(
                "Unrecognized export format: expected a JSON array of conversations (ChatGPT, Claude, or DeepSeek) or a Grok export object (with 'conversations')",
            ));
        }
        Ok(buckets)
    }
}

// ---------------------------------------------------------------------------
// Image identity & deduplication
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Clone)]
struct ImageSourceFields {
    // Alternate spellings used only by the account readers.
    aliases: BTreeMap<&'static str, String>,
    file_uuid: Option<String>,
    file_id: Option<String>,
    asset_pointer: Option<String>,
    uuid: Option<String>,
    id: Option<String>,
    content_hash: Option<String>,
    sha256: Option<String>,
    hash: Option<String>,
    data_hash: Option<String>,
    url: Option<String>,
    image_url: Option<String>,
}

impl ImageSourceFields {
    fn read_alias_or_skip<'de, A: MapAccess<'de>>(
        &mut self,
        key: &str,
        map: &mut A,
    ) -> std::result::Result<(), A::Error> {
        const ALIASES: &[&str] = &[
            "asset_pointer",
            "fileId",
            "fileUuid",
            "file_metadata_id",
            "fileMetadataId",
            "document_id",
            "documentId",
            "file_hash",
            "checksum",
        ];
        if let Some(&alias) = ALIASES.iter().find(|&&k| k == key) {
            if let Some(value) = map.next_value::<LossyOptString>()?.0 {
                let normalized = if matches!(alias, "file_hash" | "checksum") {
                    normalize_non_empty(&value)
                } else {
                    normalize_image_identity(&value)
                };
                if let Some(value) = normalized {
                    self.aliases.insert(alias, value);
                }
            }
        } else {
            let _ = map.next_value::<IgnoredAny>()?;
        }
        Ok(())
    }

    fn account_id(&self) -> Option<&String> {
        self.asset_pointer
            .as_ref()
            .or_else(|| self.aliases.get("asset_pointer"))
            .or(self.file_id.as_ref())
            .or_else(|| self.aliases.get("fileId"))
            .or(self.file_uuid.as_ref())
            .or_else(|| self.aliases.get("fileUuid"))
            .or_else(|| self.aliases.get("file_metadata_id"))
            .or_else(|| self.aliases.get("fileMetadataId"))
            .or(self.uuid.as_ref())
            .or(self.id.as_ref())
            .or_else(|| self.aliases.get("document_id"))
            .or_else(|| self.aliases.get("documentId"))
    }

    fn account_hash(&self) -> Option<&String> {
        self.content_hash
            .as_ref()
            .or(self.sha256.as_ref())
            .or_else(|| self.aliases.get("file_hash"))
            .or(self.hash.as_ref())
            .or_else(|| self.aliases.get("checksum"))
    }

    fn set_file_uuid(&mut self, value: &str) {
        if self.file_uuid.is_none() {
            self.file_uuid = normalize_image_identity(value);
        }
    }

    fn set_file_id(&mut self, value: &str) {
        if self.file_id.is_none() {
            self.file_id = normalize_image_identity(value);
        }
    }

    fn set_asset_pointer(&mut self, value: &str) {
        if self.asset_pointer.is_none() {
            self.asset_pointer = normalize_image_identity(value);
        }
    }

    fn set_uuid(&mut self, value: &str) {
        if self.uuid.is_none() {
            self.uuid = normalize_image_identity(value);
        }
    }

    fn set_id(&mut self, value: &str) {
        if self.id.is_none() {
            self.id = normalize_image_identity(value);
        }
    }

    fn set_content_hash(&mut self, value: &str) {
        if self.content_hash.is_none() {
            self.content_hash = normalize_non_empty(value);
        }
    }

    fn set_sha256(&mut self, value: &str) {
        if self.sha256.is_none() {
            self.sha256 = normalize_non_empty(value);
        }
    }

    fn set_hash(&mut self, value: &str) {
        if self.hash.is_none() {
            self.hash = normalize_non_empty(value);
        }
    }

    fn set_data_hash(&mut self, value: &str) {
        if self.data_hash.is_none() {
            self.data_hash = normalize_non_empty(value);
        }
    }

    fn set_url_or_data(&mut self, value: &str) {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            return;
        }
        if strip_ascii_prefix_ignore_case(trimmed, "data:").is_some() {
            let payload = trimmed
                .split_once(',')
                .map_or(trimmed, |(_, rest)| rest.trim());
            if !payload.is_empty() && self.data_hash.is_none() {
                self.data_hash = Some(hash_image_bytes(payload));
            }
        } else if self.url.is_none() {
            self.url = Some(trimmed.to_string());
        }
    }

    fn set_image_url_or_data(&mut self, value: &str) {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            return;
        }
        if strip_ascii_prefix_ignore_case(trimmed, "data:").is_some() {
            let payload = trimmed
                .split_once(',')
                .map_or(trimmed, |(_, rest)| rest.trim());
            if !payload.is_empty() && self.data_hash.is_none() {
                self.data_hash = Some(hash_image_bytes(payload));
            }
        } else if self.image_url.is_none() {
            self.image_url = Some(trimmed.to_string());
        }
    }
}

#[derive(Debug, Default, Clone)]
struct ImageRef {
    source: ImageSourceFields,
    outer: ImageSourceFields,
}

impl ImageRef {
    // Source IDs outrank all outer IDs. Keep IDs, hashes and URLs in
    // separate namespaces even when the underlying strings happen to match.
    fn account_identity(&self) -> Option<String> {
        self.source
            .account_id()
            .or_else(|| self.outer.account_id())
            .map(|id| format!("id:{id}"))
            .or_else(|| {
                self.source
                    .account_hash()
                    .or_else(|| self.outer.account_hash())
                    .map(|hash| format!("hash:{hash}"))
            })
            .or_else(|| {
                self.source
                    .url
                    .as_ref()
                    .or(self.outer.image_url.as_ref())
                    .map(|url| format!("url:{url}"))
            })
            .or_else(|| {
                self.source
                    .data_hash
                    .as_ref()
                    .or(self.outer.data_hash.as_ref())
                    .map(|data| format!("data:{data}"))
            })
    }

    fn set_source(&mut self, src: ImageSourceFields) {
        self.source = src;
    }

    /// Returns the normalised canonical identity for this image, independent of JSON key order.
    ///
    /// Nested `source.file_uuid` / `source.file_id` always takes precedence over outer fields
    /// and block-level `id` / `uuid`. `file-service://` and `sediment://` prefixes are stripped.
    fn canonical_identity(&self) -> Option<String> {
        self.source
            .file_uuid
            .as_deref()
            .or(self.source.file_id.as_deref())
            .or(self.outer.file_uuid.as_deref())
            .or(self.outer.file_id.as_deref())
            .or(self.source.asset_pointer.as_deref())
            .or(self.outer.asset_pointer.as_deref())
            .or(self.source.uuid.as_deref())
            .or(self.source.id.as_deref())
            .or(self.outer.uuid.as_deref())
            .or(self.outer.id.as_deref())
            .or(self.source.content_hash.as_deref())
            .or(self.source.sha256.as_deref())
            .or(self.source.hash.as_deref())
            .or(self.outer.content_hash.as_deref())
            .or(self.outer.sha256.as_deref())
            .or(self.outer.hash.as_deref())
            .or(self.source.data_hash.as_deref())
            .or(self.outer.data_hash.as_deref())
            .or(self.source.url.as_deref())
            .or(self.source.image_url.as_deref())
            .or(self.outer.url.as_deref())
            .or(self.outer.image_url.as_deref())
            .map(str::to_string)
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

fn strip_ascii_prefix_ignore_case<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let head = s.get(..prefix.len())?;
    if head.eq_ignore_ascii_case(prefix) {
        s.get(prefix.len()..)
    } else {
        None
    }
}

fn normalize_image_identity(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let stripped = if let Some(rest) = strip_ascii_prefix_ignore_case(trimmed, "file-service://") {
        rest.trim_matches('/')
    } else if let Some(rest) = strip_ascii_prefix_ignore_case(trimmed, "sediment://") {
        rest.trim_matches('/')
    } else {
        trimmed
    };
    if stripped.is_empty() {
        None
    } else {
        Some(stripped.to_string())
    }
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

fn attachment_tokens(text: u64, images: u64) -> u64 {
    text.saturating_add(images.saturating_mul(IMAGE_INPUT_TOKENS))
}

/// Count images within one message per CHAT-USAGE.md:
/// - Collect every image's normalised identity from every source; count distinct identities.
/// - Images with no identity count individually from ONE source only
///   (content parts if any, else attachments, else files).
/// - Never dedupe by file name.
fn count_message_images(sources: &[&[ImageRef]]) -> u64 {
    count_image_refs(
        sources.iter().map(|source| source.iter()),
        ImageRef::canonical_identity,
    )
}

fn count_image_refs<'a>(
    sources: impl IntoIterator<Item = impl Iterator<Item = &'a ImageRef>>,
    identity: fn(&ImageRef) -> Option<String>,
) -> u64 {
    let mut distinct_ids: HashSet<String> = HashSet::new();
    let mut unidentified_from_one_source: Option<u64> = None;

    for source in sources {
        let mut unidentified: u64 = 0;
        for img in source {
            if let Some(id) = identity(img) {
                distinct_ids.insert(id);
            } else {
                unidentified = unidentified.saturating_add(1);
            }
        }
        if unidentified_from_one_source.is_none() && unidentified > 0 {
            unidentified_from_one_source = Some(unidentified);
        }
    }

    (distinct_ids.len() as u64).saturating_add(unidentified_from_one_source.unwrap_or(0))
}

fn is_mime_image(mime: &str) -> bool {
    strip_ascii_prefix_ignore_case(mime.trim(), "image/").is_some()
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

enum RawMapping {
    ChatGpt(BTreeMap<String, ChatGptNode>),
    DeepSeek(BTreeMap<String, DeepSeekNode>),
}

struct RawConversation {
    mapping: Option<RawMapping>,
    default_model_slug: Option<String>,
    create_time: Option<String>,
    update_time: Option<String>,
    chat_messages: Option<Vec<ClaudeMessageSummary>>,
    created_at: Option<String>,
    updated_at: Option<String>,
    inserted_at: Option<String>,
    model: Option<String>,
    grok_responses: Option<Vec<GrokNode>>,
    grok_meta_day: Option<String>,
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
                    inserted_at: None,
                    model: None,
                    grok_responses: None,
                    grok_meta_day: None,
                };

                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "mapping" => {
                            conv.mapping = map.next_value::<LossyUnifiedMapping>()?.0;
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
                        "inserted_at" => {
                            conv.inserted_at = map.next_value::<LossyUtcDay>()?.0;
                        }
                        "model" => {
                            conv.model = map.next_value::<LossyOptString>()?.0;
                        }
                        "responses" => {
                            conv.grok_responses = Some(map.next_value::<LossyGrokResponses>()?.0);
                        }
                        "conversation" => {
                            conv.grok_meta_day = map.next_value::<LossyGrokConversationMeta>()?.0;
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

// ---------------------------------------------------------------------------
// Shared helpers for DeepSeek / Grok shapes
// ---------------------------------------------------------------------------

/// String identifier that also accepts JSON numbers (defensive: some exports
/// write numeric node/response ids).
struct LossyIdString(Option<String>);

impl<'de> Deserialize<'de> for LossyIdString {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = LossyIdString;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("string or numeric id")
            }
            fn visit_str<E: de::Error>(self, v: &str) -> std::result::Result<Self::Value, E> {
                let trimmed = v.trim();
                Ok(LossyIdString(
                    (!trimmed.is_empty()).then(|| trimmed.to_string()),
                ))
            }
            fn visit_string<E: de::Error>(self, v: String) -> std::result::Result<Self::Value, E> {
                let trimmed = v.trim();
                Ok(LossyIdString(
                    (!trimmed.is_empty()).then(|| trimmed.to_string()),
                ))
            }
            fn visit_i64<E: de::Error>(self, v: i64) -> std::result::Result<Self::Value, E> {
                Ok(LossyIdString(Some(v.to_string())))
            }
            fn visit_u64<E: de::Error>(self, v: u64) -> std::result::Result<Self::Value, E> {
                Ok(LossyIdString(Some(v.to_string())))
            }
            fn visit_f64<E: de::Error>(self, v: f64) -> std::result::Result<Self::Value, E> {
                if v.is_finite() && v.fract() == 0.0 && v.abs() <= 9_007_199_254_740_992.0 {
                    Ok(LossyIdString(Some(format!("{v:.0}"))))
                } else {
                    Ok(LossyIdString(None))
                }
            }
            fn visit_unit<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyIdString(None))
            }
            fn visit_none<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyIdString(None))
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> std::result::Result<Self::Value, E> {
                Ok(LossyIdString(None))
            }
            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(LossyIdString(None))
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(LossyIdString(None))
            }
        }
        deserializer.deserialize_any(V)
    }
}

fn grok_day_from_epoch_number(value: f64) -> Option<String> {
    if !value.is_finite() {
        return None;
    }
    let magnitude = value.abs();
    let seconds = if magnitude >= 1e17 {
        value / 1e9
    } else if magnitude >= 1e14 {
        value / 1e6
    } else if magnitude >= 1e11 {
        value / 1e3
    } else {
        value
    };
    utc_day_from_unix_f64(seconds)
}

fn grok_sort_secs_from_epoch_number(value: f64) -> Option<i64> {
    if !value.is_finite() {
        return None;
    }
    let magnitude = value.abs();
    let seconds = if magnitude >= 1e17 {
        value / 1e9
    } else if magnitude >= 1e14 {
        value / 1e6
    } else if magnitude >= 1e11 {
        value / 1e3
    } else {
        value
    };
    if !seconds.is_finite() {
        return None;
    }
    let floored = seconds.floor();
    if floored < i64::MIN as f64 || floored > i64::MAX as f64 {
        return None;
    }
    Some(floored as i64)
}

fn grok_sort_secs_from_str(value: &str) -> Option<i64> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(secs) = rfc3339_to_unix_secs(trimmed) {
        return Some(secs);
    }
    trimmed
        .parse::<f64>()
        .ok()
        .and_then(grok_sort_secs_from_epoch_number)
}

#[derive(Default)]
struct GrokTimestamp {
    day: Option<String>,
    sort_secs: Option<i64>,
}

struct LossyGrokTimestamp(GrokTimestamp);

impl<'de> Deserialize<'de> for LossyGrokTimestamp {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = LossyGrokTimestamp;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("Grok timestamp")
            }
            fn visit_str<E: de::Error>(self, v: &str) -> std::result::Result<Self::Value, E> {
                let trimmed = v.trim();
                if trimmed.is_empty() {
                    return Ok(LossyGrokTimestamp(GrokTimestamp::default()));
                }
                if let Some(day) = utc_day_from_rfc3339(trimmed) {
                    return Ok(LossyGrokTimestamp(GrokTimestamp {
                        day: Some(day),
                        sort_secs: grok_sort_secs_from_str(trimmed),
                    }));
                }
                let parsed = trimmed.parse::<f64>().ok();
                Ok(LossyGrokTimestamp(GrokTimestamp {
                    day: parsed.and_then(grok_day_from_epoch_number),
                    sort_secs: grok_sort_secs_from_str(trimmed),
                }))
            }
            fn visit_string<E: de::Error>(self, v: String) -> std::result::Result<Self::Value, E> {
                self.visit_str(&v)
            }
            fn visit_i64<E: de::Error>(self, v: i64) -> std::result::Result<Self::Value, E> {
                Ok(LossyGrokTimestamp(GrokTimestamp {
                    day: grok_day_from_epoch_number(v as f64),
                    sort_secs: grok_sort_secs_from_epoch_number(v as f64),
                }))
            }
            fn visit_u64<E: de::Error>(self, v: u64) -> std::result::Result<Self::Value, E> {
                Ok(LossyGrokTimestamp(GrokTimestamp {
                    day: grok_day_from_epoch_number(v as f64),
                    sort_secs: grok_sort_secs_from_epoch_number(v as f64),
                }))
            }
            fn visit_f64<E: de::Error>(self, v: f64) -> std::result::Result<Self::Value, E> {
                Ok(LossyGrokTimestamp(GrokTimestamp {
                    day: grok_day_from_epoch_number(v),
                    sort_secs: grok_sort_secs_from_epoch_number(v),
                }))
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut out = GrokTimestamp::default();
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "$date" => {
                            let inner = map.next_value::<LossyGrokTimestamp>()?.0;
                            if out.day.is_none() {
                                out.day = inner.day;
                            }
                            if out.sort_secs.is_none() {
                                out.sort_secs = inner.sort_secs;
                            }
                        }
                        "$numberLong" | "$numberInt" | "$numberDouble" => {
                            let raw = map.next_value::<Value>()?;
                            let parsed = match &raw {
                                Value::String(s) => s.trim().parse::<f64>().ok(),
                                Value::Number(n) => n.as_f64(),
                                _ => None,
                            };
                            if out.day.is_none() {
                                out.day = parsed.and_then(grok_day_from_epoch_number);
                            }
                            if out.sort_secs.is_none() {
                                out.sort_secs = parsed.and_then(grok_sort_secs_from_epoch_number);
                            }
                        }
                        _ => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(LossyGrokTimestamp(out))
            }
            fn visit_unit<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyGrokTimestamp(GrokTimestamp::default()))
            }
            fn visit_none<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyGrokTimestamp(GrokTimestamp::default()))
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> std::result::Result<Self::Value, E> {
                Ok(LossyGrokTimestamp(GrokTimestamp::default()))
            }
            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(LossyGrokTimestamp(GrokTimestamp::default()))
            }
        }
        deserializer.deserialize_any(V)
    }
}

/// UTC day from Grok timestamps: RFC 3339 strings, epoch seconds / ms / us,
/// numeric strings, and MongoDB `{$date: {$numberLong: "<ms>"}}` objects.
struct LossyGrokDay(Option<String>);

impl<'de> Deserialize<'de> for LossyGrokDay {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = LossyGrokDay;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("Grok timestamp")
            }
            fn visit_str<E: de::Error>(self, v: &str) -> std::result::Result<Self::Value, E> {
                let trimmed = v.trim();
                if trimmed.is_empty() {
                    return Ok(LossyGrokDay(None));
                }
                if let Some(day) = utc_day_from_rfc3339(trimmed) {
                    return Ok(LossyGrokDay(Some(day)));
                }
                Ok(LossyGrokDay(
                    trimmed
                        .parse::<f64>()
                        .ok()
                        .and_then(grok_day_from_epoch_number),
                ))
            }
            fn visit_string<E: de::Error>(self, v: String) -> std::result::Result<Self::Value, E> {
                self.visit_str(&v)
            }
            fn visit_i64<E: de::Error>(self, v: i64) -> std::result::Result<Self::Value, E> {
                Ok(LossyGrokDay(grok_day_from_epoch_number(v as f64)))
            }
            fn visit_u64<E: de::Error>(self, v: u64) -> std::result::Result<Self::Value, E> {
                Ok(LossyGrokDay(grok_day_from_epoch_number(v as f64)))
            }
            fn visit_f64<E: de::Error>(self, v: f64) -> std::result::Result<Self::Value, E> {
                Ok(LossyGrokDay(grok_day_from_epoch_number(v)))
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut day: Option<String> = None;
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "$date" => {
                            let inner = map.next_value::<LossyGrokDay>()?.0;
                            if day.is_none() {
                                day = inner;
                            }
                        }
                        "$numberLong" | "$numberInt" | "$numberDouble" => {
                            let raw = map.next_value::<Value>()?;
                            let parsed = match &raw {
                                Value::String(s) => s.trim().parse::<f64>().ok(),
                                Value::Number(n) => n.as_f64(),
                                _ => None,
                            };
                            if day.is_none() {
                                day = parsed.and_then(grok_day_from_epoch_number);
                            }
                        }
                        _ => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(LossyGrokDay(day))
            }
            fn visit_unit<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyGrokDay(None))
            }
            fn visit_none<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyGrokDay(None))
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> std::result::Result<Self::Value, E> {
                Ok(LossyGrokDay(None))
            }
            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(LossyGrokDay(None))
            }
        }
        deserializer.deserialize_any(V)
    }
}

fn is_nested_text_key(key: &str) -> bool {
    matches!(
        key.to_ascii_lowercase().as_str(),
        "text"
            | "content"
            | "message"
            | "snippet"
            | "title"
            | "result"
            | "results"
            | "stdout"
            | "stderr"
            | "output"
            | "thinking"
            | "summary"
            | "name"
            | "input"
            | "arguments"
            | "parameters"
            | "query"
            | "value"
    )
}

/// Estimates tokens from string leaves of a nested JSON value. Object string
/// leaves count only under text-like keys, so ids, urls, and type tags in
/// search/tool payloads are not billed as prose.
fn estimate_nested_text_tokens(value: &Value) -> u64 {
    match value {
        Value::String(s) => estimate_tokens(s),
        Value::Array(items) => items.iter().map(estimate_nested_text_tokens).sum(),
        Value::Object(map) => {
            let mut total: u64 = 0;
            for (key, val) in map {
                match val {
                    Value::String(_) if is_nested_text_key(key) => {
                        total = total.saturating_add(estimate_nested_text_tokens(val));
                    }
                    Value::Array(_) | Value::Object(_) => {
                        total = total.saturating_add(estimate_nested_text_tokens(val));
                    }
                    _ => {}
                }
            }
            total
        }
        _ => 0,
    }
}

/// Token count for a field that may be a plain string or a nested
/// string / array / object payload (fragments, thinking traces, cards).
struct NestedTextTokens(u64);

impl<'de> Deserialize<'de> for NestedTextTokens {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = Value::deserialize(deserializer)?;
        Ok(NestedTextTokens(estimate_nested_text_tokens(&value)))
    }
}

#[derive(Default)]
struct LossyExportFiles {
    text_tokens: u64,
    images: Vec<ImageRef>,
    present: bool,
}

impl<'de> Deserialize<'de> for LossyExportFiles {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = LossyExportFiles;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("export files array")
            }
            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut out = LossyExportFiles {
                    present: true,
                    ..Default::default()
                };
                while let Some(item) = seq.next_element::<LossyExportFileItem>()? {
                    out.text_tokens = out.text_tokens.saturating_add(item.text_tokens);
                    if let Some(img) = item.image {
                        out.images.push(img);
                    }
                }
                Ok(out)
            }
            fn visit_unit<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyExportFiles::default())
            }
            fn visit_none<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyExportFiles::default())
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> std::result::Result<Self::Value, E> {
                Ok(LossyExportFiles::default())
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> std::result::Result<Self::Value, E> {
                Ok(LossyExportFiles::default())
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> std::result::Result<Self::Value, E> {
                Ok(LossyExportFiles::default())
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> std::result::Result<Self::Value, E> {
                Ok(LossyExportFiles::default())
            }
            fn visit_str<E: de::Error>(self, _: &str) -> std::result::Result<Self::Value, E> {
                Ok(LossyExportFiles::default())
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(LossyExportFiles::default())
            }
        }
        deserializer.deserialize_any(V)
    }
}

#[derive(Default)]
struct LossyExportFileItem {
    text_tokens: u64,
    image: Option<ImageRef>,
}

impl<'de> Deserialize<'de> for LossyExportFileItem {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = LossyExportFileItem;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("export file object")
            }
            fn visit_str<E: de::Error>(self, _: &str) -> std::result::Result<Self::Value, E> {
                Ok(LossyExportFileItem::default())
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
                        "mimeType" | "mime_type" | "file_type" | "content_type" | "mime" => {
                            if let Some(mime) = map.next_value::<LossyOptString>()?.0
                                && is_mime_image(&mime)
                            {
                                is_image = true;
                            }
                        }
                        "file_kind" | "kind" => {
                            if let Some(kind) = map.next_value::<LossyOptString>()?.0
                                && kind.eq_ignore_ascii_case("image")
                            {
                                is_image = true;
                            }
                        }
                        "name" | "file_name" | "filename" => {
                            if let Some(name) = map.next_value::<LossyOptString>()?.0
                                && has_image_extension(&name)
                            {
                                is_image = true;
                            }
                        }
                        "file_uuid" => {
                            if let Some(v) = map.next_value::<LossyOptString>()?.0 {
                                img.outer.set_file_uuid(&v);
                            }
                        }
                        "file_id" => {
                            if let Some(v) = map.next_value::<LossyOptString>()?.0 {
                                img.outer.set_file_id(&v);
                            }
                        }
                        "uuid" => {
                            if let Some(v) = map.next_value::<LossyOptString>()?.0 {
                                img.outer.set_uuid(&v);
                            }
                        }
                        "id" => {
                            if let Some(v) = map.next_value::<LossyIdString>()?.0 {
                                img.outer.set_id(&v);
                            }
                        }
                        "asset_pointer" => {
                            if let Some(v) = map.next_value::<LossyOptString>()?.0 {
                                img.outer.set_asset_pointer(&v);
                            }
                        }
                        "content_hash" => {
                            if let Some(v) = map.next_value::<LossyOptString>()?.0 {
                                img.outer.set_content_hash(&v);
                            }
                        }
                        "sha256" => {
                            if let Some(v) = map.next_value::<LossyOptString>()?.0 {
                                img.outer.set_sha256(&v);
                            }
                        }
                        "hash" => {
                            if let Some(v) = map.next_value::<LossyOptString>()?.0 {
                                img.outer.set_hash(&v);
                            }
                        }
                        "url" => {
                            if let Some(v) = map.next_value::<LossyOptString>()?.0 {
                                img.outer.set_url_or_data(&v);
                            }
                        }
                        "image_url" => {
                            if let Some(v) = map.next_value::<LossyImageUrlField>()?.0 {
                                img.outer.set_image_url_or_data(&v);
                            }
                        }
                        "source" => {
                            let src = map.next_value::<LossyImageSource>()?.0;
                            img.set_source(src);
                        }
                        _ => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(LossyExportFileItem {
                    text_tokens: extracted.or(text).unwrap_or(0),
                    image: is_image.then_some(img),
                })
            }
            fn visit_unit<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyExportFileItem::default())
            }
            fn visit_none<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyExportFileItem::default())
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> std::result::Result<Self::Value, E> {
                Ok(LossyExportFileItem::default())
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> std::result::Result<Self::Value, E> {
                Ok(LossyExportFileItem::default())
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> std::result::Result<Self::Value, E> {
                Ok(LossyExportFileItem::default())
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> std::result::Result<Self::Value, E> {
                Ok(LossyExportFileItem::default())
            }
            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(LossyExportFileItem::default())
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
struct LossyImageSource(ImageSourceFields);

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
                let mut src = ImageSourceFields::default();
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "file_uuid" => {
                            if let Some(v) = map.next_value::<LossyOptString>()?.0 {
                                src.set_file_uuid(&v);
                            }
                        }
                        "file_id" => {
                            if let Some(v) = map.next_value::<LossyOptString>()?.0 {
                                src.set_file_id(&v);
                            }
                        }
                        "uuid" => {
                            if let Some(v) = map.next_value::<LossyOptString>()?.0 {
                                src.set_uuid(&v);
                            }
                        }
                        "id" => {
                            if let Some(v) = map.next_value::<LossyOptString>()?.0 {
                                src.set_id(&v);
                            }
                        }
                        "asset_pointer" => {
                            if let Some(v) = map.next_value::<LossyOptString>()?.0 {
                                src.set_asset_pointer(&v);
                            }
                        }
                        "content_hash" => {
                            if let Some(v) = map.next_value::<LossyOptString>()?.0 {
                                src.set_content_hash(&v);
                            }
                        }
                        "sha256" => {
                            if let Some(v) = map.next_value::<LossyOptString>()?.0 {
                                src.set_sha256(&v);
                            }
                        }
                        "hash" => {
                            if let Some(v) = map.next_value::<LossyOptString>()?.0 {
                                src.set_hash(&v);
                            }
                        }
                        "data" => {
                            if let Some(hash) = map.next_value::<HashedOptStr>()?.0 {
                                src.set_data_hash(&hash);
                            }
                        }
                        "url" => {
                            if let Some(v) = map.next_value::<LossyOptString>()?.0 {
                                src.set_url_or_data(&v);
                            }
                        }
                        "image_url" => {
                            if let Some(v) = map.next_value::<LossyImageUrlField>()?.0 {
                                src.set_image_url_or_data(&v);
                            }
                        }
                        _ => src.read_alias_or_skip(&key, &mut map)?,
                    }
                }
                Ok(LossyImageSource(src))
            }
            fn visit_unit<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyImageSource(ImageSourceFields::default()))
            }
            fn visit_none<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyImageSource(ImageSourceFields::default()))
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> std::result::Result<Self::Value, E> {
                Ok(LossyImageSource(ImageSourceFields::default()))
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> std::result::Result<Self::Value, E> {
                Ok(LossyImageSource(ImageSourceFields::default()))
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> std::result::Result<Self::Value, E> {
                Ok(LossyImageSource(ImageSourceFields::default()))
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> std::result::Result<Self::Value, E> {
                Ok(LossyImageSource(ImageSourceFields::default()))
            }
            fn visit_str<E: de::Error>(self, _: &str) -> std::result::Result<Self::Value, E> {
                Ok(LossyImageSource(ImageSourceFields::default()))
            }
            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(LossyImageSource(ImageSourceFields::default()))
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
    Unsupported,
}

fn classify_chatgpt_content_type(content_type: Option<&str>) -> ChatGptContentKind {
    let Some(ct) = content_type.map(str::trim).filter(|s| !s.is_empty()) else {
        return ChatGptContentKind::Message;
    };
    match ct.to_ascii_lowercase().as_str() {
        "text" | "multimodal_text" | "code" | "execution_output" => ChatGptContentKind::Message,
        "thoughts" => ChatGptContentKind::Thoughts,
        "reasoning_recap"
        | "user_editable_context"
        | "model_editable_context"
        | "system_error"
        | "super_widget"
        | "app_pairing_content"
        | "sonic_webpage" => ChatGptContentKind::Ignored,
        _ => ChatGptContentKind::Unsupported,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChatGptNodeKind {
    AssistantReply,
    AssistantThoughts,
    AssistantAttachment,
    Context,
    Ignored,
}

struct ChatGptNode {
    /// Project once for both account readers. None marks an unreadable reply.
    account: Option<(estimator::Speaker, u64)>,
    parent: Option<String>,
    kind: ChatGptNodeKind,
    /// Tokens written by the model (text/thoughts; never attachment text or tool content).
    output_tokens: u64,
    /// Text tokens contributed as context for subsequent turns on this branch.
    context_tokens: u64,
    image_count: u64,
    day: Option<String>,
    model: Option<String>,
}

impl ChatGptNode {
    fn ancestor_contribution(&self) -> u64 {
        if self.kind == ChatGptNodeKind::Ignored {
            return 0;
        }
        self.context_tokens
            .saturating_add(self.image_count.saturating_mul(IMAGE_INPUT_TOKENS))
    }
}

pub(super) mod estimator;

#[cfg(test)]
mod export_tests;

struct LossyUnifiedMapping(Option<RawMapping>);

impl<'de> Deserialize<'de> for LossyUnifiedMapping {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = LossyUnifiedMapping;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("ChatGPT or DeepSeek mapping object")
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut temps: Vec<(String, UnifiedMappingNode)> = Vec::new();
                let mut any_deepseek = false;
                while let Some((node_id, node_opt)) =
                    map.next_entry::<String, LossyUnifiedNode>()?
                {
                    if let Some(node) = node_opt.0 {
                        any_deepseek |= node.is_deepseek;
                        temps.push((node_id, node));
                    }
                }
                if any_deepseek {
                    let mut nodes: BTreeMap<String, DeepSeekNode> = BTreeMap::new();
                    for (node_id, node) in temps {
                        nodes.insert(node_id, node.deepseek);
                    }
                    Ok(LossyUnifiedMapping(Some(RawMapping::DeepSeek(nodes))))
                } else {
                    let mut nodes: BTreeMap<String, ChatGptNode> = BTreeMap::new();
                    for (node_id, node) in temps {
                        nodes.insert(node_id, node.chatgpt);
                    }
                    Ok(LossyUnifiedMapping(Some(RawMapping::ChatGpt(nodes))))
                }
            }
            fn visit_unit<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyUnifiedMapping(None))
            }
            fn visit_none<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyUnifiedMapping(None))
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> std::result::Result<Self::Value, E> {
                Ok(LossyUnifiedMapping(None))
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> std::result::Result<Self::Value, E> {
                Ok(LossyUnifiedMapping(None))
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> std::result::Result<Self::Value, E> {
                Ok(LossyUnifiedMapping(None))
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> std::result::Result<Self::Value, E> {
                Ok(LossyUnifiedMapping(None))
            }
            fn visit_str<E: de::Error>(self, _: &str) -> std::result::Result<Self::Value, E> {
                Ok(LossyUnifiedMapping(None))
            }
            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(LossyUnifiedMapping(None))
            }
        }
        deserializer.deserialize_any(V)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeepSeekNodeKind {
    Assistant,
    Context,
    Ignored,
}

struct DeepSeekNode {
    parent: Option<String>,
    kind: DeepSeekNodeKind,
    attachment_tokens: u64,
    /// Tokens written by the model (`THINK` + `RESPONSE` fragments).
    output_tokens: u64,
    /// Text tokens contributed as context for subsequent turns on this branch.
    context_tokens: u64,
    /// Positions of tool results within this message, in tokens.
    steps: Vec<u64>,
    image_count: u64,
    day: Option<String>,
    model: Option<String>,
}

impl DeepSeekNode {
    fn ancestor_contribution(&self) -> u64 {
        if self.kind == DeepSeekNodeKind::Ignored {
            return 0;
        }
        self.context_tokens
            .saturating_add(self.image_count.saturating_mul(IMAGE_INPUT_TOKENS))
    }
}

struct UnifiedMappingNode {
    chatgpt: ChatGptNode,
    deepseek: DeepSeekNode,
    is_deepseek: bool,
}

struct LossyUnifiedNode(Option<UnifiedMappingNode>);

impl<'de> Deserialize<'de> for LossyUnifiedNode {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = LossyUnifiedNode;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("ChatGPT or DeepSeek mapping node object")
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut parent: Option<String> = None;
                let mut message: Option<UnifiedMessage> = None;

                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "parent" => {
                            parent = map
                                .next_value::<LossyOptString>()?
                                .0
                                .filter(|s| !s.is_empty());
                        }
                        "message" => {
                            message = map.next_value::<LossyUnifiedMessage>()?.0;
                        }
                        _ => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }

                let Some(msg) = message else {
                    return Ok(LossyUnifiedNode(Some(UnifiedMappingNode {
                        chatgpt: ChatGptNode {
                            account: Some((estimator::Speaker::Context, 0)),
                            parent: parent.clone(),
                            kind: ChatGptNodeKind::Ignored,
                            output_tokens: 0,
                            context_tokens: 0,
                            image_count: 0,
                            day: None,
                            model: None,
                        },
                        deepseek: DeepSeekNode {
                            attachment_tokens: 0,
                            parent,
                            kind: DeepSeekNodeKind::Ignored,
                            output_tokens: 0,
                            context_tokens: 0,
                            steps: Vec::new(),
                            image_count: 0,
                            day: None,
                            model: None,
                        },
                        is_deepseek: false,
                    })));
                };

                let is_deepseek = msg.is_deepseek_shape();
                let deepseek = build_deepseek_node(parent.clone(), &msg);
                let chatgpt = build_chatgpt_node(parent, msg.chatgpt);
                Ok(LossyUnifiedNode(Some(UnifiedMappingNode {
                    chatgpt,
                    deepseek,
                    is_deepseek,
                })))
            }
            fn visit_unit<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyUnifiedNode(None))
            }
            fn visit_none<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyUnifiedNode(None))
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> std::result::Result<Self::Value, E> {
                Ok(LossyUnifiedNode(None))
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> std::result::Result<Self::Value, E> {
                Ok(LossyUnifiedNode(None))
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> std::result::Result<Self::Value, E> {
                Ok(LossyUnifiedNode(None))
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> std::result::Result<Self::Value, E> {
                Ok(LossyUnifiedNode(None))
            }
            fn visit_str<E: de::Error>(self, _: &str) -> std::result::Result<Self::Value, E> {
                Ok(LossyUnifiedNode(None))
            }
            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(LossyUnifiedNode(None))
            }
        }
        deserializer.deserialize_any(V)
    }
}

fn build_chatgpt_node(parent: Option<String>, msg: RawChatGptMessage) -> ChatGptNode {
    use estimator::Speaker;

    let role = msg.author_role.as_deref();
    let author_name = msg.author_name.as_deref();
    let recipient = msg.recipient.as_deref();
    let meta = msg.metadata.unwrap_or_default();
    let content = msg.content.unwrap_or_default();

    let hidden = msg.hidden
        || meta.is_visually_hidden_from_conversation
        || meta.is_user_system_message
        || meta.is_hidden
        || matches!(role, Some("system" | "developer" | "hidden"));
    let content_kind = classify_chatgpt_content_type(content.content_type.as_deref());
    let sources = [&content.part_images, &meta.att_images];
    let images = if hidden || role.is_none() {
        0
    } else {
        count_image_refs(
            sources.map(|items| items.iter().filter(|i| i.legacy).map(|i| &i.image)),
            ImageRef::canonical_identity,
        )
    };

    // Match the extension and Mac before applying the legacy report's filters.
    // Hidden context excludes files. UI-only tool events cannot split a reply.
    let account = match role {
        None => Some((Speaker::Context, 0)),
        _ if hidden => Some((Speaker::Context, content.account_text_tokens)),
        _ if content_kind == ChatGptContentKind::Ignored => Some((Speaker::Context, 0)),
        Some("assistant") if !content.readable_reply() => None,
        _ => {
            let speaker = match role {
                Some("user" | "human" | "tool") => Speaker::Prompt,
                Some("assistant") => Speaker::Assistant,
                _ => Speaker::Context,
            };
            let text = content
                .account_text_tokens
                .saturating_add(meta.account_att_text_tokens);
            let account_images = count_image_refs(
                sources.map(|items| items.iter().filter(|i| i.account).map(|i| &i.image)),
                ImageRef::account_identity,
            );
            let size = attachment_tokens(text, account_images);
            Some((speaker, size))
        }
    };

    // The original export skips internal memory messages by name as well.
    let legacy_hidden = hidden
        || author_name.is_some_and(|n| n.eq_ignore_ascii_case("bio"))
        || recipient.is_some_and(|r| r.eq_ignore_ascii_case("bio"));

    let (kind, output_tokens, context_tokens, image_count) = if legacy_hidden || role.is_none() {
        (ChatGptNodeKind::Ignored, 0, 0, 0)
    } else if matches!(role, Some("tool")) {
        // Non-hidden `role: "tool"` nodes (browsing/search/`tether_quote`/
        // `tether_browsing_display`/`sonic_webpage`/code execution results and any
        // other tool content) are always context for later assistant turns on their
        // branch; they are never output and never turns.
        let content_tokens = if content.text_tokens > 0 {
            content.text_tokens
        } else if content.snippet_tokens > 0 {
            content.snippet_tokens
        } else {
            content.raw_content_tokens
        };
        let context_tokens = content_tokens.saturating_add(meta.att_text_tokens);
        (ChatGptNodeKind::Context, 0, context_tokens, images)
    } else {
        let context_tokens = content.text_tokens.saturating_add(meta.att_text_tokens);
        if matches!(
            content_kind,
            ChatGptContentKind::Ignored | ChatGptContentKind::Unsupported
        ) {
            (ChatGptNodeKind::Ignored, 0, 0, 0)
        } else if content_kind == ChatGptContentKind::Thoughts {
            let output_tokens = content.thoughts_tokens.saturating_add(content.text_tokens);
            if matches!(role, Some("assistant")) && output_tokens > 0 {
                let context_tokens = output_tokens.saturating_add(meta.att_text_tokens);
                (
                    ChatGptNodeKind::AssistantThoughts,
                    output_tokens,
                    context_tokens,
                    0,
                )
            } else {
                (ChatGptNodeKind::Ignored, 0, 0, 0)
            }
        } else if role == Some("assistant") {
            // The legacy export counts only written text as output.
            let kind = if content.text_tokens > 0 || images > 0 {
                ChatGptNodeKind::AssistantReply
            } else if context_tokens > 0 {
                ChatGptNodeKind::AssistantAttachment
            } else {
                ChatGptNodeKind::Ignored
            };
            (kind, content.text_tokens, context_tokens, images)
        } else {
            (ChatGptNodeKind::Context, 0, context_tokens, images)
        }
    };

    ChatGptNode {
        account,
        parent,
        kind,
        output_tokens,
        context_tokens,
        image_count,
        day: msg.create_time.or(msg.update_time),
        model: meta.model_slug.or(meta.default_model_slug),
    }
}

fn build_deepseek_node(parent: Option<String>, msg: &UnifiedMessage) -> DeepSeekNode {
    let frag = &msg.frag_stats;
    let role = msg
        .explicit_role
        .as_deref()
        .map(|value| value.trim().to_ascii_lowercase());
    let is_system = matches!(role.as_deref(), Some("system" | "developer"));
    let explicit_assistant = matches!(
        role.as_deref(),
        Some("assistant" | "assist" | "ai" | "model" | "bot")
    );
    let explicit_user = matches!(role.as_deref(), Some("human" | "user"));
    let is_assistant = if explicit_assistant || explicit_user || is_system {
        explicit_assistant
    } else {
        frag.has_think || frag.has_response || frag.has_search
    };
    let image_count = count_message_images(&[msg.files_images.as_slice()]);
    let fragment_context = frag
        .request_tokens
        .saturating_add(frag.think_tokens)
        .saturating_add(frag.response_tokens)
        .saturating_add(frag.search_tokens);
    let context_tokens = fragment_context.saturating_add(msg.files_text_tokens);
    let day = msg
        .inserted_day
        .clone()
        .or_else(|| msg.chatgpt.create_time.clone())
        .or_else(|| msg.chatgpt.update_time.clone());
    if is_system {
        return DeepSeekNode {
            attachment_tokens: 0,
            parent,
            kind: DeepSeekNodeKind::Ignored,
            output_tokens: 0,
            context_tokens,
            steps: Vec::new(),
            image_count: 0,
            day,
            model: msg.direct_model.clone(),
        };
    }
    if is_assistant {
        DeepSeekNode {
            parent,
            kind: DeepSeekNodeKind::Assistant,
            attachment_tokens: attachment_tokens(msg.files_text_tokens, image_count),
            output_tokens: frag.think_tokens.saturating_add(frag.response_tokens),
            context_tokens,
            steps: frag.steps.clone(),
            image_count,
            day,
            model: msg.direct_model.clone(),
        }
    } else {
        let kind = if context_tokens == 0 && image_count == 0 {
            DeepSeekNodeKind::Ignored
        } else {
            DeepSeekNodeKind::Context
        };
        DeepSeekNode {
            parent,
            kind,
            attachment_tokens: 0,
            output_tokens: 0,
            context_tokens,
            steps: Vec::new(),
            image_count,
            day,
            model: msg.direct_model.clone(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeepSeekFragmentKind {
    Request,
    Think,
    Response,
    Search,
    Unknown,
}

#[derive(Default)]
struct DeepSeekFragmentStats {
    request_tokens: u64,
    think_tokens: u64,
    response_tokens: u64,
    search_tokens: u64,
    has_request: bool,
    has_think: bool,
    has_response: bool,
    has_search: bool,
    steps: Vec<u64>,
}

struct LossyDeepSeekFragments {
    stats: DeepSeekFragmentStats,
    present: bool,
}

impl<'de> Deserialize<'de> for LossyDeepSeekFragments {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = LossyDeepSeekFragments;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("DeepSeek fragments array")
            }
            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut stats = DeepSeekFragmentStats::default();
                let mut running: u64 = 0;
                while let Some(fragment) = seq.next_element::<LossyDeepSeekFragment>()? {
                    match fragment.kind {
                        DeepSeekFragmentKind::Request => {
                            stats.has_request = true;
                            stats.request_tokens =
                                stats.request_tokens.saturating_add(fragment.tokens);
                            running = running.saturating_add(fragment.tokens);
                        }
                        DeepSeekFragmentKind::Think => {
                            stats.has_think = true;
                            stats.think_tokens = stats.think_tokens.saturating_add(fragment.tokens);
                            running = running.saturating_add(fragment.tokens);
                        }
                        DeepSeekFragmentKind::Response => {
                            stats.has_response = true;
                            stats.response_tokens =
                                stats.response_tokens.saturating_add(fragment.tokens);
                            running = running.saturating_add(fragment.tokens);
                        }
                        DeepSeekFragmentKind::Search => {
                            stats.has_search = true;
                            stats.search_tokens =
                                stats.search_tokens.saturating_add(fragment.tokens);
                            running = running.saturating_add(fragment.tokens);
                            stats.steps.push(running);
                        }
                        DeepSeekFragmentKind::Unknown => {}
                    }
                }
                Ok(LossyDeepSeekFragments {
                    stats,
                    present: true,
                })
            }
            fn visit_unit<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyDeepSeekFragments {
                    stats: DeepSeekFragmentStats::default(),
                    present: false,
                })
            }
            fn visit_none<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyDeepSeekFragments {
                    stats: DeepSeekFragmentStats::default(),
                    present: false,
                })
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> std::result::Result<Self::Value, E> {
                Ok(LossyDeepSeekFragments {
                    stats: DeepSeekFragmentStats::default(),
                    present: false,
                })
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> std::result::Result<Self::Value, E> {
                Ok(LossyDeepSeekFragments {
                    stats: DeepSeekFragmentStats::default(),
                    present: false,
                })
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> std::result::Result<Self::Value, E> {
                Ok(LossyDeepSeekFragments {
                    stats: DeepSeekFragmentStats::default(),
                    present: false,
                })
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> std::result::Result<Self::Value, E> {
                Ok(LossyDeepSeekFragments {
                    stats: DeepSeekFragmentStats::default(),
                    present: false,
                })
            }
            fn visit_str<E: de::Error>(self, _: &str) -> std::result::Result<Self::Value, E> {
                Ok(LossyDeepSeekFragments {
                    stats: DeepSeekFragmentStats::default(),
                    present: false,
                })
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(LossyDeepSeekFragments {
                    stats: DeepSeekFragmentStats::default(),
                    present: false,
                })
            }
        }
        deserializer.deserialize_any(V)
    }
}

struct LossyDeepSeekFragment {
    kind: DeepSeekFragmentKind,
    tokens: u64,
}

impl<'de> Deserialize<'de> for LossyDeepSeekFragment {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = LossyDeepSeekFragment;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("DeepSeek fragment object")
            }
            fn visit_str<E: de::Error>(self, _: &str) -> std::result::Result<Self::Value, E> {
                Ok(LossyDeepSeekFragment {
                    kind: DeepSeekFragmentKind::Unknown,
                    tokens: 0,
                })
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut kind = DeepSeekFragmentKind::Unknown;
                let mut content_tokens: Option<u64> = None;
                let mut text_tokens: Option<u64> = None;
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "type" => {
                            let raw = map.next_value::<LossyOptString>()?.0;
                            kind = match raw
                                .as_deref()
                                .map(|value| value.trim().to_ascii_lowercase())
                                .as_deref()
                            {
                                Some("request") => DeepSeekFragmentKind::Request,
                                Some("think") => DeepSeekFragmentKind::Think,
                                Some("response") => DeepSeekFragmentKind::Response,
                                Some("search") => DeepSeekFragmentKind::Search,
                                _ => DeepSeekFragmentKind::Unknown,
                            };
                        }
                        "content" => {
                            content_tokens = Some(map.next_value::<NestedTextTokens>()?.0);
                        }
                        "text" => {
                            text_tokens = Some(map.next_value::<NestedTextTokens>()?.0);
                        }
                        _ => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(LossyDeepSeekFragment {
                    kind,
                    tokens: content_tokens.or(text_tokens).unwrap_or(0),
                })
            }
            fn visit_unit<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyDeepSeekFragment {
                    kind: DeepSeekFragmentKind::Unknown,
                    tokens: 0,
                })
            }
            fn visit_none<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyDeepSeekFragment {
                    kind: DeepSeekFragmentKind::Unknown,
                    tokens: 0,
                })
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> std::result::Result<Self::Value, E> {
                Ok(LossyDeepSeekFragment {
                    kind: DeepSeekFragmentKind::Unknown,
                    tokens: 0,
                })
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> std::result::Result<Self::Value, E> {
                Ok(LossyDeepSeekFragment {
                    kind: DeepSeekFragmentKind::Unknown,
                    tokens: 0,
                })
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> std::result::Result<Self::Value, E> {
                Ok(LossyDeepSeekFragment {
                    kind: DeepSeekFragmentKind::Unknown,
                    tokens: 0,
                })
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> std::result::Result<Self::Value, E> {
                Ok(LossyDeepSeekFragment {
                    kind: DeepSeekFragmentKind::Unknown,
                    tokens: 0,
                })
            }
            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(LossyDeepSeekFragment {
                    kind: DeepSeekFragmentKind::Unknown,
                    tokens: 0,
                })
            }
        }
        deserializer.deserialize_any(V)
    }
}

#[derive(Default)]
struct UnifiedMessage {
    chatgpt: RawChatGptMessage,
    frag_stats: DeepSeekFragmentStats,
    has_fragments: bool,
    has_files: bool,
    has_model_key: bool,
    has_inserted_key: bool,
    files_text_tokens: u64,
    files_images: Vec<ImageRef>,
    direct_model: Option<String>,
    inserted_day: Option<String>,
    explicit_role: Option<String>,
}

impl UnifiedMessage {
    fn is_deepseek_shape(&self) -> bool {
        self.has_fragments
            || self.has_files
            || self.has_model_key
            || self.has_inserted_key
            || self.explicit_role.is_some()
    }
}

struct LossyUnifiedMessage(Option<UnifiedMessage>);

impl<'de> Deserialize<'de> for LossyUnifiedMessage {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = LossyUnifiedMessage;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("ChatGPT or DeepSeek message object")
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut msg = UnifiedMessage::default();
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "author" => {
                            let author = map.next_value::<LossyChatGptAuthor>()?;
                            msg.chatgpt.author_role = author.role;
                            msg.chatgpt.author_name = author.name;
                        }
                        "recipient" => {
                            msg.chatgpt.recipient = map.next_value::<LossyOptString>()?.0;
                        }
                        "is_hidden"
                        | "is_visually_hidden_from_conversation"
                        | "is_user_system_message" => {
                            msg.chatgpt.hidden |= map.next_value::<LossyBool>()?.0;
                        }
                        "create_time" => {
                            msg.chatgpt.create_time = map.next_value::<LossyUtcDay>()?.0;
                        }
                        "update_time" => {
                            msg.chatgpt.update_time = map.next_value::<LossyUtcDay>()?.0;
                        }
                        "content" => {
                            msg.chatgpt.content = map.next_value::<LossyChatGptContent>()?.0;
                        }
                        "metadata" => {
                            msg.chatgpt.metadata = map.next_value::<LossyChatGptMetadata>()?.0;
                        }
                        "fragments" => {
                            let parsed = map.next_value::<LossyDeepSeekFragments>()?;
                            msg.frag_stats = parsed.stats;
                            msg.has_fragments = parsed.present;
                        }
                        "files" => {
                            let parsed = map.next_value::<LossyExportFiles>()?;
                            msg.files_text_tokens = parsed.text_tokens;
                            msg.files_images = parsed.images;
                            msg.has_files = parsed.present;
                        }
                        "model" => {
                            msg.has_model_key = true;
                            msg.direct_model = map
                                .next_value::<LossyOptString>()?
                                .0
                                .filter(|value| !value.trim().is_empty());
                        }
                        "inserted_at" => {
                            msg.has_inserted_key = true;
                            msg.inserted_day = map.next_value::<LossyUtcDay>()?.0;
                        }
                        "role" => {
                            msg.explicit_role = map.next_value::<LossyOptString>()?.0;
                        }
                        "sender" if msg.explicit_role.is_none() => {
                            msg.explicit_role = map.next_value::<LossyOptString>()?.0;
                        }
                        "sender" => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                        _ => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(LossyUnifiedMessage(Some(msg)))
            }
            fn visit_unit<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyUnifiedMessage(None))
            }
            fn visit_none<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyUnifiedMessage(None))
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> std::result::Result<Self::Value, E> {
                Ok(LossyUnifiedMessage(None))
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> std::result::Result<Self::Value, E> {
                Ok(LossyUnifiedMessage(None))
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> std::result::Result<Self::Value, E> {
                Ok(LossyUnifiedMessage(None))
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> std::result::Result<Self::Value, E> {
                Ok(LossyUnifiedMessage(None))
            }
            fn visit_str<E: de::Error>(self, _: &str) -> std::result::Result<Self::Value, E> {
                Ok(LossyUnifiedMessage(None))
            }
            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(LossyUnifiedMessage(None))
            }
        }
        deserializer.deserialize_any(V)
    }
}

#[derive(Default)]
struct RawChatGptMessage {
    hidden: bool,
    author_role: Option<String>,
    author_name: Option<String>,
    recipient: Option<String>,
    create_time: Option<String>,
    update_time: Option<String>,
    content: Option<RawChatGptContent>,
    metadata: Option<RawChatGptMetadata>,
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

// A single image reference can be eligible in either reader or both. Keep
// the source order so anonymous parts still take priority over attachments.
struct ChatGptImage {
    image: ImageRef,
    legacy: bool,
    account: bool,
}

#[derive(Default)]
struct RawChatGptMetadata {
    model_slug: Option<String>,
    default_model_slug: Option<String>,
    is_visually_hidden_from_conversation: bool,
    is_user_system_message: bool,
    is_hidden: bool,
    att_text_tokens: u64,
    account_att_text_tokens: u64,
    att_images: Vec<ChatGptImage>,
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
                            meta.model_slug = map
                                .next_value::<LossyOptString>()?
                                .0
                                .filter(|s| !s.trim().is_empty());
                        }
                        "default_model_slug" => {
                            meta.default_model_slug = map
                                .next_value::<LossyOptString>()?
                                .0
                                .filter(|s| !s.trim().is_empty());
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
                            meta.account_att_text_tokens = meta
                                .account_att_text_tokens
                                .saturating_add(parsed.account_text_tokens);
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
    account_text_tokens: u64,
    images: Vec<ChatGptImage>,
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
                    out.account_text_tokens = out
                        .account_text_tokens
                        .saturating_add(item.account_text_tokens);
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
    account_text_tokens: u64,
    image: Option<ChatGptImage>,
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
                let mut account_image = false;
                let mut mime = [None; 3];
                let mut names = [None; 2];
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
                            if let Some(value) = map.next_value::<LossyOptString>()?.0 {
                                is_image |= is_mime_image(&value);
                                let idx = match key.as_str() {
                                    "mime_type" => 0,
                                    "mimeType" => 1,
                                    "file_type" => 2,
                                    _ => continue,
                                };
                                mime[idx] = Some(
                                    strip_ascii_prefix_ignore_case(&value, "image/").is_some(),
                                );
                            }
                        }
                        "type" => {
                            account_image |=
                                map.next_value::<LossyOptString>()?.0.as_deref() == Some("image");
                        }
                        "file_kind" => {
                            if let Some(kind) = map.next_value::<LossyOptString>()?.0
                                && kind.eq_ignore_ascii_case("image")
                            {
                                is_image = true;
                                account_image |= kind == "image";
                            }
                        }
                        "name" | "file_name" => {
                            if let Some(name) = map.next_value::<LossyOptString>()?.0 {
                                is_image |= has_image_extension(&name);
                                names[usize::from(key == "file_name")] =
                                    Some(name.rsplit_once('.').is_some_and(|(_, ext)| {
                                        matches!(
                                            ext.to_ascii_lowercase().as_str(),
                                            "png"
                                                | "jpg"
                                                | "jpeg"
                                                | "gif"
                                                | "webp"
                                                | "bmp"
                                                | "heic"
                                                | "heif"
                                                | "avif"
                                                | "svg"
                                        )
                                    }));
                            }
                        }
                        "file_uuid" => {
                            if let Some(v) = map.next_value::<LossyOptString>()?.0 {
                                img.outer.set_file_uuid(&v);
                            }
                        }
                        "file_id" => {
                            if let Some(v) = map.next_value::<LossyOptString>()?.0 {
                                img.outer.set_file_id(&v);
                            }
                        }
                        "uuid" => {
                            if let Some(v) = map.next_value::<LossyOptString>()?.0 {
                                img.outer.set_uuid(&v);
                            }
                        }
                        "id" => {
                            if let Some(v) = map.next_value::<LossyOptString>()?.0 {
                                img.outer.set_id(&v);
                            }
                        }
                        "asset_pointer" => {
                            if let Some(v) = map.next_value::<LossyOptString>()?.0 {
                                img.outer.set_asset_pointer(&v);
                            }
                        }
                        "content_hash" => {
                            if let Some(v) = map.next_value::<LossyOptString>()?.0 {
                                img.outer.set_content_hash(&v);
                            }
                        }
                        "sha256" => {
                            if let Some(v) = map.next_value::<LossyOptString>()?.0 {
                                img.outer.set_sha256(&v);
                            }
                        }
                        "hash" => {
                            if let Some(v) = map.next_value::<LossyOptString>()?.0 {
                                img.outer.set_hash(&v);
                            }
                        }
                        "url" => {
                            if let Some(v) = map.next_value::<LossyOptString>()?.0 {
                                img.outer.set_url_or_data(&v);
                            }
                        }
                        "image_url" => {
                            if let Some(v) = map.next_value::<LossyImageUrlField>()?.0 {
                                img.outer.set_image_url_or_data(&v);
                            }
                        }
                        "source" => {
                            let src = map.next_value::<LossyImageSource>()?.0;
                            img.set_source(src);
                        }
                        _ => img.outer.read_alias_or_skip(&key, &mut map)?,
                    }
                }

                let account_text_tokens = extracted.filter(|&n| n > 0).or(text).unwrap_or(0);
                // The first available MIME and filename aliases win, independent of JSON order.
                account_image |= mime.into_iter().flatten().next().unwrap_or(false)
                    || names.into_iter().flatten().next().unwrap_or(false);
                account_image &= account_text_tokens == 0;
                Ok(LossyChatGptAttachmentItem {
                    text_tokens: extracted.or(text).unwrap_or(0),
                    account_text_tokens,
                    image: (is_image || account_image).then_some(ChatGptImage {
                        image: img,
                        legacy: is_image,
                        account: account_image,
                    }),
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
    has_message_body: bool,
    /// Account readers prefer one representation when the same text is mirrored.
    account_text_tokens: u64,
    text_tokens: u64,
    snippet_tokens: u64,
    raw_content_tokens: u64,
    thoughts_tokens: u64,
    part_images: Vec<ChatGptImage>,
}

impl RawChatGptContent {
    fn readable_reply(&self) -> bool {
        match self.content_type.as_deref() {
            Some("text") => self.has_message_body,
            Some("multimodal_text" | "code" | "execution_output" | "thoughts") => true,
            _ => false,
        }
    }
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
                let mut parts = None;
                let mut text = None;
                let mut result = None;
                let mut summary = 0;
                let mut thoughts = None;
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "content_type" => {
                            content.content_type = map.next_value::<LossyOptString>()?.0;
                        }
                        "parts" => {
                            let parsed = map.next_value::<LossyChatGptParts>()?;
                            if parsed.has_parts {
                                parts = Some((parsed.text_tokens, parsed.account_text_tokens));
                            }
                            content.text_tokens =
                                content.text_tokens.saturating_add(parsed.text_tokens);
                            content.part_images.extend(parsed.images);
                        }
                        "text" | "result" => {
                            let tok = map.next_value::<TokenizedOptStr>()?;
                            content.text_tokens = content.text_tokens.saturating_add(tok.tokens);
                            let field = if key == "text" {
                                &mut text
                            } else {
                                &mut result
                            };
                            *field = tok.present.then_some(tok.tokens);
                        }
                        "summary" => {
                            summary = map.next_value::<TokenizedOptStr>()?.tokens;
                        }
                        "snippet" => {
                            let tok = map.next_value::<TokenizedOptStr>()?;
                            content.snippet_tokens =
                                content.snippet_tokens.saturating_add(tok.tokens);
                        }
                        // Captured only as a fallback for non-hidden `role: "tool"` nodes;
                        // never read for `reasoning_recap` UI chrome on assistant nodes.
                        "content" => {
                            let tok = map.next_value::<TokenizedOptStr>()?;
                            content.raw_content_tokens =
                                content.raw_content_tokens.saturating_add(tok.tokens);
                        }
                        "thoughts" => {
                            let parsed = map.next_value::<LossyChatGptThoughts>()?;
                            thoughts = parsed.0;
                            content.thoughts_tokens = content
                                .thoughts_tokens
                                .saturating_add(parsed.0.unwrap_or(0));
                        }
                        _ => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                // If a nonempty parts list is unreadable, retry the conversation
                // instead of accepting an empty reply or a stale text mirror.
                if let Some((_, tokens)) = parts {
                    content.has_message_body = tokens.is_some();
                    content.account_text_tokens = tokens.unwrap_or(0);
                } else {
                    content.has_message_body = text.is_some() || result.is_some();
                    content.account_text_tokens = match content.content_type.as_deref() {
                        Some("thoughts") => thoughts.or(text).or(result).unwrap_or(0),
                        Some("code" | "execution_output") => text.unwrap_or(0),
                        Some("tether_quote" | "tether_browsing_display") => text
                            .unwrap_or(0)
                            .saturating_add(result.unwrap_or(0))
                            .saturating_add(summary),
                        _ => text.or(result).unwrap_or(0),
                    };
                }
                // Parts, structured thoughts and plain text can be three
                // representations of the same stopped reply.
                if content.content_type.as_deref() == Some("thoughts") {
                    if let Some((parts, _)) = parts {
                        content.text_tokens = parts;
                        content.thoughts_tokens = 0;
                    } else if content.thoughts_tokens > 0 {
                        content.text_tokens = 0;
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
    has_parts: bool,
    text_tokens: u64,
    account_text_tokens: Option<u64>,
    images: Vec<ChatGptImage>,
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
                    out.has_parts = true;
                    out.text_tokens = out.text_tokens.saturating_add(part.text_tokens);
                    if let Some(tokens) = part.account_text_tokens {
                        let sum = out.account_text_tokens.get_or_insert(0);
                        *sum = sum.saturating_add(tokens);
                    }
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
    account_text_tokens: Option<u64>,
    image: Option<ChatGptImage>,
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
                let tokens = estimate_tokens(v);
                Ok(LossyChatGptPart {
                    text_tokens: tokens,
                    account_text_tokens: Some(tokens),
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
                let mut has_pointer = false;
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
                                has_pointer = true;
                                img.outer.set_asset_pointer(&v);
                            }
                        }
                        "file_uuid" => {
                            if let Some(v) = map.next_value::<LossyOptString>()?.0 {
                                img.outer.set_file_uuid(&v);
                            }
                        }
                        "file_id" => {
                            if let Some(v) = map.next_value::<LossyOptString>()?.0 {
                                img.outer.set_file_id(&v);
                            }
                        }
                        "uuid" => {
                            if let Some(v) = map.next_value::<LossyOptString>()?.0 {
                                img.outer.set_uuid(&v);
                            }
                        }
                        "id" => {
                            if let Some(v) = map.next_value::<LossyOptString>()?.0 {
                                img.outer.set_id(&v);
                            }
                        }
                        "content_hash" => {
                            if let Some(v) = map.next_value::<LossyOptString>()?.0 {
                                img.outer.set_content_hash(&v);
                            }
                        }
                        "sha256" => {
                            if let Some(v) = map.next_value::<LossyOptString>()?.0 {
                                img.outer.set_sha256(&v);
                            }
                        }
                        "hash" => {
                            if let Some(v) = map.next_value::<LossyOptString>()?.0 {
                                img.outer.set_hash(&v);
                            }
                        }
                        "url" => {
                            if let Some(v) = map.next_value::<LossyOptString>()?.0 {
                                img.outer.set_url_or_data(&v);
                            }
                        }
                        "image_url" => {
                            if let Some(v) = map.next_value::<LossyImageUrlField>()?.0 {
                                img.outer.set_image_url_or_data(&v);
                            }
                        }
                        "source" => {
                            let src = map.next_value::<LossyImageSource>()?.0;
                            img.set_source(src);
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
                        _ => img.outer.read_alias_or_skip(&key, &mut map)?,
                    }
                }

                let legacy =
                    is_chatgpt_image_part_fields(content_type.as_deref(), part_type.as_deref());
                let kind = content_type.as_deref().unwrap_or_default();
                let account = matches!(kind, "image" | "image_asset_pointer")
                    || matches!(part_type.as_deref(), Some("image" | "image_url"))
                    || (has_pointer && (kind.is_empty() || kind.contains("image")));
                Ok(LossyChatGptPart {
                    text_tokens: if legacy {
                        0
                    } else {
                        text_tok.or(inner_content_tok).unwrap_or(0)
                    },
                    account_text_tokens: if account { Some(0) } else { text_tok },
                    image: (legacy || account).then_some(ChatGptImage {
                        image: img,
                        legacy,
                        account,
                    }),
                })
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

// An empty array still takes precedence over a text fallback.
struct LossyChatGptThoughts<const STRINGS_ONLY: bool = false>(Option<u64>);

impl<'de, const STRINGS_ONLY: bool> Deserialize<'de> for LossyChatGptThoughts<STRINGS_ONLY> {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct V<const STRINGS_ONLY: bool>;
        impl<'de, const STRINGS_ONLY: bool> Visitor<'de> for V<STRINGS_ONLY> {
            type Value = LossyChatGptThoughts<STRINGS_ONLY>;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("ChatGPT thoughts array")
            }
            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut tokens: u64 = 0;
                if STRINGS_ONLY {
                    while let Some(chunk) = seq.next_element::<TokenizedOptStr>()? {
                        tokens = tokens.saturating_add(chunk.tokens);
                    }
                } else {
                    while let Some(item) = seq.next_element::<LossyChatGptThoughtItem>()? {
                        tokens = tokens.saturating_add(item.0);
                    }
                }
                Ok(LossyChatGptThoughts(Some(tokens)))
            }
            fn visit_unit<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptThoughts(None))
            }
            fn visit_none<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptThoughts(None))
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptThoughts(None))
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptThoughts(None))
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptThoughts(None))
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptThoughts(None))
            }
            fn visit_str<E: de::Error>(self, _: &str) -> std::result::Result<Self::Value, E> {
                Ok(LossyChatGptThoughts(None))
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(LossyChatGptThoughts(None))
            }
        }
        deserializer.deserialize_any(V::<STRINGS_ONLY>)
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
                        "chunks" => {
                            let chunks = map.next_value::<LossyChatGptThoughts<true>>()?;
                            tokens = tokens.saturating_add(chunks.0.unwrap_or(0));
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
        match node.kind {
            ChatGptNodeKind::AssistantThoughts => {
                // Count `thoughts` tokens ONCE as output on their own node (no input,
                // no message, never a turn), so stopped replies never drop them and
                // A/B sibling replies never double-count them.
                if node.output_tokens == 0 {
                    continue;
                }
                let Some(day) = node.day.as_deref().or(conv_fallback_day.as_deref()) else {
                    continue;
                };
                let model = normalize_model(
                    non_empty_model(node.model.as_deref())
                        .or_else(|| non_empty_model(conv_default_model)),
                );
                let key = (day.to_string(), "chatgpt", model);
                buckets
                    .entry(key)
                    .or_default()
                    .record_thoughts(node.output_tokens);
            }
            ChatGptNodeKind::AssistantReply => {
                // Skip immediately preceding same-turn `thoughts` and `Ignored` nodes
                // (such as `reasoning_recap`) when walking ancestors so this reply does
                // not self-bill its own reasoning as input.
                let turn_output = node.output_tokens;
                if turn_output == 0 && node.image_count == 0 {
                    continue;
                }
                let Some(day) = node.day.as_deref().or(conv_fallback_day.as_deref()) else {
                    continue;
                };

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
                        ChatGptNodeKind::AssistantThoughts | ChatGptNodeKind::Ignored => {
                            turn_visited.insert(pid);
                            cursor = pnode.parent.as_deref();
                        }
                        ChatGptNodeKind::Context
                        | ChatGptNodeKind::AssistantReply
                        | ChatGptNodeKind::AssistantAttachment => {
                            break Some(pid);
                        }
                    }
                };

                let input = turn_input_start
                    .map(|start| {
                        chatgpt_chain_total(start, &turn_visited, &nodes, &mut chain_total)
                    })
                    .unwrap_or(0);
                let model = normalize_model(
                    non_empty_model(node.model.as_deref())
                        .or_else(|| non_empty_model(conv_default_model)),
                );
                let key = (day.to_string(), "chatgpt", model);
                buckets
                    .entry(key)
                    .or_default()
                    .record(input, turn_output, conv_idx);
            }
            ChatGptNodeKind::Context
            | ChatGptNodeKind::Ignored
            | ChatGptNodeKind::AssistantAttachment => continue,
        }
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
// DeepSeek export parser
// ---------------------------------------------------------------------------

fn legacy_step_input(ancestor: u64, steps: &[u64]) -> u64 {
    steps.iter().fold(ancestor, |total, prefix| {
        total.saturating_add(ancestor).saturating_add(*prefix)
    })
}

fn process_deepseek_conversation(
    nodes: BTreeMap<String, DeepSeekNode>,
    conv_default_model: Option<&str>,
    conv_fallback_day: Option<String>,
    conv_idx: usize,
    buckets: &mut BTreeMap<(String, &'static str, String), RowAcc>,
) {
    // `BTreeMap` iteration keeps results independent of map iteration order.
    let mut chain_total: HashMap<&str, u64> = HashMap::with_capacity(nodes.len());
    for (node_id, node) in &nodes {
        if node.kind != DeepSeekNodeKind::Assistant {
            continue;
        }
        // An explicit assistant turn with no text output still counts when it
        // carries attached context (`SEARCH`/file text) or images.
        if node.output_tokens == 0
            && node.image_count == 0
            && node.context_tokens == 0
            && node.steps.is_empty()
        {
            continue;
        }
        let Some(day) = node.day.as_deref().or(conv_fallback_day.as_deref()) else {
            continue;
        };
        let mut seed: HashSet<&str> = HashSet::new();
        seed.insert(node_id.as_str());
        let ancestor_input = node
            .parent
            .as_deref()
            .map(|start| deepseek_chain_total(start, &seed, &nodes, &mut chain_total))
            .unwrap_or(0);
        // Each `SEARCH` fragment ends a step, so `k` searches contribute
        // `k + 1` inputs: `(k + 1) * ancestors + sum of in-message prefixes`.
        let total_input = legacy_step_input(ancestor_input, &node.steps);
        let model = normalize_model(
            non_empty_model(node.model.as_deref()).or_else(|| non_empty_model(conv_default_model)),
        );
        let key = (day.to_string(), "deepseek", model);
        buckets
            .entry(key)
            .or_default()
            .record(total_input, node.output_tokens, conv_idx);
    }
}

fn deepseek_chain_total<'a>(
    start: &'a str,
    seed_visited: &HashSet<&'a str>,
    nodes: &'a BTreeMap<String, DeepSeekNode>,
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
        let contribution = nodes.get(id).map_or(0, DeepSeekNode::ancestor_contribution);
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
    attachment_tokens: u64,
    uuid: Option<String>,
    parent_uuid: Option<String>,
    is_assistant: bool,
    prompt: bool,
    counts_as_ancestor: bool,
    /// Tokens written by the model (text, thinking, tool_use; never tool_result).
    output_tokens: u64,
    /// Total text tokens of this message as context for subsequent messages (includes tool_result).
    context_tokens: u64,
    /// Positions of tool results within this message, in tokens.
    steps: Vec<u64>,
    image_count: u64,
    day: Option<String>,
    model: Option<String>,
}

impl ClaudeMessageSummary {
    fn is_reply(&self) -> bool {
        self.is_assistant
            && (self.output_tokens > 0 || self.image_count > 0 || !self.steps.is_empty())
    }

    fn ancestor_contribution(&self) -> u64 {
        if !self.counts_as_ancestor {
            return 0;
        }
        self.context_tokens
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
                            model = map
                                .next_value::<LossyOptString>()?
                                .0
                                .filter(|s| !s.trim().is_empty());
                        }
                        "text" => {
                            let tok = map.next_value::<TokenizedOptStr>()?;
                            top_text_tokens = tok.tokens;
                        }
                        "content" => {
                            let parsed = map.next_value::<LossyClaudeContentBlocks>()?;
                            content_blocks.extend_from(parsed);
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

                let prompt = matches!(
                    sender.as_deref(),
                    Some("human" | "user" | "tool" | "tool_result")
                );
                let (output_tokens, context_tokens, steps, image_count) = if is_system {
                    let text = if content_blocks.context_tokens > 0 {
                        content_blocks.context_tokens
                    } else {
                        top_text_tokens
                    };
                    (0, text, Vec::new(), 0)
                } else {
                    // Claude exports often carry both `content[]` and a flattened `text` mirror.
                    // Fall back to top-level `text` whenever `content[]` produced no text/tool
                    // tokens (e.g. `content[]` was absent, empty, or held only images).
                    let has_text_content =
                        content_blocks.context_tokens > 0 || content_blocks.output_tokens > 0;
                    let (body_output, body_context) = if !has_text_content {
                        (top_text_tokens, top_text_tokens)
                    } else {
                        (content_blocks.output_tokens, content_blocks.context_tokens)
                    };
                    let total_context = body_context
                        .saturating_add(attachments.text_tokens)
                        .saturating_add(files.text_tokens);
                    let total_images = count_message_images(&[
                        &content_blocks.images,
                        &attachments.images,
                        &files.images,
                    ]);
                    (
                        body_output,
                        total_context,
                        content_blocks.steps,
                        total_images,
                    )
                };

                let reply_images = image_count.saturating_sub(content_blocks.tool_images);
                Ok(LossyClaudeMessage(Some(ClaudeMessageSummary {
                    attachment_tokens: attachment_tokens(
                        attachments.text_tokens.saturating_add(files.text_tokens),
                        reply_images,
                    ),
                    uuid,
                    parent_uuid,
                    is_assistant,
                    counts_as_ancestor,
                    output_tokens,
                    context_tokens,
                    prompt,
                    steps,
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
    tool_images: u64,
    output_tokens: u64,
    context_tokens: u64,
    steps: Vec<u64>,
    running_step_context: u64,
    images: Vec<ImageRef>,
}

impl LossyClaudeContentBlocks {
    fn extend_from(&mut self, other: Self) {
        self.tool_images += other.tool_images;
        let prev_running = self.running_step_context;
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
        self.context_tokens = self.context_tokens.saturating_add(other.context_tokens);
        self.steps.extend(
            other
                .steps
                .into_iter()
                .map(|n| prev_running.saturating_add(n)),
        );
        self.running_step_context = self
            .running_step_context
            .saturating_add(other.running_step_context);
        self.images.extend(other.images);
    }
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
                let mut seen_image_ids: HashSet<String> = HashSet::new();
                while let Some(block) = seq.next_element::<LossyClaudeContentBlock>()? {
                    out.output_tokens = out.output_tokens.saturating_add(block.output_tokens);
                    out.context_tokens = out.context_tokens.saturating_add(block.context_tokens);
                    out.running_step_context = out
                        .running_step_context
                        .saturating_add(block.context_tokens);
                    for img in block.images {
                        let is_new_image = match img.canonical_identity() {
                            Some(id) => seen_image_ids.insert(id),
                            None => true,
                        };
                        if is_new_image {
                            if block.is_tool_result {
                                out.tool_images += 1;
                            }
                            out.running_step_context =
                                out.running_step_context.saturating_add(IMAGE_INPUT_TOKENS);
                        }
                        out.images.push(img);
                    }
                    if block.is_tool_result {
                        out.steps.push(out.running_step_context);
                    }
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
    output_tokens: u64,
    context_tokens: u64,
    is_tool_result: bool,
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
                let tokens = estimate_tokens(v);
                Ok(LossyClaudeContentBlock {
                    output_tokens: tokens,
                    context_tokens: tokens,
                    is_tool_result: false,
                    images: Vec::new(),
                })
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut block_type: Option<String> = None;
                let mut text_tok: u64 = 0;
                let mut snippet_tok: u64 = 0;
                let mut thinking_tok: Option<u64> = None;
                let mut name_tok: u64 = 0;
                let mut message_tok: u64 = 0;
                let mut input_tok: u64 = 0;
                let mut sub_content = LossyClaudeToolResultContent::default();
                let mut resource_content = LossyClaudeToolResultContent::default();
                let mut img = ImageRef::default();

                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "type" => {
                            block_type = map.next_value::<LossyOptString>()?.0;
                        }
                        "text" => {
                            text_tok = map.next_value::<TokenizedOptStr>()?.tokens;
                        }
                        "snippet" => {
                            snippet_tok = map.next_value::<TokenizedOptStr>()?.tokens;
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
                        "resource" => {
                            resource_content = map.next_value::<LossyClaudeToolResultContent>()?;
                        }
                        "file_uuid" => {
                            if let Some(v) = map.next_value::<LossyOptString>()?.0 {
                                img.outer.set_file_uuid(&v);
                            }
                        }
                        "file_id" => {
                            if let Some(v) = map.next_value::<LossyOptString>()?.0 {
                                img.outer.set_file_id(&v);
                            }
                        }
                        "uuid" => {
                            if let Some(v) = map.next_value::<LossyOptString>()?.0 {
                                img.outer.set_uuid(&v);
                            }
                        }
                        "id" => {
                            if let Some(v) = map.next_value::<LossyOptString>()?.0 {
                                img.outer.set_id(&v);
                            }
                        }
                        "asset_pointer" => {
                            if let Some(v) = map.next_value::<LossyOptString>()?.0 {
                                img.outer.set_asset_pointer(&v);
                            }
                        }
                        "content_hash" => {
                            if let Some(v) = map.next_value::<LossyOptString>()?.0 {
                                img.outer.set_content_hash(&v);
                            }
                        }
                        "sha256" => {
                            if let Some(v) = map.next_value::<LossyOptString>()?.0 {
                                img.outer.set_sha256(&v);
                            }
                        }
                        "hash" => {
                            if let Some(v) = map.next_value::<LossyOptString>()?.0 {
                                img.outer.set_hash(&v);
                            }
                        }
                        "url" => {
                            if let Some(v) = map.next_value::<LossyOptString>()?.0 {
                                img.outer.set_url_or_data(&v);
                            }
                        }
                        "image_url" => {
                            if let Some(v) = map.next_value::<LossyImageUrlField>()?.0 {
                                img.outer.set_image_url_or_data(&v);
                            }
                        }
                        "source" => {
                            let src = map.next_value::<LossyImageSource>()?.0;
                            img.set_source(src);
                        }
                        _ => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }

                let mut out = LossyClaudeContentBlock::default();
                let ty = block_type
                    .as_deref()
                    .map(str::trim)
                    .unwrap_or("")
                    .to_ascii_lowercase();
                match ty.as_str() {
                    "text" => {
                        out.output_tokens = text_tok;
                        out.context_tokens = text_tok;
                    }
                    "thinking" => {
                        let tok = thinking_tok.unwrap_or(text_tok);
                        out.output_tokens = tok;
                        out.context_tokens = tok;
                    }
                    t if t == "tool_use" || t.ends_with("_tool_use") => {
                        let tok = name_tok
                            .saturating_add(input_tok)
                            .saturating_add(message_tok)
                            .saturating_add(text_tok);
                        out.output_tokens = tok;
                        out.context_tokens = tok;
                    }
                    t if t == "tool_result" || t.ends_with("_tool_result") => {
                        // Tool results are context read by the model, never model output.
                        out.output_tokens = 0;
                        out.context_tokens = sub_content
                            .text_tokens
                            .saturating_add(resource_content.text_tokens)
                            .saturating_add(text_tok);
                        if out.context_tokens == 0 && snippet_tok > 0 {
                            out.context_tokens = snippet_tok;
                        }
                        out.is_tool_result = true;
                        out.images = sub_content.images;
                        out.images.extend(resource_content.images);
                    }
                    "image" | "image_url" => {
                        out.images.push(img);
                    }
                    "knowledge" | "resource" => {
                        // Retrieved knowledge/resource sub-blocks are context, never model output.
                        out.output_tokens = 0;
                        out.context_tokens = sub_content
                            .text_tokens
                            .saturating_add(resource_content.text_tokens)
                            .saturating_add(text_tok);
                        if out.context_tokens == 0 && snippet_tok > 0 {
                            out.context_tokens = snippet_tok;
                        }
                        out.images = sub_content.images;
                        out.images.extend(resource_content.images);
                    }
                    _ => {
                        out.output_tokens = text_tok;
                        out.context_tokens = if text_tok > 0 {
                            text_tok
                        } else if sub_content.text_tokens > 0 || resource_content.text_tokens > 0 {
                            sub_content
                                .text_tokens
                                .saturating_add(resource_content.text_tokens)
                        } else {
                            snippet_tok
                        };
                        out.images = sub_content.images;
                        out.images.extend(resource_content.images);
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
                    out.text_tokens = out.text_tokens.saturating_add(block.context_tokens);
                    out.images.extend(block.images);
                }
                Ok(out)
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut out = LossyClaudeToolResultContent::default();
                let mut snippet_tok: u64 = 0;
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "text" | "stdout" | "stderr" => {
                            out.text_tokens = out
                                .text_tokens
                                .saturating_add(map.next_value::<TokenizedOptStr>()?.tokens);
                        }
                        "snippet" => {
                            snippet_tok = snippet_tok
                                .saturating_add(map.next_value::<TokenizedOptStr>()?.tokens);
                        }
                        "content" | "resource" => {
                            let nested = map.next_value::<LossyClaudeToolResultContent>()?;
                            out.text_tokens = out.text_tokens.saturating_add(nested.text_tokens);
                            out.images.extend(nested.images);
                        }
                        _ => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                if out.text_tokens == 0 && snippet_tok > 0 {
                    out.text_tokens = snippet_tok;
                }
                Ok(out)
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
                        "file_uuid" => {
                            if let Some(v) = map.next_value::<LossyOptString>()?.0 {
                                img.outer.set_file_uuid(&v);
                            }
                        }
                        "file_id" => {
                            if let Some(v) = map.next_value::<LossyOptString>()?.0 {
                                img.outer.set_file_id(&v);
                            }
                        }
                        "uuid" => {
                            if let Some(v) = map.next_value::<LossyOptString>()?.0 {
                                img.outer.set_uuid(&v);
                            }
                        }
                        "id" => {
                            if let Some(v) = map.next_value::<LossyOptString>()?.0 {
                                img.outer.set_id(&v);
                            }
                        }
                        "asset_pointer" => {
                            if let Some(v) = map.next_value::<LossyOptString>()?.0 {
                                img.outer.set_asset_pointer(&v);
                            }
                        }
                        "content_hash" => {
                            if let Some(v) = map.next_value::<LossyOptString>()?.0 {
                                img.outer.set_content_hash(&v);
                            }
                        }
                        "sha256" => {
                            if let Some(v) = map.next_value::<LossyOptString>()?.0 {
                                img.outer.set_sha256(&v);
                            }
                        }
                        "hash" => {
                            if let Some(v) = map.next_value::<LossyOptString>()?.0 {
                                img.outer.set_hash(&v);
                            }
                        }
                        "url" => {
                            if let Some(v) = map.next_value::<LossyOptString>()?.0 {
                                img.outer.set_url_or_data(&v);
                            }
                        }
                        "image_url" => {
                            if let Some(v) = map.next_value::<LossyImageUrlField>()?.0 {
                                img.outer.set_image_url_or_data(&v);
                            }
                        }
                        "source" => {
                            let src = map.next_value::<LossyImageSource>()?.0;
                            img.set_source(src);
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

fn claude_parents(messages: &[ClaudeMessageSummary]) -> Vec<Option<usize>> {
    let mut uuid_to_idx: HashMap<&str, usize> = HashMap::with_capacity(messages.len());
    for (idx, msg) in messages.iter().enumerate() {
        if let Some(id) = msg.uuid.as_deref() {
            uuid_to_idx.insert(id, idx);
        }
    }

    // Use parent pointers when at least one message references any message's
    // UUID in this conversation (including a one-node self-cycle); otherwise
    // treat `chat_messages` as a linear chain.
    let use_tree = messages.iter().any(|msg| {
        msg.parent_uuid
            .as_deref()
            .is_some_and(|parent| uuid_to_idx.contains_key(parent))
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

    parents
}

fn process_claude_conversation(
    messages: Vec<ClaudeMessageSummary>,
    conv_model: Option<&str>,
    conv_fallback_day: Option<String>,
    conv_idx: usize,
    buckets: &mut BTreeMap<(String, &'static str, String), RowAcc>,
) {
    let parents = claude_parents(&messages);
    let mut memo: Vec<Option<u64>> = vec![None; messages.len()];
    for (idx, msg) in messages.iter().enumerate() {
        if !msg.is_reply() {
            continue;
        }
        let Some(day) = msg.day.as_deref().or(conv_fallback_day.as_deref()) else {
            continue;
        };
        let ancestor_input = parents[idx]
            .map(|parent_idx| claude_chain_total(idx, parent_idx, &messages, &parents, &mut memo))
            .unwrap_or(0);
        // Each `tool_result` ends a step; k tool steps contribute k+1 inputs:
        // sum_{i=0..k} (ancestor_input + P_i) = (k + 1) * ancestor_input + sum_{i=1..k} P_i.
        let total_input = legacy_step_input(ancestor_input, &msg.steps);
        let model = normalize_model(
            non_empty_model(msg.model.as_deref()).or_else(|| non_empty_model(conv_model)),
        );
        let key = (day.to_string(), "claude", model);
        buckets
            .entry(key)
            .or_default()
            .record(total_input, msg.output_tokens, conv_idx);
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

// ---------------------------------------------------------------------------
// Grok export parser
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GrokNodeKind {
    Assistant,
    Context,
    Ignored,
}

struct GrokNode {
    attachment_tokens: u64,
    prompt: bool,
    steps: Vec<u64>,
    // Replace the legacy top-level result with the union of account mirrors.
    legacy_result_tokens: u64,
    result_tokens: u64,
    id: String,
    parent: Option<String>,
    kind: GrokNodeKind,
    /// Tokens written by the model (message + thinking trace + tool-call inputs).
    output_tokens: u64,
    /// Text tokens contributed as context for subsequent turns on this branch.
    context_tokens: u64,
    image_count: u64,
    day: Option<String>,
    model: Option<String>,
    sort_secs: Option<i64>,
    file_index: usize,
}

impl GrokNode {
    fn ancestor_contribution(&self) -> u64 {
        if self.kind == GrokNodeKind::Ignored {
            return 0;
        }
        self.context_tokens
            .saturating_add(self.image_count.saturating_mul(IMAGE_INPUT_TOKENS))
    }
}

#[derive(Default)]
struct GrokConversation {
    nodes: Vec<GrokNode>,
    fallback_day: Option<String>,
    model: Option<String>,
}

#[derive(Default)]
struct GrokResponseBuilder {
    calls: Vec<estimator::ToolPart>,
    searches: Vec<estimator::ToolPart>,
    top_results: Vec<estimator::ToolPart>,
    alternate_results: Vec<estimator::ToolPart>,
    response_results: Vec<estimator::ToolPart>,
    step_results: Vec<estimator::ToolPart>,
    legacy_result_tokens: u64,
    id: Option<String>,
    parent: Option<String>,
    sender: Option<String>,
    message_tokens: Option<u64>,
    fallback_text_tokens: Option<u64>,
    thinking_tokens: u64,
    web_tokens: u64,
    tool_call_tokens: u64,
    files_text_tokens: u64,
    files_images: Vec<ImageRef>,
    day: Option<String>,
    sort_secs: Option<i64>,
    model: Option<String>,
}

impl GrokResponseBuilder {
    fn build(self, fallback_id: String, file_index: usize) -> GrokNode {
        let id = self
            .id
            .filter(|value| !value.trim().is_empty())
            .unwrap_or(fallback_id);
        let sender = self
            .sender
            .as_deref()
            .map(|value| value.trim().to_ascii_lowercase());
        let message_tokens = self
            .message_tokens
            .or(self.fallback_text_tokens)
            .unwrap_or(0);
        let image_count = count_message_images(&[self.files_images.as_slice()]);
        let is_system = matches!(sender.as_deref(), Some("system" | "developer"));
        let is_tool_sender = matches!(
            sender.as_deref(),
            Some(
                "tool"
                    | "web"
                    | "search"
                    | "function"
                    | "browser"
                    | "tool_result"
                    | "web_search"
                    | "search_result"
            )
        );
        let is_assistant_sender = matches!(
            sender.as_deref(),
            Some("assistant" | "assist" | "ai" | "model" | "grok" | "bot")
        );
        let is_user_sender = matches!(sender.as_deref(), Some("human" | "user"));
        // Unknown or missing senders only become turns when a thinking trace
        // marks them as model output; otherwise they are branch context.
        let is_assistant = !is_system
            && !is_tool_sender
            && (is_assistant_sender || (!is_user_sender && self.thinking_tokens > 0));
        if is_system {
            return GrokNode {
                attachment_tokens: 0,
                id,
                parent: self.parent,
                kind: GrokNodeKind::Ignored,
                prompt: false,
                steps: Vec::new(),
                legacy_result_tokens: 0,
                result_tokens: 0,
                output_tokens: 0,
                context_tokens: message_tokens,
                image_count: 0,
                day: self.day,
                model: self.model,
                sort_secs: self.sort_secs,
                file_index,
            };
        }
        let tools = estimator::merge_results([
            self.step_results,
            self.top_results,
            self.alternate_results,
            self.response_results,
        ]);
        let result_tokens = tools.iter().map(|part| part.tokens).sum();
        let mut results = self.searches;
        results.extend(tools);
        if is_assistant {
            let output_tokens = message_tokens
                .saturating_add(self.thinking_tokens)
                .saturating_add(self.tool_call_tokens);
            let context_tokens = output_tokens
                .saturating_add(self.web_tokens)
                .saturating_add(self.files_text_tokens);
            GrokNode {
                id,
                parent: self.parent,
                kind: GrokNodeKind::Assistant,
                attachment_tokens: attachment_tokens(self.files_text_tokens, image_count),
                prompt: false,
                steps: estimator::grok_steps(&self.calls, &results),
                legacy_result_tokens: self.legacy_result_tokens,
                result_tokens,
                output_tokens,
                context_tokens,
                image_count,
                day: self.day,
                model: self.model,
                sort_secs: self.sort_secs,
                file_index,
            }
        } else {
            let context_tokens = message_tokens
                .saturating_add(self.thinking_tokens)
                .saturating_add(self.web_tokens)
                .saturating_add(self.files_text_tokens);
            let kind = if context_tokens == 0 && image_count == 0 {
                GrokNodeKind::Ignored
            } else {
                GrokNodeKind::Context
            };
            GrokNode {
                id,
                parent: self.parent,
                kind,
                attachment_tokens: 0,
                prompt: is_tool_sender || is_user_sender,
                steps: Vec::new(),
                legacy_result_tokens: self.legacy_result_tokens,
                result_tokens,
                output_tokens: 0,
                context_tokens,
                image_count,
                day: self.day,
                model: self.model,
                sort_secs: self.sort_secs,
                file_index,
            }
        }
    }
}

struct LossyGrokAuthor(Option<String>);

impl<'de> Deserialize<'de> for LossyGrokAuthor {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = LossyGrokAuthor;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("Grok author string or object")
            }
            fn visit_str<E: de::Error>(self, v: &str) -> std::result::Result<Self::Value, E> {
                Ok(LossyGrokAuthor(Some(v.to_string())))
            }
            fn visit_string<E: de::Error>(self, v: String) -> std::result::Result<Self::Value, E> {
                Ok(LossyGrokAuthor(Some(v)))
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut role: Option<String> = None;
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "role" | "sender" | "name" if role.is_none() => {
                            role = map.next_value::<LossyOptString>()?.0;
                        }
                        "role" | "sender" | "name" => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                        _ => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(LossyGrokAuthor(role))
            }
            fn visit_unit<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyGrokAuthor(None))
            }
            fn visit_none<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyGrokAuthor(None))
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> std::result::Result<Self::Value, E> {
                Ok(LossyGrokAuthor(None))
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> std::result::Result<Self::Value, E> {
                Ok(LossyGrokAuthor(None))
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> std::result::Result<Self::Value, E> {
                Ok(LossyGrokAuthor(None))
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> std::result::Result<Self::Value, E> {
                Ok(LossyGrokAuthor(None))
            }
            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(LossyGrokAuthor(None))
            }
        }
        deserializer.deserialize_any(V)
    }
}

fn grok_cards_tokens(value: &Value) -> u64 {
    match value {
        Value::Array(items) => items.iter().map(grok_cards_tokens).sum(),
        Value::String(text) => {
            let trimmed = text.trim();
            if (trimmed.starts_with('{') || trimmed.starts_with('['))
                && let Ok(parsed) = serde_json::from_str::<Value>(trimmed)
            {
                estimate_nested_text_tokens(&parsed)
            } else {
                estimate_tokens(text)
            }
        }
        Value::Object(_) => estimate_nested_text_tokens(value),
        _ => 0,
    }
}

struct LossyGrokCards(u64);

impl<'de> Deserialize<'de> for LossyGrokCards {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = Value::deserialize(deserializer)?;
        Ok(LossyGrokCards(grok_cards_tokens(&value)))
    }
}

struct LossyGrokResponse(GrokResponseBuilder);

impl<'de> Deserialize<'de> for LossyGrokResponse {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = LossyGrokResponse;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("Grok response object")
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut builder = GrokResponseBuilder::default();
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "response" => {
                            builder = map.next_value::<LossyGrokResponse>()?.0;
                        }
                        "_id" | "id" | "responseId" | "response_id" => {
                            builder.id = map.next_value::<LossyIdString>()?.0;
                        }
                        "parent_response_id" | "parentResponseId" | "parent_id" | "parentId"
                        | "parent" => {
                            builder.parent = map
                                .next_value::<LossyIdString>()?
                                .0
                                .filter(|value| !value.is_empty());
                        }
                        "sender" | "role" => {
                            builder.sender = map.next_value::<LossyOptString>()?.0;
                        }
                        "author" => {
                            if builder.sender.is_none() {
                                builder.sender = map.next_value::<LossyGrokAuthor>()?.0;
                            } else {
                                let _ = map.next_value::<IgnoredAny>()?;
                            }
                        }
                        "message" => {
                            builder.message_tokens = Some(map.next_value::<NestedTextTokens>()?.0);
                        }
                        "text" | "content" => {
                            if builder.fallback_text_tokens.is_none() {
                                builder.fallback_text_tokens =
                                    Some(map.next_value::<NestedTextTokens>()?.0);
                            } else {
                                let _ = map.next_value::<IgnoredAny>()?;
                            }
                        }
                        "model" => {
                            builder.model = map
                                .next_value::<LossyOptString>()?
                                .0
                                .filter(|value| !value.trim().is_empty());
                        }
                        "create_time" | "createTime" | "created_at" | "createdAt" | "timestamp"
                        | "inserted_at" => {
                            if builder.day.is_none() && builder.sort_secs.is_none() {
                                let ts = map.next_value::<LossyGrokTimestamp>()?.0;
                                builder.day = ts.day;
                                builder.sort_secs = ts.sort_secs;
                            } else {
                                let _ = map.next_value::<IgnoredAny>()?;
                            }
                        }
                        "thinking_trace" | "thinking" | "reasoning" | "thoughts"
                        | "reasoning_content" => {
                            builder.thinking_tokens = builder
                                .thinking_tokens
                                .saturating_add(map.next_value::<NestedTextTokens>()?.0);
                        }
                        "file_attachments" | "attachments" | "files" => {
                            let parsed = map.next_value::<LossyExportFiles>()?;
                            builder.files_text_tokens =
                                builder.files_text_tokens.saturating_add(parsed.text_tokens);
                            builder.files_images.extend(parsed.images);
                        }
                        "card_attachments_json" | "card_attachments" | "cards" => {
                            builder.web_tokens = builder
                                .web_tokens
                                .saturating_add(map.next_value::<LossyGrokCards>()?.0);
                        }
                        "toolResults" | "toolResult" => {
                            let value = map.next_value::<Value>()?;
                            estimator::append_steps(&mut builder.alternate_results, &value);
                        }
                        "toolResponses" | "tool_responses" => {
                            let value = map.next_value::<Value>()?;
                            if builder.response_results.is_empty() {
                                estimator::append_steps(&mut builder.response_results, &value);
                            }
                        }
                        "steps" => {
                            let value = map.next_value::<Value>()?;
                            if let Some(steps) = value.as_array() {
                                for step in steps {
                                    if let Some(results) = step
                                        .get("toolUsageResults")
                                        .or_else(|| step.get("tool_usage_results"))
                                    {
                                        estimator::append_steps(&mut builder.step_results, results);
                                    }
                                }
                            }
                        }
                        "tool_results" | "tool_result" | "web_results" | "search_results"
                        | "results" | "web_search_results" => {
                            let value = map.next_value::<Value>()?;
                            let n = estimate_nested_text_tokens(&value);
                            builder.web_tokens = builder.web_tokens.saturating_add(n);
                            if matches!(key.as_str(), "tool_results" | "tool_result") {
                                builder.legacy_result_tokens += n;
                                estimator::append_steps(&mut builder.top_results, &value);
                            } else if n > 0 {
                                // A search may return many hits in one result set.
                                builder.searches.push(estimator::ToolPart::anonymous(n));
                            }
                        }
                        "tool_calls" | "toolCalls" | "tool_call" | "function_call" => {
                            let value = map.next_value::<Value>()?;
                            builder.tool_call_tokens = builder
                                .tool_call_tokens
                                .saturating_add(estimate_nested_text_tokens(&value));
                            estimator::append_steps(&mut builder.calls, &value);
                        }
                        _ => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(LossyGrokResponse(builder))
            }
            fn visit_unit<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyGrokResponse(GrokResponseBuilder::default()))
            }
            fn visit_none<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyGrokResponse(GrokResponseBuilder::default()))
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> std::result::Result<Self::Value, E> {
                Ok(LossyGrokResponse(GrokResponseBuilder::default()))
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> std::result::Result<Self::Value, E> {
                Ok(LossyGrokResponse(GrokResponseBuilder::default()))
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> std::result::Result<Self::Value, E> {
                Ok(LossyGrokResponse(GrokResponseBuilder::default()))
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> std::result::Result<Self::Value, E> {
                Ok(LossyGrokResponse(GrokResponseBuilder::default()))
            }
            fn visit_str<E: de::Error>(self, _: &str) -> std::result::Result<Self::Value, E> {
                Ok(LossyGrokResponse(GrokResponseBuilder::default()))
            }
            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(LossyGrokResponse(GrokResponseBuilder::default()))
            }
        }
        deserializer.deserialize_any(V)
    }
}

struct LossyGrokResponses(Vec<GrokNode>);

impl<'de> Deserialize<'de> for LossyGrokResponses {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = LossyGrokResponses;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("Grok responses array")
            }
            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut nodes = Vec::new();
                let mut index: usize = 0;
                while let Some(response) = seq.next_element::<LossyGrokResponse>()? {
                    nodes.push(response.0.build(format!("__grok_{index}"), index));
                    index += 1;
                }
                Ok(LossyGrokResponses(nodes))
            }
            fn visit_unit<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyGrokResponses(Vec::new()))
            }
            fn visit_none<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyGrokResponses(Vec::new()))
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> std::result::Result<Self::Value, E> {
                Ok(LossyGrokResponses(Vec::new()))
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> std::result::Result<Self::Value, E> {
                Ok(LossyGrokResponses(Vec::new()))
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> std::result::Result<Self::Value, E> {
                Ok(LossyGrokResponses(Vec::new()))
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> std::result::Result<Self::Value, E> {
                Ok(LossyGrokResponses(Vec::new()))
            }
            fn visit_str<E: de::Error>(self, _: &str) -> std::result::Result<Self::Value, E> {
                Ok(LossyGrokResponses(Vec::new()))
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(LossyGrokResponses(Vec::new()))
            }
        }
        deserializer.deserialize_any(V)
    }
}

struct LossyGrokConversationMeta(Option<String>);

impl<'de> Deserialize<'de> for LossyGrokConversationMeta {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = LossyGrokConversationMeta;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("Grok conversation metadata object")
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut day: Option<String> = None;
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "create_time" | "created_at" | "createTime" | "inserted_at"
                        | "updated_at"
                            if day.is_none() =>
                        {
                            day = map.next_value::<LossyGrokDay>()?.0;
                        }
                        "create_time" | "created_at" | "createTime" | "inserted_at"
                        | "updated_at" => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                        _ => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(LossyGrokConversationMeta(day))
            }
            fn visit_unit<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyGrokConversationMeta(None))
            }
            fn visit_none<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyGrokConversationMeta(None))
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> std::result::Result<Self::Value, E> {
                Ok(LossyGrokConversationMeta(None))
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> std::result::Result<Self::Value, E> {
                Ok(LossyGrokConversationMeta(None))
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> std::result::Result<Self::Value, E> {
                Ok(LossyGrokConversationMeta(None))
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> std::result::Result<Self::Value, E> {
                Ok(LossyGrokConversationMeta(None))
            }
            fn visit_str<E: de::Error>(self, _: &str) -> std::result::Result<Self::Value, E> {
                Ok(LossyGrokConversationMeta(None))
            }
            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(LossyGrokConversationMeta(None))
            }
        }
        deserializer.deserialize_any(V)
    }
}

struct LossyGrokConversation(GrokConversation);

impl<'de> Deserialize<'de> for LossyGrokConversation {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = LossyGrokConversation;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("Grok conversation object")
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut conversation = GrokConversation::default();
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "model" => conversation.model = map.next_value::<LossyOptString>()?.0,
                        "conversation" => {
                            let day = map.next_value::<LossyGrokConversationMeta>()?.0;
                            if conversation.fallback_day.is_none() {
                                conversation.fallback_day = day;
                            }
                        }
                        "responses" => {
                            conversation.nodes = map.next_value::<LossyGrokResponses>()?.0;
                        }
                        "create_time" | "created_at" | "createTime" | "inserted_at"
                            if conversation.fallback_day.is_none() =>
                        {
                            conversation.fallback_day = map.next_value::<LossyGrokDay>()?.0;
                        }
                        "create_time" | "created_at" | "createTime" | "inserted_at" => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                        _ => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(LossyGrokConversation(conversation))
            }
            fn visit_unit<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyGrokConversation(GrokConversation::default()))
            }
            fn visit_none<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyGrokConversation(GrokConversation::default()))
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> std::result::Result<Self::Value, E> {
                Ok(LossyGrokConversation(GrokConversation::default()))
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> std::result::Result<Self::Value, E> {
                Ok(LossyGrokConversation(GrokConversation::default()))
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> std::result::Result<Self::Value, E> {
                Ok(LossyGrokConversation(GrokConversation::default()))
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> std::result::Result<Self::Value, E> {
                Ok(LossyGrokConversation(GrokConversation::default()))
            }
            fn visit_str<E: de::Error>(self, _: &str) -> std::result::Result<Self::Value, E> {
                Ok(LossyGrokConversation(GrokConversation::default()))
            }
            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(LossyGrokConversation(GrokConversation::default()))
            }
        }
        deserializer.deserialize_any(V)
    }
}

struct LossyGrokConversationList(Vec<GrokConversation>);

impl<'de> Deserialize<'de> for LossyGrokConversationList {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = LossyGrokConversationList;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("Grok conversations array")
            }
            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut conversations = Vec::new();
                while let Some(conversation) = seq.next_element::<LossyGrokConversation>()? {
                    conversations.push(conversation.0);
                }
                Ok(LossyGrokConversationList(conversations))
            }
            fn visit_unit<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyGrokConversationList(Vec::new()))
            }
            fn visit_none<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(LossyGrokConversationList(Vec::new()))
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> std::result::Result<Self::Value, E> {
                Ok(LossyGrokConversationList(Vec::new()))
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> std::result::Result<Self::Value, E> {
                Ok(LossyGrokConversationList(Vec::new()))
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> std::result::Result<Self::Value, E> {
                Ok(LossyGrokConversationList(Vec::new()))
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> std::result::Result<Self::Value, E> {
                Ok(LossyGrokConversationList(Vec::new()))
            }
            fn visit_str<E: de::Error>(self, _: &str) -> std::result::Result<Self::Value, E> {
                Ok(LossyGrokConversationList(Vec::new()))
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(LossyGrokConversationList(Vec::new()))
            }
        }
        deserializer.deserialize_any(V)
    }
}

fn process_grok_conversation(
    responses: Vec<GrokNode>,
    conv_fallback_day: Option<String>,
    conv_idx: usize,
    buckets: &mut BTreeMap<(String, &'static str, String), RowAcc>,
) {
    let mut nodes: BTreeMap<String, GrokNode> = BTreeMap::new();
    for node in responses {
        nodes.insert(node.id.clone(), node);
    }
    // Use parent pointers when at least one `parent_response_id` resolves to
    // a response in this conversation; otherwise treat response order (by
    // time, then file order) as a linear chain, like the Claude fallback.
    let use_tree = nodes.values().any(|node| {
        node.parent
            .as_deref()
            .is_some_and(|parent| nodes.contains_key(parent))
    });
    if !use_tree {
        let mut ordered: Vec<&GrokNode> = nodes.values().collect();
        ordered.sort_by(|a, b| {
            a.sort_secs
                .cmp(&b.sort_secs)
                .then_with(|| a.file_index.cmp(&b.file_index))
        });
        let mut prefix_input: u64 = 0;
        for node in ordered {
            if node.kind == GrokNodeKind::Assistant {
                // An explicit assistant turn with no text output still counts
                // when it carries attached context (cards/web/tool/file
                // text) or images.
                let is_empty_turn =
                    node.output_tokens == 0 && node.image_count == 0 && node.context_tokens == 0;
                if !is_empty_turn
                    && let Some(day) = node.day.as_deref().or(conv_fallback_day.as_deref())
                {
                    let model = normalize_model(non_empty_model(node.model.as_deref()));
                    let key = (day.to_string(), "grok", model);
                    buckets.entry(key).or_default().record(
                        prefix_input,
                        node.output_tokens,
                        conv_idx,
                    );
                }
            }
            prefix_input = prefix_input.saturating_add(node.ancestor_contribution());
        }
        return;
    }
    // `BTreeMap` iteration keeps results independent of map iteration order.
    let mut chain_total: HashMap<&str, u64> = HashMap::with_capacity(nodes.len());
    for (node_id, node) in &nodes {
        if node.kind != GrokNodeKind::Assistant {
            continue;
        }
        if node.output_tokens == 0 && node.image_count == 0 && node.context_tokens == 0 {
            continue;
        }
        let Some(day) = node.day.as_deref().or(conv_fallback_day.as_deref()) else {
            continue;
        };
        let mut seed: HashSet<&str> = HashSet::new();
        seed.insert(node_id.as_str());
        let input = node
            .parent
            .as_deref()
            .map(|start| grok_chain_total(start, &seed, &nodes, &mut chain_total))
            .unwrap_or(0);
        let model = normalize_model(non_empty_model(node.model.as_deref()));
        let key = (day.to_string(), "grok", model);
        buckets
            .entry(key)
            .or_default()
            .record(input, node.output_tokens, conv_idx);
    }
}

fn grok_chain_total<'a>(
    start: &'a str,
    seed_visited: &HashSet<&'a str>,
    nodes: &'a BTreeMap<String, GrokNode>,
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
        let contribution = nodes.get(id).map_or(0, GrokNode::ancestor_contribution);
        acc = acc.saturating_add(contribution);
        if !hit_cycle {
            memo.insert(id, acc);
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

fn non_empty_model(raw: Option<&str>) -> Option<&str> {
    raw.map(str::trim).filter(|s| !s.is_empty())
}

pub(super) fn normalize_model(raw: Option<&str>) -> String {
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

fn rfc3339_to_unix_secs(input: &str) -> Option<i64> {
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
    local_secs.checked_sub(offset_secs)
}

fn utc_day_from_rfc3339(input: &str) -> Option<String> {
    rfc3339_to_unix_secs(input).map(utc_day_from_unix_secs)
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
    cache_read: u64,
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
                summary.cache_read = summary
                    .cache_read
                    .saturating_add(row.estimate.as_ref().map_or(0, |e| e.cache_read));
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
                cache_read: row.estimate.as_ref().map_or(0, |e| e.cache_read),
                input: row.input,
                output: row.output,
                messages: row.messages,
                rows: 1,
                first_day: row.day.clone(),
                last_day: row.day.clone(),
            });
    }

    let tokens = |n: u64| {
        format!(
            "{} token{}",
            format_number(n),
            if n == 1 { "" } else { "s" }
        )
    };
    let mut out = String::from("Chat export summary (≈ estimated)\n");
    for (app, summary) in per_app {
        let range = if summary.first_day == summary.last_day {
            summary.first_day.clone()
        } else {
            format!("{} .. {}", summary.first_day, summary.last_day)
        };
        let cache = if summary.cache_read > 0 {
            format!("    cached:   ≈ {}\n", tokens(summary.cache_read))
        } else {
            String::new()
        };
        out.push_str(&format!(
            "\n  {app} ({range})\n    input:    ≈ {}\n{cache}    output:   ≈ {}\n    messages: {} ({} row{})\n",
            tokens(summary.input),
            tokens(summary.output),
            format_number(summary.messages),
            format_number(summary.rows),
            if summary.rows == 1 { "" } else { "s" },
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

#[derive(Deserialize)]
struct PushReceipt {
    ok: bool,
    stored: Option<u64>,
    #[serde(default)]
    preview: bool,
    #[serde(default)]
    refused: Vec<RefusedRow>,
}

#[derive(Deserialize)]
struct RefusedRow {
    index: usize,
    reason: String,
}

fn read_receipt(body: &str, size: usize, batch: usize, batches: usize) -> Result<PushReceipt> {
    // A successful HTTP status can include row refusals. "stored" records
    // changed rows, so zero is also a valid reply for an unchanged upload.
    let invalid = || {
        cli_error(format!(
            "Invalid upload receipt for batch {batch}/{batches}."
        ))
    };
    let receipt: PushReceipt = serde_json::from_str(body).map_err(|_| invalid())?;
    let max_stored = if receipt.preview { 0 } else { size as u64 };
    if !receipt.ok || receipt.stored.is_some_and(|count| count > max_stored) {
        return Err(invalid());
    }
    if !receipt.refused.is_empty() {
        let mut indices = HashSet::new();
        let mut reasons = Vec::new();
        for row in &receipt.refused {
            if row.index >= size || !indices.insert(row.index) {
                return Err(invalid());
            }
            // Never echo arbitrary response data from a custom endpoint.
            let reason = match row.reason.as_str() {
                "older counting rule" => "older counting rule",
                "context window exceeded" => "context window exceeded",
                "outside retention" => "outside retention",
                "daily token limit exceeded" => "daily token limit exceeded",
                _ => "other rejection",
            };
            if !reasons.contains(&reason) {
                reasons.push(reason);
            }
        }
        return Err(cli_error(format!(
            "Server refused {} of {size} rows in batch {batch}/{batches} ({}). Upload stopped.",
            indices.len(),
            reasons.join(", ")
        )));
    }
    Ok(receipt)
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
                let receipt =
                    read_receipt(&response.body, chunk.len(), batch_idx + 1, total_batches)?;
                preview |= response.status == 202 || receipt.preview;
                if let Some(stored) = receipt.stored {
                    total_stored = total_stored.saturating_add(stored);
                    saw_stored = true;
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
        io::{BufRead, BufReader, Read, Write},
        net::TcpListener,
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
                    estimate: None,
                    day: "2026-12-07".to_string(),
                    app: "chatgpt".to_string(),
                    model: "gpt-5".to_string(),
                    input: 2_006,
                    output: 7,
                    messages: 2,
                    conversations: 1,
                },
                ChatLedgerRow {
                    estimate: None,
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

        let payload = build_payload(false, rows.clone());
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
        // m2: thinking "你好世界" (4) + tool_use name "calc" (1) + input "{\"x\":1}" (ceil(7/4)=2) = 7
        //     + tool_result "a  \n\t b" (1, context only -> ends step 0; running context = 8)
        //     + text "hello world" (3)
        //     -> output = 4 + 3 + 3 = 10 (tool_result excluded from output)
        //     -> 1 tool step => 2 inputs: 1006 + (1006 + 8) = 2020
        //     -> ancestor context for later messages = 4 + 3 + 1 + 3 = 11
        // m3: fallback to top-level `text` "a  \n\t b" = 1
        // m4: input = 1006 + 11 + 1 = 1018, output = 4
        // conv-2 (also 2026-12-09): c2-m2 input = 3, output = 1
        // Combined (2026-12-09, claude, unknown):
        //   input = 2020 + 1018 + 3 = 3041
        //   output = 10 + 4 + 1 = 15
        //   messages = 3
        //   conversations = 2
        assert_eq!(
            rows,
            vec![ChatLedgerRow {
                estimate: None,
                day: "2026-12-09".to_string(),
                app: "claude".to_string(),
                model: "unknown".to_string(),
                input: 3_041,
                output: 15,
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

        let err1 = load_export_file(&fixture.path("export.zip"), false).unwrap_err();
        assert!(err1.to_string().contains("conversations.json"));
        assert!(err1.to_string().contains(".zip"));

        let err2 = load_export_file(&fixture.path("disguised.json"), false).unwrap_err();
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
    fn push_reports_partial_refusal_and_stops_before_the_next_batch() {
        let payload = build_payload(
            false,
            vec![make_row("2026-12-08", "chatgpt", 1, 2); MAX_ROWS_PER_PUSH + 1],
        );
        for status in [200, 202] {
            let error = push_payload_with(
                &payload, "https://example.test", "private-token",
                |_, _, _| Ok(HttpPostResponse {
                    status,
                    body: r#"{"ok":true,"stored":0,"refused":[{"index":0,"reason":"older counting rule"},{"index":4,"reason":"private-token"}]}"#.to_owned(),
                    retry_after: None,
                }),
                |_| panic!("the next batch must not start"),
            ).unwrap_err().to_string();
            assert!(error.contains("2 of 2000"), "{error}");
            assert!(error.contains("batch 1/2"), "{error}");
            assert!(error.contains("older counting rule"), "{error}");
            assert!(!error.contains("private-token"));
        }
    }

    #[test]
    fn push_requires_an_unambiguous_receipt_but_accepts_unchanged_rows() {
        let payload = build_payload(false, vec![make_row("2026-12-08", "chatgpt", 1, 2)]);
        let send = |body: &str| {
            push_payload_with(
                &payload,
                "https://example.test",
                "private-token",
                |_, _, _| {
                    Ok(HttpPostResponse {
                        status: 200,
                        body: body.to_owned(),
                        retry_after: None,
                    })
                },
                |_| panic!(),
            )
        };
        for body in [
            "private-token",
            "{}",
            r#"{"ok":false}"#,
            r#"{"ok":true,"stored":2}"#,
            r#"{"ok":true,"preview":true,"stored":1}"#,
            r#"{"ok":true,"refused":"private-token"}"#,
            r#"{"ok":true,"refused":[{"index":1,"reason":"private-token"}]}"#,
            r#"{"ok":true,"refused":[{"index":0,"reason":"x"},{"index":0,"reason":"y"}]}"#,
        ] {
            let error = send(body).unwrap_err().to_string();
            assert!(error.contains("receipt"), "{error}");
            assert!(!error.contains("private-token"));
        }
        let unchanged = send(r#"{"ok":true,"stored":0,"refused":[]}"#).unwrap();
        assert_eq!(unchanged.stored, Some(0));
        assert_eq!(unchanged.rows_sent, 1);
    }

    #[test]
    fn push_chunks_over_2000_rows_with_61s_delay() {
        let rows: Vec<ChatLedgerRow> = (0..2_500)
            .map(|i| ChatLedgerRow {
                estimate: None,
                day: "2026-12-08".to_string(),
                app: "chatgpt".to_string(),
                model: format!("m-{i}"),
                input: 10,
                output: 5,
                messages: 1,
                conversations: 1,
            })
            .collect();
        let payload = build_payload(false, rows);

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

    // ureq can send headers and JSON in separate writes. A single TCP read
    // may return just the headers, even for a small request on localhost.
    fn read_push_request(mut reader: impl BufRead) -> (String, Vec<u8>) {
        let mut headers = String::new();
        while !headers.ends_with("\r\n\r\n") {
            assert_ne!(
                reader.read_line(&mut headers).unwrap(),
                0,
                "truncated headers"
            );
        }
        let length = headers
            .lines()
            .filter_map(|line| line.split_once(':'))
            .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
            .expect("missing Content-Length")
            .1
            .trim()
            .parse::<usize>()
            .unwrap();
        let mut body = vec![0; length];
        reader.read_exact(&mut body).unwrap();
        (headers, body)
    }

    #[test]
    fn capture_reads_fragmented_headers_and_exactly_the_declared_body() {
        let request = b"POST / HTTP/1.1\r\ncontent-length: 7\r\n\r\n{\"v\":1}extra";
        struct OneByte<'a>(&'a [u8]);
        impl Read for OneByte<'_> {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                let len = buf.len().min(1);
                self.0.read(&mut buf[..len])
            }
        }
        let mut bytes = OneByte(request);
        let (_, body) = read_push_request(BufReader::new(&mut bytes));
        assert_eq!(body, br#"{"v":1}"#);
        assert_eq!(bytes.0, b"extra");
    }

    fn spawn_capture_server(
        body: &'static str,
    ) -> (String, thread::JoinHandle<(String, ChatUsagePayload)>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let (headers, json) = read_push_request(BufReader::new(&stream));
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(resp.as_bytes()).unwrap();
            (headers, serde_json::from_slice(&json).unwrap())
        });
        (format!("http://{addr}/api/usage/chat"), server)
    }

    #[test]
    fn push_sends_bearer_auth_and_contract_json_over_http() {
        let (endpoint, server) =
            spawn_capture_server(r#"{"ok":true,"stored":1,"total":{"input":10,"output":5}}"#);
        let payload = build_payload(
            false,
            vec![ChatLedgerRow {
                estimate: None,
                day: "2026-12-08".to_string(),
                app: "claude".to_string(),
                model: "unknown".to_string(),
                input: 10,
                output: 5,
                messages: 1,
                conversations: 1,
            }],
        );
        let summary = push_payload(&payload, &endpoint, "super-secret-device-token").unwrap();
        let (req, parsed) = server.join().unwrap();

        assert_eq!(summary.batches, 1);
        assert_eq!(summary.rows_sent, 1);
        assert_eq!(summary.stored, Some(1));
        assert!(!summary.preview);

        assert!(req.starts_with("POST /api/usage/chat HTTP/1.1"));
        assert!(
            req.to_ascii_lowercase()
                .contains("authorization: bearer super-secret-device-token")
        );
        assert_eq!(parsed, payload);
    }

    #[test]
    fn push_handles_202_preview_and_never_leaks_token_on_error() {
        let payload = build_payload(
            false,
            vec![ChatLedgerRow {
                estimate: None,
                day: "2026-12-08".to_string(),
                app: "chatgpt".to_string(),
                model: "gpt-5".to_string(),
                input: 10,
                output: 5,
                messages: 1,
                conversations: 1,
            }],
        );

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
            estimate: None,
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
                current: false,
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
            false,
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
            false,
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
            false,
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
            false,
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
        let (kept, skipped) = filter_rows_for_window(false, &all_rows, today);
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
                v2: false,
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
        assert!(stdout.contains("skipped 3 rows older than 400 days (first day 2024-09-28)"));
        assert!(stderr.is_empty());

        // 2) --json mode: filtered payload on stdout, skipped line on stderr.
        let mut out = Vec::new();
        let mut err = Vec::new();
        run_with_io(
            &ChatImportArgs {
                v2: false,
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

        // Current JSON must be identical to the upload, including its retention window.
        assert_eq!(payload.v, 1);
        assert!(payload.rows.iter().all(|row| row.estimate.is_none()));
        let mut out = Vec::new();
        let mut err = Vec::new();
        run_with_io(
            &ChatImportArgs {
                v2: true,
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
        let preview: ChatUsagePayload = serde_json::from_slice(&out).unwrap();
        assert_eq!(preview.v, 2);
        assert_eq!(preview.rows.len(), 1);
        assert_eq!(
            preview.rows[0].estimate,
            Some(Estimate {
                rule: 2,
                cache_read: 0
            })
        );

        // 3) --push (human mode): filtered payload POSTed, skipped line on stderr, full summary on stdout.
        let (endpoint, server) = spawn_capture_server(r#"{"ok":true,"stored":1}"#);
        let mut out = Vec::new();
        let mut err = Vec::new();
        run_with_io(
            &ChatImportArgs {
                v2: false,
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
        let (_, pushed) = server.join().unwrap();
        let pushed_days: Vec<&str> = pushed.rows.iter().map(|r| r.day.as_str()).collect();
        assert_eq!(pushed_days, vec!["2026-12-09"]);

        let stdout = String::from_utf8(out).unwrap();
        let stderr = String::from_utf8(err).unwrap();
        assert_eq!(
            stderr,
            "skipped 3 rows older than 400 days (first day 2024-09-28)\n"
        );
        assert!(stdout.contains("claude (2024-09-28 .. 2026-12-09)"));
        assert!(stdout.contains("4 (4 rows)"));
        assert!(stdout.contains("skipped 3 rows older than 400 days (first day 2024-09-28)"));
        assert!(stdout.contains("Pushed 1 row in 1 batch"));

        // 4) --push --json: filtered payload POSTed and on stdout; skipped line emitted ONCE on stderr.
        let (endpoint, server) = spawn_capture_server(r#"{"ok":true,"stored":1}"#);
        let mut out = Vec::new();
        let mut err = Vec::new();
        run_with_io(
            &ChatImportArgs {
                v2: false,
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
        let (_, pushed) = server.join().unwrap();
        let stdout_payload: ChatUsagePayload = serde_json::from_slice(&out).unwrap();
        assert_eq!(pushed, stdout_payload);
        assert_eq!(pushed.rows.len(), 1);
        assert_eq!(pushed.v, 2);
        assert_eq!(pushed, preview);

        let stderr = String::from_utf8(err).unwrap();
        let skip_lines: Vec<&str> = stderr
            .lines()
            .filter(|line| line.starts_with("skipped "))
            .collect();
        assert_eq!(
            skip_lines,
            vec!["skipped 3 rows older than 400 days (first day 2024-09-28)"]
        );
        assert!(stderr.contains("Pushed 1 row in 1 batch"));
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
        // c-cross-hash-and-unid: duplicate base64 hash (1) + distinct file_uuid "img-uuid-2" (1) = 2000
        // c-distinct-uuids: 0 + 2000 = 2000
        // Total input = 7006, output = 3 + 1 + 4 + 1 = 9, messages = 4, conversations = 4
        assert_eq!(rows[0].input, 7_006);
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
        // u1(1000: normalized file-DUP1)
        // + u2(2000: conflicting url vs file-INP1)
        // + u3(2000: conflicting opaque_999 vs file-XYZ)
        // + u4(3000: 2 distinct ids file-A, file-B + 1 unidentified attachment)
        // + u5(2000: file-M1, file-M2)
        // = 10000
        assert_eq!(rows[0].input, 10_000);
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
        // t1 (thoughts counted once on its own node): output = 1 + 4 = 5 (no input, no message)
        // Turn 1 (a1 skips recap1/t1/hidden/bio/dev/custom/model_mem):
        //   input = 3, output = 3, messages = 1
        // u2 = 1
        // Turn 2 (code1):
        //   input = 3 + 5 + 3 + 1 = 12, output = 1, messages = 1
        // exec1 (tool execution_output) = 3 (ancestor context, not an assistant turn)
        // t2 (thoughts counted once on its own node): output = 1 (no input, no message)
        // Turn 3 (a2 skips recap2/t2):
        //   input = 12 + 1 + 3 = 16, output = 4, messages = 1
        // Totals: input = 3 + 12 + 16 = 31, output = 5 + 3 + 1 + 1 + 4 = 14, messages = 3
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
            estimate: None,
            day: "2026-12-08".to_string(),
            app: "chatgpt".to_string(),
            model: "gpt-5".to_string(),
            input: MAX_ROW_INPUT + 123,
            output: MAX_ROW_OUTPUT + 45,
            messages: MAX_ROW_MESSAGES + 6,
            conversations: MAX_ROW_CONVERSATIONS + 7,
        }];

        let (payload, skipped, clamped_count) = prepare_windowed_payload(false, &over_cap, today);
        assert!(skipped.is_empty());
        assert_eq!(clamped_count, 1);
        assert_eq!(payload.rows[0].input, MAX_ROW_INPUT);
        assert_eq!(payload.rows[0].output, MAX_ROW_OUTPUT);
        assert_eq!(payload.rows[0].messages, MAX_ROW_MESSAGES);
        assert_eq!(payload.rows[0].conversations, MAX_ROW_CONVERSATIONS);

        let summary = format_human_summary(&over_cap, &skipped, clamped_count);
        assert!(summary.contains("clamped 1 row to upload contract caps"));

        // Direct push_payload_with also defensively clamps unclamped rows before POSTing.
        let unclamped_payload = build_payload(false, over_cap);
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
        let rows = parse_export_reader(&mut stream, false).unwrap();
        assert!(stream.reads > 100);
        assert_eq!(
            rows,
            vec![ChatLedgerRow {
                estimate: None,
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
        let bom_rows = load_export_file(&fixture.path("conversations.json"), false).unwrap();
        assert_eq!(bom_rows.len(), 1);
        assert_eq!(bom_rows[0].input, 3);
        assert_eq!(bom_rows[0].output, 1);
    }

    #[test]
    fn image_identities_normalise_conflicting_ids_count_two_and_unidentified_use_one_source() {
        let ts = 1_796_688_000.0_f64;

        // 1) ChatGPT: matching after stripping `sediment://` and `file-service://` counts 1;
        //    conflicting identities across parts and attachments count 2.
        let chatgpt = json!([
            {
                "create_time": ts,
                "default_model_slug": "gpt-5",
                "mapping": {
                    "u_sed_match": {
                        "parent": null,
                        "message": {
                            "author": { "role": "user" },
                            "create_time": ts,
                            "content": {
                                "content_type": "multimodal_text",
                                "parts": [
                                    { "content_type": "image_asset_pointer", "asset_pointer": "sediment://file_001" }
                                ]
                            },
                            "metadata": {
                                "attachments": [
                                    { "id": "file_001", "name": "pic.png", "mimeType": "image/png" }
                                ]
                            }
                        }
                    },
                    "a_sed_match": {
                        "parent": "u_sed_match",
                        "message": {
                            "author": { "role": "assistant" },
                            "create_time": ts,
                            "content": { "content_type": "text", "parts": ["a  \n\t b"] }
                        }
                    },
                    "u_conflict": {
                        "parent": null,
                        "message": {
                            "author": { "role": "user" },
                            "create_time": ts,
                            "content": {
                                "content_type": "multimodal_text",
                                "parts": [
                                    { "content_type": "image_asset_pointer", "asset_pointer": "file-service://img-A" }
                                ]
                            },
                            "metadata": {
                                "attachments": [
                                    { "id": "img-B", "name": "same.png", "mimeType": "image/png" }
                                ]
                            }
                        }
                    },
                    "a_conflict": {
                        "parent": "u_conflict",
                        "message": {
                            "author": { "role": "assistant" },
                            "create_time": ts,
                            "content": { "content_type": "text", "parts": ["a  \n\t b"] }
                        }
                    }
                }
            }
        ]);
        let cg_rows = parse_export_value(&chatgpt).unwrap();
        assert_eq!(cg_rows.len(), 1);
        // u_sed_match = 1,000 + u_conflict = 2,000 -> 3,000
        assert_eq!(cg_rows[0].input, 3_000);
        assert_eq!(cg_rows[0].messages, 2);

        // 2) Claude: conflicting ids count 2; unidentified images count from ONE source only
        //    (content parts if any, else attachments, else files), never deduped by file name.
        let claude = json!([
            {
                "uuid": "c-conflict",
                "created_at": "2026-12-08T10:00:00Z",
                "chat_messages": [
                    {
                        "uuid": "h1",
                        "sender": "human",
                        "created_at": "2026-12-08T10:00:00Z",
                        "content": [
                            { "type": "image", "source": { "type": "file", "file_id": "id-one" } }
                        ],
                        "attachments": [
                            { "file_uuid": "id-two", "file_name": "image.png", "file_type": "image/png" }
                        ]
                    },
                    {
                        "uuid": "a1",
                        "sender": "assistant",
                        "created_at": "2026-12-08T10:00:01Z",
                        "text": "a  \n\t b"
                    }
                ]
            },
            {
                "uuid": "c-unid-content-wins",
                "created_at": "2026-12-08T11:00:00Z",
                "chat_messages": [
                    {
                        // Unidentified in all 3 sources: content (1) wins over attachments (2) and files (3)
                        "uuid": "h2",
                        "sender": "human",
                        "created_at": "2026-12-08T11:00:00Z",
                        "content": [{ "type": "image" }],
                        "attachments": [
                            { "file_name": "image.png", "file_type": "image/png" },
                            { "file_name": "image.png", "file_type": "image/png" }
                        ],
                        "files": [
                            { "file_name": "image.png" },
                            { "file_name": "image.png" },
                            { "file_name": "image.png" }
                        ]
                    },
                    {
                        "uuid": "a2",
                        "sender": "assistant",
                        "created_at": "2026-12-08T11:00:01Z",
                        "text": "a  \n\t b"
                    }
                ]
            },
            {
                "uuid": "c-unid-attachments-wins",
                "created_at": "2026-12-08T12:00:00Z",
                "chat_messages": [
                    {
                        // No content images -> attachments (2, same file name) wins over files (3)
                        "uuid": "h3",
                        "sender": "human",
                        "created_at": "2026-12-08T12:00:00Z",
                        "attachments": [
                            { "file_name": "image.png", "file_type": "image/png" },
                            { "file_name": "image.png", "file_type": "image/png" }
                        ],
                        "files": [
                            { "file_name": "image.png" },
                            { "file_name": "image.png" },
                            { "file_name": "image.png" }
                        ]
                    },
                    {
                        "uuid": "a3",
                        "sender": "assistant",
                        "created_at": "2026-12-08T12:00:01Z",
                        "text": "a  \n\t b"
                    }
                ]
            },
            {
                "uuid": "c-unid-files-fallback",
                "created_at": "2026-12-08T13:00:00Z",
                "chat_messages": [
                    {
                        // Only files has unidentified images (2, same file name) -> 2
                        "uuid": "h4",
                        "sender": "human",
                        "created_at": "2026-12-08T13:00:00Z",
                        "files": [
                            { "file_name": "image.png" },
                            { "file_name": "image.png" }
                        ]
                    },
                    {
                        "uuid": "a4",
                        "sender": "assistant",
                        "created_at": "2026-12-08T13:00:01Z",
                        "text": "a  \n\t b"
                    }
                ]
            }
        ]);
        let cl_rows = parse_export_value(&claude).unwrap();
        assert_eq!(cl_rows.len(), 1);
        // 2,000 + 1,000 + 2,000 + 2,000 = 7,000
        assert_eq!(cl_rows[0].input, 7_000);
        assert_eq!(cl_rows[0].messages, 4);
        assert_eq!(cl_rows[0].conversations, 4);
    }

    #[test]
    fn nested_source_file_id_wins_over_block_id_regardless_of_json_key_order() {
        // Raw JSON strings preserve exact key ordering (serde_json::json! sorts map keys).
        // Case A: block `id` BEFORE nested `source.file_id`
        let id_before_source = r#"[{
            "uuid": "c1",
            "created_at": "2026-12-08T10:00:00Z",
            "chat_messages": [
                {
                    "uuid": "h1",
                    "sender": "human",
                    "created_at": "2026-12-08T10:00:00Z",
                    "content": [
                        { "type": "image", "id": "block-id-1", "source": { "type": "file", "file_id": "shared-file-99" } }
                    ],
                    "files": [
                        { "id": "file-wrapper-1", "file_uuid": "shared-file-99", "file_name": "a.png" }
                    ]
                },
                { "uuid": "a1", "sender": "assistant", "created_at": "2026-12-08T10:00:01Z", "text": "a  \n\t b" }
            ]
        }]"#;
        // Case B: nested `source.file_id` BEFORE block `id`
        let source_before_id = r#"[{
            "uuid": "c2",
            "created_at": "2026-12-08T10:00:00Z",
            "chat_messages": [
                {
                    "uuid": "h1",
                    "sender": "human",
                    "created_at": "2026-12-08T10:00:00Z",
                    "content": [
                        { "source": { "file_id": "shared-file-99", "type": "file" }, "id": "block-id-1", "type": "image" }
                    ],
                    "files": [
                        { "file_uuid": "shared-file-99", "id": "file-wrapper-1", "file_name": "a.png" }
                    ]
                },
                { "uuid": "a1", "sender": "assistant", "created_at": "2026-12-08T10:00:01Z", "text": "a  \n\t b" }
            ]
        }]"#;
        let rows_a = parse_export_json(id_before_source).unwrap();
        let rows_b = parse_export_json(source_before_id).unwrap();
        assert_eq!(rows_a, rows_b);
        assert_eq!(rows_a[0].input, 1_000);

        // Case C: two image blocks sharing the same block `id` but different `source.file_uuid`
        // (one with `id` first, one with `source` first) -> must count 2, proving nested
        // `source.file_uuid` wins over block `id` regardless of key order.
        let two_distinct_nested = r#"[{
            "uuid": "c3",
            "created_at": "2026-12-08T10:00:00Z",
            "chat_messages": [
                {
                    "uuid": "h1",
                    "sender": "human",
                    "created_at": "2026-12-08T10:00:00Z",
                    "content": [
                        { "type": "image", "id": "same-block-id", "source": { "file_uuid": "file-alpha" } },
                        { "source": { "file_uuid": "file-beta" }, "id": "same-block-id", "type": "image" }
                    ]
                },
                { "uuid": "a1", "sender": "assistant", "created_at": "2026-12-08T10:00:01Z", "text": "a  \n\t b" }
            ]
        }]"#;
        let rows_c = parse_export_json(two_distinct_nested).unwrap();
        assert_eq!(rows_c[0].input, 2_000);

        // Case D: ChatGPT part with `id` before vs after `source.file_id` matching attachment.
        let chatgpt_key_order = r#"[{
            "create_time": 1796688000.0,
            "default_model_slug": "gpt-5",
            "mapping": {
                "u1": {
                    "parent": null,
                    "message": {
                        "author": { "role": "user" },
                        "create_time": 1796688000.0,
                        "content": {
                            "content_type": "multimodal_text",
                            "parts": [
                                { "type": "image", "id": "part-wrapper", "source": { "file_id": "sediment://cg-img-1" } }
                            ]
                        },
                        "metadata": {
                            "attachments": [
                                { "id": "cg-img-1", "name": "img.png", "mimeType": "image/png" }
                            ]
                        }
                    }
                },
                "a1": {
                    "parent": "u1",
                    "message": {
                        "author": { "role": "assistant" },
                        "create_time": 1796688001.0,
                        "content": { "content_type": "text", "parts": ["a  \n\t b"] }
                    }
                }
            }
        }]"#;
        let rows_d = parse_export_json(chatgpt_key_order).unwrap();
        assert_eq!(rows_d[0].input, 1_000);
    }

    #[test]
    fn chatgpt_stopped_reply_keeps_thoughts_output_without_turn() {
        let ts = 1_796_688_000.0_f64;
        let export = json!([
            {
                "create_time": ts,
                "default_model_slug": "gpt-5",
                "mapping": {
                    "u1": {
                        "parent": null,
                        "message": {
                            "author": { "role": "user" },
                            "create_time": ts,
                            "content": { "content_type": "text", "parts": ["hello world"] }
                        }
                    },
                    // User stopped generation during reasoning: no AssistantReply child node.
                    "t1": {
                        "parent": "u1",
                        "message": {
                            "author": { "role": "assistant" },
                            "create_time": ts,
                            "content": {
                                "content_type": "thoughts",
                                "thoughts": [{ "summary": "hi", "content": "你好世界" }]
                            }
                        }
                    }
                }
            }
        ]);

        let rows = parse_export_value(&export).unwrap();
        assert_eq!(
            rows,
            vec![ChatLedgerRow {
                estimate: None,
                day: "2026-12-08".to_string(),
                app: "chatgpt".to_string(),
                model: "gpt-5".to_string(),
                input: 0,
                output: 5, // "hi" (1) + "你好世界" (4), never dropped!
                messages: 0,
                conversations: 0,
            }]
        );
    }

    #[test]
    fn chatgpt_ab_siblings_count_shared_thoughts_once() {
        let ts = 1_796_688_000.0_f64;
        let export = json!([
            {
                "create_time": ts,
                "default_model_slug": "gpt-5",
                "mapping": {
                    "u1": {
                        "parent": null,
                        "message": {
                            "author": { "role": "user" },
                            "create_time": ts,
                            "content": { "content_type": "text", "parts": ["hello world"] }
                        }
                    },
                    "t1": {
                        "parent": "u1",
                        "message": {
                            "author": { "role": "assistant" },
                            "create_time": ts,
                            "content": {
                                "content_type": "thoughts",
                                "thoughts": ["你好世界"]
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
                                "content": "Thought for 5 seconds"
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
                    "a2": {
                        "parent": "recap1",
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
        // t1 counted ONCE: output = 4 (no input, no message)
        // a1: input = u1(3), output = 3, messages += 1
        // a2: input = u1(3), output = 1, messages += 1
        // Totals: input = 6, output = 4 + 3 + 1 = 8 (NOT 12!), messages = 2, conversations = 1
        assert_eq!(
            rows,
            vec![ChatLedgerRow {
                estimate: None,
                day: "2026-12-08".to_string(),
                app: "chatgpt".to_string(),
                model: "gpt-5".to_string(),
                input: 6,
                output: 8,
                messages: 2,
                conversations: 1,
            }]
        );
    }

    #[test]
    fn claude_tool_steps_count_k_plus_1_inputs_and_exclude_tool_results_from_output() {
        let export = json!([
            {
                "uuid": "c-tool-steps",
                "created_at": "2026-12-08T10:00:00Z",
                "chat_messages": [
                    {
                        "uuid": "h1",
                        "sender": "human",
                        "created_at": "2026-12-08T10:00:00Z",
                        "text": "hi 你好" // 3 tokens
                    },
                    {
                        "uuid": "a1",
                        "sender": "assistant",
                        "created_at": "2026-12-08T10:00:05Z",
                        "content": [
                            { "type": "text", "text": "hello world" },               // 3 (out + ctx)
                            { "type": "tool_use", "name": "t1", "input": { "a": 1 } }, // 1 + 2 = 3 (out + ctx)
                            { "type": "tool_result", "content": "abcd" },            // 1 (ctx ONLY; ends step 0 -> P1 = 7)
                            { "type": "tool_use", "name": "t2", "input": { "b": 2 } }, // 1 + 2 = 3 (out + ctx)
                            { "type": "tool_result", "content": "efgh" },            // 1 (ctx ONLY; ends step 1 -> P2 = 11)
                            { "type": "text", "text": "你好世界" }                   // 4 (out + ctx)
                        ]
                    },
                    {
                        "uuid": "h2",
                        "sender": "human",
                        "created_at": "2026-12-08T10:01:00Z",
                        "text": "a  \n\t b" // 1 token
                    },
                    {
                        "uuid": "a2",
                        "sender": "assistant",
                        "created_at": "2026-12-08T10:01:05Z",
                        "text": "abcd" // 1 token
                    }
                ]
            }
        ]);

        let rows = parse_export_value(&export).unwrap();
        // a1 has k=2 tool_results => 3 inputs:
        //   step 0: 3
        //   step 1: 3 + (3 + 3 + 1) = 10
        //   step 2: 3 + (7 + 3 + 1) = 14
        //   a1 input = 3 + 10 + 14 = 27
        //   a1 output = 3 + 3 + 3 + 4 = 13 (both tool_results excluded from output!)
        //   a1 ancestor context = 3 + 3 + 1 + 3 + 1 + 4 = 15
        // a2: input = h1(3) + a1_ctx(15) + h2(1) = 19, output = 1
        // Totals: input = 27 + 19 = 46, output = 13 + 1 = 14, messages = 2, conversations = 1
        assert_eq!(
            rows,
            vec![ChatLedgerRow {
                estimate: None,
                day: "2026-12-08".to_string(),
                app: "claude".to_string(),
                model: "unknown".to_string(),
                input: 46,
                output: 14,
                messages: 2,
                conversations: 1,
            }]
        );
    }

    #[test]
    fn claude_two_thousand_tool_steps_runs_linearly_with_exact_prefix_sums() {
        const STEPS: u64 = 2_000;
        let mut blocks = Vec::with_capacity((STEPS as usize) * 2 + 1);
        for _ in 0..STEPS {
            // tool_use: name "abcd" (1 token), empty input {} (0 tokens) -> 1 output + 1 ctx
            blocks.push(json!({ "type": "tool_use", "name": "abcd", "input": {} }));
            // tool_result: "abcd" (1 token) -> 0 output + 1 ctx, ends step
            blocks.push(json!({ "type": "tool_result", "content": "abcd" }));
        }
        blocks.push(json!({ "type": "text", "text": "你好世界" })); // 4 output + 4 ctx

        let export = json!([
            {
                "uuid": "c-2000-steps",
                "created_at": "2026-12-08T10:00:00Z",
                "chat_messages": [
                    {
                        "uuid": "h1",
                        "sender": "human",
                        "created_at": "2026-12-08T10:00:00Z",
                        "text": "hello world" // A = 3
                    },
                    {
                        "uuid": "a1",
                        "sender": "assistant",
                        "created_at": "2026-12-08T10:00:05Z",
                        "content": blocks
                    }
                ]
            }
        ]);

        let rows = parse_export_value(&export).unwrap();
        // After step i (1..=2000), prefix sum P_i = 2 * i.
        // sum_{i=1..=2000} 2*i = 2000 * 2001 = 4_002_000.
        // Total input = (2000 + 1) * 3 + 4_002_000 = 6_003 + 4_002_000 = 4_008_003.
        // Total output = 2000 * 1 + 4 = 2_004 (all 2,000 tool_results excluded from output).
        assert_eq!(
            rows,
            vec![ChatLedgerRow {
                estimate: None,
                day: "2026-12-08".to_string(),
                app: "claude".to_string(),
                model: "unknown".to_string(),
                input: (STEPS + 1) * 3 + STEPS * (STEPS + 1),
                output: STEPS + 4,
                messages: 1,
                conversations: 1,
            }]
        );
    }

    #[test]
    fn split_bom_reader_and_split_zip_prefix_work_byte_by_byte() {
        // Reader that delivers strictly 1 byte per read() call and injects EINTR once.
        struct ByteByByteReader<'a> {
            bytes: &'a [u8],
            pos: usize,
            injected_eintr: bool,
        }

        impl<'a> ByteByByteReader<'a> {
            fn new(bytes: &'a [u8]) -> Self {
                Self {
                    bytes,
                    pos: 0,
                    injected_eintr: false,
                }
            }
        }

        impl Read for ByteByByteReader<'_> {
            fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
                if !self.injected_eintr && self.pos == 1 {
                    self.injected_eintr = true;
                    return Err(io::Error::new(
                        io::ErrorKind::Interrupted,
                        "simulated eintr",
                    ));
                }
                if self.pos >= self.bytes.len() || out.is_empty() {
                    return Ok(0);
                }
                out[0] = self.bytes[self.pos];
                self.pos += 1;
                Ok(1)
            }
        }

        // 1) Split UTF-8 BOM (3 single-byte reads + EINTR) stripped directly inside parse_export_reader.
        let mut bom_payload = Vec::from(b"\xef\xbb\xbf".as_slice());
        bom_payload.extend_from_slice(
            br#"[{"uuid":"c-split-bom","created_at":"2026-12-08T10:00:00Z","chat_messages":[{"uuid":"h","sender":"human","created_at":"2026-12-08T10:00:00Z","text":"hello world"},{"uuid":"a","sender":"assistant","created_at":"2026-12-08T10:00:01Z","text":"a  \n\t b"}]}]"#,
        );
        let rows = parse_export_reader(ByteByByteReader::new(&bom_payload), false).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].input, 3);
        assert_eq!(rows[0].output, 1);

        // 2) Short 2-byte non-BOM input ("[]") delivered 1 byte at a time hits EOF cleanly.
        let empty_rows = parse_export_reader(ByteByByteReader::new(b"[]"), false).unwrap();
        assert!(empty_rows.is_empty());

        // 3) Split ZIP magic ("PK\x03\x04...") delivered 1 byte at a time is still detected as ZIP.
        let err = load_export_reader(
            Path::new("disguised.json"),
            ByteByByteReader::new(b"PK\x03\x04fakezip"),
            false,
        )
        .unwrap_err();
        assert!(err.to_string().contains("conversations.json"));
    }

    #[test]
    fn claude_one_node_self_cycle_keeps_tree_mode_enabled() {
        // A one-node self-cycle (`a1` -> `a1`) must keep tree mode active rather than
        // falling back to linear chain mode (which would falsely inherit `h1` as `a1`'s parent).
        let export = json!([
            {
                "uuid": "c-self-cycle-with-earlier-human",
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
                        "parent_message_uuid": "a1",
                        "sender": "assistant",
                        "created_at": "2026-12-08T10:00:01Z",
                        "text": "你好世界"
                    }
                ]
            },
            {
                "uuid": "c-single-node-self-cycle",
                "created_at": "2026-12-08T11:00:00Z",
                "chat_messages": [
                    {
                        "uuid": "only-a",
                        "parent_message_uuid": "only-a",
                        "sender": "assistant",
                        "created_at": "2026-12-08T11:00:01Z",
                        "text": "a  \n\t b"
                    }
                ]
            }
        ]);

        let rows = parse_export_value(&export).unwrap();
        assert_eq!(
            rows,
            vec![ChatLedgerRow {
                estimate: None,
                day: "2026-12-08".to_string(),
                app: "claude".to_string(),
                model: "unknown".to_string(),
                input: 0, // Neither a1 nor only-a self-counts or falls back to linear mode!
                output: 5,
                messages: 2,
                conversations: 2,
            }]
        );
    }

    #[test]
    fn chatgpt_tool_nodes_count_as_branch_context_and_preserve_pre_search_thoughts() {
        let ts = 1_796_688_000.0_f64;
        let export = json!([
            {
                "create_time": ts,
                "default_model_slug": "gpt-5",
                "mapping": {
                    "u1": {
                        "parent": null,
                        "message": {
                            "author": { "role": "user" },
                            "create_time": ts,
                            "content": { "content_type": "text", "parts": ["hello world"] }
                        }
                    },
                    // Pre-search thoughts before a hidden tool call
                    "t1": {
                        "parent": "u1",
                        "message": {
                            "author": { "role": "assistant" },
                            "create_time": ts,
                            "content": {
                                "content_type": "thoughts",
                                "thoughts": ["你好世界"]
                            }
                        }
                    },
                    "hidden_call": {
                        "parent": "t1",
                        "message": {
                            "author": { "role": "assistant" },
                            "recipient": "web",
                            "create_time": ts,
                            "content": { "content_type": "code", "text": "search('rust')" },
                            "metadata": { "is_visually_hidden_from_conversation": true }
                        }
                    },
                    // Browsing/search/code/custom tool result nodes on this branch
                    "web_sonic_snippet": {
                        "parent": "hidden_call",
                        "message": {
                            "author": { "role": "tool", "name": "web" },
                            "create_time": ts,
                            "content": {
                                "content_type": "sonic_webpage",
                                "url": "https://example.com/café",
                                "text": "",
                                "snippet": "abcdefgh"
                            }
                        }
                    },
                    "web_sonic_text": {
                        "parent": "web_sonic_snippet",
                        "message": {
                            "author": { "role": "tool", "name": "web" },
                            "create_time": ts,
                            "content": {
                                "content_type": "sonic_webpage",
                                "text": "hi 你好",
                                "snippet": "ignored fallback"
                            }
                        }
                    },
                    "web_browse": {
                        "parent": "web_sonic_text",
                        "message": {
                            "author": { "role": "tool", "name": "browser" },
                            "create_time": ts,
                            "content": {
                                "content_type": "tether_browsing_display",
                                "result": "你好世界"
                            }
                        }
                    },
                    "web_quote": {
                        "parent": "web_browse",
                        "message": {
                            "author": { "role": "tool", "name": "browser" },
                            "create_time": ts,
                            "content": {
                                "content_type": "tether_quote",
                                "text": "abcd"
                            }
                        }
                    },
                    "web_comp": {
                        "parent": "web_quote",
                        "message": {
                            "author": { "role": "tool", "name": "computer" },
                            "create_time": ts,
                            "content": {
                                "content_type": "computer_output",
                                "text": "abcdefgh"
                            }
                        }
                    },
                    "web_other": {
                        "parent": "web_comp",
                        "message": {
                            "author": { "role": "tool", "name": "mcp_fetch" },
                            "create_time": ts,
                            "content": {
                                "content_type": "custom_mcp_result",
                                "content": "hello world"
                            }
                        }
                    },
                    "exec1": {
                        "parent": "web_other",
                        "message": {
                            "author": { "role": "tool", "name": "python" },
                            "create_time": ts,
                            "content": {
                                "content_type": "execution_output",
                                "text": "a  \n\t b"
                            }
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
                    "recap": {
                        "parent": "t2",
                        "message": {
                            "author": { "role": "assistant" },
                            "create_time": ts,
                            "content": {
                                "content_type": "reasoning_recap",
                                "content": "Thought for 9 seconds"
                            }
                        }
                    },
                    "a1": {
                        "parent": "recap",
                        "message": {
                            "author": { "role": "assistant" },
                            "create_time": ts,
                            "content": { "content_type": "text", "parts": ["hi 你好"] }
                        }
                    },
                    "u2": {
                        "parent": "a1",
                        "message": {
                            "author": { "role": "user" },
                            "create_time": ts,
                            "content": { "content_type": "text", "parts": ["abcd"] }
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
                    // Sibling branch off u1 must not inherit the tool branch's context
                    "b1": {
                        "parent": "u1",
                        "message": {
                            "author": { "role": "assistant" },
                            "create_time": ts,
                            "content": { "content_type": "text", "parts": ["abcd"] }
                        }
                    }
                }
            },
            // Stopped conversation with thoughts before a hidden tool call and no final reply
            {
                "create_time": ts,
                "default_model_slug": "gpt-5",
                "mapping": {
                    "u3": {
                        "parent": null,
                        "message": {
                            "author": { "role": "user" },
                            "create_time": ts,
                            "content": { "content_type": "text", "parts": ["hello world"] }
                        }
                    },
                    "t3": {
                        "parent": "u3",
                        "message": {
                            "author": { "role": "assistant" },
                            "create_time": ts,
                            "content": {
                                "content_type": "thoughts",
                                "thoughts": ["abcdefgh"]
                            }
                        }
                    },
                    "hidden_call_2": {
                        "parent": "t3",
                        "message": {
                            "author": { "role": "assistant" },
                            "create_time": ts,
                            "content": { "content_type": "text", "parts": ["search(x)"] },
                            "metadata": { "is_hidden": true }
                        }
                    }
                }
            }
        ]);

        let rows = parse_export_value(&export).unwrap();
        // Tool context sum = 2 + 3 + 4 + 1 + 2 + 3 + 1 = 16 (never output, never turns)
        // t1 (4) + t2 (1) + t3 (2) counted once each as output on their own nodes
        // a1 skips recap/t2, stops at exec1 -> input = u1(3) + t1(4) + tools(16) = 23, output = 3
        // a2 -> input = 23 + t2(1) + a1(3) + u2(1) = 28, output = 1
        // b1 (sibling off u1) -> input = u1(3) = 3, output = 1
        // Totals: input = 54, output = 4 + 1 + 3 + 1 + 1 + 2 = 12, messages = 3, conversations = 1
        assert_eq!(
            rows,
            vec![ChatLedgerRow {
                estimate: None,
                day: "2026-12-08".to_string(),
                app: "chatgpt".to_string(),
                model: "gpt-5".to_string(),
                input: 54,
                output: 12,
                messages: 3,
                conversations: 1,
            }]
        );
    }

    #[test]
    fn multibyte_urls_and_mime_types_do_not_panic_in_claude_and_chatgpt() {
        let claude = json!([
            {
                "uuid": "c-multibyte-urls",
                "created_at": "2026-12-08T10:00:00Z",
                "chat_messages": [
                    {
                        "uuid": "h1",
                        "sender": "human",
                        "created_at": "2026-12-08T10:00:00Z",
                        "text": "hello world",
                        "attachments": [
                            { "file_type": "text/é", "url": "/café", "extracted_content": "abcd" },
                            { "mime_type": "a你好", "url": "图片.png" },
                            { "mimeType": "IMAGE/é", "url": "/你好" }
                        ],
                        "files": [
                            { "file_type": "éééé", "url": "/café" }
                        ]
                    },
                    {
                        "uuid": "a1",
                        "sender": "assistant",
                        "created_at": "2026-12-08T10:00:05Z",
                        "content": [
                            {
                                "type": "web_search_tool_result",
                                "content": [
                                    { "type": "knowledge", "url": "/café", "content": "abcd" },
                                    { "type": "knowledge", "url": "/你好", "text": "efgh" },
                                    { "type": "knowledge", "url": "图片.png", "content": "ijkl" }
                                ]
                            },
                            { "type": "text", "text": "你好世界" }
                        ]
                    }
                ]
            }
        ]);
        let claude_rows = parse_export_value(&claude).unwrap();
        assert_eq!(claude_rows.len(), 1);
        // h1: text(3) + att(1) + 1 image ("IMAGE/é" with url "/你好") (1000) = 1004
        // a1: 1 tool_result (ctx = 1 + 1 + 1 = 3) + text(4)
        //   input = 2 * 1004 + 3 = 2011, output = 4
        assert_eq!(claude_rows[0].input, 2011);
        assert_eq!(claude_rows[0].output, 4);
        assert_eq!(claude_rows[0].messages, 1);

        let ts = 1_796_688_000.0_f64;
        let chatgpt = json!([
            {
                "create_time": ts,
                "default_model_slug": "gpt-5",
                "mapping": {
                    "u1": {
                        "parent": null,
                        "message": {
                            "author": { "role": "user" },
                            "create_time": ts,
                            "content": {
                                "content_type": "multimodal_text",
                                "parts": [
                                    "hello world",
                                    { "type": "image_url", "url": "/café", "image_url": { "url": "图片.png" } },
                                    { "type": "image_url", "image_url": "/你好" }
                                ]
                            },
                            "metadata": {
                                "attachments": [
                                    { "mime_type": "text/é", "url": "/café" },
                                    { "mime_type": "a你好", "url": "🔥data:x" }
                                ]
                            }
                        }
                    },
                    "a1": {
                        "parent": "u1",
                        "message": {
                            "author": { "role": "assistant" },
                            "create_time": ts,
                            "content": { "content_type": "text", "parts": ["abcd"] }
                        }
                    }
                }
            }
        ]);
        let cg_rows = parse_export_value(&chatgpt).unwrap();
        assert_eq!(cg_rows.len(), 1);
        // u1: 3 + 2 distinct multi-byte image URLs (2000) = 2003
        assert_eq!(cg_rows[0].input, 2003);
        assert_eq!(cg_rows[0].output, 1);
    }

    #[test]
    fn fuzz_style_odd_unicode_strings_never_panic() {
        let seeds: &[&str] = &[
            "",
            " ",
            "\u{feff}",
            "\0",
            "é",
            "éé",
            "ééé",
            "/café",
            "/你好",
            "图片.png",
            "text/é",
            "a你好",
            "image/é",
            "DATA:image/png;base64,é你好🔥",
            "dAtA:é",
            "da\u{0301}ta:,abc",
            "im\u{0301}age/png",
            "file-service://🔥/café",
            "FILE-SERVICE://é",
            "sediment://你好",
            "sEdImEnT://",
            "👩\u{200d}🚀\u{fe0f}a/b.png",
            "\u{202e}gnp.tset\u{202c}",
            "1234é",
            "12345é",
            "123456é",
            "2026-12-08T10:00:00é",
            "2026-12-08é",
            "gpt-5-é",
            "🔥",
            "🔥🔥",
            "🔥🔥🔥",
            "a🔥b🔥c",
            "ab🔥cd",
            "abc🔥de",
            "abcd🔥ef",
            "abcde🔥fg",
            "abcdef🔥gh",
            "日本語テスト\u{3000}\t\r\n",
            "한글テスト漢字\u{f900}\u{3400}",
        ];

        // Generate additional boundary-straddling combinations across lengths 0..=16.
        let mut corpus: Vec<String> = seeds.iter().map(|s| (*s).to_string()).collect();
        let multibyte_atoms = ["é", "你", "🔥", "\u{0301}", "\u{200d}", "\u{feff}"];
        for pad in 0..=8 {
            let prefix = "a".repeat(pad);
            for atom in multibyte_atoms {
                corpus.push(format!("{prefix}{atom}"));
                corpus.push(format!("{prefix}{atom},tail"));
                corpus.push(format!("  {prefix}{atom}  "));
            }
        }

        for s in &corpus {
            let mut fields = ImageSourceFields::default();
            fields.set_url_or_data(s);
            fields.set_image_url_or_data(s);
            fields.set_file_uuid(s);
            fields.set_file_id(s);
            fields.set_asset_pointer(s);
            let _ = is_mime_image(s);
            let _ = has_image_extension(s);
            let _ = normalize_image_identity(s);
            let _ = strip_ascii_prefix_ignore_case(s, "data:");
            let _ = strip_ascii_prefix_ignore_case(s, "image/");
            let _ = strip_ascii_prefix_ignore_case(s, "file-service://");
            let _ = strip_ascii_prefix_ignore_case(s, "sediment://");
            let _ = estimate_tokens(s);
            let _ = normalize_model(Some(s));
            let _ = utc_day_from_rfc3339(s);
            let _ = parse_iso_day(s);
            let _ = sanitize_error_text(s, "secret-token");
        }

        // Feed the entire corpus through both Claude and ChatGPT full JSON parsers.
        let claude_blocks: Vec<Value> = corpus
            .iter()
            .map(|s| {
                json!({
                    "type": "knowledge",
                    "url": s,
                    "image_url": { "url": s },
                    "content": s,
                    "text": s
                })
            })
            .collect();
        let claude_attachments: Vec<Value> = corpus
            .iter()
            .map(|s| {
                json!({
                    "file_type": s,
                    "mime_type": s,
                    "file_name": s,
                    "url": s,
                    "extracted_content": s
                })
            })
            .collect();
        let claude_export = json!([
            {
                "uuid": "c-fuzz-unicode",
                "created_at": "2026-12-08T10:00:00Z",
                "chat_messages": [
                    {
                        "uuid": "h1",
                        "sender": "human",
                        "created_at": "2026-12-08T10:00:00Z",
                        "text": "hello world",
                        "attachments": claude_attachments
                    },
                    {
                        "uuid": "a1",
                        "sender": "assistant",
                        "created_at": "2026-12-08T10:00:01Z",
                        "content": [
                            { "type": "web_search_tool_result", "content": claude_blocks },
                            { "type": "text", "text": "ok" }
                        ]
                    }
                ]
            }
        ]);
        let claude_rows = parse_export_value(&claude_export).unwrap();
        assert_eq!(claude_rows.len(), 1);

        let chatgpt_parts: Vec<Value> = corpus
            .iter()
            .map(|s| {
                json!({
                    "type": "image_url",
                    "url": s,
                    "image_url": s,
                    "asset_pointer": s
                })
            })
            .collect();
        let chatgpt_export = json!([
            {
                "create_time": 1_796_688_000.0_f64,
                "default_model_slug": "gpt-5",
                "mapping": {
                    "u1": {
                        "parent": null,
                        "message": {
                            "author": { "role": "user" },
                            "create_time": 1_796_688_000.0_f64,
                            "content": { "content_type": "multimodal_text", "parts": chatgpt_parts }
                        }
                    },
                    "a1": {
                        "parent": "u1",
                        "message": {
                            "author": { "role": "assistant" },
                            "create_time": 1_796_688_000.0_f64,
                            "content": { "content_type": "text", "parts": ["ok"] }
                        }
                    }
                }
            }
        ]);
        let chatgpt_rows = parse_export_value(&chatgpt_export).unwrap();
        assert_eq!(chatgpt_rows.len(), 1);
    }

    #[test]
    fn claude_server_mcp_tools_nested_subblocks_and_image_only_content_text_fallback() {
        let export = json!([
            {
                "uuid": "c-server-mcp-image-fallback",
                "created_at": "2026-12-08T10:00:00Z",
                "chat_messages": [
                    {
                        // Human message with top-level text AND image-only content[]:
                        // top-level text must NOT be lost!
                        "uuid": "h1",
                        "sender": "human",
                        "created_at": "2026-12-08T10:00:00Z",
                        "text": "hello world",
                        "content": [
                            { "type": "image", "source": { "file_uuid": "img-h1" } }
                        ]
                    },
                    {
                        "uuid": "a1",
                        "sender": "assistant",
                        "created_at": "2026-12-08T10:00:05Z",
                        "content": [
                            // server_tool_use: name "abcd" (1) + input {"q":"a"} (9 chars -> 3) = 4 out & ctx
                            { "type": "server_tool_use", "name": "abcd", "input": { "q": "a" } },
                            // web_search_tool_result with nested knowledge sub-block using "content": 4 ctx, 0 out (P1 = 8)
                            {
                                "type": "web_search_tool_result",
                                "content": [
                                    { "type": "knowledge", "url": "/café", "content": "你好世界" }
                                ]
                            },
                            // mcp_tool_use: name "efgh" (1) + input "abcdefgh" (2) = 3 out & ctx
                            { "type": "mcp_tool_use", "name": "efgh", "input": "abcdefgh" },
                            // mcp_tool_result with nested resource sub-blocks (both "resource.text" and "content"): 3 + 1 = 4 ctx, 0 out (P2 = 15)
                            {
                                "type": "mcp_tool_result",
                                "content": [
                                    { "type": "resource", "resource": { "uri": "file:///你好.txt", "text": "hello world" } },
                                    { "type": "resource", "content": "abcd" }
                                ]
                            },
                            // code_execution_tool_result with object content stdout: 2 ctx, 0 out (P3 = 17)
                            {
                                "type": "code_execution_tool_result",
                                "content": { "type": "code_execution_result", "stdout": "abcdefgh" }
                            },
                            // Final reply text: 3 out & ctx
                            { "type": "text", "text": "hi 你好" }
                        ]
                    },
                    {
                        // Human message with BOTH content text AND image: top-level text mirror is NOT double-counted
                        "uuid": "h2",
                        "sender": "human",
                        "created_at": "2026-12-08T10:01:00Z",
                        "text": "abcd",
                        "content": [
                            { "type": "text", "text": "abcd" },
                            { "type": "image", "source": { "file_uuid": "img-h2" } }
                        ]
                    },
                    {
                        // Assistant message with top-level text AND image-only content[]:
                        // top-level text must NOT be lost!
                        "uuid": "a2",
                        "sender": "assistant",
                        "created_at": "2026-12-08T10:01:05Z",
                        "text": "你好世界",
                        "content": [
                            { "type": "image", "source": { "file_uuid": "img-a2" } }
                        ]
                    },
                    {
                        "uuid": "h3",
                        "sender": "human",
                        "created_at": "2026-12-08T10:02:00Z",
                        "text": "a  \n\t b"
                    },
                    {
                        "uuid": "a3",
                        "sender": "assistant",
                        "created_at": "2026-12-08T10:02:05Z",
                        "text": "abcd"
                    }
                ]
            }
        ]);

        let rows = parse_export_value(&export).unwrap();
        // h1 ctx = 3 + 1000 = 1003
        // a1 (k=3 steps): input = 4 * 1003 + (8 + 15 + 17) = 4052, output = 4 + 3 + 3 = 10, ctx = 20
        // h2 ctx = 1 + 1000 = 1001
        // a2: input = 1003 + 20 + 1001 = 2024, output = 4, ctx = 4 + 1000 = 1004
        // h3 ctx = 1
        // a3: input = 2024 + 1004 + 1 = 3029, output = 1
        // Totals: input = 9105, output = 15, messages = 3, conversations = 1
        assert_eq!(
            rows,
            vec![ChatLedgerRow {
                estimate: None,
                day: "2026-12-08".to_string(),
                app: "claude".to_string(),
                model: "unknown".to_string(),
                input: 9_105,
                output: 15,
                messages: 3,
                conversations: 1,
            }]
        );
    }

    #[test]
    fn chatgpt_assistant_attachment_text_is_context_not_output() {
        let ts = 1_796_688_000.0_f64;
        let export = json!([
            {
                "create_time": ts,
                "default_model_slug": "gpt-5",
                "mapping": {
                    "u1": {
                        "parent": null,
                        "message": {
                            "author": { "role": "user" },
                            "create_time": ts,
                            "content": { "content_type": "text", "parts": ["hello world"] }
                        }
                    },
                    // Assistant reply with attachment text: attachment text is context only, never output
                    "a1": {
                        "parent": "u1",
                        "message": {
                            "author": { "role": "assistant" },
                            "create_time": ts,
                            "content": { "content_type": "text", "parts": ["hi 你好"] },
                            "metadata": {
                                "attachments": [
                                    { "name": "notes.txt", "extracted_content": "你好世界" }
                                ]
                            }
                        }
                    },
                    // Assistant node with ONLY attachment text (no reply text, no images):
                    // not a turn and 0 output, but contributes attachment text to later turns' input
                    "a1_att_only": {
                        "parent": "a1",
                        "message": {
                            "author": { "role": "assistant" },
                            "create_time": ts,
                            "content": { "content_type": "text", "parts": [""] },
                            "metadata": {
                                "attachments": [
                                    { "name": "extra.txt", "text": "abcdefgh" }
                                ]
                            }
                        }
                    },
                    "u2": {
                        "parent": "a1_att_only",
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
                            "content": { "content_type": "text", "parts": ["abcd"] }
                        }
                    }
                }
            }
        ]);

        let rows = parse_export_value(&export).unwrap();
        // a1: input = u1(3), output = 3 (NOT 3 + 4!), ancestor ctx = 3 + 4 = 7
        // a1_att_only: not a turn (0 output, 0 messages), ancestor ctx = 2
        // a2: input = u1(3) + a1(7) + a1_att_only(2) + u2(1) = 13, output = 1
        // Totals: input = 16, output = 4, messages = 2, conversations = 1
        assert_eq!(
            rows,
            vec![ChatLedgerRow {
                estimate: None,
                day: "2026-12-08".to_string(),
                app: "chatgpt".to_string(),
                model: "gpt-5".to_string(),
                input: 16,
                output: 4,
                messages: 2,
                conversations: 1,
            }]
        );
    }

    #[test]
    fn empty_message_model_falls_back_to_conversation_default_before_normalization() {
        let ts = 1_796_688_000.0_f64;
        let chatgpt = json!([
            {
                "create_time": ts,
                "default_model_slug": "GPT-5",
                "mapping": {
                    "u1": {
                        "parent": null,
                        "message": {
                            "author": { "role": "user" },
                            "create_time": ts,
                            "content": { "content_type": "text", "parts": ["hello"] }
                        }
                    },
                    "t1": {
                        "parent": "u1",
                        "message": {
                            "author": { "role": "assistant" },
                            "create_time": ts,
                            "content": {
                                "content_type": "thoughts",
                                "thoughts": [{ "content": "abcd" }]
                            },
                            "metadata": { "model_slug": "" }
                        }
                    },
                    "a1": {
                        "parent": "t1",
                        "message": {
                            "author": { "role": "assistant" },
                            "create_time": ts,
                            "content": { "content_type": "text", "parts": ["abcd"] },
                            "metadata": { "model_slug": "", "default_model_slug": "   " }
                        }
                    },
                    "a2": {
                        "parent": "a1",
                        "message": {
                            "author": { "role": "assistant" },
                            "create_time": ts,
                            "content": { "content_type": "text", "parts": ["abcd"] },
                            "metadata": { "model_slug": "   " }
                        }
                    },
                    "a3": {
                        "parent": "a2",
                        "message": {
                            "author": { "role": "assistant" },
                            "create_time": ts,
                            "content": { "content_type": "text", "parts": ["abcd"] },
                            "metadata": { "model_slug": "bad model/name" }
                        }
                    }
                }
            }
        ]);

        let chatgpt_rows = parse_export_value(&chatgpt).unwrap();
        assert_eq!(
            chatgpt_rows,
            vec![
                ChatLedgerRow {
                    estimate: None,
                    day: "2026-12-08".to_string(),
                    app: "chatgpt".to_string(),
                    model: "gpt-5".to_string(),
                    input: 6,
                    output: 3,
                    messages: 2,
                    conversations: 1,
                },
                ChatLedgerRow {
                    estimate: None,
                    day: "2026-12-08".to_string(),
                    app: "chatgpt".to_string(),
                    model: "unknown".to_string(),
                    input: 5,
                    output: 1,
                    messages: 1,
                    conversations: 1,
                },
            ]
        );

        let claude = json!([
            {
                "uuid": "conv-empty-model",
                "created_at": "2026-12-08T10:00:00Z",
                "model": "Claude-Opus-4-5",
                "chat_messages": [
                    {
                        "uuid": "h1",
                        "sender": "human",
                        "created_at": "2026-12-08T10:00:00Z",
                        "text": "hello"
                    },
                    {
                        "uuid": "a1",
                        "sender": "assistant",
                        "created_at": "2026-12-08T10:00:01Z",
                        "model": "",
                        "text": "abcd"
                    },
                    {
                        "uuid": "a2",
                        "sender": "assistant",
                        "created_at": "2026-12-08T10:00:02Z",
                        "model": "   ",
                        "text": "abcd"
                    },
                    {
                        "uuid": "a3",
                        "sender": "assistant",
                        "created_at": "2026-12-08T10:00:03Z",
                        "model": "bad model/name",
                        "text": "abcd"
                    }
                ]
            }
        ]);

        let claude_rows = parse_export_value(&claude).unwrap();
        assert_eq!(
            claude_rows,
            vec![
                ChatLedgerRow {
                    estimate: None,
                    day: "2026-12-08".to_string(),
                    app: "claude".to_string(),
                    model: "claude-opus-4-5".to_string(),
                    input: 5,
                    output: 2,
                    messages: 2,
                    conversations: 1,
                },
                ChatLedgerRow {
                    estimate: None,
                    day: "2026-12-08".to_string(),
                    app: "claude".to_string(),
                    model: "unknown".to_string(),
                    input: 4,
                    output: 1,
                    messages: 1,
                    conversations: 1,
                },
            ]
        );
    }

    #[test]
    fn deepseek_branching_thinking_search_images_and_utc_offset() {
        let export = json!([
            {
                "id": "conv-ds-1",
                "title": "Secret DeepSeek Title Must Not Leak",
                "inserted_at": "2026-12-08T00:30:00+08:00",
                "updated_at": "2026-12-08T02:00:00+08:00",
                "mapping": {
                    "1": {
                        "id": "1",
                        "parent": "root",
                        "children": ["2", "3"],
                        "message": {
                            "files": [
                                { "file_id": "img-ds-1", "file_name": "photo.png", "file_type": "image/png" },
                                { "file_uuid": "img-ds-1", "file_name": "photo-copy.png", "file_type": "image/png" },
                                { "file_name": "paste.png" },
                                { "file_name": "notes.txt", "extracted_content": "hello world" },
                                { "file_name": "opaque.pdf" }
                            ],
                            "model": "deepseek-chat",
                            "inserted_at": "2026-12-08T00:31:00+08:00",
                            "fragments": [
                                { "type": "REQUEST", "content": "hi 你好" }
                            ]
                        }
                    },
                    "2": {
                        "id": "2",
                        "parent": "1",
                        "children": ["4"],
                        "message": {
                            "files": [],
                            "model": "DeepSeek-Reasoner",
                            "inserted_at": "2026-12-08T01:30:00+08:00",
                            "fragments": [
                                { "type": "SEARCH", "content": "abcdefgh" },
                                { "type": "THINK", "content": "你好世界" },
                                { "type": "RESPONSE", "content": "hello world" }
                            ]
                        }
                    },
                    "3": {
                        "id": "3",
                        "parent": "1",
                        "children": [],
                        "message": {
                            "files": [],
                            "model": "deepseek-chat",
                            "inserted_at": "2026-12-08T08:30:00+08:00",
                            "fragments": [
                                { "type": "RESPONSE", "content": "a  \n\t b" },
                                { "type": "UNKNOWN", "content": "hello world" }
                            ]
                        }
                    },
                    "4": {
                        "id": "4",
                        "parent": "2",
                        "children": ["5"],
                        "message": {
                            "files": [],
                            "inserted_at": "2026-12-08T01:40:00+08:00",
                            "fragments": [
                                { "type": "REQUEST", "content": "abcd" }
                            ]
                        }
                    },
                    "5": {
                        "id": "5",
                        "parent": "4",
                        "children": [],
                        "message": {
                            "files": [],
                            "model": "deepseek-reasoner",
                            "inserted_at": "2026-12-08T02:00:00+08:00",
                            "fragments": [
                                { "type": "RESPONSE", "content": "abcd" }
                            ]
                        }
                    }
                }
            }
        ]);

        let rows = parse_export_value(&export).unwrap();
        // Node 1: REQUEST (3) + notes.txt (3) + 2 images (img-ds-1 deduped + paste) = 2006.
        // Node 2 (2026-12-07 UTC): SEARCH (2, context) + THINK (4) + RESPONSE (3);
        //   output = 7 (SEARCH excluded), 1 search step -> input = 2 * 2006 + 2 = 4014,
        //   ancestor context = 9. THINK counts once as output, never as its own input.
        // Node 3 (2026-12-08 UTC, sibling of 2): input = 2006, output = 1 (UNKNOWN ignored).
        // Node 5: input = 2006 + 9 + 1 = 2016, output = 1.
        assert_eq!(
            rows,
            vec![
                ChatLedgerRow {
                    estimate: None,
                    day: "2026-12-07".to_string(),
                    app: "deepseek".to_string(),
                    model: "deepseek-reasoner".to_string(),
                    input: 6_030,
                    output: 8,
                    messages: 2,
                    conversations: 1,
                },
                ChatLedgerRow {
                    estimate: None,
                    day: "2026-12-08".to_string(),
                    app: "deepseek".to_string(),
                    model: "deepseek-chat".to_string(),
                    input: 2_006,
                    output: 1,
                    messages: 1,
                    conversations: 1,
                },
            ]
        );
        let payload_json = serde_json::to_string(&build_payload(false, rows)).unwrap();
        assert!(!payload_json.contains("Secret DeepSeek Title"));
        assert!(!payload_json.contains("img-ds-1"));
    }

    #[test]
    fn deepseek_cycles_missing_parent_and_unknown_model() {
        let export = json!([
            {
                "id": "conv-ds-cycle",
                "inserted_at": "2026-12-08T10:00:00Z",
                "mapping": {
                    "a1": {
                        "id": "a1",
                        "parent": "a1",
                        "children": [],
                        "message": {
                            "files": [],
                            "inserted_at": "2026-12-08T10:00:01Z",
                            "fragments": [{ "type": "RESPONSE", "content": "abcd" }]
                        }
                    },
                    "u1": {
                        "id": "u1",
                        "parent": "a2",
                        "children": ["a2"],
                        "message": {
                            "files": [],
                            "inserted_at": "2026-12-08T10:00:00Z",
                            "fragments": [{ "type": "REQUEST", "content": "hello world" }]
                        }
                    },
                    "a2": {
                        "id": "a2",
                        "parent": "u1",
                        "children": [],
                        "message": {
                            "files": [],
                            "inserted_at": "2026-12-08T10:00:02Z",
                            "fragments": [{ "type": "RESPONSE", "content": "你好世界" }]
                        }
                    },
                    "a3": {
                        "id": "a3",
                        "parent": "missing-node",
                        "children": [],
                        "message": {
                            "files": [],
                            "model": "bad model/name",
                            "inserted_at": "2026-12-08T10:00:03Z",
                            "fragments": [
                                { "type": "THINK", "content": "abcd" },
                                { "type": "RESPONSE", "content": "abcd" }
                            ]
                        }
                    }
                }
            }
        ]);

        let rows = parse_export_value(&export).unwrap();
        // a1 self-cycle: input 0, output 1. a2 cycle via u1: input 3, output 4.
        // a3 missing parent: input 0, output 2. Missing/invalid models -> unknown.
        assert_eq!(
            rows,
            vec![ChatLedgerRow {
                estimate: None,
                day: "2026-12-08".to_string(),
                app: "deepseek".to_string(),
                model: "unknown".to_string(),
                input: 3,
                output: 7,
                messages: 3,
                conversations: 1,
            }]
        );
    }

    #[test]
    fn grok_branching_thinking_web_context_images_and_mongo_utc_day() {
        let export = json!({
            "conversations": [
                {
                    "conversation": { "id": "conv-g1", "title": "Secret Grok Title", "create_time": "2026-12-07T00:00:00Z" },
                    "responses": [
                        {
                            "response": {
                                "_id": "r1",
                                "sender": "human",
                                "message": "hi 你好",
                                "model": "grok-4",
                                "create_time": { "$date": { "$numberLong": "1796687999000" } },
                                "file_attachments": [
                                    { "id": "img-g1", "name": "photo.png", "mimeType": "image/png" },
                                    { "file_id": "img-g1", "name": "duplicate.png" },
                                    { "file_name": "paste.jpg" }
                                ]
                            }
                        },
                        {
                            "response": {
                                "_id": "r2",
                                "parent_response_id": "r1",
                                "sender": "assistant",
                                "message": "hello world",
                                "thinking_trace": "你好世界",
                                "model": "Grok-4",
                                "create_time": { "$date": { "$numberLong": "1796688000100" } },
                                "card_attachments_json": [
                                    "{\"title\":\"abcd\",\"snippet\":\"abcdefgh\"}",
                                    "{\"text\":\"abcd\"}"
                                ]
                            }
                        },
                        {
                            "response": {
                                "_id": "r3",
                                "parent_response_id": "r1",
                                "sender": "ASSISTANT",
                                "message": "a  \n\t b",
                                "model": "grok-4",
                                "create_time": "2026-12-08T12:00:00+02:00"
                            }
                        },
                        {
                            "response": {
                                "_id": "r4",
                                "parent_response_id": "r2",
                                "sender": "human",
                                "message": "abcd",
                                "create_time": "2026-12-08T13:00:00Z"
                            }
                        },
                        {
                            "response": {
                                "_id": "r5",
                                "parent_response_id": "r4",
                                "sender": "assistant",
                                "message": "abcd",
                                "thinking_trace": "abcd",
                                "create_time": 1796688000
                            }
                        }
                    ]
                },
                {
                    "conversation": { "id": "conv-g2", "create_time": "2026-12-08T00:00:00Z" },
                    "responses": [
                        {
                            "response": {
                                "_id": "x1",
                                "sender": "human",
                                "message": "hello world",
                                "create_time": { "$date": "2026-12-08T00:00:00Z" }
                            }
                        },
                        {
                            "response": {
                                "_id": "x2",
                                "parent_response_id": "x1",
                                "sender": "assistant",
                                "message": "hello world",
                                "model": "grok-4",
                                "create_time": { "$date": "2026-12-08T00:00:01Z" }
                            }
                        }
                    ]
                }
            ],
            "projects": [],
            "tasks": [],
            "media_posts": []
        });

        let rows = parse_export_value(&export).unwrap();
        // r1: message (3) + 2 images (img-g1 deduped + paste) = 2003 ancestor tokens.
        // r2 (2026-12-08 via Mongo ms): output = 3 + THINK (4) = 7 (cards never output);
        //   cards = 3 + 1 = 4 context, so ancestor context = 11; input = 2003.
        // r3 sibling: input = 2003, output = 1. x2: input = 3, output = 3.
        // r5 (unknown model): input = 2003 + 11 + 1 = 2015, output = 1 + 1 = 2.
        assert_eq!(
            rows,
            vec![
                ChatLedgerRow {
                    estimate: None,
                    day: "2026-12-08".to_string(),
                    app: "grok".to_string(),
                    model: "grok-4".to_string(),
                    input: 4_009,
                    output: 11,
                    messages: 3,
                    conversations: 2,
                },
                ChatLedgerRow {
                    estimate: None,
                    day: "2026-12-08".to_string(),
                    app: "grok".to_string(),
                    model: "unknown".to_string(),
                    input: 2_015,
                    output: 2,
                    messages: 1,
                    conversations: 1,
                },
            ]
        );
        let payload_json = serde_json::to_string(&build_payload(false, rows)).unwrap();
        assert!(!payload_json.contains("Secret Grok Title"));
        assert!(!payload_json.contains("img-g1"));
    }

    #[test]
    fn grok_cycles_direct_responses_aliases_and_utc_offset() {
        assert!(parse_export_json(r#"{"projects": []}"#).is_err());
        assert!(
            parse_export_json(r#"{"conversations": []}"#)
                .unwrap()
                .is_empty()
        );

        let export = json!([
            {
                "id": "g-cycle",
                "responses": [
                    {
                        "_id": "g1",
                        "parent_response_id": "g2",
                        "sender": "human",
                        "message": "hello world",
                        "createTime": 1796688000000_i64
                    },
                    {
                        "_id": "g2",
                        "parent_response_id": "g1",
                        "sender": "assistant",
                        "message": "hi 你好世界",
                        "create_time": 1796688000
                    },
                    {
                        "responseId": "g3",
                        "parentResponseId": "missing",
                        "sender": "assistant",
                        "message": "abcd",
                        "model": "bad model",
                        "createTime": "2026-12-08T23:00:00-02:00"
                    }
                ]
            }
        ]);

        let rows = parse_export_value(&export).unwrap();
        // g2 cycle via g1: input = 3 (never its own output), output = 5.
        // g3 missing parent, UTC day rolls to 2026-12-09: input = 0, output = 1.
        assert_eq!(
            rows,
            vec![
                ChatLedgerRow {
                    estimate: None,
                    day: "2026-12-08".to_string(),
                    app: "grok".to_string(),
                    model: "unknown".to_string(),
                    input: 3,
                    output: 5,
                    messages: 1,
                    conversations: 1,
                },
                ChatLedgerRow {
                    estimate: None,
                    day: "2026-12-09".to_string(),
                    app: "grok".to_string(),
                    model: "unknown".to_string(),
                    input: 0,
                    output: 1,
                    messages: 1,
                    conversations: 1,
                },
            ]
        );
    }

    #[test]
    fn grok_no_parent_chain_counts_ancestor_input_by_time_then_file_order() {
        // No `parent_response_id` resolves, so responses form a linear chain
        // ordered by time, then file order. File order is shuffled and the
        // 10:01 tie is inverted alphabetically (`z-mid` before `a-human2`
        // in the file, but not by id), so only time-then-file ordering
        // gives the expected inputs.
        let export = json!({
            "conversations": [
                {
                    "conversation": { "id": "conv-g-noparent", "create_time": "2026-12-08T10:00:00Z" },
                    "responses": [
                        {
                            "response": {
                                "_id": "z-mid",
                                "sender": "assistant",
                                "message": "abcd",
                                "model": "grok-4",
                                "create_time": "2026-12-08T10:01:00Z"
                            }
                        },
                        {
                            "response": {
                                "_id": "m-human1",
                                "sender": "human",
                                "message": "hello world",
                                "create_time": "2026-12-08T10:00:00Z"
                            }
                        },
                        {
                            "response": {
                                "_id": "a-late",
                                "sender": "assistant",
                                "message": "abcdefgh",
                                "model": "grok-4",
                                "create_time": "2026-12-08T10:02:00Z"
                            }
                        },
                        {
                            "response": {
                                "_id": "a-human2",
                                "sender": "human",
                                "message": "abcd",
                                "create_time": "2026-12-08T10:01:00Z"
                            }
                        }
                    ]
                }
            ]
        });

        let rows = parse_export_value(&export).unwrap();
        // Time order: human1 (3) -> z-mid -> a-human2 (1) -> a-late.
        // z-mid: input 3, output 1. a-late: input 3 + 1 + 1 = 5, output 2.
        assert_eq!(
            rows,
            vec![ChatLedgerRow {
                estimate: None,
                day: "2026-12-08".to_string(),
                app: "grok".to_string(),
                model: "grok-4".to_string(),
                input: 8,
                output: 3,
                messages: 2,
                conversations: 1,
            }]
        );
    }

    #[test]
    fn deepseek_empty_fragments_image_and_context_only_turns_count() {
        let export = json!([
            {
                "id": "conv-ds-empty",
                "inserted_at": "2026-12-08T10:00:00Z",
                "mapping": {
                    "1": {
                        "id": "1",
                        "parent": "root",
                        "message": {
                            "files": [],
                            "model": "deepseek-chat",
                            "inserted_at": "2026-12-08T10:00:00Z",
                            "fragments": [{ "type": "REQUEST", "content": "hello world" }]
                        }
                    },
                    "2": {
                        "id": "2",
                        "parent": "1",
                        "message": {
                            "files": [
                                { "file_id": "img-ds-empty", "file_name": "photo.png", "file_type": "image/png" }
                            ],
                            "model": "deepseek-chat",
                            "inserted_at": "2026-12-08T10:01:00Z",
                            "role": "assistant",
                            "fragments": []
                        }
                    },
                    "3": {
                        "id": "3",
                        "parent": "2",
                        "message": {
                            "files": [],
                            "model": "deepseek-chat",
                            "inserted_at": "2026-12-08T10:02:00Z",
                            "fragments": [{ "type": "REQUEST", "content": "abcd" }]
                        }
                    },
                    "4": {
                        "id": "4",
                        "parent": "3",
                        "message": {
                            "files": [
                                { "file_name": "notes.txt", "extracted_content": "hello world" }
                            ],
                            "model": "deepseek-chat",
                            "inserted_at": "2026-12-08T10:03:00Z",
                            "role": "assistant",
                            "fragments": [{ "type": "SEARCH", "content": "abcdefgh" }]
                        }
                    }
                }
            }
        ]);

        let rows = parse_export_value(&export).unwrap();
        // Node 2: empty fragments + image, explicit assistant -> turn with
        //   output 0, input 3 (REQUEST), image counted for later turns.
        // Node 4: SEARCH/file text only, explicit assistant -> turn with
        //   output 0; ancestors = 3 + 1000 (image) + 1 = 1004, and one
        //   SEARCH step gives input 2 * 1004 + 2 = 2010.
        assert_eq!(
            rows,
            vec![ChatLedgerRow {
                estimate: None,
                day: "2026-12-08".to_string(),
                app: "deepseek".to_string(),
                model: "deepseek-chat".to_string(),
                input: 2_013,
                output: 0,
                messages: 2,
                conversations: 1,
            }]
        );
    }

    #[test]
    fn grok_card_only_reply_counts_zero_output_turn() {
        let export = json!({
            "conversations": [
                {
                    "conversation": { "id": "conv-g-card", "create_time": "2026-12-08T10:00:00Z" },
                    "responses": [
                        {
                            "response": {
                                "_id": "r1",
                                "sender": "human",
                                "message": "hello world",
                                "create_time": "2026-12-08T10:00:00Z"
                            }
                        },
                        {
                            "response": {
                                "_id": "r2",
                                "parent_response_id": "r1",
                                "sender": "assistant",
                                "message": "",
                                "model": "grok-4",
                                "create_time": "2026-12-08T10:01:00Z",
                                "card_attachments_json": [
                                    "{\"title\":\"abcd\",\"snippet\":\"abcdefgh\"}",
                                    "{\"text\":\"abcd\"}"
                                ]
                            }
                        },
                        {
                            "response": {
                                "_id": "r3",
                                "parent_response_id": "r2",
                                "sender": "human",
                                "message": "abcd",
                                "create_time": "2026-12-08T10:02:00Z"
                            }
                        },
                        {
                            "response": {
                                "_id": "r4",
                                "parent_response_id": "r3",
                                "sender": "assistant",
                                "message": "abcd",
                                "model": "grok-4",
                                "create_time": "2026-12-08T10:03:00Z"
                            }
                        }
                    ]
                }
            ]
        });

        let rows = parse_export_value(&export).unwrap();
        // r2: card-only explicit assistant -> turn with output 0 (cards are
        //   context, never output), input 3; its card context (4) is
        //   ancestor context for r4.
        // r4: input 3 + 4 + 1 = 8, output 1.
        assert_eq!(
            rows,
            vec![ChatLedgerRow {
                estimate: None,
                day: "2026-12-08".to_string(),
                app: "grok".to_string(),
                model: "grok-4".to_string(),
                input: 11,
                output: 1,
                messages: 2,
                conversations: 1,
            }]
        );
    }
}
