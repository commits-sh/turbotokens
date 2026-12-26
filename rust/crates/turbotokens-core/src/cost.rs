use crate::{
    TimestampMs,
    cli::CostMode,
    pricing::{Pricing, PricingMap},
    types::{Speed, UsageEntry},
};

const CACHE_CREATE_1H_INPUT_MULTIPLIER: f64 = 2.0;

pub fn calculate_cost(data: &UsageEntry, mode: CostMode, pricing: Option<&PricingMap>) -> f64 {
    calculate_cost_at(data, mode, pricing, None)
}

pub fn calculate_cost_at(
    data: &UsageEntry,
    mode: CostMode,
    pricing: Option<&PricingMap>,
    timestamp: Option<TimestampMs>,
) -> f64 {
    calculate_cost_for_usage_at(
        data.message.model.as_deref(),
        data.message.usage,
        data.cost_usd,
        mode,
        pricing,
        timestamp,
    )
}

pub fn calculate_cost_for_usage(
    model: Option<&str>,
    usage: crate::TokenUsageRaw,
    cost_usd: Option<f64>,
    mode: CostMode,
    pricing: Option<&PricingMap>,
) -> f64 {
    calculate_cost_for_usage_at(model, usage, cost_usd, mode, pricing, None)
}

pub fn calculate_cost_for_usage_at(
    model: Option<&str>,
    usage: crate::TokenUsageRaw,
    cost_usd: Option<f64>,
    mode: CostMode,
    pricing: Option<&PricingMap>,
    timestamp: Option<TimestampMs>,
) -> f64 {
    match mode {
        CostMode::Display => cost_usd.unwrap_or(0.0),
        CostMode::Auto => {
            cost_usd.unwrap_or_else(|| calculate_cost_from_tokens(model, usage, pricing, timestamp))
        }
        CostMode::Calculate => calculate_cost_from_tokens(model, usage, pricing, timestamp),
    }
}

/// Computes the display cost and the missing-pricing marker for one usage
/// record with at most one pricing lookup. Callers processing thousands of
/// records per report use this instead of calling `calculate_cost_for_usage`
/// and `missing_pricing_model_for_usage` separately, which each resolve the
/// model's pricing on their own.
pub fn cost_and_missing_model_for_usage(
    model: Option<&str>,
    usage: crate::TokenUsageRaw,
    cost_usd: Option<f64>,
    mode: CostMode,
    pricing: Option<&PricingMap>,
) -> (f64, Option<String>) {
    cost_and_missing_model_for_usage_at(model, usage, cost_usd, mode, pricing, None)
}

pub fn cost_and_missing_model_for_usage_at(
    model: Option<&str>,
    usage: crate::TokenUsageRaw,
    cost_usd: Option<f64>,
    mode: CostMode,
    pricing: Option<&PricingMap>,
    timestamp: Option<TimestampMs>,
) -> (f64, Option<String>) {
    if mode == CostMode::Display || (mode == CostMode::Auto && cost_usd.is_some()) {
        return (cost_usd.unwrap_or(0.0), None);
    }
    let found = model.and_then(|model| {
        pricing.and_then(|pricing| match timestamp {
            Some(timestamp) => pricing.find_at(model, timestamp),
            None => pricing.find(model),
        })
    });
    let cost = match found {
        Some(pricing) => {
            let multiplier = if matches!(usage.speed, Some(Speed::Fast)) {
                pricing.fast_multiplier
            } else {
                1.0
            };
            calculate_cost_from_pricing(usage, pricing) * multiplier
        }
        None => 0.0,
    };
    let missing = if found.is_none() {
        missing_pricing_model_for_token_total(model, crate::total_usage_tokens(usage), pricing)
    } else {
        None
    };
    (cost, missing)
}

pub fn missing_pricing_model_for_usage(
    model: Option<&str>,
    usage: crate::TokenUsageRaw,
    cost_usd: Option<f64>,
    mode: CostMode,
    pricing: Option<&PricingMap>,
) -> Option<String> {
    if mode == CostMode::Display || (mode == CostMode::Auto && cost_usd.is_some()) {
        return None;
    }
    missing_pricing_model_for_token_total(model, crate::total_usage_tokens(usage), pricing)
}

