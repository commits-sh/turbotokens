//! Event-time windows for the optional live analytics feed. Count each source
//! contribution at the timestamp it carries. Receiving a backlog now does not
//! imply that those tokens were consumed now.
use std::collections::BTreeMap;

use serde_json::{Value, json};
use turbotokens_core::{TimestampMs, format_rfc3339_millis, json_float, utc_now};

use super::{Charge, LiveBook, LiveEvent, TokenTotals};

const MINUTE: i64 = 60_000;
const WINDOW: i64 = 5 * MINUTE;
const FRESH: i64 = 90_000;

#[derive(Debug, Default)]
pub(super) struct Window {
    // At most one contribution sum per millisecond, independent of the
    // number of requests, sessions, projects and models on this host.
    by_time: BTreeMap<i64, TokenTotals>,
    pub(super) revision: u64,
}

impl Window {
    pub(super) fn add(&mut self, event: &LiveEvent, charge: Charge) {
        self.revision = self.revision.wrapping_add(1);
        let now = utc_now().as_millis();
        let cutoff = now.saturating_sub(WINDOW);
        if event.timestamp_ms <= cutoff || event.timestamp_ms > now.saturating_add(FRESH) {
            return;
        }
        while self
            .by_time
            .first_key_value()
            .is_some_and(|(&t, _)| t <= cutoff)
        {
            self.by_time.pop_first();
        }
        self.by_time
            .entry(event.timestamp_ms)
            .or_default()
            .add_event(event, charge);
    }

    pub(super) fn subtract(&mut self, event: &LiveEvent) {
        self.revision = self.revision.wrapping_add(1);
        if let Some(row) = self.by_time.get_mut(&event.timestamp_ms) {
            row.subtract(event.usage, event.cost);
            if row.total() == 0 && row.cost == 0.0 {
                self.by_time.remove(&event.timestamp_ms);
            }
        }
    }

    pub(super) fn report(&self, book: &LiveBook, now: i64, no_cost: bool) -> Value {
        let mut last = None;
        let mut short = TokenTotals::default();
        let mut long = TokenTotals::default();
        let mut buckets = [0_u64; 5];
        for (&time, row) in self.by_time.range((now - WINDOW + 1)..=now) {
            let age = now - time;
            merge(&mut long, row);
            if age < MINUTE {
                merge(&mut short, row);
            }
            let slot = 4 - (age / MINUTE) as usize;
            buckets[slot] = buckets[slot].saturating_add(row.total());
            if row.total() > 0 {
                last = Some(time);
            }
        }
        let mut models: Vec<_> = book
            .model_totals
            .iter()
            .filter(|(name, row)| {
                safe_label(name)
                    && (row.total() != 0
                        || (!no_cost && (row.cost != 0.0 || row.unpriced_rows != 0)))
            })
            .collect();
        models.sort_unstable_by(|(a, ta), (b, tb)| {
            tb.total().cmp(&ta.total()).then_with(|| a.cmp(b))
        });
        let mut unassigned = book.today_totals.total();
        let models: Vec<_> = models
            .into_iter()
            .map(|(name, row)| {
                let mut item = summary(row, no_cost);
                item["model"] = json!(name);
                unassigned = unassigned.saturating_sub(row.total());
                item
            })
            .collect();
        json!({
            "lastActivityInWindowAt": last.map(|t| format_rfc3339_millis(TimestampMs::from_millis(t))),
            "activeWithin90s": last.is_some_and(|t| now - t <= FRESH),
            "last60s": summary(&short, no_cost),
            "last300s": summary(&long, no_cost),
            "tokensPerSecond60s": json_float(short.total() as f64 / 60.0),
            "outputTokensPerSecond60s": json_float(short.output_tokens as f64 / 60.0),
            "tokensByMinute": buckets,
            "cacheReadShareToday": cache_share(&book.today_totals),
            "unattributedModelTokensToday": unassigned,
            "modelsToday": models,
        })
    }
}

