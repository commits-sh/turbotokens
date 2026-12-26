//! Reconcile two overlapping views of the same process. Results give running
//! per-model counters. Assistant fragments can also cover work absent from a
//! result. Keep only accounting fields and temporary message keys while paging.
use std::collections::{BTreeMap, HashMap, HashSet};

use serde::Deserialize;
use serde_json::Value;
use turbotokens_adapter_all::cloud::Counts;

use super::{super::chat_import::normalize_model, Rows};
use crate::{format_date, parse_ts_timestamp};

type Models = BTreeMap<String, Counts>;

#[derive(Deserialize)]
#[serde(try_from = "Value")]
pub(super) struct Event {
    day: String,
    sequence: Option<u64>,
    usage: Usage,
}

enum Usage {
    Message {
        id: String,
        model: String,
        counts: Counts,
    },
    Result(Models),
    Other,
}

fn day(value: &Value) -> Option<String> {
    let stamp = if let Some(n) = value.as_f64().or_else(|| value.as_str()?.parse().ok()) {
        let ms = if n < 1e11 { n * 1000.0 } else { n };
        if !(1.0..253402300800000.0).contains(&ms) {
            return None;
        }
        crate::TimestampMs::from_millis(ms as i64)
    } else {
        parse_ts_timestamp(value.as_str()?)?
    };
    Some(format_date(stamp, Some("UTC")))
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
        let sequence = event["sequence_num"]
            .as_u64()
            .or_else(|| event["sequence"].as_u64());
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
                let slots: Models = serde_json::from_value(payload["modelUsage"].take())
                    .map_err(|_| "invalid model usage")?;
                // Compare normalized counters. Moving between context window
                // sizes, including two simultaneous slots, is not a restart.
                let mut models = Models::new();
                for (slot, counts) in slots {
                    *models.entry(model(&slot)).or_default() += counts;
                }
                // An empty object is still a result: all previous slots fell to zero.
                Usage::Result(models)
            }
            _ => Usage::Other,
        };
        let day = if matches!(usage, Usage::Other) {
            String::new()
        } else {
            day(&event["created_at"])
                .or_else(|| day(&event["timestamp"]))
                .or_else(|| day(&payload["created_at"]))
                .or_else(|| day(&payload["timestamp"]))
                .ok_or("missing event date")?
        };
        Ok(Self {
            day,
            sequence,
            usage,
        })
    }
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

fn record_increases(rows: &mut Rows, day: &str, counts: &Models, baseline: &Models) {
    for (model, &current) in counts {
        let extra = excess(current, baseline.get(model).copied().unwrap_or_default());
        if extra != Counts::default() {
            *rows.entry((day.to_owned(), model.clone())).or_default() += extra;
        }
    }
}

pub(super) fn replay(mut events: Vec<Event>) -> Rows {
    if events.iter().all(|e| e.sequence.is_some()) {
        events.sort_by_key(|e| e.sequence);
        events.dedup_by_key(|e| e.sequence);
    } else {
        events.reverse(); // newest-first pages
    }
    let mut rows = Rows::new();
    let empty = Models::new();
    let mut previous = &empty;
    let mut completed = HashSet::new();
    let mut settled = HashMap::new();
    let mut pending = HashMap::new();
    let mut last_day = "";
    let mut pending_day = "";
    for event in &events {
        let now = match &event.usage {
            Usage::Other => continue,
            Usage::Message { id, model, counts } => {
                // Fragments can straddle pages and results. A helper can
                // share its parent's message ID under a different model.
                let key = (id.as_str(), model.as_str());
                if completed.contains(&key) {
                    continue;
                }
                if let Some(old) = settled.get_mut(&key) {
                    *old = maximum(*old, *counts);
                    last_day = &event.day;
                } else {
                    let (_, old) = pending.entry(key).or_insert((&event.day, *counts));
                    *old = maximum(*old, *counts);
                    pending_day = &event.day;
                }
                continue;
            }
            Usage::Result(models) => models,
        };
        // A decrease in any counter (including a missing model) signals a
        // restart. Messages since the preceding result belong to the new run.
        if previous.iter().any(|(model, &old)| {
            let new = now.get(model).copied().unwrap_or_default();
            maximum(new, old) != new
        }) {
            completed.extend(settled.keys().copied());
            finish_process(&mut rows, last_day, settled.drain(), previous);
            last_day = "";
            previous = &empty;
        }
        // A fragment of an already settled message may have arrived later
        // than every new message since the previous result.
        last_day = last_day.max(pending_day);
        pending_day = "";
        settled.extend(pending.drain().map(|(key, (_, counts))| (key, counts)));
        record_increases(&mut rows, &event.day, now, previous);
        previous = now;
    }
    finish_process(&mut rows, last_day, settled, previous);
    // No subsequent result covers this tail (or this entire session).
    for ((_, model), (day, counts)) in pending {
        if counts != Counts::default() {
            *rows.entry((day.clone(), model.to_owned())).or_default() += counts;
        }
    }
    rows
}

// The cumulative result has already been counted on its own days. Only
// message usage above it, independently per field and model, is missing.
fn finish_process<'a>(
    rows: &mut Rows,
    day: &str,
    messages: impl IntoIterator<Item = ((&'a str, &'a str), Counts)>,
    result: &Models,
) {
    let mut totals = Models::new();
    for ((_, model), counts) in messages {
        *totals.entry(model.to_owned()).or_default() += counts;
    }
    record_increases(rows, day, &totals, result);
}
