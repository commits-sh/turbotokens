//! Reconcile two overlapping views of the same process. Results give running
//! per-model counters. Assistant fragments can also cover work absent from a
//! result. Keep only accounting fields and temporary message keys while paging.
use std::collections::{BTreeMap, HashMap, HashSet};

use serde::Deserialize;
use serde_json::Value;
use turbotokens_adapter_all::cloud::{Counts, RequestTotals, Session};

use super::{super::chat_import::normalize_model, Rows, timestamp};
use crate::{TimestampMs, format_date};

type Models = BTreeMap<String, Counts>;

#[derive(Deserialize, PartialEq, Eq)]
#[serde(try_from = "Value")]
pub(super) struct Event {
    day: String,
    timestamp: TimestampMs,
    sequence: Option<u64>,
    event_id: Option<String>,
    usage: Usage,
}

pub(super) fn sequence(value: &Value) -> Option<u64> {
    value.as_u64().or_else(|| value.as_str()?.parse().ok())
}

// An idle turn can finish while the list still shows the previous
// sequence and timestamp. On a tie prefer a session that can resume.
#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
enum Phase {
    Finished,
    Resumable,
    Running,
}

impl Phase {
    fn from_status(status: &Value) -> Self {
        match status
            .as_str()
            .unwrap_or_default()
            .to_ascii_lowercase()
            .as_str()
        {
            "running" | "active" | "starting" | "in_progress" => Self::Running,
            "completed" | "terminated" | "ended" | "failed" | "canceled" | "cancelled"
            | "archived" => Self::Finished,
            _ => Self::Resumable,
        }
    }

    // Keep the stamps for known running and completed sessions compatible.
    fn tag(self) -> &'static str {
        match self {
            Self::Finished => "false",
            Self::Resumable => "resumable",
            Self::Running => "true",
        }
    }
}

// A newer edit can appear without a sequence while the previous numbered
// copy is still listed. Keep one marker of each kind across all pages.
#[derive(Default)]
pub(super) struct Listing {
    numbered: Option<(u64, Option<TimestampMs>, Phase)>,
    unnumbered: Option<(Option<TimestampMs>, Option<String>)>,
}

impl Listing {
    pub fn record(&mut self, item: &Value) {
        let phase = Phase::from_status(&item["session_status"]);
        let expected = ["last_event_sequence_num", "last_event_sequence"]
            .iter()
            .filter_map(|k| sequence(&item[k]))
            .find(|&n| n > 0);
        let event = timestamp(&item["last_event_at"]);
        let status = timestamp(&item["updated_at"]);
        if let Some(n) = expected {
            self.numbered = self.numbered.max(Some((n, status.or(event), phase)));
            return;
        }
        let updated = event.or(status);
        let stamp = ["last_event_at", "updated_at"]
            .iter()
            .map(|k| &item[k])
            .find(|v| (v.is_number() && **v != 0) || v.as_str().is_some_and(|s| !s.is_empty()))
            .map(|v| format!("{}:{v}", phase.tag()));
        match &mut self.unnumbered {
            Some((time, old)) if updated == *time => {
                // At millisecond precision different revisions can tie.
                if *old != stamp {
                    *old = None;
                }
            }
            Some((time, _)) if updated < *time => {}
            _ => self.unnumbered = Some((updated, stamp)),
        }
    }

    pub fn expected(&self) -> Option<u64> {
        self.numbered.map(|(n, _, _)| n)
    }

    pub fn stamp(&self) -> Option<String> {
        let numbered = self
            .numbered
            .map(|(n, _, phase)| format!("{}:{n}", phase.tag()));
        let Some((_, other)) = &self.unnumbered else {
            return numbered;
        };
        let other = other.as_ref()?;
        // Either marker can change independently. Only the salted hash of
        // this revision goes into the snapshot.
        Some(match numbered {
            Some(stamp) => format!("{stamp}#{other}"),
            None => other.clone(),
        })
    }
}

#[derive(PartialEq, Eq, Hash)]
enum EventKey {
    Sequence(u64),
    Id(String),
    Legacy(TimestampMs, Usage),
}

