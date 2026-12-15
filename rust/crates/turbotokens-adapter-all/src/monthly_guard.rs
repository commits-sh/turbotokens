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
    input_tokens: u64,
    output_tokens: u64,
    cache_creation_tokens: u64,
    cache_read_tokens: u64,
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
    compare_cost(cost, new_cost, tokens == new_tokens)
}

fn compare_cost(cost: f64, new_cost: f64, unchanged: bool) -> Result<()> {
    if !valid_cost(cost)
        || !valid_cost(new_cost)
        || material_drop(cost, new_cost)
        || (unchanged && material_drop(new_cost, cost))
    {
        return Err(cli_error(format!(
            "{KEY}: historical cost changed. Review pricing and token categories before publishing."
        )));
    }
    Ok(())
}

// The four public categories can move independently. Some agents include
// extra usage only in totalTokens, and not all usage is attributed to a model.
type Components = [u64; 4];

fn model_counts(model: &ModelBreakdown) -> Components {
    [
        model.input_tokens,
        model.output_tokens,
        model.cache_creation_tokens,
        model.cache_read_tokens,
    ]
}

fn check_counts(before: Components, after: Components) -> Result<()> {
    let fields = [
        "inputTokens",
        "outputTokens",
        "cacheCreationTokens",
        "cacheReadTokens",
    ];
    for ((old, new), field) in before.into_iter().zip(after).zip(fields) {
        if new < old {
            return Err(cli_error(format!(
                "{KEY}: {field} fell. Check for a partial scan or a change of scope."
            )));
        }
    }
    Ok(())
}

// Some agents report usage with no model name. Others include additional
// tokens (e.g. Grok reasoning) only in the total. Track both independently.
fn remainders(
    agent: &str,
    total: u64,
    mut counts: Components,
    models: &[ModelBreakdown],
) -> Option<(Components, u64)> {
    // Codex keeps the provider's explicit total even when it falls below
    // the sum of the categories. In that case no extra tokens are implied.
    let extra = match counts.into_iter().try_fold(total, u64::checked_sub) {
        Some(tokens) => tokens,
        None if agent == "codex" => 0,
        None => return None,
    };
    for model in models {
        for (count, named) in counts.iter_mut().zip(model_counts(model)) {
            *count = count.checked_sub(named)?;
        }
    }
    Some((counts, extra))
}

fn add_counts(total: &mut Components, counts: Components) -> Option<()> {
    for (sum, value) in total.iter_mut().zip(counts) {
        *sum = sum.checked_add(value)?;
    }
    Some(())
}

impl Totals {
    fn counts(&self) -> Components {
        [
            self.input_tokens,
            self.output_tokens,
            self.cache_creation_tokens,
            self.cache_read_tokens,
        ]
    }

    fn matches<'a>(&self, mut rows: impl Iterator<Item = &'a Totals>) -> bool {
        let mut counts = [0; 4];
        let mut cost = 0.0;
        let tokens = rows.try_fold(0u64, |sum, row| {
            add_counts(&mut counts, row.counts())?;
            cost += row.total_cost;
            sum.checked_add(row.total_tokens)
        });
        tokens == Some(self.total_tokens)
            && counts == self.counts()
            && consistent_cost(cost, self.total_cost)
    }
}

// Reports can include unattributed tokens. Compare the two published sets
// of model counts with one another, not with the all-inclusive headline.
fn valid_month(month: &Month) -> bool {
    let mut names = BTreeSet::new();
    let mut by_model = BTreeMap::new();
    for agent in &month.agents {
        if !names.insert(&agent.agent) {
            return false;
        }
        let mut seen = BTreeSet::new();
        for model in &agent.model_breakdowns {
            if !seen.insert(&model.model_name) {
                return false;
            }
            let (counts, cost) = by_model.entry(&model.model_name).or_insert(([0; 4], 0.0));
            *cost += model.cost;
            if add_counts(counts, model_counts(model)).is_none() {
                return false;
            }
        }
    }
    month
        .totals
        .matches(month.agents.iter().map(|agent| &agent.totals))
        && !month.agents.is_empty()
        && by_model.len() == month.model_breakdowns.len()
        && month.model_breakdowns.iter().all(|m| {
            by_model
                .remove(&m.model_name)
                .is_some_and(|(counts, cost)| {
                    counts == model_counts(m) && consistent_cost(m.cost, cost)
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

fn incomplete() -> crate::CliError {
    cli_error(format!(
        "{KEY}: incomplete monthly report. Check the scan and report scope."
    ))
}

fn compare_agent(prior: Agent, new: &AllRow) -> Result<()> {
    compare(
        prior.totals.total_tokens,
        prior.totals.total_cost,
        new.total_tokens,
        new.total_cost,
    )?;
    let before = prior.totals.counts();
    let after = [
        new.input_tokens,
        new.output_tokens,
        new.cache_creation_tokens,
        new.cache_read_tokens,
    ];
    check_counts(before, after)?;
    let (old_unnamed, old_extra) = remainders(
        &prior.agent,
        prior.totals.total_tokens,
        before,
        &prior.model_breakdowns,
    )
    .ok_or_else(incomplete)?;
    let (new_unnamed, new_extra) =
        remainders(new.agent, new.total_tokens, after, &new.model_breakdowns)
            .ok_or_else(incomplete)?;
    check_counts(old_unnamed, new_unnamed)?;
    if new_extra < old_extra {
        return Err(cli_error(format!(
            "{KEY}: tokens outside the four reported categories fell. Check the source totals."
        )));
    }
    for model in prior.model_breakdowns {
        let next = new
            .model_breakdowns
            .iter()
            .find(|m| m.model_name == model.model_name)
            .ok_or_else(incomplete)?;
        let before = model_counts(&model);
        let after = model_counts(next);
        check_counts(before, after)?;
        // Prior JSON omits per-model extras. This model has provably
        // grown if its extras exceed the entire agent's prior extras.
        let unchanged = before == after && next.extra_total_tokens <= old_extra;
        compare_cost(model.cost, next.cost, unchanged)?;
    }
    Ok(())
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
        || !old.totals.matches(old.monthly.iter().map(|m| &m.totals))
        || rows.is_empty()
    {
        return Err(incomplete());
    }
    compare(
        old.totals.total_tokens,
        old.totals.total_cost,
        rows.iter()
            .try_fold(0u64, |sum, row| sum.checked_add(row.total_tokens))
            .ok_or_else(incomplete)?,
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
            compare_agent(prior, new)?;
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
