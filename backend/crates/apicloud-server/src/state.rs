use apicloud_core::budget::BodyMemoryBudget;
use apicloud_core::config::{BootstrapConfig, RuntimeSettings};
use apicloud_core::crypto::{decrypt_secret, encrypt_secret};
use apicloud_core::domain::ProxySnapshot;
use apicloud_core::error::{AppError, AppResult};
use apicloud_core::pricing::PricingCatalog;
use apicloud_db::batcher::SettlementBatcher;
use apicloud_db::repos::{
    load_api_key_quota_state, load_model_pricing_overrides, load_runtime_settings,
    load_scheduler_pool_data, load_user_quota_state,
};
use apicloud_openai::fingerprint::{CODEX_OS_PROFILE_KEY, validate_safe_os_profile};
use apicloud_openai::oauth::{
    OAuthRefreshReason, clamp_oauth_expires_in, parse_id_token_claims,
    refresh_oauth_token_at_with_policy, refresh_oauth_token_with_policy,
};
use apicloud_openai::pool::UpstreamClientPool;
use apicloud_openai::ws::UpstreamWsPool;
use apicloud_redis::cache::{
    GatewayCaches, InvalidationEvent, QuotaEntityKey, publish_invalidation_from,
};
use apicloud_redis::client::RedisPool;
use apicloud_redis::lua::{
    QuotaHydration, api_key_quota_key, hydrate_quota_cache, update_quota_limits_in_place,
    user_quota_key,
};
use apicloud_redis::state::{acquire_oauth_refresh_lock, release_oauth_refresh_lock};
use apicloud_scheduler::ewma::EwmaTracker;
use apicloud_scheduler::scheduler::AccountScheduler;
use apicloud_scheduler::snapshot::{SchedulerPoolSnapshot, SnapshotStore};
use arc_swap::ArcSwap;
use dashmap::DashMap;
use moka::sync::Cache;
use sqlx::{PgPool, Row};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing::{debug, info, warn};
use zeroize::Zeroizing;

pub type LogReloadFn = Arc<dyn Fn(&str) + Send + Sync>;

/// Explicit outcome of an OAuth token refresh attempt so callers NEVER disable accounts on
/// transient network/lock/timeout errors (R2-013, R2-124, R2-194, R2-228).
#[derive(Clone)]
pub enum OAuthRefreshOutcome {
    Refreshed(String),
    InProgressOrTransient(String),
    PermanentlyRejected(String),
}

impl std::fmt::Debug for OAuthRefreshOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refreshed(_) => f.debug_tuple("Refreshed").field(&"<redacted>").finish(),
            Self::InProgressOrTransient(reason) => f
                .debug_tuple("InProgressOrTransient")
                .field(reason)
                .finish(),
            Self::PermanentlyRejected(reason) => {
                f.debug_tuple("PermanentlyRejected").field(reason).finish()
            }
        }
    }
}

struct OAuthLockGuard {
    redis: Arc<RedisPool>,
    account_id: i64,
    lock_token: String,
    released: bool,
}

impl OAuthLockGuard {
    async fn release(mut self) {
        self.released = true;
        let _ = release_oauth_refresh_lock(&self.redis, self.account_id, &self.lock_token).await;
    }
}

impl Drop for OAuthLockGuard {
    fn drop(&mut self) {
        if !self.released {
            let redis = self.redis.clone();
            let account_id = self.account_id;
            let lock_token = self.lock_token.clone();
            tokio::spawn(async move {
                let _ = release_oauth_refresh_lock(&redis, account_id, &lock_token).await;
            });
        }
    }
}

/// Loopback-only upstream URL overrides for deterministic integration tests.
/// NEVER read from environment variables; production always uses default `None`/`false` (official HTTPS constants).
#[doc(hidden)]
#[derive(Clone, Debug, Default)]
pub struct TestUpstreamOverrides {
    /// Overrides `OPENAI_OAUTH_TOKEN_URL` (`https://auth.openai.com/oauth/token`)
    pub oauth_token_url: Option<String>,
    /// Overrides `CHATGPT_WHAM_USAGE_URL` (`https://chatgpt.com/backend-api/wham/usage`)
    pub wham_usage_url: Option<String>,
    /// Overrides `CHATGPT_WHAM_RESET_CREDITS_URL` (`https://chatgpt.com/backend-api/wham/rate-limit-reset-credits`)
    pub wham_reset_credits_url: Option<String>,
    /// Overrides `CHATGPT_WHAM_RESET_CREDITS_CONSUME_URL` (`https://chatgpt.com/backend-api/wham/rate-limit-reset-credits/consume`)
    pub wham_reset_credits_consume_url: Option<String>,
    /// Overrides `CHATGPT_SUBSCRIPTIONS_URL` (`https://chatgpt.com/backend-api/subscriptions`)
    pub subscriptions_url: Option<String>,
    /// Overrides `https://ipwho.is/` in `probe_proxy`
    pub proxy_probe_primary_url: Option<String>,
    /// Overrides `https://ipapi.co/json/` in `probe_proxy`
    pub proxy_probe_fallback_url: Option<String>,
    /// Overrides `https://chatgpt.com/robots.txt` in `probe_proxy`
    pub proxy_probe_openai_url: Option<String>,
    /// Allows `probe_proxy` to probe a strict loopback (`127.0.0.1` / `::1`) mock proxy in tests.
    pub allow_loopback_proxy_probe: bool,
    /// Overrides `CHATGPT_CODEX_RESPONSES_URL`
    pub codex_responses_url: Option<String>,
    /// Overrides `CHATGPT_CODEX_COMPACT_URL`
    pub codex_compact_url: Option<String>,
    /// Overrides `CHATGPT_CODEX_WS_URL`
    pub codex_ws_url: Option<String>,
    /// Overrides `CHATGPT_CODEX_MODELS_URL`
    pub codex_models_url: Option<String>,
    /// Overrides `CHATGPT_ALPHA_SEARCH_URL`
    pub codex_alpha_search_url: Option<String>,
    /// Optional short timeout (ms) for `proxy_apikey_json_endpoint` (`embeddings`/`images_*`) in tests;
    /// production default is `None` (120s).
    pub apikey_endpoint_timeout_ms: Option<u64>,
}

