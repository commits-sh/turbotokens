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
    cli::{AgentReportKind, SharedArgs},
    cli_error, cost_and_missing_model_for_usage_at, date_within_range, home, model_aliases,
    parse_ts_timestamp, total_usage_tokens,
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

#[derive(Default, Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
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
}

#[derive(Serialize, Deserialize)]
pub struct Day {
    pub day: String,
    pub model: String,
    pub counts: Counts,
}

#[derive(Serialize, Deserialize)]
pub struct Session {
    pub source: Source,
    #[serde(default)]
    pub rule: u8,
    // Fingerprint of the provider's change marker, never the timestamp itself.
    pub revision: Option<u64>,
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
            let usage = TokenUsageRaw {
                input_tokens: row.counts.input,
                output_tokens: row.counts.output,
                cache_creation_input_tokens: row.counts.cache_write,
                cache_read_input_tokens: row.counts.cache_read,
                ..Default::default()
            };
            let (cost, missing) = cost_and_missing_model_for_usage_at(
                Some(&row.model),
                usage,
                None,
                shared.mode,
                Some(pricing),
                parse_ts_timestamp(&format!("{}T00:00:00Z", row.day)),
            );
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
                        missing_pricing: missing.is_some(),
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