#[derive(Default)]
pub(super) struct History {
    pub events: Vec<Event>,
    seen: HashSet<EventKey>,
    pub latest: Option<u64>,
    pub latest_usage: Option<u64>,
}

impl History {
    // A list can lead the events endpoint. Non-usage events still prove
    // freshness, and older streams may have no sequence numbers at all.
    pub fn behind(&self, expected: Option<u64>) -> bool {
        expected
            .is_some_and(|n| self.seen.is_empty() || self.latest.is_some_and(|latest| latest < n))
    }

    pub fn has_unnumbered_tokens(&self) -> bool {
        self.events
            .iter()
            .any(|e| e.sequence.is_none() && e.usage.has_tokens())
    }

    // On a mixed retry, track positive positions for each model that
    // also has unnumbered usage. A helper cannot vouch for another model.
    pub fn mixed_usage<'a>(&'a self) -> BTreeMap<String, Option<u64>> {
        let mut unnumbered = HashSet::new();
        let mut latest = HashMap::<&str, u64>::new();
        for event in &self.events {
            let mut record = |model: &'a str, counts: Counts| {
                if counts == Counts::default() {
                    return;
                }
                if let Some(n) = event.sequence {
                    let last = latest.entry(model).or_default();
                    *last = (*last).max(n);
                } else {
                    unnumbered.insert(model);
                }
            };
            match &event.usage {
                Usage::Message { model, counts, .. } => record(model, *counts),
                Usage::Result(models) => {
                    for (model, counts) in models {
                        record(model, *counts);
                    }
                }
                Usage::Other => {}
            }
        }
        unnumbered
            .into_iter()
            .map(|model| (model.to_owned(), latest.get(model).copied()))
            .collect()
    }

    // Overlapping pages may return the same event with and without its
    // position, in either order. Remove only exact unnumbered copies.
    pub fn remove_unnumbered_copies(&mut self) {
        // A zero can order a reset even though it cannot advance latest_usage.
        if !self
            .events
            .iter()
            .any(|e| e.sequence.is_none() && e.event_id.is_some())
        {
            return;
        }
        let mut numbered = HashMap::new();
        for event in &self.events {
            if event.sequence.is_some()
                && let Some(id) = &event.event_id
            {
                numbered.entry(id).or_insert(event);
            }
        }
        // Borrow the projected counters instead of cloning whole model maps.
        let copies: Vec<_> = self
            .events
            .iter()
            .map(|event| {
                event.sequence.is_none()
                    && event
                        .event_id
                        .as_ref()
                        .and_then(|id| numbered.get(id))
                        .is_some_and(|other| {
                            other.timestamp == event.timestamp && other.usage == event.usage
                        })
            })
            .collect();
        let mut copies = copies.into_iter();
        self.events.retain(|_| copies.next() != Some(true));
    }

    pub fn append_page(&mut self, mut page: Vec<Event>) -> bool {
        let before = self.seen.len();
        for event in &page {
            let key = if let Some(number) = event.sequence {
                self.latest = self.latest.max(Some(number));
                if event.usage.has_tokens() {
                    self.latest_usage = self.latest_usage.max(Some(number));
                }
                EventKey::Sequence(number)
            } else if let Some(id) = &event.event_id {
                EventKey::Id(id.clone())
            } else {
                EventKey::Legacy(event.timestamp, event.usage.clone())
            };
            self.seen.insert(key);
        }
        page.retain(|e| !matches!(e.usage, Usage::Other));
        // A repeated range of old, unnumbered results at one timestamp
        // looks like a process reset. An ID or sequence can also prove
        // that a stalled cursor replayed an entire interior slice.
        let mut overlap = 0;
        if page
            .iter()
            .any(|e| e.sequence.is_none() && e.event_id.is_none())
        {
            if self.seen.len() == before
                && page
                    .iter()
                    .any(|e| e.sequence.is_some() || e.event_id.is_some())
                && self.events.windows(page.len()).any(|slice| slice == page)
            {
                return false;
            }
            overlap = self.events.len().min(page.len());
            while overlap > 0 && !self.events.ends_with(&page[..overlap]) {
                overlap -= 1;
            }
        }
        self.events.extend(page.into_iter().skip(overlap));
        self.seen.len() > before
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum Usage {
    Message {
        id: String,
        model: String,
        counts: Counts,
    },
    Result(Models),
    Other,
}

impl Usage {
    // A zero result still participates in process replay, but cannot prove
    // the last message or result with token usage was returned.
    fn has_tokens(&self) -> bool {
        match self {
            Self::Message { counts, .. } => *counts != Counts::default(),
            Self::Result(models) => models.values().any(|counts| *counts != Counts::default()),
            Self::Other => false,
        }
    }
}

fn model(raw: &str) -> String {
    let name = raw.trim().to_ascii_lowercase();
    normalize_model(Some(name.strip_suffix("[1m]").unwrap_or(&name)))
}

// Other event types can use the same field names with unrelated shapes.
// Deserialize a single event at a time and discard all text immediately.
impl TryFrom<Value> for Event {
    type Error = &'static str;
    fn try_from(mut event: Value) -> Result<Self, Self::Error> {
        let sequence = sequence(&event["sequence_num"]).or_else(|| sequence(&event["sequence"]));
        let event_id = event["event_id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let mut payload = if event.get("payload").is_some() {
            event["payload"].take()
        } else {
            event.take()
        };
        let usage = match payload["type"].as_str() {
            Some("assistant")
                if payload["message"]["model"] != "<synthetic>"
                    && !payload["message"]["usage"].is_null() =>
            {
                let msg = &mut payload["message"];
                Usage::Message {
                    id: msg["id"]
                        .as_str()
                        .filter(|id| !id.is_empty())
                        .ok_or("missing message id")?
                        .to_owned(),
                    model: model(msg["model"].as_str().unwrap_or("")),
                    counts: serde_json::from_value(msg["usage"].take())
                        .map_err(|_| "invalid message usage")?,
                }
            }
            Some("result") if !payload["modelUsage"].is_null() => {
                let slots = payload["modelUsage"]
                    .as_object_mut()
                    .ok_or("invalid model usage")?;
                // Compare normalized counters. Moving between context window
                // sizes, including two simultaneous slots, is not a restart.
                let mut models = Models::new();
                for (slot, usage) in slots {
                    // Counts defaults omitted fields to zero. An empty or unknown
                    // record must not look like an explicit correction to zero.
                    let fields = usage.as_object().ok_or("invalid model usage")?;
                    if !fields.keys().any(|key| {
                        matches!(
                            key.as_str(),
                            "inputTokens"
                                | "input_tokens"
                                | "input"
                                | "outputTokens"
                                | "output_tokens"
                                | "output"
                                | "cacheReadInputTokens"
                                | "cache_read_input_tokens"
                                | "cache_read"
                                | "cacheCreationInputTokens"
                                | "cache_creation_input_tokens"
                                | "cache_write"
                        )
                    }) {
                        return Err("missing model counters");
                    }
                    let counts: Counts =
                        serde_json::from_value(usage.take()).map_err(|_| "invalid model usage")?;
                    *models.entry(model(slot)).or_default() += counts;
                }
                // An empty object is still a result: all previous slots fell to zero.
                Usage::Result(models)
            }
            _ => Usage::Other,
        };
        let stamp = || {
            timestamp(&event["created_at"])
                .or_else(|| timestamp(&event["timestamp"]))
                .or_else(|| timestamp(&payload["created_at"]))
                .or_else(|| timestamp(&payload["timestamp"]))
        };
        let (day, timestamp) = if matches!(usage, Usage::Other) {
            let time = if sequence.is_none() && event_id.is_none() {
                stamp()
            } else {
                None
            };
            (String::new(), time.unwrap_or(TimestampMs::UNIX_EPOCH))
        } else {
            let stamp = stamp().ok_or("missing event date")?;
            (format_date(stamp, Some("UTC")), stamp)
        };
        Ok(Self {
            day,
            timestamp,
            sequence,
            event_id,
            usage,
        })
    }
}

// Compare across days. Moving counters to another day is not growth.
pub(super) fn incomplete_retry(
    prior: Option<&Session>,
    rows: &Rows,
    latest: Option<u64>,
    mixed: &BTreeMap<String, Option<u64>>,
) -> bool {
    let saved_position = prior.and_then(|s| s.usage_sequence);
    let mut previous = Models::new();
    if let Some(saved) = prior {
        for day in &saved.rows {
            *previous.entry(day.model.clone()).or_default() += day.usage.counts;
        }
        // A helper may be the only numbered event left. Do not let it
        // replace a previously positioned model with a partial decrease.
        if mixed.iter().any(|(model, position)| {
            position.is_none()
                && (saved.result_sequences.contains_key(model)
                    || saved.message_positions.contains_key(model)
                    || saved.mixed_positions.contains_key(model))
        }) {
            return true;
        }
    }
    let mut current = Models::new();
    for ((_, model), usage) in rows {
        *current.entry(model.clone()).or_default() += usage.counts;
    }
    current.into_iter().any(|(model, counts)| {
        let saved = previous.get(&model).copied().unwrap_or_default();
        // A first numbered helper cannot establish a legacy correction.
        if saved_position.is_none() && mixed.get(&model) == Some(&None) && counts != saved {
            return true;
        }
        let unconfirmed =
            latest == saved_position || mixed.get(&model).is_some_and(|n| *n <= saved_position);
        unconfirmed && maximum(saved, counts) != saved
    })
}

fn maximum(a: Counts, b: Counts) -> Counts {
    Counts {
        input: a.input.max(b.input),
        output: a.output.max(b.output),
        cache_write: a.cache_write.max(b.cache_write),
        cache_read: a.cache_read.max(b.cache_read),
    }
}

fn excess(a: Counts, b: Counts) -> Counts {
    Counts {
        input: a.input.saturating_sub(b.input),
        output: a.output.saturating_sub(b.output),
        cache_write: a.cache_write.saturating_sub(b.cache_write),
        cache_read: a.cache_read.saturating_sub(b.cache_read),
    }
}

fn record_request(row: &mut RequestTotals, model: &str, counts: Counts) {
    let context = counts.input + counts.cache_write + counts.cache_read;
    row.record(model, counts, context, 0);
}

// Result deltas decide the UTC day, while each message decides its
// pricing tier. Keep the original request order until the whole process
// is known because a fragment can raise a counter after its result.
#[derive(Default)]
struct ProcessModel<'a> {
    increases: Vec<(&'a str, Counts)>,
    messages: Vec<(usize, Counts)>,
}

impl ProcessModel<'_> {
    fn finish(mut self, rows: &mut Rows, model: &str, last_day: &str) {
        self.messages.sort_unstable_by_key(|(index, _)| *index);
        let mut calls = Vec::with_capacity(self.messages.len());
        let mut sum = Counts::default();
        for (_, counts) in self.messages {
            let mut call = RequestTotals::default();
            record_request(&mut call, model, counts);
            calls.push(call);
            sum += counts;
        }
        // The four fields can be covered by different amounts. Consume
        // them independently, leaving only the excess for last_day.
        let mut cursors = [0; 4];
        for (day, increase) in self.increases {
            let row = rows.entry((day.to_owned(), model.to_owned())).or_default();
            let mut unmatched = increase;
            for (i, field) in FIELDS.iter().enumerate() {
                let left = field(&mut unmatched);
                while *left > 0 && cursors[i] < calls.len() {
                    let call = &mut calls[cursors[i]];
                    let remaining = field(&mut call.counts);
                    let take = (*remaining).min(*left);
                    *remaining -= take;
                    *left -= take;
                    *field(&mut row.counts) += take;
                    for (from, to) in [
                        (&mut call.long_requests, &mut row.long_requests),
                        (&mut call.marginal, &mut row.marginal),
                    ] {
                        // Marginal rates apply to the end of each call.
                        let premium = field(from);
                        let paid = premium.saturating_sub(*remaining);
                        *premium -= paid;
                        *field(to) += paid;
                    }
                    if *remaining == 0 {
                        cursors[i] += 1;
                    }
                }
            }
            // No individual request size is available for a result-only
            // increment. Use that increment, never a day's aggregate.
            record_request(row, model, unmatched);
            sum = excess(sum, increase);
        }
        if sum != Counts::default() {
            let row = rows
                .entry((last_day.to_owned(), model.to_owned()))
                .or_default();
            row.counts += sum;
            for call in calls {
                row.long_requests += call.long_requests;
                row.marginal += call.marginal;
            }
        }
    }
}

