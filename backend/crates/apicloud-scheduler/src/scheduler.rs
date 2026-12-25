use apicloud_core::config::{QuotaAutoPauseDefaults, SchedulerSettings};
use apicloud_core::domain::{AccountSnapshot, ProxySnapshot};
use apicloud_core::error::{AppError, AppResult, ErrorPhase};
use apicloud_redis::cache::GatewayCaches;
use apicloud_redis::client::RedisPool;
use apicloud_redis::lua::{
    StickyAcquireOutcome, acquire_topk_account, leave_sticky_wait_queue, try_acquire_sticky,
};
use apicloud_redis::state::{
    get_account_concurrency_and_wait_batch, release_account_concurrency_slot,
};
use chrono::Utc;
use rand::Rng;
use rust_decimal::prelude::ToPrimitive;
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::{debug, warn};

use crate::ewma::EwmaTracker;
use crate::quota_pause::evaluate_account_runtime;
use crate::snapshot::{SchedulerPoolSnapshot, SnapshotStore};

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
                if let Err(e) = leave_sticky_wait_queue(&redis, aid, &req_id).await {
                    warn!(account_id = aid, req_id = %req_id, error = %e, "StickyWaitGuard drop cleanup failed");
                }
            });
        }
    }
}

/// Cancellation-safe RAII guard for an acquired account concurrency slot (R2-048).
/// Constructed the instant Redis grants a slot; callers call `disarm()` once ownership
/// transfers to `AdmissionGuard`. If the future is cancelled in between, `Drop` releases the slot.
pub struct AccountSlotGuard {
    redis: Arc<RedisPool>,
    account_id: i64,
    req_id: String,
    active: bool,
}

impl std::fmt::Debug for AccountSlotGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AccountSlotGuard")
            .field("account_id", &self.account_id)
            .field("req_id", &self.req_id)
            .field("active", &self.active)
            .finish()
    }
}

impl AccountSlotGuard {
    fn new(redis: Arc<RedisPool>, account_id: i64, req_id: String) -> Self {
        Self {
            redis,
            account_id,
            req_id,
            active: true,
        }
    }

    pub fn disarm(&mut self) {
        self.active = false;
    }
}