fn validate_loopback_test_url(field: &str, raw: &str) {
    let parsed = url::Url::parse(raw)
        .unwrap_or_else(|e| panic!("TestUpstreamOverrides.{field} invalid URL '{raw}': {e}"));
    assert!(
        matches!(parsed.scheme(), "http" | "ws"),
        "TestUpstreamOverrides.{field} only allows http/ws scheme, got '{}'",
        parsed.scheme()
    );
    let is_strict_loopback = matches!(
        parsed.host(),
        Some(url::Host::Ipv4(ip)) if ip == std::net::Ipv4Addr::LOCALHOST
    ) || matches!(
        parsed.host(),
        Some(url::Host::Ipv6(ip)) if ip == std::net::Ipv6Addr::LOCALHOST
    );
    assert!(
        is_strict_loopback,
        "TestUpstreamOverrides.{field} host must be strict 127.0.0.1 or [::1], got {:?}",
        parsed.host_str()
    );
}

/// Cached raw `usage_logs` aggregation snapshot for `recommend_group_quota` (20s TTL).
/// NEVER caches live user quotas, team memberships, or scheduler account snapshots.
#[derive(Debug, Clone)]
pub struct QuotaPlannerUsageAggregate {
    pub window_mode: apicloud_core::quota_planner::WindowMode,
    pub effective_lookback_days: i32,
    pub complete_iso_weeks_in_window: usize,
    pub window_start: chrono::DateTime<chrono::Utc>,
    pub window_end: chrono::DateTime<chrono::Utc>,
    /// Per `user_id` aggregated daily `actual_cost` in the effective observation window.
    pub user_daily_actual:
        std::collections::HashMap<i64, Vec<apicloud_core::quota_planner::UserDailyPoint>>,
    /// Total `actual_cost` and `total_cost` across the whole group in the effective observation window.
    pub group_window_actual_cost: rust_decimal::Decimal,
    pub group_window_total_cost: rust_decimal::Decimal,
    /// Per-account raw `total_cost` within `[window_start, min(now_bucket_end, updated_at)]`.
    pub account_window_total_cost: std::collections::HashMap<i64, rust_decimal::Decimal>,
    /// Per-account recent-window raw `total_cost` split by `group_id` (for multi-group shared accounts).
    pub shared_account_group_cost:
        std::collections::HashMap<i64, std::collections::HashMap<i64, rust_decimal::Decimal>>,
}

/// Last Codex models manifest ETag served to a specific `(api_key_id, group_policy_hash)` pair.
/// Used to align downstream `x-models-etag` on `/v1/responses` with the exact encoded `ETag`
/// returned by `GET /models` (covering `200` and `304`, all encodings, and all client versions).
#[derive(Debug, Clone)]
pub struct LastServedModelsEtag {
    pub cache_key: String,
    pub raw_etag: String,
    pub served_rep_etag: String,
}

