//! Optional comparison with the caller's last accepted unified monthly JSON.
//! Never create a baseline, update it, or print report data on failure.
use super::types::AllRow;
use crate::{ModelBreakdown, Result, cli_error};
use serde::Deserialize;

const KEY: &str = "TURBOTOKENS_PREVIOUS_MONTHLY";

#[derive(Deserialize)]
struct Report {
    monthly: Vec<Month>,
    totals: Totals,
}

#[derive(Deserialize)]
struct Month {
    period: String,
    agents: Vec<Agent>,
    #[serde(flatten)]
    totals: Totals,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Agent {
    agent: String,
    model_breakdowns: Vec<ModelBreakdown>,
    #[serde(flatten)]
    totals: Totals,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Totals {
    total_tokens: u64,
    total_cost: f64,
}

fn compare(tokens: u64, cost: f64, new_tokens: u64, new_cost: f64) -> Result<()> {
    if new_tokens < tokens {
        return Err(cli_error(format!(
            "{KEY}: a token count fell. Check for a partial scan or a change of scope."
        )));
    }
    if !cost.is_finite()
        || cost < 0.0
        || !new_cost.is_finite()
        || new_cost < 0.0
        || cost - new_cost > 0.005
        || (tokens == new_tokens && new_cost - cost > 0.005)
    {
        return Err(cli_error(format!(
            "{KEY}: historical cost changed. Review pricing and token categories before publishing."
        )));
    }
    Ok(())
}

fn model_tokens(row: &ModelBreakdown) -> u64 {
    // Prior JSON has no separate reasoning field. Compare the four public
    // components here and the full token count at agent and month level.
    row.input_tokens
        .saturating_add(row.output_tokens)
        .saturating_add(row.cache_creation_tokens)
        .saturating_add(row.cache_read_tokens)
}

pub(super) fn check(rows: &[AllRow], by_agent: bool, no_cost: bool) -> Result<()> {
    let Some(path) = std::env::var_os(KEY) else {
        return Ok(());
    };
    if !by_agent || no_cost {
        return Err(cli_error(format!(
            "{KEY} requires monthly --json --by-agent with costs."
        )));
    }
    let file = std::fs::File::open(path)
        .map_err(|err| cli_error(format!("{KEY}: cannot open previous report: {err}")))?;
    let old: Report = serde_json::from_reader(std::io::BufReader::new(file)).map_err(|_| {
        cli_error(format!(
            "{KEY}: expected a complete monthly --json --by-agent report."
        ))
    })?;
    let incomplete = || {
        cli_error(format!(
            "{KEY}: incomplete monthly report. Check the scan and report scope."
        ))
    };
    if old.monthly.is_empty()
        || rows.is_empty()
        || old
            .monthly
            .iter()
            .try_fold(0u64, |sum, m| sum.checked_add(m.totals.total_tokens))
            != Some(old.totals.total_tokens)
    {
        return Err(incomplete());
    }
    compare(
        old.totals.total_tokens,
        old.totals.total_cost,
        rows.iter().map(|r| r.total_tokens).sum(),
        rows.iter().map(|r| r.total_cost).sum(),
    )?;
    for month in old.monthly {
        let current = rows
            .iter()
            .find(|r| r.period == month.period)
            .ok_or_else(incomplete)?;
        compare(
            month.totals.total_tokens,
            month.totals.total_cost,
            current.total_tokens,
            current.total_cost,
        )?;
        let agents = current.agent_breakdowns.as_deref().ok_or_else(incomplete)?;
        if month.agents.is_empty() {
            return Err(incomplete());
        }
        for prior in month.agents {
            let new = agents
                .iter()
                .find(|a| a.agent == prior.agent)
                .ok_or_else(incomplete)?;
            compare(
                prior.totals.total_tokens,
                prior.totals.total_cost,
                new.total_tokens,
                new.total_cost,
            )?;
            for model in prior.model_breakdowns {
                let next = new
                    .model_breakdowns
                    .iter()
                    .find(|m| m.model_name == model.model_name)
                    .ok_or_else(incomplete)?;
                compare(
                    model_tokens(&model),
                    model.cost,
                    model_tokens(next),
                    next.cost,
                )?;
            }
        }
    }
    Ok(())
}
