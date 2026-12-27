//! The unified report only reads this local snapshot. Only the explicit cloud
//! command in the binary knows about credentials, providers and the network.
use std::{
    collections::BTreeMap,
    env, fs, io,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use turbotokens_core::{
    ModelBreakdown, PricingMap, Result, TokenUsageRaw,
    cli::{AgentReportKind, CostMode, SharedArgs},
    cli_error,
    cost::cost_for_request_totals,
    date_within_range, home, model_aliases, parse_ts_timestamp,
    pricing::{DEFAULT_LONG_CONTEXT_THRESHOLD_TOKENS, long_context_split_threshold},
    total_usage_tokens,
};

use super::types::{AllAccumulator, AllRow};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Source {
    Claude,
    ChatGPT,
}

impl Source {
    /// Bump when a counting change requires rereading unchanged sessions.
    pub fn rule(self) -> u8 {
        match self {
            Self::Claude => 1,
            Self::ChatGPT => 2,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Claude => "Claude Code (cloud)",
            Self::ChatGPT => "ChatGPT ≈",
        }
    }
}

#[derive(Default, Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default)]
pub struct Counts {
    #[serde(alias = "inputTokens", alias = "input_tokens")]
    pub input: u64,
    #[serde(alias = "outputTokens", alias = "output_tokens")]
    pub output: u64,
    #[serde(alias = "cacheReadInputTokens", alias = "cache_read_input_tokens")]
    pub cache_read: u64,
    #[serde(
        alias = "cacheCreationInputTokens",
        alias = "cache_creation_input_tokens"
    )]
    pub cache_write: u64,
}

impl std::ops::AddAssign for Counts {
    fn add_assign(&mut self, other: Self) {
        self.input += other.input;
        self.output += other.output;
        self.cache_read += other.cache_read;
        self.cache_write += other.cache_write;
    }
}

impl Counts {
    pub fn total(self) -> u64 {
        self.input + self.output + self.cache_read + self.cache_write
    }

    fn usage(self) -> TokenUsageRaw {
        TokenUsageRaw {
            input_tokens: self.input,
            output_tokens: self.output,
            cache_creation_input_tokens: self.cache_write,
            cache_read_input_tokens: self.cache_read,
            ..Default::default()
        }
    }

    fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// Keep only the day totals and their two possible high-rate subsets.
/// Prices (and overrides) are looked up when the report runs.
#[derive(Default, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestTotals {
    pub counts: Counts,
    #[serde(default, skip_serializing_if = "Counts::is_empty")]
    pub long_requests: Counts,
    #[serde(default, skip_serializing_if = "Counts::is_empty")]
    pub marginal: Counts,
}

impl RequestTotals {
    pub fn record(&mut self, model: &str, counts: Counts, context: u64, prior_output: u64) {
        self.counts += counts;
        if context > long_context_split_threshold(model) {
            self.long_requests += counts;
        }
        let excess = |n: u64| n.saturating_sub(DEFAULT_LONG_CONTEXT_THRESHOLD_TOKENS);
        self.marginal += Counts {
            input: excess(counts.input),
            output: excess(prior_output + counts.output) - excess(prior_output),
            cache_read: excess(counts.cache_read),
            cache_write: excess(counts.cache_write),
        };
    }
}

#[derive(Serialize, Deserialize)]
pub struct Day {
    pub day: String,
    pub model: String,
    #[serde(flatten)]
    pub usage: RequestTotals,
}

#[derive(Serialize, Deserialize)]
pub struct Session {
    pub source: Source,
    #[serde(default)]
    pub rule: u8,
    // Fingerprint of the provider's change marker, never the timestamp itself.
    pub revision: Option<u64>,
    // Highest numbered event actually read. Missing in older snapshots and
    // in legacy histories with no numbered events.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_sequence: Option<u64>,
    // A system event can outlive the last result in a partial history.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage_sequence: Option<u64>,
    // Salted fingerprints of counted assistant messages. Local checkpoints only.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub message_keys: BTreeMap<String, Vec<u64>>,
    // Four numeric counters per local fingerprint in message_keys order.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub message_counts: BTreeMap<String, Vec<Counts>>,
    // Earliest numbered fragment in the same fingerprint order.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub message_positions: BTreeMap<String, Vec<u64>>,
    // Additional numbered fragments, indexed by the first position.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub fragment_positions: BTreeMap<u64, Vec<u64>>,
    // Known slots by model and salted fingerprint when the whole history
    // can't be ordered by sequence. Never used to assign process boundaries.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub mixed_positions: BTreeMap<String, BTreeMap<u64, Vec<u64>>>,
    // Local sequence numbers of positive results grouped by normalized model.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub result_sequences: BTreeMap<String, Vec<u64>>,
    // Listings sometimes lag the event stream. Compare like with like.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub listed_sequence: Option<u64>,
    pub rows: Vec<Day>,
}