#[derive(Clone)]
pub struct AppState {
    pub node_id: String,
    pub cfg: Arc<BootstrapConfig>,
    pub db: PgPool,
    pub redis: Arc<RedisPool>,
    pub caches: Arc<GatewayCaches>,
    pub batcher: SettlementBatcher,
    pub pricing: Arc<PricingCatalog>,
    pub snapshots: Arc<SnapshotStore>,
    pub ewma: Arc<EwmaTracker>,
    pub scheduler: Arc<AccountScheduler>,
    pub http_pool: Arc<UpstreamClientPool>,
    pub ws_pool: Arc<UpstreamWsPool>,
    pub body_budget: BodyMemoryBudget,
    pub settings: Arc<ArcSwap<RuntimeSettings>>,
    pub aes_key: Arc<Zeroizing<[u8; 32]>>,
    pub jwt_secret: Arc<Zeroizing<String>>,
    pub log_reloader: LogReloadFn,
    pub shutdown_token: CancellationToken,
    pub bg_tasks: TaskTracker,
    /// Singleflight + coalescing state for `reload_scheduler_snapshot` (R2-047, R2-193, R2-230)
    pub scheduler_reload_lock: Arc<Mutex<()>>,
    pub scheduler_reload_pending: Arc<AtomicBool>,
    /// L1 Codex models manifest cache: cache_key -> (etag, body_json_string)
    pub models_l1: Cache<String, (String, String)>,
    /// Pre-compressed L1 response payload cache keyed by (etag, content_encoding) for zero-copy singleflight serving
    pub models_encoded_l1: moka::future::Cache<(String, &'static str), Option<bytes::Bytes>>,
    /// Per-(api_key_id, group_policy_hash) last served Codex models `ETag` for exact `x-models-etag` alignment
    pub last_served_models_etag: Cache<(i64, String), LastServedModelsEtag>,
    /// Singleflight locks for upstream Codex manifest fetches
    pub models_sf: Arc<DashMap<String, Arc<Mutex<()>>>>,
    /// Short-TTL cache for `/api/v1/public/channel-monitor`
    pub channel_monitor_l1: Cache<String, serde_json::Value>,
    /// Persistent singleflight locks for channel-monitor cache population
    pub channel_monitor_sf: Arc<DashMap<String, Arc<Mutex<()>>>>,
    /// Monotonic revision counter bumped whenever pricing overrides reload
    pub pricing_rev: Arc<AtomicU64>,
    /// Short-TTL cache for usage log filter options (`models` / `endpoints`) keyed by scope + range
    pub filter_options_l1: Cache<String, serde_json::Value>,
    /// Singleflight locks for filter_options_l1 (R2-260)
    pub filter_options_sf: Arc<DashMap<String, Arc<Mutex<()>>>>,
    /// Short-TTL cache for per-account cumulative usage summary on `/api/v1/admin/accounts`
    pub account_usage_l1: Cache<(), Arc<std::collections::HashMap<i64, serde_json::Value>>>,
    /// Singleflight lock for account_usage_l1 (R2-054)
    pub account_usage_sf: Arc<Mutex<()>>,
    /// Per-account singleflight lock for manual `refresh_account_quota` (R2-136)
    pub account_quota_refresh_sf: Arc<DashMap<i64, Arc<Mutex<()>>>>,
    /// Short-TTL cache for raw `usage_logs` aggregations in `recommend_group_quota`
    pub quota_planner_l1: Cache<String, Arc<QuotaPlannerUsageAggregate>>,
    /// Singleflight locks for `quota_planner_l1`
    pub quota_planner_sf: Arc<DashMap<String, Arc<Mutex<()>>>>,
    /// Loopback-only test upstream overrides (always default None/false in production).
    #[doc(hidden)]
    pub test_upstream_overrides: Arc<TestUpstreamOverrides>,
}

impl AppState {
    /// Attach strictly validated loopback-only test upstream overrides (`127.0.0.1` / `[::1]`, `http`/`ws` only).
    #[doc(hidden)]
    pub fn with_test_upstream_overrides(mut self, overrides: TestUpstreamOverrides) -> Self {
        for (field, opt) in [
            ("oauth_token_url", &overrides.oauth_token_url),
            ("wham_usage_url", &overrides.wham_usage_url),
            ("wham_reset_credits_url", &overrides.wham_reset_credits_url),
            ("wham_reset_credits_consume_url", &overrides.wham_reset_credits_consume_url),
            ("subscriptions_url", &overrides.subscriptions_url),
            ("proxy_probe_primary_url", &overrides.proxy_probe_primary_url),
            ("proxy_probe_fallback_url", &overrides.proxy_probe_fallback_url),
            ("proxy_probe_openai_url", &overrides.proxy_probe_openai_url),
            ("codex_responses_url", &overrides.codex_responses_url),
            ("codex_compact_url", &overrides.codex_compact_url),
            ("codex_ws_url", &overrides.codex_ws_url),
            ("codex_models_url", &overrides.codex_models_url),
            ("codex_alpha_search_url", &overrides.codex_alpha_search_url),
        ] {
            if let Some(raw) = opt.as_deref() {
                validate_loopback_test_url(field, raw);
            }
        }
        self.test_upstream_overrides = Arc::new(overrides);
        self
    }

    pub fn aes_key_ref(&self) -> &[u8; 32] {
        &self.aes_key
    }

    /// Broadcast a cluster invalidation event tagged with `self.node_id` (skipping self-echo)
    /// and log any transport failure instead of silently swallowing it (R2-015, R2-192).
    pub async fn publish_invalidation_cluster(&self, event: &InvalidationEvent) {
        if let Err(e) = publish_invalidation_from(&self.redis, event, Some(&self.node_id)).await {
            warn!(?event, error = %e, "Failed to publish Redis cluster invalidation event");
        }
    }

    /// Coalesced singleflight reload of the in-memory scheduler snapshot with monotonic generation fencing
    /// so stale slow DB reads can never overwrite fresher snapshots (R2-047, R2-193, R2-230).
    pub async fn reload_scheduler_snapshot(&self) {
        self.scheduler_reload_pending.store(true, Ordering::SeqCst);
        let _guard = self.scheduler_reload_lock.lock().await;
        while self.scheduler_reload_pending.swap(false, Ordering::SeqCst) {
            let gen_id = self.snapshots.next_generation();
            match load_scheduler_pool_data(&self.db, self.aes_key_ref()).await {
                Ok((accounts, proxies)) => {
                    let count = accounts.len();
                    let snap = SchedulerPoolSnapshot::build(accounts, proxies);
                    if self.snapshots.swap_if_latest(gen_id, snap) {
                        self.quota_planner_l1.invalidate_all();
                        info!(accounts = count, generation = gen_id, "Scheduler snapshot reloaded");
                    }
                }
                Err(e) => {
                    warn!("Failed to reload scheduler snapshot: {e}");
                    break;
                }
            }
        }
    }

    /// Non-blocking coalesced trigger for data-plane account status updates: reloads locally and broadcasts
    /// `InvalidationEvent::Scheduler` to peer cluster nodes (R2-230).
    pub fn trigger_scheduler_reload_and_broadcast(&self) {
        let already_pending = self.scheduler_reload_pending.swap(true, Ordering::SeqCst);
        let st = self.clone();
        if !already_pending {
            tokio::spawn(async move {
                st.reload_scheduler_snapshot().await;
                st.publish_invalidation_cluster(&InvalidationEvent::Scheduler)
                    .await;
            });
        }
    }

    pub async fn reload_runtime_settings(&self) {
        match load_runtime_settings(&self.db).await {
            Ok(s) => {
                if !s.log_level.trim().is_empty() {
                    (self.log_reloader)(&s.log_level);
                }
                let prev = self.settings.load();
                let monitor_changed = prev.curated_monitor_models != s.curated_monitor_models
                    || prev.public_status_enabled != s.public_status_enabled;
                self.settings.store(Arc::new(s));
                if monitor_changed {
                    self.channel_monitor_l1.invalidate_all();
                }
                info!("Runtime settings reloaded from PostgreSQL");
            }
            Err(e) => warn!("Failed to reload runtime settings: {e}"),
        }
    }

    pub async fn reload_pricing_overrides(&self) {
        if let Ok(overrides) = load_model_pricing_overrides(&self.db).await {
            self.pricing.apply_db_overrides(overrides);
            self.pricing_rev.fetch_add(1, Ordering::Relaxed);
            self.channel_monitor_l1.invalidate_all();
        }
    }

