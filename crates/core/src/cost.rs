use std::collections::HashMap;
use std::sync::{LazyLock, OnceLock};

use serde_json::Value;

use crate::Provider;
use crate::config::ModelPricing;

const FALLBACK_PRICING_JSON: &str = include_str!("../pricing.json");

static FALLBACK_PRICING: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(FALLBACK_PRICING_JSON).expect("invalid fallback pricing.json")
});

// NB: process-wide and set once at startup, so storage and the dashboard need no plumbing;
// pass it through `Storages` if one process ever needs two price tables
static CUSTOM_PRICING: OnceLock<Value> = OnceLock::new();

/// Use the `[pricing]` table of `conduit.toml` before the built-in one. Only the first call counts.
pub fn set_custom_pricing(pricing: &HashMap<String, ModelPricing>) {
    let table = serde_json::to_value(pricing).expect("prices serialize to JSON");
    let _ = CUSTOM_PRICING.set(table);
}

pub fn estimate_cost(provider: Provider, model: &str, usage: &Value) -> Option<f64> {
    estimate_cost_with(CUSTOM_PRICING.get(), provider, model, usage)
}

#[rustfmt::skip]
fn estimate_cost_with(custom: Option<&Value>, provider: Provider, model: &str, usage: &Value) -> Option<f64> {
    let rates = lookup_rates(custom, provider, model)?;

    let (input_tokens, input_details) = match usage.get("input_tokens") {
        // OpenAI Responses, Anthropic Messages
        Some(tokens) => (Some(tokens), usage.get("input_tokens_details")),
        // OpenAI Chat Completions
        None => (usage.get("prompt_tokens"), usage.get("prompt_tokens_details")),
    };
    let input_tokens = input_tokens.and_then(|v| v.as_u64());

    // NB: in general, internal "reasoning tokens" are already included in
    //     `output_tokens`, revise if it ain't so on a future API

    let output_tokens = usage
        // OpenAI Responses, Anthropic Messages
        .get("output_tokens")
        // OpenAI Chat Completions
        .or_else(|| usage.get("completion_tokens"))
        .and_then(|v| v.as_u64());

    if input_tokens.is_none() && output_tokens.is_none() {
        return None;
    }

    let input_tokens = input_tokens.unwrap_or(0);
    let output_tokens = output_tokens.unwrap_or(0);

    // OpenAI Responses, OpenAI Chat Completions; already counted in the input total
    let input_detail = |path: &str| input_details.and_then(|d| d.pointer(path)).and_then(|v| v.as_u64()).unwrap_or(0);
    let cached_tokens = input_detail("/cached_tokens");
    let included_write_tokens = input_detail("/cache_write_tokens");
    let uncached_input_tokens = input_tokens.saturating_sub(cached_tokens).saturating_sub(included_write_tokens);
    // only OpenAI Responses offers the 12-hour lifetime and splits the writes by it
    let write_12h_tokens = input_detail("/cache_write_tokens_details/ttl_12h_tokens").min(included_write_tokens);
    let write_30m_tokens = included_write_tokens - write_12h_tokens;

    let cache_read_tokens = usage
        // Anthropic Messages
        .get("cache_read_input_tokens")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);

    let cache_write_tokens = usage
        // Anthropic Messages
        .get("cache_creation_input_tokens")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);

    // without an explicit TTL the API writes to the 5-minute cache, and a stream's TTL split
    // covers only the writes before the first output token; server tools write 5-minute ones after it
    let split = usage.get("cache_creation").filter(|s| s.is_object());
    let split_tokens = |key: &str| split.and_then(|s| s.get(key)).and_then(|v| v.as_u64()).unwrap_or(0);
    let cache_write_1h_tokens = split_tokens("ephemeral_1h_input_tokens");
    let cache_write_5m_tokens = split_tokens("ephemeral_5m_input_tokens")
        .max(cache_write_tokens.saturating_sub(cache_write_1h_tokens));

    let prompt_tokens = input_tokens.saturating_add(cache_read_tokens).saturating_add(cache_write_tokens);
    let rates = match rates.long_prompt {
        Some((threshold, long_rates)) if prompt_tokens > threshold => *long_rates,
        _ => rates,
    };

    // OpenAI models without a `cached_input` rate give no discount, while Anthropic's reads always have one
    let cached_rate = rates.cached_input.unwrap_or(rates.input);
    let cache_read_rate = rates.cached_input.unwrap_or(rates.input * CACHED_INPUT_MULTIPLIER);

    let mut cost =
          rates.input          * uncached_input_tokens as f64 / 1_000_000.0
        + rates.output         * output_tokens         as f64 / 1_000_000.0
        + cached_rate          * cached_tokens         as f64 / 1_000_000.0
        + cache_read_rate      * cache_read_tokens     as f64 / 1_000_000.0
        + rates.cache_write_5m * cache_write_5m_tokens as f64 / 1_000_000.0
        + rates.cache_write_1h * cache_write_1h_tokens as f64 / 1_000_000.0
        + rates.cache_write_30m * write_30m_tokens     as f64 / 1_000_000.0
        + rates.cache_write_12h * write_12h_tokens     as f64 / 1_000_000.0
    ;

    if provider == Provider::OpenAI {
        // TODO: https://developers.openai.com/api/docs/pricing (under "Regional processing")
        // > [Data residency] endpoints are charged a 10% uplift for gpt-5.4, gpt-5.4-mini, gpt-5.4-nano, and gpt-5.4-pro.
        // how to detect?

        // TODO: https://developers.openai.com/api/docs/guides/priority-processing
        // by using `service_tier="priority"` on the calls
        // how to detect?

        // TODO: flex pricing is 50% off https://developers.openai.com/api/docs/guides/flex-processing
        // by using `service_tier="flex"` on the calls
        // how to detect?

        // TODO: https://developers.openai.com/api/docs/guides/predicted-outputs
        // > When providing a prediction, any tokens provided that are not part
        // > of the final completion are still charged at completion token
        // > rates. See the `rejected_prediction_tokens` property [...]
        // so `completion_tokens_details.accepted_prediction_tokens` are the tokens that are already included,
        // but `completion_tokens_details.rejected_prediction_tokens` are the tokens that still need to be estimated
        // at output token rates

        // TODO: https://developers.openai.com/api/docs/pricing#built-in-tools
    }

    if provider == Provider::Anthropic {
        // prompt caching rates are resolved in `parse_rates`, https://platform.claude.com/docs/en/about-claude/pricing#prompt-caching

        // TODO: https://platform.claude.com/docs/en/about-claude/pricing#long-context-pricing

        // TODO: https://platform.claude.com/docs/en/about-claude/pricing#tool-use-pricing
        //
        // volume discounts: set your own rates in the `[pricing]` table of `conduit.toml`
        // https://platform.claude.com/docs/en/about-claude/pricing#volume-discounts

        // https://platform.claude.com/docs/en/about-claude/pricing#data-residency-pricing
        // > US-only inference via the `inference_geo` parameter incurs a 1.1x multiplier on all token pricing categories
        // > This applies to the 1st party Claude API only. Third-party platforms have their own regional pricing.
        if let Some(inference_geo) = usage.get("inference_geo") && inference_geo.as_str() == Some("us") {
                cost *= 1.1;
        }

        // https://platform.claude.com/docs/en/about-claude/pricing#fast-mode-pricing
        // > Fast mode pricing stacks with other pricing modifiers [prompt caching, data residency]
        // every model with fast mode bills it at 2x its standard input and output price:
        // Fable 5.2 and Mythos 5.2 16 / 80, Opus 5.5 and Opus 5.6 8 / 40, Opus 5 and Opus 4.8 10 / 50
        if let Some(speed) = usage.get("speed") && speed.as_str() == Some("fast") {
                cost *= 2.0;
        }
    }

    // TODO: 3rd party providers https://platform.claude.com/docs/en/about-claude/pricing#third-party-platform-pricing

    Some(cost)
}