// Some local servers log a full file path as the model. Keep it out of
// the aggregate feed. Provider/model IDs are allowed.
pub fn safe_label(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 256
        && !name.starts_with(['/', '~', '.'])
        && !name.contains(['\\', '@'])
        && !name.contains(":/")
        && name
            .split('/')
            .all(|part| !part.is_empty() && part != ".." && part != ".")
        && !name.chars().any(char::is_control)
}

fn merge(a: &mut TokenTotals, b: &TokenTotals) {
    a.input_tokens = a.input_tokens.saturating_add(b.input_tokens);
    a.output_tokens = a.output_tokens.saturating_add(b.output_tokens);
    a.cache_read_tokens = a.cache_read_tokens.saturating_add(b.cache_read_tokens);
    a.cache_creation_tokens = a
        .cache_creation_tokens
        .saturating_add(b.cache_creation_tokens);
    a.zero_cost_tokens = a.zero_cost_tokens.saturating_add(b.zero_cost_tokens);
    a.zero_charge_tokens = a.zero_charge_tokens.saturating_add(b.zero_charge_tokens);
    a.unpriced_rows = a.unpriced_rows.saturating_add(b.unpriced_rows);
    a.cost += b.cost;
}

fn cache_share(row: &TokenTotals) -> Value {
    let prompt = row
        .input_tokens
        .saturating_add(row.cache_creation_tokens)
        .saturating_add(row.cache_read_tokens);
    if prompt == 0 {
        Value::Null
    } else {
        json_float(row.cache_read_tokens as f64 / prompt as f64)
    }
}

