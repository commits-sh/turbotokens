//! An explicit view of native sessions linked by T3 Code, never a new
//! contribution to the all-agent total. A thread may predate its T3 link.
mod links;
mod loader;

use loader::LinkedReader;
use serde_json::json;
use std::collections::HashSet;
use turbotokens_adapter_common::{
    filter_loaded_entries_by_date,
    live::snapshot::{self, Reader},
    period,
};
use turbotokens_core::{
    PricingMap, Result,
    cli::{AgentCommandArgs, LiveArgs},
    cli_error, first_column, log_level, print_json_or_jq, print_usage_table, sort_summaries,
    summary_period, totals_json, wants_json,
};

pub fn run_live(args: &LiveArgs) -> Result<()> {
    snapshot::run(args, LinkedReader::default())
}

pub fn run(args: AgentCommandArgs) -> Result<()> {
    let mut reader = LinkedReader::default();
    let shared = &args.shared;
    let files = reader.files()?;
    let (claude_links, codex_links) = reader.counts();
    let pricing = PricingMap::load_with_overrides(
        shared.offline,
        log_level() != Some(0),
        shared.pricing_overrides.iter(),
    );
    let mut entries = reader
        .rows(&files, shared, &pricing)?
        .into_iter()
        .map(|row| row.entry)
        .collect::<Vec<_>>();
    let found = entries
        .iter()
        .map(|e| &e.session_id)
        .collect::<HashSet<_>>()
        .len();
    if found < claude_links + codex_links || found == 0 {
        eprintln!(
            "T3 Code has {} strong Claude Code or Codex links. Found local usage for {found} native sessions.",
            claude_links + codex_links
        );
    }
    filter_loaded_entries_by_date(&mut entries, shared);
    let mut rows = period::summarize_entries(&entries, args.kind)?;
    sort_summaries(&mut rows, &shared.order, summary_period);
    if wants_json(shared) {
        if !shared.no_cost && entries.iter().any(|e| e.missing_pricing_model.is_some()) {
            if std::env::var("TURBOTOKENS_REQUIRE_PRICING").as_deref() == Ok("1") {
                return Err(cli_error(
                    "Missing T3-linked model prices. No report written because TURBOTOKENS_REQUIRE_PRICING=1.",
                ));
            }
            eprintln!("Partial cost for T3-linked sessions. Some model prices are unavailable.");
        }
        let mut value = period::report_from_rows(&rows, args.kind);
        value["scope"] = json!("T3-linked sessions");
        value["coverage"] = json!({"claudeLinks":claude_links,"codexLinks":codex_links,"localSessionsWithUsage":found});
        let (claude, codex): (Vec<_>, Vec<_>) = entries
            .into_iter()
            .partition(|e| e.project.as_ref() == "claude");
        for (name, group) in [("claude", claude), ("codex", codex)] {
            value["providers"][name] = totals_json(&period::summarize_entries(&group, args.kind)?);
        }
        return print_json_or_jq(value, shared.jq.as_deref(), shared.no_cost);
    }
    print_usage_table(
        "T3-linked sessions (included in Claude Code and Codex)",
        first_column(args.kind),
        &rows,
        shared,
        false,
        None,
    )
}
