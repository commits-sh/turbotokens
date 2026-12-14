//! Optional comparison with the caller's last accepted unified monthly JSON.
//! Never create a baseline, update it, or print report data on failure.
use super::types::AllRow;
use crate::{ModelBreakdown, Result, cli_error};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};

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
    #[serde(rename = "modelBreakdowns")]
    model_breakdowns: Vec<ModelBreakdown>,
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

fn valid_cost(cost: f64) -> bool {
    cost.is_finite() && cost >= 0.0
}

// Allow for subtraction of two rounded binary floats at the half-cent boundary.
fn material_drop(old: f64, new: f64) -> bool {
    old - new > 0.005 + f64::EPSILON * old.abs().max(new.abs())
}

fn consistent_cost(a: f64, b: f64) -> bool {
    valid_cost(a) && valid_cost(b) && !material_drop(a, b) && !material_drop(b, a)
}

fn compare(tokens: u64, cost: f64, new_tokens: u64, new_cost: f64) -> Result<()> {
    if new_tokens < tokens {
        return Err(cli_error(format!(
            "{KEY}: a token count fell. Check for a partial scan or a change of scope."
        )));
    }
    if !valid_cost(cost)
        || !valid_cost(new_cost)
        || material_drop(cost, new_cost)
        || (tokens == new_tokens && material_drop(new_cost, cost))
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

// Reports can include unattributed tokens. Compare the two published sets
// of model counts with one another, not with the all-inclusive headline.
fn valid_month(month: &Month) -> bool {
    let mut names = BTreeSet::new();
    let mut by_model = BTreeMap::new();
    let mut total = 0u64;
    for agent in &month.agents {
        if !names.insert(&agent.agent) {
            return false;
        }
        let Some(sum) = total.checked_add(agent.totals.total_tokens) else {
            return false;
        };
        total = sum;
        let mut seen = BTreeSet::new();
        for model in &agent.model_breakdowns {
            if !seen.insert(&model.model_name) {
                return false;
            }
            let (count, cost) = by_model.entry(&model.model_name).or_insert((0u64, 0.0));
            *cost += model.cost;
            let Some(sum) = count.checked_add(model_tokens(model)) else {
                return false;
            };
            *count = sum;
        }
    }
    total == month.totals.total_tokens
        && consistent_cost(
            month.totals.total_cost,
            month.agents.iter().map(|a| a.totals.total_cost).sum(),
        )
        && !month.agents.is_empty()
        && by_model.len() == month.model_breakdowns.len()
        && month.model_breakdowns.iter().all(|m| {
            by_model.remove(&m.model_name).is_some_and(|(count, cost)| {
                count == model_tokens(m) && consistent_cost(m.cost, cost)
            })
        })
}

fn valid_candidate(row: &AllRow) -> bool {
    valid_cost(row.total_cost)
        && row
            .model_breakdowns
            .iter()
            .all(|model| valid_cost(model.cost))
        && row
            .agent_breakdowns
            .as_deref()
            .is_none_or(|agents| agents.iter().all(valid_candidate))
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
    if !rows.iter().all(valid_candidate) {
        return Err(cli_error(format!(
            "{KEY}: invalid cost in candidate report."
        )));
    }
    let mut periods = BTreeSet::new();
    if old.monthly.is_empty()
        || !old
            .monthly
            .iter()
            .all(|m| periods.insert(&m.period) && valid_month(m))
        || !consistent_cost(
            old.totals.total_cost,
            old.monthly.iter().map(|m| m.totals.total_cost).sum(),
        )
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_exact_half_cent_changes_in_either_direction() {
        for (old, new) in [(0.06, 0.065), (0.06, 0.055), (1000.0, 1000.005)] {
            assert!(compare(1, old, 1, new).is_ok());
            assert!(compare(1, new, 1, old).is_ok());
        }
        assert!(compare(1, 0.06, 1, 0.065001).is_err());
        assert!(compare(1, 0.06, 2, 0.054999).is_err());
    }
}