// reads deviate on Opus 5.5, Opus 5.6, Sonnet 5.5 and Sonnet 5.6 (0.05x) and Fable 5.1,
// Fable 5.2, Mythos 5.1 and Mythos 5.2 (0.025x), so their price entries need an explicit `cached_input`
const CACHED_INPUT_MULTIPLIER: f64 = 0.1;
const CACHE_WRITE_5M_MULTIPLIER: f64 = 1.25;
const CACHE_WRITE_1H_MULTIPLIER: f64 = 2.0;

// https://developers.openai.com/api/docs/guides/prompt-caching
const CACHE_WRITE_30M_MULTIPLIER: f64 = 1.25;
const CACHE_WRITE_12H_MULTIPLIER: f64 = 2.5;

struct PriceRates {
    input: f64,  // dollars per MTok (million tokens)
    output: f64, // dollars per Mtok
    cached_input: Option<f64>,
    cache_write_5m: f64,
    cache_write_1h: f64,
    cache_write_30m: f64,
    cache_write_12h: f64,
    long_prompt: Option<(u64, Box<PriceRates>)>,
}

fn lookup_rates(custom: Option<&Value>, provider: Provider, model: &str) -> Option<PriceRates> {
    // configured prices win, even over a longer built-in match
    if let Some(rates) = custom.and_then(|table| lookup_in_provider(table, model)) {
        return Some(rates);
    }

    let provider_key = provider.to_string().to_lowercase();
    if let Some(rates) = lookup_in_provider(&FALLBACK_PRICING[&provider_key], model) {
        return Some(rates);
    }

    // if exact provider match didn't contain the model, go through them all
    // to find the first match
    for (_, models) in FALLBACK_PRICING.as_object()? {
        if let Some(rates) = lookup_in_provider(models, model) {
            return Some(rates);
        }
    }

    None
}