const FIELDS: [fn(&mut Counts) -> &mut u64; 4] = [
    |c| &mut c.input,
    |c| &mut c.output,
    |c| &mut c.cache_write,
    |c| &mut c.cache_read,
];

pub(super) type MessageKeys = BTreeMap<String, Vec<u64>>;
pub(super) type MixedPositions = BTreeMap<String, BTreeMap<u64, Vec<u64>>>;
pub(super) type MessagePositions = BTreeMap<String, Vec<u64>>;
pub(super) type MessageCounts = BTreeMap<String, Vec<Counts>>;
pub(super) type ResultSequences = BTreeMap<String, Vec<u64>>;

pub(super) struct Replay {
    pub rows: Rows,
    pub message_keys: MessageKeys,
    pub message_counts: MessageCounts,
    pub message_positions: MessagePositions,
    pub fragment_positions: BTreeMap<u64, Vec<u64>>,
    pub mixed_positions: MixedPositions,
    pub result_sequences: ResultSequences,
}

// When a later result survives, a missing earlier result can erase a
// process reset. Compare positions, not counter values: a complete
// history can legitimately correct any of the counters downwards.
fn missing_result(previous: &ResultSequences, current: &ResultSequences) -> bool {
    if previous.is_empty() {
        return false;
    }
    // A relabelled result still fixes its position in the history.
    let positions: HashSet<_> = current.values().flatten().copied().collect();
    let mut missing = u64::MAX;
    let mut retained = 0;
    for (model, old) in previous {
        let numbers = current.get(model);
        for &n in old {
            if positions.contains(&n) {
                retained = retained.max(n);
            }
            if numbers.is_none_or(|seq| seq.binary_search(&n).is_err()) {
                missing = missing.min(n);
            }
        }
    }
    missing < retained
}

