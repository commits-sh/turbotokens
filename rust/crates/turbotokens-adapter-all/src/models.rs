//! A single pass over daily agent rows. The day itself already includes every
//! agent, so never add its model breakdown to the individual agent rows.
use std::collections::BTreeMap;

use serde_json::{Value, json};
use turbotokens_core::{
    Align, ModelBreakdown, Result, SimpleTable,
    cli::{ModelSort, ModelsArgs, SortOrder},
    cli_error, escape_terminal_text, format_number, print_json_or_jq, terminal_style,
    terminal_width, wants_json,
};

use super::{loader, types::AllRow};

#[derive(Default, Clone, Copy)]
struct Usage {
    tokens: u64,
    input: u64,
    output: u64,
    writes: u64,
    reads: u64,
    cost: f64,
    partial: bool,
}

fn overflow() -> turbotokens_core::CliError {
    cli_error("Model totals exceed the supported range.")
}

impl Usage {
    fn model(m: &ModelBreakdown) -> Result<Self> {
        let tokens = [
            m.input_tokens,
            m.output_tokens,
            m.cache_creation_tokens,
            m.cache_read_tokens,
        ]
        .into_iter()
        .try_fold(m.extra_total_tokens, u64::checked_add)
        .ok_or_else(overflow)?;
        Ok(Self {
            tokens,
            input: m.input_tokens,
            output: m.output_tokens,
            writes: m.cache_creation_tokens,
            reads: m.cache_read_tokens,
            cost: m.cost,
            partial: m.missing_pricing,
        })
    }

    fn add(&mut self, row: Self) -> Result<()> {
        self.tokens = self.tokens.checked_add(row.tokens).ok_or_else(overflow)?;
        self.input = self.input.checked_add(row.input).ok_or_else(overflow)?;
        self.output = self.output.checked_add(row.output).ok_or_else(overflow)?;
        self.writes = self.writes.checked_add(row.writes).ok_or_else(overflow)?;
        self.reads = self.reads.checked_add(row.reads).ok_or_else(overflow)?;
        self.cost += row.cost;
        if !self.cost.is_finite() || row.cost < 0.0 {
            return Err(overflow());
        }
        self.partial |= row.partial;
        Ok(())
    }

    fn cache_share(&self) -> Option<f64> {
        let inputs = self.input as f64 + self.reads as f64 + self.writes as f64;
        (inputs > 0.0).then(|| self.reads as f64 / inputs)
    }

    fn json(&self, prices: bool) -> Value {
        let mut data = json!({
            "totalTokens": self.tokens, "inputTokens": self.input, "outputTokens": self.output,
            "cacheReadTokens": self.reads, "cacheCreationTokens": self.writes,
            "cacheReadShare": self.cache_share(),
        });
        if prices {
            data["totalCost"] = json!(self.cost);
            data["costIsPartial"] = json!(self.partial);
            data["costPer1KOutput"] = json!(
                (!self.partial && self.output > 0).then(|| self.cost / self.output as f64 * 1000.0)
            );
        }
        data
    }
}

#[derive(Default)]
struct Model<'a> {
    usage: Usage,
    agents: BTreeMap<&'static str, Usage>,
    first: &'a str,
    last: &'a str,
    days: usize,
}

impl<'a> Model<'a> {
    fn add(&mut self, day: &'a str, agent: &'static str, usage: Usage) -> Result<()> {
        // Days arrive together, in either ascending or descending order.
        if self.days == 0 || day < self.first || day > self.last {
            self.first = if self.days == 0 {
                day
            } else {
                self.first.min(day)
            };
            self.last = self.last.max(day);
            self.days += 1;
        }
        self.usage.add(usage)?;
        self.agents.entry(agent).or_default().add(usage)
    }
}

#[derive(Default)]
struct Report<'a> {
    models: BTreeMap<&'a str, Model<'a>>,
    totals: Usage,
    unattributed: Usage,
}

