use apicloud_core::budget::BodyMemoryBudget;
use apicloud_core::config::{BootstrapConfig, RuntimeSettings};
use apicloud_core::crypto::{decrypt_secret, encrypt_secret};
use apicloud_core::pricing::PricingCatalog;
use apicloud_db::batcher::SettlementBatcher;
use apicloud_db::repos::{
    load_api_key_quota_state, load_model_pricing_overrides, load_runtime_settings,
    load_scheduler_pool_data, load_user_quota_state,
};
use apicloud_openai::oauth::{parse_id_token_claims, refresh_oauth_token};
use apicloud_openai::pool::UpstreamClientPool;
use apicloud_openai::ws::UpstreamWsPool;
use apicloud_redis::cache::{GatewayCaches, InvalidationEvent, QuotaEntityKey, publish_invalidation};
use apicloud_redis::client::RedisPool;
use apicloud_redis::lua::{
    QuotaHydration, api_key_quota_key, hydrate_quota_cache, user_quota_key,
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
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::sync::Mutex;
use tracing::{debug, info, warn};

pub type LogReloadFn = Arc<dyn Fn(&str) + Send + Sync>;

#[derive(Clone)]
pub struct AppState {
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
    pub aes_key: [u8; 32],
    pub jwt_secret: String,
    pub log_reloader: LogReloadFn,
    /// L1 Codex models manifest cache: cache_key -> (etag, body_json_string)
    pub models_l1: Cache<String, (String, String)>,
    /// Singleflight locks for upstream Codex manifest fetches (bounded via strong_count pruning)
    pub models_sf: Arc<DashMap<String, Arc<Mutex<()>>>>,
    /// OAuth PKCE transient state map: state -> (code_verifier, redirect_uri, expires_at)
    pub oauth_states: Cache<String, (String, String)>,
    /// Short-TTL cache for `/api/v1/public/channel-monitor` keyed by range + pricing rev + curated models
    pub channel_monitor_l1: Cache<String, serde_json::Value>,
    /// Persistent singleflight locks for channel-monitor cache population (prevents moka TTL eviction stampede)
    pub channel_monitor_sf: Arc<DashMap<String, Arc<Mutex<()>>>>,
    /// Monotonic revision counter bumped whenever pricing overrides reload (ADMIN-17)
    pub pricing_rev: Arc<AtomicU64>,
    /// Short-TTL cache for usage log filter options (`models` / `endpoints`) keyed by scope + range
    pub filter_options_l1: Cache<String, serde_json::Value>,
    /// Short-TTL cache for per-account cumulative usage summary on `/api/v1/admin/accounts`
    pub account_usage_l1: Cache<(), Arc<std::collections::HashMap<i64, serde_json::Value>>>,
}

impl AppState {
    pub async fn reload_scheduler_snapshot(&self) {
        match load_scheduler_pool_data(&self.db, &self.aes_key).await {
            Ok((accounts, proxies)) => {
                let count = accounts.len();
                self.snapshots
                    .swap(SchedulerPoolSnapshot::build(accounts, proxies));
                info!(accounts = count, "Scheduler snapshot reloaded");
            }
            Err(e) => warn!("Failed to reload scheduler snapshot: {e}"),
        }
    }

    pub async fn reload_runtime_settings(&self) {
        match load_runtime_settings(&self.db).await {
            Ok(s) => {
                (self.log_reloader)(&s.log_level);
                self.settings.store(Arc::new(s));
                self.channel_monitor_l1.invalidate_all();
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

    /// Close the 200ms micro-batch lag & 1ms flush->hydrate race:
    /// 1. Acquires per-entity async WRITE lock (normal settles hold READ lock!)
    /// 2. Calls `batcher.flush_now().await` so PG reflects 100% of completed requests
    /// 3. Reads authoritative PG usage + windows
    /// 4. Atomically hydrates Redis via HSETNX (`hydrate_quota_cache.lua`)
    pub async fn hydrate_missing_quota(
        &self,
        which: &str,
        user_id: i64,
        api_key_id: i64,
    ) -> apicloud_core::error::AppResult<()> {
        debug!(which, user_id, api_key_id, "Hydrating missing quota cache from PostgreSQL");
        if which == "user" || which == "both" {
            let lock = self.caches.quota_lock(QuotaEntityKey::User(user_id));
            let _write_guard = lock.write().await;
            self.batcher.flush_now().await;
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
            };
            hydrate_quota_cache(&self.redis, &user_quota_key(user_id), &h, 604_800).await?;
        }
        if which == "key" || which == "both" {
            let lock = self.caches.quota_lock(QuotaEntityKey::ApiKey(api_key_id));
            let _write_guard = lock.write().await;
            self.batcher.flush_now().await;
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
            };
            hydrate_quota_cache(&self.redis, &api_key_quota_key(api_key_id), &h, 604_800).await?;
        }
        Ok(())
    }

    /// Refresh an OAuth account's `access_token` using a distributed Redis lock,
    /// encrypt and persist the updated credentials back to PostgreSQL, broadcast cluster invalidation,
    /// and reload the in-memory scheduler snapshot.
    pub async fn refresh_and_persist_oauth_token(
        &self,
        account_id: i64,
    ) -> apicloud_core::error::AppResult<Option<String>> {
        let lock_token = uuid::Uuid::new_v4().to_string();
        let locked = acquire_oauth_refresh_lock(&self.redis, account_id, &lock_token)
            .await
            .unwrap_or(false);
        debug!(account_id, lock_acquired = locked, "Starting OAuth token refresh");
        if !locked {
            // Another worker is refreshing this account; wait briefly (up to 3.5s) until token rotates.
            let prev_tok = self
                .snapshots
                .load()
                .by_id
                .get(&account_id)
                .and_then(|a| a.credentials.get("access_token"))
                .and_then(|v| v.as_str())
                .map(ToString::to_string);
            let initial_updated_at: Option<chrono::DateTime<chrono::Utc>> = match sqlx::query_scalar(
                "SELECT updated_at FROM accounts WHERE id = $1 AND deleted_at IS NULL",
            )
            .bind(account_id)
            .fetch_optional(&self.db)
            .await
            {
                Ok(v) => v,
                Err(e) => {
                    warn!(account_id, error = %e, "Failed to probe initial updated_at before OAuth wait");
                    None
                }
            };

            for _ in 0..10 {
                tokio::time::sleep(Duration::from_millis(350)).await;
                let mem_tok = self
                    .snapshots
                    .load()
                    .by_id
                    .get(&account_id)
                    .and_then(|a| a.credentials.get("access_token"))
                    .and_then(|v| v.as_str())
                    .map(ToString::to_string);
                if mem_tok.is_some() && mem_tok != prev_tok {
                    return Ok(mem_tok);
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
                    if fresh_tok.is_some() && fresh_tok != prev_tok {
                        return Ok(fresh_tok);
                    }
                }
            }
            // Final authoritative DB reload before giving up; never return stale expired token (F-026)
            self.reload_scheduler_snapshot().await;
            let final_tok = self
                .snapshots
                .load()
                .by_id
                .get(&account_id)
                .and_then(|a| a.credentials.get("access_token"))
                .and_then(|v| v.as_str())
                .map(ToString::to_string);
            if final_tok.is_some() && final_tok != prev_tok {
                return Ok(final_tok);
            }
            return Ok(None);
        }

        let result = async {
            // Read authoritative credentials_encrypted + updated_at directly from PG (ADMIN-07)
            let db_row = sqlx::query(
                "SELECT credentials_encrypted, proxy_id, updated_at FROM accounts WHERE id = $1 AND deleted_at IS NULL",
            )
            .bind(account_id)
            .fetch_optional(&self.db)
            .await
            .map_err(|e| apicloud_core::error::AppError::Database(e.to_string()))?;
            let Some(row) = db_row else {
                return Ok(None);
            };
            let enc_creds: String = row.get("credentials_encrypted");
            let proxy_id: Option<i64> = row.get("proxy_id");
            let plain_creds = decrypt_secret(&self.aes_key, &enc_creds)?;
            let mut updated_creds: serde_json::Value = serde_json::from_str(&plain_creds)
                .map_err(|e| apicloud_core::error::AppError::Internal(anyhow::anyhow!("Parse creds: {e}")))?;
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
                return Ok(None);
            };
            let snap = self.snapshots.load();
            let proxy = proxy_id.and_then(|pid| snap.proxies.get(&pid).cloned());
            let tok = refresh_oauth_token(&self.http_pool, account_id, proxy.as_deref(), &rt).await?;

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
                    obj.insert("id_token".into(), serde_json::Value::String(new_id));
                }
                let exp = chrono::Utc::now()
                    + chrono::Duration::seconds(tok.expires_in.unwrap_or(3600));
                obj.insert(
                    "token_expires_at".into(),
                    serde_json::Value::String(exp.to_rfc3339()),
                );
            }

            let enc = encrypt_secret(&self.aes_key, &updated_creds.to_string())?;
            // CAS on credentials_encrypted (not updated_at) so concurrent hot-path metadata/cooldown
            // updates never discard a single-use rotated refresh_token (CR-B-01).
            let res = sqlx::query(
                "UPDATE accounts SET credentials_encrypted = $2, updated_at = now() WHERE id = $1 AND deleted_at IS NULL AND credentials_encrypted = $3",
            )
            .bind(account_id)
            .bind(&enc)
            .bind(&enc_creds)
            .execute(&self.db)
            .await
            .map_err(|e| apicloud_core::error::AppError::Database(e.to_string()))?;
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
                if latest.is_some() && latest != old_access_token {
                    return Ok(latest);
                }
                return Ok(None);
            }

            self.reload_scheduler_snapshot().await;
            if let Err(e) = publish_invalidation(&self.redis, &InvalidationEvent::Scheduler).await {
                warn!(account_id, error = %e, "Failed to broadcast Scheduler invalidation after OAuth refresh");
            }
            info!(account_id, "Refreshed and persisted OpenAI OAuth access_token");
            Ok(Some(tok.access_token))
        }
        .await;

        let _ = release_oauth_refresh_lock(&self.redis, account_id, &lock_token).await;
        result
    }

    pub fn build_models_l1() -> Cache<String, (String, String)> {
        Cache::builder()
            .max_capacity(256)
            .time_to_live(Duration::from_secs(3600))
            .build()
    }

    pub fn build_oauth_states() -> Cache<String, (String, String)> {
        Cache::builder()
            .max_capacity(1024)
            .time_to_live(Duration::from_secs(1800))
            .build()
    }

    pub fn build_channel_monitor_l1() -> Cache<String, serde_json::Value> {
        Cache::builder()
            .max_capacity(32)
            .time_to_live(Duration::from_secs(12))
            .build()
    }

    pub fn build_channel_monitor_sf() -> Arc<DashMap<String, Arc<Mutex<()>>>> {
        Arc::new(DashMap::new())
    }

    pub fn build_filter_options_l1() -> Cache<String, serde_json::Value> {
        Cache::builder()
            .max_capacity(256)
            .time_to_live(Duration::from_secs(60))
            .build()
    }

    pub fn build_account_usage_l1() -> Cache<(), Arc<std::collections::HashMap<i64, serde_json::Value>>> {
        Cache::builder()
            .max_capacity(4)
            .time_to_live(Duration::from_secs(20))
            .build()
    }
}
