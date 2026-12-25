use std::{
    borrow::Cow,
    fs,
    io::{BufRead, BufReader},
    path::Path,
    sync::LazyLock,
};

use memchr::memmem::Finder;
use serde::Deserialize;
use serde_json::Value;

use crate::{
    CodexRawUsage, CodexServiceTier, CodexTokenUsageEvent, Result, TimestampMs, parse_ts_timestamp,
};

use super::cache::Record;
use super::positions::{Origin, Position};
use super::replay::{CodexReplayPlan, CodexSessionMetadata, HeaderTracker};
use super::types::{
    CodexInfo, CodexLogEntry, CodexModelMetadata, CodexPayload, CodexResultFields,
    CodexSessionLogEntry, CodexTimestamp,
};

static EVENT_MSG_TYPE_FINDER: LazyLock<Finder<'static>> =
    LazyLock::new(|| Finder::new(br#""type":"event_msg""#));
static TURN_CONTEXT_TYPE_FINDER: LazyLock<Finder<'static>> =
    LazyLock::new(|| Finder::new(br#""type":"turn_context""#));
static TOKEN_COUNT_TYPE_FINDER: LazyLock<Finder<'static>> =
    LazyLock::new(|| Finder::new(br#""type":"token_count""#));
static THREAD_SETTINGS_APPLIED_TYPE_FINDER: LazyLock<Finder<'static>> =
    LazyLock::new(|| Finder::new(br#""type":"thread_settings_applied""#));
static TYPE_KEY_FINDER: LazyLock<Finder<'static>> = LazyLock::new(|| Finder::new(br#""type""#));
static USAGE_KEY_FINDER: LazyLock<Finder<'static>> = LazyLock::new(|| Finder::new(br#""usage""#));
static INPUT_TOKENS_KEY_FINDER: LazyLock<Finder<'static>> =
    LazyLock::new(|| Finder::new(br#""input_tokens""#));
static PROMPT_TOKENS_KEY_FINDER: LazyLock<Finder<'static>> =
    LazyLock::new(|| Finder::new(br#""prompt_tokens""#));
const CODEX_AUTO_REVIEW_MODEL: &str = "codex-auto-review";
const CODEX_AUTO_REVIEW_FALLBACKS_JSON: &str = include_str!("codex-auto-review-fallbacks.json");

static CODEX_AUTO_REVIEW_FALLBACK_MODELS: LazyLock<Vec<CodexAutoReviewFallback<'static>>> =
    LazyLock::new(|| {
        serde_json::from_str(CODEX_AUTO_REVIEW_FALLBACKS_JSON)
            .expect("embedded codex-auto-review fallback snapshot must parse")
    });

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CodexAutoReviewFallback<'a> {
    released_on: &'a str,
    model: &'a str,
}

#[derive(Clone, Copy)]
pub(super) enum CodexLineKind {
    Session,
    Headless,
}

// Only these fields can affect accounting. In particular, never cache a raw
// turn_context, session_meta, result object or message body.
pub(super) enum SessionRow {
    Model(String),
    Tier(Option<CodexServiceTier>),
    Count {
        timestamp: String,
        model: Option<String>,
        last: Option<CodexRawUsage>,
        total: Option<CodexRawUsage>,
    },
}

impl SessionRow {
    pub(super) fn from_entry(value: &CodexSessionLogEntry<'_>) -> Option<Self> {
        let payload = value.payload.as_ref()?;
        match value.entry_type.as_deref()? {
            "turn_context" => return codex_model_from_payload(payload).map(Self::Model),
            "event_msg" => {}
            _ => return None,
        }
        let timestamp = codex_session_timestamp(value.timestamp.as_ref())?;
        match payload.payload_type.as_deref()? {
            // An omitted tier leaves the previous setting intact. An explicit
            // unknown value clears it.
            "thread_settings_applied" => Some(Self::Tier(codex_service_tier(
                payload.thread_settings.as_ref()?.service_tier.as_deref()?,
            ))),
            "token_count" => {
                let info = payload.info.as_ref()?;
                Some(Self::Count {
                    timestamp,
                    model: codex_model_from_payload(payload)
                        .or_else(|| codex_model_from_info(info)),
                    last: info.last_token_usage,
                    total: info.total_token_usage,
                })
            }
            _ => None,
        }
    }

    fn usage_timestamp(&self) -> Option<TimestampMs> {
        let Self::Count {
            timestamp,
            last,
            total,
            ..
        } = self
        else {
            return None;
        };
        has_session_tokens(last.as_ref().or(total.as_ref())?)
            .then(|| parse_ts_timestamp(timestamp))?
    }
}

pub(super) struct ExecRow {
    pub(super) usage: CodexRawUsage,
    pub(super) model: Option<String>,
    pub(super) event_time: Option<String>,
    pub(super) model_time: Option<String>,
}

impl ExecRow {
    pub(super) fn parse(line: &[u8]) -> Option<Self> {
        if let Ok(value) = serde_json::from_slice::<CodexLogEntry<'_>>(line) {
            Some(Self {
                usage: normalize_headless_codex_usage(&value)?,
                model: codex_model_from_result(&value),
                event_time: codex_timestamp_from_result(&value),
                model_time: codex_model_timestamp_from_result(&value),
            })
        } else {
            let value = serde_json::from_slice::<Value>(line).ok()?;
            Some(Self {
                usage: normalize_headless_codex_usage_value(&value)?,
                model: codex_model_from_result_value(&value),
                event_time: codex_timestamp_from_result_value(&value),
                model_time: codex_model_timestamp_from_result_value(&value),
            })
        }
    }
}

/// Tracks how far a forked session's leading events still match the history it
/// replayed from its parent.
#[derive(Default)]
pub(super) enum CodexReplayState {
    /// Comparing the child's leading usage against the parent's usage prefix.
    MatchingParent {
        prefixes: Vec<Vec<CodexRawUsage>>,
        child_id: String,
        index: usize,
    },
    /// The parent stream could not anchor the replay, so skip the leading burst
    /// that Codex rewrote to the fork instant. Carries the last skipped event so
    /// the run can be followed however long it takes to write.
    SkippingRewrittenBurst(TimestampMs),
    /// Past the replayed history: every remaining event is the child's own usage.
    #[default]
    Done,
}

impl CodexReplayState {
    pub(super) fn for_session(plan: &CodexReplayPlan, header: &CodexSessionMetadata) -> Self {
        let Some(prefixes) = plan.replay_prefixes(header) else {
            return Self::Done;
        };
        Self::MatchingParent {
            prefixes,
            child_id: header.session_id.clone().unwrap_or_default(),
            index: 0,
        }
    }

    /// Apply the same parent match and rewritten burst rule to batch reads
    /// and streaming chunks. The live reader owns only the unmatched prefix
    /// until the child's first independent turn.
    pub(super) fn skip(&mut self, path: &Path, event: &CodexTokenUsageEvent) -> bool {
        self.skip_with(event, |child| detect_rewritten_burst(path, child))
    }

    fn skip_with(
        &mut self,
        event: &CodexTokenUsageEvent,
        burst: impl Fn(&str) -> Option<TimestampMs>,
    ) -> bool {
        loop {
            match self {
                Self::MatchingParent {
                    prefixes,
                    child_id,
                    index,
                } => {
                    let usage = CodexRawUsage {
                        input_tokens: event.input_tokens,
                        cached_input_tokens: event.cached_input_tokens,
                        output_tokens: event.output_tokens,
                        reasoning_output_tokens: event.reasoning_output_tokens,
                        total_tokens: event.total_tokens,
                    };
                    // A partial copy can end first. Keep matching the other
                    // copies, without splicing together divergent histories.
                    prefixes.retain(|prefix| prefix.get(*index) == Some(&usage));
                    if !prefixes.is_empty() {
                        *index += 1;
                        if prefixes.iter().all(|prefix| prefix.len() == *index) {
                            *self = Self::Done;
                        }
                        return true;
                    }
                    // If the child did not copy even the first request, check
                    // for a rewritten burst at the instant the child forked.
                    *self = (*index == 0)
                        .then(|| burst(child_id))
                        .flatten()
                        .map_or(Self::Done, Self::SkippingRewrittenBurst);
                }
                Self::SkippingRewrittenBurst(previous) => {
                    if let Some(timestamp) = parse_ts_timestamp(&event.timestamp)
                        && (0..=CODEX_REWRITTEN_BURST_PAUSE_MS)
                            .contains(&(timestamp.as_millis() - previous.as_millis()))
                    {
                        *previous = timestamp;
                        return true;
                    }
                    *self = Self::Done;
                }
                Self::Done => return false,
            }
        }
    }
}

/// Longest pause tolerated inside a burst of replayed usage.
///
/// Codex rewrites a replayed history to the fork instant and writes it in one
/// go, so the burst is dense while the child's own first turn follows a real
/// pause. Across the fork logs this was measured against, bursts spanned 10 to
/// 40ms and the pause that followed ran from 5.8 to 15.3 seconds, so a second
/// sits two orders of magnitude above the one and well below the other.
///
/// Bucketing by the recorded second instead would split any burst written across
/// a second tick, leaving the remainder counted as the child's own usage.
pub(super) const CODEX_REWRITTEN_BURST_PAUSE_MS: i64 = 1_000;

/// Start of the replayed usage burst in the selected child session, if any.
///
/// A session that opens with two usage events written back to back replayed a
/// history it did not spend; one that pauses between them was recording its own
/// turns from the start.
fn detect_rewritten_burst(path: &Path, child_id: &str) -> Option<TimestampMs> {
    let mut reader = BufReader::new(fs::File::open(path).ok()?);
    let mut line = Vec::new();
    let mut headers = HeaderTracker::default();
    // The live reader can stop as soon as the second counter arrives.
    burst_start(std::iter::from_fn(|| {
        loop {
            line.clear();
            if reader.read_until(b'\n', &mut line).ok()? == 0 {
                return None;
            }
            if let Some(header) = headers.header(&line) {
                return Some(BurstEvent::Header(
                    header.session_id.as_deref() == Some(child_id),
                ));
            }
            if matches!(codex_line_usage_kind(&line), Some(CodexLineKind::Session))
                && let Some(timestamp) = session_usage_timestamp(&line)
            {
                return Some(BurstEvent::Usage(timestamp));
            }
        }
    }))
}

enum BurstEvent {
    Header(bool),
    Usage(TimestampMs),
}

fn recorded_burst(log: &super::cache::Log, child: &str) -> Option<TimestampMs> {
    burst_start(log.rows_at_offset(0).filter_map(|row| match row {
        Record::Header(header) => Some(BurstEvent::Header(
            header.session_id.as_deref() == Some(child),
        )),
        Record::Session(value) => value.usage_timestamp().map(BurstEvent::Usage),
        Record::Exec(_) => None,
    }))
}

fn burst_start(events: impl Iterator<Item = BurstEvent>) -> Option<TimestampMs> {
    let mut inside = false;
    let mut first: Option<TimestampMs> = None;
    for event in events {
        match event {
            BurstEvent::Header(true) => inside = true,
            BurstEvent::Header(false) if inside => break,
            BurstEvent::Usage(timestamp) if inside => {
                if let Some(first) = first {
                    return (0..=CODEX_REWRITTEN_BURST_PAUSE_MS)
                        .contains(&(timestamp.as_millis() - first.as_millis()))
                        .then_some(first);
                }
                first = Some(timestamp);
            }
            _ => {}
        }
    }
    None
}

// Context, tier and empty token_count rows configure the parser. They
// cannot end a fork preamble or establish a replay burst on their own.
fn session_usage_timestamp(line: &[u8]) -> Option<TimestampMs> {
    let value = serde_json::from_slice::<CodexSessionLogEntry<'_>>(line).ok()?;
    SessionRow::from_entry(&value)?.usage_timestamp()
}

fn has_session_tokens(usage: &CodexRawUsage) -> bool {
    usage.input_tokens != 0
        || usage.cached_input_tokens != 0
        || usage.output_tokens != 0
        || usage.reasoning_output_tokens != 0
}

pub(super) fn has_logged_usage(line: &[u8]) -> bool {
    // All supported shapes carry usage, last_token_usage or total_token_usage.
    // Avoid classifying large messages twice while a fork waits for its first
    // counter. Escaped field names still take the full parsing path.
    static USAGE: LazyLock<Finder<'static>> = LazyLock::new(|| Finder::new(b"usage"));
    if USAGE.find(line).is_none() && memchr::memchr(b'\\', line).is_none() {
        return false;
    }
    match codex_line_usage_kind(line) {
        Some(CodexLineKind::Session) => session_usage_timestamp(line).is_some(),
        Some(CodexLineKind::Headless) => match serde_json::from_slice::<CodexLogEntry<'_>>(line) {
            Ok(value) => normalize_headless_codex_usage(&value).is_some(),
            Err(_) => serde_json::from_slice::<Value>(line)
                .is_ok_and(|value| normalize_headless_codex_usage_value(&value).is_some()),
        },
        None => false,
    }
}

pub(super) enum ReadMode<'a> {
    Report,
    Anonymous(&'a mut CopyStarts),
    Parent {
        id: &'a str,
        offset: u64,
        through: Option<i64>,
        starts: Option<&'a mut CopyStarts>,
    },
}

/// Visits every usage event in a Codex session log.
pub(super) fn visit_codex_session_file(
    sessions_dir: &Path,
    path: &Path,
    plan: &CodexReplayPlan,
    mut visit: impl FnMut(CodexTokenUsageEvent, Position) -> Result<()>,
) -> Result<()> {
    visit_timed_file(
        sessions_dir,
        path,
        plan,
        ReadMode::Report,
        |event, position, _| visit(event, position),
    )
}

pub(super) fn visit_timed_file(
    sessions_dir: &Path,
    path: &Path,
    plan: &CodexReplayPlan,
    mode: ReadMode<'_>,
    visit: impl FnMut(CodexTokenUsageEvent, Position, bool) -> Result<()>,
) -> Result<()> {
    visit_timed_log(sessions_dir, path, plan, &plan.log(path), mode, visit)
}

pub(super) fn visit_timed_log(
    sessions_dir: &Path,
    path: &Path,
    plan: &CodexReplayPlan,
    log: &super::cache::Log,
    mut mode: ReadMode<'_>,
    mut visit: impl FnMut(CodexTokenUsageEvent, Position, bool) -> Result<()>,
) -> Result<()> {
    let rows = log.rows_at_offset(match mode {
        ReadMode::Parent { offset, .. } => offset,
        _ => 0,
    });
    let session_id = codex_session_id(sessions_dir, path);
    let home_tier = match mode {
        ReadMode::Report => plan.home_tiers.for_directory(sessions_dir),
        ReadMode::Anonymous(_) | ReadMode::Parent { .. } => None,
    };
    let mut previous_totals = None;
    let mut current_model: Option<String> = None;
    let mut current_model_is_fallback = false;
    let mut current_service_tier = None;
    let mut fallback_timestamp = None;
    let mut replay = CodexReplayState::default();
    let mut active_session = None;
    let mut first = None;
    let mut origin = None;
    let through = match mode {
        ReadMode::Parent { through, .. } => through,
        _ => None,
    };
    let mut past_fork = false;

    for row in rows {
        if let Record::Header(header) = row
            && let Some(id) = header.session_id.as_deref()
        {
            if let ReadMode::Parent { id: requested, .. } = mode
                && id != requested
            {
                break;
            }
            // The first header also ends any anonymous segment preceding it.
            if active_session != Some(id) {
                previous_totals = None;
                first = None;
                current_model = None;
                current_model_is_fallback = false;
                current_service_tier = None;
                if let ReadMode::Report = mode {
                    replay = CodexReplayState::for_session(plan, header);
                }
            }
            active_session = Some(id);
            origin = header.origin;
            continue;
        }
        if matches!(mode, ReadMode::Parent { .. }) && active_session.is_none() {
            // The indexed header disappeared between discovery and open.
            break;
        }
        let mut visit_filtered =
            |mut event: CodexTokenUsageEvent, position: Position, timed: bool| {
                // A parent can continue for hours after a fork. The first
                // event beyond the boundary ends this prefix, even if later
                // timestamps happen to move backwards.
                if through.is_some_and(|at| {
                    parse_ts_timestamp(&event.timestamp)
                        .is_some_and(|timestamp| timestamp.as_millis() > at)
                }) {
                    past_fork = true;
                    return Ok(());
                }
                if replay.skip_with(&event, |child| recorded_burst(log, child)) {
                    return Ok(());
                }
                event.service_tier = event.service_tier.or(home_tier);
                visit(event, position, timed)
            };
        match row {
            Record::Header(..) => continue,
            Record::Session(value) => {
                match &mut mode {
                    ReadMode::Report if previous_totals.is_none() => {
                        if let Some(context) =
                            opening_context(path, active_session, origin, &value, || plan)
                        {
                            previous_totals = Some(context.restore(
                                &mut current_model,
                                &mut current_model_is_fallback,
                                &mut current_service_tier,
                            ));
                        }
                    }
                    ReadMode::Parent {
                        starts: Some(starts),
                        ..
                    }
                    | ReadMode::Anonymous(starts) => {
                        if let Some(key) = Opening::new(origin, &value) {
                            if let Some(baseline) = previous_totals {
                                if first != Some(key) {
                                    starts.note(
                                        key,
                                        baseline,
                                        current_model
                                            .as_deref()
                                            .filter(|_| !current_model_is_fallback),
                                        current_service_tier,
                                    );
                                }
                            } else {
                                first = Some(key);
                            }
                        }
                    }
                    _ => {}
                }
                visit_codex_session_entry(
                    &session_id,
                    &value,
                    &mut previous_totals,
                    &mut current_model,
                    &mut current_model_is_fallback,
                    &mut current_service_tier,
                    &mut |event, position| {
                        visit_filtered(
                            event,
                            Position {
                                counter: position,
                                origin,
                            },
                            true,
                        )
                    },
                )?;
            }
            Record::Exec(value) => add_codex_exec_event(
                &session_id,
                &value,
                fallback_timestamp.get_or_insert_with(|| modified_timestamp(log.modified)),
                &mut current_model,
                &mut current_model_is_fallback,
                &mut |event, timed| visit_filtered(event, Position::default(), timed),
            )?,
        }
        if past_fork {
            break;
        }
    }
    Ok(())
}

pub(super) fn visit_codex_session_entry(
    session_id: &str,
    value: &SessionRow,
    previous_totals: &mut Option<CodexBaseline>,
    current_model: &mut Option<String>,
    current_model_is_fallback: &mut bool,
    current_service_tier: &mut Option<CodexServiceTier>,
    visit: &mut impl FnMut(CodexTokenUsageEvent, u64) -> Result<()>,
) -> Result<()> {
    let (timestamp, parsed_model, last, mut total_usage) = match value {
        SessionRow::Model(model) => {
            *current_model = Some(model.clone());
            *current_model_is_fallback = false;
            return Ok(());
        }
        SessionRow::Tier(tier) => {
            *current_service_tier = *tier;
            return Ok(());
        }
        SessionRow::Count {
            timestamp,
            model,
            last,
            total,
        } => (timestamp, model, *last, *total),
    };
    let previous = previous_totals
        .as_ref()
        .map(|p| p.before(total_usage.as_ref()));
    let mut initial_report = None;
    if let Some(current) = &mut total_usage {
        let reported = current.total_tokens;
        reconcile_codex_total(current, previous.as_ref(), last.as_ref());
        if previous.is_none() && current.total_tokens != reported {
            initial_report = Some(reported);
        }
    }
    let cumulative_advanced = total_usage.is_none() || total_usage != previous;
    let raw_usage = last.filter(|_| cumulative_advanced).or_else(|| {
        total_usage
            .as_ref()
            .map(|usage| subtract_codex_raw_usage(usage, previous.as_ref()))
    });
    if cumulative_advanced && let Some(usage) = total_usage {
        *previous_totals = Some(CodexBaseline {
            usage,
            initial_report,
        });
    }
    let Some(raw_usage) = raw_usage else {
        return Ok(());
    };
    if !has_session_tokens(&raw_usage) {
        return Ok(());
    }

    let (model, is_fallback_model) = resolve_codex_usage_model(
        parsed_model.clone(),
        timestamp,
        current_model,
        current_model_is_fallback,
    );

    // Equal deltas at one timestamp may be separate requests. Use the
    // position in the cumulative counter to distinguish them across copies.
    // Use the ending position so zero is reserved for an unknown position.
    // A partial copy may infer a correction from its explicit turn while
    // a complete log establishes a different reporting convention. Match
    // those positions at least as far along as the recorded components.
    // This key is private to deduplication, separate from the billed total.
    let position = total_usage.map_or(0, |usage| {
        usage
            .total_tokens
            .max(usage.input_tokens.saturating_add(usage.output_tokens))
    });
    visit(
        CodexTokenUsageEvent {
            session_id: session_id.to_string(),
            timestamp: timestamp.clone(),
            model,
            input_tokens: raw_usage.input_tokens,
            cached_input_tokens: raw_usage.cached_input_tokens.min(raw_usage.input_tokens),
            output_tokens: raw_usage.output_tokens,
            reasoning_output_tokens: raw_usage.reasoning_output_tokens,
            total_tokens: raw_usage.total_tokens,
            is_fallback_model,
            service_tier: *current_service_tier,
        },
        position,
    )
}

pub(super) fn add_codex_exec_event(
    session_id: &str,
    value: &ExecRow,
    fallback_timestamp: &str,
    current_model: &mut Option<String>,
    current_model_is_fallback: &mut bool,
    visit: &mut impl FnMut(CodexTokenUsageEvent, bool) -> Result<()>,
) -> Result<()> {
    let raw_usage = value.usage;
    let (model, is_fallback_model) = resolve_codex_usage_model(
        value.model.clone(),
        value.model_time.as_deref().unwrap_or(fallback_timestamp),
        current_model,
        current_model_is_fallback,
    );
    visit(
        CodexTokenUsageEvent {
            session_id: session_id.to_string(),
            timestamp: value
                .event_time
                .as_deref()
                .unwrap_or(fallback_timestamp)
                .to_owned(),
            model,
            input_tokens: raw_usage.input_tokens,
            cached_input_tokens: raw_usage.cached_input_tokens.min(raw_usage.input_tokens),
            output_tokens: raw_usage.output_tokens,
            reasoning_output_tokens: raw_usage.reasoning_output_tokens,
            total_tokens: raw_usage.total_tokens,
            is_fallback_model,
            service_tier: None,
        },
        value.event_time.is_some(),
    )
}

fn codex_service_tier(value: &str) -> Option<CodexServiceTier> {
    match value {
        // Both spellings mean non-priority pricing and occur in the same Codex
        // version on the same day; which one is written depends on the client
        // (Codex Desktop writes "standard"), not on the CLI version.
        "default" | "standard" => Some(CodexServiceTier::Standard),
        "fast" | "priority" => Some(CodexServiceTier::Fast),
        _ => None,
    }
}

pub(super) fn codex_line_usage_kind(line: &[u8]) -> Option<CodexLineKind> {
    let has_event_msg = EVENT_MSG_TYPE_FINDER.find(line).is_some();
    let has_token_count = has_event_msg && TOKEN_COUNT_TYPE_FINDER.find(line).is_some();
    let has_thread_settings_applied =
        has_event_msg && THREAD_SETTINGS_APPLIED_TYPE_FINDER.find(line).is_some();
    if TURN_CONTEXT_TYPE_FINDER.find(line).is_some()
        || has_token_count
        || has_thread_settings_applied
    {
        return Some(CodexLineKind::Session);
    }
    // A compact type elsewhere in a record does not establish the formatting
    // of its other fields. Scan the keys after the common compact fast path;
    // typed deserialization below still validates the actual event structure.
    let (has_turn_context, has_event_msg, has_token_count, has_thread_settings_applied) =
        codex_line_type_flags(line);
    if has_turn_context || (has_event_msg && (has_token_count || has_thread_settings_applied)) {
        return Some(CodexLineKind::Session);
    }
    if USAGE_KEY_FINDER.find(line).is_some()
        || INPUT_TOKENS_KEY_FINDER.find(line).is_some()
        || PROMPT_TOKENS_KEY_FINDER.find(line).is_some()
    {
        return Some(CodexLineKind::Headless);
    }
    None
}

fn codex_line_type_flags(line: &[u8]) -> (bool, bool, bool, bool) {
    let mut start = 0;
    let mut has_turn_context = false;
    let mut has_event_msg = false;
    let mut has_token_count = false;
    let mut has_thread_settings_applied = false;
    while let Some(index) = line
        .get(start..)
        .and_then(|remaining| TYPE_KEY_FINDER.find(remaining))
    {
        let key_start = start + index;
        let mut cursor = skip_json_whitespace(line, key_start + br#""type""#.len());
        if line.get(cursor) != Some(&b':') {
            start = key_start + br#""type""#.len();
            continue;
        }
        cursor = skip_json_whitespace(line, cursor + 1);
        if line.get(cursor) != Some(&b'"') {
            start = cursor.saturating_add(1);
            continue;
        }
        cursor += 1;
        has_turn_context |= json_string_value_matches(line, cursor, b"turn_context");
        has_event_msg |= json_string_value_matches(line, cursor, b"event_msg");
        has_token_count |= json_string_value_matches(line, cursor, b"token_count");
        has_thread_settings_applied |=
            json_string_value_matches(line, cursor, b"thread_settings_applied");
        if has_turn_context || (has_event_msg && (has_token_count || has_thread_settings_applied)) {
            return (
                has_turn_context,
                has_event_msg,
                has_token_count,
                has_thread_settings_applied,
            );
        }
        start = cursor.saturating_add(1);
    }
    (
        has_turn_context,
        has_event_msg,
        has_token_count,
        has_thread_settings_applied,
    )
}

fn json_string_value_matches(line: &[u8], start: usize, value: &[u8]) -> bool {
    line.get(start..start + value.len())
        .is_some_and(|candidate| candidate == value)
        && line.get(start + value.len()) == Some(&b'"')
}

fn skip_json_whitespace(line: &[u8], mut index: usize) -> usize {
    while matches!(line.get(index), Some(b' ' | b'\n' | b'\r' | b'\t')) {
        index += 1;
    }
    index
}

fn codex_session_timestamp(value: Option<&CodexTimestamp<'_>>) -> Option<String> {
    match value? {
        CodexTimestamp::String(text) => {
            let text = text.trim();
            (!text.is_empty()).then(|| text.to_string())
        }
        CodexTimestamp::Number(_) => normalize_codex_timestamp(value),
    }
}

fn parsed_model_is_missing(
    model: &Option<String>,
    current_model: &Option<String>,
    current_model_is_fallback: bool,
) -> bool {
    model.is_some() && current_model.is_some() && current_model_is_fallback
}

fn resolve_codex_usage_model(
    parsed_model: Option<String>,
    timestamp: &str,
    current_model: &mut Option<String>,
    current_model_is_fallback: &mut bool,
) -> (Option<String>, bool) {
    if let Some(model) = parsed_model.as_ref() {
        *current_model = Some(model.clone());
        *current_model_is_fallback = false;
    }
    let mut is_fallback_model = false;
    let model = parsed_model.or_else(|| current_model.clone()).or_else(|| {
        is_fallback_model = true;
        *current_model_is_fallback = true;
        *current_model = Some("gpt-5".to_string());
        current_model.clone()
    });
    if parsed_model_is_missing(&model, current_model, *current_model_is_fallback) {
        is_fallback_model = true;
    }
    let model = model.map(|model| {
        codex_log_model_fallback(&model, timestamp)
            .map(|fallback| {
                is_fallback_model = true;
                fallback.to_string()
            })
            .unwrap_or(model)
    });
    (model, is_fallback_model)
}

fn codex_log_model_fallback(model: &str, timestamp: &str) -> Option<&'static str> {
    if model != CODEX_AUTO_REVIEW_MODEL {
        return None;
    }
    let Some(date) = codex_timestamp_date(timestamp) else {
        return Some("gpt-5");
    };
    Some(
        codex_auto_review_fallback_models()
            .iter()
            .find_map(|fallback| (date >= fallback.released_on).then_some(fallback.model))
            .unwrap_or("gpt-5"),
    )
}

fn codex_auto_review_fallback_models() -> &'static [CodexAutoReviewFallback<'static>] {
    CODEX_AUTO_REVIEW_FALLBACK_MODELS.as_slice()
}

fn codex_timestamp_date(timestamp: &str) -> Option<&str> {
    let date = timestamp.get(..10)?;
    let bytes = date.as_bytes();
    if !(bytes.len() == 10
        && bytes[0..4].iter().all(u8::is_ascii_digit)
        && bytes[4] == b'-'
        && bytes[5..7].iter().all(u8::is_ascii_digit)
        && bytes[7] == b'-'
        && bytes[8..10].iter().all(u8::is_ascii_digit))
    {
        return None;
    }
    let year = codex_date_part(&bytes[0..4])?;
    let month = codex_date_part(&bytes[5..7])?;
    let day = codex_date_part(&bytes[8..10])?;
    let max_day = codex_days_in_month(year, month)?;
    (day >= 1 && day <= max_day).then_some(date)
}

fn codex_date_part(bytes: &[u8]) -> Option<u16> {
    bytes.iter().try_fold(0u16, |value, byte| {
        let digit = byte.checked_sub(b'0')?;
        (digit <= 9).then_some(value * 10 + u16::from(digit))
    })
}

fn codex_days_in_month(year: u16, month: u16) -> Option<u16> {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => Some(31),
        4 | 6 | 9 | 11 => Some(30),
        2 if codex_is_leap_year(year) => Some(29),
        2 => Some(28),
        _ => None,
    }
}

fn codex_is_leap_year(year: u16) -> bool {
    year.is_multiple_of(4) && !year.is_multiple_of(100) || year.is_multiple_of(400)
}

pub(super) fn codex_session_id(sessions_dir: &Path, path: &Path) -> String {
    let relative = path.strip_prefix(sessions_dir).unwrap_or(path);
    let mut session_id = relative
        .with_extension("")
        .components()
        .filter_map(|component| component.as_os_str().to_str())
        .collect::<Vec<_>>()
        .join("/");
    if session_id.is_empty() {
        session_id = "unknown".to_string();
    }
    session_id
}

fn codex_model_from_payload(value: &CodexPayload<'_>) -> Option<String> {
    codex_model_from_parts(
        value.model.as_ref(),
        value.model_name.as_ref(),
        value.metadata.as_ref(),
    )
}

fn codex_model_from_info(value: &CodexInfo<'_>) -> Option<String> {
    codex_model_from_parts(
        value.model.as_ref(),
        value.model_name.as_ref(),
        value.metadata.as_ref(),
    )
}

fn codex_model_from_result(value: &CodexLogEntry<'_>) -> Option<String> {
    codex_model_from_entry(value)
        .or_else(|| value.data.as_ref().and_then(codex_model_from_result_fields))
        .or_else(|| {
            value
                .result
                .as_ref()
                .and_then(codex_model_from_result_fields)
        })
        .or_else(|| {
            value
                .response
                .as_ref()
                .and_then(codex_model_from_result_fields)
        })
}

fn codex_model_from_result_fields(value: &CodexResultFields<'_>) -> Option<String> {
    codex_model_from_parts(
        value.model.as_ref(),
        value.model_name.as_ref(),
        value.metadata.as_ref(),
    )
}

fn codex_model_from_entry(value: &CodexLogEntry<'_>) -> Option<String> {
    codex_model_from_parts(
        value.model.as_ref(),
        value.model_name.as_ref(),
        value.metadata.as_ref(),
    )
}

fn codex_model_from_parts(
    model: Option<&Cow<'_, str>>,
    model_name: Option<&Cow<'_, str>>,
    metadata: Option<&CodexModelMetadata<'_>>,
) -> Option<String> {
    non_empty_cow_string(model)
        .or_else(|| non_empty_cow_string(model_name))
        .or_else(|| metadata.and_then(|metadata| non_empty_cow_string(metadata.model.as_ref())))
}

fn codex_model_from_result_value(value: &Value) -> Option<String> {
    codex_model_from_value_fields(value)
        .or_else(|| value.get("data").and_then(codex_model_from_value_fields))
        .or_else(|| value.get("result").and_then(codex_model_from_value_fields))
        .or_else(|| {
            value
                .get("response")
                .and_then(codex_model_from_value_fields)
        })
}

fn codex_model_from_value_fields(value: &Value) -> Option<String> {
    non_empty_value_string(value.get("model"))
        .or_else(|| non_empty_value_string(value.get("model_name")))
        .or_else(|| {
            value
                .get("metadata")
                .and_then(|metadata| non_empty_value_string(metadata.get("model")))
        })
}

fn non_empty_cow_string(value: Option<&Cow<'_, str>>) -> Option<String> {
    value.and_then(|text| {
        let text = text.trim();
        (!text.is_empty()).then(|| text.to_string())
    })
}

fn non_empty_value_string(value: Option<&Value>) -> Option<String> {
    value.and_then(Value::as_str).and_then(|text| {
        let text = text.trim();
        (!text.is_empty()).then(|| text.to_string())
    })
}

fn usage_from_result(value: &CodexLogEntry<'_>) -> Option<CodexRawUsage> {
    value
        .usage
        .as_ref()
        .copied()
        .or_else(|| {
            value
                .data
                .as_ref()
                .and_then(|data| data.usage.as_ref().copied())
        })
        .or_else(|| {
            value
                .result
                .as_ref()
                .and_then(|result| result.usage.as_ref().copied())
        })
        .or_else(|| {
            value
                .response
                .as_ref()
                .and_then(|response| response.usage.as_ref().copied())
        })
}

fn usage_from_result_value(value: &Value) -> Option<CodexRawUsage> {
    usage_from_value(value.get("usage"))
        .or_else(|| {
            value
                .get("data")
                .and_then(|data| usage_from_value(data.get("usage")))
        })
        .or_else(|| {
            value
                .get("result")
                .and_then(|result| usage_from_value(result.get("usage")))
        })
        .or_else(|| {
            value
                .get("response")
                .and_then(|response| usage_from_value(response.get("usage")))
        })
}

fn usage_from_value(value: Option<&Value>) -> Option<CodexRawUsage> {
    serde_json::from_value(value?.clone()).ok()
}

fn codex_timestamp_from_result(value: &CodexLogEntry<'_>) -> Option<String> {
    normalize_codex_timestamp(value.timestamp.as_ref())
        .or_else(|| normalize_codex_timestamp(value.created_at.as_ref()))
        .or_else(|| normalize_codex_timestamp(value.created_at_camel.as_ref()))
        .or_else(|| {
            value
                .data
                .as_ref()
                .and_then(|data| normalize_result_fields_timestamp(data))
        })
        .or_else(|| {
            value
                .result
                .as_ref()
                .and_then(|result| normalize_result_fields_timestamp(result))
        })
        .or_else(|| {
            value
                .response
                .as_ref()
                .and_then(|response| normalize_result_fields_timestamp(response))
        })
}

fn codex_model_timestamp_from_result(value: &CodexLogEntry<'_>) -> Option<String> {
    raw_or_normalized_codex_timestamp(value.timestamp.as_ref())
        .or_else(|| raw_or_normalized_codex_timestamp(value.created_at.as_ref()))
        .or_else(|| raw_or_normalized_codex_timestamp(value.created_at_camel.as_ref()))
        .or_else(|| {
            value
                .data
                .as_ref()
                .and_then(raw_or_normalized_result_fields_timestamp)
        })
        .or_else(|| {
            value
                .result
                .as_ref()
                .and_then(raw_or_normalized_result_fields_timestamp)
        })
        .or_else(|| {
            value
                .response
                .as_ref()
                .and_then(raw_or_normalized_result_fields_timestamp)
        })
}

fn codex_timestamp_from_result_value(value: &Value) -> Option<String> {
    normalize_value_fields_timestamp(value)
        .or_else(|| value.get("data").and_then(normalize_value_fields_timestamp))
        .or_else(|| {
            value
                .get("result")
                .and_then(normalize_value_fields_timestamp)
        })
        .or_else(|| {
            value
                .get("response")
                .and_then(normalize_value_fields_timestamp)
        })
}

fn codex_model_timestamp_from_result_value(value: &Value) -> Option<String> {
    raw_or_normalized_value_fields_timestamp(value)
        .or_else(|| {
            value
                .get("data")
                .and_then(raw_or_normalized_value_fields_timestamp)
        })
        .or_else(|| {
            value
                .get("result")
                .and_then(raw_or_normalized_value_fields_timestamp)
        })
        .or_else(|| {
            value
                .get("response")
                .and_then(raw_or_normalized_value_fields_timestamp)
        })
}

fn normalize_result_fields_timestamp(value: &CodexResultFields<'_>) -> Option<String> {
    normalize_codex_timestamp(value.timestamp.as_ref())
        .or_else(|| normalize_codex_timestamp(value.created_at.as_ref()))
        .or_else(|| normalize_codex_timestamp(value.created_at_camel.as_ref()))
}

fn raw_or_normalized_result_fields_timestamp(value: &CodexResultFields<'_>) -> Option<String> {
    raw_or_normalized_codex_timestamp(value.timestamp.as_ref())
        .or_else(|| raw_or_normalized_codex_timestamp(value.created_at.as_ref()))
        .or_else(|| raw_or_normalized_codex_timestamp(value.created_at_camel.as_ref()))
}

fn normalize_value_fields_timestamp(value: &Value) -> Option<String> {
    normalize_value_timestamp(value.get("timestamp"))
        .or_else(|| normalize_value_timestamp(value.get("created_at")))
        .or_else(|| normalize_value_timestamp(value.get("createdAt")))
}

fn raw_or_normalized_value_fields_timestamp(value: &Value) -> Option<String> {
    raw_or_normalized_value_timestamp(value.get("timestamp"))
        .or_else(|| raw_or_normalized_value_timestamp(value.get("created_at")))
        .or_else(|| raw_or_normalized_value_timestamp(value.get("createdAt")))
}

fn raw_or_normalized_codex_timestamp(value: Option<&CodexTimestamp<'_>>) -> Option<String> {
    match value? {
        CodexTimestamp::String(text) => {
            let text = text.trim();
            if text.is_empty() {
                return None;
            }
            if codex_timestamp_date(text).is_some() {
                return Some(text.to_string());
            }
            // Malformed string: try parsing-based normalization. If that also
            // fails, return None so the caller's `or_else` chain can try the
            // next available timestamp field instead of locking in a string
            // that downstream date resolution will reject.
            normalize_codex_timestamp(value)
        }
        CodexTimestamp::Number(_) => normalize_codex_timestamp(value),
    }
}

fn normalize_codex_timestamp(value: Option<&CodexTimestamp<'_>>) -> Option<String> {
    match value? {
        CodexTimestamp::String(text) => {
            let text = text.trim();
            if text.is_empty() {
                return None;
            }
            crate::parse_ts_timestamp(text).map(crate::format_rfc3339_millis)
        }
        CodexTimestamp::Number(raw) => {
            let millis = if *raw > 10_000_000_000 {
                *raw
            } else {
                raw.checked_mul(1_000)?
            };
            Some(crate::format_rfc3339_millis(TimestampMs::from_millis(
                millis.min(i64::MAX as u64) as i64,
            )))
        }
    }
}

fn raw_or_normalized_value_timestamp(value: Option<&Value>) -> Option<String> {
    let value = value?;
    if let Some(text) = value.as_str() {
        let text = text.trim();
        if text.is_empty() {
            return None;
        }
        if codex_timestamp_date(text).is_some() {
            return Some(text.to_string());
        }
        // Malformed string: try parsing-based normalization. If that also
        // fails, return None so the caller's `or_else` chain can try the
        // next available timestamp field instead of locking in a string
        // that downstream date resolution will reject.
        return normalize_value_timestamp(Some(value));
    }
    normalize_value_timestamp(Some(value))
}

/// Reads a Codex timestamp field that can hold an RFC3339 string or an epoch
/// number, using the same normalization as session events.
pub(super) fn codex_value_timestamp(value: Option<&Value>) -> Option<TimestampMs> {
    normalize_value_timestamp(value)
        .as_deref()
        .and_then(crate::parse_ts_timestamp)
}

fn normalize_value_timestamp(value: Option<&Value>) -> Option<String> {
    let value = value?;
    if let Some(text) = value.as_str() {
        let text = text.trim();
        if text.is_empty() {
            return None;
        }
        return crate::parse_ts_timestamp(text).map(crate::format_rfc3339_millis);
    }
    let raw = value.as_u64()?;
    let millis = if raw > 10_000_000_000 {
        raw
    } else {
        raw.checked_mul(1_000)?
    };
    Some(crate::format_rfc3339_millis(TimestampMs::from_millis(
        millis.min(i64::MAX as u64) as i64,
    )))
}

fn normalize_headless_codex_usage(value: &CodexLogEntry<'_>) -> Option<CodexRawUsage> {
    let usage = usage_from_result(value)?;
    if usage.input_tokens == 0
        && usage.cached_input_tokens == 0
        && usage.output_tokens == 0
        && usage.reasoning_output_tokens == 0
        && usage.total_tokens == 0
    {
        return None;
    }
    Some(usage)
}

fn normalize_headless_codex_usage_value(value: &Value) -> Option<CodexRawUsage> {
    let usage = usage_from_result_value(value)?;
    if usage.input_tokens == 0
        && usage.cached_input_tokens == 0
        && usage.output_tokens == 0
        && usage.reasoning_output_tokens == 0
        && usage.total_tokens == 0
    {
        return None;
    }
    Some(usage)
}

pub(super) fn file_modified_timestamp(path: &Path) -> String {
    modified_timestamp(
        fs::metadata(path)
            .and_then(|metadata| metadata.modified())
            .ok(),
    )
}

pub(super) fn modified_timestamp(modified: Option<std::time::SystemTime>) -> String {
    modified
        .and_then(|modified| modified.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| {
            crate::format_rfc3339_millis(TimestampMs::from_millis(
                duration.as_millis().min(i64::MAX as u128) as i64,
            ))
        })
        .unwrap_or_else(|| crate::format_rfc3339_millis(TimestampMs::UNIX_EPOCH))
}

// Exports may start at a later cumulative checkpoint. A headerless
// fragment has no origin, so only an unambiguous match on the time and
// every raw counter can supply the missing predecessor.
#[derive(Clone, Copy, Hash, PartialEq, Eq)]
pub(super) struct Opening {
    origin: Option<Origin>,
    at: TimestampMs,
    usage: CodexRawUsage,
}

impl Opening {
    pub(super) fn unresolved(origin: Option<Origin>, value: &SessionRow) -> Option<Box<Self>> {
        let key = Self::new(origin, value)?;
        let SessionRow::Count { last, .. } = value else {
            return None;
        };
        // A complete first turn is already its own baseline.
        (*last != Some(key.usage)).then(|| Box::new(key))
    }

    pub(super) fn context<'a>(
        &self,
        plan: &'a CodexReplayPlan,
        id: Option<&str>,
    ) -> Option<&'a CopyContext> {
        match plan.copy_starts(id)?.entries.get(self)? {
            Evidence::Found(context) => Some(context),
            _ => None,
        }
    }

    fn new(origin: Option<Origin>, value: &SessionRow) -> Option<Self> {
        let SessionRow::Count {
            timestamp,
            total: Some(usage),
            ..
        } = value
        else {
            return None;
        };
        let usage = *usage;
        let at = parse_ts_timestamp(timestamp)?;
        Some(Self { origin, at, usage })
    }
}

#[derive(PartialEq, Eq)]
pub(super) struct CopyContext {
    baseline: CodexBaseline,
    model: Option<String>,
    tier: Option<CodexServiceTier>,
}

impl CopyContext {
    pub(super) fn restore(
        &self,
        model: &mut Option<String>,
        fallback: &mut bool,
        tier: &mut Option<CodexServiceTier>,
    ) -> CodexBaseline {
        if let Some(reliable) = &self.model {
            *model = Some(reliable.clone());
            *fallback = false;
        }
        if tier.is_none() {
            *tier = self.tier;
        }
        self.baseline
    }
}

#[derive(Default)]
enum Evidence {
    #[default]
    Wanted,
    Found(CopyContext),
    Ambiguous,
}

#[derive(Default)]
pub(super) struct CopyStarts {
    anonymous: bool,
    entries: crate::fast::FxHashMap<Opening, Evidence>,
}

impl CopyStarts {
    // Keep at most one entry per opening. A partial copy can start on an
    // ordinary turn, an idle checkpoint, or a reset. Restore the exact
    // state from the source and let the usual parser distinguish them.
    pub(super) fn collect<'a>(
        plan: &CodexReplayPlan,
        files: impl Iterator<Item = (&'a Path, &'a Path, u64)> + Clone,
        id: Option<&str>,
    ) -> Self {
        let mut starts = Self {
            anonymous: id.is_none(),
            ..Self::default()
        };
        for (path, _, offset) in files.clone() {
            if let Some(opening) = file_opening(plan.log(path).rows_at_offset(offset), id) {
                starts.entries.entry(opening).or_default();
            }
        }
        if !starts.entries.is_empty() {
            for (path, dir, offset) in files {
                let mode = match id {
                    Some(id) => ReadMode::Parent {
                        id,
                        offset,
                        through: None,
                        starts: Some(&mut starts),
                    },
                    None => ReadMode::Anonymous(&mut starts),
                };
                let _ = visit_timed_file(dir, path, plan, mode, |_, _, _| Ok(()));
            }
        }
        starts
    }

    fn note(
        &mut self,
        key: Opening,
        baseline: CodexBaseline,
        model: Option<&str>,
        tier: Option<CodexServiceTier>,
    ) {
        let key = if self.anonymous {
            Opening {
                origin: None,
                ..key
            }
        } else {
            key
        };
        let Some(entry) = self.entries.get_mut(&key) else {
            return;
        };
        let context = CopyContext {
            baseline,
            model: model.map(str::to_owned),
            tier,
        };
        match entry {
            Evidence::Wanted => *entry = Evidence::Found(context),
            Evidence::Found(old) if old.baseline != context.baseline => {
                *entry = Evidence::Ambiguous
            }
            Evidence::Found(old) => {
                if old.model != context.model {
                    old.model = None;
                }
                if old.tier != context.tier {
                    old.tier = None;
                }
            }
            Evidence::Ambiguous => {}
        }
    }
}

fn plan_filename_matches(path: &Path, id: &str) -> bool {
    id.len() == 36
        && path
            .file_stem()
            .and_then(|name| name.to_str())
            .is_some_and(|stem| stem.starts_with("rollout-") && stem.ends_with(id))
}

pub(super) fn opening_context<'a>(
    path: &Path,
    id: Option<&str>,
    origin: Option<Origin>,
    value: &SessionRow,
    plan: impl FnOnce() -> &'a CodexReplayPlan,
) -> Option<&'a CopyContext> {
    let key = Opening::new(origin, value)?;
    if matches!(value, SessionRow::Count { last: Some(last), .. } if *last == key.usage)
        && id.is_some_and(|id| plan_filename_matches(path, id))
    {
        return None;
    }
    key.context(plan(), id)
}

fn file_opening<'a>(rows: impl Iterator<Item = Record<'a>>, id: Option<&str>) -> Option<Opening> {
    let mut origin = None;
    for row in rows {
        match row {
            Record::Header(header) => {
                if id.is_none() || header.session_id.as_deref() != id {
                    return None;
                }
                origin = header.origin;
            }
            Record::Session(value) => {
                if let Some(key) = Opening::new(origin, &value) {
                    return Some(key);
                }
            }
            Record::Exec(_) => {}
        }
    }
    None
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct CodexBaseline {
    usage: CodexRawUsage,
    // A partial copy can start on a turn that only appears to have fallen.
    // Keep its original reading until the next distinct counter arrives.
    initial_report: Option<u64>,
}

impl CodexBaseline {
    fn before(&self, next: Option<&CodexRawUsage>) -> CodexRawUsage {
        let mut prior = self.usage;
        // A partial copy can start mid-session with a different reporting
        // convention. Use the original baseline unless the next increase
        // agrees with the inferred one.
        if let (Some(raw), Some(next)) = (self.initial_report, next)
            && next.total_tokens > raw
            && next.input_tokens >= prior.input_tokens
            && next.output_tokens >= prior.output_tokens
            && (next.input_tokens - prior.input_tokens)
                .checked_add(next.output_tokens - prior.output_tokens)
                .and_then(|growth| prior.total_tokens.checked_add(growth))
                != Some(next.total_tokens)
        {
            prior.total_tokens = raw;
        }
        prior
    }
}

// A falling cumulative total can inflate the next delta. Repair both the
// baseline and the counter position used to match copies of the same turn.
fn reconcile_codex_total(
    current: &mut CodexRawUsage,
    previous: Option<&CodexRawUsage>,
    last: Option<&CodexRawUsage>,
) {
    let components = current.input_tokens.saturating_add(current.output_tokens);
    if current.total_tokens >= components {
        return;
    }
    let Some(last) = last else {
        if let Some(previous) = previous
            && current.total_tokens < previous.total_tokens
            && current.input_tokens >= previous.input_tokens
            && current.output_tokens >= previous.output_tokens
            && previous.total_tokens == previous.input_tokens.saturating_add(previous.output_tokens)
        {
            current.total_tokens = components;
        }
        return;
    };

    // An archived suffix may start on this very turn. Its explicit delta
    // can recover the same prior position even without the preceding row.
    // If the turn is a reset, it covers the full counter and starts at zero.
    let (Some(input), Some(output)) = (
        current.input_tokens.checked_sub(last.input_tokens),
        current.output_tokens.checked_sub(last.output_tokens),
    ) else {
        return;
    };
    let start = input.saturating_add(output);
    let end = start.saturating_add(last.total_tokens);
    if current.total_tokens < start
        && previous.is_none_or(|p| {
            (p.input_tokens == input && p.output_tokens == output && p.total_tokens == start)
                || (p.input_tokens == current.input_tokens
                    && p.output_tokens == current.output_tokens
                    && p.total_tokens == end)
        })
    {
        current.total_tokens = end;
    }
}

fn subtract_codex_raw_usage(
    current: &CodexRawUsage,
    previous: Option<&CodexRawUsage>,
) -> CodexRawUsage {
    CodexRawUsage {
        input_tokens: current
            .input_tokens
            .saturating_sub(previous.map_or(0, |usage| usage.input_tokens)),
        cached_input_tokens: current
            .cached_input_tokens
            .saturating_sub(previous.map_or(0, |usage| usage.cached_input_tokens)),
        output_tokens: current
            .output_tokens
            .saturating_sub(previous.map_or(0, |usage| usage.output_tokens)),
        reasoning_output_tokens: current
            .reasoning_output_tokens
            .saturating_sub(previous.map_or(0, |usage| usage.reasoning_output_tokens)),
        total_tokens: current
            .total_tokens
            .saturating_sub(previous.map_or(0, |usage| usage.total_tokens)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ignores_truncated_type_fields_without_panicking() {
        for line in [
            br#"{"type":"#.as_slice(),
            br#"{"type": "#.as_slice(),
            br#"{"type" : "#.as_slice(),
            br#"{"type": "event_msg", "payload": {"type": "#.as_slice(),
        ] {
            assert!(codex_line_usage_kind(line).is_none());
        }
    }

    #[test]
    fn maps_recorded_service_tier_spellings() {
        for (value, expected) in [
            ("standard", Some(CodexServiceTier::Standard)),
            ("default", Some(CodexServiceTier::Standard)),
            ("priority", Some(CodexServiceTier::Fast)),
            ("fast", Some(CodexServiceTier::Fast)),
            ("flex", None),
            ("", None),
        ] {
            assert_eq!(
                codex_service_tier(value),
                expected,
                "unexpected tier for {value:?}"
            );
        }
    }

    #[test]
    fn recognizes_thread_settings_applied_as_session_line() {
        for line in [
            br#"{"type":"event_msg","payload":{"type":"thread_settings_applied","thread_settings":{"service_tier":"priority"}}}"#.as_slice(),
            br#"{ "type": "event_msg", "payload": { "type": "thread_settings_applied", "thread_settings": { "service_tier": "default" } } }"#.as_slice(),
        ] {
            assert!(matches!(
                codex_line_usage_kind(line),
                Some(CodexLineKind::Session)
            ));
        }
    }

    #[test]
    fn loads_codex_auto_review_fallbacks_from_models_dev_snapshot() {
        let fallbacks = codex_auto_review_fallback_models();

        assert_eq!(fallbacks.len(), 7);
        assert_eq!(fallbacks[0].released_on, "2026-04-23");
        assert_eq!(fallbacks[0].model, "gpt-5.5");
        assert_eq!(fallbacks[6].released_on, "2025-08-07");
        assert_eq!(fallbacks[6].model, "gpt-5");
        assert!(
            fallbacks
                .windows(2)
                .all(|window| window[0].released_on > window[1].released_on)
        );
    }
}
