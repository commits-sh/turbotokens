use jiff::tz::TimeZone;
use serde::Deserialize;
use turbotokens_adapter_common::recorded::RecordedTurn;
use turbotokens_core::{LoadedEntry, TokenUsageRaw, format_date_tz, parse_ts_timestamp};

/// These are Codie receipts, not prompts, completions, or account exports.
/// Never ingest a second tool's provider-wide totals alongside its own records.
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Receipt {
    schema: String,
    source: String,
    pub generation: String,
    timestamp: String,
    model: String,
    input_tokens: u64,
    cache_read_tokens: u64,
    cache_creation_tokens: u64,
    output_tokens: u64,
    total_tokens: u64,
    cost_usd: Option<f64>,
    #[serde(flatten)]
    pub details: Details,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Details {
    pub role: Option<String>,
    pub reasoning_tokens: u64,
    pub first_token_ms: Option<u64>,
    pub latency_ms: u64,
    pub finish: String,
    pub byok: Option<bool>,
    pub requested_model: String,
}

fn valid_model(s: &str) -> bool {
    let s = s
        .strip_suffix(":free")
        .or_else(|| s.strip_suffix(":tee"))
        .unwrap_or(s);
    let part = |p: &str| {
        !matches!(p, "" | "." | "..")
            && p.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    };
    s.len() <= 256
        && s.split_once('/')
            .is_some_and(|(vendor, name)| part(vendor) && part(name))
}

impl Receipt {
    pub fn parse(line: &[u8]) -> Option<Self> {
        let r = serde_json::from_slice::<Self>(line).ok()?;
        let sum = r
            .input_tokens
            .checked_add(r.cache_read_tokens)?
            .checked_add(r.cache_creation_tokens)?
            .checked_add(r.output_tokens)?;
        if r.schema != "commits.openrouter.v1"
            || r.source != "codie"
            || r.generation.len() != 64
            || !r
                .generation
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            || !matches!(
                r.details.role.as_deref(),
                None | Some("lead" | "builder" | "reviewer")
            )
            || !valid_model(&r.model)
            || !valid_model(&r.details.requested_model)
            || sum != r.total_tokens
            || r.details.reasoning_tokens > r.output_tokens
            || r.cost_usd.is_some_and(|v| !v.is_finite() || v < 0.0)
            || r.details
                .first_token_ms
                .is_some_and(|t| t > r.details.latency_ms)
            || !matches!(
                r.details.finish.as_str(),
                "stop" | "error" | "length" | "content_filter" | "unknown"
            )
        {
            return None;
        }
        parse_ts_timestamp(&r.timestamp)?;
        Some(r)
    }

    pub fn into_entry(self, tz: Option<&TimeZone>) -> (LoadedEntry, Details) {
        let timestamp = parse_ts_timestamp(&self.timestamp).expect("validated receipt timestamp");
        let turn = RecordedTurn {
            source: "openrouter",
            timestamp,
            date: format_date_tz(timestamp, tz),
            model: self.model,
            session: self.generation.clone(),
            id: self.generation,
            cost: self.cost_usd,
            usage: TokenUsageRaw {
                input_tokens: self.input_tokens,
                output_tokens: self.output_tokens,
                cache_creation_input_tokens: self.cache_creation_tokens,
                cache_read_input_tokens: self.cache_read_tokens,
                ..Default::default()
            },
        };
        (turn.into_entry(), self.details)
    }
}