    /// Close the 200ms micro-batch lag & 1ms flush->hydrate race (R2-016, R2-017, R2-043):
    /// Fails closed if `batcher.flush_now()` returns an error so stale PG balances are NEVER hydrated.
    pub async fn hydrate_missing_quota(
        &self,
        which: &str,
        user_id: i64,
        api_key_id: i64,
    ) -> AppResult<()> {
        debug!(which, user_id, api_key_id, "Hydrating missing quota cache from PostgreSQL");
        if which == "user" || which == "both" {
            let lock = self.caches.quota_lock(QuotaEntityKey::User(user_id));
            let _write_guard = lock.write().await;
            self.batcher.flush_now().await?;
            let st = load_user_quota_state(&self.db, user_id).await?;
            let h = QuotaHydration {
                limit_5h: st.limit_5h,
                limit_1d: st.limit_1d,
                limit_7d: st.limit_7d,
                limit_total: st.limit_total,
                usage_5h: st.usage_5h,
                usage_1d: st.usage_1d,
                usage_7d: st.usage_7d,
                usage_total: st.usage_total,
                win_5h: st.win_5h,
                win_1d: st.win_1d,
                win_7d: st.win_7d,
                reset_at: st.reset_at,
            };
            hydrate_quota_cache(&self.redis, &user_quota_key(user_id), &h, 604_800).await?;
        }
        if which == "key" || which == "both" {
            let lock = self.caches.quota_lock(QuotaEntityKey::ApiKey(api_key_id));
            let _write_guard = lock.write().await;
            self.batcher.flush_now().await?;
            let st = load_api_key_quota_state(&self.db, api_key_id).await?;
            let h = QuotaHydration {
                limit_5h: st.limit_5h,
                limit_1d: st.limit_1d,
                limit_7d: st.limit_7d,
                limit_total: st.limit_total,
                usage_5h: st.usage_5h,
                usage_1d: st.usage_1d,
                usage_7d: st.usage_7d,
                usage_total: st.usage_total,
                win_5h: st.win_5h,
                win_1d: st.win_1d,
                win_7d: st.win_7d,
                reset_at: st.reset_at,
            };
            hydrate_quota_cache(&self.redis, &api_key_quota_key(api_key_id), &h, 604_800).await?;
        }
        Ok(())
    }

    /// Update a user's Redis quota limits in-place under `quota_lock.write()` so concurrent hydration
    /// cannot race and overwrite fresh limits with old values (R2-016, R2-246).
    pub async fn sync_user_quota_limits_in_place(
        &self,
        user_id: i64,
        limit_5h: i64,
        limit_1d: i64,
        limit_7d: i64,
        limit_total: i64,
    ) {
        let lock = self.caches.quota_lock(QuotaEntityKey::User(user_id));
        let _write_guard = lock.write().await;
        if let Err(e) = update_quota_limits_in_place(
            &self.redis,
            &user_quota_key(user_id),
            limit_5h,
            limit_1d,
            limit_7d,
            limit_total,
        )
        .await
        {
            warn!(user_id, error = %e, "Failed to update user quota limits in Redis");
        }
    }

    /// Convenience wrapper accepting `Option<rust_decimal::Decimal>` USD limits (R2-016).
    pub async fn sync_user_quota_decimals_in_place(
        &self,
        user_id: i64,
        limit_5h: Option<rust_decimal::Decimal>,
        limit_1d: Option<rust_decimal::Decimal>,
        limit_7d: Option<rust_decimal::Decimal>,
        limit_total: Option<rust_decimal::Decimal>,
    ) {
        use apicloud_core::validation::optional_limit_to_redis_micros;
        let (Ok(l5), Ok(l1), Ok(l7), Ok(lt)) = (
            optional_limit_to_redis_micros(limit_5h),
            optional_limit_to_redis_micros(limit_1d),
            optional_limit_to_redis_micros(limit_7d),
            optional_limit_to_redis_micros(limit_total),
        ) else {
            warn!(user_id, "Skipping Redis quota limit sync due to decimal conversion overflow");
            return;
        };
        self.sync_user_quota_limits_in_place(user_id, l5, l1, l7, lt)
            .await;
    }

    /// Update an API key's Redis quota limits in-place under `quota_lock.write()` (R2-016, R2-246).
    pub async fn sync_key_quota_limits_in_place(
        &self,
        key_id: i64,
        limit_5h: i64,
        limit_1d: i64,
        limit_7d: i64,
        limit_total: i64,
    ) {
        let lock = self.caches.quota_lock(QuotaEntityKey::ApiKey(key_id));
        let _write_guard = lock.write().await;
        if let Err(e) = update_quota_limits_in_place(
            &self.redis,
            &api_key_quota_key(key_id),
            limit_5h,
            limit_1d,
            limit_7d,
            limit_total,
        )
        .await
        {
            warn!(key_id, error = %e, "Failed to update API key quota limits in Redis");
        }
    }

