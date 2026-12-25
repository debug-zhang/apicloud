use rust_decimal::Decimal;
use rust_decimal::prelude::FromPrimitive;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use arc_swap::ArcSwap;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelPriceCard {
    pub model: String,
    /// USD per 1 token
    pub input_cost_per_token: Decimal,
    pub output_cost_per_token: Decimal,
    pub cache_read_cost_per_token: Decimal,
    pub cache_creation_cost_per_token: Decimal,
    pub long_context_threshold: Option<i64>,
    pub long_context_input_multiplier: Decimal,
    pub long_context_output_multiplier: Decimal,
    pub priority_multiplier: Decimal,
    pub ultrafast_multiplier: Decimal,
    pub flex_multiplier: Decimal,
    pub max_input_tokens: Option<i64>,
    pub max_output_tokens: Option<i64>,
}

impl Default for ModelPriceCard {
    fn default() -> Self {
        Self {
            model: String::new(),
            input_cost_per_token: Decimal::new(250, 8),       // $2.50 / 1M
            output_cost_per_token: Decimal::new(1000, 8),     // $10.00 / 1M
            cache_read_cost_per_token: Decimal::new(25, 8),   // $0.25 / 1M
            cache_creation_cost_per_token: Decimal::new(250, 8),
            long_context_threshold: Some(272_000),
            long_context_input_multiplier: Decimal::new(20, 1),  // 2.0x
            long_context_output_multiplier: Decimal::new(15, 1), // 1.5x
            priority_multiplier: Decimal::new(20, 1),
            ultrafast_multiplier: Decimal::new(20, 1),
            flex_multiplier: Decimal::new(5, 1),
            max_input_tokens: Some(400_000),
            max_output_tokens: Some(128_000),
        }
    }
}

#[derive(Debug, Deserialize)]
struct RawLiteLlmEntry {
    mode: Option<String>,
    input_cost_per_token: Option<f64>,
    output_cost_per_token: Option<f64>,
    cache_read_input_token_cost: Option<f64>,
    cache_creation_input_token_cost: Option<f64>,
    max_input_tokens: Option<i64>,
    max_output_tokens: Option<i64>,
}

const EMBEDDED_PRICING_JSON: &str = include_str!("../../../assets/model_pricing.json");

pub struct PricingCatalog {
    cards: ArcSwap<HashMap<String, ModelPriceCard>>,
}

impl PricingCatalog {
    pub fn load_embedded() -> Self {
        let mut map = Self::parse_embedded();
        Self::insert_codex_fallback_cards(&mut map);
        Self {
            cards: ArcSwap::from_pointee(map),
        }
    }

    fn parse_embedded() -> HashMap<String, ModelPriceCard> {
        let raw: HashMap<String, RawLiteLlmEntry> =
            serde_json::from_str(EMBEDDED_PRICING_JSON).unwrap_or_default();
        let mut out = HashMap::with_capacity(raw.len());
        for (model, entry) in raw {
            let input = entry
                .input_cost_per_token
                .and_then(Decimal::from_f64)
                .unwrap_or(Decimal::ZERO)
                .round_dp(12);
            let output = entry
                .output_cost_per_token
                .and_then(Decimal::from_f64)
                .unwrap_or(Decimal::ZERO)
                .round_dp(12);
            // F-030: never register a $0/$0 chat model from raw snapshots (prevents free-tier quota bypass)
            if entry.mode.as_deref().unwrap_or("chat") == "chat"
                && input <= Decimal::ZERO
                && output <= Decimal::ZERO
            {
                continue;
            }
            let cache_read = entry
                .cache_read_input_token_cost
                .and_then(Decimal::from_f64)
                .map(|d| d.round_dp(12))
                .unwrap_or_else(|| (input * Decimal::new(1, 1)).round_dp(12));
            let cache_create = entry
                .cache_creation_input_token_cost
                .and_then(Decimal::from_f64)
                .map(|d| d.round_dp(12))
                .unwrap_or(input);
            out.insert(
                model.clone(),
                ModelPriceCard {
                    model,
                    input_cost_per_token: input,
                    output_cost_per_token: output,
                    cache_read_cost_per_token: cache_read,
                    cache_creation_cost_per_token: cache_create,
                    max_input_tokens: entry.max_input_tokens,
                    max_output_tokens: entry.max_output_tokens,
                    ..ModelPriceCard::default()
                },
            );
        }
        out
    }