// After a failed advance, a helper alone cannot erase a counted model.
// Accept an explicit zero or a new model label at its last result position.
fn lost_result_model(
    previous: &ResultSequences,
    rows: &Rows,
    results: &HashMap<u64, &Models>,
) -> bool {
    // A new label can explain only one missing label at that position.
    let mut claimed = HashSet::new();
    previous.iter().any(|(model, numbers)| {
        let Some(n) = numbers.iter().max() else {
            return false;
        };
        if rows
            .iter()
            .any(|((_, name), row)| name == model && row.counts != Counts::default())
        {
            return false;
        }
        let Some(models) = results.get(n) else {
            return true;
        };
        !models.contains_key(model)
            && !models.iter().any(|(name, counts)| {
                *counts != Counts::default()
                    && previous.get(name).is_none_or(|old| !old.contains(n))
                    && claimed.insert((*n, name))
            })
    })
}

#[cfg(test)]
pub(super) fn replay(events: Vec<Event>) -> Rows {
    checked_replay(events, None, false, |_| 0).unwrap().rows
}

// Only the process that settled a reply can cover its missing counters.
// Index the unused portion of each process's final result by its position.
fn save_capacity<'a>(
    capacity: &mut BTreeMap<u64, Models>,
    through: Option<u64>,
    reported: &Models,
    settled: impl Iterator<Item = (&'a str, Counts)>,
) {
    if let Some(end) = through {
        let mut unused = reported.clone();
        for (model, counts) in settled {
            if let Some(left) = unused.get_mut(model) {
                *left = excess(*left, counts);
            }
        }
        capacity.insert(end, unused);
    }
}

