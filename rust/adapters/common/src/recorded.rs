//! Costs reported by a service are separate from list-price estimates.
//! Do not send requests to a pricing service to fill in an absent charge.
use std::{io::IsTerminal, sync::Arc};

use serde_json::json;
use turbotokens_core::{
    LoadedEntry, Result, TimestampMs, TokenUsageRaw, UsageEntry, UsageMessage,
    cli::AgentCommandArgs, format_rfc3339_millis, print_json_or_jq, sort_summaries, summary_period,
    wants_json,
};

use super::{filter_loaded_entries_by_date, period};

pub struct RecordedTurn {
    pub source: &'static str,
    pub model: String,
    pub timestamp: TimestampMs,
    pub date: String,
    pub session: String,
    pub id: String,
    pub usage: TokenUsageRaw,
    pub cost: Option<f64>,
}

impl RecordedTurn {
    pub fn into_entry(self) -> LoadedEntry {
        let data = UsageEntry {
            session_id: Some(self.session.clone()),
            timestamp: format_rfc3339_millis(self.timestamp),
            version: None,
            message: UsageMessage {
                usage: self.usage,
                model: Some(self.model.clone()),
                id: Some(self.id),
            },
            cost_usd: self.cost,
            request_id: None,
            is_api_error_message: None,
            is_sidechain: None,
        };
        LoadedEntry {
            date: self.date,
            timestamp: self.timestamp,
            data,
            project: Arc::from(self.source),
            session_id: Arc::from(self.session),
            project_path: Arc::from(self.source),
            cost: self.cost.unwrap_or_default(),
            extra_total_tokens: 0,
            credits: None,
            message_count: Some(1),
            // A missing recorded charge cannot be recovered by fetching
            // model prices. check_charges handles this in both report paths.
            missing_pricing_model: None,
            model: Some(self.model),
            usage_limit_reset_time: None,
        }
    }
}

/// Account totals are available even if a service withheld its charge.
/// Never silently treat the unknown part as a known zero.
pub fn check_charges(
    source: &str,
    entries: &[LoadedEntry],
    shared: &turbotokens_core::cli::SharedArgs,
) -> Result<usize> {
    let missing = entries.iter().filter(|r| r.data.cost_usd.is_none()).count();
    if !shared.no_cost && missing != 0 {
        if wants_json(shared) && std::env::var("TURBOTOKENS_REQUIRE_PRICING").as_deref() == Ok("1")
        {
            return Err(turbotokens_core::cli_error(format!(
                "Missing {source} charges. No report written because TURBOTOKENS_REQUIRE_PRICING=1."
            )));
        }
        let source = source.strip_suffix(" Token Usage Report").unwrap_or(source);
        let subject = if missing == 1 {
            "record has"
        } else {
            "records have"
        };
        let heading = format!("Partial cost for {source}.");
        let detail = format!("{missing} {subject} no recorded charge.");
        let narrow = std::io::stderr().is_terminal()
            && heading.len() + 1 + detail.len() > turbotokens_core::terminal_width();
        eprintln!("{heading}{}{detail}", if narrow { "\n" } else { " " });
    }
    Ok(missing)
}

/// Native JSON remains compatible with the unified report. The extra object
/// covers only rows in the requested period, never the unfiltered history.
pub fn report(
    title: &str,
    mut entries: Vec<LoadedEntry>,
    args: AgentCommandArgs,
    enrich: impl FnOnce(&[LoadedEntry], &mut serde_json::Value),
) -> Result<()> {
    let shared = &args.shared;
    filter_loaded_entries_by_date(&mut entries, shared);
    let mut rows = period::summarize_entries(&entries, args.kind)?;
    sort_summaries(&mut rows, &shared.order, summary_period);
    let missing = check_charges(title, &entries, shared)?;
    if wants_json(shared) {
        let mut value = period::report_from_rows(&rows, args.kind);
        if !shared.no_cost {
            value["billing"] = json!({
                "complete": missing == 0,
                "unpricedRows": missing,
                "zeroChargeRows": entries.iter().filter(|r| r.data.cost_usd == Some(0.0)).count(),
                "recordedCostUsd": entries.iter().filter_map(|r| r.data.cost_usd).fold(0.0, |sum, cost| sum + cost),
            });
        }
        enrich(&entries, &mut value);
        return print_json_or_jq(value, shared.jq.as_deref(), shared.no_cost);
    }
    period::print_report(title, &rows, args.kind, shared)
}