pub fn missing_pricing_model_for_token_total(
    model: Option<&str>,
    total_tokens: u64,
    pricing: Option<&PricingMap>,
) -> Option<String> {
    if total_tokens == 0 {
        return None;
    }
    let model = model?;
    let pricing = pricing?;
    pricing
        .find(model)
        .is_none()
        .then(|| crate::model_aliases::resolve_model_name(model).into_owned())
}

pub fn missing_pricing_model_for_candidates(
    model: &str,
    candidates: impl IntoIterator<Item = String>,
    total_tokens: u64,
    pricing: Option<&PricingMap>,
) -> Option<String> {
    if total_tokens == 0 {
        return None;
    }
    let pricing = pricing?;
    candidates
        .into_iter()
        .all(|candidate| pricing.find(&candidate).is_none())
        .then(|| crate::model_aliases::resolve_model_name(model).into_owned())
}

fn calculate_cost_from_tokens(
    model: Option<&str>,
    usage: crate::TokenUsageRaw,
    pricing: Option<&PricingMap>,
    timestamp: Option<TimestampMs>,
) -> f64 {
    let Some(model) = model else {
        return 0.0;
    };
    let Some(pricing) = pricing.and_then(|pricing| match timestamp {
        Some(timestamp) => pricing.find_at(model, timestamp),
        None => pricing.find(model),
    }) else {
        return 0.0;
    };
    let multiplier = if matches!(usage.speed, Some(Speed::Fast)) {
        pricing.fast_multiplier
    } else {
        1.0
    };
    calculate_cost_from_pricing(usage, pricing) * multiplier
}

pub fn calculate_cost_from_pricing(usage: crate::TokenUsageRaw, pricing: Pricing) -> f64 {
    let (cache_create_5m_tokens, cache_create_1h_tokens) =
        if let Some(breakdown) = usage.cache_creation {
            (
                breakdown.ephemeral_5m_input_tokens,
                breakdown.ephemeral_1h_input_tokens,
            )
        } else {
            (usage.cache_creation_input_tokens, 0)
        };
    let cache_create_1h_cost = pricing.input * CACHE_CREATE_1H_INPUT_MULTIPLIER;
    let cache_create_1h_cost_above_200k = pricing
        .input_above_200k
        .map(|c| c * CACHE_CREATE_1H_INPUT_MULTIPLIER);

    // OpenAI two-stage pricing: a per-model `long_context_threshold` means the
    // request's input size selects the tier and every bucket is billed entirely
    // at that tier's rate. The whole request switches once input exceeds the
    // threshold, so this is not a marginal breakpoint. This mirrors the Codex
    // per-request tiering in `calculate_codex_model_cost`.
    if let Some(threshold) = pricing.long_context_threshold {
        let long_context = usage.input_tokens > threshold;
        let rate = |base: f64, above: Option<f64>| {
            if long_context {
                above.unwrap_or(base)
            } else {
                base
            }
        };
        return usage.input_tokens as f64 * rate(pricing.input, pricing.input_above_200k)
            + usage.output_tokens as f64 * rate(pricing.output, pricing.output_above_200k)
            + cache_create_5m_tokens as f64
                * rate(pricing.cache_create, pricing.cache_create_above_200k)
            + cache_create_1h_tokens as f64
                * rate(cache_create_1h_cost, cache_create_1h_cost_above_200k)
            + usage.cache_read_input_tokens as f64
                * rate(pricing.cache_read, pricing.cache_read_above_200k);
    }

    // LiteLLM `*_above_200k_tokens` data keeps its marginal above-threshold
    // semantics at the default 200K boundary.
    let threshold = crate::pricing::DEFAULT_LONG_CONTEXT_THRESHOLD_TOKENS;
    tiered_cost(
        usage.input_tokens,
        pricing.input,
        pricing.input_above_200k,
        threshold,
    ) + tiered_cost(
        usage.output_tokens,
        pricing.output,
        pricing.output_above_200k,
        threshold,
    ) + tiered_cost(
        cache_create_5m_tokens,
        pricing.cache_create,
        pricing.cache_create_above_200k,
        threshold,
    ) + tiered_cost(
        cache_create_1h_tokens,
        cache_create_1h_cost,
        cache_create_1h_cost_above_200k,
        threshold,
    ) + tiered_cost(
        usage.cache_read_input_tokens,
        pricing.cache_read,
        pricing.cache_read_above_200k,
        threshold,
    )
}