impl<'a> Report<'a> {
    fn add(&mut self, row: &'a AllRow, prices: bool) -> Result<()> {
        let mut named = Usage::default();
        for m in &row.model_breakdowns {
            if !m.model_name.trim().is_empty() {
                named.add(Usage::model(m)?)?;
            }
        }
        let total = Usage {
            tokens: row.total_tokens,
            input: row.input_tokens,
            output: row.output_tokens,
            reads: row.cache_read_tokens,
            writes: row.cache_creation_tokens,
            cost: row.total_cost,
            partial: row.unpriced_unattributed
                || row.model_breakdowns.iter().any(|m| m.missing_pricing),
        };
        self.totals.add(total)?;
        // Some logs give a provider total smaller than the named components.
        // Preserve that total without guessing which model to subtract from.
        if named.tokens > total.tokens
            || named.input > total.input
            || named.output > total.output
            || named.reads > total.reads
            || named.writes > total.writes
            || (prices && named.cost > total.cost + 1e-12 * total.cost.max(1.0))
        {
            return self.unattributed.add(total);
        }
        let cost = (total.cost - named.cost).max(0.0);
        self.unattributed.add(Usage {
            tokens: total.tokens - named.tokens,
            input: total.input - named.input,
            output: total.output - named.output,
            reads: total.reads - named.reads,
            writes: total.writes - named.writes,
            cost: if cost > 1e-12 * total.cost.max(1.0) {
                cost
            } else {
                0.0
            },
            partial: row.unpriced_unattributed
                || row
                    .model_breakdowns
                    .iter()
                    .any(|m| m.model_name.trim().is_empty() && m.missing_pricing),
        })?;
        for m in &row.model_breakdowns {
            let name = m.model_name.trim();
            let usage = Usage::model(m)?;
            if name.is_empty()
                || (usage.tokens == 0 && !(prices && (usage.cost > 0.0 || usage.partial)))
            {
                continue;
            }
            self.models
                .entry(name)
                .or_default()
                .add(&row.period, row.agent, usage)?;
        }
        Ok(())
    }
}

struct Ranked<'a> {
    rank: usize,
    name: &'a str,
    model: Model<'a>,
}

impl Ranked<'_> {
    fn json(&self, prices: bool) -> Value {
        let m = &self.model;
        let mut record = m.usage.json(prices);
        record["modelName"] = json!(self.name);
        record["rank"] = json!(self.rank);
        record["firstSeen"] = json!(m.first);
        record["lastSeen"] = json!(m.last);
        record["activeDays"] = json!(m.days);
        record["agents"] = Value::Array(
            m.agents
                .iter()
                .map(|(agent, usage)| {
                    let mut a = usage.json(prices);
                    a["agent"] = json!(agent);
                    a
                })
                .collect(),
        );
        record
    }
}

/// Local rankings cover the full period even when only a few IDs match.
pub fn run(args: &ModelsArgs) -> Result<()> {
    let shared = &args.shared;
    let prices = !shared.no_cost;
    // Keep the order of floating point additions independent of display order.
    let days = loader::load_dashboard_rows(&super::SharedArgs {
        order: SortOrder::Asc,
        ..shared.clone()
    })?;
    let mut report = Report::default();
    for row in days
        .iter()
        .flat_map(|day| day.agent_breakdowns.iter().flatten())
    {
        report.add(row, prices)?;
    }
    // Recorded-charge warnings are issued separately by the source reader.
    super::report::check_pricing(
        days.iter()
            .flat_map(|day| day.agent_breakdowns.iter().flatten())
            .filter(|row| !super::uses_recorded_charges(row.agent)),
        shared,
    )?;
    let count = report.models.len();
    let mut models: Vec<_> = report.models.into_iter().collect();
    // Stable sort preserves model ID order for ties, including --no-cost.
    models.sort_by(|(_, a), (_, b)| match args.sort {
        ModelSort::Tokens => b.usage.tokens.cmp(&a.usage.tokens),
        ModelSort::Output => b.usage.output.cmp(&a.usage.output),
        // Break sub-picodollar rounding ties by ID without rounding the reported cost.
        ModelSort::Cost => (b.usage.cost * 1e12)
            .round()
            .total_cmp(&(a.usage.cost * 1e12).round()),
    });
    let query = args.filter.as_ref().map(|s| s.to_lowercase());
    let mut rows: Vec<_> = models
        .into_iter()
        .enumerate()
        .filter(|(_, (name, _))| {
            query
                .as_ref()
                .is_none_or(|q| name.to_lowercase().contains(q))
        })
        .map(|(i, (name, model))| Ranked {
            rank: i + 1,
            name,
            model,
        })
        .collect();
    let mut matched = Usage::default();
    for row in &rows {
        matched.add(row.model.usage)?;
    }
    if shared.order == SortOrder::Asc {
        rows.reverse();
    }
    let sort = match args.sort {
        ModelSort::Tokens => "tokens",
        ModelSort::Output => "output",
        ModelSort::Cost => "cost",
    };
    if wants_json(shared) {
        return print_json_or_jq(
            json!({
                "sort":sort, "modelCount":count, "totals":report.totals.json(prices),
                "matchedTotals":matched.json(prices),
                "unattributed":report.unattributed.json(prices),
                "models":rows.iter().map(|r| r.json(prices)).collect::<Vec<_>>(),
            }),
            shared.jq.as_deref(),
            shared.no_cost,
        );
    }
    print_table(args, &rows, count, sort, report.unattributed)
}

