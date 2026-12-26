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

    fn utc(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s)
            .unwrap()
            .with_timezone(&Utc)
    }

    fn fixed_card() -> ModelPriceCard {
        ModelPriceCard {
            model: "test-model".into(),
            input_cost_per_token: Decimal::new(200, 8),          // $2.00 / 1M
            output_cost_per_token: Decimal::new(800, 8),         // $8.00 / 1M
            cache_read_cost_per_token: Decimal::new(50, 8),      // $0.50 / 1M
            cache_creation_cost_per_token: Decimal::new(250, 8), // $2.50 / 1M
            long_context_threshold: Some(272_000),
            long_context_input_multiplier: Decimal::new(20, 1),  // 2.0x
            long_context_output_multiplier: Decimal::new(15, 1), // 1.5x
            priority_multiplier: Decimal::new(20, 1),            // 2.0x
            ultrafast_multiplier: Decimal::new(40, 1),           // 4.0x
            flex_multiplier: Decimal::new(5, 1),                 // 0.5x
            max_input_tokens: Some(400_000),
            max_output_tokens: Some(128_000),
        }
    }

    struct SplitMix64(u64);
    impl SplitMix64 {
        fn next_u64(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        }
    }

    #[test]
    fn test_token_usage_total_and_saturation() {
        assert_eq!(TokenUsage::default().total_tokens(), 0);
        let u = TokenUsage {
            input_tokens: 100,
            output_tokens: 200,
            cache_read_tokens: 300,
            cache_creation_tokens: 400,
        };
        assert_eq!(u.total_tokens(), 1000);

        let sat = TokenUsage {
            input_tokens: i64::MAX,
            output_tokens: 10,
            cache_read_tokens: i64::MAX,
            cache_creation_tokens: 5,
        };
        assert_eq!(sat.total_tokens(), i64::MAX);

        let neg = TokenUsage {
            input_tokens: i64::MIN,
            output_tokens: -1,
            cache_read_tokens: 0,
            cache_creation_tokens: 0,
        };
        assert_eq!(neg.total_tokens(), i64::MIN);
    }

    #[test]
    fn test_round8_midpoint_away_from_zero_and_safe_ops() {
        // F-075: MidpointAwayFromZero rounds both 0.5e-8 and 1.5e-8 away from zero
        assert_eq!(round8(Decimal::new(5, 9)), Decimal::new(1, 8));
        assert_eq!(round8(Decimal::new(15, 9)), Decimal::new(2, 8));
        assert_eq!(round8(Decimal::new(25, 9)), Decimal::new(3, 8));

        let cap = Decimal::from(100);
        assert_eq!(safe_mul(Decimal::from(5), Decimal::from(6), cap), Decimal::from(30));
        assert_eq!(safe_mul(Decimal::from(50), Decimal::from(6), cap), cap);
        assert_eq!(safe_mul(Decimal::from(-5), Decimal::from(6), cap), Decimal::ZERO);
        assert_eq!(safe_mul(Decimal::MAX, Decimal::MAX, cap), cap);

        assert_eq!(safe_add(Decimal::from(40), Decimal::from(50), cap), Decimal::from(90));
        assert_eq!(safe_add(Decimal::from(80), Decimal::from(50), cap), cap);
        assert_eq!(safe_add(Decimal::from(-10), Decimal::from(5), cap), Decimal::ZERO);
        assert_eq!(safe_add(Decimal::MAX, Decimal::ONE, cap), cap);
    }

    #[test]
    fn test_evaluate_peak_multiplier_all_branches() {
        let tz: Tz = "Asia/Shanghai".parse().unwrap();
        let mut g = sample_group();
        g.peak_rate_multiplier = Decimal::new(15, 1); // 1.5x

        // Disabled -> 1.0
        g.peak_rate_enabled = false;
        g.peak_start = Some("09:00".into());
        g.peak_end = Some("18:00".into());
        assert_eq!(
            evaluate_peak_multiplier(&g, utc("2026-12-25T04:00:00Z"), tz),
            Decimal::ONE
        );

        // Enabled but missing start or end -> 1.0
        g.peak_rate_enabled = true;
        g.peak_start = None;
        assert_eq!(
            evaluate_peak_multiplier(&g, utc("2026-12-25T04:00:00Z"), tz),
            Decimal::ONE
        );
        g.peak_start = Some("09:00".into());
        g.peak_end = None;
        assert_eq!(
            evaluate_peak_multiplier(&g, utc("2026-12-25T04:00:00Z"), tz),
            Decimal::ONE
        );

        // Invalid time strings -> 1.0
        g.peak_start = Some("25:99".into());
        g.peak_end = Some("18:00".into());
        assert_eq!(
            evaluate_peak_multiplier(&g, utc("2026-12-25T04:00:00Z"), tz),
            Decimal::ONE
        );
        g.peak_start = Some("09:00".into());
        g.peak_end = Some("invalid".into());
        assert_eq!(
            evaluate_peak_multiplier(&g, utc("2026-12-25T04:00:00Z"), tz),
            Decimal::ONE
        );

        // R2-262: start == end is treated as empty/inactive window -> 1.0
        g.peak_start = Some("12:00".into());
        g.peak_end = Some("12:00".into());
        assert_eq!(
            evaluate_peak_multiplier(&g, utc("2026-12-25T04:00:00Z"), tz),
            Decimal::ONE
        );

        // Daytime window [09:00, 18:00) in Asia/Shanghai (+08:00)
        g.peak_start = Some("09:00".into());
        g.peak_end = Some("18:00".into());
        // 08:59:59 CST = 00:59:59Z -> outside
        assert_eq!(
            evaluate_peak_multiplier(&g, utc("2026-12-25T00:59:59Z"), tz),
            Decimal::ONE
        );
        // 09:00:00 CST = 01:00:00Z -> inclusive start
        assert_eq!(
            evaluate_peak_multiplier(&g, utc("2026-12-25T01:00:00Z"), tz),
            Decimal::new(15, 1)
        );
        // 17:59:59 CST = 09:59:59Z -> inside
        assert_eq!(
            evaluate_peak_multiplier(&g, utc("2026-12-25T09:59:59Z"), tz),
            Decimal::new(15, 1)
        );
        // 18:00:00 CST = 10:00:00Z -> exclusive end
        assert_eq!(
            evaluate_peak_multiplier(&g, utc("2026-12-25T10:00:00Z"), tz),
            Decimal::ONE
        );

        // Overnight wrap window [22:00, 06:00) in Asia/Shanghai (+08:00)
        g.peak_start = Some("22:00".into());
        g.peak_end = Some("06:00".into());
        // 21:59:59 CST = 13:59:59Z -> outside
        assert_eq!(
            evaluate_peak_multiplier(&g, utc("2026-12-25T13:59:59Z"), tz),
            Decimal::ONE
        );
        // 22:00:00 CST = 14:00:00Z -> inside
        assert_eq!(
            evaluate_peak_multiplier(&g, utc("2026-12-25T14:00:00Z"), tz),
            Decimal::new(15, 1)
        );
        // 00:00:00 CST = 16:00:00Z -> inside
        assert_eq!(
            evaluate_peak_multiplier(&g, utc("2026-12-25T16:00:00Z"), tz),
            Decimal::new(15, 1)
        );
        // 05:59:59 CST = 21:59:59Z -> inside
        assert_eq!(
            evaluate_peak_multiplier(&g, utc("2026-12-25T21:59:59Z"), tz),
            Decimal::new(15, 1)
        );
        // 06:00:00 CST = 22:00:00Z -> outside
        assert_eq!(
            evaluate_peak_multiplier(&g, utc("2026-12-25T22:00:00Z"), tz),
            Decimal::ONE
        );

        // Non-positive multiplier while inside peak window -> 1.0
        g.peak_rate_multiplier = Decimal::ZERO;
        assert_eq!(
            evaluate_peak_multiplier(&g, utc("2026-12-25T16:00:00Z"), tz),
            Decimal::ONE
        );
        g.peak_rate_multiplier = Decimal::new(-2, 0);
        assert_eq!(
            evaluate_peak_multiplier(&g, utc("2026-12-25T16:00:00Z"), tz),
            Decimal::ONE
        );
    }

    #[test]
    fn test_calculate_token_cost_mcdc_exact_math_and_tiers() {
        let tz: Tz = "Asia/Shanghai".parse().unwrap();
        let card = fixed_card();
        let mut group = sample_group();
        group.rate_multiplier = Decimal::new(125, 2); // 1.25x
        group.peak_rate_enabled = true;
        group.peak_start = Some("09:00".into());
        group.peak_end = Some("18:00".into());
        group.peak_rate_multiplier = Decimal::new(12, 1); // 1.2x -> effective = 1.5000x
        let in_peak_at = utc("2026-12-25T04:00:00Z"); // 12:00 CST

        // Exact base calculation with all 4 token buckets below threshold (272_000 inclusive -> no LC)
        let usage_at_boundary = TokenUsage {
            input_tokens: 100_000,
            output_tokens: 10_000,
            cache_read_tokens: 100_000,
            cache_creation_tokens: 72_000, // sum = 272_000 == threshold -> false
        };
        let b = calculate_token_cost(
            &card,
            &usage_at_boundary,
            &group,
            Decimal::new(8, 1), // account 0.8x
            true,
            None,
            in_peak_at,
            tz,
        );
        assert!(!b.long_context_applied);
        // input: 0.20, output: 0.08, cache_read: 0.05, cache_creation: 0.18 => total = 0.51
        assert_eq!(b.input_cost, Decimal::new(20, 2));
        assert_eq!(b.output_cost, Decimal::new(8, 2));
        assert_eq!(b.cache_read_cost, Decimal::new(5, 2));
        assert_eq!(b.cache_creation_cost, Decimal::new(18, 2));
        assert_eq!(b.total_cost, Decimal::new(51, 2));
        assert_eq!(b.peak_multiplier_applied, Decimal::new(12, 1));
        assert_eq!(b.effective_multiplier, Decimal::new(15000, 4));
        assert_eq!(b.actual_cost, Decimal::new(765, 3)); // 0.51 * 1.5 = 0.765
        assert_eq!(b.account_cost, Decimal::new(408, 3)); // 0.51 * 0.8 = 0.408

        // Crossing threshold by +1 via cache_creation triggers long context (2.0x input-like, 1.5x output)
        let usage_over = TokenUsage {
            cache_creation_tokens: 72_001,
            ..usage_at_boundary
        };
        let b_lc = calculate_token_cost(&card, &usage_over, &group, Decimal::ONE, true, None, in_peak_at, tz);
        assert!(b_lc.long_context_applied);
        assert_eq!(b_lc.input_cost, Decimal::new(40, 2)); // 0.20 * 2.0
        assert_eq!(b_lc.output_cost, Decimal::new(12, 2)); // 0.08 * 1.5
        assert_eq!(b_lc.cache_read_cost, Decimal::new(10, 2)); // 0.05 * 2.0

        // MC/DC: group.long_context_pricing_enabled=false disables LC
        let mut g_no_lc = group.clone();
        g_no_lc.long_context_pricing_enabled = false;
        assert!(
            !calculate_token_cost(&card, &usage_over, &g_no_lc, Decimal::ONE, true, None, in_peak_at, tz)
                .long_context_applied
        );
        // MC/DC: account_long_context_enabled=false disables LC
        assert!(
            !calculate_token_cost(&card, &usage_over, &group, Decimal::ONE, false, None, in_peak_at, tz)
                .long_context_applied
        );
        // MC/DC: card.long_context_threshold=None disables LC
        let mut card_no_thr = card.clone();
        card_no_thr.long_context_threshold = None;
        assert!(
            !calculate_token_cost(&card_no_thr, &usage_over, &group, Decimal::ONE, true, None, in_peak_at, tz)
                .long_context_applied
        );

        // Service tiers (case-insensitive) + free_openai_fast flag
        let base_u = TokenUsage {
            input_tokens: 1_000_000,
            output_tokens: 0,
            cache_read_tokens: 0,
            cache_creation_tokens: 0,
        };
        let mut g_plain = sample_group();
        g_plain.long_context_pricing_enabled = false;

        let c_default = calculate_token_cost(&card, &base_u, &g_plain, Decimal::ONE, false, None, in_peak_at, tz);
        let c_unknown = calculate_token_cost(&card, &base_u, &g_plain, Decimal::ONE, false, Some("custom"), in_peak_at, tz);
        let c_prio = calculate_token_cost(&card, &base_u, &g_plain, Decimal::ONE, false, Some("PRIORITY"), in_peak_at, tz);
        let c_fast = calculate_token_cost(&card, &base_u, &g_plain, Decimal::ONE, false, Some("Fast"), in_peak_at, tz);
        let c_ultra = calculate_token_cost(&card, &base_u, &g_plain, Decimal::ONE, false, Some("UltraFast"), in_peak_at, tz);
        let c_flex = calculate_token_cost(&card, &base_u, &g_plain, Decimal::ONE, false, Some("FLEX"), in_peak_at, tz);

        assert_eq!(c_default.total_cost, Decimal::from(2));
        assert_eq!(c_unknown.total_cost, Decimal::from(2));
        assert_eq!(c_prio.total_cost, Decimal::from(4));
        assert_eq!(c_fast.total_cost, Decimal::from(4));
        assert_eq!(c_ultra.total_cost, Decimal::from(8));
        assert_eq!(c_flex.total_cost, Decimal::from(1));

        // free_openai_fast=true suppresses priority/fast surcharge (1.0x), but NOT ultrafast
        g_plain.free_openai_fast = true;
        let c_free_prio = calculate_token_cost(&card, &base_u, &g_plain, Decimal::ONE, false, Some("priority"), in_peak_at, tz);
        let c_free_fast = calculate_token_cost(&card, &base_u, &g_plain, Decimal::ONE, false, Some("fast"), in_peak_at, tz);
        let c_still_ultra = calculate_token_cost(&card, &base_u, &g_plain, Decimal::ONE, false, Some("ultrafast"), in_peak_at, tz);
        assert_eq!(c_free_prio.total_cost, Decimal::from(2));
        assert_eq!(c_free_fast.total_cost, Decimal::from(2));
        assert_eq!(c_still_ultra.total_cost, Decimal::from(8));
    }

    #[test]
    fn test_calculate_token_cost_negative_zero_and_extreme_overflow_safety() {
        let tz: Tz = "UTC".parse().unwrap();
        let now = utc("2026-12-25T12:00:00Z");

        // Negative tokens, negative unit prices, negative multipliers -> strictly clamped to 0
        let mut neg_card = fixed_card();
        neg_card.input_cost_per_token = Decimal::from(-10);
        neg_card.output_cost_per_token = Decimal::from(-10);
        neg_card.cache_read_cost_per_token = Decimal::from(-10);
        neg_card.cache_creation_cost_per_token = Decimal::from(-10);
        neg_card.priority_multiplier = Decimal::from(-2);
        let mut neg_group = sample_group();
        neg_group.rate_multiplier = Decimal::from(-5);

        let b_neg = calculate_token_cost(
            &neg_card,
            &TokenUsage {
                input_tokens: -100,
                output_tokens: -200,
                cache_read_tokens: -300,
                cache_creation_tokens: -400,
            },
            &neg_group,
            Decimal::from(-3),
            true,
            Some("priority"),
            now,
            tz,
        );
        assert_eq!(b_neg.input_cost, Decimal::ZERO);
        assert_eq!(b_neg.output_cost, Decimal::ZERO);
        assert_eq!(b_neg.total_cost, Decimal::ZERO);
        assert_eq!(b_neg.actual_cost, Decimal::ZERO);
        assert_eq!(b_neg.account_cost, Decimal::ZERO);
        assert_eq!(b_neg.effective_multiplier, Decimal::ZERO);

        // R2-069: Extreme i64::MAX tokens + Decimal::MAX prices & multipliers never panic and respect PG NUMERIC caps
        let mut huge_card = fixed_card();
        huge_card.input_cost_per_token = Decimal::MAX;
        huge_card.output_cost_per_token = Decimal::MAX;
        huge_card.cache_read_cost_per_token = Decimal::MAX;
        huge_card.cache_creation_cost_per_token = Decimal::MAX;
        huge_card.long_context_input_multiplier = Decimal::MAX;
        huge_card.long_context_output_multiplier = Decimal::MAX;
        huge_card.ultrafast_multiplier = Decimal::MAX;

        let mut huge_group = sample_group();
        huge_group.rate_multiplier = Decimal::MAX;
        huge_group.peak_rate_enabled = true;
        huge_group.peak_start = Some("00:00".into());
        huge_group.peak_end = Some("23:59".into());
        huge_group.peak_rate_multiplier = Decimal::MAX;

        let b_max = calculate_token_cost(
            &huge_card,
            &TokenUsage {
                input_tokens: i64::MAX,
                output_tokens: i64::MAX,
                cache_read_tokens: i64::MAX,
                cache_creation_tokens: i64::MAX,
            },
            &huge_group,
            Decimal::MAX,
            true,
            Some("ultrafast"),
            now,
            tz,
        );
        let max_usd = Decimal::from(crate::validation::MAX_QUOTA_LIMIT_USD);
        let max_mult = Decimal::new(9_999_999_999, 4);
        assert!(b_max.long_context_applied);
        assert_eq!(b_max.total_cost, max_usd);
        assert_eq!(b_max.actual_cost, max_usd);
        assert_eq!(b_max.account_cost, max_usd);
        assert_eq!(b_max.effective_multiplier, max_mult);
        assert_eq!(b_max.peak_multiplier_applied, max_mult);
    }

    #[test]
    fn test_calculate_token_cost_deterministic_fuzz_invariants() {
        let mut rng = SplitMix64(0xB111_1460_0000_0001);
        let tz: Tz = "Asia/Shanghai".parse().unwrap();
        let tiers = [None, Some("priority"), Some("fast"), Some("ultrafast"), Some("flex"), Some("other")];
        let max_usd = Decimal::from(crate::validation::MAX_QUOTA_LIMIT_USD);
        let max_mult = Decimal::new(9_999_999_999, 4);

        for _ in 0..2_000 {
            let mut card = fixed_card();
            card.input_cost_per_token = Decimal::new((rng.next_u64() % 100_000) as i64 - 500, 8);
            card.output_cost_per_token = Decimal::new((rng.next_u64() % 200_000) as i64 - 500, 8);
            card.long_context_threshold = if rng.next_u64() % 2 == 0 { Some(272_000) } else { None };

            let mut group = sample_group();
            group.long_context_pricing_enabled = rng.next_u64() % 2 == 0;
            group.free_openai_fast = rng.next_u64() % 2 == 0;
            group.rate_multiplier = Decimal::new((rng.next_u64() % 50_000) as i64 - 100, 3);
            group.peak_rate_enabled = rng.next_u64() % 2 == 0;
            group.peak_start = Some("08:00".into());
            group.peak_end = Some("20:00".into());
            group.peak_rate_multiplier = Decimal::new((rng.next_u64() % 500) as i64, 2);

            let usage = TokenUsage {
                input_tokens: (rng.next_u64() % 1_000_000) as i64 - 100,
                output_tokens: (rng.next_u64() % 500_000) as i64 - 100,
                cache_read_tokens: (rng.next_u64() % 500_000) as i64 - 100,
                cache_creation_tokens: (rng.next_u64() % 500_000) as i64 - 100,
            };
            let tier = tiers[(rng.next_u64() as usize) % tiers.len()];
            let acc_mult = Decimal::new((rng.next_u64() % 10_000) as i64 - 100, 3);
            let ts = DateTime::from_timestamp((rng.next_u64() % 86_400) as i64 + 1_766_620_800, 0).unwrap();

            let res = calculate_token_cost(
                &card,
                &usage,
                &group,
                acc_mult,
                rng.next_u64() % 2 == 0,
                tier,
                ts,
                tz,
            );
            assert!(res.input_cost >= Decimal::ZERO && res.input_cost <= max_usd);
            assert!(res.output_cost >= Decimal::ZERO && res.output_cost <= max_usd);
            assert!(res.cache_read_cost >= Decimal::ZERO && res.cache_read_cost <= max_usd);
            assert!(res.cache_creation_cost >= Decimal::ZERO && res.cache_creation_cost <= max_usd);
            assert!(res.total_cost >= Decimal::ZERO && res.total_cost <= max_usd);
            assert!(res.actual_cost >= Decimal::ZERO && res.actual_cost <= max_usd);
            assert!(res.account_cost >= Decimal::ZERO && res.account_cost <= max_usd);
            assert!(res.effective_multiplier >= Decimal::ZERO && res.effective_multiplier <= max_mult);
            assert_eq!(
                res.actual_cost,
                round8(safe_mul(res.total_cost, res.effective_multiplier, max_usd))
            );
        }
    }
}