/// Price standard-speed totals whose request boundaries have already been
/// accounted for. Whole-request and marginal rates select different subsets.
/// Cloud counters carry only 5-minute cache writes.
pub fn cost_for_request_totals(
    total: crate::TokenUsageRaw,
    long_requests: crate::TokenUsageRaw,
    marginal: crate::TokenUsageRaw,
    pricing: Pricing,
) -> f64 {
    let high = if pricing.long_context_threshold.is_some() {
        long_requests
    } else {
        marginal
    };
    let cost = |all: u64, high: u64, base: f64, above: Option<f64>| {
        let high = high.min(all);
        (all - high) as f64 * base + high as f64 * above.unwrap_or(base)
    };
    cost(
        total.input_tokens,
        high.input_tokens,
        pricing.input,
        pricing.input_above_200k,
    ) + cost(
        total.output_tokens,
        high.output_tokens,
        pricing.output,
        pricing.output_above_200k,
    ) + cost(
        total.cache_creation_input_tokens,
        high.cache_creation_input_tokens,
        pricing.cache_create,
        pricing.cache_create_above_200k,
    ) + cost(
        total.cache_read_input_tokens,
        high.cache_read_input_tokens,
        pricing.cache_read,
        pricing.cache_read_above_200k,
    )
}

pub fn tiered_cost(tokens: u64, base: f64, above: Option<f64>, threshold: u64) -> f64 {
    if tokens == 0 {
        return 0.0;
    }
    if let Some(above) = above
        && tokens > threshold
    {
        return (threshold as f64 * base) + ((tokens - threshold) as f64 * above);
    }
    tokens as f64 * base
}

#[cfg(test)]
mod tests {
    use crate::{
        cli::CostMode,
        pricing::PricingMap,
        types::{CacheCreationRaw, TokenUsageRaw},
    };

    use super::calculate_cost_for_usage;

