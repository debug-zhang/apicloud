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
            // R2-189: Do NOT apply a blanket 272k long-context surcharge to flat-priced 1M models like gpt-4.1.
            // Only explicitly tiered families (e.g. gpt-5.4/5.6/6.x) opt into `Some(272_000)`.
            long_context_threshold: None,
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

/// Models that genuinely use >272k tiered long-context pricing.
fn default_long_context_threshold(model_lower: &str) -> Option<i64> {
    if model_lower.starts_with("gpt-6")
        || model_lower.starts_with("gpt-5.6")
        || model_lower.starts_with("gpt-5.4")
        || model_lower.starts_with("gpt-5.3")
        || model_lower.starts_with("gpt-5.2")
    {
        Some(272_000)
    } else {
        None
    }
}

/// Check if suffix after a matching model prefix is a dated snapshot (`-YYYY-MM-DD`) or `-latest`.
/// Prevents variant cross-matching (e.g. `gpt-4o-realtime-preview` -> `gpt-4o` or `gpt-5.4-codex-mini` -> `gpt-5.4`).
fn is_safe_version_suffix(suffix: &str) -> bool {
    if suffix == "-latest" {
        return true;
    }
    let bytes = suffix.as_bytes();
    // Exact `-YYYY-MM-DD`
    bytes.len() == 11
        && bytes[0] == b'-'
        && bytes[5] == b'-'
        && bytes[8] == b'-'
        && bytes[1..5].iter().all(|b| b.is_ascii_digit())
        && bytes[6..8].iter().all(|b| b.is_ascii_digit())
        && bytes[9..11].iter().all(|b| b.is_ascii_digit())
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
    /// Immutable embedded baseline used to rebuild cards cleanly when DB overrides change/delete (R2-065).
    baseline: HashMap<String, ModelPriceCard>,
    cards: ArcSwap<HashMap<String, ModelPriceCard>>,
}

impl PricingCatalog {
    pub fn load_embedded() -> Self {
        let mut map = Self::parse_embedded();
        Self::insert_codex_fallback_cards(&mut map);
        Self {
            baseline: map.clone(),
            cards: ArcSwap::from_pointee(map),
        }
    }

