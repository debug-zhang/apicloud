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
use rand::RngExt;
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

    /// Filter out accounts temporarily tripped for `model` with fail-open fallback:
    /// when a non-empty eligible pool would become empty, return the unfiltered pool
    /// so transient per-model jitter never causes an artificial whole-pool 503.
    fn apply_model_transient_filter(
        &self,
        eligible: Vec<Arc<AccountSnapshot>>,
        model: &str,
    ) -> (Vec<Arc<AccountSnapshot>>, bool) {
        if eligible.is_empty() {
            return (eligible, false);
        }
        let filtered: Vec<Arc<AccountSnapshot>> = eligible
            .iter()
            .filter(|a| !self.ewma.is_model_temporarily_tripped(a.id, model))
            .cloned()
            .collect();
        if filtered.is_empty() {
            (eligible, true)
        } else {
            (filtered, false)
        }
    }

    /// Filter out accounts whose proxy is in WAF/IP collateral cooldown with fail-open fallback:
    /// when every eligible account shares a cooled-down proxy, return the unfiltered pool so
    /// a proxy-wide WAF event never causes an artificial whole-pool 503.
    fn apply_proxy_waf_filter(
        &self,
        eligible: Vec<Arc<AccountSnapshot>>,
    ) -> (Vec<Arc<AccountSnapshot>>, bool) {
        if eligible.is_empty() {
            return (eligible, false);
        }
        let filtered: Vec<Arc<AccountSnapshot>> = eligible
            .iter()
            .filter(|a| !a.proxy_id.is_some_and(|pid| self.ewma.is_proxy_waf_cooled_down(pid)))
            .cloned()
            .collect();
        if filtered.is_empty() {
            (eligible, true)
        } else {
            (filtered, false)
        }
    }

    /// Evaluate Sticky Escape for a pinned account (BE-02).
    /// - Hard degradation (`overload_streak >= 2` or `error_rate > sticky_escape_error_rate`) escapes unconditionally.
    /// - Pure TTFT escape (`overload_streak < 2 && error_rate <= threshold`) requires a meaningfully healthier
    ///   schedulable alternative in the same eligible pool (`alt.samples >= 3`, `alt.ttft_ms < target.ttft_ms * 0.7`,
    ///   `alt.ttft_ms <= sticky_escape_ttft_ms`, not overloaded/error-degraded) to prevent full-pool ping-pong escapes.
    pub fn should_sticky_escape(
        &self,
        target_id: i64,
        ewma: &crate::ewma::AccountHealthTelemetry,
        eligible: &[Arc<AccountSnapshot>],
        sched_cfg: &SchedulerSettings,
    ) -> bool {
        if !sched_cfg.sticky_escape_enabled {
            return false;
        }
        if ewma.overload_streak >= 2
            || (ewma.samples >= 3 && ewma.error_rate > sched_cfg.sticky_escape_error_rate)
        {
            return true;
        }
        if ewma.samples >= 3 && ewma.ttft_ms > sched_cfg.sticky_escape_ttft_ms {
            let max_alt_ttft = ewma.ttft_ms * 0.7;
            return eligible.iter().any(|alt| {
                if alt.id == target_id {
                    return false;
                }
                let alt_ewma = self.ewma.get(alt.id);
                alt_ewma.samples >= 3
                    && alt_ewma.overload_streak == 0
                    && alt_ewma.error_rate <= sched_cfg.sticky_escape_error_rate
                    && alt_ewma.ttft_ms < max_alt_ttft
                    && alt_ewma.ttft_ms <= sched_cfg.sticky_escape_ttft_ms
            });
        }
        false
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

        let (eligible, codex_cli_only_filtered, skipped_summary) =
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

        let (eligible, model_transient_fail_open) =
            self.apply_model_transient_filter(eligible, &req.model);
        if model_transient_fail_open {
            debug!(
                req_id = %req.req_id,
                group_id = req.group_id,
                model = %req.model,
                candidates = eligible.len(),
                "All eligible accounts tripped by model transient circuit breaker; failing open"
            );
        }

        let (mut eligible, proxy_waf_fail_open) = self.apply_proxy_waf_filter(eligible);
        if proxy_waf_fail_open {
            debug!(
                req_id = %req.req_id,
                group_id = req.group_id,
                model = %req.model,
                candidates = eligible.len(),
                "All eligible accounts on WAF-cooled proxies; failing open"
            );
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
            let escaped = self.should_sticky_escape(target_id, &ewma, &eligible, sched_cfg);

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
            let (filtered_after_wait, fail_open_after_wait) =
                self.apply_model_transient_filter(eligible, &req.model);
            eligible = filtered_after_wait;
            if fail_open_after_wait {
                debug!(
                    req_id = %req.req_id,
                    group_id = req.group_id,
                    model = %req.model,
                    candidates = eligible.len(),
                    "Post-wait pool fully tripped by model transient circuit breaker; failing open"
                );
            }
            let (proxy_filtered_after_wait, proxy_fail_open_after_wait) =
                self.apply_proxy_waf_filter(eligible);
            eligible = proxy_filtered_after_wait;
            if proxy_fail_open_after_wait {
                debug!(
                    req_id = %req.req_id,
                    group_id = req.group_id,
                    model = %req.model,
                    candidates = eligible.len(),
                    "Post-wait pool entirely on WAF-cooled proxies; failing open"
                );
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
                if self.ewma.is_model_temporarily_tripped(live_acc.id, &req.model) {
                    let (live_eligible, _, _) =
                        Self::filter_eligible(&live_snap, req, quota_cfg, now);
                    let (_, fail_open) =
                        self.apply_model_transient_filter(live_eligible, &req.model);
                    if !fail_open {
                        escaped_during_wait = true;
                        break;
                    }
                }
                let ewma = self.ewma.get(live_acc.id);
                let hard_escape = sched_cfg.sticky_escape_enabled
                    && (ewma.overload_streak >= 2
                        || (ewma.samples >= 3
                            && ewma.error_rate > sched_cfg.sticky_escape_error_rate));
                let ttft_escape = !hard_escape
                    && sched_cfg.sticky_escape_enabled
                    && ewma.samples >= 3
                    && ewma.ttft_ms > sched_cfg.sticky_escape_ttft_ms
                    && {
                        let (live_eligible, _, _) =
                            Self::filter_eligible(&live_snap, req, quota_cfg, now);
                        let (live_eligible, _) =
                            self.apply_model_transient_filter(live_eligible, &req.model);
                        self.should_sticky_escape(live_acc.id, &ewma, &live_eligible, sched_cfg)
                    };
                if hard_escape || ttft_escape {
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
        // Full-pool Efraimidis-Spirakis weighted random permutation without replacement:
        // every healthy candidate receives strictly positive shifted-linear weight so accounts
        // ranked beyond `lb_top_k` never suffer a 0% starvation cliff; `select_account` still
        // probes Redis Lua in `chunks(lb_top_k)` batches to keep each Lua call O(K).
        let min_score = scored
            .iter()
            .map(|s| s.base_score)
            .fold(f64::INFINITY, f64::min);

        let mut keyed: Vec<(usize, f64)> = scored
            .iter()
            .enumerate()
            .map(|(i, s)| {
                let w = ((s.base_score - min_score) + 1.0).max(0.01);
                let u: f64 = rng.random_range(1e-12f64..1.0f64);
                let key = u.powf(1.0 / w);
                (i, key)
            })
            .collect();
        keyed.sort_by(|a, b| b.1.total_cmp(&a.1));

        keyed.into_iter().map(|(i, _)| candidates[i].clone()).collect()
    }

    /// Preview accurate selection probabilities aligned with live scheduling:
    /// respects `weighted_enabled`, saturated filtering, full-pool positive weights, and real wait queues (R2-070, BE-19).
    pub fn preview_group_probabilities(
        &self,
        group_id: i64,
        conc_map: &HashMap<i64, i64>,
        wait_map: &HashMap<i64, i64>,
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
            wait_map,
            &self.ewma,
            cfg,
            quota_cfg,
            now,
        );
        scored.sort_by(|a, b| b.base_score.total_cmp(&a.base_score));
        let min_score = scored
            .iter()
            .map(|i| i.base_score)
            .fold(f64::INFINITY, f64::min);
        let mut total_w = 0.0;
        for item in &mut scored {
            item.weight = ((item.base_score - min_score) + 1.0).max(0.01);
            total_w += item.weight;
        }
        if total_w > 0.0 && total_w.is_finite() {
            for item in &mut scored {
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

    // Pre-pass: cache per-account EWMA/load_rate and aggregate per-proxy concurrency
    // so multi-account shared proxies mildly spread load toward less-loaded peers.
    let mut cached_stats = Vec::with_capacity(candidates.len());
    let mut proxy_acc_count: HashMap<i64, usize> = HashMap::new();
    let mut proxy_active: HashMap<i64, f64> = HashMap::new();
    let mut proxy_cap: HashMap<i64, f64> = HashMap::new();
    for acc in candidates {
        let ewma = ewma_tracker.get(acc.id);
        let eff_conc = ewma.effective_concurrency(acc.concurrency, cfg.adaptive_concurrency_enabled);
        let lr = load_rate(acc, eff_conc, conc_map);
        if let Some(pid) = acc.proxy_id {
            let active = (*conc_map.get(&acc.id).unwrap_or(&0)).max(0) as f64;
            let cap =
                (eff_conc.max(1) as f64) * acc.load_factor.to_f64().unwrap_or(1.0).max(0.1);
            *proxy_acc_count.entry(pid).or_insert(0) += 1;
            *proxy_active.entry(pid).or_insert(0.0) += active;
            *proxy_cap.entry(pid).or_insert(0.0) += cap;
        }
        cached_stats.push((ewma, lr));
    }

    let mut items = Vec::with_capacity(candidates.len());
    for (acc, (ewma, lr)) in candidates.iter().zip(cached_stats) {
        let priority_factor = if p_span > 0.0 {
            1.0 - ((acc.priority as f64 - min_p) / p_span)
        } else {
            1.0
        };
        let acc_load_factor = 1.0 - (lr / 100.0);
        let load_factor = match acc.proxy_id {
            Some(pid)
                if proxy_acc_count.get(&pid).copied().unwrap_or(0) >= 2
                    && proxy_active.get(&pid).copied().unwrap_or(0.0) > 0.0 =>
            {
                let p_active = proxy_active.get(&pid).copied().unwrap_or(0.0);
                let p_cap = proxy_cap.get(&pid).copied().unwrap_or(0.0).max(f64::EPSILON);
                let proxy_load_factor = 1.0 - (p_active / p_cap).clamp(0.0, 1.0);
                0.85 * acc_load_factor + 0.15 * proxy_load_factor
            }
            _ => acc_load_factor,
        };
        let error_factor = (1.0 - ewma.error_rate).clamp(0.0, 1.0);
        // Smooth exponential decay (tau=3500ms) keeps strong separation across 0.5s–15s+ links
        // without saturating slow accounts into an undifferentiated flat floor.
        let ttft_factor = if ewma.ttft_ms.is_finite() {
            (-ewma.ttft_ms.max(0.0) / 3_500.0).exp().clamp(0.0, 1.0)
        } else {
            0.0
        };
        // R2-070: Real queue depth factor instead of hardcoded 1.0
        let wait_len = wait_map.get(&acc.id).copied().unwrap_or(0).max(0) as f64;
        let queue_factor = 1.0 / (1.0 + wait_len);

        let eval = evaluate_account_runtime(acc, quota_cfg, now);
        let base_headroom = eval
            .effective_7d_percent
            .map(|u7| (1.0 - (u7 / 100.0)).clamp(0.0, 1.0))
            .unwrap_or(0.5);
        let quota_headroom = if eval
            .effective_5h_percent
            .is_some_and(|u5| (1.0 - (u5 / 100.0)) < 0.10)
        {
            base_headroom * 0.5
        } else {
            base_headroom
        };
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

    use apicloud_core::domain::ProxySnapshot;
    use apicloud_redis::state::{
        cleanup_account_redis_keys, get_account_concurrency_and_wait_batch,
    };
    use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    /// Deterministic bounded poll replacing fragile fixed sleeps after Drop slot releases.
    async fn wait_until_redis_slots_zero(redis: &RedisPool, aids: &[i64]) {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let (conc, wait) =
                get_account_concurrency_and_wait_batch(redis, aids, Utc::now().timestamp())
                    .await
                    .unwrap();
            if aids
                .iter()
                .all(|id| conc.get(id).copied().unwrap_or(0) == 0 && wait.get(id).copied().unwrap_or(0) == 0)
            {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for Redis conc/wait to reach 0 (tracked_accounts={})",
                aids.len()
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    async fn wait_until_conc_zero(redis: &RedisPool, aid: i64) {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let (conc, _) =
                get_account_concurrency_and_wait_batch(redis, &[aid], Utc::now().timestamp())
                    .await
                    .unwrap();
            if conc.get(&aid).copied().unwrap_or(0) == 0 {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for Redis conc[{aid}] == 0"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    async fn wait_until_waiter_enqueued(redis: &RedisPool, aid: i64) {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let (_, wait) =
                get_account_concurrency_and_wait_batch(redis, &[aid], Utc::now().timestamp())
                    .await
                    .unwrap();
            if wait.get(&aid).copied().unwrap_or(0) >= 1 {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for Redis wait[{aid}] >= 1"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    async fn wait_until_wait_zero(redis: &RedisPool, aid: i64) {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let (_, wait) =
                get_account_concurrency_and_wait_batch(redis, &[aid], Utc::now().timestamp())
                    .await
                    .unwrap();
            if wait.get(&aid).copied().unwrap_or(0) == 0 {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for Redis wait[{aid}] == 0"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    static NEXT_TEST_AID: AtomicI64 = AtomicI64::new(0);

    fn next_unique_aid() -> i64 {
        let base = 880_000_000i64 + (i64::from(std::process::id() % 1000) * 10_000);
        base + NEXT_TEST_AID.fetch_add(1, Ordering::Relaxed)
    }

    fn unique_req(tag: &str) -> String {
        format!("sched-{tag}-{}-{}", std::process::id(), rand::rng().random::<u64>())
    }

    fn mk_proxy(id: i64, status: &str, backup: Option<i64>) -> ProxySnapshot {
        ProxySnapshot {
            id,
            name: format!("proxy-{id}"),
            protocol: "http".into(),
            host: "1.2.3.4".into(),
            port: 8080,
            username: None,
            password_plain: None,
            status: status.into(),
            fallback_mode: "backup".into(),
            backup_proxy_id: backup,
        }
    }

    fn base_req(group_id: i64, req_id: String) -> ScheduleRequest {
        ScheduleRequest {
            req_id,
            group_id,
            model: "gpt-5.4".into(),
            require_oauth_only: false,
            require_apikey_only: false,
            exclude_free_plan: false,
            exclude_codex_cli_only_oauth: false,
            sticky_account_id: None,
            response_account_id: None,
            excluded_accounts: HashSet::new(),
        }
    }

    /// Connect to isolated test Redis (preferring TEST_REDIS_URL, falling back to local DB 10).
    async fn connect_test_redis() -> Arc<RedisPool> {
        let mut candidates = Vec::new();
        if let Ok(url) = std::env::var("TEST_REDIS_URL")
            && !url.trim().is_empty()
        {
            candidates.push(url);
        }
        candidates.push("redis://:apicloud_dev_redis_pass@127.0.0.1:6389/10".to_string());
        candidates.push("redis://127.0.0.1:6389/10".to_string());

        let mut last_err = None;
        for url in candidates {
            match RedisPool::connect(&url).await {
                Ok(pool) => return Arc::new(pool),
                Err(e) => last_err = Some(e),
            }
        }
        panic!("Failed to connect to local test Redis for scheduler tests: {last_err:?}");
    }

    /// Minimal in-memory RESP2 mock server for deterministic fault injection (no external Redis needed).
    async fn spawn_mock_resp_server(
        fail_zcount: bool,
        evalsha_reply: &'static str,
    ) -> (String, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let eval_hits = Arc::new(AtomicUsize::new(0));
        let hits_bg = eval_hits.clone();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let hits_conn = hits_bg.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let mut pending = Vec::new();
                    let mut subscribed = false;
                    loop {
                        let n = match sock.read(&mut buf).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => n,
                        };
                        pending.extend_from_slice(&buf[..n]);
                        while let Some((cmd, consumed)) = parse_resp_array(&pending) {
                            pending.drain(..consumed);
                            let name = cmd
                                .first()
                                .map(|s| s.to_ascii_uppercase())
                                .unwrap_or_default();
                            let reply: &[u8] = match name.as_str() {
                                "SUBSCRIBE" | "PSUBSCRIBE" => {
                                    subscribed = true;
                                    b"+OK\r\n"
                                }
                                "UNSUBSCRIBE" | "PUNSUBSCRIBE" => {
                                    subscribed = false;
                                    b"+OK\r\n"
                                }
                                "PING" => {
                                    if subscribed {
                                        b"*2\r\n$4\r\npong\r\n$0\r\n\r\n"
                                    } else {
                                        b"+PONG\r\n"
                                    }
                                }
                                "CLIENT" | "SELECT" | "AUTH" => b"+OK\r\n",
                                "ZCOUNT" | "ZCARD" => {
                                    if fail_zcount {
                                        b"-ERR injected concurrency failure\r\n"
                                    } else {
                                        b":0\r\n"
                                    }
                                }
                                "EVALSHA" | "EVAL" => {
                                    hits_conn.fetch_add(1, Ordering::AcqRel);
                                    evalsha_reply.as_bytes()
                                }
                                _ => b"+OK\r\n",
                            };
                            if sock.write_all(reply).await.is_err() {
                                return;
                            }
                        }
                    }
                });
            }
        });
        (format!("redis://127.0.0.1:{}", addr.port()), eval_hits)
    }

    fn parse_resp_array(data: &[u8]) -> Option<(Vec<String>, usize)> {
        if data.first() != Some(&b'*') {
            return None;
        }
        let crlf = data.windows(2).position(|w| w == b"\r\n")?;
        let count: usize = std::str::from_utf8(&data[1..crlf]).ok()?.parse().ok()?;
        let mut pos = crlf + 2;
        let mut items = Vec::with_capacity(count);
        for _ in 0..count {
            if pos >= data.len() || data[pos] != b'$' {
                return None;
            }
            let len_end = data[pos..].windows(2).position(|w| w == b"\r\n")? + pos;
            let blen: usize = std::str::from_utf8(&data[pos + 1..len_end]).ok()?.parse().ok()?;
            pos = len_end + 2;
            if pos + blen + 2 > data.len() {
                return None;
            }
            items.push(String::from_utf8_lossy(&data[pos..pos + blen]).into_owned());
            pos += blen + 2;
        }
        Some((items, pos))
    }

    #[test]
    fn test_resolve_active_proxy_fail_closed_matrix_r2_009_r2_222() {
        let mut proxies = HashMap::new();
        proxies.insert(10, Arc::new(mk_proxy(10, "active", Some(11))));
        proxies.insert(11, Arc::new(mk_proxy(11, "active", None)));
        proxies.insert(12, Arc::new(mk_proxy(12, "disabled", None)));
        proxies.insert(13, Arc::new(mk_proxy(13, "active", Some(12))));
        proxies.insert(14, Arc::new(mk_proxy(14, "active", Some(999))));

        // Direct account (proxy_id = None) -> Ok(None, None)
        let mut acc = (*mk_acc(1, 1)).clone();
        let direct = resolve_active_proxy_fail_closed(&acc, &proxies).unwrap();
        assert!(direct.primary.is_none());
        assert!(direct.backup.is_none());

        // Missing proxy_id -> fail-closed None
        acc.proxy_id = Some(999);
        assert!(resolve_active_proxy_fail_closed(&acc, &proxies).is_none());

        // Inactive proxy_id -> fail-closed None
        acc.proxy_id = Some(12);
        assert!(resolve_active_proxy_fail_closed(&acc, &proxies).is_none());

        // Active primary + active backup -> both resolved
        acc.proxy_id = Some(10);
        let both = resolve_active_proxy_fail_closed(&acc, &proxies).unwrap();
        assert_eq!(both.primary.unwrap().id, 10);
        assert_eq!(both.backup.unwrap().id, 11);

        // Active primary + disabled backup -> primary resolved, backup filtered out
        acc.proxy_id = Some(13);
        let p_only1 = resolve_active_proxy_fail_closed(&acc, &proxies).unwrap();
        assert_eq!(p_only1.primary.unwrap().id, 13);
        assert!(p_only1.backup.is_none());

        // Active primary + missing backup -> primary resolved, backup None
        acc.proxy_id = Some(14);
        let p_only2 = resolve_active_proxy_fail_closed(&acc, &proxies).unwrap();
        assert_eq!(p_only2.primary.unwrap().id, 14);
        assert!(p_only2.backup.is_none());
    }

    #[test]
    fn test_filter_eligible_covers_all_gates() {
        let now = Utc::now();
        let quota_cfg = apicloud_core::config::RuntimeSettings::default().quota_auto_pause;

        let mut a1_ok = (*mk_acc(1, 1)).clone();
        a1_ok.auth_type = AccountAuthType::Oauth;

        let mut a2_excluded = (*mk_acc(2, 1)).clone();
        a2_excluded.auth_type = AccountAuthType::Oauth;

        let mut a3_apikey = (*mk_acc(3, 1)).clone();
        a3_apikey.auth_type = AccountAuthType::Apikey;

        let mut a4_free = (*mk_acc(4, 1)).clone();
        a4_free.credentials = serde_json::json!({"plan_type": "free"});

        let mut a5_bad_proxy = (*mk_acc(5, 1)).clone();
        a5_bad_proxy.proxy_id = Some(999);

        let mut a6_paused = (*mk_acc(6, 1)).clone();
        a6_paused.schedulable = false;

        let mut a7_codex_only = (*mk_acc(7, 1)).clone();
        a7_codex_only.extra = serde_json::json!({"codex_cli_only": true});

        let snap = SchedulerPoolSnapshot::build(
            vec![a1_ok, a2_excluded, a3_apikey, a4_free, a5_bad_proxy, a6_paused, a7_codex_only],
            HashMap::new(),
        );

        // Missing group -> empty
        let empty_req = base_req(999, "r0".into());
        let (elig0, filtered0, _) = AccountScheduler::filter_eligible(&snap, &empty_req, &quota_cfg, now);
        assert!(elig0.is_empty());
        assert_eq!(filtered0, 0);

        // Filter oauth-only + exclude_free_plan + exclude_codex_cli_only + excluded_accounts
        let mut req = base_req(1, "r1".into());
        req.excluded_accounts.insert(2);
        req.require_oauth_only = true;
        req.exclude_free_plan = true;
        req.exclude_codex_cli_only_oauth = true;

        let (elig, codex_filtered, skipped) = AccountScheduler::filter_eligible(&snap, &req, &quota_cfg, now);
        assert_eq!(elig.len(), 1);
        assert_eq!(elig[0].id, 1);
        assert_eq!(codex_filtered, 1);
        assert_eq!(skipped.len(), 6);

        // Filter apikey-only selects only account 3
        let mut req_key = base_req(1, "r2".into());
        req_key.require_apikey_only = true;
        let (elig_key, _, _) = AccountScheduler::filter_eligible(&snap, &req_key, &quota_cfg, now);
        assert_eq!(elig_key.len(), 1);
        assert_eq!(elig_key[0].id, 3);
    }

    #[test]
    fn test_compute_pool_scores_all_dimensions_and_extreme_weights_r2_070() {
        let now = Utc::now();
        let quota_cfg = apicloud_core::config::RuntimeSettings::default().quota_auto_pause;
        let ewma = EwmaTracker::new();
        ewma.record_success(1, 1000.0);
        ewma.record_success(2, 18_000.0);
        ewma.record_error(2);

        let mut a1 = (*mk_acc(1, 1)).clone();
        a1.concurrency = 4;
        a1.load_factor = Decimal::new(5, 2); // 0.05 -> clamped to 0.1
        a1.rate_multiplier = Decimal::ZERO;  // 0 -> clamped to 0.1 -> cost_factor = 10.0
        a1.extra = serde_json::json!({
            "codex_usage_updated_at": now.to_rfc3339(),
            "codex_7d_used_percent": 10.0,
            "codex_7d_reset_at": (now + chrono::Duration::days(1)).to_rfc3339()
        });

        let mut a2 = (*mk_acc(2, 3)).clone();
        a2.concurrency = 4;
        a2.rate_multiplier = Decimal::from(2);
        a2.extra = serde_json::json!({
            "codex_usage_updated_at": now.to_rfc3339(),
            "codex_7d_used_percent": 70.0,
            // R2-070: Expired reset_at must yield reset_factor = 0.0 (not 1.0)
            "codex_7d_reset_at": (now - chrono::Duration::seconds(10)).to_rfc3339()
        });

        let accounts = vec![Arc::new(a1), Arc::new(a2)];
        let mut conc_map = HashMap::new();
        conc_map.insert(1, 0);
        conc_map.insert(2, 4); // 100% loaded
        let mut wait_map = HashMap::new();
        wait_map.insert(1, 0);
        wait_map.insert(2, 5); // R2-070: real wait queue depth reduces queue_factor to 1/6

        let cfg = apicloud_core::config::RuntimeSettings::default().scheduler;
        let scored = compute_pool_scores_with_waits(&accounts, &conc_map, &wait_map, &ewma, &cfg, &quota_cfg, now);
        assert_eq!(scored.len(), 2);
        assert!(scored[0].base_score > scored[1].base_score);
        assert!((scored[0].probability + scored[1].probability - 1.0).abs() < 1e-9);
        assert_eq!(scored[1].load_rate, 100.0);

        // R2-070: Verify wait_queue factor genuinely affects base_score
        let mut w_only_q = SchedulerSettings {
            weight_priority: 0.0,
            weight_load: 0.0,
            weight_queue: 10.0,
            weight_error_rate: 0.0,
            weight_ttft: 0.0,
            weight_reset: 0.0,
            weight_quota_headroom: 0.0,
            weight_upstream_cost: 0.0,
            ..cfg.clone()
        };
        let q_scored = compute_pool_scores_with_waits(&accounts, &HashMap::new(), &wait_map, &ewma, &w_only_q, &quota_cfg, now);
        assert!((q_scored[0].base_score - 10.0).abs() < 1e-9);
        assert!((q_scored[1].base_score - (10.0 / 6.0)).abs() < 1e-9);

        // R2-070: Verify expired reset_at yields 0.0 vs upcoming reset_at > 0.0
        w_only_q.weight_queue = 0.0;
        w_only_q.weight_reset = 5.0;
        let r_scored = compute_pool_scores_with_waits(&accounts, &HashMap::new(), &HashMap::new(), &ewma, &w_only_q, &quota_cfg, now);
        assert!(r_scored[0].base_score > 4.0); // 1d remaining out of 7d -> ~6/7 * 5
        assert_eq!(r_scored[1].base_score, 0.0);

        // R2-070: Extreme non-finite / 1e308 / negative weights never produce NaN or Inf
        let extreme_cfg = SchedulerSettings {
            weight_priority: 1e308,
            weight_load: f64::INFINITY,
            weight_queue: f64::NAN,
            weight_error_rate: f64::NEG_INFINITY,
            weight_ttft: -50.0,
            weight_reset: 1e308,
            weight_quota_headroom: 1e308,
            weight_upstream_cost: 1e308,
            ..cfg
        };
        let ext = compute_pool_scores_with_waits(&accounts, &conc_map, &wait_map, &ewma, &extreme_cfg, &quota_cfg, now);
        for item in &ext {
            assert!(item.base_score.is_finite());
            assert!(item.weight.is_finite() && item.weight > 0.0);
            assert!(item.probability.is_finite() && (0.0..=1.0).contains(&item.probability));
        }
        assert!((ext.iter().map(|i| i.probability).sum::<f64>() - 1.0).abs() < 1e-9);
    }

    #[test]
    fn test_compute_pool_scores_quota_headroom_missing_neutral_and_5h_penalty() {
        let now = Utc::now();
        let quota_cfg = apicloud_core::config::RuntimeSettings::default().quota_auto_pause;
        let ewma = EwmaTracker::new();
        let headroom_only_cfg = SchedulerSettings {
            weight_priority: 0.0,
            weight_load: 0.0,
            weight_queue: 0.0,
            weight_error_rate: 0.0,
            weight_ttft: 0.0,
            weight_reset: 0.0,
            weight_quota_headroom: 10.0,
            weight_upstream_cost: 0.0,
            ..apicloud_core::config::RuntimeSettings::default().scheduler
        };

        // Account 1: 7d used 20% -> headroom 0.8 -> score 8.0
        let mut a_low_7d = (*mk_acc(1, 1)).clone();
        a_low_7d.extra = serde_json::json!({
            "codex_usage_updated_at": now.to_rfc3339(),
            "codex_7d_used_percent": 20.0
        });
        // Account 2: missing 7d snapshot -> neutral headroom 0.5 -> score 5.0
        let a_missing = (*mk_acc(2, 1)).clone();
        // Account 3: 7d used 80% -> headroom 0.2 -> score 2.0
        let mut a_high_7d = (*mk_acc(3, 1)).clone();
        a_high_7d.extra = serde_json::json!({
            "codex_usage_updated_at": now.to_rfc3339(),
            "codex_7d_used_percent": 80.0
        });
        // Account 4: 7d used 20% (base 0.8) + 5h used 95% (<10% left) -> halved headroom 0.4 -> score 4.0
        let mut a_low_5h = (*mk_acc(4, 1)).clone();
        a_low_5h.extra = serde_json::json!({
            "codex_usage_updated_at": now.to_rfc3339(),
            "codex_7d_used_percent": 20.0,
            "codex_5h_used_percent": 95.0
        });
        // Account 5: missing 7d (base 0.5) + 5h used 95% -> halved headroom 0.25 -> score 2.5
        let mut a_missing_low_5h = (*mk_acc(5, 1)).clone();
        a_missing_low_5h.extra = serde_json::json!({
            "codex_usage_updated_at": now.to_rfc3339(),
            "codex_5h_used_percent": 95.0
        });
        // Account 6: 7d used 20% + 5h used 80% (>=10% left) -> unchanged headroom 0.8 -> score 8.0
        let mut a_ok_5h = (*mk_acc(6, 1)).clone();
        a_ok_5h.extra = serde_json::json!({
            "codex_usage_updated_at": now.to_rfc3339(),
            "codex_7d_used_percent": 20.0,
            "codex_5h_used_percent": 80.0
        });

        let accounts = vec![
            Arc::new(a_low_7d),
            Arc::new(a_missing),
            Arc::new(a_high_7d),
            Arc::new(a_low_5h),
            Arc::new(a_missing_low_5h),
            Arc::new(a_ok_5h),
        ];
        let scored = compute_pool_scores_with_waits(
            &accounts,
            &HashMap::new(),
            &HashMap::new(),
            &ewma,
            &headroom_only_cfg,
            &quota_cfg,
            now,
        );
        assert!((scored[0].base_score - 8.0).abs() < 1e-9);
        assert!((scored[1].base_score - 5.0).abs() < 1e-9);
        assert!((scored[2].base_score - 2.0).abs() < 1e-9);
        assert!(scored[1].base_score < scored[0].base_score && scored[1].base_score > scored[2].base_score);
        assert!((scored[3].base_score - 4.0).abs() < 1e-9);
        assert!((scored[4].base_score - 2.5).abs() < 1e-9);
        assert!((scored[5].base_score - 8.0).abs() < 1e-9);
    }

    #[tokio::test]
    async fn test_score_and_shuffle_distribution_and_preview_modes() {
        let (mock_url, _) =
            spawn_mock_resp_server(false, "*2\r\n$9\r\nPOOL_FULL\r\n$1\r\n0\r\n").await;
        let redis = Arc::new(RedisPool::connect(&mock_url).await.unwrap());
        let store = Arc::new(SnapshotStore::new());
        let ewma = Arc::new(EwmaTracker::new());
        let caches = Arc::new(GatewayCaches::new());
        let sched = AccountScheduler::new(store.clone(), ewma.clone(), redis, caches);

        let now = Utc::now();
        let quota_cfg = apicloud_core::config::RuntimeSettings::default().quota_auto_pause;
        let cfg = apicloud_core::config::RuntimeSettings::default().scheduler;

        // 0 and 1 candidate short-circuit
        assert!(sched.score_and_shuffle(&[], &HashMap::new(), &cfg, &quota_cfg, now).is_empty());
        let one = vec![mk_acc(1, 1)];
        assert_eq!(sched.score_and_shuffle(&one, &HashMap::new(), &cfg, &quota_cfg, now).len(), 1);

        // Weighted two-tier distribution check (theoretical 0.80 vs 0.20)
        let two = vec![mk_acc(1, 1), mk_acc(2, 2)];
        let mut p1_wins = 0usize;
        for _ in 0..3000 {
            let ranked = sched.score_and_shuffle(&two, &HashMap::new(), &cfg, &quota_cfg, now);
            assert_eq!(ranked.len(), 2);
            if ranked[0].id == 1 {
                p1_wins += 1;
            }
        }
        let ratio = p1_wins as f64 / 3000.0;
        assert!(
            (0.75..=0.85).contains(&ratio),
            "expected weighted p1 ratio near 0.80, got {ratio:.4}"
        );

        // R2-191: Actual score_and_shuffle on 12 equal-score accounts with lb_top_k=7 never starves accounts 8..12
        let twelve: Vec<Arc<AccountSnapshot>> = (1..=12).map(|i| mk_acc(i, 2)).collect();
        let mut seen_first = HashSet::new();
        for _ in 0..400 {
            let ranked = sched.score_and_shuffle(&twelve, &HashMap::new(), &cfg, &quota_cfg, now);
            assert_eq!(ranked.len(), 12);
            seen_first.insert(ranked[0].id);
        }
        assert_eq!(seen_first.len(), 12);

        // Unweighted mode sorts strictly by priority ASC, then load_rate ASC, with random tie-break
        let unweighted_cfg = SchedulerSettings {
            weighted_enabled: false,
            ..cfg.clone()
        };
        let three = vec![mk_acc(1, 2), mk_acc(2, 1), mk_acc(3, 1)];
        let mut conc = HashMap::new();
        conc.insert(2, 3); // 50% load
        conc.insert(3, 0); // 0% load
        let ranked_unw = sched.score_and_shuffle(&three, &conc, &unweighted_cfg, &quota_cfg, now);
        assert_eq!(ranked_unw[0].id, 3);
        assert_eq!(ranked_unw[1].id, 2);
        assert_eq!(ranked_unw[2].id, 1);

        // preview_group_probabilities: empty group -> []
        let empty_waits = HashMap::new();
        assert!(sched.preview_group_probabilities(999, &HashMap::new(), &empty_waits, &cfg, &quota_cfg).is_empty());

        // Populate snapshot with 10 accounts (3 priority=1, 7 priority=2)
        let mut raw_accs: Vec<AccountSnapshot> = (1..=3).map(|i| (*mk_acc(i, 1)).clone()).collect();
        raw_accs.extend((4..=10).map(|i| (*mk_acc(i, 2)).clone()));
        store.swap(SchedulerPoolSnapshot::build(raw_accs, HashMap::new()));

        // Full-pool weighted preview: even with lb_top_k=4, all 10 healthy candidates get positive
        // shifted-linear probability summing to 1.0 (priority=1 dominates priority=2, zero starvation cliff).
        let top4_cfg = SchedulerSettings { lb_top_k: 4, ..cfg.clone() };
        let prev_w = sched.preview_group_probabilities(1, &HashMap::new(), &empty_waits, &top4_cfg, &quota_cfg);
        assert_eq!(prev_w.len(), 10);
        let total_sum: f64 = prev_w.iter().map(|p| p.probability).sum();
        assert!((total_sum - 1.0).abs() < 1e-9);
        assert!(prev_w[0].probability > prev_w[9].probability);
        for item in &prev_w {
            assert!(item.weight > 0.0, "account {} must not starve", item.account_id);
            assert!(item.probability > 0.0, "account {} must have positive prob", item.account_id);
        }

        // 11 equal-priority accounts where accounts 8..=11 had slower TTFT still enter slot 0
        // under full-pool Efraimidis-Spirakis sampling (eliminating the K+1..N 0% starvation cliff).
        let eleven: Vec<Arc<AccountSnapshot>> = (1..=11).map(|i| mk_acc(i, 1)).collect();
        for i in 1..=7 {
            ewma.record_success(i, 2000.0);
        }
        for i in 8..=11 {
            ewma.record_success(i, 8000.0);
        }
        let mut slow_tail_hits = 0usize;
        for _ in 0..500 {
            let ranked = sched.score_and_shuffle(&eleven, &HashMap::new(), &cfg, &quota_cfg, now);
            if ranked[0].id >= 8 {
                slow_tail_hits += 1;
            }
        }
        assert!(
            slow_tail_hits > 0,
            "slower tail accounts beyond lb_top_k=7 must still receive non-zero traffic"
        );
        for i in 1..=11 {
            ewma.reset_account(i);
        }

        // BE-19: Non-zero wait_map lowers base_score and probability of queued account
        let mut wait_map_preview = HashMap::new();
        wait_map_preview.insert(1, 5);
        let prev_with_wait = sched.preview_group_probabilities(
            1,
            &HashMap::new(),
            &wait_map_preview,
            &top4_cfg,
            &quota_cfg,
        );
        let p_queued = prev_with_wait.iter().find(|p| p.account_id == 1).unwrap();
        let p_free = prev_with_wait.iter().find(|p| p.account_id == 2).unwrap();
        assert!(
            p_queued.base_score < p_free.base_score,
            "BE-19: queued account base_score ({}) must be lower than idle peer ({})",
            p_queued.base_score,
            p_free.base_score
        );
        assert!(
            p_queued.probability < p_free.probability,
            "BE-19: queued account probability ({}) must be lower than idle peer ({})",
            p_queued.probability,
            p_free.probability
        );

        // Unweighted preview shares 100% evenly among lowest-priority + lowest-load winners
        let prev_unw = sched.preview_group_probabilities(1, &HashMap::new(), &empty_waits, &unweighted_cfg, &quota_cfg);
        let winners: Vec<_> = prev_unw.iter().filter(|p| p.probability > 0.0).collect();
        assert_eq!(winners.len(), 3);
        for w in winners {
            assert!((w.probability - (1.0 / 3.0)).abs() < 1e-9);
        }

        // Saturated accounts are excluded when unsaturated exist; when ALL saturated, falls back to all eligible
        let mut all_sat = HashMap::new();
        for id in 1..=10 {
            all_sat.insert(id, 6);
        }
        let prev_all_sat = sched.preview_group_probabilities(1, &all_sat, &empty_waits, &top4_cfg, &quota_cfg);
        assert_eq!(prev_all_sat.len(), 10);
        all_sat.insert(1, 0); // only account 1 unsaturated
        let prev_one_free = sched.preview_group_probabilities(1, &all_sat, &empty_waits, &top4_cfg, &quota_cfg);
        assert_eq!(prev_one_free.len(), 1);
        assert_eq!(prev_one_free[0].account_id, 1);
        assert!((prev_one_free[0].probability - 1.0).abs() < 1e-9);
    }

    #[tokio::test]
    async fn test_select_and_acquire_redis_fault_degradation_r2_203() {
        // Inject Redis ZCOUNT/ZCARD error while EVALSHA succeeds -> scheduler degrades gracefully with warn!
        let aid = 77701i64;
        let (mock_url, _) = spawn_mock_resp_server(
            true,
            "*2\r\n$8\r\nACQUIRED\r\n$5\r\n77701\r\n",
        )
        .await;
        let redis = Arc::new(RedisPool::connect(&mock_url).await.unwrap());
        let store = Arc::new(SnapshotStore::new());
        store.swap(SchedulerPoolSnapshot::build(vec![(*mk_acc(aid, 1)).clone()], HashMap::new()));
        let sched = AccountScheduler::new(
            store,
            Arc::new(EwmaTracker::new()),
            redis,
            Arc::new(GatewayCaches::new()),
        );
        let cfg = apicloud_core::config::RuntimeSettings::default().scheduler;
        let quota_cfg = apicloud_core::config::RuntimeSettings::default().quota_auto_pause;

        let req = base_req(1, unique_req("mock-degrade"));
        let mut got = sched.select_and_acquire(&req, &cfg, &quota_cfg).await.unwrap();
        assert_eq!(got.account.id, aid);
        assert!(!got.via_sticky);
        let guard_dbg = format!("{:?}", got.slot_guard);
        assert!(guard_dbg.contains("AccountSlotGuard"));
        got.slot_guard.as_mut().unwrap().disarm();
    }

    #[tokio::test]
    async fn test_select_and_acquire_empty_pool_codex_only_403_and_slot_guard_drop() {
        let redis = connect_test_redis().await;
        let store = Arc::new(SnapshotStore::new());
        let ewma = Arc::new(EwmaTracker::new());
        let caches = Arc::new(GatewayCaches::new());
        let sched = AccountScheduler::new(store.clone(), ewma, redis.clone(), caches);
        let cfg = apicloud_core::config::RuntimeSettings::default().scheduler;
        let quota_cfg = apicloud_core::config::RuntimeSettings::default().quota_auto_pause;

        // 1. Empty pool -> 503 NO_AVAILABLE_ACCOUNTS
        let err_empty = sched
            .select_and_acquire(&base_req(1, unique_req("empty")), &cfg, &quota_cfg)
            .await
            .unwrap_err();
        assert_eq!(err_empty.status_code(), 503);

        // 2. R2-199 / R2-235: Only codex_cli_only accounts filtered out -> 403 CODEX_CLI_ONLY
        let aid1 = next_unique_aid();
        let mut acc_codex = (*mk_acc(aid1, 1)).clone();
        acc_codex.extra = serde_json::json!({"codex_cli_only": true});
        acc_codex.proxy_id = Some(501);
        let mut proxies = HashMap::new();
        proxies.insert(501, mk_proxy(501, "active", Some(502)));
        proxies.insert(502, mk_proxy(502, "active", None));
        store.swap(SchedulerPoolSnapshot::build(vec![acc_codex.clone()], proxies.clone()));

        let mut req_sdk = base_req(1, unique_req("sdk403"));
        req_sdk.exclude_codex_cli_only_oauth = true;
        let err_403 = sched.select_and_acquire(&req_sdk, &cfg, &quota_cfg).await.unwrap_err();
        assert_eq!(err_403.status_code(), 403);
        assert!(matches!(err_403, AppError::Api { ref code, .. } if code == "CODEX_CLI_ONLY"));

        // 3. R2-048: Acquired AccountSlotGuard automatically releases slot on Drop when not disarmed
        let _ = cleanup_account_redis_keys(&redis, aid1).await;
        let req_codex = base_req(1, unique_req("guard-drop"));
        {
            let got = sched.select_and_acquire(&req_codex, &cfg, &quota_cfg).await.unwrap();
            assert_eq!(got.account.id, aid1);
            assert_eq!(got.proxy.as_ref().unwrap().id, 501);
            assert_eq!(got.backup_proxy.as_ref().unwrap().id, 502);
            let (conc, _) = get_account_concurrency_and_wait_batch(&redis, &[aid1], Utc::now().timestamp())
                .await
                .unwrap();
            assert_eq!(conc.get(&aid1).copied().unwrap_or(0), 1);
            // Drop without disarm() -> spawns async slot release
        }
        wait_until_redis_slots_zero(&redis, &[aid1]).await;
        let _ = cleanup_account_redis_keys(&redis, aid1).await;
    }

    #[tokio::test]
    async fn test_sticky_hit_fallback_escape_and_topk_spillover_saturation() {
        let redis = connect_test_redis().await;
        let aid1 = next_unique_aid();
        let aid2 = next_unique_aid();
        let aid3 = next_unique_aid();
        for id in [aid1, aid2, aid3] {
            let _ = cleanup_account_redis_keys(&redis, id).await;
        }

        let mut a1 = (*mk_acc(aid1, 1)).clone();
        a1.concurrency = 1;
        let mut a2 = (*mk_acc(aid2, 2)).clone();
        a2.concurrency = 1;
        let mut a3 = (*mk_acc(aid3, 3)).clone();
        a3.concurrency = 1;

        let store = Arc::new(SnapshotStore::new());
        store.swap(SchedulerPoolSnapshot::build(vec![a1.clone(), a2.clone(), a3.clone()], HashMap::new()));
        let ewma = Arc::new(EwmaTracker::new());
        let caches = Arc::new(GatewayCaches::new());
        let sched = AccountScheduler::new(store.clone(), ewma.clone(), redis.clone(), caches);
        let mut cfg = apicloud_core::config::RuntimeSettings::default().scheduler;
        cfg.lb_top_k = 2;
        cfg.sticky_session_wait_timeout_seconds = 0; // disable wait queue for immediate spillover checks
        cfg.sticky_escape_ttft_ms = 25_000.0; // pin explicit threshold so test is independent of default tuning
        let quota_cfg = apicloud_core::config::RuntimeSettings::default().quota_auto_pause;

        // 1. Layer 1 response_account_id takes precedence over sticky_account_id
        let mut req_l1 = base_req(1, unique_req("l1"));
        req_l1.response_account_id = Some(aid2);
        req_l1.sticky_account_id = Some(aid1);
        let got_l1 = sched.select_and_acquire(&req_l1, &cfg, &quota_cfg).await.unwrap();
        assert!(got_l1.via_sticky);
        assert_eq!(got_l1.account.id, aid2);
        drop(got_l1);
        wait_until_redis_slots_zero(&redis, &[aid2]).await;

        // 2. R2-190: When response_account_id is unavailable, falls back to sticky_account_id
        let mut req_fb = base_req(1, unique_req("l1-fb"));
        req_fb.response_account_id = Some(999_999_999);
        req_fb.sticky_account_id = Some(aid3);
        let got_fb = sched.select_and_acquire(&req_fb, &cfg, &quota_cfg).await.unwrap();
        assert!(got_fb.via_sticky);
        assert_eq!(got_fb.account.id, aid3);
        drop(got_fb);
        wait_until_redis_slots_zero(&redis, &[aid3]).await;

        // 3. R2-190: Sticky Escape requires overload_streak >= 2 (single transient overload stays sticky)
        ewma.record_overload(aid1);
        let mut req_single_ov = base_req(1, unique_req("no-esc-single-ov"));
        req_single_ov.sticky_account_id = Some(aid1);
        let got_single_ov = sched.select_and_acquire(&req_single_ov, &cfg, &quota_cfg).await.unwrap();
        assert!(got_single_ov.via_sticky, "single overload_streak=1 must stay sticky");
        assert_eq!(got_single_ov.account.id, aid1);
        drop(got_single_ov);
        wait_until_redis_slots_zero(&redis, &[aid1]).await;

        // Second consecutive overload (overload_streak >= 2) triggers Sticky Escape & excludes degraded account in Phase-2
        ewma.record_overload(aid1);
        for i in 0..10 {
            let mut req_esc = base_req(1, unique_req(&format!("esc-ov-{i}")));
            req_esc.sticky_account_id = Some(aid1);
            let got = sched.select_and_acquire(&req_esc, &cfg, &quota_cfg).await.unwrap();
            assert!(!got.via_sticky);
            assert_ne!(got.account.id, aid1, "degraded sticky account must be excluded in Phase-2");
            let picked_id = got.account.id;
            drop(got);
            wait_until_redis_slots_zero(&redis, &[picked_id]).await;
        }
        // BE-02: Pure TTFT Sticky Escape requires a meaningfully healthier peer (samples>=3, <0.7*target, <=threshold).
        // (a) When no peer has >=3 samples, do NOT ping-pong escape.
        ewma.reset_account(aid1);
        ewma.reset_account(aid2);
        ewma.reset_account(aid3);
        for _ in 0..3 {
            ewma.record_success(aid1, 35_000.0);
        }
        let mut req_no_peer_samples = base_req(1, unique_req("no-esc-cold-peers"));
        req_no_peer_samples.sticky_account_id = Some(aid1);
        let got_cold = sched.select_and_acquire(&req_no_peer_samples, &cfg, &quota_cfg).await.unwrap();
        assert!(got_cold.via_sticky, "BE-02: must not pure-TTFT escape when peers have <3 samples");
        assert_eq!(got_cold.account.id, aid1);
        drop(got_cold);
        wait_until_redis_slots_zero(&redis, &[aid1]).await;

        // (b) When ALL peers also have high TTFT (e.g. high-reasoning workload), forbid ping-pong escape!
        for _ in 0..3 {
            ewma.record_success(aid2, 30_000.0);
            ewma.record_success(aid3, 28_000.0);
        }
        let mut req_all_high = base_req(1, unique_req("no-esc-all-high"));
        req_all_high.sticky_account_id = Some(aid1);
        let got_all_high = sched.select_and_acquire(&req_all_high, &cfg, &quota_cfg).await.unwrap();
        assert!(got_all_high.via_sticky, "BE-02: full-pool high TTFT must NOT trigger ping-pong escape");
        assert_eq!(got_all_high.account.id, aid1);
        drop(got_all_high);
        wait_until_redis_slots_zero(&redis, &[aid1]).await;

        // (c) When a peer is within 0.7x boundary (e.g. 22_000 vs 30_000 -> 22k >= 21k), still stay sticky
        ewma.reset_account(aid1);
        ewma.reset_account(aid2);
        for _ in 0..3 {
            ewma.record_success(aid1, 30_000.0);
            ewma.record_success(aid2, 22_000.0);
        }
        let mut req_close = base_req(1, unique_req("no-esc-marginal"));
        req_close.sticky_account_id = Some(aid1);
        let got_close = sched.select_and_acquire(&req_close, &cfg, &quota_cfg).await.unwrap();
        assert!(got_close.via_sticky, "BE-02: peer not <0.7*target must not trigger pure-TTFT escape");
        assert_eq!(got_close.account.id, aid1);
        drop(got_close);
        wait_until_redis_slots_zero(&redis, &[aid1]).await;

        // (d) Single degraded account (35s) while peer aid2 is healthy (2s < 24.5s and <= 25s) -> escapes normally!
        ewma.reset_account(aid1);
        ewma.reset_account(aid2);
        for _ in 0..3 {
            ewma.record_success(aid1, 35_000.0);
            ewma.record_success(aid2, 2_000.0);
        }
        let mut req_ttft = base_req(1, unique_req("esc-ttft"));
        req_ttft.sticky_account_id = Some(aid1);
        let got_ttft = sched.select_and_acquire(&req_ttft, &cfg, &quota_cfg).await.unwrap();
        assert!(!got_ttft.via_sticky);
        assert_ne!(got_ttft.account.id, aid1);
        let ttft_picked = got_ttft.account.id;
        drop(got_ttft);
        wait_until_redis_slots_zero(&redis, &[ttft_picked]).await;
        ewma.reset_account(aid2);
        ewma.reset_account(aid3);

        // High error_rate (>=3 samples) also triggers Sticky Escape
        ewma.reset_account(aid1);
        for _ in 0..4 {
            ewma.record_error(aid1);
        }
        let mut req_err = base_req(1, unique_req("esc-err"));
        req_err.sticky_account_id = Some(aid1);
        let got_err = sched.select_and_acquire(&req_err, &cfg, &quota_cfg).await.unwrap();
        assert!(!got_err.via_sticky);
        assert_ne!(got_err.account.id, aid1);
        let err_picked = got_err.account.id;
        drop(got_err);
        wait_until_redis_slots_zero(&redis, &[err_picked]).await;

        // sticky_escape_enabled = false disables escape even when degraded
        let mut cfg_no_esc = cfg.clone();
        cfg_no_esc.sticky_escape_enabled = false;
        let mut req_no_esc = base_req(1, unique_req("no-esc"));
        req_no_esc.sticky_account_id = Some(aid1);
        let got_no_esc = sched.select_and_acquire(&req_no_esc, &cfg_no_esc, &quota_cfg).await.unwrap();
        assert!(got_no_esc.via_sticky);
        assert_eq!(got_no_esc.account.id, aid1);
        drop(got_no_esc);
        wait_until_redis_slots_zero(&redis, &[aid1]).await;
        ewma.reset_account(aid1);

        // 4. R2-067: Top-K (k=2) spillover to 3rd account & 503 ACCOUNT_POOL_SATURATED when all 3 full
        let hold1 = sched.select_and_acquire(&base_req(1, unique_req("hold1")), &cfg, &quota_cfg).await.unwrap();
        let hold2 = sched.select_and_acquire(&base_req(1, unique_req("hold2")), &cfg, &quota_cfg).await.unwrap();
        let hold3 = sched.select_and_acquire(&base_req(1, unique_req("hold3")), &cfg, &quota_cfg).await.unwrap();
        let picked: HashSet<i64> = [hold1.account.id, hold2.account.id, hold3.account.id].into_iter().collect();
        assert_eq!(picked.len(), 3);

        let err_sat = sched
            .select_and_acquire(&base_req(1, unique_req("sat4")), &cfg, &quota_cfg)
            .await
            .unwrap_err();
        assert_eq!(err_sat.status_code(), 503);
        assert!(matches!(
            err_sat,
            AppError::Api { ref code, .. } if code == "ACCOUNT_POOL_SATURATED"
        ));

        drop((hold1, hold2, hold3));
        wait_until_redis_slots_zero(&redis, &[aid1, aid2, aid3]).await;
        for id in [aid1, aid2, aid3] {
            let _ = cleanup_account_redis_keys(&redis, id).await;
        }
    }

    #[tokio::test]
    async fn test_sticky_fifo_wait_wakeup_timeout_hot_swap_and_cancel_safety() {
        let redis = connect_test_redis().await;
        let aid1 = next_unique_aid();
        let aid2 = next_unique_aid();
        let _ = cleanup_account_redis_keys(&redis, aid1).await;
        let _ = cleanup_account_redis_keys(&redis, aid2).await;

        let mut a1 = (*mk_acc(aid1, 1)).clone();
        a1.concurrency = 1;
        let mut a2 = (*mk_acc(aid2, 2)).clone();
        a2.concurrency = 2;

        let store = Arc::new(SnapshotStore::new());
        store.swap(SchedulerPoolSnapshot::build(vec![a1.clone(), a2.clone()], HashMap::new()));
        let ewma = Arc::new(EwmaTracker::new());
        let caches = Arc::new(GatewayCaches::new());
        let sched = Arc::new(AccountScheduler::new(
            store.clone(),
            ewma.clone(),
            redis.clone(),
            caches.clone(),
        ));
        let mut cfg = apicloud_core::config::RuntimeSettings::default().scheduler;
        cfg.sticky_session_max_waiting = 3;
        cfg.sticky_session_wait_timeout_seconds = 2;
        let quota_cfg = apicloud_core::config::RuntimeSettings::default().quota_auto_pause;

        // 1. Occupy aid1, wait deterministically until waiter enqueues, then release & notify -> acquires aid1 via_sticky=true
        let mut req_hold = base_req(1, unique_req("fifo-hold"));
        req_hold.sticky_account_id = Some(aid1);
        let holder = sched.select_and_acquire(&req_hold, &cfg, &quota_cfg).await.unwrap();
        assert_eq!(holder.account.id, aid1);

        let caches_bg = caches.clone();
        let redis_bg = redis.clone();
        let releaser = tokio::spawn(async move {
            wait_until_waiter_enqueued(&redis_bg, aid1).await;
            drop(holder);
            wait_until_conc_zero(&redis_bg, aid1).await;
            caches_bg.notify_slot_released(aid1);
        });

        let mut req_wait = base_req(1, unique_req("fifo-wait"));
        req_wait.sticky_account_id = Some(aid1);
        let got_wait = sched.select_and_acquire(&req_wait, &cfg, &quota_cfg).await.unwrap();
        releaser.await.unwrap();
        assert!(got_wait.via_sticky);
        assert_eq!(got_wait.account.id, aid1);

        // 2. While aid1 is held by got_wait, a waiter with 1s timeout spills over to aid2 after timeout
        let mut cfg_short = cfg.clone();
        cfg_short.sticky_session_wait_timeout_seconds = 1;
        let mut req_timeout = base_req(1, unique_req("fifo-to"));
        req_timeout.sticky_account_id = Some(aid1);
        let got_spill = sched.select_and_acquire(&req_timeout, &cfg_short, &quota_cfg).await.unwrap();
        assert!(!got_spill.via_sticky);
        assert_eq!(got_spill.account.id, aid2);
        drop(got_spill);
        wait_until_redis_slots_zero(&redis, &[aid2]).await;

        // 3. R2-223 / R2-190: While waiting on aid1, aid1 suffers overload -> escapes mid-wait & picks aid2
        let ewma_bg = ewma.clone();
        let caches_bg2 = caches.clone();
        let redis_bg2 = redis.clone();
        let degrader = tokio::spawn(async move {
            wait_until_waiter_enqueued(&redis_bg2, aid1).await;
            ewma_bg.record_overload(aid1);
            ewma_bg.record_overload(aid1);
            caches_bg2.notify_slot_released(aid1);
        });
        let mut req_mid_esc = base_req(1, unique_req("fifo-mid-esc"));
        req_mid_esc.sticky_account_id = Some(aid1);
        let got_mid = sched.select_and_acquire(&req_mid_esc, &cfg, &quota_cfg).await.unwrap();
        degrader.await.unwrap();
        assert!(!got_mid.via_sticky);
        assert_eq!(got_mid.account.id, aid2);
        drop(got_mid);
        wait_until_redis_slots_zero(&redis, &[aid2]).await;
        ewma.reset_account(aid1);

        // 4. R2-064 / R2-223: While waiting on aid1, hot-swap removes aid1 from group -> exits wait & picks aid2
        let store_bg = store.clone();
        let caches_bg3 = caches.clone();
        let redis_bg3 = redis.clone();
        let a2_clone = a2.clone();
        let swapper = tokio::spawn(async move {
            wait_until_waiter_enqueued(&redis_bg3, aid1).await;
            store_bg.swap(SchedulerPoolSnapshot::build(vec![a2_clone], HashMap::new()));
            caches_bg3.notify_slot_released(aid1);
        });
        let mut req_swap = base_req(1, unique_req("fifo-swap"));
        req_swap.sticky_account_id = Some(aid1);
        let got_swap = sched.select_and_acquire(&req_swap, &cfg, &quota_cfg).await.unwrap();
        swapper.await.unwrap();
        assert!(!got_swap.via_sticky);
        assert_eq!(got_swap.account.id, aid2);
        drop(got_swap);
        wait_until_redis_slots_zero(&redis, &[aid2]).await;

        // 5. Cancellation safety: aborting waiter after deterministic enqueue triggers StickyWaitGuard::drop cleanup
        store.swap(SchedulerPoolSnapshot::build(vec![a1.clone(), a2.clone()], HashMap::new()));
        let mut req_cancel = base_req(1, unique_req("fifo-cancel"));
        req_cancel.sticky_account_id = Some(aid1);
        let sched_c = sched.clone();
        let cfg_c = cfg.clone();
        let quota_c = quota_cfg.clone();
        let waiter_task = tokio::spawn(async move {
            sched_c.select_and_acquire(&req_cancel, &cfg_c, &quota_c).await
        });
        wait_until_waiter_enqueued(&redis, aid1).await;
        waiter_task.abort();
        let _ = waiter_task.await;
        wait_until_wait_zero(&redis, aid1).await;

        // 6. R2-223: Hot-swap empties pool completely during wait -> returns 503 NO_AVAILABLE_ACCOUNTS
        let store_bg2 = store.clone();
        let caches_bg4 = caches.clone();
        let redis_bg4 = redis.clone();
        let emptier = tokio::spawn(async move {
            wait_until_waiter_enqueued(&redis_bg4, aid1).await;
            store_bg2.swap(SchedulerPoolSnapshot::default());
            caches_bg4.notify_slot_released(aid1);
        });
        let mut req_empty_mid = base_req(1, unique_req("fifo-empty"));
        req_empty_mid.sticky_account_id = Some(aid1);
        let err_mid = sched.select_and_acquire(&req_empty_mid, &cfg, &quota_cfg).await.unwrap_err();
        emptier.await.unwrap();
        assert_eq!(err_mid.status_code(), 503);

        drop(got_wait);
        wait_until_redis_slots_zero(&redis, &[aid1, aid2]).await;
        let _ = cleanup_account_redis_keys(&redis, aid1).await;
        let _ = cleanup_account_redis_keys(&redis, aid2).await;
    }

    /// Minimal debug-enabled tracing subscriber so `debug!`/`warn!` formatting branches are exercised in tests.
    struct DebugTracingSubscriber;
    impl tracing::Subscriber for DebugTracingSubscriber {
        fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
            true
        }
        fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}
        fn event(&self, _event: &tracing::Event<'_>) {}
        fn enter(&self, _span: &tracing::span::Id) {}
        fn exit(&self, _span: &tracing::span::Id) {}
    }

    #[tokio::test]
    async fn test_mid_wait_guard_branches_codex_403_after_wait_and_debug_logging() {
        use tracing::Instrument as _;
        let _guard = tracing::subscriber::set_default(DebugTracingSubscriber);

        let redis = connect_test_redis().await;
        let aid1 = next_unique_aid();
        let aid2 = next_unique_aid();
        let _ = cleanup_account_redis_keys(&redis, aid1).await;
        let _ = cleanup_account_redis_keys(&redis, aid2).await;

        let mut a1 = (*mk_acc(aid1, 1)).clone();
        a1.concurrency = 1;
        let mut a2 = (*mk_acc(aid2, 2)).clone();
        a2.concurrency = 2;

        let store = Arc::new(SnapshotStore::new());
        let ewma = Arc::new(EwmaTracker::new());
        let caches = Arc::new(GatewayCaches::new());
        let sched = Arc::new(AccountScheduler::new(
            store.clone(),
            ewma.clone(),
            redis.clone(),
            caches.clone(),
        ));
        let mut cfg = apicloud_core::config::RuntimeSettings::default().scheduler;
        cfg.sticky_session_max_waiting = 3;
        cfg.sticky_session_wait_timeout_seconds = 2;
        let quota_cfg = apicloud_core::config::RuntimeSettings::default().quota_auto_pause;

        // Exercise debug! branches on sticky hit, sticky escape, spillover, and pool saturation
        store.swap(SchedulerPoolSnapshot::build(vec![a1.clone(), a2.clone()], HashMap::new()));
        let mut req_hold = base_req(1, unique_req("dbg-hold"));
        req_hold.sticky_account_id = Some(aid1);
        let holder = sched
            .select_and_acquire(&req_hold, &cfg, &quota_cfg)
            .instrument(tracing::info_span!("t"))
            .await
            .unwrap();
        assert!(holder.via_sticky);

        // Exercise every mid-wait hot-swap guard condition in try_sticky_with_fifo_wait (R2-064)
        type Mutator = Box<dyn FnOnce(&mut AccountSnapshot, &mut ScheduleRequest) + Send>;
        let cases: Vec<(&str, Mutator)> = vec![
            (
                "removed_from_group",
                Box::new(|acc, _| acc.group_ids = vec![99]),
            ),
            (
                "switched_to_apikey_while_oauth_only",
                Box::new(|acc, req| {
                    acc.auth_type = AccountAuthType::Apikey;
                    req.require_oauth_only = true;
                }),
            ),
            (
                "switched_to_free_plan",
                Box::new(|acc, req| {
                    acc.credentials = serde_json::json!({"plan_type": "free"});
                    req.exclude_free_plan = true;
                }),
            ),
            (
                "switched_to_codex_cli_only",
                Box::new(|acc, req| {
                    acc.extra = serde_json::json!({"codex_cli_only": true});
                    req.exclude_codex_cli_only_oauth = true;
                }),
            ),
            (
                "proxy_became_missing",
                Box::new(|acc, _| acc.proxy_id = Some(999_999)),
            ),
            (
                "became_paused",
                Box::new(|acc, _| acc.schedulable = false),
            ),
        ];

        for (label, mutate_fn) in cases {
            store.swap(SchedulerPoolSnapshot::build(vec![a1.clone(), a2.clone()], HashMap::new()));
            let mut req = base_req(1, unique_req(label));
            req.sticky_account_id = Some(aid1);
            let mut mutated_a1 = a1.clone();
            mutate_fn(&mut mutated_a1, &mut req);

            let store_bg = store.clone();
            let caches_bg = caches.clone();
            let redis_bg = redis.clone();
            let a2_c = a2.clone();
            let bg = tokio::spawn(async move {
                wait_until_waiter_enqueued(&redis_bg, aid1).await;
                store_bg.swap(SchedulerPoolSnapshot::build(vec![mutated_a1, a2_c], HashMap::new()));
                caches_bg.notify_slot_released(aid1);
            });
            let got = sched.select_and_acquire(&req, &cfg, &quota_cfg).await.unwrap();
            bg.await.unwrap();
            assert!(!got.via_sticky, "case={label}");
            assert_eq!(got.account.id, aid2, "case={label}");
            drop(got);
            wait_until_redis_slots_zero(&redis, &[aid2]).await;
        }

        // Exercise require_apikey_only mid-wait mutation (a1 starts apikey, switches to oauth mid-wait)
        let mut a1_key = a1.clone();
        a1_key.auth_type = AccountAuthType::Apikey;
        let mut a2_key = a2.clone();
        a2_key.auth_type = AccountAuthType::Apikey;
        store.swap(SchedulerPoolSnapshot::build(vec![a1_key.clone(), a2_key.clone()], HashMap::new()));
        let mut req_k = base_req(1, unique_req("mid-not-apikey"));
        req_k.require_apikey_only = true;
        req_k.sticky_account_id = Some(aid1);
        let store_bg = store.clone();
        let caches_bg = caches.clone();
        let redis_bg = redis.clone();
        let mut a1_now_oauth = a1_key.clone();
        a1_now_oauth.auth_type = AccountAuthType::Oauth;
        let bg_k = tokio::spawn(async move {
            wait_until_waiter_enqueued(&redis_bg, aid1).await;
            store_bg.swap(SchedulerPoolSnapshot::build(vec![a1_now_oauth, a2_key], HashMap::new()));
            caches_bg.notify_slot_released(aid1);
        });
        let got_k = sched.select_and_acquire(&req_k, &cfg, &quota_cfg).await.unwrap();
        bg_k.await.unwrap();
        assert_eq!(got_k.account.id, aid2);
        drop(got_k);
        wait_until_redis_slots_zero(&redis, &[aid2]).await;

        // R2-223 + R2-199: All remaining accounts become codex_cli_only during Phase-1 wait -> 403 CODEX_CLI_ONLY
        store.swap(SchedulerPoolSnapshot::build(vec![a1.clone()], HashMap::new()));
        let mut req_403_mid = base_req(1, unique_req("mid-403"));
        req_403_mid.exclude_codex_cli_only_oauth = true;
        req_403_mid.sticky_account_id = Some(aid1);
        let store_bg2 = store.clone();
        let caches_bg2 = caches.clone();
        let redis_bg2 = redis.clone();
        let mut a1_codex = a1.clone();
        a1_codex.extra = serde_json::json!({"codex_cli_only": true});
        let bg_403 = tokio::spawn(async move {
            wait_until_waiter_enqueued(&redis_bg2, aid1).await;
            store_bg2.swap(SchedulerPoolSnapshot::build(vec![a1_codex], HashMap::new()));
            caches_bg2.notify_slot_released(aid1);
        });
        let err_403_mid = sched.select_and_acquire(&req_403_mid, &cfg, &quota_cfg).await.unwrap_err();
        bg_403.await.unwrap();
        assert_eq!(err_403_mid.status_code(), 403);
        assert!(matches!(err_403_mid, AppError::Api { ref code, .. } if code == "CODEX_CLI_ONLY"));

        // Exercise Sticky Escape debug! path + Phase-2 pool saturation debug! path under DebugTracingSubscriber
        ewma.record_overload(aid1);
        ewma.record_overload(aid1);
        store.swap(SchedulerPoolSnapshot::build(vec![a1.clone()], HashMap::new()));
        let mut req_esc_sat = base_req(1, unique_req("esc-sat"));
        req_esc_sat.sticky_account_id = Some(aid1);
        let err_esc_sat = sched.select_and_acquire(&req_esc_sat, &cfg, &quota_cfg).await.unwrap_err();
        assert_eq!(err_esc_sat.status_code(), 503);
        ewma.reset_account(aid1);

        // Exercise drop-cleanup error warn! paths via failing mock RESP server (deterministic hit counter)
        let (err_mock_url, eval_hits) =
            spawn_mock_resp_server(true, "-ERR forced evalsha error\r\n").await;
        let err_redis = Arc::new(RedisPool::connect(&err_mock_url).await.unwrap());
        {
            let _slot_g = AccountSlotGuard::new(err_redis.clone(), 900_001, "drop-err-slot".into());
            let _wait_g = StickyWaitGuard {
                redis: err_redis.clone(),
                account_id: 900_002,
                req_id: "drop-err-wait".into(),
                active: true,
            };
        }
        let drop_deadline = Instant::now() + Duration::from_secs(3);
        while eval_hits.load(Ordering::Acquire) < 2 {
            assert!(Instant::now() < drop_deadline, "timed out waiting for drop cleanup RPCs");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        drop(holder);
        wait_until_redis_slots_zero(&redis, &[aid1, aid2]).await;
        let _ = cleanup_account_redis_keys(&redis, aid1).await;
        let _ = cleanup_account_redis_keys(&redis, aid2).await;
    }

    #[tokio::test]
    async fn test_select_and_acquire_model_transient_bypass_and_fail_open() {
        let redis = connect_test_redis().await;
        let aid1 = next_unique_aid();
        let aid2 = next_unique_aid();
        let _ = cleanup_account_redis_keys(&redis, aid1).await;
        let _ = cleanup_account_redis_keys(&redis, aid2).await;

        let mut a1 = (*mk_acc(aid1, 1)).clone();
        a1.concurrency = 2;
        let mut a2 = (*mk_acc(aid2, 2)).clone();
        a2.concurrency = 2;

        let store = Arc::new(SnapshotStore::new());
        store.swap(SchedulerPoolSnapshot::build(vec![a1.clone(), a2.clone()], HashMap::new()));
        let ewma = Arc::new(EwmaTracker::new());
        let caches = Arc::new(GatewayCaches::new());
        let sched = AccountScheduler::new(store.clone(), ewma.clone(), redis.clone(), caches);
        let mut cfg = apicloud_core::config::RuntimeSettings::default().scheduler;
        cfg.sticky_session_wait_timeout_seconds = 0;
        let quota_cfg = apicloud_core::config::RuntimeSettings::default().quota_auto_pause;

        // Trip aid1 specifically for gpt-5.4 (2 consecutive transient failures)
        ewma.record_model_transient_failure(aid1, "gpt-5.4");
        ewma.record_model_transient_failure(aid1, "GPT-5.4");

        // Requests for gpt-5.4 must bypass aid1 even when sticky_account_id pins aid1
        for i in 0..5 {
            let mut req = base_req(1, unique_req(&format!("mt-bypass-{i}")));
            req.model = "gpt-5.4".into();
            req.sticky_account_id = Some(aid1);
            let got = sched.select_and_acquire(&req, &cfg, &quota_cfg).await.unwrap();
            assert_eq!(got.account.id, aid2, "tripped (aid1, gpt-5.4) must be bypassed");
            drop(got);
            wait_until_redis_slots_zero(&redis, &[aid2]).await;
        }

        // Requests for a DIFFERENT model still hit sticky aid1 normally
        let mut req_other_model = base_req(1, unique_req("mt-other-model"));
        req_other_model.model = "gpt-5.4-mini".into();
        req_other_model.sticky_account_id = Some(aid1);
        let got_other = sched
            .select_and_acquire(&req_other_model, &cfg, &quota_cfg)
            .await
            .unwrap();
        assert_eq!(got_other.account.id, aid1);
        assert!(got_other.via_sticky);
        drop(got_other);
        wait_until_redis_slots_zero(&redis, &[aid1]).await;

        // Trip aid2 as well -> entire pool tripped for gpt-5.4 -> MUST fail open (no 503!)
        ewma.record_model_transient_failure(aid2, "gpt-5.4");
        ewma.record_model_transient_failure(aid2, "gpt-5.4");
        let mut req_fail_open = base_req(1, unique_req("mt-fail-open"));
        req_fail_open.model = "gpt-5.4".into();
        let got_open = sched
            .select_and_acquire(&req_fail_open, &cfg, &quota_cfg)
            .await
            .unwrap();
        let open_id = got_open.account.id;
        assert!(open_id == aid1 || open_id == aid2);
        drop(got_open);
        wait_until_redis_slots_zero(&redis, &[open_id]).await;

        // Success clears aid1's trip so sticky gpt-5.4 routes back to aid1
        ewma.record_model_success(aid1, "gpt-5.4");
        let mut req_recovered = base_req(1, unique_req("mt-recovered"));
        req_recovered.model = "gpt-5.4".into();
        req_recovered.sticky_account_id = Some(aid1);
        let got_rec = sched
            .select_and_acquire(&req_recovered, &cfg, &quota_cfg)
            .await
            .unwrap();
        assert_eq!(got_rec.account.id, aid1);
        assert!(got_rec.via_sticky);
        drop(got_rec);
        wait_until_redis_slots_zero(&redis, &[aid1]).await;

        let _ = cleanup_account_redis_keys(&redis, aid1).await;
        let _ = cleanup_account_redis_keys(&redis, aid2).await;
    }

    #[tokio::test]
    async fn test_scheduler_headroom_and_model_circuit_property_invariants() {
        struct XorShift64(u64);
        impl XorShift64 {
            fn next_u64(&mut self) -> u64 {
                let mut x = self.0;
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                self.0 = x;
                x
            }
            fn next_f64_unit(&mut self) -> f64 {
                (self.next_u64() as f64) / (u64::MAX as f64)
            }
        }

        let (mock_url, _) =
            spawn_mock_resp_server(false, "*2\r\n$9\r\nPOOL_FULL\r\n$1\r\n0\r\n").await;
        let redis = Arc::new(RedisPool::connect(&mock_url).await.unwrap());

        let mut rng = XorShift64(0x5C4E_D001_2026_1230);
        let now = Utc::now();
        let quota_cfg = apicloud_core::config::RuntimeSettings::default().quota_auto_pause;

        for round in 0..200 {
            let w_headroom = 0.5 + rng.next_f64_unit() * 99.5;
            let cfg = SchedulerSettings {
                weight_priority: rng.next_f64_unit() * 100.0,
                weight_load: rng.next_f64_unit() * 100.0,
                weight_queue: rng.next_f64_unit() * 100.0,
                weight_error_rate: rng.next_f64_unit() * 100.0,
                weight_ttft: rng.next_f64_unit() * 100.0,
                weight_reset: rng.next_f64_unit() * 100.0,
                weight_quota_headroom: w_headroom,
                weight_upstream_cost: rng.next_f64_unit() * 100.0,
                sticky_escape_ttft_ms: 25_000.0,
                ..apicloud_core::config::RuntimeSettings::default().scheduler
            };
            let ewma = Arc::new(EwmaTracker::new());

            // Shared baseline priority/concurrency/rate_multiplier so only quota headroom differs
            let prio = 1 + (rng.next_u64() % 5) as i32;
            let mut a_u7_20 = (*mk_acc(1, prio)).clone();
            a_u7_20.extra = serde_json::json!({
                "codex_usage_updated_at": now.to_rfc3339(),
                "codex_7d_used_percent": 20.0
            });
            let a_missing = (*mk_acc(2, prio)).clone();
            let mut a_u7_80 = (*mk_acc(3, prio)).clone();
            a_u7_80.extra = serde_json::json!({
                "codex_usage_updated_at": now.to_rfc3339(),
                "codex_7d_used_percent": 80.0
            });
            let mut a_u7_20_u5_95 = (*mk_acc(4, prio)).clone();
            a_u7_20_u5_95.extra = serde_json::json!({
                "codex_usage_updated_at": now.to_rfc3339(),
                "codex_7d_used_percent": 20.0,
                "codex_5h_used_percent": 95.0
            });
            let mut a_missing_u5_95 = (*mk_acc(5, prio)).clone();
            a_missing_u5_95.extra = serde_json::json!({
                "codex_usage_updated_at": now.to_rfc3339(),
                "codex_5h_used_percent": 95.0
            });

            // Reference baseline with weight_quota_headroom = 0 to isolate exact headroom contribution
            let mut cfg_zero = cfg.clone();
            cfg_zero.weight_quota_headroom = 0.0;
            let pool = vec![
                Arc::new(a_u7_20),
                Arc::new(a_missing),
                Arc::new(a_u7_80),
                Arc::new(a_u7_20_u5_95),
                Arc::new(a_missing_u5_95),
            ];
            let scored = compute_pool_scores_with_waits(
                &pool,
                &HashMap::new(),
                &HashMap::new(),
                &ewma,
                &cfg,
                &quota_cfg,
                now,
            );
            let baseline = compute_pool_scores_with_waits(
                &pool,
                &HashMap::new(),
                &HashMap::new(),
                &ewma,
                &cfg_zero,
                &quota_cfg,
                now,
            );
            let s_20 = scored[0].base_score;
            let s_miss = scored[1].base_score;
            let s_80 = scored[2].base_score;
            let s_20_95 = scored[3].base_score;
            let s_miss_95 = scored[4].base_score;

            // Missing 7d snapshot (0.5) strictly beats u7=80% (0.2) and strictly loses to u7=20% (0.8)
            assert!(
                s_20 > s_miss && s_miss > s_80,
                "round={round} (w_h={w_headroom}): expected s_20 ({s_20}) > s_miss ({s_miss}) > s_80 ({s_80})"
            );

            // u5=95% (<10% remaining) strictly halves the quota_headroom contribution
            let c_20 = s_20 - baseline[0].base_score;
            let c_20_95 = s_20_95 - baseline[3].base_score;
            let c_miss = s_miss - baseline[1].base_score;
            let c_miss_95 = s_miss_95 - baseline[4].base_score;
            assert!(
                (c_20_95 - 0.5 * c_20).abs() < 1e-9,
                "round={round}: expected c_20_95 ({c_20_95}) == 0.5 * c_20 ({c_20})"
            );
            assert!(
                (c_miss_95 - 0.5 * c_miss).abs() < 1e-9,
                "round={round}: expected c_miss_95 ({c_miss_95}) == 0.5 * c_miss ({c_miss})"
            );

            // Model-scoped transient circuit breaker invariants on random pool size 2..=6
            let pool_size = 2 + (rng.next_u64() as usize % 5);
            let eligible: Vec<Arc<AccountSnapshot>> = (1..=pool_size as i64)
                .map(|id| mk_acc(id, 1 + (rng.next_u64() % 4) as i32))
                .collect();
            let store = Arc::new(SnapshotStore::new());
            let sched = AccountScheduler::new(
                store,
                ewma.clone(),
                redis.clone(),
                Arc::new(GatewayCaches::new()),
            );

            // Trip a random non-empty PROPER subset of accounts for "gpt-5.4"
            let trip_count = 1 + (rng.next_u64() as usize % (pool_size - 1));
            let mut order: Vec<i64> = (1..=pool_size as i64).collect();
            for i in (1..order.len()).rev() {
                let j = rng.next_u64() as usize % (i + 1);
                order.swap(i, j);
            }
            let tripped_subset: HashSet<i64> = order.iter().copied().take(trip_count).collect();
            for &aid in &tripped_subset {
                ewma.record_model_transient_failure(aid, "gpt-5.4");
                ewma.record_model_transient_failure(aid, "GPT-5.4");
            }

            // 1. Any proper subset tripped: NEVER selected for "gpt-5.4"
            let (filtered, fail_open) =
                sched.apply_model_transient_filter(eligible.clone(), "gpt-5.4");
            assert!(!fail_open, "round={round}: proper subset must not fail open");
            assert_eq!(filtered.len(), pool_size - trip_count);
            for acc in &filtered {
                assert!(
                    !tripped_subset.contains(&acc.id),
                    "round={round}: tripped account {} leaked into filtered pool",
                    acc.id
                );
            }

            // 2. Other model ("gpt-5.4-mini") is completely unaffected
            let (other_filtered, other_fail_open) =
                sched.apply_model_transient_filter(eligible.clone(), "gpt-5.4-mini");
            assert!(!other_fail_open, "round={round}: unrelated model must not fail open");
            assert_eq!(other_filtered.len(), pool_size);

            // 3. Whole pool tripped: 100% Fail-Open returns full eligible pool
            for &aid in &order[trip_count..] {
                ewma.record_model_transient_failure(aid, "gpt-5.4");
                ewma.record_model_transient_failure(aid, "gpt-5.4");
            }
            let (open_filtered, open_flag) =
                sched.apply_model_transient_filter(eligible.clone(), "gpt-5.4");
            assert!(open_flag, "round={round}: fully tripped pool must fail open");
            assert_eq!(open_filtered.len(), pool_size);
        }
    }

    #[tokio::test]
    async fn test_select_and_acquire_proxy_waf_filter_and_fail_open() {
        let redis = connect_test_redis().await;
        let aid1 = next_unique_aid();
        let aid2 = next_unique_aid();
        let aid3 = next_unique_aid();
        for id in [aid1, aid2, aid3] {
            let _ = cleanup_account_redis_keys(&redis, id).await;
        }

        let mut proxies = HashMap::new();
        proxies.insert(701, mk_proxy(701, "active", None));
        proxies.insert(702, mk_proxy(702, "active", None));

        let mut a1 = (*mk_acc(aid1, 1)).clone();
        a1.proxy_id = Some(701);
        a1.concurrency = 2;
        let mut a2 = (*mk_acc(aid2, 1)).clone();
        a2.proxy_id = Some(701); // sibling sharing proxy 701
        a2.concurrency = 2;
        let mut a3 = (*mk_acc(aid3, 3)).clone();
        a3.proxy_id = Some(702); // isolated proxy 702
        a3.concurrency = 2;

        let store = Arc::new(SnapshotStore::new());
        store.swap(SchedulerPoolSnapshot::build(
            vec![a1.clone(), a2.clone(), a3.clone()],
            proxies,
        ));
        let ewma = Arc::new(EwmaTracker::new());
        let sched = AccountScheduler::new(
            store,
            ewma.clone(),
            redis.clone(),
            Arc::new(GatewayCaches::new()),
        );
        let mut cfg = apicloud_core::config::RuntimeSettings::default().scheduler;
        cfg.sticky_session_wait_timeout_seconds = 0;
        let quota_cfg = apicloud_core::config::RuntimeSettings::default().quota_auto_pause;

        // Cool down proxy 701: both aid1 AND its sibling aid2 must be bypassed in favor of aid3!
        ewma.record_proxy_waf_cooldown(701, 60);
        for i in 0..5 {
            let mut req = base_req(1, unique_req(&format!("pwaf-bypass-{i}")));
            req.sticky_account_id = Some(aid1);
            let got = sched.select_and_acquire(&req, &cfg, &quota_cfg).await.unwrap();
            assert_eq!(got.account.id, aid3, "must bypass sibling accounts on cooled proxy 701");
            drop(got);
            wait_until_redis_slots_zero(&redis, &[aid3]).await;
        }

        // Cool down proxy 702 as well -> entire pool on cooled proxies -> MUST fail open (no 503!)
        ewma.record_proxy_waf_cooldown(702, 60);
        let got_open = sched
            .select_and_acquire(&base_req(1, unique_req("pwaf-open")), &cfg, &quota_cfg)
            .await
            .unwrap();
        let open_id = got_open.account.id;
        assert!(open_id == aid1 || open_id == aid2 || open_id == aid3);
        drop(got_open);
        wait_until_redis_slots_zero(&redis, &[open_id]).await;

        // Empty input short-circuit
        let (empty_out, empty_flag) = sched.apply_proxy_waf_filter(vec![]);
        assert!(empty_out.is_empty());
        assert!(!empty_flag);

        for id in [aid1, aid2, aid3] {
            let _ = cleanup_account_redis_keys(&redis, id).await;
        }
    }

    #[test]
    fn test_compute_pool_scores_shared_proxy_concurrency_spread() {
        let now = Utc::now();
        let ewma = EwmaTracker::new();
        let quota_cfg = apicloud_core::config::RuntimeSettings::default().quota_auto_pause;
        let load_only_cfg = SchedulerSettings {
            weight_priority: 0.0,
            weight_load: 10.0,
            weight_queue: 0.0,
            weight_error_rate: 0.0,
            weight_ttft: 0.0,
            weight_reset: 0.0,
            weight_quota_headroom: 0.0,
            weight_upstream_cost: 0.0,
            ..apicloud_core::config::RuntimeSettings::default().scheduler
        };

        // Shared proxy 100 hosts aid1 (busy) and aid2 (idle); isolated proxy 200 hosts aid3 (idle)
        let mut a1 = (*mk_acc(1, 1)).clone();
        a1.proxy_id = Some(100);
        a1.concurrency = 6;
        let mut a2 = (*mk_acc(2, 1)).clone();
        a2.proxy_id = Some(100);
        a2.concurrency = 6;
        let mut a3 = (*mk_acc(3, 1)).clone();
        a3.proxy_id = Some(200);
        a3.concurrency = 6;

        let accounts = vec![Arc::new(a1), Arc::new(a2), Arc::new(a3)];

        // Zero concurrency -> shared proxy formula is strictly identical to per-account load_factor (1.0)
        let scored_idle = compute_pool_scores_with_waits(
            &accounts,
            &HashMap::new(),
            &HashMap::new(),
            &ewma,
            &load_only_cfg,
            &quota_cfg,
            now,
        );
        for item in &scored_idle {
            assert!((item.base_score - 10.0).abs() < 1e-9);
        }

        // aid1 has active=6 (100% loaded), aid2 & aid3 have active=0.
        // Shared proxy 100: proxy_active=6, proxy_cap=12 -> proxy_load_factor=0.5.
        //   aid1: acc_lf=0.0 -> 0.85*0.0 + 0.15*0.5 = 0.075 -> score 0.75
        //   aid2: acc_lf=1.0 -> 0.85*1.0 + 0.15*0.5 = 0.925 -> score 9.25
        // Isolated proxy 200 (count==1):
        //   aid3: unchanged acc_lf=1.0 -> score 10.0
        let mut conc_map = HashMap::new();
        conc_map.insert(1, 6);
        let scored_busy = compute_pool_scores_with_waits(
            &accounts,
            &conc_map,
            &HashMap::new(),
            &ewma,
            &load_only_cfg,
            &quota_cfg,
            now,
        );
        assert!((scored_busy[0].base_score - 0.75).abs() < 1e-9);
        assert!((scored_busy[1].base_score - 9.25).abs() < 1e-9);
        assert!((scored_busy[2].base_score - 10.0).abs() < 1e-9);
        assert!(scored_busy[2].base_score > scored_busy[1].base_score);
        assert!(scored_busy[1].base_score > scored_busy[0].base_score);
    }

    #[test]
    fn test_exponential_ttft_factor_separates_fast_and_slow_accounts() {
        let ewma = EwmaTracker::new();
        let quota_cfg = apicloud_core::config::QuotaAutoPauseDefaults::default();
        let now = Utc::now();
        let ttft_only_cfg = apicloud_core::config::SchedulerSettings {
            weight_priority: 0.0,
            weight_load: 0.0,
            weight_queue: 0.0,
            weight_error_rate: 0.0,
            weight_ttft: 2.5,
            weight_reset: 0.0,
            weight_quota_headroom: 0.0,
            weight_upstream_cost: 0.0,
            ..apicloud_core::config::RuntimeSettings::default().scheduler
        };

        // Fast account (~1500ms) vs medium-slow (~5600ms) vs very slow (~10200ms)
        for _ in 0..8 {
            ewma.record_success(1, 1_500.0);
            ewma.record_success(2, 5_600.0);
            ewma.record_success(3, 10_200.0);
        }
        let accounts = vec![mk_acc(1, 1), mk_acc(2, 1), mk_acc(3, 1)];
        let scored = compute_pool_scores_with_waits(
            &accounts,
            &HashMap::new(),
            &HashMap::new(),
            &ewma,
            &ttft_only_cfg,
            &quota_cfg,
            now,
        );
        assert!(
            scored[0].base_score - scored[1].base_score > 0.9,
            "1.5s fast account must strongly outscore 5.6s slow account: {scored:?}"
        );
        assert!(
            scored[1].base_score > scored[2].base_score,
            "exponential decay must continue distinguishing 5.6s vs 10.2s accounts: {scored:?}"
        );
        assert!(
            scored[0].probability > scored[2].probability * 2.0,
            "fast account should receive >2x sampling probability over 10.2s slow account: {scored:?}"
        );
    }
}