fn dollars(usage: Usage) -> String {
    let mut text = match usage.cost {
        0.0 if usage.partial => return "unknown".to_owned(),
        n if n > 0.0 && n < 0.000001 => format!("${n:.3e}"),
        n if n > 0.0 && n < 0.1 => format!("${n:.6}").trim_end_matches('0').to_owned(),
        n => format!("${n:.2}"),
    };
    if usage.partial {
        text.push('*');
    }
    text
}

fn print_table(
    args: &ModelsArgs,
    rows: &[Ranked<'_>],
    count: usize,
    sort: &str,
    other: Usage,
) -> Result<()> {
    let shared = &args.shared;
    let prices = !shared.no_cost;
    let width = terminal_width();
    println!("{} of {count} local models · ranked by {sort}", rows.len());
    if rows.is_empty() {
        if count == 0 {
            println!("No named usage. Check dates or run turbotokens doctor.");
        } else {
            println!("No matching ID. Omit --match to list all models.");
        }
    } else if let Some(table) = fitting_table(args, rows, width) {
        table.print()?;
    } else {
        // A lookup must show the complete ID, even when several names share
        // a long provider prefix. Terminals can soft-wrap these lines.
        for row in rows {
            let m = &row.model;
            let name = turbotokens_core::color(
                shared,
                escape_terminal_text(row.name),
                turbotokens_core::Color::Blue,
            );
            println!("\n#{}  {name}", row.rank);
            let amount = if prices {
                format!(" · {}", dollars(m.usage))
            } else {
                String::new()
            };
            println!(
                "  {} tokens · {} output{amount}",
                format_number(m.usage.tokens),
                format_number(m.usage.output)
            );
            if !shared.compact {
                let period = if m.first == m.last {
                    m.first.to_owned()
                } else {
                    format!("{} – {}", m.first, m.last)
                };
                println!("  {period}");
                for (agent, usage) in &m.agents {
                    let amount = if prices {
                        format!(" · {}", dollars(*usage))
                    } else {
                        String::new()
                    };
                    println!("  {agent} · {} tokens{amount}", format_number(usage.tokens));
                }
            }
        }
    }
    if prices && (other.partial || rows.iter().any(|row| row.model.usage.partial)) {
        println!("* Subtotal excludes missing prices.");
    }
    if other.tokens > 0 || (prices && (other.cost > 0.0 || other.partial)) {
        let amount = if prices {
            format!(" · {}", dollars(other))
        } else {
            String::new()
        };
        println!(
            "Unattributed · {} tokens{amount}",
            format_number(other.tokens)
        );
    }
    Ok(())
}

// Prefer a full table, then fewer columns. If neither fits, print complete
// values one model at a time rather than abbreviating IDs or large counts.
fn fitting_table(args: &ModelsArgs, rows: &[Ranked<'_>], width: usize) -> Option<SimpleTable> {
    let shared = &args.shared;
    if width < 65 || (args.filter.is_some() && !shared.compact) {
        return None;
    }
    let prices = !shared.no_cost;
    for compact in [false, true] {
        if !compact && shared.compact {
            continue;
        }
        let output = !compact || args.sort == ModelSort::Output;
        let mut headers = vec!["Model", "Tokens"];
        let mut aligns = vec![Align::Left, Align::Right];
        if output {
            headers.push("Output");
            aligns.push(Align::Right);
        }
        if !compact {
            headers.extend(["Cache", "Last seen", "Agents"]);
            aligns.extend([Align::Right, Align::Left, Align::Left]);
        }
        if prices {
            headers.push("Est. cost");
            aligns.push(Align::Right);
        }
        let mut table =
            SimpleTable::new(headers, aligns, terminal_style(shared)).with_terminal_width(width);
        for row in rows {
            let m = &row.model;
            let mut cells = vec![
                format!("#{}  {}", row.rank, escape_terminal_text(row.name)),
                format_number(m.usage.tokens),
            ];
            if output {
                cells.push(format_number(m.usage.output));
            }
            if !compact {
                cells.push(
                    m.usage
                        .cache_share()
                        .map_or_else(|| "—".to_owned(), |share| format!("{:.1}%", 100.0 * share)),
                );
                cells.push(m.last.to_owned());
                cells.push(m.agents.keys().copied().collect::<Vec<_>>().join(", "));
            }
            if prices {
                cells.push(dollars(m.usage));
            }
            table.push(cells);
        }
        if table.fits_without_compaction() {
            return Some(table);
        }
    }
    None
}