fn lookup_in_provider(models: &Value, model: &str) -> Option<PriceRates> {
    let models = models.as_object()?;
    if let Some(rates_json) = models.get(model) {
        return parse_rates(rates_json);
    }

    let mut best_model_match: Option<&str> = None;
    for key in models.keys() {
        if model.starts_with(key.as_str()) {
            match best_model_match {
                Some(prev) if key.len() <= prev.len() => {}
                _ => best_model_match = Some(key),
            }
        }
    }

    parse_rates(models.get(best_model_match?)?)
}

fn parse_rates(v: &Value) -> Option<PriceRates> {
    let input = v.get("input")?.as_f64()?;
    let rate_or = |key: &str, multiplier: f64| {
        v.get(key)
            .and_then(|r| r.as_f64())
            .unwrap_or(input * multiplier)
    };
    Some(PriceRates {
        input,
        output: v.get("output")?.as_f64()?,
        cached_input: v.get("cached_input").and_then(|r| r.as_f64()),
        cache_write_5m: rate_or("cache_write_5m", CACHE_WRITE_5M_MULTIPLIER),
        cache_write_1h: rate_or("cache_write_1h", CACHE_WRITE_1H_MULTIPLIER),
        cache_write_30m: rate_or("cache_write_30m", CACHE_WRITE_30M_MULTIPLIER),
        cache_write_12h: rate_or("cache_write_12h", CACHE_WRITE_12H_MULTIPLIER),
        long_prompt: v
            .get("long_prompt")
            .and_then(|tier| Some((tier.get("tokens")?.as_u64()?, Box::new(parse_rates(tier)?)))),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn exact_model_match() {
        let usage = json!({"input_tokens": 1_000_000, "output_tokens": 2_000_000});
        let cost = estimate_cost(Provider::OpenAI, "gpt-4.1", &usage).unwrap();
        assert_eq!(cost, 2.0 + (8.0 * 2.0));
    }

    #[test]
    fn prefix_model_match() {
        let usage = json!({"input_tokens": 1_000_000, "output_tokens": 2_000_000});
        let cost = estimate_cost(Provider::OpenAI, "gpt-4.1-2025-04-14", &usage).unwrap();
        assert_eq!(cost, 2.0 + (8.0 * 2.0));
    }

    #[test]
    fn picks_longest_match() {
        let usage = json!({"input_tokens": 1_000_000, "output_tokens": 2_000_000});
        let cost = estimate_cost(Provider::OpenAI, "gpt-5.4-mini", &usage).unwrap(); // also matches "gpt-5.4" and "gpt-5"
        assert_eq!(cost, 0.75 + (4.5 * 2.0));

        let cost = estimate_cost(Provider::OpenAI, "gpt-5.6", &usage).unwrap(); // an alias of GPT-5.6 Sol, also matches "gpt-5"
        assert_eq!(cost, 10.0 + (45.0 * 2.0));
    }

    #[test]
    fn claude_models_price_from_their_own_rows() {
        let usage = json!({"input_tokens": 1_000_000});
        let cost = |model| estimate_cost(Provider::Anthropic, model, &usage);
        assert_eq!(cost("claude-opus-5-5"), Some(4.0));
        assert_eq!(cost("claude-opus-5-6"), Some(4.0));
        assert_eq!(cost("claude-opus-5-20260101"), Some(5.0));
        // also matches "claude-opus-4", which is priced at 15.0
        assert_eq!(cost("claude-opus-4-8"), Some(5.0));
        assert_eq!(cost("claude-3-opus-20240229"), Some(15.0));
    }

    #[test]
    fn partial_tokens_are_fine() {
        let usage = json!({"input_tokens": 1_000_000});
        let cost = estimate_cost(Provider::OpenAI, "gpt-4.1", &usage).unwrap();
        assert_eq!(cost, 2.0);

        let usage = json!({"output_tokens": 1_000_000});
        let cost = estimate_cost(Provider::OpenAI, "gpt-4.1", &usage).unwrap();
        assert_eq!(cost, 8.0);
    }

    #[test]
    fn scans_all_if_not_found_under_provider() {
        let usage = json!({"input_tokens": 1_000_000, "output_tokens": 2_000_000});

        let cost = estimate_cost(Provider::Unknown, "gpt-4.1", &usage).unwrap();
        assert_eq!(cost, 2.0 + (8.0 * 2.0));

        let cost = estimate_cost(Provider::Anthropic, "gpt-4.1", &usage).unwrap();
        assert_eq!(cost, 2.0 + (8.0 * 2.0));
    }

    #[test]
    fn unknown_model_returns_none() {
        let usage = json!({"input_tokens": 100, "output_tokens": 50});
        assert!(estimate_cost(Provider::OpenAI, "nonexistent-model", &usage).is_none());
    }

    #[test]
    fn missing_required_usage_fields_returns_none() {
        let usage = json!({"something_else": 1234});
        assert!(estimate_cost(Provider::OpenAI, "gpt-4.1", &usage).is_none());
    }

    #[test]
    fn openai_chat_completion_fields() {
        let usage = json!({"prompt_tokens": 1_000_000, "completion_tokens": 2_000_000});
        let cost = estimate_cost(Provider::OpenAI, "gpt-4.1", &usage).unwrap();
        assert_eq!(cost, 2.0 + (8.0 * 2.0));
    }

    #[test]
    fn openai_cached_tokens_price_at_cached_input() {
        let responses = json!({"input_tokens": 2_000_000, "input_tokens_details": {"cached_tokens": 1_000_000}});
        let cost = estimate_cost(Provider::OpenAI, "gpt-4.1", &responses).unwrap();
        assert_eq!(cost, 2.0 + 0.5);

        let chat_completions = json!({"prompt_tokens": 2_000_000, "prompt_tokens_details": {"cached_tokens": 1_000_000}});
        let cost = estimate_cost(Provider::OpenAI, "gpt-4.1", &chat_completions).unwrap();
        assert_eq!(cost, 2.0 + 0.5);
    }

    #[test]
    fn openai_cached_tokens_without_a_rate_cost_full_input() {
        let usage =
            json!({"input_tokens": 1_000_000, "input_tokens_details": {"cached_tokens": 500_000}});
        let cost = estimate_cost(Provider::OpenAI, "gpt-5-pro", &usage).unwrap();
        assert_eq!(cost, 15.0);
    }

    #[test]
    fn openai_cache_writes_price_by_lifetime() {
        let responses = json!({
            "input_tokens": 12_000_000,
            "input_tokens_details": {
                "cached_tokens": 4_000_000,
                "cache_write_tokens": 7_000_000,
                "cache_write_tokens_details": {"ttl_30m_tokens": 3_000_000, "ttl_12h_tokens": 4_000_000},
            },
        });
        let custom = json!({"gpt-": {"input": 1.0, "output": 0.0, "cached_input": 0.1}});
        let cost = estimate_cost_with(Some(&custom), Provider::OpenAI, "gpt-5.6-luna", &responses);
        assert_eq!(cost, Some(1.0 + 0.4 + 3.75 + 10.0));

        // long prompts double the write rates too
        let cost = estimate_cost(Provider::OpenAI, "gpt-6-astra", &responses);
        assert_eq!(cost, Some(20.0 + 8.0 + 75.0 + 200.0));

        let chat_completions = json!({"prompt_tokens": 2_000_000, "prompt_tokens_details": {"cache_write_tokens": 1_000_000}});
        let cost = estimate_cost_with(
            Some(&custom),
            Provider::OpenAI,
            "gpt-5.6-luna",
            &chat_completions,
        );
        assert_eq!(cost, Some(1.0 + 1.25));
    }

    #[test]
    fn configured_prefix_prices_unknown_model() {
        let custom = json!({"jev-": {"input": 0.042, "output": 0.0}});
        let usage = json!({"input_tokens": 1_000_000, "output_tokens": 2_000_000});
        let cost = estimate_cost_with(Some(&custom), Provider::Unknown, "jev-1.13.0", &usage);
        assert_eq!(cost, Some(0.042));
    }

    #[test]
    fn configured_price_overrides_built_in() {
        let custom = json!({"gpt-": {"input": 1.0, "output": 1.0}}); // shorter than the built-in "gpt-4.1"
        let usage = json!({"input_tokens": 1_000_000, "output_tokens": 2_000_000});
        let cost = estimate_cost_with(Some(&custom), Provider::OpenAI, "gpt-4.1", &usage);
        assert_eq!(cost, Some(3.0));
    }

    #[test]
    fn unknown_model_without_configured_price_returns_none() {
        let custom = json!({"jev-": {"input": 0.042, "output": 0.0}});
        let usage = json!({"input_tokens": 100, "output_tokens": 50});
        assert!(estimate_cost_with(Some(&custom), Provider::Unknown, "llama-3", &usage).is_none());
    }

    #[test]
    fn anthropic_compounding_multipliers() {
        let model = "claude-opus-5-5";
        let usage = json!({"input_tokens": 1_000_000, "output_tokens": 2_000_000});
        let cost = estimate_cost(Provider::Anthropic, model, &usage).unwrap();
        let baseline = 4.0 + (20.0 * 2.0);
        assert_eq!(cost, baseline);

        let usage =
            json!({"input_tokens": 1_000_000, "output_tokens": 2_000_000, "inference_geo": "us"});
        let cost = estimate_cost(Provider::Anthropic, model, &usage).unwrap();
        assert_eq!(cost, baseline * 1.1);

        let usage = json!({"input_tokens": 1_000_000, "output_tokens": 2_000_000, "inference_geo": "us", "speed": "fast"});
        let cost = estimate_cost(Provider::Anthropic, model, &usage).unwrap();
        assert_eq!(cost, baseline * 1.1 * 2.0);
    }

    #[test]
    fn anthropic_cache_tokens_price_at_cache_rates() {
        let usage = json!({
            "input_tokens": 1_000_000,
            "cache_read_input_tokens": 1_000_000,
            "cache_creation_input_tokens": 1_000_000,
            "output_tokens": 1_000_000,
        });
        let cost = estimate_cost(Provider::Anthropic, "claude-opus-4-6", &usage).unwrap();
        assert_eq!(cost, 5.0 + 0.5 + 6.25 + 25.0);
    }

    #[test]
    fn cache_writes_split_by_ttl() {
        let usage = json!({
            "input_tokens": 0,
            "output_tokens": 0,
            "cache_creation_input_tokens": 2_000_000,
            "cache_creation": {
                "ephemeral_5m_input_tokens": 1_000_000,
                "ephemeral_1h_input_tokens": 1_000_000,
            },
        });
        let cost = estimate_cost(Provider::Anthropic, "claude-opus-4-6", &usage).unwrap();
        assert_eq!(cost, 6.25 + 10.0);

        // simulate a stream where a server tool wrote to the cache after `message_start`
        let usage = json!({
            "input_tokens": 0,
            "output_tokens": 0,
            "cache_creation_input_tokens": 3_000_000,
            "cache_creation": {
                "ephemeral_5m_input_tokens": 1_000_000,
                "ephemeral_1h_input_tokens": 1_000_000,
            },
        });
        let cost = estimate_cost(Provider::Anthropic, "claude-opus-4-6", &usage).unwrap();
        assert_eq!(cost, 12.5 + 10.0);
    }

    #[test]
    fn configured_cache_rates_override_the_multipliers() {
        let custom = json!({
            "jev-": {"input": 4.0, "output": 0.0, "cached_input": 0.2},
            "kuu-": {"input": 4.0, "output": 0.0},
        });
        let usage = json!({"input_tokens": 0, "cache_read_input_tokens": 1_000_000});

        let cost = estimate_cost_with(Some(&custom), Provider::Unknown, "jev-1", &usage);
        assert_eq!(cost, Some(0.2));

        let cost = estimate_cost_with(Some(&custom), Provider::Unknown, "kuu-1", &usage);
        assert_eq!(cost, Some(0.4));

        let custom = json!({"jev-": {"input": 4.0, "output": 0.0, "cache_write_30m": 4.0, "cache_write_12h": 8.0}});
        let usage = json!({
            "input_tokens": 2_000_000,
            "input_tokens_details": {
                "cache_write_tokens": 2_000_000,
                "cache_write_tokens_details": {"ttl_12h_tokens": 1_000_000},
            },
        });
        let cost = estimate_cost_with(Some(&custom), Provider::Unknown, "jev-1", &usage);
        assert_eq!(cost, Some(4.0 + 8.0));
    }

    #[test]
    fn overflowing_prompt_length_pays_the_higher_tier() {
        let usage = json!({"input_tokens": 1, "cache_read_input_tokens": u64::MAX});
        let cost = estimate_cost(Provider::Anthropic, "claude-haiku-5-5", &usage);
        assert_eq!(cost, Some(0.05 * u64::MAX as f64 / 1_000_000.0));
    }

    #[test]
    fn haiku_5_5_long_prompts_pay_the_higher_tier() {
        let model = "claude-haiku-5-5";

        // cache reads count toward the prompt length
        let usage = json!({"input_tokens": 0, "cache_read_input_tokens": 1_000_000, "output_tokens": 1_000_000});
        let cost = estimate_cost(Provider::Anthropic, model, &usage).unwrap();
        assert_eq!(cost, 2.5 + 0.05);

        let usage = json!({"input_tokens": 50_000});
        let cost = estimate_cost(Provider::Anthropic, model, &usage).unwrap();
        assert_eq!(cost, 0.1 * 50_000.0 / 1_000_000.0);
    }
}
