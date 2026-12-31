//! Pure, deterministic group quota planner algorithm (zero I/O, zero `AppError` dependency).
//!
//! Computes optimal uniform `1d` / `7d` user quota limits for a routing group to maximize
//! utilization of the bound OpenAI account pool based on the last `N` days of usage:
//! 1. Estimates pool 7d usable capacity in user-billing (`actual_cost`) USD from per-account
//!    7d-window raw costs & WHAM/Codex utilization percentages (with pause thresholds,
//!    active cross-group sharing, same-plan median imputation, and optional manual override).
//! 2. Solves the unified continuous monotonic elastic water-filling equation for 7d limits
//!    (`sum_u min(L, max(w_u, r_tilde_u * L)) = C_net_7d`) and the isomorphic daily equation
//!    coordinated with user burst ratios for 1d limits.
//! 3. Runs a two-stage counterfactual backtest (business-day 1d cap -> ISO natural-week 7d cap)
//!    against historical daily usage to compare historical, fair-share, and recommended utilization.

use chrono::{Datelike, Duration, NaiveDate};
use rust_decimal::prelude::{FromPrimitive, ToPrimitive};
use rust_decimal::{Decimal, RoundingStrategy};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};

use crate::validation::MAX_QUOTA_LIMIT_USD;

const STANDARD_7D_MINUTES: f64 = 7.0 * 24.0 * 60.0; // 10,080 minutes
const MIN_OBSERVED_7D_PERCENT: f64 = 5.0;
const RIGHT_CENSORED_THRESHOLD_RATIO: f64 = 0.85;
const DEFAULT_WORKDAY_RATIO: f64 = 0.25;
const MULTI_USER_GROUP_DAY_MIN: f64 = 0.20;
const MULTI_USER_GROUP_DAY_MAX: f64 = 0.35;
const MULTI_USER_1D_MAX_RATIO: f64 = 0.50;
const SINGLE_USER_1D_MAX_RATIO: f64 = 1.00;
const MIN_POSITIVE_RECOMMENDED_USD: f64 = 0.01;
const EPS: f64 = 1e-9;
const ROLLING_SENTINEL_DATE: NaiveDate = match NaiveDate::from_ymd_opt(1970, 1, 1) {
    Some(d) => d,
    None => unreachable!(),
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuotaPlannerStrategy {
    Conservative,
    Balanced,
    Aggressive,
}

impl QuotaPlannerStrategy {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "conservative" => Some(Self::Conservative),
            "balanced" => Some(Self::Balanced),
            "aggressive" => Some(Self::Aggressive),
            _ => None,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Conservative => "conservative",
            Self::Balanced => "balanced",
            Self::Aggressive => "aggressive",
        }
    }

    /// Returns `(default_target_utilization, wake_up_prior_alpha, max_oversubscription_k_max)`.
    pub fn defaults(&self) -> (f64, f64, f64) {
        match self {
            Self::Conservative => (0.85, 0.35, 2.0),
            Self::Balanced => (0.95, 0.15, 3.5),
            Self::Aggressive => (1.00, 0.05, 6.0),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WindowMode {
    FullDays,
    RollingFallback,
}

impl WindowMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::FullDays => "full_days",
            Self::RollingFallback => "rolling_fallback",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapacityEstimationSource {
    #[serde(rename = "observed_7d")]
    Observed7d,
    PlanMedian,
    Unestimated,
    InactiveExcluded,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfidenceLevel {
    High,
    Medium,
    Low,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountCapacityInput {
    pub account_id: i64,
    pub name: String,
    pub auth_type: String,
    pub plan_type: Option<String>,
    pub runtime_status: String,
    /// True iff runtime status is not Error/InactiveOrExpired/Paused and satisfies group `require_oauth_only`.
    pub healthy_for_group: bool,
    pub is_oauth_like: bool,
    pub usage_7d_percent: Option<f64>,
    /// True iff snapshot is within the active 7d reset window (`reset_at > now`, `window_start <= updated_at <= reset_at`)
    /// or (when `reset_at` is absent) fresher than `stale_snapshot_seconds`, with `raw_7d >= 5%`.
    pub snapshot_valid_for_estimation: bool,
    /// Account 7d window duration in minutes (default 10,080).
    pub window_minutes: i64,
    /// Account-wide raw `total_cost` within `[window_start, min(now_bucket_end, updated_at)]`.
    pub window_total_cost: Decimal,
    /// Effective auto-pause 7d threshold (0 = no auto-pause -> 100%).
    pub effective_pause_7d_threshold: f64,
    /// Share of this account attributed to the target group in `[0.0, 1.0]`.
    pub group_share: f64,
    pub codex_7d_reset_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GlobalPlanObservedSample {
    pub plan_type_norm: String,
    pub raw_100_capacity: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountCapacityBreakdown {
    pub account_id: i64,
    pub name: String,
    pub auth_type: String,
    pub plan_type: Option<String>,
    pub runtime_status: String,
    pub usage_7d_percent: Option<f64>,
    pub effective_pause_7d_threshold: f64,
    pub group_share: f64,
    pub window_total_cost: Decimal,
    pub estimated_raw_full_7d: Option<Decimal>,
    pub usable_capacity_7d: Decimal,
    pub estimation_source: CapacityEstimationSource,
    pub codex_7d_reset_at: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct UserDailyPoint {
    pub day: NaiveDate,
    pub cost: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserHistoryInput {
    pub user_id: i64,
    pub email: String,
    pub username: String,
    pub team_id: i64,
    pub team_name: String,
    pub quota_limit_1d: Option<Decimal>,
    pub quota_limit_7d: Option<Decimal>,
    pub quota_customized: bool,
    pub daily_costs: Vec<UserDailyPoint>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserSimulationItem {
    pub user_id: i64,
    pub email: String,
    pub username: String,
    pub team_id: i64,
    pub team_name: String,
    pub current_limit_1d: Option<Decimal>,
    pub current_limit_7d: Option<Decimal>,
    pub quota_customized: bool,
    pub included_in_allocation: bool,
    pub history_cost_nd: Decimal,
    pub equivalent_7d_cost: Decimal,
    pub active_days: usize,
    pub peak_daily_cost: Decimal,
    pub effective_weight_7d: f64,
    pub hit_current_1d_limit: bool,
    pub hit_current_7d_limit: bool,
    pub simulated_cost_nd: Decimal,
    pub would_be_capped: bool,
    pub delta_7d_direction: String,
}

#[derive(Debug, Clone)]
pub struct GroupQuotaPlanInput {
    pub lookback_days: i32,
    pub effective_lookback_days: i32,
    pub window_mode: WindowMode,
    pub complete_iso_weeks_in_window: usize,
    pub strategy: QuotaPlannerStrategy,
    pub target_utilization: f64,
    pub pool_capacity_7d_override: Option<Decimal>,
    pub skip_customized_users: bool,
    pub effective_group_multiplier: f64,
    pub accounts: Vec<AccountCapacityInput>,
    pub global_plan_samples: Vec<GlobalPlanObservedSample>,
    pub bound_users: Vec<UserHistoryInput>,
    pub admin_daily_costs: Vec<UserDailyPoint>,
    pub other_historical_cost: Decimal,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PoolCapacitySummary {
    pub estimated_capacity_7d: Decimal,
    pub effective_capacity_7d: Decimal,
    pub manual_override_used: bool,
    pub admin_background_7d: Decimal,
    pub admin_background_1d: Decimal,
    pub skipped_customized_background_7d: Decimal,
    pub skipped_customized_background_1d: Decimal,
    pub other_historical_7d: Decimal,
    pub net_allocatable_7d: Decimal,
    pub net_allocatable_1d: Decimal,
    pub total_accounts: usize,
    pub healthy_accounts: usize,
    pub observed_accounts: usize,
    pub median_imputed_accounts: usize,
    pub unestimated_accounts: usize,
    pub accounts: Vec<AccountCapacityBreakdown>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuotaRecommendationSummary {
    pub recommended_1d: Option<Decimal>,
    pub recommended_7d: Option<Decimal>,
    pub raw_1d: Option<Decimal>,
    pub raw_7d: Option<Decimal>,
    pub fair_share_1d: Option<Decimal>,
    pub fair_share_7d: Option<Decimal>,
    pub oversubscription_factor_7d: f64,
    pub effective_active_users_7d: f64,
    pub effective_active_users_1d: f64,
    pub daily_to_weekly_ratio: f64,
    pub confidence: ConfidenceLevel,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuotaSimulationSummary {
    pub bound_user_count: usize,
    pub target_user_count: usize,
    pub active_user_count: usize,
    pub customized_user_count: usize,
    pub hist_weekly_cost: Decimal,
    pub hist_pool_utilization: Option<f64>,
    pub fair_share_simulated_utilization: Option<f64>,
    pub recommended_backtest_utilization: Option<f64>,
    pub recommended_theoretical_utilization: Option<f64>,
    pub capped_user_count: usize,
    pub hit_current_limit_count: usize,
    pub users: Vec<UserSimulationItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GroupQuotaPlanResult {
    pub wake_up_prior: f64,
    pub max_oversubscription: f64,
    pub pool: PoolCapacitySummary,
    pub recommendation: QuotaRecommendationSummary,
    pub simulation: QuotaSimulationSummary,
}

/// Count how many complete 7-day ISO weeks (Monday..=Sunday) fall entirely within `[first_day, last_day]`.
pub fn count_complete_iso_weeks(first_day: NaiveDate, last_day: NaiveDate) -> usize {
    if last_day < first_day {
        return 0;
    }
    let days_from_mon = i64::from(first_day.weekday().num_days_from_monday());
    let first_mon = if days_from_mon == 0 {
        first_day
    } else {
        first_day + Duration::days(7 - days_from_mon)
    };
    let first_sun = first_mon + Duration::days(6);
    if first_sun > last_day {
        return 0;
    }
    let span_days = (last_day - first_mon).num_days() + 1;
    (span_days / 7) as usize
}

/// Compute normalized 100% standard-7d raw capacity (`total_cost` USD) for one observed account.
pub fn compute_observed_raw_full_7d(
    window_total_cost: f64,
    usage_7d_percent: f64,
    window_minutes: i64,
) -> Option<f64> {
    if !window_total_cost.is_finite()
        || !usage_7d_percent.is_finite()
        || window_total_cost <= 0.0
        || usage_7d_percent < MIN_OBSERVED_7D_PERCENT
    {
        return None;
    }
    let clamped_pct = usage_7d_percent.min(100.0);
    let mins = if window_minutes > 0 && window_minutes <= 60 * 24 * 30 {
        window_minutes as f64
    } else {
        STANDARD_7D_MINUTES
    };
    let raw_full = (window_total_cost / (clamped_pct / 100.0)) * (STANDARD_7D_MINUTES / mins);
    if raw_full.is_finite() && raw_full > 0.0 {
        Some(raw_full.min(MAX_QUOTA_LIMIT_USD as f64))
    } else {
        None
    }
}

fn normalize_plan_type(plan: Option<&str>) -> Option<String> {
    plan.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase)
}

fn sanitize_nonneg_f64(v: f64) -> f64 {
    if v.is_finite() && v > 0.0 { v } else { 0.0 }
}

fn decimal_to_nonneg_f64(d: Decimal) -> f64 {
    d.to_f64().map(sanitize_nonneg_f64).unwrap_or(0.0)
}

fn f64_to_decimal_dp(v: f64, dp: u32) -> Decimal {
    let clamped = if v.is_finite() && v > 0.0 {
        v.min(MAX_QUOTA_LIMIT_USD as f64)
    } else {
        0.0
    };
    Decimal::from_f64(clamped)
        .unwrap_or(Decimal::ZERO)
        .round_dp_with_strategy(dp, RoundingStrategy::MidpointAwayFromZero)
}

fn round_f64_dp(v: f64, dp: i32) -> f64 {
    if !v.is_finite() {
        return 0.0;
    }
    let factor = 10_f64.powi(dp);
    (v * factor).round() / factor
}

/// Linear-interpolated percentile in `[0.0, 1.0]`.
pub fn percentile(values: &[f64], p: f64) -> f64 {
    let mut sorted: Vec<f64> = values.iter().copied().filter(|v| v.is_finite()).collect();
    if sorted.is_empty() {
        return 0.0;
    }
    sorted.sort_by(|a, b| a.total_cmp(b));
    if sorted.len() == 1 {
        return sorted[0];
    }
    let clamped_p = p.clamp(0.0, 1.0);
    let idx = (sorted.len() - 1) as f64 * clamped_p;
    let lo = idx.floor() as usize;
    let hi = idx.ceil() as usize;
    if lo == hi {
        sorted[lo]
    } else {
        sorted[lo] + (sorted[hi] - sorted[lo]) * (idx - lo as f64)
    }
}

fn effective_usable_ratio(pause_7d_threshold: f64) -> f64 {
    if pause_7d_threshold.is_finite() && pause_7d_threshold > 0.0 {
        pause_7d_threshold.min(100.0) / 100.0
    } else {
        1.0
    }
}

fn eval_elastic_total(limit: f64, demands: &[f64], weights: &[f64]) -> f64 {
    demands
        .iter()
        .zip(weights.iter())
        .map(|(&w, &r)| limit.min(w.max(r * limit)))
        .sum()
}

/// Exact `O(M log M)` piecewise-linear slope-event sweep solver for:
///   `sum_u min(L, max(demands[u], weights[u] * L)) = target`
/// where `demands[u] >= 0` and `weights[u] in (0, 1]`.
/// Strictly continuous and monotonically increasing in `target`.
pub fn solve_elastic_water_filling(demands: &[f64], weights: &[f64], target: f64) -> f64 {
    if demands.is_empty() || demands.len() != weights.len() || !target.is_finite() || target <= 0.0 {
        return 0.0;
    }

    // Slope-difference events: each user contributes piecewise-linear g_u(L):
    // - w == 0: slope r for all L >= 0
    // - w > 0, r >= 1: slope 1 for all L >= 0
    // - w > 0, r < 1: slope 1 on [0, w), 0 on [w, w/r), r on [w/r, inf)
    let mut cur_slope = 0.0_f64;
    let mut events: Vec<(f64, f64)> = Vec::with_capacity(demands.len() * 2);

    for (&raw_w, &raw_r) in demands.iter().zip(weights.iter()) {
        let w = sanitize_nonneg_f64(raw_w);
        let r = if raw_r.is_finite() {
            raw_r.clamp(1e-6, 1.0)
        } else {
            1.0
        };
        if w <= 0.0 {
            cur_slope += r;
        } else if r >= 1.0 - EPS {
            cur_slope += 1.0;
        } else {
            cur_slope += 1.0;
            events.push((w, -1.0));
            let upper_bp = w / r;
            if upper_bp.is_finite() {
                events.push((upper_bp, r));
            }
        }
    }

    events.sort_by(|a, b| a.0.total_cmp(&b.0));

    let mut prev_l = 0.0_f64;
    let mut cur_val = 0.0_f64;
    let mut idx = 0usize;
    while idx < events.len() {
        let bp = events[idx].0;
        let dl = bp - prev_l;
        if dl > 0.0 && cur_slope > 0.0 {
            let next_val = cur_val + cur_slope * dl;
            if next_val >= target - 1e-12 * target.max(1.0) {
                return prev_l + ((target - cur_val).max(0.0) / cur_slope).min(dl);
            }
            cur_val = next_val;
            prev_l = bp;
        } else if bp > prev_l {
            prev_l = bp;
        }

        // Apply all slope changes occurring at this exact breakpoint
        while idx < events.len() && events[idx].0 <= bp {
            cur_slope += events[idx].1;
            idx += 1;
        }
        if cur_slope < 0.0 {
            cur_slope = 0.0;
        }
    }

    if cur_slope <= 0.0 {
        return prev_l;
    }
    prev_l + (target - cur_val).max(0.0) / cur_slope
}

/// Safe floor rounding for recommended USD limits (never rounds upward over capacity):
/// - `>= $10`: floor to `$1`
/// - `$1 .. $10`: floor to `$0.1`
/// - `< $1`: floor to `$0.01`
///
/// Returns `(rounded_decimal, floored_to_min_penny)`.
fn floor_recommended_usd(raw: f64) -> (Decimal, bool) {
    let v = sanitize_nonneg_f64(raw).min(MAX_QUOTA_LIMIT_USD as f64);
    let floored = if v >= 10.0 {
        v.floor()
    } else if v >= 1.0 {
        (v * 10.0).floor() / 10.0
    } else {
        (v * 100.0).floor() / 100.0
    };
    if floored < MIN_POSITIVE_RECOMMENDED_USD {
        (f64_to_decimal_dp(MIN_POSITIVE_RECOMMENDED_USD, 2), true)
    } else {
        (f64_to_decimal_dp(floored, 2), false)
    }
}

fn iso_week_key(day: NaiveDate, window_mode: WindowMode) -> (i32, u32) {
    match window_mode {
        // Rolling fallback merges everything into one logical day & one logical week.
        WindowMode::RollingFallback => (0, 0),
        WindowMode::FullDays => {
            let iw = day.iso_week();
            (iw.year(), iw.week())
        }
    }
}

/// Two-stage counterfactual simulation for a single user across their daily points:
/// Stage 1: daily 1d cap `min(cost_day, limit_1d)`
/// Stage 2: ISO natural-week 7d cap `min(sum_in_week, limit_7d)` (full `limit_7d`, no `n_k/7` bias)
pub fn simulate_user_two_stage(
    daily_costs: &[UserDailyPoint],
    limit_1d: f64,
    limit_7d: f64,
    window_mode: WindowMode,
) -> f64 {
    if daily_costs.is_empty() || limit_1d <= 0.0 || limit_7d <= 0.0 {
        return 0.0;
    }
    // Aggregate same-day points first in case caller passed multiple records per day.
    let mut by_day: BTreeMap<NaiveDate, f64> = BTreeMap::new();
    for pt in daily_costs {
        let c = sanitize_nonneg_f64(pt.cost);
        if c > 0.0 {
            *by_day.entry(pt.day).or_insert(0.0) += c;
        }
    }
    let mut by_week: HashMap<(i32, u32), f64> = HashMap::new();
    for (day, day_cost) in by_day {
        let capped_day = day_cost.min(limit_1d);
        let wk = iso_week_key(day, window_mode);
        *by_week.entry(wk).or_insert(0.0) += capped_day;
    }
    by_week.values().map(|&wk_sum| wk_sum.min(limit_7d)).sum()
}

fn aggregate_daily_map(points: &[UserDailyPoint], window_mode: WindowMode) -> BTreeMap<NaiveDate, f64> {
    let mut map: BTreeMap<NaiveDate, f64> = BTreeMap::new();
    match window_mode {
        WindowMode::RollingFallback => {
            let mut sum = 0.0;
            for pt in points {
                let c = sanitize_nonneg_f64(pt.cost);
                if c > 0.0 {
                    sum += c;
                }
            }
            if sum > 0.0 {
                // Single shared sentinel date guarantees D_+ in {0, 1} across all users even when inputs cross midnight.
                map.insert(ROLLING_SENTINEL_DATE, sum);
            }
        }
        WindowMode::FullDays => {
            for pt in points {
                let c = sanitize_nonneg_f64(pt.cost);
                if c > 0.0 {
                    *map.entry(pt.day).or_insert(0.0) += c;
                }
            }
        }
    }
    map
}

fn compute_background_7d_and_1d(
    daily_points: &[UserDailyPoint],
    eff_days: f64,
    window_mode: WindowMode,
) -> (f64, f64) {
    let by_day = aggregate_daily_map(daily_points, window_mode);
    if by_day.is_empty() {
        return (0.0, 0.0);
    }
    let total: f64 = by_day.values().sum();
    let bg_7d = total * (7.0 / eff_days);
    let vals: Vec<f64> = by_day.values().copied().collect();
    let bg_1d = percentile(&vals, 0.90).min(bg_7d);
    (bg_7d, bg_1d)
}

/// Estimate group 7d usable capacity (in `actual_cost` user-billing USD) and per-account breakdown.
pub fn estimate_pool_capacity_7d(
    accounts: &[AccountCapacityInput],
    global_plan_samples: &[GlobalPlanObservedSample],
    effective_group_multiplier: f64,
) -> (f64, Vec<AccountCapacityBreakdown>, usize, usize, usize, usize) {
    let group_mult = if effective_group_multiplier.is_finite() && effective_group_multiplier > 0.0 {
        effective_group_multiplier
    } else {
        1.0
    };

    // Pass 1: compute direct observed raw full 7d capacity for healthy OAuth accounts in this group.
    let mut direct_raw: Vec<Option<f64>> = Vec::with_capacity(accounts.len());
    let mut group_plan_buckets: HashMap<String, Vec<f64>> = HashMap::new();
    for acc in accounts {
        let obs = if acc.healthy_for_group && acc.is_oauth_like && acc.snapshot_valid_for_estimation {
            acc.usage_7d_percent.and_then(|pct| {
                compute_observed_raw_full_7d(
                    decimal_to_nonneg_f64(acc.window_total_cost),
                    pct,
                    acc.window_minutes,
                )
            })
        } else {
            None
        };
        if let Some(raw_full) = obs
            && let Some(plan) = normalize_plan_type(acc.plan_type.as_deref())
        {
            group_plan_buckets.entry(plan).or_default().push(raw_full);
        }
        direct_raw.push(obs);
    }

    let mut global_plan_buckets: HashMap<String, Vec<f64>> = HashMap::new();
    for sample in global_plan_samples {
        if sample.raw_100_capacity.is_finite() && sample.raw_100_capacity > 0.0 {
            let norm = sample.plan_type_norm.trim().to_ascii_lowercase();
            if !norm.is_empty() {
                global_plan_buckets
                    .entry(norm)
                    .or_default()
                    .push(sample.raw_100_capacity);
            }
        }
    }

    // Pass 2: assemble per-account breakdown with group-first -> global-fallback plan median imputation.
    let mut total_usable_7d = 0.0;
    let mut healthy_accounts = 0usize;
    let mut observed_accounts = 0usize;
    let mut median_imputed_accounts = 0usize;
    let mut unestimated_accounts = 0usize;
    let mut breakdowns = Vec::with_capacity(accounts.len());

    for (acc, obs_opt) in accounts.iter().zip(direct_raw) {
        let share = if acc.group_share.is_finite() {
            acc.group_share.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let usable_ratio = effective_usable_ratio(acc.effective_pause_7d_threshold);

        let (source, raw_full_opt) = if !acc.healthy_for_group {
            (CapacityEstimationSource::InactiveExcluded, None)
        } else {
            healthy_accounts += 1;
            if let Some(raw_full) = obs_opt {
                observed_accounts += 1;
                (CapacityEstimationSource::Observed7d, Some(raw_full))
            } else if acc.is_oauth_like {
                let imputed = normalize_plan_type(acc.plan_type.as_deref()).and_then(|plan| {
                    group_plan_buckets
                        .get(&plan)
                        .filter(|v| !v.is_empty())
                        .or_else(|| global_plan_buckets.get(&plan).filter(|v| !v.is_empty()))
                        .map(|vals| percentile(vals, 0.50))
                        .filter(|&m| m.is_finite() && m > 0.0)
                });
                if let Some(med) = imputed {
                    median_imputed_accounts += 1;
                    (CapacityEstimationSource::PlanMedian, Some(med))
                } else {
                    unestimated_accounts += 1;
                    (CapacityEstimationSource::Unestimated, None)
                }
            } else {
                unestimated_accounts += 1;
                (CapacityEstimationSource::Unestimated, None)
            }
        };

        let usable_7d = raw_full_opt
            .map(|r| r * usable_ratio * share * group_mult)
            .map(sanitize_nonneg_f64)
            .unwrap_or(0.0);
        total_usable_7d += usable_7d;

        breakdowns.push(AccountCapacityBreakdown {
            account_id: acc.account_id,
            name: acc.name.clone(),
            auth_type: acc.auth_type.clone(),
            plan_type: acc.plan_type.clone(),
            runtime_status: acc.runtime_status.clone(),
            usage_7d_percent: acc.usage_7d_percent.filter(|v| v.is_finite() && *v >= 0.0),
            effective_pause_7d_threshold: if acc.effective_pause_7d_threshold.is_finite()
                && acc.effective_pause_7d_threshold > 0.0
            {
                acc.effective_pause_7d_threshold.min(100.0)
            } else {
                0.0
            },
            group_share: round_f64_dp(share, 4),
            window_total_cost: f64_to_decimal_dp(decimal_to_nonneg_f64(acc.window_total_cost), 4),
            estimated_raw_full_7d: raw_full_opt.map(|r| f64_to_decimal_dp(r, 2)),
            usable_capacity_7d: f64_to_decimal_dp(usable_7d, 2),
            estimation_source: source,
            codex_7d_reset_at: acc.codex_7d_reset_at.clone(),
        });
    }

    breakdowns.sort_by(|a, b| {
        b.usable_capacity_7d
            .cmp(&a.usable_capacity_7d)
            .then_with(|| a.account_id.cmp(&b.account_id))
    });

    (
        total_usable_7d.min(MAX_QUOTA_LIMIT_USD as f64),
        breakdowns,
        healthy_accounts,
        observed_accounts,
        median_imputed_accounts,
        unestimated_accounts,
    )
}

/// Main entry point: compute optimal uniform 1d/7d quotas and full counterfactual diagnostics.
pub fn plan_group_quota(input: &GroupQuotaPlanInput) -> GroupQuotaPlanResult {
    let (_default_eta, alpha, k_max) = input.strategy.defaults();
    let eta = if input.target_utilization.is_finite() {
        input.target_utilization.clamp(0.50, 1.00)
    } else {
        _default_eta
    };
    let eff_days = input.effective_lookback_days.max(1) as f64;

    // 1. Pool 7d capacity estimation + optional manual override.
    let (
        estimated_cap_7d,
        account_breakdowns,
        healthy_accounts,
        observed_accounts,
        median_imputed_accounts,
        unestimated_accounts,
    ) = estimate_pool_capacity_7d(
        &input.accounts,
        &input.global_plan_samples,
        input.effective_group_multiplier,
    );

    let (effective_cap_7d, manual_override_used) = match input.pool_capacity_7d_override {
        Some(ov) if ov > Decimal::ZERO => (decimal_to_nonneg_f64(ov), true),
        _ => (estimated_cap_7d, false),
    };

    // 2. Partition bound users into target allocation set U and skipped customized users.
    let bound_user_count = input.bound_users.len();
    let customized_user_count = input.bound_users.iter().filter(|u| u.quota_customized).count();

    let (admin_bg_7d, admin_bg_1d) =
        compute_background_7d_and_1d(&input.admin_daily_costs, eff_days, input.window_mode);

    let mut skipped_cust_daily: Vec<UserDailyPoint> = Vec::new();
    for u in &input.bound_users {
        if input.skip_customized_users && u.quota_customized {
            skipped_cust_daily.extend_from_slice(&u.daily_costs);
        }
    }
    let (skipped_cust_bg_7d, skipped_cust_bg_1d) =
        compute_background_7d_and_1d(&skipped_cust_daily, eff_days, input.window_mode);

    let fixed_bg_7d = admin_bg_7d + skipped_cust_bg_7d;
    let fixed_bg_1d = admin_bg_1d + skipped_cust_bg_1d;
    let other_hist_7d = decimal_to_nonneg_f64(input.other_historical_cost) * (7.0 / eff_days);

    let net_alloc_7d = (effective_cap_7d * eta - fixed_bg_7d).max(0.0);

    // 3. Per-user daily maps, equivalent 7d cost, active days, peaks, and right-censoring detection.
    struct UserMetrics<'a> {
        user: &'a UserHistoryInput,
        included: bool,
        daily_map: BTreeMap<NaiveDate, f64>,
        history_cost_nd: f64,
        equiv_7d: f64,
        active_days: usize,
        peak_daily: f64,
        hit_1d: bool,
        hit_7d: bool,
    }

    let mut all_metrics: Vec<UserMetrics<'_>> = Vec::with_capacity(bound_user_count);
    let mut group_day_totals: BTreeMap<NaiveDate, f64> = BTreeMap::new();

    for u in &input.bound_users {
        let included = !(input.skip_customized_users && u.quota_customized);
        let daily_map = aggregate_daily_map(&u.daily_costs, input.window_mode);
        let history_cost_nd: f64 = daily_map.values().sum();
        let equiv_7d = history_cost_nd * (7.0 / eff_days);
        let active_days = daily_map.len();
        let day_vals: Vec<f64> = daily_map.values().copied().collect();
        let peak_daily = if day_vals.is_empty() {
            0.0
        } else if day_vals.len() <= 2 {
            day_vals.iter().copied().fold(0.0_f64, f64::max)
        } else {
            percentile(&day_vals, 0.90)
        };

        // Right-censored 1d detection (strictly requires quota_limit_1d > 0)
        let hit_1d = u
            .quota_limit_1d
            .map(decimal_to_nonneg_f64)
            .filter(|&lim| lim > 0.0)
            .map(|lim| {
                if active_days == 0 {
                    return false;
                }
                let hit_days = day_vals
                    .iter()
                    .filter(|&&c| c >= RIGHT_CENSORED_THRESHOLD_RATIO * lim)
                    .count();
                hit_days >= 2 || (hit_days as f64 / active_days as f64) >= 0.5
            })
            .unwrap_or(false);

        // Right-censored 7d detection (strictly requires quota_limit_7d > 0):
        // checks every natural week's in-window sum AND falls back to equiv_7d when 0 complete ISO weeks exist.
        let hit_7d = u
            .quota_limit_7d
            .map(decimal_to_nonneg_f64)
            .filter(|&lim| lim > 0.0)
            .map(|lim| {
                let mut week_sums: HashMap<(i32, u32), f64> = HashMap::new();
                for (&day, &cost) in &daily_map {
                    let wk = iso_week_key(day, input.window_mode);
                    *week_sums.entry(wk).or_insert(0.0) += cost;
                }
                let any_week_hit = week_sums
                    .values()
                    .any(|&s| s >= RIGHT_CENSORED_THRESHOLD_RATIO * lim);
                let zero_complete_week_fallback = input.complete_iso_weeks_in_window == 0
                    && equiv_7d >= RIGHT_CENSORED_THRESHOLD_RATIO * lim;
                any_week_hit || zero_complete_week_fallback
            })
            .unwrap_or(false);

        if included {
            for (&day, &cost) in &daily_map {
                *group_day_totals.entry(day).or_insert(0.0) += cost;
            }
        }

        all_metrics.push(UserMetrics {
            user: u,
            included,
            daily_map,
            history_cost_nd,
            equiv_7d,
            active_days,
            peak_daily,
            hit_1d,
            hit_7d,
        });
    }

    let target_metrics: Vec<&UserMetrics<'_>> =
        all_metrics.iter().filter(|m| m.included).collect();
    let m_count = target_metrics.len();
    let active_user_count = target_metrics.iter().filter(|m| m.equiv_7d > 0.0).count();
    let hist_weekly_cost: f64 = target_metrics.iter().map(|m| m.equiv_7d).sum();
    let hit_current_limit_count = target_metrics
        .iter()
        .filter(|m| m.hit_1d || m.hit_7d)
        .count();

    // Group daily concentration beta_group & net_alloc_1d.
    let group_active_days = group_day_totals.len();
    let raw_beta_group = if group_active_days > 0 && hist_weekly_cost > 0.0 {
        let group_day_vals: Vec<f64> = group_day_totals.values().copied().collect();
        let group_p90 = if group_day_vals.len() <= 2 {
            group_day_vals.iter().copied().fold(0.0_f64, f64::max)
        } else {
            percentile(&group_day_vals, 0.90)
        };
        group_p90 / hist_weekly_cost
    } else {
        DEFAULT_WORKDAY_RATIO
    };
    let (group_day_min, group_day_max) = if m_count <= 1 {
        (1.0 / 7.0, SINGLE_USER_1D_MAX_RATIO)
    } else {
        (MULTI_USER_GROUP_DAY_MIN, MULTI_USER_GROUP_DAY_MAX)
    };
    let clamped_beta_group = raw_beta_group.clamp(group_day_min, group_day_max);
    let net_alloc_1d = (effective_cap_7d * eta * clamped_beta_group - fixed_bg_1d).max(0.0);

    // 4. Warnings & confidence collection.
    let mut warnings: Vec<String> = Vec::new();
    let mut confidence = ConfidenceLevel::High;

    if input.window_mode == WindowMode::RollingFallback {
        confidence = ConfidenceLevel::Low;
        if input.lookback_days > 1 {
            warnings.push(format!(
                "过去 {} 个完整自然日无分组消耗记录，已回退至今日数据估算（置信度偏低）",
                input.lookback_days
            ));
        } else {
            warnings.push("当前仅基于最近 24 小时单日窗口测算，建议积累 7 天以上数据后再评估".to_string());
        }
    }
    if !manual_override_used && unestimated_accounts > 0 {
        if observed_accounts == 0 && median_imputed_accounts == 0 {
            confidence = ConfidenceLevel::Low;
        } else if confidence == ConfidenceLevel::High {
            confidence = ConfidenceLevel::Medium;
        }
        warnings.push(format!(
            "分组内有 {unestimated_accounts} 个健康账号缺少 7d 实测样本（或为 API Key 账号）未计入自动估算，建议通过「号池 7d 总额度覆写」补齐"
        ));
    } else if !manual_override_used && median_imputed_accounts > 0 && confidence == ConfidenceLevel::High {
        confidence = ConfidenceLevel::Medium;
    }

    if m_count == 0 {
        confidence = ConfidenceLevel::Low;
        if bound_user_count == 0 {
            warnings.push("当前分组尚未通过活跃团队绑定任何活跃普通成员，无法生成推荐限额".to_string());
        } else {
            warnings.push("所有绑定活跃成员均已手动定制配额且当前已勾选跳过，无可分配目标成员".to_string());
        }
    } else if effective_cap_7d <= 0.0 {
        confidence = ConfidenceLevel::Low;
        warnings.push("当前无法自动推算出大于 $0 的号池 7d 可用容量，请先刷新账号配额或在上方手动输入号池 7d 总额度".to_string());
    } else if net_alloc_7d <= 0.0 {
        confidence = ConfidenceLevel::Low;
        warnings.push("扣除超管及固定背景占用后剩余可分配号池容量为 $0，请提高号池容量或检查背景消耗".to_string());
    } else if active_user_count == 0 {
        confidence = ConfidenceLevel::Low;
        warnings.push("观察窗口内目标绑定成员无历史消耗记录，已安全退化为按人数保守均分".to_string());
    }

    // 5. Compute user activity weights & effective counts for any target set (even when net_alloc_7d == 0),
    //    then solve unified 7d & 1d quotas when net_alloc_7d > 0.
    let mut weight_7d_by_uid: HashMap<i64, f64> = HashMap::with_capacity(m_count);
    let mut rec_1d_opt: Option<Decimal> = None;
    let mut rec_7d_opt: Option<Decimal> = None;
    let mut raw_1d_opt: Option<Decimal> = None;
    let mut raw_7d_opt: Option<Decimal> = None;
    let mut fair_1d_opt: Option<Decimal> = None;
    let mut fair_7d_opt: Option<Decimal> = None;
    let mut oversub_7d = 1.0_f64;
    let mut n_eff_7d = m_count as f64;
    let mut n_eff_1d = m_count as f64;
    let mut daily_to_weekly_ratio = 0.0_f64;
    let mut theoretical_7d_total: Option<f64> = None;

    if m_count > 0 {
        let demands_7d: Vec<f64> = target_metrics.iter().map(|m| m.equiv_7d).collect();
        let active_7d: Vec<f64> = demands_7d.iter().copied().filter(|&w| w > 0.0).collect();

        let weights_7d: Vec<f64> = if active_7d.is_empty() {
            vec![1.0; m_count]
        } else {
            let w_ref = if active_7d.len() <= 2 {
                active_7d.iter().copied().fold(0.0_f64, f64::max)
            } else {
                percentile(&active_7d, 0.90)
            };
            target_metrics
                .iter()
                .map(|m| {
                    let r_u = if m.hit_7d || m.hit_1d {
                        1.0
                    } else if w_ref > 0.0 {
                        (m.equiv_7d / w_ref).min(1.0)
                    } else {
                        1.0
                    };
                    (alpha + (1.0 - alpha) * r_u).clamp(alpha, 1.0)
                })
                .collect()
        };

        for (m, &wt) in target_metrics.iter().zip(weights_7d.iter()) {
            weight_7d_by_uid.insert(m.user.user_id, wt);
        }
        n_eff_7d = weights_7d.iter().sum();

        let demands_1d: Vec<f64> = if group_active_days > 0 {
            target_metrics
                .iter()
                .map(|m| m.history_cost_nd / group_active_days as f64)
                .collect()
        } else {
            vec![0.0; m_count]
        };
        let active_1d: Vec<f64> = demands_1d.iter().copied().filter(|&d| d > 0.0).collect();
        let weights_1d: Vec<f64> = if active_1d.is_empty() {
            vec![1.0; m_count]
        } else {
            let d_ref = if active_1d.len() <= 2 {
                active_1d.iter().copied().fold(0.0_f64, f64::max)
            } else {
                percentile(&active_1d, 0.90)
            };
            target_metrics
                .iter()
                .zip(demands_1d.iter())
                .map(|(m, &avg_d)| {
                    let r_d = if m.hit_1d {
                        1.0
                    } else if d_ref > 0.0 {
                        (avg_d / d_ref).min(1.0)
                    } else {
                        1.0
                    };
                    (alpha + (1.0 - alpha) * r_d).clamp(alpha, 1.0)
                })
                .collect()
        };
        n_eff_1d = weights_1d.iter().sum();

        if net_alloc_7d > 0.0 {
            let fair_7d = net_alloc_7d / m_count as f64;
            let fair_1d = (net_alloc_1d / m_count as f64).clamp(fair_7d / 7.0, fair_7d);
            fair_7d_opt = Some(f64_to_decimal_dp(fair_7d, 2));
            fair_1d_opt = Some(f64_to_decimal_dp(fair_1d, 2));

            let sol_7d = solve_elastic_water_filling(&demands_7d, &weights_7d, net_alloc_7d);
            let raw_7d = sol_7d.min(net_alloc_7d).min(fair_7d * k_max).max(fair_7d);

            // Isomorphic daily solver for 1d pool cap
            let max_ratio = if m_count == 1 {
                SINGLE_USER_1D_MAX_RATIO
            } else {
                MULTI_USER_1D_MAX_RATIO
            };

            let pool_cap_1d = if net_alloc_1d <= 0.0 {
                raw_7d / 7.0
            } else if active_1d.is_empty() {
                net_alloc_1d / m_count as f64
            } else {
                let fair_1d_pool = net_alloc_1d / m_count as f64;
                let sol_1d = solve_elastic_water_filling(&demands_1d, &weights_1d, net_alloc_1d);
                sol_1d
                    .min(net_alloc_1d)
                    .min(fair_1d_pool * k_max)
                    .max(fair_1d_pool)
            };

            // User burst ratio beta_user (P75 across active users)
            let user_betas: Vec<f64> = target_metrics
                .iter()
                .filter(|m| m.equiv_7d > 0.0 && m.peak_daily > 0.0)
                .map(|m| (m.peak_daily / m.equiv_7d).clamp(1.0 / 7.0, 1.0))
                .collect();
            let beta_user = if user_betas.is_empty() {
                DEFAULT_WORKDAY_RATIO
            } else {
                percentile(&user_betas, 0.75)
            };
            let demand_1d = raw_7d * beta_user.clamp(1.0 / 7.0, max_ratio);
            let raw_1d = pool_cap_1d
                .min(demand_1d)
                .clamp(raw_7d / 7.0, raw_7d * max_ratio);

            let (rec_7d_dec, floored_7d) = floor_recommended_usd(raw_7d);
            let (mut rec_1d_dec, floored_1d) = floor_recommended_usd(raw_1d);
            if rec_1d_dec > rec_7d_dec {
                rec_1d_dec = rec_7d_dec;
            }
            if floored_7d || floored_1d {
                warnings.push(
                    "人均净可分配额度低于 $0.01，已保底设为 $0.01（避免下发 $0 导致成员被完全阻断）"
                        .to_string(),
                );
            }

            let rec_7d_f = decimal_to_nonneg_f64(rec_7d_dec);
            let rec_1d_f = decimal_to_nonneg_f64(rec_1d_dec);

            raw_7d_opt = Some(f64_to_decimal_dp(raw_7d, 2));
            raw_1d_opt = Some(f64_to_decimal_dp(raw_1d, 2));
            rec_7d_opt = Some(rec_7d_dec);
            rec_1d_opt = Some(rec_1d_dec);
            oversub_7d = if fair_7d > 0.0 {
                round_f64_dp(rec_7d_f / fair_7d, 2)
            } else {
                1.0
            };
            daily_to_weekly_ratio = if rec_7d_f > 0.0 {
                round_f64_dp(rec_1d_f / rec_7d_f, 4)
            } else {
                0.0
            };
            theoretical_7d_total = Some(eval_elastic_total(rec_7d_f, &demands_7d, &weights_7d));
        }
    }

    // 6. Two-stage counterfactual simulation for fair-share & recommended limits.
    let fair_sim_weekly = match (fair_1d_opt, fair_7d_opt) {
        (Some(f1), Some(f7)) => {
            let l1 = decimal_to_nonneg_f64(f1);
            let l7 = decimal_to_nonneg_f64(f7);
            let total_nd: f64 = target_metrics
                .iter()
                .map(|m| {
                    let pts: Vec<UserDailyPoint> = m
                        .daily_map
                        .iter()
                        .map(|(&day, &cost)| UserDailyPoint { day, cost })
                        .collect();
                    simulate_user_two_stage(&pts, l1, l7, input.window_mode)
                })
                .sum();
            Some(total_nd * (7.0 / eff_days))
        }
        _ => None,
    };

    let mut rec_sim_total_nd = 0.0;
    let mut capped_user_count = 0usize;
    let mut user_simulations: Vec<UserSimulationItem> = Vec::with_capacity(bound_user_count);

    for m in &all_metrics {
        let pts: Vec<UserDailyPoint> = m
            .daily_map
            .iter()
            .map(|(&day, &cost)| UserDailyPoint { day, cost })
            .collect();

        let (sim_cost_nd, would_be_capped) = if !m.included {
            (m.history_cost_nd, false)
        } else if let (Some(r1), Some(r7)) = (rec_1d_opt, rec_7d_opt) {
            let sim = simulate_user_two_stage(
                &pts,
                decimal_to_nonneg_f64(r1),
                decimal_to_nonneg_f64(r7),
                input.window_mode,
            );
            rec_sim_total_nd += sim;
            let capped = m.history_cost_nd > 0.0 && sim < m.history_cost_nd - 1e-6;
            if capped {
                capped_user_count += 1;
            }
            (sim, capped)
        } else {
            (m.history_cost_nd, false)
        };

        let delta_7d_direction = if !m.included {
            "skipped_customized".to_string()
        } else if let Some(rec7) = rec_7d_opt {
            match m.user.quota_limit_7d {
                None => "from_unlimited".to_string(),
                Some(cur) if rec7 > cur => "increase".to_string(),
                Some(cur) if rec7 < cur => "decrease".to_string(),
                Some(_) => "unchanged".to_string(),
            }
        } else {
            "none".to_string()
        };

        user_simulations.push(UserSimulationItem {
            user_id: m.user.user_id,
            email: m.user.email.clone(),
            username: m.user.username.clone(),
            team_id: m.user.team_id,
            team_name: m.user.team_name.clone(),
            current_limit_1d: m.user.quota_limit_1d,
            current_limit_7d: m.user.quota_limit_7d,
            quota_customized: m.user.quota_customized,
            included_in_allocation: m.included,
            history_cost_nd: f64_to_decimal_dp(m.history_cost_nd, 4),
            equivalent_7d_cost: f64_to_decimal_dp(m.equiv_7d, 2),
            active_days: m.active_days,
            peak_daily_cost: f64_to_decimal_dp(m.peak_daily, 2),
            effective_weight_7d: round_f64_dp(
                weight_7d_by_uid
                    .get(&m.user.user_id)
                    .copied()
                    .unwrap_or(0.0),
                4,
            ),
            hit_current_1d_limit: m.hit_1d,
            hit_current_7d_limit: m.hit_7d,
            simulated_cost_nd: f64_to_decimal_dp(sim_cost_nd, 4),
            would_be_capped,
            delta_7d_direction,
        });
    }

    user_simulations.sort_by(|a, b| {
        b.equivalent_7d_cost
            .cmp(&a.equivalent_7d_cost)
            .then_with(|| a.user_id.cmp(&b.user_id))
    });

    let rec_sim_weekly = if rec_7d_opt.is_some() {
        Some(rec_sim_total_nd * (7.0 / eff_days))
    } else {
        None
    };

    let ratio_opt = |num: f64| -> Option<f64> {
        if effective_cap_7d > 0.0 {
            Some(round_f64_dp(num / effective_cap_7d, 4))
        } else {
            None
        }
    };

    GroupQuotaPlanResult {
        wake_up_prior: alpha,
        max_oversubscription: k_max,
        pool: PoolCapacitySummary {
            estimated_capacity_7d: f64_to_decimal_dp(estimated_cap_7d, 2),
            effective_capacity_7d: f64_to_decimal_dp(effective_cap_7d, 2),
            manual_override_used,
            admin_background_7d: f64_to_decimal_dp(admin_bg_7d, 2),
            admin_background_1d: f64_to_decimal_dp(admin_bg_1d, 2),
            skipped_customized_background_7d: f64_to_decimal_dp(skipped_cust_bg_7d, 2),
            skipped_customized_background_1d: f64_to_decimal_dp(skipped_cust_bg_1d, 2),
            other_historical_7d: f64_to_decimal_dp(other_hist_7d, 2),
            net_allocatable_7d: f64_to_decimal_dp(net_alloc_7d, 2),
            net_allocatable_1d: f64_to_decimal_dp(net_alloc_1d, 2),
            total_accounts: input.accounts.len(),
            healthy_accounts,
            observed_accounts,
            median_imputed_accounts,
            unestimated_accounts,
            accounts: account_breakdowns,
        },
        recommendation: QuotaRecommendationSummary {
            recommended_1d: rec_1d_opt,
            recommended_7d: rec_7d_opt,
            raw_1d: raw_1d_opt,
            raw_7d: raw_7d_opt,
            fair_share_1d: fair_1d_opt,
            fair_share_7d: fair_7d_opt,
            oversubscription_factor_7d: oversub_7d,
            effective_active_users_7d: round_f64_dp(n_eff_7d, 2),
            effective_active_users_1d: round_f64_dp(n_eff_1d, 2),
            daily_to_weekly_ratio,
            confidence,
            warnings,
        },
        simulation: QuotaSimulationSummary {
            bound_user_count,
            target_user_count: m_count,
            active_user_count,
            customized_user_count,
            hist_weekly_cost: f64_to_decimal_dp(hist_weekly_cost, 2),
            hist_pool_utilization: ratio_opt(hist_weekly_cost + fixed_bg_7d),
            fair_share_simulated_utilization: fair_sim_weekly
                .and_then(|w| ratio_opt(w + fixed_bg_7d)),
            recommended_backtest_utilization: rec_sim_weekly
                .and_then(|w| ratio_opt(w + fixed_bg_7d)),
            recommended_theoretical_utilization: theoretical_7d_total
                .and_then(|w| ratio_opt(w + fixed_bg_7d)),
            capped_user_count,
            hit_current_limit_count,
            users: user_simulations,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(year: i32, month: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(year, month, day).unwrap()
    }

    #[allow(clippy::too_many_arguments)]
    fn mk_acc(
        id: i64,
        plan: Option<&str>,
        healthy: bool,
        is_oauth: bool,
        pct: Option<f64>,
        snap_valid: bool,
        cost: i64,
        thr: f64,
        share: f64,
    ) -> AccountCapacityInput {
        AccountCapacityInput {
            account_id: id,
            name: format!("acc-{id}"),
            auth_type: if is_oauth { "oauth" } else { "apikey" }.into(),
            plan_type: plan.map(ToString::to_string),
            runtime_status: if healthy { "active" } else { "error" }.into(),
            healthy_for_group: healthy,
            is_oauth_like: is_oauth,
            usage_7d_percent: pct,
            snapshot_valid_for_estimation: snap_valid,
            window_minutes: 10_080,
            window_total_cost: Decimal::from(cost),
            effective_pause_7d_threshold: thr,
            group_share: share,
            codex_7d_reset_at: None,
        }
    }

    fn mk_user(
        id: i64,
        l1: Option<i64>,
        l7: Option<i64>,
        customized: bool,
        daily_costs: Vec<UserDailyPoint>,
    ) -> UserHistoryInput {
        UserHistoryInput {
            user_id: id,
            email: format!("u{id}@example.com"),
            username: format!("u{id}"),
            team_id: 1,
            team_name: "Core".into(),
            quota_limit_1d: l1.map(Decimal::from),
            quota_limit_7d: l7.map(Decimal::from),
            quota_customized: customized,
            daily_costs,
        }
    }

    #[test]
    fn test_strategy_parse_and_defaults() {
        assert_eq!(QuotaPlannerStrategy::parse("CONSERVATIVE"), Some(QuotaPlannerStrategy::Conservative));
        assert_eq!(QuotaPlannerStrategy::parse(" balanced "), Some(QuotaPlannerStrategy::Balanced));
        assert_eq!(QuotaPlannerStrategy::parse("aggressive"), Some(QuotaPlannerStrategy::Aggressive));
        assert_eq!(QuotaPlannerStrategy::parse("unknown"), None);
        assert_eq!(QuotaPlannerStrategy::Conservative.as_str(), "conservative");
        assert_eq!(QuotaPlannerStrategy::Balanced.as_str(), "balanced");
        assert_eq!(QuotaPlannerStrategy::Aggressive.as_str(), "aggressive");
        assert_eq!(WindowMode::FullDays.as_str(), "full_days");
        assert_eq!(WindowMode::RollingFallback.as_str(), "rolling_fallback");
    }

    #[test]
    fn test_count_complete_iso_weeks_all_alignments() {
        // Mon 2026-12-07 .. Sun 2026-12-13 => exactly 1 complete week
        assert_eq!(count_complete_iso_weeks(d(2026, 12, 7), d(2026, 12, 13)), 1);
        // Tue 2026-12-08 .. Mon 2026-12-14 => 7 days spanning 2 partial weeks => 0 complete weeks
        assert_eq!(count_complete_iso_weeks(d(2026, 12, 8), d(2026, 12, 14)), 0);
        // 12 days Tue 2026-12-08 .. Sat 2026-12-19 => 0 complete weeks
        assert_eq!(count_complete_iso_weeks(d(2026, 12, 8), d(2026, 12, 19)), 0);
        // 14 days starting Tue => 1 complete week; starting Mon => 2 complete weeks
        assert_eq!(count_complete_iso_weeks(d(2026, 12, 8), d(2026, 12, 21)), 1);
        assert_eq!(count_complete_iso_weeks(d(2026, 12, 7), d(2026, 12, 20)), 2);
        // Inverted range => 0
        assert_eq!(count_complete_iso_weeks(d(2026, 12, 20), d(2026, 12, 10)), 0);
    }

    #[test]
    fn test_compute_observed_raw_full_7d_and_window_normalization() {
        // $50 at 25% over standard 10080 min => $200
        assert_eq!(compute_observed_raw_full_7d(50.0, 25.0, 10_080), Some(200.0));
        // Below 5% threshold rejected
        assert_eq!(compute_observed_raw_full_7d(50.0, 4.99, 10_080), None);
        // Non-positive or non-finite rejected
        assert_eq!(compute_observed_raw_full_7d(0.0, 50.0, 10_080), None);
        assert_eq!(compute_observed_raw_full_7d(f64::NAN, 50.0, 10_080), None);
        assert_eq!(compute_observed_raw_full_7d(50.0, f64::INFINITY, 10_080), None);
        // Half-week (5040 min) window doubles when normalized to 7d
        assert_eq!(compute_observed_raw_full_7d(50.0, 50.0, 5_040), Some(200.0));
        // Invalid window_minutes falls back to 10080
        assert_eq!(compute_observed_raw_full_7d(50.0, 50.0, 0), Some(100.0));
        // Percent > 100 clamped to 100
        assert_eq!(compute_observed_raw_full_7d(80.0, 120.0, 10_080), Some(80.0));
    }

    #[test]
    fn test_estimate_pool_capacity_7d_imputation_sharing_and_exclusions() {
        let mut a_custom_win = mk_acc(1, Some("Pro"), true, true, Some(50.0), true, 100, 80.0, 1.0);
        a_custom_win.window_minutes = 10_080; // raw_100 = 200, usable = 200*0.8 = 160
        let a_new_pro = mk_acc(2, Some("  pro "), true, true, Some(1.0), true, 2, 0.0, 0.5); // imputed 200, usable = 200*1.0*0.5 = 100
        let a_plus_global = mk_acc(3, Some("plus"), true, true, None, false, 0, 80.0, 1.0); // global median 100, usable = 80
        let a_apikey = mk_acc(4, None, true, false, Some(50.0), true, 100, 0.0, 1.0); // unestimated
        let a_err = mk_acc(5, Some("pro"), false, true, Some(50.0), true, 100, 0.0, 1.0); // inactive_excluded

        let (cap, items, healthy, obs, med, unest) = estimate_pool_capacity_7d(
            &[a_custom_win, a_new_pro, a_plus_global, a_apikey, a_err],
            &[
                GlobalPlanObservedSample {
                    plan_type_norm: "PLUS".into(),
                    raw_100_capacity: 100.0,
                },
                GlobalPlanObservedSample {
                    plan_type_norm: "plus".into(),
                    raw_100_capacity: 100.0,
                },
            ],
            1.5, // group effective multiplier
        );
        // (160 + 100 + 80) * 1.5 = 510
        assert!((cap - 510.0).abs() < 1e-6);
        assert_eq!(healthy, 4);
        assert_eq!(obs, 1);
        assert_eq!(med, 2);
        assert_eq!(unest, 1);
        assert_eq!(items.len(), 5);
        assert_eq!(items[0].account_id, 1);
        assert_eq!(items[0].estimation_source, CapacityEstimationSource::Observed7d);
        assert!(items.iter().any(|i| i.account_id == 2 && i.estimation_source == CapacityEstimationSource::PlanMedian));
        assert!(items.iter().any(|i| i.account_id == 3 && i.estimation_source == CapacityEstimationSource::PlanMedian));
        assert!(items.iter().any(|i| i.account_id == 4 && i.estimation_source == CapacityEstimationSource::Unestimated));
        assert!(items.iter().any(|i| i.account_id == 5 && i.estimation_source == CapacityEstimationSource::InactiveExcluded));
    }

    #[test]
    fn test_solve_elastic_water_filling_exact_conservation_and_monotonicity() {
        // Counterexample B3-1 & B3-2 must be strictly monotonic and conserve target across full C sweep
        let cases: &[(&str, Vec<f64>, QuotaPlannerStrategy)] = &[
            ("b3-balanced", {
                let mut v = vec![100.0, 100.0];
                v.extend(std::iter::repeat_n(10.0, 8));
                v
            }, QuotaPlannerStrategy::Balanced),
            ("b3-conservative", {
                let mut v = vec![100.0];
                v.extend(std::iter::repeat_n(0.0, 9));
                v
            }, QuotaPlannerStrategy::Conservative),
            ("uniform", vec![50.0; 10], QuotaPlannerStrategy::Balanced),
            ("zero-hist", vec![0.0; 10], QuotaPlannerStrategy::Balanced),
            ("single-user", vec![80.0], QuotaPlannerStrategy::Aggressive),
            ("extreme-outlier", {
                let mut v = vec![1000.0];
                v.extend(std::iter::repeat_n(20.0, 9));
                v.extend(std::iter::repeat_n(0.0, 10));
                v
            }, QuotaPlannerStrategy::Balanced),
        ];

        let capacities = [1.0, 50.0, 99.99, 100.0, 100.01, 200.0, 279.99, 280.0, 280.01, 500.0, 1000.0, 5000.0];

        for (label, ws, strat) in cases {
            let (eta, alpha, k_max) = strat.defaults();
            let active: Vec<f64> = ws.iter().copied().filter(|&w| w > 0.0).collect();
            let w_ref = if active.len() <= 2 {
                active.iter().copied().fold(0.0_f64, f64::max)
            } else {
                percentile(&active, 0.90)
            };
            let weights: Vec<f64> = if active.is_empty() {
                vec![1.0; ws.len()]
            } else {
                ws.iter()
                    .map(|&w| alpha + (1.0 - alpha) * (w / w_ref).min(1.0))
                    .collect()
            };

            let mut prev_l7 = -1.0_f64;
            let mut prev_l1 = -1.0_f64;
            for &cap in &capacities {
                let sol = solve_elastic_water_filling(ws, &weights, cap);
                let eval = eval_elastic_total(sol, ws, &weights);
                assert!(
                    (eval - cap).abs() < 1e-5,
                    "{label} cap={cap}: conservation mismatch eval={eval}"
                );
                let fair = cap / ws.len() as f64;
                assert!(sol >= fair - 1e-9, "{label} cap={cap}: below fair share");
                let clamped = sol.min(cap).min(fair * k_max);
                assert!(
                    clamped >= prev_l7 - 1e-9,
                    "{label} cap={cap}: 7d monotonicity violated ({clamped} < {prev_l7})"
                );
                prev_l7 = clamped;

                // Full plan_group_quota monotonicity check on both 7d and 1d
                let users: Vec<UserHistoryInput> = ws
                    .iter()
                    .enumerate()
                    .map(|(idx, &w)| {
                        let pts = if w > 0.0 {
                            vec![
                                UserDailyPoint { day: d(2026, 12, 7), cost: w * 0.4 },
                                UserDailyPoint { day: d(2026, 12, 8), cost: w * 0.3 },
                                UserDailyPoint { day: d(2026, 12, 9), cost: w * 0.3 },
                            ]
                        } else {
                            vec![]
                        };
                        mk_user(idx as i64 + 1, None, None, false, pts)
                    })
                    .collect();
                let res = plan_group_quota(&GroupQuotaPlanInput {
                    lookback_days: 7,
                    effective_lookback_days: 7,
                    window_mode: WindowMode::FullDays,
                    complete_iso_weeks_in_window: 1,
                    strategy: *strat,
                    target_utilization: eta,
                    pool_capacity_7d_override: Some(f64_to_decimal_dp(cap, 2)),
                    skip_customized_users: false,
                    effective_group_multiplier: 1.0,
                    accounts: vec![],
                    global_plan_samples: vec![],
                    bound_users: users,
                    admin_daily_costs: vec![],
                    other_historical_cost: Decimal::ZERO,
                });
                let r1 = decimal_to_nonneg_f64(res.recommendation.raw_1d.unwrap());
                assert!(
                    r1 >= prev_l1 - 1e-2,
                    "{label} cap={cap}: 1d monotonicity violated ({r1} < {prev_l1})"
                );
                prev_l1 = r1;
            }
        }
    }

    #[test]
    fn test_two_stage_backtest_preserves_partial_week_and_single_day_bursts() {
        // M1 regression: N=14 on Wednesday -> partial week Mon+Tue ($50 + $50 = $100)
        // with L_1d=$50, L_7d=$100 must NOT be wrongly truncated to $100 * 2/7 = $28.57!
        let pts = vec![
            UserDailyPoint { day: d(2026, 12, 7), cost: 50.0 },  // Mon W1
            UserDailyPoint { day: d(2026, 12, 8), cost: 50.0 },  // Tue W1
            UserDailyPoint { day: d(2026, 12, 14), cost: 50.0 }, // Mon W2
            UserDailyPoint { day: d(2026, 12, 15), cost: 50.0 }, // Tue W2
        ];
        let sim = simulate_user_two_stage(&pts, 50.0, 100.0, WindowMode::FullDays);
        assert!((sim - 200.0).abs() < 1e-9);

        // N=1 rolling fallback: L_1d=$35, L_7d=$100, day cost=$30 must pass fully ($30)
        let sim_1d = simulate_user_two_stage(
            &[UserDailyPoint { day: d(2026, 12, 15), cost: 30.0 }],
            35.0,
            100.0,
            WindowMode::RollingFallback,
        );
        assert!((sim_1d - 30.0).abs() < 1e-9);

        // Stage 1 caps daily excess, Stage 2 caps weekly sum across days
        let pts_over = vec![
            UserDailyPoint { day: d(2026, 12, 7), cost: 60.0 }, // capped to 40
            UserDailyPoint { day: d(2026, 12, 8), cost: 40.0 }, // 40
            UserDailyPoint { day: d(2026, 12, 9), cost: 40.0 }, // sum 120 -> weekly capped to 100
        ];
        assert!((simulate_user_two_stage(&pts_over, 40.0, 100.0, WindowMode::FullDays) - 100.0).abs() < 1e-9);
    }

    #[test]
    fn test_right_censoring_zero_limit_safety_and_single_user_1d_ratio() {
        // User 1 has quota_limit_7d = $0 (blocked) -> must NOT divide by zero or flag hit_current_7d_limit
        // User 2 has quota_limit_7d = $50 and spent $45 in partial week -> flagged hit_7d even with 0 complete weeks
        // User 3 has quota_limit_1d = $10 and hit $9 on 2 days -> flagged hit_1d
        let users = vec![
            mk_user(1, Some(0), Some(0), false, vec![]),
            mk_user(
                2,
                None,
                Some(50),
                false,
                vec![
                    UserDailyPoint { day: d(2026, 12, 8), cost: 25.0 },
                    UserDailyPoint { day: d(2026, 12, 9), cost: 20.0 },
                ],
            ),
            mk_user(
                3,
                Some(10),
                Some(200),
                false,
                vec![
                    UserDailyPoint { day: d(2026, 12, 8), cost: 9.0 },
                    UserDailyPoint { day: d(2026, 12, 9), cost: 9.5 },
                ],
            ),
        ];

        let res = plan_group_quota(&GroupQuotaPlanInput {
            lookback_days: 7,
            effective_lookback_days: 7,
            window_mode: WindowMode::FullDays,
            complete_iso_weeks_in_window: 0, // e.g. Tue..Mon 7d window
            strategy: QuotaPlannerStrategy::Balanced,
            target_utilization: 0.95,
            pool_capacity_7d_override: Some(Decimal::from(300)),
            skip_customized_users: false,
            effective_group_multiplier: 1.0,
            accounts: vec![],
            global_plan_samples: vec![],
            bound_users: users,
            admin_daily_costs: vec![],
            other_historical_cost: Decimal::from(15),
        });

        let u1 = res.simulation.users.iter().find(|u| u.user_id == 1).unwrap();
        let u2 = res.simulation.users.iter().find(|u| u.user_id == 2).unwrap();
        let u3 = res.simulation.users.iter().find(|u| u.user_id == 3).unwrap();
        assert!(!u1.hit_current_1d_limit && !u1.hit_current_7d_limit);
        assert!(u2.hit_current_7d_limit);
        assert!(u3.hit_current_1d_limit);
        assert_eq!(res.simulation.hit_current_limit_count, 2);
        assert_eq!(res.pool.other_historical_7d, Decimal::from(15));

        // Single user group allows 1d up to 100% of 7d when burst is concentrated on 1 day
        let single_res = plan_group_quota(&GroupQuotaPlanInput {
            lookback_days: 7,
            effective_lookback_days: 7,
            window_mode: WindowMode::FullDays,
            complete_iso_weeks_in_window: 1,
            strategy: QuotaPlannerStrategy::Aggressive,
            target_utilization: 1.0,
            pool_capacity_7d_override: Some(Decimal::from(100)),
            skip_customized_users: false,
            effective_group_multiplier: 1.0,
            accounts: vec![],
            global_plan_samples: vec![],
            bound_users: vec![mk_user(
                1,
                None,
                None,
                false,
                vec![UserDailyPoint { day: d(2026, 12, 7), cost: 80.0 }],
            )],
            admin_daily_costs: vec![],
            other_historical_cost: Decimal::ZERO,
        });
        assert_eq!(single_res.recommendation.recommended_7d, Some(Decimal::from(100)));
        assert_eq!(single_res.recommendation.recommended_1d, Some(Decimal::from(100)));
    }

    #[test]
    fn test_zero_capacity_zero_users_tiny_penny_floor_and_skip_customized() {
        // Zero users -> None
        let empty = plan_group_quota(&GroupQuotaPlanInput {
            lookback_days: 14,
            effective_lookback_days: 14,
            window_mode: WindowMode::FullDays,
            complete_iso_weeks_in_window: 2,
            strategy: QuotaPlannerStrategy::Balanced,
            target_utilization: 0.95,
            pool_capacity_7d_override: Some(Decimal::from(500)),
            skip_customized_users: false,
            effective_group_multiplier: 1.0,
            accounts: vec![],
            global_plan_samples: vec![],
            bound_users: vec![],
            admin_daily_costs: vec![],
            other_historical_cost: Decimal::ZERO,
        });
        assert!(empty.recommendation.recommended_7d.is_none());
        assert!(empty.recommendation.recommended_1d.is_none());
        assert_eq!(empty.recommendation.confidence, ConfidenceLevel::Low);

        // Zero net capacity (admin uses >= pool) -> None (never $0)
        let exhausted = plan_group_quota(&GroupQuotaPlanInput {
            lookback_days: 7,
            effective_lookback_days: 7,
            window_mode: WindowMode::FullDays,
            complete_iso_weeks_in_window: 1,
            strategy: QuotaPlannerStrategy::Balanced,
            target_utilization: 0.95,
            pool_capacity_7d_override: Some(Decimal::from(50)),
            skip_customized_users: false,
            effective_group_multiplier: 1.0,
            accounts: vec![],
            global_plan_samples: vec![],
            bound_users: vec![mk_user(1, None, None, false, vec![])],
            admin_daily_costs: vec![UserDailyPoint { day: d(2026, 12, 7), cost: 60.0 }],
            other_historical_cost: Decimal::ZERO,
        });
        assert!(exhausted.recommendation.recommended_7d.is_none());
        assert_eq!(exhausted.pool.net_allocatable_7d, Decimal::ZERO);

        // Tiny per-user net capacity floors safely to $0.01 (never $0 lockout)
        let tiny_users: Vec<UserHistoryInput> = (1..=100)
            .map(|id| mk_user(id, None, None, false, vec![]))
            .collect();
        let tiny = plan_group_quota(&GroupQuotaPlanInput {
            lookback_days: 7,
            effective_lookback_days: 7,
            window_mode: WindowMode::FullDays,
            complete_iso_weeks_in_window: 1,
            strategy: QuotaPlannerStrategy::Conservative,
            target_utilization: 0.85,
            pool_capacity_7d_override: Some(Decimal::new(50, 2)), // $0.50 across 100 users
            skip_customized_users: false,
            effective_group_multiplier: 1.0,
            accounts: vec![],
            global_plan_samples: vec![],
            bound_users: tiny_users,
            admin_daily_costs: vec![],
            other_historical_cost: Decimal::ZERO,
        });
        assert_eq!(tiny.recommendation.recommended_7d, Some(Decimal::new(1, 2)));
        assert_eq!(tiny.recommendation.recommended_1d, Some(Decimal::new(1, 2)));
        assert!(tiny.recommendation.warnings.iter().any(|w| w.contains("$0.01")));

        // skip_customized_users moves customized user usage into fixed background
        let skip_res = plan_group_quota(&GroupQuotaPlanInput {
            lookback_days: 7,
            effective_lookback_days: 7,
            window_mode: WindowMode::FullDays,
            complete_iso_weeks_in_window: 1,
            strategy: QuotaPlannerStrategy::Balanced,
            target_utilization: 1.0,
            pool_capacity_7d_override: Some(Decimal::from(200)),
            skip_customized_users: true,
            effective_group_multiplier: 1.0,
            accounts: vec![],
            global_plan_samples: vec![],
            bound_users: vec![
                mk_user(
                    1,
                    Some(20),
                    Some(80),
                    true,
                    vec![UserDailyPoint { day: d(2026, 12, 7), cost: 60.0 }],
                ),
                mk_user(
                    2,
                    Some(20),
                    Some(50),
                    false,
                    vec![UserDailyPoint { day: d(2026, 12, 7), cost: 40.0 }],
                ),
            ],
            admin_daily_costs: vec![],
            other_historical_cost: Decimal::ZERO,
        });
        assert_eq!(skip_res.pool.skipped_customized_background_7d, Decimal::from(60));
        assert_eq!(skip_res.pool.net_allocatable_7d, Decimal::from(140));
        assert_eq!(skip_res.simulation.target_user_count, 1);
        let cust_item = skip_res.simulation.users.iter().find(|u| u.user_id == 1).unwrap();
        assert!(!cust_item.included_in_allocation);
        assert_eq!(cust_item.delta_7d_direction, "skipped_customized");
    }

    #[test]
    fn test_edge_helpers_and_rolling_fallback_warnings() {
        assert_eq!(percentile(&[], 0.5), 0.0);
        assert_eq!(percentile(&[42.0], 0.9), 42.0);
        assert_eq!(solve_elastic_water_filling(&[], &[], 10.0), 0.0);
        assert_eq!(solve_elastic_water_filling(&[10.0], &[1.0], 0.0), 0.0);
        assert_eq!(simulate_user_two_stage(&[], 10.0, 50.0, WindowMode::FullDays), 0.0);

        // Rolling fallback with lookback_days = 14 triggers low confidence + warning
        let fb = plan_group_quota(&GroupQuotaPlanInput {
            lookback_days: 14,
            effective_lookback_days: 1,
            window_mode: WindowMode::RollingFallback,
            complete_iso_weeks_in_window: 0,
            strategy: QuotaPlannerStrategy::Balanced,
            target_utilization: 0.95,
            pool_capacity_7d_override: Some(Decimal::from(100)),
            skip_customized_users: false,
            effective_group_multiplier: 1.0,
            accounts: vec![],
            global_plan_samples: vec![],
            bound_users: vec![
                mk_user(
                    1,
                    None,
                    Some(100),
                    false,
                    vec![
                        UserDailyPoint { day: d(2026, 12, 29), cost: 5.0 },
                        UserDailyPoint { day: d(2026, 12, 30), cost: 10.0 },
                    ],
                ),
                mk_user(2, None, Some(20), false, vec![]),
            ],
            admin_daily_costs: vec![],
            other_historical_cost: Decimal::ZERO,
        });
        assert_eq!(fb.recommendation.confidence, ConfidenceLevel::Low);
        assert!(fb.recommendation.warnings.iter().any(|w| w.contains("完整自然日")));
        // Rolling fallback merged the two dates into 1 logical day -> active_days == 1, history == 15
        let u1 = fb.simulation.users.iter().find(|u| u.user_id == 1).unwrap();
        assert_eq!(u1.active_days, 1);
        assert_eq!(u1.history_cost_nd, Decimal::from(15));

        // Multi-user cross-midnight RollingFallback must still keep single logical group active day (D_+ == 1)
        let fb_multi = plan_group_quota(&GroupQuotaPlanInput {
            lookback_days: 1,
            effective_lookback_days: 1,
            window_mode: WindowMode::RollingFallback,
            complete_iso_weeks_in_window: 0,
            strategy: QuotaPlannerStrategy::Balanced,
            target_utilization: 0.95,
            pool_capacity_7d_override: Some(Decimal::from(200)),
            skip_customized_users: false,
            effective_group_multiplier: 1.0,
            accounts: vec![],
            global_plan_samples: vec![],
            bound_users: vec![
                mk_user(1, None, None, false, vec![UserDailyPoint { day: d(2026, 12, 29), cost: 20.0 }]),
                mk_user(2, None, None, false, vec![UserDailyPoint { day: d(2026, 12, 30), cost: 20.0 }]),
            ],
            admin_daily_costs: vec![],
            other_historical_cost: Decimal::ZERO,
        });
        assert_eq!(fb_multi.recommendation.recommended_7d, Some(Decimal::from(95)));
        assert!(fb_multi.recommendation.recommended_1d.unwrap() > Decimal::ZERO);

        // Large-scale O(M log M) conservation check (M = 1000)
        let large_w: Vec<f64> = (0..1000).map(|i| if i % 5 == 0 { 0.0 } else { (i % 97) as f64 + 1.0 }).collect();
        let large_r: Vec<f64> = large_w.iter().map(|&w| 0.15 + 0.85 * (w / 97.0).min(1.0)).collect();
        let sol = solve_elastic_water_filling(&large_w, &large_r, 35_000.0);
        let eval = eval_elastic_total(sol, &large_w, &large_r);
        assert!((eval - 35_000.0).abs() < 1e-4, "large-scale conservation: {eval}");

        // Tiny-scale dense breakpoints (below EPS = 1e-9) must still conserve exact target
        let tiny_w = vec![5e-10; 1000];
        let tiny_r = vec![0.5; 1000];
        let tiny_sol = solve_elastic_water_filling(&tiny_w, &tiny_r, 1e-7);
        let tiny_eval = eval_elastic_total(tiny_sol, &tiny_w, &tiny_r);
        assert!((tiny_eval - 1e-7).abs() < 1e-13, "tiny-scale conservation: {tiny_eval}");
    }

    #[test]
    fn test_zero_capacity_still_computes_user_weights_and_n_eff() {
        let res = plan_group_quota(&GroupQuotaPlanInput {
            lookback_days: 7,
            effective_lookback_days: 7,
            window_mode: WindowMode::FullDays,
            complete_iso_weeks_in_window: 1,
            strategy: QuotaPlannerStrategy::Balanced,
            target_utilization: 0.95,
            pool_capacity_7d_override: None,
            skip_customized_users: false,
            effective_group_multiplier: 1.0,
            accounts: vec![],
            global_plan_samples: vec![],
            bound_users: vec![
                mk_user(
                    1,
                    None,
                    Some(500),
                    false,
                    vec![
                        UserDailyPoint { day: d(2026, 12, 7), cost: 200.0 },
                        UserDailyPoint { day: d(2026, 12, 8), cost: 200.0 },
                    ],
                ),
                mk_user(
                    2,
                    None,
                    Some(500),
                    false,
                    vec![UserDailyPoint { day: d(2026, 12, 7), cost: 100.0 }],
                ),
                mk_user(3, None, Some(500), false, vec![]),
            ],
            admin_daily_costs: vec![],
            other_historical_cost: Decimal::ZERO,
        });

        assert_eq!(res.recommendation.recommended_1d, None);
        assert_eq!(res.recommendation.recommended_7d, None);
        assert_eq!(res.simulation.target_user_count, 3);
        let u1 = res.simulation.users.iter().find(|u| u.user_id == 1).unwrap();
        let u2 = res.simulation.users.iter().find(|u| u.user_id == 2).unwrap();
        let u3 = res.simulation.users.iter().find(|u| u.user_id == 3).unwrap();
        assert!((u1.effective_weight_7d - 1.0).abs() < 1e-4, "heavy user weight: {}", u1.effective_weight_7d);
        assert!(u2.effective_weight_7d > 0.15 && u2.effective_weight_7d < 1.0, "mid user weight: {}", u2.effective_weight_7d);
        assert!((u3.effective_weight_7d - 0.15).abs() < 1e-4, "idle user weight: {}", u3.effective_weight_7d);
        assert!(
            res.recommendation.effective_active_users_7d < 3.0
                && res.recommendation.effective_active_users_7d > 1.0,
            "n_eff_7d should reflect actual weights even when capacity is $0, got {}",
            res.recommendation.effective_active_users_7d
        );
        assert!(
            res.recommendation.effective_active_users_1d < 3.0
                && res.recommendation.effective_active_users_1d > 1.0,
            "n_eff_1d should reflect actual weights even when capacity is $0, got {}",
            res.recommendation.effective_active_users_1d
        );

        // Serde wire-format regression: ensure `Observed7d` serializes with underscore to match frontend contract
        assert_eq!(
            serde_json::to_string(&CapacityEstimationSource::Observed7d).unwrap(),
            "\"observed_7d\""
        );
        assert_eq!(
            serde_json::to_string(&CapacityEstimationSource::PlanMedian).unwrap(),
            "\"plan_median\""
        );
        assert_eq!(
            serde_json::to_string(&CapacityEstimationSource::Unestimated).unwrap(),
            "\"unestimated\""
        );
        assert_eq!(
            serde_json::to_string(&CapacityEstimationSource::InactiveExcluded).unwrap(),
            "\"inactive_excluded\""
        );

        // Negative usage_7d_percent in breakdown must be sanitized to None
        let neg_pool = estimate_pool_capacity_7d(
            &[AccountCapacityInput {
                account_id: 99,
                name: "neg-pct".to_string(),
                auth_type: "oauth".to_string(),
                plan_type: Some("pro".to_string()),
                runtime_status: "active".to_string(),
                healthy_for_group: true,
                is_oauth_like: true,
                usage_7d_percent: Some(-5.0),
                snapshot_valid_for_estimation: false,
                window_minutes: 10_080,
                window_total_cost: Decimal::ZERO,
                effective_pause_7d_threshold: 0.0,
                group_share: 1.0,
                codex_7d_reset_at: None,
            }],
            &[],
            1.0,
        );
        assert_eq!(neg_pool.1[0].usage_7d_percent, None);
    }
}
