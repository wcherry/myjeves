//! Estimated cost of model calls, from a configurable list-price table.
//!
//! Estimates are recorded with each call, so a later price change does not
//! rewrite history. Billed amounts can differ (negotiated rates, rounding);
//! the Claude Console is the source of truth.

use std::collections::BTreeMap;

use jeeves_llm::Usage;
use serde::{Deserialize, Serialize};

/// US dollars per million tokens. Cache writes are the 5-minute rate, which
/// is what top-level `cache_control: {type: "ephemeral"}` uses.
#[derive(Debug, Clone, Copy, PartialEq)]
struct TokenRates {
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_write: f64,
}

impl TokenRates {
    /// Rates with the standard cache multipliers: writes 1.25x input, reads
    /// at the given multiple of input.
    fn standard(input: f64, output: f64, cache_read: f64) -> Self {
        Self {
            input,
            output,
            cache_read,
            cache_write: input * 1.25,
        }
    }

    fn cost(&self, usage: &Usage) -> f64 {
        (usage.input_tokens as f64 * self.input
            + usage.output_tokens as f64 * self.output
            + usage.cache_read_input_tokens as f64 * self.cache_read
            + usage.cache_creation_input_tokens as f64 * self.cache_write)
            / 1_000_000.0
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelPrice {
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_write: f64,
    /// A second rate card for prompts longer than `above_tokens` (Haiku 5.5).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub long_context: Option<LongContextPrice>,
}

impl ModelPrice {
    fn new(rates: TokenRates, long_context: Option<LongContextPrice>) -> Self {
        Self {
            input: rates.input,
            output: rates.output,
            cache_read: rates.cache_read,
            cache_write: rates.cache_write,
            long_context,
        }
    }

    fn rates(&self) -> TokenRates {
        TokenRates {
            input: self.input,
            output: self.output,
            cache_read: self.cache_read,
            cache_write: self.cache_write,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LongContextPrice {
    pub above_tokens: u64,
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_write: f64,
}

impl LongContextPrice {
    fn rates(&self) -> TokenRates {
        TokenRates {
            input: self.input,
            output: self.output,
            cache_read: self.cache_read,
            cache_write: self.cache_write,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PricingConfig {
    /// US dollars per 1,000 web searches. Web fetch is not metered.
    pub web_search_per_1k: f64,
    /// Prices by model ID. Entries in the config file replace the built-in
    /// entry for that model; models not listed keep the built-in prices.
    pub models: BTreeMap<String, ModelPrice>,
}

impl Default for PricingConfig {
    fn default() -> Self {
        Self {
            web_search_per_1k: 10.0,
            models: default_prices(),
        }
    }
}

/// List prices as of December 2026.
pub fn default_prices() -> BTreeMap<String, ModelPrice> {
    let price = |rates| ModelPrice::new(rates, None);
    let haiku_long = TokenRates::standard(0.50, 2.50, 0.05);
    BTreeMap::from([
        (
            "claude-haiku-5-5".into(),
            ModelPrice::new(
                TokenRates::standard(0.10, 0.50, 0.01),
                Some(LongContextPrice {
                    above_tokens: 100_000,
                    input: haiku_long.input,
                    output: haiku_long.output,
                    cache_read: haiku_long.cache_read,
                    cache_write: haiku_long.cache_write,
                }),
            ),
        ),
        (
            "claude-sonnet-5-5".into(),
            price(TokenRates::standard(2.0, 10.0, 0.10)),
        ),
        (
            "claude-opus-5-5".into(),
            price(TokenRates::standard(4.0, 20.0, 0.20)),
        ),
    ])
}

impl PricingConfig {
    pub(crate) fn fill_defaults(&mut self) {
        for (model, price) in default_prices() {
            self.models.entry(model).or_insert(price);
        }
    }

    /// Estimated cost in US dollars of one model call, or `None` when the
    /// model has no price entry. The rate card is picked per call, from the
    /// size of that call's prompt.
    pub fn call_cost(&self, model: &str, usage: &Usage) -> Option<f64> {
        let price = self.models.get(model)?;
        let rates = match &price.long_context {
            Some(lc) if usage.prompt_tokens() > lc.above_tokens => lc.rates(),
            _ => price.rates(),
        };
        let searches = usage.server_tool_use.web_search_requests as f64;
        Some(rates.cost(usage) + searches * self.web_search_per_1k / 1000.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jeeves_llm::ServerToolUsage;

    fn usage(input: u64, output: u64, read: u64, write: u64, searches: u64) -> Usage {
        Usage {
            input_tokens: input,
            output_tokens: output,
            cache_read_input_tokens: read,
            cache_creation_input_tokens: write,
            server_tool_use: ServerToolUsage {
                web_search_requests: searches,
                web_fetch_requests: 0,
            },
        }
    }

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    #[test]
    fn sonnet_call_from_the_live_test() {
        // 6 in, 59 out, 7442 cache read, 7521 cache write.
        let p = PricingConfig::default();
        let cost = p
            .call_cost("claude-sonnet-5-5", &usage(6, 59, 7442, 7521, 0))
            .unwrap();
        let expected = (6.0 * 2.0 + 59.0 * 10.0 + 7442.0 * 0.10 + 7521.0 * 2.5) / 1e6;
        assert!(close(cost, expected), "{cost} != {expected}");
    }

    #[test]
    fn web_searches_are_charged_per_request() {
        let p = PricingConfig::default();
        let cost = p
            .call_cost("claude-opus-5-5", &usage(0, 0, 0, 0, 3))
            .unwrap();
        assert!(close(cost, 0.03));
    }

    #[test]
    fn haiku_switches_rate_card_on_long_prompts() {
        let p = PricingConfig::default();
        let short = p
            .call_cost("claude-haiku-5-5", &usage(100_000, 0, 0, 0, 0))
            .unwrap();
        assert!(close(short, 0.01));
        // Cached tokens count towards prompt length.
        let long = p
            .call_cost("claude-haiku-5-5", &usage(50_000, 0, 50_001, 0, 0))
            .unwrap();
        assert!(close(long, (50_000.0 * 0.5 + 50_001.0 * 0.05) / 1e6));
    }

    #[test]
    fn unknown_model_has_no_estimate() {
        assert_eq!(
            PricingConfig::default().call_cost("claude-unknown", &Usage::default()),
            None
        );
    }

    #[test]
    fn config_overrides_one_model_and_keeps_the_rest() {
        let mut p: PricingConfig = toml::from_str(
            r#"
            web_search_per_1k = 12.0
            [models.claude-sonnet-5-5]
            input = 1.0
            output = 5.0
            cache_read = 0.05
            cache_write = 1.25
            "#,
        )
        .unwrap();
        p.fill_defaults();
        assert_eq!(p.models["claude-sonnet-5-5"].input, 1.0);
        assert!(p.models["claude-haiku-5-5"].long_context.is_some());
        assert_eq!(p.web_search_per_1k, 12.0);
    }
}
