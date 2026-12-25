use chrono::{DateTime, NaiveTime, Utc};
use chrono_tz::Tz;
use rust_decimal::Decimal;
use rust_decimal::RoundingStrategy;
use serde::{Deserialize, Serialize};

use crate::domain::GroupSnapshot;
use crate::pricing::ModelPriceCard;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TokenUsage {
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_creation_tokens: i64,
}

impl TokenUsage {
    pub fn total_tokens(&self) -> i64 {
        self.input_tokens
            .saturating_add(self.output_tokens)
            .saturating_add(self.cache_read_tokens)
            .saturating_add(self.cache_creation_tokens)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CostBreakdown {
    pub input_cost: Decimal,
    pub output_cost: Decimal,
    pub cache_read_cost: Decimal,
    pub cache_creation_cost: Decimal,
    pub total_cost: Decimal,
    pub actual_cost: Decimal,
    pub account_cost: Decimal,
    pub effective_multiplier: Decimal,
    pub peak_multiplier_applied: Decimal,
    pub long_context_applied: bool,
}

fn round8(d: Decimal) -> Decimal {
    d.round_dp_with_strategy(8, RoundingStrategy::MidpointAwayFromZero)
}

/// Safe checked multiplication saturating at `MAX_SAFE_COST` to prevent 96-bit Decimal panic or PG NUMERIC overflow (R2-069).
fn safe_mul(a: Decimal, b: Decimal, cap: Decimal) -> Decimal {
    a.checked_mul(b)
        .map(|v| v.min(cap).max(Decimal::ZERO))
        .unwrap_or(cap)
}

fn safe_add(a: Decimal, b: Decimal, cap: Decimal) -> Decimal {
    a.checked_add(b)
        .map(|v| v.min(cap).max(Decimal::ZERO))
        .unwrap_or(cap)
}

/// Evaluate peak-rate multiplier for the given timestamp in business timezone.
pub fn evaluate_peak_multiplier(group: &GroupSnapshot, at: DateTime<Utc>, tz: Tz) -> Decimal {
    if !group.peak_rate_enabled {
        return Decimal::ONE;
    }
    let (Some(start_str), Some(end_str)) = (&group.peak_start, &group.peak_end) else {
        return Decimal::ONE;
    };
    let (Ok(start), Ok(end)) = (
        NaiveTime::parse_from_str(start_str, "%H:%M"),
        NaiveTime::parse_from_str(end_str, "%H:%M"),
    ) else {
        return Decimal::ONE;
    };
    // R2-262: Equal start and end represents an empty/invalid window; treat as inactive (1.0x).
    if start == end {
        return Decimal::ONE;
    }
    let now_local = at.with_timezone(&tz).time();
    let in_peak = if start < end {
        now_local >= start && now_local < end
    } else {
        now_local >= start || now_local < end
    };
    if in_peak && group.peak_rate_multiplier > Decimal::ZERO {
        group.peak_rate_multiplier
    } else {
        Decimal::ONE
    }
}

/// Calculate exact USD cost breakdown (quantized to 8 decimal places matching PG NUMERIC(20,8)).
#[allow(clippy::too_many_arguments)]
pub fn calculate_token_cost(
    card: &ModelPriceCard,
    usage: &TokenUsage,
    group: &GroupSnapshot,
    account_rate_multiplier: Decimal,
    account_long_context_enabled: bool,
    service_tier: Option<&str>,
    pricing_at: DateTime<Utc>,
    tz: Tz,
) -> CostBreakdown {
    let total_input_context = usage
        .input_tokens
        .saturating_add(usage.cache_read_tokens)
        .saturating_add(usage.cache_creation_tokens);

    let long_context_applied = group.long_context_pricing_enabled
        && account_long_context_enabled
        && card
            .long_context_threshold
            .map(|thr| total_input_context > thr)
            .unwrap_or(false);

    let (lc_in_mult, lc_out_mult) = if long_context_applied {
        (
            card.long_context_input_multiplier,
            card.long_context_output_multiplier,
        )
    } else {
        (Decimal::ONE, Decimal::ONE)
    };

    let tier_mult = match service_tier.map(|s| s.to_ascii_lowercase()).as_deref() {
        Some("priority") | Some("fast") => {
            if group.free_openai_fast {
                Decimal::ONE
            } else {
                card.priority_multiplier
            }
        }
        Some("ultrafast") => card.ultrafast_multiplier,
        Some("flex") => card.flex_multiplier,
        _ => Decimal::ONE,
    };

    // Cap USD costs at MAX_QUOTA_LIMIT_USD (10^7) and effective_multiplier at NUMERIC(10,4) safe max (999_999.9999) (R2-069).
    let max_usd = Decimal::from(crate::validation::MAX_QUOTA_LIMIT_USD);
    let max_rate_mult = Decimal::new(9_999_999_999, 4); // 999999.9999 fits NUMERIC(10,4)

    let input_cost = round8(safe_mul(
        safe_mul(
            safe_mul(Decimal::from(usage.input_tokens.max(0)), card.input_cost_per_token.max(Decimal::ZERO), max_usd),
            lc_in_mult.max(Decimal::ZERO),
            max_usd,
        ),
        tier_mult.max(Decimal::ZERO),
        max_usd,
    ));
    let output_cost = round8(safe_mul(
        safe_mul(
            safe_mul(Decimal::from(usage.output_tokens.max(0)), card.output_cost_per_token.max(Decimal::ZERO), max_usd),
            lc_out_mult.max(Decimal::ZERO),
            max_usd,
        ),
        tier_mult.max(Decimal::ZERO),
        max_usd,
    ));
    let cache_read_cost = round8(safe_mul(
        safe_mul(
            safe_mul(Decimal::from(usage.cache_read_tokens.max(0)), card.cache_read_cost_per_token.max(Decimal::ZERO), max_usd),
            lc_in_mult.max(Decimal::ZERO),
            max_usd,
        ),
        tier_mult.max(Decimal::ZERO),
        max_usd,
    ));
    let cache_creation_cost = round8(safe_mul(
        safe_mul(
            safe_mul(Decimal::from(usage.cache_creation_tokens.max(0)), card.cache_creation_cost_per_token.max(Decimal::ZERO), max_usd),
            lc_in_mult.max(Decimal::ZERO),
            max_usd,
        ),
        tier_mult.max(Decimal::ZERO),
        max_usd,
    ));

    let total_cost = round8(safe_add(
        safe_add(input_cost, output_cost, max_usd),
        safe_add(cache_read_cost, cache_creation_cost, max_usd),
        max_usd,
    ));
    let peak_multiplier_applied = evaluate_peak_multiplier(group, pricing_at, tz)
        .max(Decimal::ZERO)
        .min(max_rate_mult);
    let safe_group_mult = group.rate_multiplier.max(Decimal::ZERO).min(max_rate_mult);
    let safe_account_mult = account_rate_multiplier.max(Decimal::ZERO).min(max_rate_mult);
    let effective_multiplier = safe_mul(safe_group_mult, peak_multiplier_applied, max_rate_mult)
        .round_dp_with_strategy(4, RoundingStrategy::MidpointAwayFromZero);
    let actual_cost = round8(safe_mul(total_cost, effective_multiplier, max_usd));
    let account_cost = round8(safe_mul(total_cost, safe_account_mult, max_usd));

    CostBreakdown {
        input_cost,
        output_cost,
        cache_read_cost,
        cache_creation_cost,
        total_cost,
        actual_cost,
        account_cost,
        effective_multiplier,
        peak_multiplier_applied,
        long_context_applied,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{CodexModelsManifestConfig, ModelAllowlist};
    use crate::pricing::PricingCatalog;

    fn sample_group() -> GroupSnapshot {
        GroupSnapshot {
            id: 1,
            name: "default".into(),
            status: "active".into(),
            rate_multiplier: Decimal::ONE,
            peak_rate_enabled: false,
            peak_start: None,
            peak_end: None,
            peak_rate_multiplier: Decimal::ONE,
            rpm_limit: None,
            long_context_pricing_enabled: true,
            model_allowlist: ModelAllowlist::default(),
            codex_models_manifest_config: CodexModelsManifestConfig::default(),
            model_pricing_overrides: serde_json::json!({}),
            allow_image_generation: false,
            image_price_1k: Decimal::new(4, 2),
            image_price_2k: Decimal::new(8, 2),
            image_price_4k: Decimal::new(16, 2),
            allow_alpha_search: false,
            web_search_price_per_call: Decimal::new(1, 2),
            allow_messages_dispatch: false,
            messages_dispatch_model_config: serde_json::json!({}),
            force_openai_fast: false,
            force_openai_ultrafast: false,
            free_openai_fast: false,
            max_reasoning_effort: None,
            max_reasoning_effort_over_limit: "downgrade".into(),
            reasoning_effort_mappings: serde_json::json!({}),
            require_oauth_only: false,
            policy_rev: 1,
        }
    }

    #[test]
    fn test_long_context_and_tier_cost() {
        let cat = PricingCatalog::load_embedded();
        let card = cat.resolve("gpt-6.3-astra");
        let group = sample_group();
        let tz: Tz = "Asia/Shanghai".parse().unwrap();

        let normal = calculate_token_cost(
            &card,
            &TokenUsage {
                input_tokens: 100_000,
                output_tokens: 10_000,
                cache_read_tokens: 0,
                cache_creation_tokens: 0,
            },
            &group,
            Decimal::ONE,
            true,
            None,
            Utc::now(),
            tz,
        );
        assert!(!normal.long_context_applied);
        assert!(normal.actual_cost > Decimal::ZERO);

        let lc = calculate_token_cost(
            &card,
            &TokenUsage {
                input_tokens: 300_000,
                output_tokens: 10_000,
                cache_read_tokens: 0,
                cache_creation_tokens: 0,
            },
            &group,
            Decimal::ONE,
            true,
            Some("priority"),
            Utc::now(),
            tz,
        );
        assert!(lc.long_context_applied);
        assert!(lc.actual_cost > normal.actual_cost * Decimal::from(4));
    }
}