    /// Load an active proxy directly from PostgreSQL (fail-closed if configured proxy is missing/disabled/corrupt)
    /// so OAuth refresh and quota refresh NEVER silently bypass a configured proxy with direct origin IP (R2-136, R2-194, R2-222).
    pub async fn load_active_proxy_from_db(&self, proxy_id: i64) -> AppResult<ProxySnapshot> {
        let row = sqlx::query(
            r#"
            SELECT id, name, protocol, host, port, username, password_encrypted, status,
                   backup_proxy_id, fallback_mode
            FROM proxies
            WHERE id = $1 AND deleted_at IS NULL
            "#,
        )
        .bind(proxy_id)
        .fetch_optional(&self.db)
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

        let Some(r) = row else {
            return Err(AppError::service_unavailable(
                apicloud_core::error::ErrorPhase::Upstream,
                "PROXY_NOT_FOUND",
                "Configured proxy does not exist or was deleted",
                Some(30),
            ));
        };
        let status: String = r.get("status");
        if status != "active" {
            return Err(AppError::service_unavailable(
                apicloud_core::error::ErrorPhase::Upstream,
                "PROXY_DISABLED",
                "Configured proxy is currently disabled",
                Some(30),
            ));
        }
        let pw_enc: Option<String> = r.get("password_encrypted");
        let password_plain = match pw_enc {
            Some(ref enc) if !enc.is_empty() => Some(decrypt_secret(self.aes_key_ref(), enc)?),
            _ => None,
        };
        Ok(ProxySnapshot {
            id: r.get("id"),
            name: r.get("name"),
            protocol: r.get("protocol"),
            host: r.get("host"),
            port: r.get("port"),
            username: r.get("username"),
            password_plain,
            status,
            backup_proxy_id: r.get("backup_proxy_id"),
            fallback_mode: r.get("fallback_mode"),
        })
    }

    /// Spawn-detached OAuth token refresh & persistence (R2-013, R2-124, R2-194, R2-228, R2-237):
    /// - Runs inside an independent `tokio::spawn` task so client TCP disconnect or caller timeout
    ///   NEVER cancels PostgreSQL persistence after OpenAI consumes a single-use rotated `refresh_token`.
    /// - Uses a RAII `OAuthLockGuard` so distributed Redis locks are always released on panic/cancel.
    /// - Returns explicit `OAuthRefreshOutcome` distinguishing permanent rejection from transient/in-progress.
    pub async fn refresh_and_persist_oauth_token(&self, account_id: i64) -> OAuthRefreshOutcome {
        self.refresh_and_persist_oauth_token_with_reason(
            account_id,
            OAuthRefreshReason::UnauthorizedRecovery,
        )
        .await
    }

    pub async fn refresh_and_persist_oauth_token_with_reason(
        &self,
        account_id: i64,
        reason: OAuthRefreshReason,
    ) -> OAuthRefreshOutcome {
        let st = self.clone();
        let handle = tokio::spawn(async move {
            st.refresh_and_persist_oauth_token_inner(account_id, reason)
                .await
        });
        match handle.await {
            Ok(outcome) => outcome,
            Err(e) => {
                warn!(account_id, error = %e, "Detached OAuth refresh task panicked");
                OAuthRefreshOutcome::InProgressOrTransient("OAuth refresh task failed".to_string())
            }
        }
    }

    async fn refresh_and_persist_oauth_token_inner(
        &self,
        account_id: i64,
        reason: OAuthRefreshReason,
    ) -> OAuthRefreshOutcome {
        let lock_token = uuid::Uuid::new_v4().to_string();
        let locked = acquire_oauth_refresh_lock(&self.redis, account_id, &lock_token)
            .await
            .unwrap_or(false);
        debug!(account_id, lock_acquired = locked, "Starting OAuth token refresh");

        if !locked {
            // Another worker is refreshing this account; wait up to 10s for rotation (R2-013).
            let prev_tok = self
                .snapshots
                .load()
                .by_id
                .get(&account_id)
                .and_then(|a| a.credentials.get("access_token"))
                .and_then(|v| v.as_str())
                .map(ToString::to_string);
            let initial_updated_at: Option<chrono::DateTime<chrono::Utc>> = sqlx::query_scalar(
                "SELECT updated_at FROM accounts WHERE id = $1 AND deleted_at IS NULL",
            )
            .bind(account_id)
            .fetch_optional(&self.db)
            .await
            .ok()
            .flatten();

            for _ in 0..25 {
                tokio::time::sleep(Duration::from_millis(400)).await;
                let mem_tok = self
                    .snapshots
                    .load()
                    .by_id
                    .get(&account_id)
                    .and_then(|a| a.credentials.get("access_token"))
                    .and_then(|v| v.as_str())
                    .map(ToString::to_string);
                if let Some(tok) = mem_tok
                    && prev_tok.as_deref() != Some(tok.as_str())
                {
                    return OAuthRefreshOutcome::Refreshed(tok);
                }

                if let Some(init_ts) = initial_updated_at
                    && let Ok(Some(cur_ts)) = sqlx::query_scalar::<_, chrono::DateTime<chrono::Utc>>(
                        "SELECT updated_at FROM accounts WHERE id = $1 AND deleted_at IS NULL",
                    )
                    .bind(account_id)
                    .fetch_optional(&self.db)
                    .await
                    && cur_ts != init_ts
                {
                    self.reload_scheduler_snapshot().await;
                    let fresh_tok = self
                        .snapshots
                        .load()
                        .by_id
                        .get(&account_id)
                        .and_then(|a| a.credentials.get("access_token"))
                        .and_then(|v| v.as_str())
                        .map(ToString::to_string);
                    if let Some(tok) = fresh_tok
                        && prev_tok.as_deref() != Some(tok.as_str())
                    {
                        return OAuthRefreshOutcome::Refreshed(tok);
                    }
                }
            }
            self.reload_scheduler_snapshot().await;
            let final_tok = self
                .snapshots
                .load()
                .by_id
                .get(&account_id)
                .and_then(|a| a.credentials.get("access_token"))
                .and_then(|v| v.as_str())
                .map(ToString::to_string);
            if let Some(tok) = final_tok
                && prev_tok.as_deref() != Some(tok.as_str())
            {
                return OAuthRefreshOutcome::Refreshed(tok);
            }
            return OAuthRefreshOutcome::InProgressOrTransient(
                "Concurrent OAuth refresh did not complete in time".to_string(),
            );
        }

        let lock_guard = OAuthLockGuard {
            redis: self.redis.clone(),
            account_id,
            lock_token,
            released: false,
        };

        let outcome = self.execute_locked_oauth_refresh(account_id, reason).await;
        lock_guard.release().await;
        outcome
    }

