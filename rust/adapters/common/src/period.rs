//! Shared reporting for sources with ordinary token, cost and session fields.
use std::collections::BTreeMap;

use serde_json::{Value, json};

use turbotokens_core::{
    BucketKind, LoadedEntry, Result, SessionAccumulator,
    cli::{AgentReportKind, WeekDay},
    summarize_by_key, summarize_summaries_by_bucket, totals_json,
};

pub fn report_from_rows(rows: &[turbotokens_core::UsageSummary], kind: AgentReportKind) -> Value {
    let rows_json = rows
        .iter()
        .map(|row| {
            turbotokens_core::agent_summary_json(row, kind, kind == AgentReportKind::Session)
        })
        .collect::<Vec<_>>();
    json!({
        rows_key(kind): rows_json,
        "totals": totals_json(rows),
    })
}

pub fn summarize_entries(
    entries: &[LoadedEntry],
    kind: AgentReportKind,
) -> Result<Vec<turbotokens_core::UsageSummary>> {
    summarize_with_week_start(entries, kind, WeekDay::Monday)
}

/// The unified CLI and new sources use Monday. Muse has published Sunday
/// buckets since before this helper was shared.
pub fn summarize_with_week_start(
    entries: &[LoadedEntry],
    kind: AgentReportKind,
    week_start: WeekDay,
) -> Result<Vec<turbotokens_core::UsageSummary>> {
    match kind {
        AgentReportKind::Daily => summarize_by_key(
            entries,
            |entry| entry.date.clone(),
            |date| (date.to_string(), None),
        ),
        AgentReportKind::Monthly => {
            let daily = summarize_entries(entries, AgentReportKind::Daily)?;
            Ok(summarize_summaries_by_bucket(
                &daily,
                BucketKind::Monthly,
                week_start,
            ))
        }
        AgentReportKind::Session => {
            let mut groups = BTreeMap::<String, SessionAccumulator>::new();
            for entry in entries {
                groups
                    .entry(entry.session_id.to_string())
                    .or_default()
                    .add_entry(entry);
            }
            groups
                .into_values()
                .map(SessionAccumulator::into_summary)
                .collect()
        }
        AgentReportKind::Weekly => {
            let daily = summarize_entries(entries, AgentReportKind::Daily)?;
            Ok(summarize_summaries_by_bucket(
                &daily,
                BucketKind::Weekly,
                week_start,
            ))
        }
    }
}

fn rows_key(kind: AgentReportKind) -> &'static str {
    match kind {
        AgentReportKind::Daily => "daily",
        AgentReportKind::Weekly => "weekly",
        AgentReportKind::Monthly => "monthly",
        AgentReportKind::Session => "sessions",
    }
}

/// Keep the ordinary report on wide terminals and pipes. The existing compact
/// grid still needs about 60 columns, so stack values in smaller split panes.
pub fn print_report(
    title: &str,
    rows: &[turbotokens_core::UsageSummary],
    kind: AgentReportKind,
    shared: &turbotokens_core::cli::SharedArgs,
) -> Result<()> {
    if try_print_narrow(title, rows, kind, shared)? {
        return Ok(());
    }
    turbotokens_core::print_usage_table(
        title,
        turbotokens_core::first_column(kind),
        rows,
        shared,
        false,
        None,
    )
}

/// Return false to keep the caller's normal formatting and table options.
pub fn try_print_narrow(
    title: &str,
    rows: &[turbotokens_core::UsageSummary],
    kind: AgentReportKind,
    shared: &turbotokens_core::cli::SharedArgs,
) -> Result<bool> {
    use std::io::{self, IsTerminal, Write};
    let width = turbotokens_core::terminal_width();
    let stdout = io::stdout();
    // The 64-character generation ID and last activity need extra space.
    let minimum = if kind == AgentReportKind::Session {
        192
    } else {
        62
    };
    if !stdout.is_terminal() || width >= minimum || rows.is_empty() {
        return Ok(false);
    }
    let mut out = io::BufWriter::new(stdout.lock());
    narrow_report(&mut out, width, title, rows, shared)?;
    out.flush()?;
    if !shared.no_cost {
        turbotokens_core::print_missing_pricing_warnings(rows, shared.offline);
    }
    Ok(true)
}

fn narrow_report(
    out: &mut impl std::io::Write,
    width: usize,
    title: &str,
    rows: &[turbotokens_core::UsageSummary],
    shared: &turbotokens_core::cli::SharedArgs,
) -> std::io::Result<()> {
    use turbotokens_core::{
        escape_terminal_text, format_currency, format_number, summary_period, truncate_to_width,
    };
    let mut line = |text: &str| {
        writeln!(
            out,
            "{}",
            truncate_to_width(&escape_terminal_text(text), width)
        )
    };
    if turbotokens_core::log_level() != Some(0) {
        if let Some((head, note)) = title.split_once(" (") {
            line(head)?;
            line(note.trim_end_matches(')'))?;
        } else {
            line(title)?;
        }
    }
    let mut sum = 0u64;
    let mut cost = 0.;
    for row in rows {
        sum = sum.saturating_add(row.total_tokens());
        cost += row.total_cost;
        line("")?;
        line(summary_period(row))?;
        line(&format!("{} tokens", format_number(row.total_tokens())))?;
        if !shared.no_cost {
            line(&format_currency(row.total_cost))?;
        }
        line(&format!("  In     {}", format_number(row.input_tokens)))?;
        line(&format!("  Out    {}", format_number(row.output_tokens)))?;
        line(&format!(
            "  Read   {}",
            format_number(row.cache_read_tokens)
        ))?;
        line(&format!(
            "  Write  {}",
            format_number(row.cache_creation_tokens)
        ))?;
        if let Some(stamp) = &row.last_activity {
            line(&format!("  Last   {stamp}"))?;
        }
        if shared.breakdown {
            for item in &row.model_breakdowns {
                line(&format!("  {}", item.model_name))?;
                let n = item
                    .input_tokens
                    .saturating_add(item.output_tokens)
                    .saturating_add(item.cache_creation_tokens)
                    .saturating_add(item.cache_read_tokens)
                    .saturating_add(item.extra_total_tokens);
                line(&format!("    {} tokens", format_number(n)))?;
                if !shared.no_cost {
                    line(&format!("    {}", format_currency(item.cost)))?;
                }
            }
        } else {
            for model in &row.models_used {
                line(&format!("  {model}"))?;
            }
        }
    }
    if rows.len() > 1 {
        line("")?;
        line(&format!("Total  {} tokens", format_number(sum)))?;
        if !shared.no_cost {
            line(&format_currency(cost))?;
        }
    }
    Ok(())
}