#[derive(Serialize, Deserialize)]
pub struct Ledger {
    pub salt: [u8; 16],
    pub sessions: BTreeMap<String, Session>,
}

pub fn state_path() -> Option<PathBuf> {
    env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| home::home_dir().map(|p| p.join(".local/state")))
        .map(|p| p.join("turbotokens/cloud.json"))
}

pub fn read(path: &Path) -> Result<Option<Ledger>> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map(Some).map_err(|_| {
            cli_error("Invalid saved cloud usage. Run turbotokens cloud --forget to remove it.")
        }),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

pub(super) fn append(
    rows: &mut Vec<AllRow>,
    detected: &mut Vec<&'static str>,
    kind: AgentReportKind,
    shared: &SharedArgs,
    pricing: &PricingMap,
) -> Result<()> {
    let Some(path) = state_path() else {
        return Ok(());
    };
    let Some(ledger) = read(&path)? else {
        return Ok(());
    };
    let mut groups = BTreeMap::<(Source, String), AllAccumulator>::new();
    for (key, session) in ledger.sessions {
        let agent = session.source.label();
        if !session.rows.is_empty() && !detected.contains(&agent) {
            detected.push(agent);
        }
        for row in session.rows {
            if !date_within_range(&row.day, shared.since.as_deref(), shared.until.as_deref()) {
                continue;
            }
            // Only UTC days survive the scan. Never shift a day as though it
            // were a message at midnight in the report's local time zone.
            let period = if kind == AgentReportKind::Session {
                key.clone()
            } else {
                row.day.clone()
            };
            let usage = row.usage.counts.usage();
            let (cost, missing) = if shared.mode == CostMode::Display {
                (0.0, false)
            } else {
                let rates = match parse_ts_timestamp(&format!("{}T00:00:00Z", row.day)) {
                    Some(time) => pricing.find_at(&row.model, time),
                    None => pricing.find(&row.model),
                };
                match rates {
                    Some(rates) => (
                        cost_for_request_totals(
                            usage,
                            row.usage.long_requests.usage(),
                            row.usage.marginal.usage(),
                            rates,
                        ),
                        false,
                    ),
                    None => (0.0, total_usage_tokens(usage) > 0),
                }
            };
            let model = model_aliases::resolve_model_name(&row.model).into_owned();
            groups
                .entry((session.source, period))
                .or_default()
                .add(AllRow {
                    period: row.day,
                    agent,
                    models_used: vec![model.clone()],
                    input_tokens: usage.input_tokens,
                    output_tokens: usage.output_tokens,
                    cache_creation_tokens: usage.cache_creation_input_tokens,
                    cache_read_tokens: usage.cache_read_input_tokens,
                    total_tokens: total_usage_tokens(usage),
                    total_cost: cost,
                    metadata: None,
                    metadata_agents: None,
                    agent_breakdowns: None,
                    unpriced_unattributed: false,
                    project_path: None,
                    model_breakdowns: vec![ModelBreakdown {
                        model_name: model,
                        input_tokens: usage.input_tokens,
                        output_tokens: usage.output_tokens,
                        cache_creation_tokens: usage.cache_creation_input_tokens,
                        cache_read_tokens: usage.cache_read_input_tokens,
                        cost,
                        missing_pricing: missing,
                        ..Default::default()
                    }],
                });
        }
    }
    for ((_, period), group) in groups {
        rows.extend(group.into_row(period).agent_breakdowns.unwrap_or_default());
    }
    Ok(())
}
