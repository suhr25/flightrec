//! Model pricing catalog and token cost estimation.
//!
//! Built-in rates are USD per million tokens for standard on-demand API usage.
//! Gemini 2.5 Pro uses the published short-context rates (prompts up to 200k
//! tokens). Cached-input rates are prompt-cache hits; when a model has no
//! cached rate, cached tokens are billed at the regular input rate.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

const PER_MILLION: f64 = 1_000_000.0;

/// Per-million-token rates for a single model, in USD.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ModelPricing {
    pub input_per_million_usd: f64,
    pub cached_input_per_million_usd: Option<f64>,
    pub output_per_million_usd: f64,
}

/// Token counts for a single model invocation.
///
/// `cached_input_tokens` is the subset of `input_tokens` served from a prompt
/// cache. `total_tokens` is stored for recording and is not used in the cost
/// formula.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TokenUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_input_tokens: u64,
    pub total_tokens: u64,
}

/// Lookup table of model rates, including user-supplied overrides.
#[derive(Debug, Clone)]
pub struct PricingCatalog {
    builtin: HashMap<String, ModelPricing>,
    overrides: HashMap<String, ModelPricing>,
}

impl Default for PricingCatalog {
    fn default() -> Self {
        Self::new()
    }
}

impl PricingCatalog {
    /// Catalog populated with built-in rates for major OpenAI, Anthropic, and
    /// Google Gemini models.
    pub fn new() -> Self {
        Self {
            builtin: builtin_rates(),
            overrides: HashMap::new(),
        }
    }

    /// Insert or replace rates for `model`. Overrides take precedence over
    /// built-in entries and participate in the same prefix matching.
    pub fn with_override(mut self, model: impl Into<String>, pricing: ModelPricing) -> Self {
        self.overrides
            .insert(normalize_model(&model.into()), pricing);
        self
    }

    /// Estimate the USD cost of `usage` for `model`.
    ///
    /// Returns `None` when the model is not in the catalog and does not match a
    /// known prefix or dated snapshot.
    pub fn estimate_cost_usd(&self, model: &str, usage: &TokenUsage) -> Option<f64> {
        let pricing = self.lookup(model)?;
        Some(cost_usd(pricing, usage))
    }

    fn lookup(&self, model: &str) -> Option<ModelPricing> {
        let key = normalize_model(model);
        if key.is_empty() {
            return None;
        }

        if let Some(pricing) = self.overrides.get(&key).or_else(|| self.builtin.get(&key)) {
            return Some(*pricing);
        }

        match (
            longest_prefix_entry(&key, &self.overrides),
            longest_prefix_entry(&key, &self.builtin),
        ) {
            (Some((override_key, override_pricing)), Some((builtin_key, builtin_pricing))) => {
                if override_key.len() >= builtin_key.len() {
                    Some(override_pricing)
                } else {
                    Some(builtin_pricing)
                }
            }
            (Some((_, override_pricing)), None) => Some(override_pricing),
            (None, Some((_, builtin_pricing))) => Some(builtin_pricing),
            (None, None) => None,
        }
    }
}

fn builtin_rates() -> HashMap<String, ModelPricing> {
    let entries = [
        // OpenAI
        ("gpt-4o", rates(2.50, Some(1.25), 10.00)),
        ("gpt-4o-mini", rates(0.15, Some(0.075), 0.60)),
        ("gpt-4.1", rates(2.00, Some(0.50), 8.00)),
        ("gpt-4.1-mini", rates(0.40, Some(0.10), 1.60)),
        ("gpt-4.1-nano", rates(0.10, Some(0.025), 0.40)),
        ("o3", rates(2.00, Some(0.50), 8.00)),
        ("o3-mini", rates(1.10, Some(0.55), 4.40)),
        ("o4-mini", rates(1.10, Some(0.275), 4.40)),
        // Anthropic
        ("claude-3-5-sonnet", rates(3.00, Some(0.30), 15.00)),
        ("claude-3-7-sonnet", rates(3.00, Some(0.30), 15.00)),
        ("claude-sonnet-4", rates(3.00, Some(0.30), 15.00)),
        ("claude-opus-4", rates(15.00, Some(1.50), 75.00)),
        ("claude-3-5-haiku", rates(0.80, Some(0.08), 4.00)),
        // Google Gemini
        ("gemini-2.5-pro", rates(1.25, Some(0.125), 10.00)),
        ("gemini-2.5-flash", rates(0.30, Some(0.03), 2.50)),
        ("gemini-2.0-flash", rates(0.10, Some(0.025), 0.40)),
    ];

    entries
        .into_iter()
        .map(|(name, pricing)| (name.to_string(), pricing))
        .collect()
}

