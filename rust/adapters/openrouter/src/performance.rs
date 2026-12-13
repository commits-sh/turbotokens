//! Compare like work. A Codie role is optional. The model is the one the
//! provider returned. An unpriced response still contributes to latency.
use super::parser::Details;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use turbotokens_adapter_common::live::TokenTotals;
use turbotokens_core::LoadedEntry;

fn latency(mut samples: Vec<u64>) -> Value {
    samples.sort_unstable();
    let percentile = |p: usize| {
        samples
            .get((samples.len() * p).div_ceil(100).saturating_sub(1))
            .copied()
    };
    json!({"samples":samples.len(),"p50":percentile(50),"p95":percentile(95)})
}

#[derive(Default)]
struct Stats<'a> {
    totals: TokenTotals,
    elapsed: Vec<u64>,
    first: Vec<u64>,
    requested: BTreeSet<&'a str>,
    reasoning: u64,
    byok: usize,
    unpriced: usize,
    errors: usize,
    limited: usize,
    changed: usize,
}

impl<'a> Stats<'a> {
    fn add(&mut self, entry: &LoadedEntry, d: &'a Details) {
        self.totals.add(entry.data.message.usage, entry.cost);
        self.elapsed.push(d.latency_ms);
        self.first.extend(d.first_token_ms);
        self.requested.insert(&d.requested_model);
        self.reasoning = self.reasoning.saturating_add(d.reasoning_tokens);
        self.byok += usize::from(d.byok == Some(true));
        self.unpriced += usize::from(entry.data.cost_usd.is_none());
        self.errors += usize::from(d.finish == "error");
        self.limited += usize::from(d.finish == "length");
        self.changed += usize::from(Some(d.requested_model.as_str()) != entry.model.as_deref());
    }

    fn json(self, show_cost: bool) -> Value {
        let count = self.elapsed.len();
        let elapsed_ms = self.elapsed.iter().map(|&n| n as u128).sum::<u128>();
        let t = self.totals;
        let mut value = json!({
            "count":count,
            "requestedModels": self.requested,
            "inputTokens": t.input_tokens,
            "outputTokens": t.output_tokens,
            "cacheReadTokens": t.cache_read_tokens,
            "cacheCreationTokens": t.cache_creation_tokens,
            "totalTokens":t.total(),
            "reasoningTokensWithinOutput":self.reasoning,
            "firstTokenMs":latency(self.first),
            "latencyMs":latency(self.elapsed),
            "errors":self.errors,
            "outputLimitReached":self.limited,
            "servedModelChanged":self.changed,
            // Includes first-token delay. Overlapping calls use the sum
            // of their individual durations, never a wall-clock span.
            "outputTokensPerRequestSecond":(elapsed_ms>0).then(|| t.output_tokens as f64*1000.0/elapsed_ms as f64),
        });
        if show_cost {
            value["billing"] = json!({
                "complete":self.unpriced==0,
                "byokRows":self.byok,
                "unpricedRows":self.unpriced,
                "recordedCostUsd":t.cost,
                "meanCostUsd":(self.unpriced==0 && count>0).then(|| t.cost/count as f64),
            });
        }
        value
    }
}

pub(super) fn enrich(
    entries: &[LoadedEntry],
    details: &HashMap<String, Details>,
    show_cost: bool,
    value: &mut Value,
) {
    let mut groups = BTreeMap::<_, Stats<'_>>::new();
    let mut all = Stats::default();
    for entry in entries {
        let d = &details[entry.session_id.as_ref()];
        all.add(entry, d);
        groups
            .entry((d.role.as_deref(), entry.model.as_deref()))
            .or_default()
            .add(entry, d);
    }
    if show_cost {
        value["billing"]["byokRows"] = json!(all.byok);
    }
    let mut metrics = all.json(false);
    metrics["agent"] = json!("codie");
    metrics["route"] = json!("openrouter");
    metrics["byRoleAndModel"] = Value::Array(
        groups
            .into_iter()
            .map(|((role, model), stats)| {
                let mut group = stats.json(show_cost);
                group["role"] = json!(role);
                group["model"] = json!(model);
                group
            })
            .collect(),
    );
    value["generations"] = metrics;
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn nearest_rank_preserves_empty_and_small_samples() {
        assert_eq!(latency(vec![]), json!({"samples":0,"p50":null,"p95":null}));
        assert_eq!(
            latency(vec![1900, 800, 400]),
            json!({"samples":3,"p50":800,"p95":1900})
        );
        assert_eq!(latency((1..=100).rev().collect())["p95"], 95);
    }
}
