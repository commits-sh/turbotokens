//! Explicit Cursor CSV snapshot of Grok Bot model slots. Grok Build has a
//! separate adapter. No account access, download or quota-to-token conversion.
use jiff::tz::TimeZone;
use std::fs;
use turbotokens_adapter_common::recorded;
use turbotokens_core::{
    LoadedEntry, PricingMap, Result,
    cli::{AgentCommandArgs, SharedArgs},
    parse_tz,
};

mod live;
pub use live::run_live;
mod parser;
mod paths;

pub use paths::{export_path, has_data};
pub use turbotokens_adapter_common::period::summarize_entries;

fn load(shared: &SharedArgs) -> Result<Vec<LoadedEntry>> {
    let Some(path) = export_path() else {
        return Ok(vec![]);
    };
    let tz = parse_tz(shared.timezone.as_deref()).unwrap_or_else(TimeZone::system);
    parser::load(&fs::read_to_string(path)?, &tz)
}

pub fn load_entries(shared: &SharedArgs, _: &PricingMap) -> Result<Vec<LoadedEntry>> {
    load(shared)
}

pub fn run(args: AgentCommandArgs) -> Result<()> {
    if export_path().is_none() {
        return Err(turbotokens_core::cli_error(
            "Set GROK_BOT_USAGE_CSV to one Cursor usage CSV export.",
        ));
    }
    recorded::report(
        "Grok Bot Token Usage Report",
        load(&args.shared)?,
        args,
        |entries, value| {
            value["export"] = serde_json::json!({"records":entries.len(),
            "dayOnlyRecords":entries.iter().filter(|r| r.data.timestamp.len()==10).count()});
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use turbotokens_test_support::{EnvVarsGuard, fs_fixture};

    #[test]
    fn counts_only_bot_rows_with_disjoint_cache_buckets() {
        let row = "2026-12-12T00:05:00.000Z,\"private, \"\"note\"\"\ntext\",Grok Bot.CUA,150,100,200,20,370,$0.12";
        let f = fs_fixture!({"one.csv":format!("\u{feff}Date,Notes,Model,Input (w/ Cache Write),Input (w/o Cache Write),Cache Read,Output Tokens,Total Tokens,Cost\r\n{row}\r\n{row}\r\n2026-12-12,,bot-assist,150,100,200,20,370,Included\n2026-12-12,,other,150,100,200,20,370,$10"),
                            "another.csv": "ignored"});
        let _env = EnvVarsGuard::set_many([(
            "GROK_BOT_USAGE_CSV",
            Some(f.path("one.csv").into_os_string()),
        )]);
        assert!(has_data());
        let entries = load(&SharedArgs {
            timezone: Some("America/Los_Angeles".into()),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(entries.len(), 3);
        let u = &entries[0].data.message.usage;
        assert_eq!(
            (
                u.input_tokens,
                u.cache_creation_input_tokens,
                u.cache_read_input_tokens,
                u.output_tokens
            ),
            (100, 50, 200, 20)
        );
        assert_ne!(entries[0].data.message.id, entries[1].data.message.id);
        assert_eq!(entries[0].date, "2026-12-11");
        assert_eq!(entries[2].date, "2026-12-12");
        assert_eq!(entries[2].data.cost_usd, None);
        let rows =
            summarize_entries(&entries, turbotokens_core::cli::AgentReportKind::Daily).unwrap();
        assert_eq!(rows[0].total_tokens(), 740);
        assert_eq!(rows[0].total_cost, 0.24);
        assert_eq!(rows[1].total_tokens(), 370);
    }
}