    fn parse_embedded() -> HashMap<String, ModelPriceCard> {
        let raw: HashMap<String, RawLiteLlmEntry> =
            serde_json::from_str(EMBEDDED_PRICING_JSON).unwrap_or_default();
        let mut out = HashMap::with_capacity(raw.len());
        for (model_raw, entry) in raw {
            let model = model_raw.trim().to_ascii_lowercase();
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
            let mode = entry.mode.as_deref().unwrap_or("chat");
            // F-030 / R2-189: Never register $0/$0 entries of ANY mode (prevents realtime/whisper mismatch
            // and free-tier bypass), and never register image_generation models with $0 output into token pricing.
            if input <= Decimal::ZERO && output <= Decimal::ZERO {
                continue;
            }
            if mode == "image_generation" && output <= Decimal::ZERO {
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
            let lc_threshold = default_long_context_threshold(&model);
            out.insert(
                model.clone(),
                ModelPriceCard {
                    model,
                    input_cost_per_token: input,
                    output_cost_per_token: output,
                    cache_read_cost_per_token: cache_read,
                    cache_creation_cost_per_token: cache_create,
                    long_context_threshold: lc_threshold,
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
            ("gpt-5.4-codex-mini", 0.75, 4.50, 0.075),
            ("gpt-5.3-codex-spark", 1.50, 6.00, 0.15),
            ("gpt-5.2", 1.75, 14.00, 0.175),
        ];
        let million = Decimal::from(1_000_000);
        for &(model, inp, outp, cache) in fallbacks {
            let key = model.to_ascii_lowercase();
            map.entry(key.clone()).or_insert_with(|| ModelPriceCard {
                model: key.clone(),
                input_cost_per_token: (Decimal::from_f64(inp).unwrap_or_default() / million)
                    .round_dp(12),
                output_cost_per_token: (Decimal::from_f64(outp).unwrap_or_default() / million)
                    .round_dp(12),
                cache_read_cost_per_token: (Decimal::from_f64(cache).unwrap_or_default() / million)
                    .round_dp(12),
                cache_creation_cost_per_token: (Decimal::from_f64(inp).unwrap_or_default()
                    / million)
                    .round_dp(12),
                long_context_threshold: default_long_context_threshold(&key),
                ..ModelPriceCard::default()
            });
        }
    }

    /// Rebuild active pricing table cleanly from immutable baseline + DB overrides (R2-065).
    /// Deleting a DB override automatically restores the embedded baseline; baseline token caps are preserved when override omits them.
    pub fn apply_db_overrides(&self, overrides: Vec<ModelPriceCard>) {
        let mut next = self.baseline.clone();
        for mut card in overrides {
            let key = card.model.trim().to_ascii_lowercase();
            card.model = key.clone();
            if let Some(base) = self.baseline.get(&key) {
                if card.max_input_tokens.is_none() {
                    card.max_input_tokens = base.max_input_tokens;
                }
                if card.max_output_tokens.is_none() {
                    card.max_output_tokens = base.max_output_tokens;
                }
            }
            next.insert(key, card);
        }
        self.cards.store(Arc::new(next));
    }

    /// Resolve pricing card by normalized lowercase model name (stripping optional `openai/` prefix),
    /// fine-tuned `ft:<base>:` family prefix (R2-188), safe dated snapshot prefix (R2-189/R2-065), or safe default fallback.
    pub fn resolve(&self, model: &str) -> ModelPriceCard {
        let normalized_raw = model.trim().to_ascii_lowercase();
        let normalized = normalized_raw
            .strip_prefix("openai/")
            .unwrap_or(&normalized_raw);
        let snapshot = self.cards.load();
        if let Some(card) = snapshot.get(normalized)
            && (card.input_cost_per_token > Decimal::ZERO
                || card.output_cost_per_token > Decimal::ZERO)
        {
            let mut out = card.clone();
            out.model = model.to_string();
            return out;
        }
        // Try prefix match:
        // - For `ft:*` fine-tuned models, accept `:` or `-` delimiter (R2-188)
        // - For regular models, only match safe dated snapshots (`-YYYY-MM-DD`) or `-latest` (R2-065/R2-189)
        let is_ft = normalized.starts_with("ft:");
        let mut best: Option<&ModelPriceCard> = None;
        for (k, v) in snapshot.iter() {
            if !normalized.starts_with(k.as_str()) {
                continue;
            }
            if !(v.input_cost_per_token > Decimal::ZERO || v.output_cost_per_token > Decimal::ZERO) {
                continue;
            }
            let suffix = &normalized[k.len()..];
            let matched = if suffix.is_empty() {
                true
            } else if is_ft && k.starts_with("ft:") {
                suffix.starts_with(':') || is_safe_version_suffix(suffix)
            } else {
                is_safe_version_suffix(suffix)
            };
            if matched && best.map(|b| k.len() > b.model.len()).unwrap_or(true) {
                best = Some(v);
            }
        }
        if let Some(b) = best {
            let mut out = b.clone();
            // Preserve requested model name in returned card for variant mapping (R2-189)
            out.model = model.to_string();
            return out;
        }
        ModelPriceCard {
            model: model.to_string(),
            long_context_threshold: default_long_context_threshold(normalized),
            ..ModelPriceCard::default()
        }
    }

    /// Return a snapshot copy of all loaded model price cards (R2-130).
    pub fn list_cards(&self) -> Vec<ModelPriceCard> {
        self.cards.load().values().cloned().collect()
    }

    /// Resolve pricing card with optional per-group JSON overrides (`groups.model_pricing_overrides`, R2-065).
    pub fn resolve_with_group_overrides(
        &self,
        model: &str,
        group_overrides: &serde_json::Value,
    ) -> ModelPriceCard {
        let mut card = self.resolve(model);
        let Some(map) = group_overrides.as_object() else {
            return card;
        };
        let normalized = model.trim().to_ascii_lowercase();
        let entry = map
            .get(model)
            .or_else(|| map.get(&normalized))
            .and_then(|v| v.as_object());
        if let Some(obj) = entry {
            let parse_dec = |k: &str| -> Option<Decimal> {
                obj.get(k).and_then(|v| {
                    v.as_str()
                        .and_then(|s| s.parse::<Decimal>().ok())
                        .or_else(|| v.as_f64().and_then(Decimal::from_f64))
                })
            };
            if let Some(v) = parse_dec("input_cost_per_token").filter(|d| *d >= Decimal::ZERO) {
                card.input_cost_per_token = v;
            }
            if let Some(v) = parse_dec("output_cost_per_token").filter(|d| *d >= Decimal::ZERO) {
                card.output_cost_per_token = v;
            }
            if let Some(v) = parse_dec("cache_read_cost_per_token").filter(|d| *d >= Decimal::ZERO) {
                card.cache_read_cost_per_token = v;
            }
            if let Some(v) = parse_dec("cache_creation_cost_per_token").filter(|d| *d >= Decimal::ZERO) {
                card.cache_creation_cost_per_token = v;
            }
        }
        card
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
        assert_eq!(card.long_context_threshold, Some(272_000));
        let dated = cat.resolve("gpt-6.3-astra-2026-12-12");
        assert_eq!(dated.input_cost_per_token, card.input_cost_per_token);
        assert_eq!(dated.model, "gpt-6.3-astra-2026-12-12");

        // R2-188: Fine-tuned model `:` delimiter resolution & ft:gpt-4o-2024-11-20 cache_read fix
        let ft4 = cat.resolve("ft:gpt-4-0613:myorg:custom:abc123");
        assert_eq!(ft4.input_cost_per_token, Decimal::new(3000, 8)); // $30/1M
        let ft4o = cat.resolve("ft:gpt-4o-2024-11-20:org:x:1");
        assert_eq!(ft4o.cache_read_cost_per_token, Decimal::new(1875, 9)); // $1.875/1M

        // R2-189: gpt-4.1 flat 1M context does not incur 272k surcharge; openai/ prefix stripped
        let g41 = cat.resolve("openai/gpt-4.1");
        assert_eq!(g41.long_context_threshold, None);
        assert_eq!(g41.input_cost_per_token, Decimal::new(200, 8));

        // R2-065: Deleting DB override restores baseline
        let mut custom = card.clone();
        custom.input_cost_per_token = Decimal::new(999, 8);
        cat.apply_db_overrides(vec![custom]);
        assert_eq!(cat.resolve("gpt-6.3-astra").input_cost_per_token, Decimal::new(999, 8));
        cat.apply_db_overrides(vec![]);
        assert_eq!(cat.resolve("gpt-6.3-astra").input_cost_per_token, card.input_cost_per_token);
    }

    #[test]
    fn test_default_long_context_threshold_and_version_suffix_mcdc() {
        // Tiered families opt into 272k
        for m in [
            "gpt-6",
            "gpt-6.3-astra",
            "gpt-5.6",
            "gpt-5.6-sol",
            "gpt-5.4",
            "gpt-5.4-mini",
            "gpt-5.3-codex-spark",
            "gpt-5.2",
        ] {
            assert_eq!(default_long_context_threshold(m), Some(272_000), "model={m}");
        }
        // Flat-priced families do NOT get 272k threshold (R2-189)
        for m in ["gpt-4.1", "gpt-4.1-mini", "gpt-4o", "o3", "o4-mini", "gpt-5.1", ""] {
            assert_eq!(default_long_context_threshold(m), None, "model={m}");
        }

        // Safe version suffixes
        assert!(is_safe_version_suffix("-latest"));
        assert!(is_safe_version_suffix("-2026-12-25"));
        assert!(is_safe_version_suffix("-0000-01-31"));

        // Unsafe suffixes (wrong len, wrong delimiter, non-digit, variant names)
        for bad in [
            "",
            "-2026-12-2",
            "-2026-12-250",
            ":2026-12-25",
            "-2026/12-25",
            "-2026-12/25",
            "-202a-12-25",
            "-2026-1b-25",
            "-2026-12-2c",
            "-mini",
            "-codex-mini",
            "-realtime-preview",
            "-latest-2",
        ] {
            assert!(!is_safe_version_suffix(bad), "should reject suffix={bad}");
        }
    }

    #[test]
    fn test_embedded_zero_price_protection_and_all_ft_families() {
        let cat = PricingCatalog::load_embedded();

        // F-030 / R2-189: No loaded card may ever be $0/$0
        let all_cards = cat.list_cards();
        assert!(all_cards.len() > 20);
        for c in &all_cards {
            assert!(
                c.input_cost_per_token > Decimal::ZERO || c.output_cost_per_token > Decimal::ZERO,
                "zero-price card leaked into catalog: {}",
                c.model
            );
        }

        // F-030: Historical zero-cost chat models & non-chat zero models never resolve to $0/$0
        for m in [
            "gpt-astra-latest",
            "gpt-luna-latest",
            "gpt-mini-latest",
            "gpt-sol-latest",
            "gpt-terra-latest",
            "container",
            "gpt-realtime-translate",
            "gpt-realtime-whisper",
            "tts-1",
            "sora-2",
            "gpt-image-1",
            "gpt-image-2",
        ] {
            let resolved = cat.resolve(m);
            assert!(
                resolved.input_cost_per_token > Decimal::ZERO
                    && resolved.output_cost_per_token > Decimal::ZERO,
                "model {m} resolved to zero input or output: {resolved:?}"
            );
            assert_eq!(resolved.model, m);
        }

        // R2-188: All 12 embedded fine-tuned `ft:*` families match with `:` delimiter
        let default_card = ModelPriceCard::default();
        let ft_families = [
            "ft:gpt-3.5-turbo",
            "ft:gpt-3.5-turbo-0125",
            "ft:gpt-3.5-turbo-0613",
            "ft:gpt-3.5-turbo-1106",
            "ft:gpt-4-0613",
            "ft:gpt-4.1-2025-04-14",
            "ft:gpt-4.1-mini-2025-04-14",
            "ft:gpt-4.1-nano-2025-04-14",
            "ft:gpt-4o-2024-08-06",
            "ft:gpt-4o-2024-11-20",
            "ft:gpt-4o-mini-2024-07-18",
            "ft:o4-mini-2025-04-16",
        ];
        for base in ft_families {
            let exact = cat.resolve(base);
            let instance = format!("{base}:acme:custom-job:id999");
            let resolved = cat.resolve(&instance);
            assert_eq!(resolved.model, instance);
            assert_eq!(resolved.input_cost_per_token, exact.input_cost_per_token, "base={base}");
            assert_eq!(resolved.output_cost_per_token, exact.output_cost_per_token, "base={base}");
            // Verify ft:gpt-4-0613 does NOT fall back to default $2.50/$10.00
            if base == "ft:gpt-4-0613" {
                assert_ne!(resolved.input_cost_per_token, default_card.input_cost_per_token);
            }
        }
        // ft:* with `-latest` suffix also resolves via version suffix rule
        let ft_latest = cat.resolve("ft:gpt-3.5-turbo-latest");
        assert_eq!(
            ft_latest.input_cost_per_token,
            cat.resolve("ft:gpt-3.5-turbo").input_cost_per_token
        );
        // Longest prefix match wins (`ft:gpt-3.5-turbo-0125` beats `ft:gpt-3.5-turbo`)
        let ft_0125 = cat.resolve("ft:gpt-3.5-turbo-0125:org:tag:1");
        assert_eq!(
            ft_0125.input_cost_per_token,
            cat.resolve("ft:gpt-3.5-turbo-0125").input_cost_per_token
        );
    }

    #[test]
    fn test_resolve_normalization_unknown_and_variant_isolation() {
        let cat = PricingCatalog::load_embedded();
        let def = ModelPriceCard::default();

        // Case-insensitive + whitespace + openai/ prefix stripping; preserves original model name
        let c1 = cat.resolve("  OpenAI/GPT-5.4-LATEST  ");
        let base_54 = cat.resolve("gpt-5.4");
        assert_eq!(c1.model, "  OpenAI/GPT-5.4-LATEST  ");
        assert_eq!(c1.input_cost_per_token, base_54.input_cost_per_token);
        assert_eq!(c1.long_context_threshold, Some(272_000));

        // Variant isolation: gpt-5.4-codex-mini must NOT match gpt-5.4
        let c_mini = cat.resolve("gpt-5.4-codex-mini");
        assert_ne!(c_mini.input_cost_per_token, base_54.input_cost_per_token);

        // Unknown / empty / whitespace models fall back to safe default card
        for unknown in ["", "   ", "totally-unknown-model-xyz", "gpt-4o-nonexistent-variant"] {
            let r = cat.resolve(unknown);
            assert_eq!(r.model, unknown);
            assert_eq!(r.input_cost_per_token, def.input_cost_per_token);
            assert_eq!(r.output_cost_per_token, def.output_cost_per_token);
            assert_eq!(r.long_context_threshold, None);
        }
        // Unknown model in tiered family still gets 272k default threshold
        let unk_g6 = cat.resolve("gpt-6.9-experimental");
        assert_eq!(unk_g6.input_cost_per_token, def.input_cost_per_token);
        assert_eq!(unk_g6.long_context_threshold, Some(272_000));

        // list_for_models preserves order and resolves each
        let listed = cat.list_for_models(&["gpt-5.4".into(), "unknown-m".into()]);
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].model, "gpt-5.4");
        assert_eq!(listed[1].model, "unknown-m");
        assert_eq!(listed[1].input_cost_per_token, def.input_cost_per_token);
    }

    #[test]
    fn test_db_overrides_baseline_caps_zero_skip_and_group_overrides() {
        let cat = PricingCatalog::load_embedded();
        let orig = cat.resolve("gpt-5.4");

        // DB override omitting max_input/output preserves baseline caps; custom caps override them
        let mut ov1 = ModelPriceCard {
            model: "  GPT-5.4 ".into(),
            input_cost_per_token: Decimal::new(777, 8),
            output_cost_per_token: Decimal::new(888, 8),
            max_input_tokens: None,
            max_output_tokens: None,
            ..ModelPriceCard::default()
        };
        let ov_zero = ModelPriceCard {
            model: "zero-override-model".into(),
            input_cost_per_token: Decimal::ZERO,
            output_cost_per_token: Decimal::ZERO,
            ..ModelPriceCard::default()
        };
        let ov_custom = ModelPriceCard {
            model: "custom-model".into(),
            input_cost_per_token: Decimal::new(111, 8),
            output_cost_per_token: Decimal::new(222, 8),
            max_input_tokens: Some(123_456),
            max_output_tokens: Some(65_432),
            ..ModelPriceCard::default()
        };
        cat.apply_db_overrides(vec![ov1.clone(), ov_zero, ov_custom]);

        let r54 = cat.resolve("gpt-5.4");
        assert_eq!(r54.input_cost_per_token, Decimal::new(777, 8));
        assert_eq!(r54.max_input_tokens, orig.max_input_tokens);
        assert_eq!(r54.max_output_tokens, orig.max_output_tokens);

        // Zero-price DB override is safely skipped during resolve (exact + prefix)
        let r_zero = cat.resolve("zero-override-model");
        assert_eq!(r_zero.input_cost_per_token, ModelPriceCard::default().input_cost_per_token);
        let r_zero_dated = cat.resolve("zero-override-model-2026-01-01");
        assert_eq!(r_zero_dated.input_cost_per_token, ModelPriceCard::default().input_cost_per_token);

        let r_custom = cat.resolve("custom-model");
        assert_eq!(r_custom.max_input_tokens, Some(123_456));
        assert_eq!(r_custom.max_output_tokens, Some(65_432));

        // Explicit non-None caps on existing model override baseline
        ov1.max_input_tokens = Some(999_000);
        ov1.max_output_tokens = Some(111_000);
        cat.apply_db_overrides(vec![ov1]);
        let r54_caps = cat.resolve("gpt-5.4");
        assert_eq!(r54_caps.max_input_tokens, Some(999_000));
        assert_eq!(r54_caps.max_output_tokens, Some(111_000));
        // Previously added custom-model is gone after rebuild from baseline
        assert_eq!(
            cat.resolve("custom-model").input_cost_per_token,
            ModelPriceCard::default().input_cost_per_token
        );

        // Group overrides (R2-065): non-object, exact key, normalized lowercase key, string/f64, negative rejected
        cat.apply_db_overrides(vec![]);
        let no_ov = cat.resolve_with_group_overrides("gpt-5.4", &serde_json::json!(null));
        assert_eq!(no_ov.input_cost_per_token, orig.input_cost_per_token);
        let arr_ov = cat.resolve_with_group_overrides("gpt-5.4", &serde_json::json!([1, 2]));
        assert_eq!(arr_ov.input_cost_per_token, orig.input_cost_per_token);
        let miss_ov = cat.resolve_with_group_overrides("gpt-5.4", &serde_json::json!({"other": {}}));
        assert_eq!(miss_ov.input_cost_per_token, orig.input_cost_per_token);

        let group_json = serde_json::json!({
            "GPT-5.4": {
                "input_cost_per_token": "0.00000123",
                "output_cost_per_token": 0.00000456,
                "cache_read_cost_per_token": "0",
                "cache_creation_cost_per_token": -0.5
            },
            "gpt-5.2": {
                "input_cost_per_token": "not-a-decimal",
                "output_cost_per_token": true,
                "cache_creation_cost_per_token": "0.00000789"
            }
        });
        let g54 = cat.resolve_with_group_overrides("GPT-5.4", &group_json);
        assert_eq!(g54.input_cost_per_token, Decimal::new(123, 8));
        assert_eq!(g54.output_cost_per_token, Decimal::new(456, 8));
        assert_eq!(g54.cache_read_cost_per_token, Decimal::ZERO);
        // Negative override ignored -> keeps original
        assert_eq!(g54.cache_creation_cost_per_token, orig.cache_creation_cost_per_token);

        // Normalized lowercase fallback when caller passes uppercase
        let orig52 = cat.resolve("gpt-5.2");
        let g52 = cat.resolve_with_group_overrides("  GPT-5.2 ", &group_json);
        assert_eq!(g52.input_cost_per_token, orig52.input_cost_per_token);
        assert_eq!(g52.output_cost_per_token, orig52.output_cost_per_token);
        assert_eq!(g52.cache_creation_cost_per_token, Decimal::new(789, 8));
    }
}