fn rates(
    input_per_million_usd: f64,
    cached_input_per_million_usd: Option<f64>,
    output_per_million_usd: f64,
) -> ModelPricing {
    ModelPricing {
        input_per_million_usd,
        cached_input_per_million_usd,
        output_per_million_usd,
    }
}

fn normalize_model(model: &str) -> String {
    model.trim().to_ascii_lowercase()
}

fn prefix_matches(model: &str, catalog_key: &str) -> bool {
    model
        .strip_prefix(catalog_key)
        .is_some_and(|rest| rest.starts_with('-'))
}

fn longest_prefix_entry<'a>(
    model: &str,
    table: &'a HashMap<String, ModelPricing>,
) -> Option<(&'a str, ModelPricing)> {
    table
        .iter()
        .filter(|(key, _)| prefix_matches(model, key))
        .max_by_key(|(key, _)| key.len())
        .map(|(key, pricing)| (key.as_str(), *pricing))
}

fn cost_usd(pricing: ModelPricing, usage: &TokenUsage) -> f64 {
    let cached_tokens = usage.cached_input_tokens.min(usage.input_tokens);
    let uncached_tokens = usage.input_tokens - cached_tokens;
    let cached_rate = pricing
        .cached_input_per_million_usd
        .unwrap_or(pricing.input_per_million_usd);

    let input_cost = uncached_tokens as f64 * pricing.input_per_million_usd;
    let cached_cost = cached_tokens as f64 * cached_rate;
    let output_cost = usage.output_tokens as f64 * pricing.output_per_million_usd;

    (input_cost + cached_cost + output_cost) / PER_MILLION
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usage(input: u64, output: u64, cached: u64) -> TokenUsage {
        TokenUsage {
            input_tokens: input,
            output_tokens: output,
            cached_input_tokens: cached,
            total_tokens: input + output,
        }
    }

    fn assert_cost_eq(actual: Option<f64>, expected: f64) {
        let actual = actual.expect("expected a cost estimate");
        assert!(
            (actual - expected).abs() < 1e-12,
            "cost {actual} != expected {expected}"
        );
    }

    #[test]
    fn exact_calculation_for_known_model() {
        let catalog = PricingCatalog::new();
        // gpt-4o: $2.50 / $10.00 per million input / output tokens.
        let cost = catalog.estimate_cost_usd("gpt-4o", &usage(1_000_000, 500_000, 0));
        assert_cost_eq(cost, 2.50 + 5.00);
    }

    #[test]
    fn cached_input_tokens_use_discounted_rate() {
        let catalog = PricingCatalog::new();
        // 600k uncached * $2.50 + 400k cached * $1.25 + 100k output * $10.00
        let cost = catalog.estimate_cost_usd("gpt-4o", &usage(1_000_000, 100_000, 400_000));
        assert_cost_eq(cost, 1.50 + 0.50 + 1.00);
    }

    #[test]
    fn cached_tokens_bill_at_input_rate_when_no_cached_price() {
        let catalog = PricingCatalog::new().with_override(
            "local-model",
            ModelPricing {
                input_per_million_usd: 1.00,
                cached_input_per_million_usd: None,
                output_per_million_usd: 2.00,
            },
        );
        let cost = catalog.estimate_cost_usd("local-model", &usage(1_000_000, 0, 250_000));
        assert_cost_eq(cost, 1.00);
    }

    #[test]
    fn dated_openai_snapshot_matches_base_model() {
        let catalog = PricingCatalog::new();
        let snapshot = usage(200_000, 50_000, 0);
        let base = catalog.estimate_cost_usd("gpt-4o", &snapshot);
        let dated = catalog.estimate_cost_usd("gpt-4o-2024-11-20", &snapshot);
        assert_eq!(dated, base);
        assert_cost_eq(dated, 0.50 + 0.50);
    }

    #[test]
    fn dated_anthropic_snapshot_matches_base_model() {
        let catalog = PricingCatalog::new();
        let snapshot = usage(1_000_000, 1_000_000, 0);
        let base = catalog.estimate_cost_usd("claude-sonnet-4", &snapshot);
        let dated = catalog.estimate_cost_usd("claude-sonnet-4-20250514", &snapshot);
        assert_eq!(dated, base);
        assert_cost_eq(dated, 3.00 + 15.00);
    }

    #[test]
    fn longer_prefix_wins_over_shorter_family_name() {
        let catalog = PricingCatalog::new();
        let mini = catalog.estimate_cost_usd("gpt-4o-mini-2024-07-18", &usage(1_000_000, 0, 0));
        let full = catalog.estimate_cost_usd("gpt-4o-2024-11-20", &usage(1_000_000, 0, 0));
        assert_cost_eq(mini, 0.15);
        assert_cost_eq(full, 2.50);

        let nano = catalog.estimate_cost_usd("gpt-4.1-nano", &usage(1_000_000, 0, 0));
        let standard = catalog.estimate_cost_usd("gpt-4.1", &usage(1_000_000, 0, 0));
        assert_cost_eq(nano, 0.10);
        assert_cost_eq(standard, 2.00);
    }

    #[test]
    fn custom_override_replaces_builtin_rate() {
        let catalog = PricingCatalog::new().with_override(
            "gpt-4o",
            ModelPricing {
                input_per_million_usd: 1.00,
                cached_input_per_million_usd: Some(0.10),
                output_per_million_usd: 2.00,
            },
        );
        let cost = catalog.estimate_cost_usd("gpt-4o-2024-11-20", &usage(1_000_000, 1_000_000, 0));
        assert_cost_eq(cost, 3.00);

        // A shorter override must not steal a longer built-in family name.
        let mini = catalog.estimate_cost_usd("gpt-4o-mini-2024-07-18", &usage(1_000_000, 0, 0));
        assert_cost_eq(mini, 0.15);
    }

    #[test]
    fn custom_override_adds_unknown_model() {
        let catalog = PricingCatalog::new().with_override(
            "acme-reasoner",
            ModelPricing {
                input_per_million_usd: 4.00,
                cached_input_per_million_usd: Some(1.00),
                output_per_million_usd: 12.00,
            },
        );
        let cost = catalog.estimate_cost_usd("acme-reasoner", &usage(500_000, 250_000, 100_000));
        // 400k * $4 + 100k * $1 + 250k * $12
        assert_cost_eq(cost, 1.60 + 0.10 + 3.00);
    }

    #[test]
    fn unknown_model_returns_none() {
        let catalog = PricingCatalog::new();
        assert_eq!(
            catalog.estimate_cost_usd("totally-unknown-model", &usage(10, 10, 0)),
            None
        );
        assert_eq!(catalog.estimate_cost_usd("", &usage(10, 10, 0)), None);
    }

    #[test]
    fn builtin_catalog_covers_required_models() {
        let catalog = PricingCatalog::new();
        let models = [
            "gpt-4o",
            "gpt-4o-mini",
            "gpt-4.1",
            "gpt-4.1-mini",
            "gpt-4.1-nano",
            "o3",
            "o3-mini",
            "o4-mini",
            "claude-3-5-sonnet",
            "claude-3-7-sonnet",
            "claude-sonnet-4",
            "claude-opus-4",
            "claude-3-5-haiku",
            "gemini-2.5-pro",
            "gemini-2.5-flash",
            "gemini-2.0-flash",
        ];
        let usage = usage(1_000, 1_000, 0);
        for model in models {
            assert!(
                catalog.estimate_cost_usd(model, &usage).is_some(),
                "missing built-in rate for {model}"
            );
        }
    }

    #[test]
    fn token_usage_round_trips_through_serde() {
        let usage = TokenUsage {
            input_tokens: 12,
            output_tokens: 34,
            cached_input_tokens: 5,
            total_tokens: 46,
        };
        let json = serde_json::to_string(&usage).expect("serialize");
        let decoded: TokenUsage = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(decoded, usage);
        assert_eq!(TokenUsage::default().total_tokens, 0);
    }
}
