//! Codie's local OpenRouter generation receipts. No provider account access.
use serde_json::json;
use turbotokens_adapter_common::recorded;
use turbotokens_core::{Result, cli::AgentCommandArgs};

mod live;
mod loader;
pub use live::run_live;
mod parser;
mod paths;

pub use loader::load_entries;
pub use paths::{has_data, receipt_files};
pub use turbotokens_adapter_common::period::summarize_entries;

fn latency(mut samples: Vec<u64>) -> serde_json::Value {
    samples.sort_unstable();
    let percentile = |p: usize| {
        samples
            .get((samples.len() * p).div_ceil(100).saturating_sub(1))
            .copied()
    };
    json!({"samples": samples.len(), "p50": percentile(50), "p95": percentile(95)})
}

pub fn run(args: AgentCommandArgs) -> Result<()> {
    let (entries, details) = loader::load(&args.shared)?;
    let show_cost = !args.shared.no_cost;
    recorded::report(
        "OpenRouter Token Usage Report",
        entries,
        args,
        |entries, value| {
            let selected = entries
                .iter()
                .map(|e| &details[e.session_id.as_ref()])
                .collect::<Vec<_>>();
            value["generations"] = json!({
                "agent":"codie", "route":"openrouter",
                "count": selected.len(),
                "reasoningTokensWithinOutput": selected.iter().map(|d| d.reasoning_tokens).sum::<u64>(),
                "firstTokenMs": latency(selected.iter().filter_map(|d| d.first_token_ms).collect()),
                "latencyMs": latency(selected.iter().map(|d| d.latency_ms).collect()),
                "errors": selected.iter().filter(|d| d.finish == "error").count(),
                "outputLimitReached": selected.iter().filter(|d| d.finish == "length").count(),
                "servedModelChanged": selected.iter().zip(entries).filter(|(d, e)| Some(d.requested_model.as_str()) != e.model.as_deref()).count(),
            });
            if show_cost {
                value["billing"]["byokRows"] =
                    json!(selected.iter().filter(|d| d.byok == Some(true)).count());
            }
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use turbotokens_core::{PricingMap, cli::SharedArgs};
    use turbotokens_test_support::{EnvVarsGuard, fs_fixture};
    fn receipt(id: char, cost: Option<f64>) -> serde_json::Value {
        json!({"schema":"commits.openrouter.v1","source":"codie","timestamp":"2026-12-12T00:15:00.000Z",
               "generation":id.to_string().repeat(64),"model":"lab/model","requestedModel":"lab/model",
               "inputTokens":50,"cacheReadTokens":40,"cacheCreationTokens":10,"outputTokens":30,
               "reasoningTokens":15,"totalTokens":130,"costUsd":cost,"byok":false,
               "latencyMs":2300,"firstTokenMs":500,"finish":"stop"})
    }

    #[test]
    fn one_generation_one_charge_even_with_a_mirror_and_partial_tail() {
        let row = receipt('a', Some(0.00036));
        let free = receipt('b', Some(0.0));
        let unknown = receipt('c', None);
        let tmp = fs_fixture!({
            "2026-12-12.jsonl": format!("{row}\n{free}\n{unknown}\n{{\"schema\":"),
            "2026-12-13.jsonl": format!("{row}\n"),
            "2026-88-99.jsonl": "invalid date",
            "sessions.jsonl": "ignored",
            "workspace/2026-12-12.jsonl": "ignored",
        });
        let _env = EnvVarsGuard::set_many([(
            "OPENROUTER_USAGE_DIR",
            Some(tmp.root().as_os_str().to_os_string()),
        )]);
        assert!(has_data());
        assert_eq!(receipt_files().unwrap().len(), 2);
        let entries = load_entries(
            &SharedArgs {
                timezone: Some("America/Los_Angeles".to_owned()),
                ..Default::default()
            },
            &PricingMap::default(),
        )
        .unwrap();
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].date, "2026-12-11");
        assert_eq!(entries[0].cost, 0.00036);
        assert_eq!(entries[1].data.cost_usd, Some(0.0));
        assert_eq!(entries[2].data.cost_usd, None);
        let rows =
            summarize_entries(&entries, turbotokens_core::cli::AgentReportKind::Daily).unwrap();
        assert_eq!(rows[0].total_tokens(), 390);
        assert_eq!(rows[0].total_cost, 0.00036);
    }

    #[test]
    fn corrupt_or_impossible_rows_cannot_silently_fabricate_cost() {
        for (key, value) in [
            ("costUsd", json!(-1)),
            ("totalTokens", json!(999)),
            ("model", json!("/home/user/model")),
            ("source", json!("other")),
            ("schema", json!("v2")),
            ("firstTokenMs", json!(3200)),
            ("reasoningTokens", json!(31)),
            ("timestamp", json!("bad")),
            ("generation", json!("not-a-hash")),
        ] {
            let mut r = receipt('a', Some(0.0));
            r[key] = value;
            assert!(
                parser::Receipt::parse(r.to_string().as_bytes()).is_none(),
                "{key}"
            );
        }
        let row = receipt('a', Some(1.0));
        let other = receipt('a', Some(0.5));
        let tmp = fs_fixture!({"2026-11-05.jsonl": format!("{row}\n{other}\n")});
        let _env = EnvVarsGuard::set_many([(
            "OPENROUTER_USAGE_DIR",
            Some(tmp.root().as_os_str().to_os_string()),
        )]);
        assert!(loader::load(&SharedArgs::default()).is_err());
    }

    #[test]
    fn nearest_rank_keeps_missing_latency_out_of_the_sample() {
        assert_eq!(latency(vec![]), json!({"samples":0,"p50":null,"p95":null}));
        assert_eq!(
            latency((1..=20).rev().collect()),
            json!({"samples":20,"p50":10,"p95":19})
        );
    }
}