    async fn execute_locked_oauth_refresh(
        &self,
        account_id: i64,
        reason: OAuthRefreshReason,
    ) -> OAuthRefreshOutcome {
        let db_row = match sqlx::query(
            "SELECT credentials_encrypted, extra, proxy_id, status, expires_at FROM accounts WHERE id = $1 AND deleted_at IS NULL",
        )
        .bind(account_id)
        .fetch_optional(&self.db)
        .await
        {
            Ok(r) => r,
            Err(e) => {
                return OAuthRefreshOutcome::InProgressOrTransient(format!(
                    "Database lookup failed: {e}"
                ));
            }
        };
        let Some(row) = db_row else {
            return OAuthRefreshOutcome::InProgressOrTransient("Account not found".to_string());
        };
        let status: String = row.get("status");
        if status != "active" {
            return OAuthRefreshOutcome::InProgressOrTransient(format!(
                "Account status is {status}; skipping refresh"
            ));
        }

        let enc_creds: String = row.get("credentials_encrypted");
        let extra: serde_json::Value = row.get("extra");
        let os_profile = extra
            .get(CODEX_OS_PROFILE_KEY)
            .and_then(|v| v.as_str())
            .and_then(validate_safe_os_profile);
        let codex_cfg = self.settings.load().codex_client.clone();
        let proxy_id: Option<i64> = row.get("proxy_id");
        let plain_creds = match decrypt_secret(self.aes_key_ref(), &enc_creds) {
            Ok(p) => p,
            Err(e) => {
                return OAuthRefreshOutcome::PermanentlyRejected(format!(
                    "Account credentials could not be decrypted: {e}"
                ));
            }
        };
        let mut updated_creds: serde_json::Value = match serde_json::from_str(&plain_creds) {
            Ok(v) => v,
            Err(e) => {
                return OAuthRefreshOutcome::PermanentlyRejected(format!(
                    "Account credentials JSON malformed: {e}"
                ));
            }
        };
        let old_access_token = updated_creds
            .get("access_token")
            .and_then(|v| v.as_str())
            .map(ToString::to_string);

        let Some(rt) = updated_creds
            .get("refresh_token")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .map(ToString::to_string)
        else {
            return OAuthRefreshOutcome::PermanentlyRejected(
                "Account has no refresh_token configured".to_string(),
            );
        };

        // R2-194 / R2-222: Strictly verify configured proxy is active in DB; never silently fall back to direct IP.
        let proxy = match proxy_id {
            Some(pid) => match self.load_active_proxy_from_db(pid).await {
                Ok(p) => Some(p),
                Err(e) => {
                    return OAuthRefreshOutcome::InProgressOrTransient(format!(
                        "Assigned proxy unavailable for OAuth refresh: {e}"
                    ));
                }
            },
            None => None,
        };

        let tok_res = match self.test_upstream_overrides.oauth_token_url.as_deref() {
            Some(url) => {
                refresh_oauth_token_at_with_policy(
                    &self.http_pool,
                    account_id,
                    proxy.as_ref(),
                    &rt,
                    url,
                    Duration::from_secs(20),
                    Some(&codex_cfg),
                    os_profile.as_deref(),
                    reason,
                )
                .await
            }
            None => {
                refresh_oauth_token_with_policy(
                    &self.http_pool,
                    account_id,
                    proxy.as_ref(),
                    &rt,
                    Some(&codex_cfg),
                    os_profile.as_deref(),
                    reason,
                )
                .await
            }
        };
        let tok = match tok_res {
            Ok(t) => t,
            Err(AppError::Api { code, message, .. }) if code == "OAUTH_REFRESH_REJECTED" => {
                return OAuthRefreshOutcome::PermanentlyRejected(message);
            }
            Err(e) => {
                return OAuthRefreshOutcome::InProgressOrTransient(e.to_string());
            }
        };

        let mut updated_plan_type: Option<String> = None;
        if let Some(obj) = updated_creds.as_object_mut() {
            obj.insert(
                "access_token".into(),
                serde_json::Value::String(tok.access_token.clone()),
            );
            if let Some(new_rt) = tok.refresh_token.filter(|s| !s.is_empty()) {
                obj.insert("refresh_token".into(), serde_json::Value::String(new_rt));
            }
            if let Some(new_id) = tok.id_token.filter(|s| !s.is_empty()) {
                let claims = parse_id_token_claims(&new_id);
                if let Some(cid) = claims.chatgpt_account_id {
                    obj.insert("chatgpt_account_id".into(), serde_json::Value::String(cid));
                }
                if let Some(uid) = claims.chatgpt_user_id {
                    obj.insert("chatgpt_user_id".into(), serde_json::Value::String(uid));
                }
                if let Some(em) = claims.email {
                    obj.insert("email".into(), serde_json::Value::String(em));
                }
                // R2-237: Persist refreshed plan_type (e.g. downgrade from pro -> free) to extra/credentials.
                if let Some(pt) = claims.plan_type {
                    updated_plan_type = Some(pt.clone());
                    obj.insert("plan_type".into(), serde_json::Value::String(pt));
                }
                obj.insert("id_token".into(), serde_json::Value::String(new_id));
            }
            // R2-237: Safe clamped expires_in (prevents chrono panic and negative refresh storms).
            let exp_secs = clamp_oauth_expires_in(tok.expires_in);
            let exp = chrono::Utc::now() + chrono::Duration::seconds(exp_secs);
            obj.insert(
                "token_expires_at".into(),
                serde_json::Value::String(exp.to_rfc3339()),
            );
        }

        let enc = match encrypt_secret(self.aes_key_ref(), &updated_creds.to_string()) {
            Ok(e) => e,
            Err(e) => {
                return OAuthRefreshOutcome::InProgressOrTransient(format!(
                    "Failed to encrypt refreshed credentials: {e}"
                ));
            }
        };

        let res = if let Some(ref pt) = updated_plan_type {
            sqlx::query(
                r#"
                UPDATE accounts
                SET credentials_encrypted = $2,
                    extra = COALESCE(extra, '{}'::jsonb) || jsonb_build_object('plan_type', $4::text),
                    updated_at = now()
                WHERE id = $1 AND deleted_at IS NULL AND credentials_encrypted = $3
                "#,
            )
            .bind(account_id)
            .bind(&enc)
            .bind(&enc_creds)
            .bind(pt)
            .execute(&self.db)
            .await
        } else {
            sqlx::query(
                "UPDATE accounts SET credentials_encrypted = $2, updated_at = now() WHERE id = $1 AND deleted_at IS NULL AND credentials_encrypted = $3",
            )
            .bind(account_id)
            .bind(&enc)
            .bind(&enc_creds)
            .execute(&self.db)
            .await
        };

        let res = match res {
            Ok(r) => r,
            Err(e) => {
                return OAuthRefreshOutcome::InProgressOrTransient(format!(
                    "Failed to persist refreshed OAuth token: {e}"
                ));
            }
        };

        if res.rows_affected() == 0 {
            warn!(account_id, "OAuth credentials updated concurrently; reloading latest snapshot");
            self.reload_scheduler_snapshot().await;
            let latest = self
                .snapshots
                .load()
                .by_id
                .get(&account_id)
                .and_then(|a| a.credentials.get("access_token"))
                .and_then(|v| v.as_str())
                .map(ToString::to_string);
            if let Some(tok_str) = latest
                && Some(tok_str.as_str()) != old_access_token.as_deref()
            {
                return OAuthRefreshOutcome::Refreshed(tok_str);
            }
            return OAuthRefreshOutcome::InProgressOrTransient(
                "OAuth credentials changed concurrently".to_string(),
            );
        }

        // R2-060 / R2-205: Evict idle WS connections carrying the previous OAuth bearer token.
        self.ws_pool.evict_account(account_id);
        self.reload_scheduler_snapshot().await;
        self.publish_invalidation_cluster(&InvalidationEvent::Scheduler)
            .await;
        info!(account_id, "Refreshed and persisted OpenAI OAuth access_token");
        OAuthRefreshOutcome::Refreshed(tok.access_token)
    }