    fn pricing() -> PricingMap {
        let mut pricing = PricingMap::default();
        pricing.load_json(
            r#"{
                "test-model": {
                    "input_cost_per_token": 1.0,
                    "output_cost_per_token": 10.0,
                    "cache_creation_input_token_cost": 1.25,
                    "cache_read_input_token_cost": 0.1,
                    "input_cost_per_token_above_200k_tokens": 2.0,
                    "cache_creation_input_token_cost_above_200k_tokens": 1.5
                }
            }"#,
        );
        pricing
    }

    #[test]
    fn prices_cache_creation_breakdown_by_duration() {
        let usage = TokenUsageRaw {
            cache_creation_input_tokens: 999,
            cache_read_input_tokens: 30,
            cache_creation: Some(CacheCreationRaw {
                ephemeral_5m_input_tokens: 10,
                ephemeral_1h_input_tokens: 20,
            }),
            ..TokenUsageRaw::default()
        };

        let cost = calculate_cost_for_usage(
            Some("test-model"),
            usage,
            None,
            CostMode::Calculate,
            Some(&pricing()),
        );

        assert!((cost - 55.5).abs() < f64::EPSILON);
    }

    #[test]
    fn falls_back_to_flat_cache_creation_rate_without_breakdown() {
        let usage = TokenUsageRaw {
            cache_creation_input_tokens: 10,
            ..TokenUsageRaw::default()
        };

        let cost = calculate_cost_for_usage(
            Some("test-model"),
            usage,
            None,
            CostMode::Calculate,
            Some(&pricing()),
        );

        assert!((cost - 12.5).abs() < f64::EPSILON);
    }

    #[test]
    fn prices_two_stage_model_as_whole_request_at_long_context_rates() {
        let pricing = PricingMap::load_embedded();

        // gpt-5.6-sol has a 272K threshold with long-context rates of
        // $10/$45 per 1M input/output tokens and a $1 per 1M cache-read rate.
        let long = TokenUsageRaw {
            input_tokens: 300_000,
            output_tokens: 1_000,
            cache_read_input_tokens: 100,
            ..TokenUsageRaw::default()
        };
        let cost = calculate_cost_for_usage(
            Some("gpt-5.6-sol"),
            long,
            None,
            CostMode::Calculate,
            Some(&pricing),
        );
        // The whole request switches to long rates once input exceeds 272K,
        // including the output and cache-read buckets that are individually
        // far below the threshold: 3.0 + 0.045 + 0.0001.
        assert!((cost - 3.0451).abs() < 1e-9, "long-context cost was {cost}");

        // Below the threshold every bucket stays on the short-context rates:
        // 0.4 + 0.02 + 0.00004.
        let short = TokenUsageRaw {
            input_tokens: 100_000,
            output_tokens: 1_000,
            cache_read_input_tokens: 100,
            ..TokenUsageRaw::default()
        };
        let cost = calculate_cost_for_usage(
            Some("gpt-5.6-sol"),
            short,
            None,
            CostMode::Calculate,
            Some(&pricing),
        );
        assert!(
            (cost - 0.42004).abs() < 1e-9,
            "short-context cost was {cost}"
        );
    }

    #[test]
    fn daily_tiers_price_only_the_portion_of_each_call_above_the_breakpoint() {
        let model = pricing().find("test-model").unwrap();
        // A 300k and a 100k request. Each writes 150k cache tokens.
        let request = |input| TokenUsageRaw {
            input_tokens: input,
            cache_creation_input_tokens: 150_000,
            ..Default::default()
        };
        let total = TokenUsageRaw {
            input_tokens: 400_000,
            cache_creation_input_tokens: 300_000,
            ..Default::default()
        };
        let marginal = TokenUsageRaw {
            input_tokens: 100_000,
            ..Default::default()
        };
        let cost = super::cost_for_request_totals(total, request(300_000), marginal, model);
        assert_eq!(
            cost,
            super::calculate_cost_from_pricing(request(300_000), model)
                + super::calculate_cost_from_pricing(request(100_000), model)
        );
    }

    #[test]
    fn parses_cache_creation_breakdown_from_usage_json() {
        let usage = serde_json::from_str::<TokenUsageRaw>(
            r#"{
                "input_tokens": 1,
                "output_tokens": 2,
                "cache_creation_input_tokens": 300,
                "cache_creation": {
                    "ephemeral_5m_input_tokens": 100,
                    "ephemeral_1h_input_tokens": 200
                }
            }"#,
        )
        .unwrap();

        assert_eq!(usage.cache_creation_token_count(), 300);
    }

    #[test]
    fn calculate_cost_for_usage_at_applies_date_effective_gemini_3_8_flash_pricing() {
        let pricing = PricingMap::load_embedded();
        let before = crate::parse_ts_timestamp("2026-12-31T23:59:59.999Z").unwrap();
        let after = crate::parse_ts_timestamp("2027-01-01T00:00:00.000Z").unwrap();
        let usage = TokenUsageRaw {
            input_tokens: 1_000_000,
            output_tokens: 1_000_000,
            cache_creation_input_tokens: 1_000_000,
            cache_read_input_tokens: 1_000_000,
            ..TokenUsageRaw::default()
        };

        let dec_cost = super::calculate_cost_for_usage_at(
            Some("gemini-3.8-flash"),
            usage,
            None,
            CostMode::Calculate,
            Some(&pricing),
            Some(before),
        );
        let jan_cost = super::calculate_cost_for_usage_at(
            Some("gemini-3.8-flash"),
            usage,
            None,
            CostMode::Calculate,
            Some(&pricing),
            Some(after),
        );

        assert!((dec_cost - 5.325).abs() < 1e-12, "dec cost was {dec_cost}");
        assert!((jan_cost - 10.65).abs() < 1e-12, "jan cost was {jan_cost}");
    }
}
