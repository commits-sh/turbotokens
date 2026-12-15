//! Codie's local OpenRouter generation receipts. No provider account access.
#[cfg(test)]
use serde_json::json;
use turbotokens_adapter_common::recorded;
use turbotokens_core::{Result, cli::AgentCommandArgs};

mod live;
mod loader;
pub use live::run_live;
mod parser;
mod paths;
mod performance;

pub use loader::load_entries;
pub use paths::{has_data, receipt_files};
pub use turbotokens_adapter_common::period::summarize_entries;

pub fn run(args: AgentCommandArgs) -> Result<()> {
    let (entries, details) = loader::load(&args.shared)?;
    let show_cost = !args.shared.no_cost;
    recorded::report(
        "OpenRouter Token Usage Report",
        entries,
        args,
        |entries, value| performance::enrich(entries, &details, show_cost, value),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use turbotokens_core::{PricingMap, cli::SharedArgs};
    use turbotokens_test_support::{EnvVarsGuard, fs_fixture};
    pub(super) fn receipt(id: char, cost: Option<f64>) -> serde_json::Value {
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
}