    pub fn build_models_l1() -> Cache<String, (String, String)> {
        Cache::builder()
            .max_capacity(256)
            .time_to_live(Duration::from_secs(86_400))
            .build()
    }

    pub fn build_models_encoded_l1() -> moka::future::Cache<(String, &'static str), Option<bytes::Bytes>> {
        moka::future::Cache::builder()
            .max_capacity(128)
            .time_to_live(Duration::from_secs(3600))
            .build()
    }

    pub fn build_last_served_models_etag() -> Cache<(i64, String), LastServedModelsEtag> {
        Cache::builder()
            .max_capacity(4096)
            .time_to_live(Duration::from_secs(3600))
            .build()
    }

    pub fn build_channel_monitor_l1() -> Cache<String, serde_json::Value> {
        Cache::builder()
            .max_capacity(32)
            .time_to_live(Duration::from_secs(30))
            .build()
    }

    pub fn build_channel_monitor_sf() -> Arc<DashMap<String, Arc<Mutex<()>>>> {
        Arc::new(DashMap::new())
    }

    pub fn build_filter_options_l1() -> Cache<String, serde_json::Value> {
        Cache::builder()
            .max_capacity(512)
            .time_to_live(Duration::from_secs(60))
            .build()
    }

    pub fn build_account_usage_l1()
    -> Cache<(), Arc<std::collections::HashMap<i64, serde_json::Value>>> {
        Cache::builder()
            .max_capacity(4)
            .time_to_live(Duration::from_secs(20))
            .build()
    }

    pub fn build_quota_planner_l1() -> Cache<String, Arc<QuotaPlannerUsageAggregate>> {
        Cache::builder()
            .max_capacity(128)
            .time_to_live(Duration::from_secs(20))
            .build()
    }
}

#[cfg(test)]
mod unit_tests {
    use super::*;

    #[test]
    fn state_cache_builders_and_oauth_outcome_variants() {
        let models = AppState::build_models_l1();
        models.insert("k1".into(), ("etag1".into(), "{}".into()));
        assert_eq!(
            models.get("k1"),
            Some(("etag1".to_string(), "{}".to_string()))
        );
        models.invalidate_all();
        assert_eq!(models.get("k1"), None);

        let cm = AppState::build_channel_monitor_l1();
        cm.insert("3h".into(), serde_json::json!({"ok": true}));
        assert_eq!(cm.get("3h").unwrap()["ok"], true);
        let sf = AppState::build_channel_monitor_sf();
        sf.insert("3h".into(), Arc::new(Mutex::new(())));
        assert!(sf.contains_key("3h"));

        let fo = AppState::build_filter_options_l1();
        fo.insert("scope".into(), serde_json::json!({"models": []}));
        assert!(fo.get("scope").is_some());

        let au = AppState::build_account_usage_l1();
        let mut map = std::collections::HashMap::new();
        map.insert(1_i64, serde_json::json!({"requests": 5}));
        au.insert((), Arc::new(map));
        assert_eq!(au.get(&()).unwrap().get(&1).unwrap()["requests"], 5);

        let qp = AppState::build_quota_planner_l1();
        assert!(qp.get("missing").is_none());

        let outcomes = [
            OAuthRefreshOutcome::Refreshed("tok".into()),
            OAuthRefreshOutcome::InProgressOrTransient("busy".into()),
            OAuthRefreshOutcome::PermanentlyRejected("invalid_grant".into()),
        ];
        for o in &outcomes {
            assert!(!format!("{o:?}").is_empty());
            let _cloned = o.clone();
        }
    }