    /// Ensure modern OpenAI/Codex model families always have explicit base price cards
    /// even when absent from upstream LiteLLM snapshots.
    fn insert_codex_fallback_cards(map: &mut HashMap<String, ModelPriceCard>) {
        let fallbacks: &[(&str, f64, f64, f64)] = &[
            // (model, $/1M input, $/1M output, $/1M cache_read)
            ("gpt-6.3-astra", 3.00, 15.00, 0.30),
            ("gpt-6.2-astra", 2.50, 12.50, 0.25),
            ("gpt-6.2-sol", 2.00, 10.00, 0.20),
            ("gpt-6.1-sol", 1.75, 10.00, 0.175),
            ("gpt-6.1-terra", 1.50, 8.00, 0.15),
            ("gpt-6-astra", 2.50, 12.50, 0.25),
            ("gpt-6-sol", 1.75, 10.00, 0.175),
            ("gpt-6-luna", 1.25, 6.00, 0.125),
            ("gpt-5.6-sol", 1.75, 10.00, 0.175),
            ("gpt-5.6", 1.75, 10.00, 0.175),
            ("gpt-5.6-terra", 1.25, 6.00, 0.125),
            ("gpt-5.6-luna", 1.00, 4.00, 0.10),
            ("gpt-5.4", 2.50, 15.00, 0.25),
            ("gpt-5.4-mini", 0.75, 4.50, 0.075),
            ("gpt-5.3-codex-spark", 1.50, 6.00, 0.15),
            ("gpt-5.2", 1.75, 14.00, 0.175),
        ];
        let million = Decimal::from(1_000_000);
        for &(model, inp, outp, cache) in fallbacks {
            map.entry(model.to_string()).or_insert_with(|| ModelPriceCard {
                model: model.to_string(),
                input_cost_per_token: (Decimal::from_f64(inp).unwrap_or_default() / million)
                    .round_dp(12),
                output_cost_per_token: (Decimal::from_f64(outp).unwrap_or_default() / million)
                    .round_dp(12),
                cache_read_cost_per_token: (Decimal::from_f64(cache).unwrap_or_default() / million)
                    .round_dp(12),
                cache_creation_cost_per_token: (Decimal::from_f64(inp).unwrap_or_default()
                    / million)
                    .round_dp(12),
                ..ModelPriceCard::default()
            });
        }
    }

    pub fn apply_db_overrides(&self, overrides: Vec<ModelPriceCard>) {
        let mut next = (**self.cards.load()).clone();
        for card in overrides {
            next.insert(card.model.clone(), card);
        }
        self.cards.store(Arc::new(next));
    }

    /// Resolve pricing card by exact model name, normalized alias (strip date suffix), or default fallback.
    /// F-030: guards against accidental zero-priced cards by falling back to safe default pricing.
    pub fn resolve(&self, model: &str) -> ModelPriceCard {
        let snapshot = self.cards.load();
        if let Some(card) = snapshot.get(model)
            && (card.input_cost_per_token > Decimal::ZERO
                || card.output_cost_per_token > Decimal::ZERO)
        {
            return card.clone();
        }
        // Try prefix match for dated snapshots (e.g. gpt-6.3-astra-2026-12-01)
        let mut best: Option<&ModelPriceCard> = None;
        for (k, v) in snapshot.iter() {
            if model.starts_with(k)
                && (model.len() == k.len() || model.as_bytes()[k.len()] == b'-')
                && (v.input_cost_per_token > Decimal::ZERO
                    || v.output_cost_per_token > Decimal::ZERO)
                && best.map(|b| k.len() > b.model.len()).unwrap_or(true)
            {
                best = Some(v);
            }
        }
        if let Some(b) = best {
            return b.clone();
        }
        ModelPriceCard {
            model: model.to_string(),
            ..ModelPriceCard::default()
        }
    }

    pub fn list_for_models(&self, models: &[String]) -> Vec<ModelPriceCard> {
        models.iter().map(|m| self.resolve(m)).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_pricing_catalog_loads_and_resolves() {
        let cat = PricingCatalog::load_embedded();
        let card = cat.resolve("gpt-6.3-astra");
        assert!(card.input_cost_per_token > Decimal::ZERO);
        let dated = cat.resolve("gpt-6.3-astra-2026-12-12");
        assert_eq!(dated.input_cost_per_token, card.input_cost_per_token);
    }
}