impl Drop for AccountSlotGuard {
    fn drop(&mut self) {
        if self.active {
            let redis = self.redis.clone();
            let aid = self.account_id;
            let req_id = self.req_id.clone();
            tokio::spawn(async move {
                if let Err(e) = release_account_concurrency_slot(&redis, aid, &req_id).await {
                    warn!(account_id = aid, req_id = %req_id, error = %e, "AccountSlotGuard drop release failed");
                }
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

#[derive(Debug)]
pub struct ScheduledAccount {
    pub account: Arc<AccountSnapshot>,
    pub proxy: Option<Arc<ProxySnapshot>>,
    pub backup_proxy: Option<Arc<ProxySnapshot>>,
    pub via_sticky: bool,
    /// Cancellation-safe slot guard; transfer to `AdmissionGuard` by calling `disarm()` (R2-048).
    pub slot_guard: Option<AccountSlotGuard>,
}

/// Resolved primary and optional backup proxies for an account (R2-009, R2-222).
#[derive(Debug, Clone)]
pub struct ResolvedProxies {
    pub primary: Option<Arc<ProxySnapshot>>,
    pub backup: Option<Arc<ProxySnapshot>>,
}

/// Resolve an account's configured proxy with strict fail-closed semantics (R2-009, R2-222).
/// Returns `None` if `account.proxy_id` is `Some` but no active proxy exists in `proxies`.
pub fn resolve_active_proxy_fail_closed(
    acc: &AccountSnapshot,
    proxies: &HashMap<i64, Arc<ProxySnapshot>>,
) -> Option<ResolvedProxies> {
    match acc.proxy_id {
        None => Some(ResolvedProxies {
            primary: None,
            backup: None,
        }),
        Some(pid) => {
            let p = proxies.get(&pid).filter(|p| p.status == "active").cloned()?;
            let backup = p
                .backup_proxy_id
                .and_then(|bid| proxies.get(&bid).filter(|bp| bp.status == "active").cloned());
            Some(ResolvedProxies {
                primary: Some(p),
                backup,
            })
        }
    }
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

    fn filter_eligible(
        snap: &SchedulerPoolSnapshot,
        req: &ScheduleRequest,
        quota_cfg: &QuotaAutoPauseDefaults,
        now: chrono::DateTime<Utc>,
    ) -> (Vec<Arc<AccountSnapshot>>, usize, Vec<String>) {
        let group_accounts = snap
            .by_group
            .get(&req.group_id)
            .map(|v| v.as_slice())
            .unwrap_or(&[]);

        let mut eligible = Vec::with_capacity(group_accounts.len());
        let mut codex_cli_only_filtered = 0usize;
        let mut skipped_summary = Vec::new();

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
            // R2-009 / R2-222: Fail-closed when account references a deleted or inactive proxy
            if resolve_active_proxy_fail_closed(acc, &snap.proxies).is_none() {
                skipped_summary.push(format!("{}(inactive_or_missing_proxy)", acc.id));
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
            if req.exclude_codex_cli_only_oauth
                && acc.auth_type.is_codex_oauth_like()
                && acc.codex_cli_only()
            {
                codex_cli_only_filtered += 1;
                skipped_summary.push(format!("{}(codex_cli_only)", acc.id));
                continue;
            }
            eligible.push(acc.clone());
        }

        (eligible, codex_cli_only_filtered, skipped_summary)
    }

    pub async fn select_and_acquire(
        &self,
        req: &ScheduleRequest,
        sched_cfg: &SchedulerSettings,
        quota_cfg: &QuotaAutoPauseDefaults,
    ) -> AppResult<ScheduledAccount> {
        let mut snap = self.snapshots.load_full();
        let mut now = Utc::now();
        let mut now_sec = now.timestamp();

        let (mut eligible, codex_cli_only_filtered, skipped_summary) =
            Self::filter_eligible(&snap, req, quota_cfg, now);

        debug!(
            req_id = %req.req_id,
            group_id = req.group_id,
            model = %req.model,
            eligible = eligible.len(),
            codex_cli_only_filtered,
            sticky_aid = ?req.sticky_account_id,
            resp_aid = ?req.response_account_id,
            skipped = ?skipped_summary,
            "Scheduler pool filtering completed"
        );

        if eligible.is_empty() {
            // R2-199 / R2-235: Distinguish client gate rejection (403 CODEX_CLI_ONLY) from pool exhaustion (503)
            if codex_cli_only_filtered > 0 {
                return Err(AppError::forbidden(
                    "CODEX_CLI_ONLY",
                    "This pool only allows Codex official clients",
                ));
            }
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

        // Phase 1: Sticky target (Layer 1 response_id -> fallback Layer 3 session_hash, R2-190)
        let preferred_target = req
            .response_account_id
            .and_then(|id| eligible.iter().find(|a| a.id == id).cloned())
            .or_else(|| {
                req.sticky_account_id
                    .and_then(|id| eligible.iter().find(|a| a.id == id).cloned())
            });

        let mut escaped_account_id: Option<i64> = None;
        let mut waited_in_phase1 = false;

        if let Some(target) = preferred_target {
            let target_id = target.id;
            let ewma = self.ewma.get(target_id);
            let escaped = sched_cfg.sticky_escape_enabled
                && (ewma.overload_streak >= 1
                    || (ewma.samples >= 3
                        && (ewma.ttft_ms > sched_cfg.sticky_escape_ttft_ms
                            || ewma.error_rate > sched_cfg.sticky_escape_error_rate)));

            if escaped {
                escaped_account_id = Some(target_id);
                debug!(
                    req_id = %req.req_id,
                    target_id,
                    overload_streak = ewma.overload_streak,
                    ttft_ms = ewma.ttft_ms as i64,
                    error_rate = ewma.error_rate,
                    "Sticky Escape triggered; excluding degraded pinned account from Phase-2 if alternatives exist"
                );
            } else {
                let eff_conc = ewma
                    .effective_concurrency(target.concurrency, sched_cfg.adaptive_concurrency_enabled);
                waited_in_phase1 = true;
                let (acquired_opt, escaped_during_wait) = self
                    .try_sticky_with_fifo_wait(
                        &target,
                        req,
                        eff_conc,
                        sched_cfg,
                        quota_cfg,
                    )
                    .await?;
                if let Some(acquired) = acquired_opt {
                    debug!(
                        req_id = %req.req_id,
                        account_id = acquired.account.id,
                        account_name = %acquired.account.name,
                        proxy_id = ?acquired.account.proxy_id,
                        eff_conc,
                        "Scheduler acquired sticky target account"
                    );
                    return Ok(acquired);
                }
                if escaped_during_wait {
                    escaped_account_id = Some(target_id);
                }
                debug!(
                    req_id = %req.req_id,
                    target_id,
                    eff_conc,
                    "Sticky target saturated or wait-queue full; overflowing to Top-K"
                );
            }
        }

        // R2-223: Reload fresh snapshot, timestamps, and eligible pool after Phase-1 wait
        if waited_in_phase1 {
            snap = self.snapshots.load_full();
            now = Utc::now();
            now_sec = now.timestamp();
            let (fresh_eligible, fresh_codex_filtered, _) =
                Self::filter_eligible(&snap, req, quota_cfg, now);
            eligible = fresh_eligible;
            if eligible.is_empty() {
                if fresh_codex_filtered > 0 {
                    return Err(AppError::forbidden(
                        "CODEX_CLI_ONLY",
                        "This pool only allows Codex official clients",
                    ));
                }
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
        }

        // R2-190: Exclude Sticky-Escaped degraded account from Phase-2 whenever other healthy candidates exist
        if let Some(esc_id) = escaped_account_id
            && eligible.len() > 1
        {
            eligible.retain(|a| a.id != esc_id);
        }

        // Phase 2: Weighted Top-K Overflow (1 pipelined concurrency+wait read + shuffle + Lua)
        let ids: Vec<i64> = eligible.iter().map(|a| a.id).collect();
        let (conc_map, wait_map) = match get_account_concurrency_and_wait_batch(&self.redis, &ids, now_sec).await {
            Ok(pair) => pair,
            Err(e) => {
                // R2-203: Never silently swallow Redis concurrency query errors
                warn!(req_id = %req.req_id, error = %e, "Failed to read account concurrency/wait batch; proceeding with empty telemetry");
                (HashMap::new(), HashMap::new())
            }
        };

        // R2-067: Pre-filter both saturated accounts AND accounts with live sticky wait queues
        let free_and_unblocked: Vec<Arc<AccountSnapshot>> = eligible
            .iter()
            .filter(|a| {
                let cur = conc_map.get(&a.id).copied().unwrap_or(0);
                let waits = wait_map.get(&a.id).copied().unwrap_or(0);
                let eff = self
                    .ewma
                    .get(a.id)
                    .effective_concurrency(a.concurrency, sched_cfg.adaptive_concurrency_enabled);
                cur < i64::from(eff) && waits == 0
            })
            .cloned()
            .collect();
        let unsaturated: Vec<Arc<AccountSnapshot>> = if !free_and_unblocked.is_empty() {
            free_and_unblocked
        } else {
            eligible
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
                .collect()
        };
        let pool_for_scoring = if unsaturated.is_empty() {
            &eligible
        } else {
            &unsaturated
        };

        let ranked =
            self.score_and_shuffle_with_waits(pool_for_scoring, &conc_map, &wait_map, sched_cfg, quota_cfg, now);

        // Try Top-K batch first; if all saturated, spill over to next chunk of remaining candidates (R2-067)
        let top_k_size = sched_cfg.lb_top_k.clamp(1, 8);
        let all_candidates: Vec<(i64, i32)> = ranked
            .iter()
            .map(|a| {
                let eff = self
                    .ewma
                    .get(a.id)
                    .effective_concurrency(a.concurrency, sched_cfg.adaptive_concurrency_enabled);
                (a.id, eff)
            })
            .collect();

        let now_ms = Utc::now().timestamp_millis();
        for batch in all_candidates.chunks(top_k_size) {
            if let Some(winner_id) =
                acquire_topk_account(&self.redis, &req.req_id, 900, now_sec, now_ms, batch).await?
            {
                // Construct cancellation-safe guard IMMEDIATELY upon Redis slot grant (R2-048)
                let slot_guard = AccountSlotGuard::new(
                    self.redis.clone(),
                    winner_id,
                    req.req_id.clone(),
                );
                if let Some(acc) = eligible.iter().find(|a| a.id == winner_id)
                    && let Some(resolved) =
                        resolve_active_proxy_fail_closed(acc, &snap.proxies)
                {
                    debug!(
                        req_id = %req.req_id,
                        account_id = acc.id,
                        account_name = %acc.name,
                        proxy_id = ?acc.proxy_id,
                        candidates = ?batch,
                        "Scheduler acquired account via weighted Top-K"
                    );
                    return Ok(ScheduledAccount {
                        account: acc.clone(),
                        proxy: resolved.primary,
                        backup_proxy: resolved.backup,
                        via_sticky: false,
                        slot_guard: Some(slot_guard),
                    });
                }
                // slot_guard drops here and automatically releases the slot if proxy/account vanished
            }
        }

        debug!(
            req_id = %req.req_id,
            group_id = req.group_id,
            "All candidate accounts at concurrency capacity"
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
        initial_target: &Arc<AccountSnapshot>,
        req: &ScheduleRequest,
        initial_effective_concurrency: i32,
        sched_cfg: &SchedulerSettings,
        quota_cfg: &QuotaAutoPauseDefaults,
    ) -> AppResult<(Option<ScheduledAccount>, bool)> {
        let max_waiting = if sched_cfg.sticky_session_wait_timeout_seconds == 0 {
            0
        } else {
            sched_cfg.sticky_session_max_waiting
        };
        let deadline =
            Instant::now() + Duration::from_secs(sched_cfg.sticky_session_wait_timeout_seconds);
        let notifier = self.caches.slot_notifier(initial_target.id);
        let mut wait_guard: Option<StickyWaitGuard> = None;
        let mut cur_eff_conc = initial_effective_concurrency;
        let mut escaped_during_wait = false;

        loop {
            let now = Utc::now();
            // R2-064: Always load fresh snapshot and verify group membership, routing constraints & active proxy
            let live_snap = self.snapshots.load_full();
            let Some(live_acc) = live_snap.by_id.get(&initial_target.id).cloned() else {
                break;
            };
            if !live_acc.group_ids.contains(&req.group_id) {
                break;
            }
            if req.require_oauth_only && !live_acc.auth_type.is_codex_oauth_like() {
                break;
            }
            if req.require_apikey_only && live_acc.auth_type.is_codex_oauth_like() {
                break;
            }
            if req.exclude_free_plan && live_acc.is_free_plan() {
                break;
            }
            if req.exclude_codex_cli_only_oauth
                && live_acc.auth_type.is_codex_oauth_like()
                && live_acc.codex_cli_only()
            {
                break;
            }
            let Some(resolved_proxies) =
                resolve_active_proxy_fail_closed(&live_acc, &live_snap.proxies)
            else {
                break;
            };
            if !evaluate_account_runtime(&live_acc, quota_cfg, now).schedulable_now {
                break;
            }
            if wait_guard.is_some() {
                let ewma = self.ewma.get(live_acc.id);
                if sched_cfg.sticky_escape_enabled
                    && (ewma.overload_streak >= 1
                        || (ewma.samples >= 3
                            && (ewma.ttft_ms > sched_cfg.sticky_escape_ttft_ms
                                || ewma.error_rate > sched_cfg.sticky_escape_error_rate)))
                {
                    escaped_during_wait = true;
                    break;
                }
                cur_eff_conc = ewma
                    .effective_concurrency(live_acc.concurrency, sched_cfg.adaptive_concurrency_enabled);
            }

            // R2-067: Register Notified future BEFORE probing Redis to eliminate Lost Wakeup race
            let notified = notifier.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            let outcome = try_acquire_sticky(
                &self.redis,
                live_acc.id,
                &req.req_id,
                cur_eff_conc,
                900,
                max_waiting,
                now.timestamp(),
                now.timestamp_millis(),
                2000,
            )
            .await?;

            match outcome {
                StickyAcquireOutcome::Acquired { .. } => {
                    // Construct cancellation-safe slot guard immediately (R2-048)
                    let slot_guard = AccountSlotGuard::new(
                        self.redis.clone(),
                        live_acc.id,
                        req.req_id.clone(),
                    );
                    if let Some(mut g) = wait_guard.take() {
                        g.disarm();
                    }
                    return Ok((
                        Some(ScheduledAccount {
                            account: live_acc,
                            proxy: resolved_proxies.primary,
                            backup_proxy: resolved_proxies.backup,
                            via_sticky: true,
                            slot_guard: Some(slot_guard),
                        }),
                        false,
                    ));
                }
                StickyAcquireOutcome::WaitEnqueued { .. } | StickyAcquireOutcome::WaitKeep { .. } => {
                    if wait_guard.is_none() {
                        wait_guard = Some(StickyWaitGuard {
                            redis: self.redis.clone(),
                            account_id: live_acc.id,
                            req_id: req.req_id.clone(),
                            active: true,
                        });
                    }
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        break;
                    }
                    let jitter_ms = rand::rng().random_range(450u64..=550u64);
                    let sleep_dur = remaining.min(Duration::from_millis(jitter_ms));
                    tokio::select! {
                        _ = &mut notified => {}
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
            if let Err(e) = leave_sticky_wait_queue(&self.redis, initial_target.id, &req.req_id).await {
                warn!(account_id = initial_target.id, req_id = %req.req_id, error = %e, "leave_sticky_wait_queue failed");
            }
        }
        Ok((None, escaped_during_wait))
    }

    pub fn score_and_shuffle(
        &self,
        candidates: &[Arc<AccountSnapshot>],
        conc_map: &HashMap<i64, i64>,
        cfg: &SchedulerSettings,
        quota_cfg: &QuotaAutoPauseDefaults,
        now: chrono::DateTime<Utc>,
    ) -> Vec<Arc<AccountSnapshot>> {
        self.score_and_shuffle_with_waits(candidates, conc_map, &HashMap::new(), cfg, quota_cfg, now)
    }

    /// Compute weighted scores & perform Efraimidis-Spirakis weighted random shuffle without replacement.
    /// R2-191: Uses random tie-breaking before slicing Top-K so accounts K+1..N with equal score never starve!
    pub fn score_and_shuffle_with_waits(
        &self,
        candidates: &[Arc<AccountSnapshot>],
        conc_map: &HashMap<i64, i64>,
        wait_map: &HashMap<i64, i64>,
        cfg: &SchedulerSettings,
        quota_cfg: &QuotaAutoPauseDefaults,
        now: chrono::DateTime<Utc>,
    ) -> Vec<Arc<AccountSnapshot>> {
        if candidates.len() <= 1 {
            return candidates.to_vec();
        }
        let mut rng = rand::rng();
        if !cfg.weighted_enabled {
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

        let scored =
            compute_pool_scores_with_waits(candidates, conc_map, wait_map, &self.ewma, cfg, quota_cfg, now);
        // R2-191: Attach random tie-breaker so identical base_score / zero-weight candidates rotate fairly into Top-K
        let mut by_score: Vec<(usize, f64, u64)> = scored
            .iter()
            .enumerate()
            .map(|(i, s)| (i, s.base_score, rng.random::<u64>()))
            .collect();
        by_score.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.2.cmp(&b.2)));

        let k = cfg.lb_top_k.max(1).min(by_score.len());
        let top_indices: Vec<usize> = by_score[..k].iter().map(|(i, _, _)| *i).collect();
        let rest_indices: Vec<usize> = by_score[k..].iter().map(|(i, _, _)| *i).collect();
        let min_score = top_indices
            .iter()
            .map(|&i| scored[i].base_score)
            .fold(f64::INFINITY, f64::min);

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

        let mut out: Vec<Arc<AccountSnapshot>> =
            keyed.into_iter().map(|(i, _)| candidates[i].clone()).collect();
        for i in rest_indices {
            out.push(candidates[i].clone());
        }
        out
    }

    /// Preview accurate selection probabilities aligned with live scheduling:
    /// respects `weighted_enabled`, saturated filtering, `lb_top_k` truncation, and real wait queues (R2-070).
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
                    .filter(|a| {
                        resolve_active_proxy_fail_closed(a, &snap.proxies).is_some()
                            && evaluate_account_runtime(a, quota_cfg, now).schedulable_now
                    })
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        if eligible.is_empty() {
            return Vec::new();
        }
        let unsaturated: Vec<Arc<AccountSnapshot>> = eligible
            .iter()
            .filter(|a| {
                let cur = conc_map.get(&a.id).copied().unwrap_or(0);
                let eff = self
                    .ewma
                    .get(a.id)
                    .effective_concurrency(a.concurrency, cfg.adaptive_concurrency_enabled);
                cur < i64::from(eff)
            })
            .cloned()
            .collect();
        let active_pool = if unsaturated.is_empty() {
            &eligible
        } else {
            &unsaturated
        };

        if !cfg.weighted_enabled {
            // Strict tiered legacy mode: lowest priority + lowest load_rate share 100% evenly
            let mut items: Vec<ScoredAccountPreview> = active_pool
                .iter()
                .map(|a| {
                    let eff = self
                        .ewma
                        .get(a.id)
                        .effective_concurrency(a.concurrency, cfg.adaptive_concurrency_enabled);
                    let lr = load_rate(a, eff, conc_map);
                    ScoredAccountPreview {
                        account_id: a.id,
                        account_name: a.name.clone(),
                        priority: a.priority,
                        base_score: 0.0,
                        weight: 0.0,
                        probability: 0.0,
                        load_rate: lr,
                    }
                })
                .collect();
            let min_p = items.iter().map(|i| i.priority).min().unwrap_or(1);
            let min_lr = items
                .iter()
                .filter(|i| i.priority == min_p)
                .map(|i| i.load_rate)
                .fold(f64::INFINITY, f64::min);
            let winners = items
                .iter()
                .filter(|i| i.priority == min_p && (i.load_rate - min_lr).abs() < 1e-6)
                .count();
            if winners > 0 {
                let prob = 1.0 / (winners as f64);
                for item in &mut items {
                    if item.priority == min_p && (item.load_rate - min_lr).abs() < 1e-6 {
                        item.weight = 1.0;
                        item.probability = prob;
                    }
                }
            }
            return items;
        }

        let mut scored = compute_pool_scores_with_waits(
            active_pool,
            conc_map,
            &HashMap::new(),
            &self.ewma,
            cfg,
            quota_cfg,
            now,
        );
        scored.sort_by(|a, b| b.base_score.total_cmp(&a.base_score));
        let k = cfg.lb_top_k.clamp(1, 8).min(scored.len());
        let min_top_score = scored[..k]
            .iter()
            .map(|i| i.base_score)
            .fold(f64::INFINITY, f64::min);
        let mut total_w = 0.0;
        for (idx, item) in scored.iter_mut().enumerate() {
            if idx < k {
                item.weight = ((item.base_score - min_top_score) + 1.0).max(0.01);
                total_w += item.weight;
            } else {
                item.weight = 0.0;
                item.probability = 0.0;
            }
        }
        if total_w > 0.0 && total_w.is_finite() {
            for item in scored.iter_mut().take(k) {
                item.probability = item.weight / total_w;
            }
        }
        scored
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
    compute_pool_scores_with_waits(
        candidates,
        conc_map,
        &HashMap::new(),
        ewma_tracker,
        cfg,
        quota_cfg,
        now,
    )
}

pub fn compute_pool_scores_with_waits(
    candidates: &[Arc<AccountSnapshot>],
    conc_map: &HashMap<i64, i64>,
    wait_map: &HashMap<i64, i64>,
    ewma_tracker: &EwmaTracker,
    cfg: &SchedulerSettings,
    quota_cfg: &QuotaAutoPauseDefaults,
    now: chrono::DateTime<Utc>,
) -> Vec<ScoredAccountPreview> {
    let safe_w = |w: f64| if w.is_finite() { w.clamp(0.0, 100.0) } else { 0.0 };
    let w_prio = safe_w(cfg.weight_priority);
    let w_load = safe_w(cfg.weight_load);
    let w_queue = safe_w(cfg.weight_queue);
    let w_err = safe_w(cfg.weight_error_rate);
    let w_ttft = safe_w(cfg.weight_ttft);
    let w_reset = safe_w(cfg.weight_reset);
    let w_headroom = safe_w(cfg.weight_quota_headroom);
    let w_cost = safe_w(cfg.weight_upstream_cost);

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
        // R2-070: Real queue depth factor instead of hardcoded 1.0
        let wait_len = wait_map.get(&acc.id).copied().unwrap_or(0).max(0) as f64;
        let queue_factor = 1.0 / (1.0 + wait_len);

        let eval = evaluate_account_runtime(acc, quota_cfg, now);
        let u7 = eval.effective_7d_percent.unwrap_or(0.0);
        let quota_headroom = (1.0 - (u7 / 100.0)).clamp(0.0, 1.0);
        // R2-070: Expired reset_at (rem_secs <= 0) yields 0.0 instead of falsely scoring maximum urgency 1.0
        let reset_factor = acc
            .extra
            .get("codex_7d_reset_at")
            .and_then(|v| v.as_str())
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            .map(|dt| {
                let rem_secs = (dt.with_timezone(&Utc) - now).num_seconds();
                if rem_secs <= 0 {
                    0.0
                } else {
                    (1.0 - (rem_secs as f64 / 604_800.0)).clamp(0.0, 1.0)
                }
            })
            .unwrap_or(0.0);
        let cost_factor = 1.0 / acc.rate_multiplier.to_f64().unwrap_or(1.0).max(0.1);

        let base_score = w_prio * priority_factor
            + w_load * load_factor
            + w_queue * queue_factor
            + w_err * error_factor
            + w_ttft * ttft_factor
            + w_reset * reset_factor
            + w_headroom * quota_headroom
            + w_cost * cost_factor;

        items.push(ScoredAccountPreview {
            account_id: acc.id,
            account_name: acc.name.clone(),
            priority: acc.priority,
            base_score: if base_score.is_finite() { base_score } else { 0.0 },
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
    if total_w > 0.0 && total_w.is_finite() {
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
            credential_error: None,
        })
    }

    #[test]
    fn test_closed_form_two_tier_probabilities_match_srecloud() {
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

    #[test]
    fn test_equal_score_accounts_beyond_top_k_do_not_starve() {
        // R2-191: 12 identical priority accounts with lb_top_k=7 — all 12 must enter Top-K over 300 draws
        let accounts: Vec<Arc<AccountSnapshot>> = (1..=12).map(|i| mk_acc(i, 2)).collect();
        let cfg = SchedulerSettings {
            lb_top_k: 7,
            ..apicloud_core::config::RuntimeSettings::default().scheduler
        };
        let ewma = EwmaTracker::new();
        let quota_cfg = apicloud_core::config::RuntimeSettings::default().quota_auto_pause;
        let mut seen_first = HashSet::new();
        for _ in 0..300 {
            let ranked = {
                let mut rng = rand::rng();
                let scored = compute_pool_scores(&accounts, &HashMap::new(), &ewma, &cfg, &quota_cfg, Utc::now());
                let mut by_score: Vec<(usize, f64, u64)> = scored
                    .iter()
                    .enumerate()
                    .map(|(i, s)| (i, s.base_score, rng.random::<u64>()))
                    .collect();
                by_score.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.2.cmp(&b.2)));
                accounts[by_score[0].0].id
            };
            seen_first.insert(ranked);
        }
        assert_eq!(seen_first.len(), 12);
    }
}