// Only the deduplicated events that contribute to replay can prove a
// previously counted message is present. A later sequence alone cannot.
pub(super) fn checked_replay(
    mut events: Vec<Event>,
    prior: Option<&Session>,
    retrying_advance: bool,
    fingerprint: impl Fn(&str) -> u64,
) -> Option<Replay> {
    let mut retry_results = HashMap::new();
    let mut result_sequences = ResultSequences::new();
    let mut messages = BTreeMap::<String, BTreeMap<u64, (u64, Counts)>>::new();
    let mut fragment_positions = BTreeMap::<u64, Vec<u64>>::new();
    let mut mixed_positions = MixedPositions::new();
    let mut capacity = BTreeMap::new();
    let mut last_result = None;
    let mut restarted = false;
    let mut results: HashMap<&str, (Option<u64>, Counts)> = HashMap::new();
    events.retain(|e| !matches!(e.usage, Usage::Other));
    // An unrelated, unnumbered placeholder must not erase the positions
    // of counted replies. Keep zero fragments of replies that later grow
    // and every result, including a zero result that indicates a reset.
    if events.iter().any(|e| {
        e.sequence.is_none() && matches!(e.usage, Usage::Message { .. }) && !e.usage.has_tokens()
    }) {
        let mut active = HashMap::<String, HashSet<String>>::new();
        for e in &events {
            if let Usage::Message { id, model, .. } = &e.usage
                && e.usage.has_tokens()
            {
                active.entry(model.clone()).or_default().insert(id.clone());
            }
        }
        events.retain(|e| match &e.usage {
            Usage::Message { id, model, .. } if e.sequence.is_none() => {
                active.get(model).is_some_and(|ids| ids.contains(id))
            }
            _ => true,
        });
    }
    // Newest-first is the only tie-breaker for fragments without a
    // sequence number. Sort by absolute time if the sequence is incomplete.
    events.reverse();
    let numbered = events.iter().all(|e| e.sequence.is_some());
    if numbered {
        events.sort_by_key(|e| e.sequence);
    } else {
        events.sort_by_key(|e| e.timestamp);
    }
    // An overlapping page can repeat an old result after newer work,
    // which would otherwise look like a counter reset.
    let mut sequences = HashSet::new();
    let mut ids = HashSet::new();
    let mut rows = Rows::new();
    let empty = Models::new();
    let mut previous = &empty;
    let mut process = HashMap::<&str, ProcessModel>::new();
    let mut completed = HashSet::new();
    let mut settled = HashMap::new();
    let mut pending = HashMap::new();
    let mut last_day = "";
    let mut pending_day = "";
    for (index, event) in events.iter().enumerate() {
        if event.sequence.is_some_and(|n| !sequences.insert(n))
            || event.event_id.as_ref().is_some_and(|id| !ids.insert(id))
        {
            continue;
        }
        let now = match &event.usage {
            Usage::Other => continue,
            Usage::Message { id, model, counts } => {
                // Fragments can straddle pages and results. A helper can
                // share its parent's message ID under a different model.
                let key = (id.as_str(), model.as_str());
                if completed.contains(&key) {
                    continue;
                }
                // An empty first fragment can place a later positive
                // message before a reset. Drop zero-only keys after replay.
                let hash = fingerprint(id);
                if !numbered && let Some(n) = event.sequence {
                    mixed_positions
                        .entry(model.clone())
                        .or_default()
                        .entry(hash)
                        .or_default()
                        .push(n);
                }
                let entry = messages
                    .entry(model.clone())
                    .or_default()
                    .entry(hash)
                    .or_insert((event.sequence.unwrap_or_default(), Counts::default()));
                if numbered
                    && let Some(n) = event.sequence
                    && n != entry.0
                {
                    fragment_positions.entry(entry.0).or_default().push(n);
                }
                entry.1 = maximum(entry.1, *counts);
                if let Some((_, old)) = settled.get_mut(&key) {
                    *old = maximum(*old, *counts);
                    last_day = &event.day;
                } else {
                    let (_, _, old) = pending.entry(key).or_insert((&event.day, index, *counts));
                    *old = maximum(*old, *counts);
                    pending_day = &event.day;
                }
                continue;
            }
            Usage::Result(models) => models,
        };
        if retrying_advance && let Some(n) = event.sequence {
            retry_results.insert(n, now);
        }
        // A decrease in any counter (including a missing model) signals a
        // restart. Messages since the preceding result belong to the new run.
        if previous.iter().any(|(model, &old)| {
            let new = now.get(model).copied().unwrap_or_default();
            maximum(new, old) != new
        }) {
            restarted = true;
            completed.extend(settled.keys().copied());
            save_capacity(
                &mut capacity,
                last_result,
                previous,
                settled
                    .iter()
                    .map(|((_, model), (_, counts))| (*model, *counts)),
            );
            finish_process(&mut rows, last_day, settled.drain(), &mut process);
            last_day = "";
            previous = &empty;
        }
        // A fragment of an already settled message may have arrived later
        // than every new message since the previous result.
        last_day = last_day.max(pending_day);
        pending_day = "";
        for (model, &counts) in now {
            let increase = excess(counts, previous.get(model).copied().unwrap_or_default());
            if counts != Counts::default() {
                if let Some(n) = event.sequence {
                    result_sequences.entry(model.clone()).or_default().push(n);
                }
                let (sequence, sum) = results.entry(model).or_default();
                *sequence = (*sequence).max(event.sequence);
                *sum += increase;
            }
            if increase != Counts::default() {
                process
                    .entry(model)
                    .or_default()
                    .increases
                    .push((&event.day, increase));
            }
        }
        settled.extend(
            pending
                .drain()
                .map(|(key, (_, index, counts))| (key, (index, counts))),
        );
        last_result = if numbered && !now.is_empty() && prior.is_some() {
            event.sequence
        } else {
            None
        };
        previous = now;
    }
    save_capacity(
        &mut capacity,
        last_result,
        previous,
        settled
            .iter()
            .map(|((_, model), (_, counts))| (*model, *counts)),
    );
    finish_process(&mut rows, last_day, settled, &mut process);
    // No subsequent result covers this tail (or this entire session).
    for ((_, model), (day, _, counts)) in pending {
        if counts != Counts::default() {
            record_request(
                rows.entry((day.clone(), model.to_owned())).or_default(),
                model,
                counts,
            );
        }
    }
    messages.retain(|_, group| {
        group.retain(|_, (first, counts)| {
            if *counts == Counts::default() {
                fragment_positions.remove(first);
                return false;
            }
            true
        });
        !group.is_empty()
    });
    // Mixed legacy events are replayed in timestamp order.
    for numbers in result_sequences.values_mut() {
        numbers.sort_unstable();
    }
    if let Some(prior) = prior {
        if missing_result(&prior.result_sequences, &result_sequences)
            || (retrying_advance
                && lost_result_model(&prior.result_sequences, &rows, &retry_results))
        {
            return None;
        }
        for (model, keys) in &prior.message_keys {
            let empty_messages = BTreeMap::new();
            let current = messages.get(model).unwrap_or(&empty_messages);
            // A surviving ID can lose its first fragment across a reset,
            // or a later fragment carrying the maximum for just one field.
            let mut lost = BTreeMap::new();
            let firsts = prior.message_positions.get(model);
            for (i, key) in keys.iter().enumerate() {
                let Some(&(start, amount)) = current.get(key) else {
                    continue;
                };
                // A timestamp-only event changes replay order but doesn't
                // invalidate sequence evidence on the other replies.
                let old = if let Some(firsts) = firsts {
                    let first = *firsts.get(i)?;
                    let extra = prior.fragment_positions.get(&first);
                    if numbered && first == start && extra.is_none() {
                        continue;
                    }
                    let mut slots = extra.cloned().unwrap_or_default();
                    slots.push(first);
                    slots
                } else if let Some(slots) =
                    prior.mixed_positions.get(model).and_then(|g| g.get(key))
                {
                    slots.clone()
                } else {
                    continue;
                };
                let positions = if numbered {
                    fragment_positions.entry(start).or_default()
                } else {
                    mixed_positions
                        .entry(model.clone())
                        .or_default()
                        .entry(*key)
                        .or_default()
                };
                positions.sort_unstable();
                let absent: Vec<_> = old
                    .into_iter()
                    .filter(|&n| (!numbered || n != start) && positions.binary_search(&n).is_err())
                    .collect();
                if let Some(&earliest) = absent.iter().min() {
                    // Don't infer process membership from a mixed history.
                    if restarted && (!numbered || firsts.is_none()) {
                        return None;
                    }
                    let previous = *prior.message_counts.get(model)?.get(i)?;
                    if numbered
                        && earliest < start
                        && capacity.range(earliest..start).next().is_some()
                    {
                        lost.insert(*key, previous);
                    } else {
                        let delta = excess(previous, amount);
                        if delta != Counts::default() {
                            lost.insert(*key, delta);
                        }
                    }
                    // A later correction can expose a missing earlier maximum.
                    positions.extend(absent);
                    positions.sort_unstable();
                    positions.dedup();
                }
            }
            if lost.is_empty() && keys.iter().all(|key| current.contains_key(key)) {
                continue;
            }
            // A result can replace missing messages only if it covers
            // every previous field for this model, across process resets.
            let &(sequence, sum) = results.get(model.as_str())?;
            let mut old = Counts::default();
            for day in &prior.rows {
                if day.model == *model {
                    old += day.usage.counts;
                }
            }
            if sequence < prior.usage_sequence || maximum(sum, old) != sum {
                return None;
            }
            // A growing reply or a new helper can spend the entire increase.
            // Count pending messages on both sides of this comparison.
            // A mixed or legacy checkpoint cannot establish which
            // process paid for the missing reply. Retry until it returns.
            if restarted && (!numbered || !prior.message_positions.contains_key(model)) {
                return None;
            }
            if !current.is_empty() || prior.message_counts.contains_key(model) {
                let previous = prior.message_counts.get(model)?;
                if previous.len() != keys.len() {
                    return None;
                }
                let mut required = Counts::default();
                for &(_, counts) in current.values() {
                    required += counts;
                }
                let positions = prior.message_positions.get(model);
                for (i, (key, &counts)) in keys.iter().zip(previous).enumerate() {
                    let counts = if let Some(&missing) = lost.get(key) {
                        missing
                    } else if current.contains_key(key) {
                        continue;
                    } else {
                        counts
                    };
                    required += counts;
                    if let Some(positions) = positions.filter(|_| capacity.len() > 1) {
                        let start = *positions.get(i)?;
                        let position = prior
                            .fragment_positions
                            .get(&start)
                            .and_then(|v| v.first())
                            .map_or(start, |&n| n.min(start));
                        let (_, unused) = capacity.range_mut(position..).next()?;
                        let spare = unused.get_mut(model)?;
                        if maximum(*spare, counts) != *spare {
                            return None;
                        }
                        *spare = excess(*spare, counts);
                    }
                }
                let mut gross = Counts::default();
                for ((_, name), row) in &rows {
                    if name == model {
                        gross += row.counts;
                    }
                }
                if maximum(gross, required) != gross {
                    return None;
                }
            }
        }
    }
    fragment_positions.retain(|_, slots| !slots.is_empty());
    mixed_positions.retain(|model, group| {
        group.retain(|key, slots| {
            slots.sort_unstable();
            !slots.is_empty() && messages.get(model).is_some_and(|g| g.contains_key(key))
        });
        !group.is_empty()
    });
    let mut message_keys = MessageKeys::new();
    let mut message_counts = MessageCounts::new();
    let mut message_positions = MessagePositions::new();
    for (model, values) in messages {
        if numbered {
            message_positions.insert(
                model.clone(),
                values.values().map(|(position, _)| *position).collect(),
            );
        }
        let (keys, counts) = values
            .into_iter()
            .map(|(key, (_, counts))| (key, counts))
            .unzip();
        message_keys.insert(model.clone(), keys);
        message_counts.insert(model, counts);
    }
    Some(Replay {
        rows,
        message_keys,
        message_counts,
        message_positions,
        fragment_positions,
        mixed_positions,
        result_sequences,
    })
}

fn finish_process<'a>(
    rows: &mut Rows,
    day: &str,
    messages: impl IntoIterator<Item = ((&'a str, &'a str), (usize, Counts))>,
    process: &mut HashMap<&'a str, ProcessModel<'a>>,
) {
    for ((_, model), message) in messages {
        process.entry(model).or_default().messages.push(message);
    }
    for (model, usage) in process.drain() {
        usage.finish(rows, model, day);
    }
}
