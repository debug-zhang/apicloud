use apicloud_core::config::{QuotaAutoPauseDefaults, SchedulerSettings};
use apicloud_core::domain::{AccountSnapshot, ProxySnapshot};
use apicloud_core::error::{AppError, AppResult, ErrorPhase};
use apicloud_redis::cache::GatewayCaches;
use apicloud_redis::client::RedisPool;
use apicloud_redis::lua::{
    StickyAcquireOutcome, acquire_topk_account, leave_sticky_wait_queue, try_acquire_sticky,
};
use apicloud_redis::state::get_account_concurrency_batch;
use chrono::Utc;
use rand::Rng;
use rust_decimal::prelude::ToPrimitive;
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::debug;

use crate::ewma::EwmaTracker;
use crate::quota_pause::evaluate_account_runtime;
use crate::snapshot::SnapshotStore;

/// RAII guard ensuring any waiting request removes itself from wait_order/wait_lease
/// even if the client disconnects (499) or the future is cancelled.
struct StickyWaitGuard {
    redis: Arc<RedisPool>,
    account_id: i64,
    req_id: String,
    active: bool,
}

impl StickyWaitGuard {
    fn disarm(&mut self) {
        self.active = false;
    }
}

impl Drop for StickyWaitGuard {
    fn drop(&mut self) {
        if self.active {
            let redis = self.redis.clone();
            let aid = self.account_id;
            let req_id = self.req_id.clone();
            tokio::spawn(async move {
                let _ = leave_sticky_wait_queue(&redis, aid, &req_id).await;
            });
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ScoredAccountPreview {
    pub account_id: i64,
    pub account_name: String,
    pub priority: i32,
    pub base_score: f64,
    pub weight: f64,
    pub probability: f64,
    pub load_rate: f64,
}

#[derive(Debug, Clone)]
pub struct ScheduleRequest {
    pub req_id: String,
    pub group_id: i64,
    pub model: String,
    pub require_oauth_only: bool,
    pub require_apikey_only: bool,
    pub exclude_free_plan: bool,
    /// When true, OAuth accounts marked `codex_cli_only` (or global `enforce_codex_cli_only`) are filtered out.
    pub exclude_codex_cli_only_oauth: bool,
    pub sticky_account_id: Option<i64>,
    pub response_account_id: Option<i64>,
    pub excluded_accounts: HashSet<i64>,
}

#[derive(Debug, Clone)]
pub struct ScheduledAccount {
    pub account: Arc<AccountSnapshot>,
    pub proxy: Option<Arc<ProxySnapshot>>,
    pub backup_proxy: Option<Arc<ProxySnapshot>>,
    pub via_sticky: bool,
}

/// 4-Layer Faithful OpenAI Account Scheduler:
///   Layer 1: previous_response_id pin
///   Layer 2/3: session_hash sticky with Phase-1 FIFO wait queue (2s short lease + PSUBSCRIBE + 500ms re-probe)
///   Layer 4: Efraimidis-Spirakis weighted random shuffle without replacement (w = (score - min) + 1)
///            passed to Phase-2 acquire_topk_account.lua (1 RTT)
pub struct AccountScheduler {
    pub snapshots: Arc<SnapshotStore>,
    pub ewma: Arc<EwmaTracker>,
    pub redis: Arc<RedisPool>,
    pub caches: Arc<GatewayCaches>,
}

impl AccountScheduler {
    pub fn new(
        snapshots: Arc<SnapshotStore>,
        ewma: Arc<EwmaTracker>,
        redis: Arc<RedisPool>,
        caches: Arc<GatewayCaches>,
    ) -> Self {
        Self {
            snapshots,
            ewma,
            redis,
            caches,
        }
    }

    pub async fn select_and_acquire(
        &self,
        req: &ScheduleRequest,
        sched_cfg: &SchedulerSettings,
        quota_cfg: &QuotaAutoPauseDefaults,
    ) -> AppResult<ScheduledAccount> {
        let snap = self.snapshots.load();
        let now = Utc::now();
        let now_sec = now.timestamp();

        let group_accounts = snap
            .by_group
            .get(&req.group_id)
            .map(|v| v.as_slice())
            .unwrap_or(&[]);

        // Filter eligible accounts in this group
        let mut eligible: Vec<Arc<AccountSnapshot>> = Vec::with_capacity(group_accounts.len());
        let mut skipped_summary: Vec<String> = Vec::new();
        for acc in group_accounts {
            if req.excluded_accounts.contains(&acc.id) {
                skipped_summary.push(format!("{}(excluded)", acc.id));
                continue;
            }
            if req.require_oauth_only && !acc.auth_type.is_codex_oauth_like() {
                skipped_summary.push(format!("{}(not_oauth)", acc.id));
                continue;
            }
            if req.require_apikey_only && acc.auth_type.is_codex_oauth_like() {
                skipped_summary.push(format!("{}(not_apikey)", acc.id));
                continue;
            }
            if req.exclude_free_plan && acc.is_free_plan() {
                skipped_summary.push(format!("{}(free_plan)", acc.id));
                continue;
            }
            if req.exclude_codex_cli_only_oauth
                && acc.auth_type.is_codex_oauth_like()
                && acc.codex_cli_only()
            {
                skipped_summary.push(format!("{}(codex_cli_only)", acc.id));
                continue;
            }
            let eval = evaluate_account_runtime(acc, quota_cfg, now);
            if !eval.schedulable_now {
                skipped_summary.push(format!(
                    "{}({:?}:{})",
                    acc.id,
                    eval.status,
                    eval.reason.as_deref().unwrap_or("-")
                ));
                continue;
            }
            eligible.push(acc.clone());
        }

        debug!(
            req_id = %req.req_id,
            group_id = req.group_id,
            model = %req.model,
            total = group_accounts.len(),
            eligible = eligible.len(),
            sticky_aid = ?req.sticky_account_id,
            resp_aid = ?req.response_account_id,
            skipped = ?skipped_summary,
            "Scheduler pool filtering completed"
        );

        if eligible.is_empty() {
            return Err(AppError::service_unavailable(
                ErrorPhase::Routing,
                "NO_AVAILABLE_ACCOUNTS",
                format!(
                    "No available OpenAI accounts supporting model {} in group {}",
                    req.model, req.group_id
                ),
                Some(5),
            ));
        }

        // Phase 1: Sticky target (Layer 1 response_id > Layer 3 session_hash)
        let preferred_id = req.response_account_id.or(req.sticky_account_id);
        if let Some(target_id) = preferred_id
            && let Some(target) = eligible.iter().find(|a| a.id == target_id)
        {
            let ewma = self.ewma.get(target.id);
            // Immediate Sticky Escape on consecutive 503/overload (#9183) OR sustained TTFT/error degradation
            let escaped = sched_cfg.sticky_escape_enabled
                && (ewma.overload_streak >= 1
                    || (ewma.samples >= 3
                        && (ewma.ttft_ms > sched_cfg.sticky_escape_ttft_ms
                            || ewma.error_rate > sched_cfg.sticky_escape_error_rate)));

            if escaped {
                debug!(
                    req_id = %req.req_id,
                    target_id,
                    overload_streak = ewma.overload_streak,
                    ttft_ms = ewma.ttft_ms as i64,
                    error_rate = ewma.error_rate,
                    "Sticky Escape triggered; bypassing degraded pinned account"
                );
            } else {
                let eff_conc = ewma
                    .effective_concurrency(target.concurrency, sched_cfg.adaptive_concurrency_enabled);
                if let Some(acquired) = self
                    .try_sticky_with_fifo_wait(
                        target,
                        eff_conc,
                        &req.req_id,
                        sched_cfg,
                        quota_cfg,
                        &snap.proxies,
                    )
                    .await?
                {
                    debug!(
                        req_id = %req.req_id,
                        account_id = target.id,
                        account_name = %target.name,
                        proxy_id = ?target.proxy_id,
                        eff_conc,
                        "Scheduler acquired sticky target account"
                    );
                    return Ok(acquired);
                }
                debug!(
                    req_id = %req.req_id,
                    target_id,
                    eff_conc,
                    "Sticky target saturated or wait-queue full; overflowing to Top-K"
                );
            }
        }

        // Phase 2: Weighted Top-K Overflow (1 pipelined concurrency read + Efraimidis-Spirakis shuffle + 1 RTT Lua)
        // F-092: pre-filter saturated accounts (cur_conc >= eff_conc) before taking Top-K so idle accounts are never starved!
        let ids: Vec<i64> = eligible.iter().map(|a| a.id).collect();
        let conc_map = get_account_concurrency_batch(&self.redis, &ids, now_sec)
            .await
            .unwrap_or_default();

        let unsaturated: Vec<Arc<AccountSnapshot>> = eligible
            .iter()
            .filter(|a| {
                let cur = conc_map.get(&a.id).copied().unwrap_or(0);
                let eff = self
                    .ewma
                    .get(a.id)
                    .effective_concurrency(a.concurrency, sched_cfg.adaptive_concurrency_enabled);
                cur < i64::from(eff)
            })
            .cloned()
            .collect();
        let pool_for_scoring = if unsaturated.is_empty() {
            &eligible
        } else {
            &unsaturated
        };

        let ranked = self.score_and_shuffle(pool_for_scoring, &conc_map, sched_cfg, quota_cfg, now);
        let top_k: Vec<(i64, i32)> = ranked
            .iter()
            .take(sched_cfg.lb_top_k.clamp(1, 8))
            .map(|a| {
                let eff = self
                    .ewma
                    .get(a.id)
                    .effective_concurrency(a.concurrency, sched_cfg.adaptive_concurrency_enabled);
                (a.id, eff)
            })
            .collect();

        let now_ms = Utc::now().timestamp_millis();
        if let Some(winner_id) = acquire_topk_account(
            &self.redis,
            &req.req_id,
            900,
            now_sec,
            now_ms,
            &top_k,
        )
        .await?
            && let Some(acc) = eligible.iter().find(|a| a.id == winner_id) {
                debug!(
                    req_id = %req.req_id,
                    account_id = acc.id,
                    account_name = %acc.name,
                    proxy_id = ?acc.proxy_id,
                    candidates = ?top_k,
                    "Scheduler acquired account via weighted Top-K"
                );
                return Ok(Self::wrap_scheduled(acc.clone(), &snap.proxies, false));
            }

        debug!(
            req_id = %req.req_id,
            group_id = req.group_id,
            candidates = ?top_k,
            "All Top-K candidate accounts at concurrency capacity"
        );

        Err(AppError::service_unavailable(
            ErrorPhase::Routing,
            "ACCOUNT_POOL_SATURATED",
            "All OpenAI accounts in this pool are currently at concurrency capacity",
            Some(3),
        ))
    }

    async fn try_sticky_with_fifo_wait(
        &self,
        target: &Arc<AccountSnapshot>,
        initial_effective_concurrency: i32,
        req_id: &str,
        sched_cfg: &SchedulerSettings,
        quota_cfg: &QuotaAutoPauseDefaults,
        proxies: &HashMap<i64, Arc<ProxySnapshot>>,
    ) -> AppResult<Option<ScheduledAccount>> {
        // When wait timeout is 0, probe once without enqueuing into wait_order
        let max_waiting = if sched_cfg.sticky_session_wait_timeout_seconds == 0 {
            0
        } else {
            sched_cfg.sticky_session_max_waiting
        };
        let deadline =
            Instant::now() + Duration::from_secs(sched_cfg.sticky_session_wait_timeout_seconds);
        let notifier = self.caches.slot_notifier(target.id);
        let mut wait_guard: Option<StickyWaitGuard> = None;
        let mut cur_eff_conc = initial_effective_concurrency;

        loop {
            let now = Utc::now();
            // Refresh live snapshot & EWMA while waiting so degraded/disabled accounts escape promptly
            if wait_guard.is_some() {
                let live_snap = self.snapshots.load();
                let Some(live_acc) = live_snap.by_id.get(&target.id) else {
                    break;
                };
                if !evaluate_account_runtime(live_acc, quota_cfg, now).schedulable_now {
                    break;
                }
                let ewma = self.ewma.get(target.id);
                if sched_cfg.sticky_escape_enabled
                    && (ewma.overload_streak >= 1
                        || (ewma.samples >= 3
                            && (ewma.ttft_ms > sched_cfg.sticky_escape_ttft_ms
                                || ewma.error_rate > sched_cfg.sticky_escape_error_rate)))
                {
                    break;
                }
                cur_eff_conc = ewma
                    .effective_concurrency(live_acc.concurrency, sched_cfg.adaptive_concurrency_enabled);
            }

            let outcome = try_acquire_sticky(
                &self.redis,
                target.id,
                req_id,
                cur_eff_conc,
                900,
                max_waiting,
                now.timestamp(),
                now.timestamp_millis(),
                2000, // 2s short lease heartbeat (anti-SIGKILL HOL block)
            )
            .await?;

            match outcome {
                StickyAcquireOutcome::Acquired { .. } => {
                    if let Some(mut g) = wait_guard.take() {
                        g.disarm();
                    }
                    return Ok(Some(Self::wrap_scheduled(target.clone(), proxies, true)));
                }
                StickyAcquireOutcome::WaitEnqueued { .. } | StickyAcquireOutcome::WaitKeep { .. } => {
                    if wait_guard.is_none() {
                        wait_guard = Some(StickyWaitGuard {
                            redis: self.redis.clone(),
                            account_id: target.id,
                            req_id: req_id.to_string(),
                            active: true,
                        });
                    }
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        break;
                    }
                    // Global PSUBSCRIBE wakeup OR 450..550ms fallback re-probe (prevents Lost Wakeup)
                    let jitter_ms = rand::rng().random_range(450u64..=550u64);
                    let sleep_dur = remaining.min(Duration::from_millis(jitter_ms));
                    tokio::select! {
                        _ = notifier.notified() => {}
                        _ = tokio::time::sleep(sleep_dur) => {}
                    }
                }
                StickyAcquireOutcome::WaitFull { .. } => {
                    break;
                }
            }
        }

        // Synchronously leave wait queue BEFORE falling through to Top-K acquisition
        if let Some(mut g) = wait_guard.take() {
            g.disarm();
            let _ = leave_sticky_wait_queue(&self.redis, target.id, req_id).await;
        }
        Ok(None)
    }

    fn wrap_scheduled(
        account: Arc<AccountSnapshot>,
        proxies: &HashMap<i64, Arc<ProxySnapshot>>,
        via_sticky: bool,
    ) -> ScheduledAccount {
        let proxy = account
            .proxy_id
            .and_then(|pid| proxies.get(&pid).cloned())
            .filter(|p| p.status == "active");
        let backup_proxy = proxy
            .as_ref()
            .and_then(|p| p.backup_proxy_id)
            .and_then(|bid| proxies.get(&bid).cloned())
            .filter(|p| p.status == "active");
        ScheduledAccount {
            account,
            proxy,
            backup_proxy,
            via_sticky,
        }
    }

    /// Compute weighted scores & perform Efraimidis-Spirakis weighted random shuffle without replacement.
    /// Strictly preserves `w_i = (score_i - min) + 1.0` probability distribution from srecloud/scheduler.md.
    pub fn score_and_shuffle(
        &self,
        candidates: &[Arc<AccountSnapshot>],
        conc_map: &HashMap<i64, i64>,
        cfg: &SchedulerSettings,
        quota_cfg: &QuotaAutoPauseDefaults,
        now: chrono::DateTime<Utc>,
    ) -> Vec<Arc<AccountSnapshot>> {
        if candidates.len() <= 1 {
            return candidates.to_vec();
        }
        if !cfg.weighted_enabled {
            // Strict tiered legacy mode: priority ASC -> load_rate ASC -> random tie break
            let mut rng = rand::rng();
            let mut tagged: Vec<(Arc<AccountSnapshot>, f64, u64)> = candidates
                .iter()
                .map(|a| {
                    let eff_conc = self
                        .ewma
                        .get(a.id)
                        .effective_concurrency(a.concurrency, cfg.adaptive_concurrency_enabled);
                    let lr = load_rate(a, eff_conc, conc_map);
                    (a.clone(), lr, rng.random::<u64>())
                })
                .collect();
            tagged.sort_by(|a, b| {
                a.0.priority
                    .cmp(&b.0.priority)
                    .then_with(|| a.1.total_cmp(&b.1))
                    .then_with(|| a.2.cmp(&b.2))
            });
            return tagged.into_iter().map(|(a, _, _)| a).collect();
        }

        let scored = compute_pool_scores(candidates, conc_map, &self.ewma, cfg, quota_cfg, now);
        // Take Top-K by base_score first, then Efraimidis-Spirakis weighted shuffle without replacement:
        // key_i = U_i^(1 / w_i), descending by key_i yields exact weighted sampling without replacement!
        let mut by_score: Vec<(usize, f64)> = scored
            .iter()
            .enumerate()
            .map(|(i, s)| (i, s.base_score))
            .collect();
        by_score.sort_by(|a, b| b.1.total_cmp(&a.1));

        let k = cfg.lb_top_k.max(1).min(by_score.len());
        let top_indices: Vec<usize> = by_score[..k].iter().map(|(i, _)| *i).collect();
        let min_score = top_indices
            .iter()
            .map(|&i| scored[i].base_score)
            .fold(f64::INFINITY, f64::min);

        let mut rng = rand::rng();
        let mut keyed: Vec<(usize, f64)> = top_indices
            .into_iter()
            .map(|i| {
                let w = ((scored[i].base_score - min_score) + 1.0).max(0.01);
                let u: f64 = rng.random_range(1e-12f64..1.0f64);
                let key = u.powf(1.0 / w);
                (i, key)
            })
            .collect();
        keyed.sort_by(|a, b| b.1.total_cmp(&a.1));

        keyed
            .into_iter()
            .map(|(i, _)| candidates[i].clone())
            .collect()
    }

    /// Preview exact closed-form selection probabilities for Admin Interactive Scheduler Simulator.
    pub fn preview_group_probabilities(
        &self,
        group_id: i64,
        conc_map: &HashMap<i64, i64>,
        cfg: &SchedulerSettings,
        quota_cfg: &QuotaAutoPauseDefaults,
    ) -> Vec<ScoredAccountPreview> {
        let snap = self.snapshots.load();
        let now = Utc::now();
        let eligible: Vec<Arc<AccountSnapshot>> = snap
            .by_group
            .get(&group_id)
            .map(|list| {
                list.iter()
                    .filter(|a| evaluate_account_runtime(a, quota_cfg, now).schedulable_now)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        if eligible.is_empty() {
            return Vec::new();
        }
        compute_pool_scores(&eligible, conc_map, &self.ewma, cfg, quota_cfg, now)
    }
}

fn load_rate(acc: &AccountSnapshot, effective_concurrency: i32, conc_map: &HashMap<i64, i64>) -> f64 {
    let active = *conc_map.get(&acc.id).unwrap_or(&0) as f64;
    let cap = (effective_concurrency.max(1) as f64) * acc.load_factor.to_f64().unwrap_or(1.0).max(0.1);
    ((active / cap) * 100.0).clamp(0.0, 100.0)
}

pub fn compute_pool_scores(
    candidates: &[Arc<AccountSnapshot>],
    conc_map: &HashMap<i64, i64>,
    ewma_tracker: &EwmaTracker,
    cfg: &SchedulerSettings,
    quota_cfg: &QuotaAutoPauseDefaults,
    now: chrono::DateTime<Utc>,
) -> Vec<ScoredAccountPreview> {
    let min_p = candidates.iter().map(|a| a.priority).min().unwrap_or(1) as f64;
    let max_p = candidates.iter().map(|a| a.priority).max().unwrap_or(1) as f64;
    let p_span = max_p - min_p;

    let mut items = Vec::with_capacity(candidates.len());
    for acc in candidates {
        let priority_factor = if p_span > 0.0 {
            1.0 - ((acc.priority as f64 - min_p) / p_span)
        } else {
            1.0
        };
        let ewma = ewma_tracker.get(acc.id);
        let eff_conc = ewma.effective_concurrency(acc.concurrency, cfg.adaptive_concurrency_enabled);
        let lr = load_rate(acc, eff_conc, conc_map);
        let load_factor = 1.0 - (lr / 100.0);
        let error_factor = (1.0 - ewma.error_rate).clamp(0.0, 1.0);
        let ttft_factor = (1.0 - (ewma.ttft_ms / 20_000.0)).clamp(0.0, 1.0);
        let queue_factor = 1.0;

        let eval = evaluate_account_runtime(acc, quota_cfg, now);
        let u7 = eval.effective_7d_percent.unwrap_or(0.0);
        let quota_headroom = (1.0 - (u7 / 100.0)).clamp(0.0, 1.0);
        // Reset proximity factor: accounts whose 7d window resets sooner get higher priority to burn remaining quota
        let reset_factor = acc
            .extra
            .get("codex_7d_reset_at")
            .and_then(|v| v.as_str())
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            .map(|dt| {
                let rem_secs = (dt.with_timezone(&Utc) - now).num_seconds().max(0) as f64;
                (1.0 - (rem_secs / 604_800.0)).clamp(0.0, 1.0)
            })
            .unwrap_or(0.0);
        let cost_factor = 1.0 / acc.rate_multiplier.to_f64().unwrap_or(1.0).max(0.1);

        let base_score = cfg.weight_priority * priority_factor
            + cfg.weight_load * load_factor
            + cfg.weight_queue * queue_factor
            + cfg.weight_error_rate * error_factor
            + cfg.weight_ttft * ttft_factor
            + cfg.weight_reset * reset_factor
            + cfg.weight_quota_headroom * quota_headroom
            + cfg.weight_upstream_cost * cost_factor;

        items.push(ScoredAccountPreview {
            account_id: acc.id,
            account_name: acc.name.clone(),
            priority: acc.priority,
            base_score,
            weight: 1.0,
            probability: 0.0,
            load_rate: lr,
        });
    }

    let min_score = items
        .iter()
        .map(|i| i.base_score)
        .fold(f64::INFINITY, f64::min);
    let mut total_w = 0.0;
    for item in &mut items {
        item.weight = ((item.base_score - min_score) + 1.0).max(0.01);
        total_w += item.weight;
    }
    if total_w > 0.0 {
        for item in &mut items {
            item.probability = item.weight / total_w;
        }
    }
    items
}

#[cfg(test)]
mod tests {
    use super::*;
    use apicloud_core::domain::AccountAuthType;
    use rust_decimal::Decimal;

    fn mk_acc(id: i64, priority: i32) -> Arc<AccountSnapshot> {
        Arc::new(AccountSnapshot {
            id,
            name: format!("acc-{id}"),
            auth_type: AccountAuthType::Oauth,
            status: "active".into(),
            error_message: None,
            credentials: serde_json::json!({}),
            extra: serde_json::json!({}),
            proxy_id: None,
            priority,
            concurrency: 6,
            load_factor: Decimal::ONE,
            rate_multiplier: Decimal::ONE,
            schedulable: true,
            expires_at: None,
            auto_pause_on_expired: true,
            rate_limit_reset_at: None,
            overload_until: None,
            temp_unschedulable_until: None,
            temp_unschedulable_reason: None,
            parent_account_id: None,
            quota_dimension: "global".into(),
            group_ids: vec![1],
        })
    }

    #[test]
    fn test_closed_form_two_tier_probabilities_match_srecloud() {
        // Two-tier pool (1x p1 + 1x p2) with Wp=3 => w=(Wp+1, 1) = (4, 1) => 80% / 20%!
        let accounts = vec![mk_acc(1, 1), mk_acc(2, 2)];
        let cfg = SchedulerSettings {
            weight_priority: 3.0,
            weight_load: 2.0,
            ..apicloud_core::config::RuntimeSettings::default().scheduler
        };
        let ewma = EwmaTracker::new();
        let quota_cfg = apicloud_core::config::RuntimeSettings::default().quota_auto_pause;
        let scored = compute_pool_scores(&accounts, &HashMap::new(), &ewma, &cfg, &quota_cfg, Utc::now());
        assert!((scored[0].probability - 0.80).abs() < 1e-6);
        assert!((scored[1].probability - 0.20).abs() < 1e-6);
    }
}