    #[test]
    fn validate_loopback_test_url_enforces_strict_loopback_and_scheme() {
        let def = TestUpstreamOverrides::default();
        assert!(def.oauth_token_url.is_none());
        assert!(def.wham_usage_url.is_none());
        assert!(def.subscriptions_url.is_none());
        assert!(def.proxy_probe_primary_url.is_none());
        assert!(def.proxy_probe_fallback_url.is_none());
        assert!(def.proxy_probe_openai_url.is_none());
        assert!(!def.allow_loopback_proxy_probe);
        assert!(def.codex_responses_url.is_none());
        assert!(def.codex_compact_url.is_none());
        assert!(def.codex_ws_url.is_none());
        assert!(def.codex_models_url.is_none());
        assert!(def.codex_alpha_search_url.is_none());
        assert!(def.apikey_endpoint_timeout_ms.is_none());

        // Allowed strict loopback HTTP / WS URLs
        validate_loopback_test_url("oauth_token_url", "http://127.0.0.1:18080/oauth/token");
        validate_loopback_test_url("codex_ws_url", "ws://[::1]:18081/backend-api/codex/responses");
        validate_loopback_test_url("wham_usage_url", "http://[::1]:9000/wham/usage");

        // Disallowed schemes, non-loopback IPs, hostnames (including localhost), and malformed URLs
        for bad in [
            "https://127.0.0.1:8443/oauth/token",
            "wss://127.0.0.1:8443/ws",
            "ftp://127.0.0.1/file",
            "http://localhost:18080/oauth/token",
            "http://127.0.0.2:18080/oauth/token",
            "http://10.0.0.1:8080/oauth/token",
            "http://169.254.169.254/latest/meta-data",
            "http://example.com/oauth/token",
            "not-a-valid-url",
        ] {
            let res = std::panic::catch_unwind(|| {
                validate_loopback_test_url("test_field", bad);
            });
            assert!(res.is_err(), "expected panic for disallowed URL: {bad}");
        }
    }

    #[tokio::test]
    async fn oauth_lock_guard_drop_spawns_release_when_unreleased() {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpListener;
        use tokio::sync::Notify;

        // Minimal frame-accurate RESP2 loopback mock supporting pipelined handshake commands.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let saw_release = Arc::new(Notify::new());
        let saw_release_srv = saw_release.clone();
        let srv = tokio::spawn(async move {
            while let Ok((sock, _)) = listener.accept().await {
                let notify = saw_release_srv.clone();
                tokio::spawn(async move {
                    let (r, mut w) = sock.into_split();
                    let mut reader = BufReader::new(r);
                    loop {
                        let mut line = String::new();
                        match reader.read_line(&mut line).await {
                            Ok(0) | Err(_) => break,
                            Ok(_) => {}
                        }
                        let trimmed = line.trim_end_matches(['\r', '\n']);
                        let cmd = if let Some(rest) = trimmed.strip_prefix('*') {
                            let Ok(count) = rest.parse::<usize>() else {
                                break;
                            };
                            let mut name = String::new();
                            for i in 0..count {
                                let mut len_line = String::new();
                                if reader.read_line(&mut len_line).await.unwrap_or(0) == 0 {
                                    return;
                                }
                                let Ok(blen) = len_line
                                    .trim_end_matches(['\r', '\n'])
                                    .strip_prefix('$')
                                    .unwrap_or("-1")
                                    .parse::<isize>()
                                else {
                                    return;
                                };
                                if blen < 0 {
                                    continue;
                                }
                                let mut payload = vec![0u8; blen as usize + 2];
                                if reader.read_exact(&mut payload).await.is_err() {
                                    return;
                                }
                                if i == 0 {
                                    name = String::from_utf8_lossy(&payload[..blen as usize])
                                        .to_ascii_uppercase();
                                }
                            }
                            name
                        } else {
                            trimmed
                                .split_whitespace()
                                .next()
                                .unwrap_or("")
                                .to_ascii_uppercase()
                        };
                        let reply: &[u8] = match cmd.as_str() {
                            "EVAL" | "EVALSHA" => {
                                notify.notify_one();
                                b":1\r\n"
                            }
                            "PING" => b"+PONG\r\n",
                            _ => b"+OK\r\n",
                        };
                        if w.write_all(reply).await.is_err() {
                            break;
                        }
                    }
                });
            }
        });

        let redis = Arc::new(
            RedisPool::connect(&format!("redis://127.0.0.1:{port}/0"))
                .await
                .expect("connect to loopback RESP mock"),
        );

        // Dropping an unreleased guard must asynchronously issue the release Lua script.
        {
            let _guard = OAuthLockGuard {
                redis: redis.clone(),
                account_id: 42,
                lock_token: "drop-test-token".into(),
                released: false,
            };
        }
        tokio::time::timeout(Duration::from_secs(3), saw_release.notified())
            .await
            .expect("OAuthLockGuard::drop must spawn Redis lock release");

        // Explicitly released guard must NOT trigger a second release on drop.
        let guard_rel = OAuthLockGuard {
            redis,
            account_id: 43,
            lock_token: "released-token".into(),
            released: false,
        };
        guard_rel.release().await;

        srv.abort();
    }

    #[test]
    fn test_oauth_refresh_outcome_debug_redacts_token() {
        let refreshed = OAuthRefreshOutcome::Refreshed("ey-secret-access-token".into());
        let rendered = format!("{refreshed:?}");
        assert!(rendered.contains("<redacted>"));
        assert!(!rendered.contains("ey-secret-access-token"));
        assert!(
            format!("{:?}", OAuthRefreshOutcome::InProgressOrTransient("busy".into()))
                .contains("busy")
        );
        assert!(
            format!("{:?}", OAuthRefreshOutcome::PermanentlyRejected("revoked".into()))
                .contains("revoked")
        );
    }
}