fn summary(row: &TokenTotals, no_cost: bool) -> Value {
    let mut value = json!({
        "totalTokens": row.total(),
        "inputTokens": row.input_tokens,
        "outputTokens": row.output_tokens,
        "cacheReadTokens": row.cache_read_tokens,
        "cacheCreationTokens": row.cache_creation_tokens,
        "cacheReadShare": cache_share(row),
    });
    if !no_cost {
        row.write_cost(&mut value);
    }
    value
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::live::tests::event_with_control_labels;

    #[test]
    fn boundaries_and_revisions_come_from_source_time_not_delivery_time() {
        // Deliberately evaluate a little after ingestion to make every boundary deterministic.
        let now = utc_now().as_millis() + 1000;
        let mut e = event_with_control_labels();
        e.model = Some("vendor/model".into());
        let mut book = LiveBook::new(e.date.clone());
        book.enable_insights();
        for age in [-10, 1, 59_999, 60_000, 90_000, 299_999, 300_000] {
            e.timestamp_ms = now - age;
            book.add_contribution(&e);
        }
        // Remove the most recent complete contribution.
        e.timestamp_ms = now - 1;
        book.subtract_contribution(&e);
        let value = book.insights.as_ref().unwrap().report(&book, now, false);
        assert_eq!(value["last60s"]["totalTokens"], 100);
        assert_eq!(value["last300s"]["totalTokens"], 400);
        assert_eq!(value["activeWithin90s"], true);
        assert_eq!(value["tokensByMinute"], json!([100, 0, 0, 200, 100]));
        assert_eq!(value["modelsToday"][0]["totalTokens"], 600);
        let idle = book
            .insights
            .as_ref()
            .unwrap()
            .report(&book, now + WINDOW + 100, false);
        assert_eq!(idle["activeWithin90s"], false);
        assert_eq!(idle["last60s"]["cacheReadShare"], Value::Null);
        assert_eq!(idle["lastActivityInWindowAt"], Value::Null);
    }

    #[test]
    fn private_model_paths_and_file_dates_stay_out_of_activity() {
        let now = utc_now().as_millis();
        let mut e = event_with_control_labels();
        e.timestamp_ms = now;
        let mut book = LiveBook::new(e.date.clone());
        book.enable_insights();
        for label in [
            "/Users/alice/model",
            "C:\\Users\\bob",
            "~/model",
            "a/../b",
            "file:///repo",
            "person@example.org",
        ] {
            e.model = Some(label.to_owned());
            book.add_with_time(&e, false);
        }
        let d = book.insights.as_ref().unwrap().report(&book, now, false);
        assert_eq!(d["activeWithin90s"], false);
        assert_eq!(d["unattributedModelTokensToday"], 600);
        assert_eq!(d["modelsToday"], json!([]));
        assert_eq!(book.sessions_active(), 0);
    }

    #[test]
    fn receipt_coverage_expires_with_its_window_and_is_hidden_without_cost() {
        let now = utc_now().as_millis();
        let mut event = event_with_control_labels();
        event.agent = "openrouter";
        event.model = Some("demo/model".into());
        event.timestamp_ms = now - 65_000;
        event.cost = 0.0;
        let mut book = LiveBook::new(event.date.clone());
        book.enable_insights();
        book.add_record(&event, true, Charge::RecordedZero);
        let free = event.total_tokens();
        event.timestamp_ms = now;
        event.model = Some("demo/failed".into());
        event.usage = Default::default();
        book.add_record(&event, true, Charge::Missing);
        let window = book.insights.as_ref().unwrap();
        let report = window.report(&book, now, false);
        assert_eq!(report["last300s"]["zeroChargeTokens"], free);
        assert_eq!(report["last300s"]["unpricedRows"], 1);
        assert!(report["last60s"].get("zeroChargeTokens").is_none());
        assert_eq!(report["last60s"]["unpricedRows"], 1);
        assert_eq!(report["last60s"]["totalTokens"], 0);
        assert_eq!(report["modelsToday"][1]["model"], "demo/failed");
        assert_eq!(report["modelsToday"][1]["unpricedRows"], 1);
        assert_eq!(
            report["lastActivityInWindowAt"],
            format_rfc3339_millis(TimestampMs::from_millis(now - 65_000))
        );
        let hidden = window.report(&book, now, true).to_string();
        for key in [
            "zeroCostTokens",
            "zeroChargeTokens",
            "unpricedRows",
            "demo/failed",
        ] {
            assert!(!hidden.contains(key));
        }
        let later = window.report(&book, now + WINDOW, false);
        assert!(later["last300s"].get("unpricedRows").is_none());
        assert_eq!(later["modelsToday"][1]["unpricedRows"], 1);
    }

    #[test]
    fn rate_cache_share_and_cost_redaction_survive_replacements() {
        let now = utc_now().as_millis();
        let mut e = event_with_control_labels();
        e.model = Some("vendor/model".into());
        e.timestamp_ms = now;
        e.usage.input_tokens = 10;
        e.usage.cache_creation_input_tokens = 10;
        e.usage.cache_read_input_tokens = 80;
        e.usage.output_tokens = 20;
        let mut book = LiveBook::new(e.date.clone());
        book.enable_insights();
        book.add_contribution(&e);
        let w = book.insights.as_ref().unwrap();
        let value = w.report(&book, now, true);
        assert_eq!(value["tokensPerSecond60s"], 2.0);
        assert_eq!(value["cacheReadShareToday"], 0.8);
        assert!(!value.to_string().to_lowercase().contains("cost"));
        assert!(!value.to_string().contains("PROJECT"));
        assert!(!value.to_string().contains("SESSION"));
        let with_cost = w.report(&book, now, false);
        assert_eq!(with_cost["last60s"]["cost"], 0.01);
        assert_eq!(with_cost["modelsToday"][0]["cost"], 0.01);
        assert_eq!(
            w.report(&book, now + 90_000, false)["activeWithin90s"],
            true
        );
        assert_eq!(
            w.report(&book, now + 90_001, false)["activeWithin90s"],
            false
        );
    }
}
