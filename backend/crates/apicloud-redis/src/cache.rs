use apicloud_core::domain::ApiKeyAuthSnapshot;
use apicloud_core::error::{AppError, AppResult};
use dashmap::DashMap;
use futures_util::StreamExt;
use moka::sync::Cache;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Notify, RwLock};
use tracing::{debug, info, warn};

use crate::client::RedisPool;

pub const INVALIDATE_CHANNEL: &str = "apicloud:invalidate";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum InvalidationEvent {
    AuthAll,
    AuthKey { key_hash_hex: String },
    Scheduler,
    Settings,
    ModelsCache,
    EwmaReset { account_id: i64 },
    ProxyEvict { proxy_id: i64 },
    PricingOverrides,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum QuotaEntityKey {
    User(i64),
    ApiKey(i64),
}

/// L1 in-process lock-free caches + per-entity async RwLock (closing the 1ms flush_now -> hydrate race)
/// + global persistent PSUBSCRIBE dispatcher for sticky slot release wakeups.
pub struct GatewayCaches {
    /// Positive API key auth cache (TTL 200s)
    pub auth_l1: Cache<[u8; 32], Arc<ApiKeyAuthSnapshot>>,
    /// Negative API key auth cache (TTL 30s, max 50k — shields PG from /key-lookup brute force)
    pub auth_negative_l1: Cache<[u8; 32], ()>,
    /// Short-TTL control-plane user status, role & token_version cache:
    /// user_id -> (status, role, token_version) (TTL 12s, cleared on AuthAll)
    pub user_status_l1: Cache<i64, (String, String, i32)>,
    /// Response continuity cache: (group_id, response_id) -> (account_id, user_id, api_key_id)
    pub response_owner_l1: Cache<(i64, String), (i64, i64, i64)>,
    /// Turn-state provenance: (api_key_id, client_session_id) -> minting_account_id
    pub turn_state_provenance: Cache<(i64, String), i64>,
    /// Per-entity async RwLock: normal settle holds read lock; CACHE_MISS hydration & limit updates hold write lock
    quota_locks: DashMap<QuotaEntityKey, Arc<RwLock<()>>>,
    /// Per-account sticky wakeup notifiers fed by global PSUBSCRIBE apicloud:slot_released:*
    slot_notifiers: DashMap<i64, Arc<Notify>>,
}

impl Default for GatewayCaches {
    fn default() -> Self {
        Self::new()
    }
}

impl GatewayCaches {
    pub fn new() -> Self {
        Self {
            auth_l1: Cache::builder()
                .max_capacity(16_384)
                .time_to_live(Duration::from_secs(200))
                .build(),
            auth_negative_l1: Cache::builder()
                .max_capacity(50_000)
                .time_to_live(Duration::from_secs(30))
                .build(),
            user_status_l1: Cache::builder()
                .max_capacity(16_384)
                .time_to_live(Duration::from_secs(12))
                .build(),
            response_owner_l1: Cache::builder()
                .max_capacity(65_536)
                .time_to_live(Duration::from_secs(3600))
                .build(),
            turn_state_provenance: Cache::builder()
                .max_capacity(65_536)
                .time_to_live(Duration::from_secs(3600))
                .build(),
            quota_locks: DashMap::new(),
            slot_notifiers: DashMap::new(),
        }
    }

    pub fn quota_lock(&self, key: QuotaEntityKey) -> Arc<RwLock<()>> {
        if self.quota_locks.len() > 8192 {
            self.quota_locks.retain(|_, v| Arc::strong_count(v) > 1);
        }
        self.quota_locks
            .entry(key)
            .or_insert_with(|| Arc::new(RwLock::new(())))
            .clone()
    }

    pub fn slot_notifier(&self, account_id: i64) -> Arc<Notify> {
        if self.slot_notifiers.len() > 4096 {
            self.slot_notifiers.retain(|_, v| Arc::strong_count(v) > 1);
        }
        self.slot_notifiers
            .entry(account_id)
            .or_insert_with(|| Arc::new(Notify::new()))
            .clone()
    }

    /// Wake a single waiter instead of thundering-herd `notify_waiters()` (R2-067).
    pub fn notify_slot_released(&self, account_id: i64) {
        if let Some(n) = self.slot_notifiers.get(&account_id) {
            n.notify_one();
        }
    }

    pub fn invalidate_auth_key_hex(&self, hex_hash: &str) {
        if let Ok(bytes) = hex_decode_32(hex_hash) {
            self.auth_l1.invalidate(&bytes);
            self.auth_negative_l1.invalidate(&bytes);
        }
    }

    pub fn invalidate_all_auth(&self) {
        self.auth_l1.invalidate_all();
        self.auth_negative_l1.invalidate_all();
        self.user_status_l1.invalidate_all();
    }
}

fn hex_decode_32(s: &str) -> Result<[u8; 32], ()> {
    if !s.is_ascii() || s.len() != 64 {
        return Err(());
    }
    let mut out = [0u8; 32];
    for i in 0..32 {
        out[i] = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).map_err(|_| ())?;
    }
    Ok(out)
}

pub async fn publish_invalidation(redis: &RedisPool, event: &InvalidationEvent) -> AppResult<()> {
    publish_invalidation_from(redis, event, None).await
}

/// Publish an invalidation event optionally tagged with `origin_node_id` so the originating node
/// skips redundant self-echo full DB/AES reloads while still keeping backward compatibility with
/// raw manual `PUBLISH apicloud:invalidate '{"kind":"scheduler"}'` commands (R2-192).
pub async fn publish_invalidation_from(
    redis: &RedisPool,
    event: &InvalidationEvent,
    origin_node_id: Option<&str>,
) -> AppResult<()> {
    let mut val = serde_json::to_value(event)
        .map_err(|e| AppError::Internal(anyhow::anyhow!("Serialize invalidation: {e}")))?;
    if let Some(origin) = origin_node_id
        && let Some(obj) = val.as_object_mut()
    {
        obj.insert("origin".to_string(), serde_json::Value::String(origin.to_string()));
    }
    let payload = serde_json::to_string(&val)
        .map_err(|e| AppError::Internal(anyhow::anyhow!("Serialize invalidation: {e}")))?;
    let mut conn = redis.manager();
    let _: i64 = redis::cmd("PUBLISH")
        .arg(INVALIDATE_CHANNEL)
        .arg(payload)
        .query_async(&mut conn)
        .await
        .map_err(|e| AppError::Redis(format!("Publish invalidation failed: {:?}", e.kind())))?;
    Ok(())
}

/// Spawn persistent global Redis Pub/Sub listener with:
/// 1. Active 30s heartbeat PING (5s timeout) to break half-open TCP deadlocks (R2-192)
/// 2. Self-echo filtering via `origin` node tag (R2-192)
/// 3. Full state resync callback (`on_reconnect`) whenever reconnecting after any disconnect (R2-193)
pub fn spawn_pubsub_listener_with_resync<F, R>(
    redis: Arc<RedisPool>,
    caches: Arc<GatewayCaches>,
    node_id: String,
    on_invalidation: F,
    on_reconnect: R,
) -> tokio::task::JoinHandle<()>
where
    F: Fn(InvalidationEvent) + Send + Sync + 'static,
    R: Fn() + Send + Sync + 'static,
{
    spawn_pubsub_listener_with_timings(
        redis,
        caches,
        node_id,
        Box::new(on_invalidation),
        Box::new(on_reconnect),
        Duration::from_secs(10),
        Duration::from_secs(5),
        Duration::from_secs(30),
        Duration::from_secs(5),
        Duration::from_secs(1),
        None,
    )
}

type InvalidationCallback = Box<dyn Fn(InvalidationEvent) + Send + Sync>;
type ReconnectCallback = Box<dyn Fn() + Send + Sync>;

/// Validate a Redis Pub/Sub heartbeat `PING` response across both RESP2 and RESP3 (BE-01).
/// - RESP2 subscribed connection replies with 2-element Array `["pong", ""]` (case-insensitive)
/// - RESP3 / non-subscribed replies with SimpleString or BulkString `"PONG"`
fn is_valid_pubsub_pong(v: &redis::Value) -> bool {
    match v {
        redis::Value::SimpleString(s) => s.eq_ignore_ascii_case("pong"),
        redis::Value::BulkString(b) => b.eq_ignore_ascii_case(b"pong"),
        redis::Value::Array(items) if !items.is_empty() => matches!(
            &items[0],
            redis::Value::BulkString(b) if b.eq_ignore_ascii_case(b"pong")
        ) || matches!(
            &items[0],
            redis::Value::SimpleString(s) if s.eq_ignore_ascii_case("pong")
        ),
        _ => false,
    }
}

#[allow(clippy::too_many_arguments)]
fn spawn_pubsub_listener_with_timings(
    redis: Arc<RedisPool>,
    caches: Arc<GatewayCaches>,
    node_id: String,
    on_invalidation: InvalidationCallback,
    on_reconnect: ReconnectCallback,
    connect_timeout: Duration,
    subscribe_timeout: Duration,
    heartbeat_interval: Duration,
    heartbeat_timeout: Duration,
    retry_delay: Duration,
    heartbeat_ok_counter: Option<Arc<std::sync::atomic::AtomicUsize>>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut ever_connected = false;
        loop {
            let connect_res =
                tokio::time::timeout(connect_timeout, redis.client().get_async_pubsub()).await;
            match connect_res {
                Ok(Ok(mut pubsub)) => {
                    if let Err(e) = tokio::time::timeout(
                        subscribe_timeout,
                        pubsub.psubscribe("apicloud:slot_released:*"),
                    )
                    .await
                    .unwrap_or_else(|_| {
                        Err(redis::RedisError::from((
                            redis::ErrorKind::IoError,
                            "PSUBSCRIBE timed out",
                        )))
                    }) {
                        warn!("PSUBSCRIBE slot_released failed: {e}");
                        tokio::time::sleep(retry_delay).await;
                        continue;
                    }
                    if let Err(e) = tokio::time::timeout(
                        subscribe_timeout,
                        pubsub.subscribe(INVALIDATE_CHANNEL),
                    )
                    .await
                    .unwrap_or_else(|_| {
                        Err(redis::RedisError::from((
                            redis::ErrorKind::IoError,
                            "SUBSCRIBE timed out",
                        )))
                    }) {
                        warn!("SUBSCRIBE invalidate failed: {e}");
                        tokio::time::sleep(retry_delay).await;
                        continue;
                    }

                    if ever_connected {
                        info!("Redis Pub/Sub reconnected; triggering full cache & snapshot resync");
                        caches.invalidate_all_auth();
                        on_reconnect();
                    } else {
                        ever_connected = true;
                        debug!("Global Redis Pub/Sub listener connected");
                    }

                    let (mut sink, mut stream) = pubsub.split();
                    let mut hb = tokio::time::interval(heartbeat_interval);
                    hb.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                    hb.tick().await; // consume initial immediate tick

                    loop {
                        tokio::select! {
                            maybe_msg = stream.next() => {
                                let Some(msg) = maybe_msg else {
                                    break;
                                };
                                let ch = msg.get_channel_name();
                                if let Some(aid_str) = ch.strip_prefix("apicloud:slot_released:") {
                                    if let Ok(aid) = aid_str.parse::<i64>() {
                                        caches.notify_slot_released(aid);
                                    }
                                } else if ch == INVALIDATE_CHANNEL {
                                    match msg.get_payload::<String>() {
                                        Ok(payload) => match serde_json::from_str::<serde_json::Value>(&payload) {
                                            Ok(val) => {
                                                // Skip self-echo events originated by this node (R2-192)
                                                if val.get("origin").and_then(|v| v.as_str()) == Some(node_id.as_str()) {
                                                    continue;
                                                }
                                                match serde_json::from_value::<InvalidationEvent>(val) {
                                                    Ok(ev) => {
                                                        match &ev {
                                                            InvalidationEvent::AuthAll => caches.invalidate_all_auth(),
                                                            InvalidationEvent::AuthKey { key_hash_hex } => {
                                                                caches.invalidate_auth_key_hex(key_hash_hex);
                                                            }
                                                            _ => {}
                                                        }
                                                        on_invalidation(ev);
                                                    }
                                                    Err(e) => {
                                                        warn!(
                                                            error = %e,
                                                            payload_len = payload.len(),
                                                            "Ignored malformed Redis invalidation event payload"
                                                        );
                                                    }
                                                }
                                            }
                                            Err(e) => {
                                                warn!(
                                                    error = %e,
                                                    payload_len = payload.len(),
                                                    "Ignored non-JSON Redis invalidation event payload"
                                                );
                                            }
                                        },
                                        Err(e) => {
                                            warn!(error = %e, "Failed to read Redis invalidation payload");
                                        }
                                    }
                                }
                            }
                            _ = hb.tick() => {
                                // Active heartbeat PING to detect half-open TCP connections (R2-192, BE-01)
                                match tokio::time::timeout(heartbeat_timeout, sink.ping::<redis::Value>()).await {
                                    Ok(Ok(ref v)) if is_valid_pubsub_pong(v) => {
                                        if let Some(ref c) = heartbeat_ok_counter {
                                            c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                                        }
                                    }
                                    Ok(Ok(v)) => {
                                        warn!("Redis Pub/Sub heartbeat PING returned unexpected value: {v:?}, reconnecting...");
                                        break;
                                    }
                                    Ok(Err(e)) => {
                                        warn!("Redis Pub/Sub heartbeat PING failed: {e}, reconnecting...");
                                        break;
                                    }
                                    Err(_) => {
                                        warn!("Redis Pub/Sub heartbeat PING timed out (5s), reconnecting...");
                                        break;
                                    }
                                }
                            }
                        }
                    }
                    warn!("Redis Pub/Sub stream closed, reconnecting...");
                }
                Ok(Err(e)) => {
                    warn!("Redis Pub/Sub connect failed: {e}");
                }
                Err(_) => {
                    warn!("Redis Pub/Sub connect timed out (10s)");
                }
            }
            tokio::time::sleep(retry_delay).await;
        }
    })
}

/// Backward-compatible wrapper for callers not requiring reconnect resync or custom node_id.
pub fn spawn_pubsub_listener<F>(
    redis: Arc<RedisPool>,
    caches: Arc<GatewayCaches>,
    on_invalidation: F,
) where
    F: Fn(InvalidationEvent) + Send + Sync + 'static,
{
    drop(spawn_pubsub_listener_with_resync(
        redis,
        caches,
        String::new(),
        on_invalidation,
        || {},
    ));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{
        ControllableRedisProxy, MockRespServer, connect_test_redis, global_redis_lock, unique_id,
    };
    use apicloud_core::domain::{
        CodexModelsManifestConfig, GroupSnapshot, ModelAllowlist, SystemRole,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::Mutex;

    fn dummy_auth_snapshot(api_key_id: i64, user_id: i64) -> Arc<ApiKeyAuthSnapshot> {
        Arc::new(ApiKeyAuthSnapshot {
            api_key_id,
            key_prefix: "sk-test".into(),
            key_last4: "1234".into(),
            key_name: "test".into(),
            key_status: "active".into(),
            key_expires_at: None,
            key_quota_limit: None,
            key_rate_limit_5h: None,
            key_rate_limit_1d: None,
            key_rate_limit_7d: None,
            ip_whitelist: vec![],
            ip_blacklist: vec![],
            user_id,
            user_email: "u@example.com".into(),
            user_role: SystemRole::Member,
            user_status: "active".into(),
            user_concurrency_limit: 5,
            user_rpm_limit: None,
            user_quota_limit_5h: None,
            user_quota_limit_1d: None,
            user_quota_limit_7d: None,
            user_quota_limit_total: None,
            team_id: Some(1),
            team_active: true,
            group_permitted_for_team: true,
            group: GroupSnapshot {
                id: 1,
                name: "g".into(),
                status: "active".into(),
                rate_multiplier: Default::default(),
                peak_rate_enabled: false,
                peak_start: None,
                peak_end: None,
                peak_rate_multiplier: Default::default(),
                rpm_limit: None,
                long_context_pricing_enabled: false,
                model_allowlist: ModelAllowlist::default(),
                codex_models_manifest_config: CodexModelsManifestConfig::default(),
                model_pricing_overrides: serde_json::json!({}),
                allow_image_generation: false,
                image_price_1k: Default::default(),
                image_price_2k: Default::default(),
                image_price_4k: Default::default(),
                allow_alpha_search: false,
                web_search_price_per_call: Default::default(),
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
            },
        })
    }

    #[test]
    fn test_hex_decode_32_valid_invalid_and_utf8_multibyte_f078() {
        let valid_hex = "0123456789abcdefABCDEF01234567890123456789abcdefABCDEF0123456789";
        let decoded = hex_decode_32(valid_hex).unwrap();
        assert_eq!(decoded[0], 0x01);
        assert_eq!(decoded[7], 0xef);
        assert_eq!(decoded[8], 0xab);

        // Wrong lengths
        assert!(hex_decode_32("").is_err());
        assert!(hex_decode_32("0123").is_err());
        assert!(hex_decode_32(&"a".repeat(65)).is_err());

        // Non-hex ASCII of length 64
        assert!(hex_decode_32(&"g".repeat(64)).is_err());

        // F-078 / GW-34 regression: 21 * 3-byte UTF-8 chars + 1 ASCII = exactly 64 bytes, must NOT panic
        let multibyte_64 = format!("{}a", "中".repeat(21));
        assert_eq!(multibyte_64.len(), 64);
        assert!(hex_decode_32(&multibyte_64).is_err());
    }

    #[tokio::test]
    async fn test_gateway_caches_locks_notifiers_eviction_and_invalidation() {
        let caches = GatewayCaches::default();

        // Quota lock reuse & retention pruning (> 8192)
        let active_key = QuotaEntityKey::User(1);
        let held_lock = caches.quota_lock(active_key);
        let same_lock = caches.quota_lock(active_key);
        assert!(Arc::ptr_eq(&held_lock, &same_lock));
        let key_lock = caches.quota_lock(QuotaEntityKey::ApiKey(1));
        assert!(!Arc::ptr_eq(&held_lock, &key_lock));

        for i in 2..=8195 {
            let _ = caches.quota_lock(QuotaEntityKey::User(i));
        }
        // Trigger prune; held_lock (strong_count > 1) must survive while unheld locks are purged
        let _ = caches.quota_lock(QuotaEntityKey::User(99999));
        let still_same = caches.quota_lock(active_key);
        assert!(Arc::ptr_eq(&held_lock, &still_same));
        assert!(caches.quota_locks.len() < 100);

        // Slot notifier notify_one (R2-067) & retention pruning (> 4096)
        caches.notify_slot_released(777_777); // missing notifier is a safe no-op
        let n_active = caches.slot_notifier(10);
        let n1 = n_active.clone();
        let n2 = n_active.clone();
        let woken = Arc::new(AtomicUsize::new(0));
        let w1 = woken.clone();
        let w2 = woken.clone();
        // Register both waiters deterministically before spawning so notify_one cannot race task startup.
        let mut fut1 = Box::pin(n1.notified_owned());
        let mut fut2 = Box::pin(n2.notified_owned());
        assert!(!fut1.as_mut().enable());
        assert!(!fut2.as_mut().enable());
        let t1 = tokio::spawn(async move {
            fut1.await;
            w1.fetch_add(1, Ordering::SeqCst);
        });
        let t2 = tokio::spawn(async move {
            fut2.await;
            w2.fetch_add(1, Ordering::SeqCst);
        });
        caches.notify_slot_released(10);
        for _ in 0..100 {
            if woken.load(Ordering::SeqCst) >= 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        for _ in 0..5 {
            tokio::task::yield_now().await;
        }
        assert_eq!(woken.load(Ordering::SeqCst), 1, "notify_one must wake exactly one waiter");
        caches.notify_slot_released(10);
        let _ = tokio::join!(t1, t2);
        assert_eq!(woken.load(Ordering::SeqCst), 2);

        for aid in 11..=4105 {
            let _ = caches.slot_notifier(aid);
        }
        let _ = caches.slot_notifier(99_999);
        assert!(Arc::ptr_eq(&n_active, &caches.slot_notifier(10)));
        assert!(caches.slot_notifiers.len() < 100);

        // Auth invalidations (single key + invalid hex + all)
        let k_hex = "aa".repeat(32);
        let k_bytes = [0xaa_u8; 32];
        let other_bytes = [0xbb_u8; 32];
        caches.auth_l1.insert(k_bytes, dummy_auth_snapshot(1, 10));
        caches.auth_negative_l1.insert(k_bytes, ());
        caches.auth_l1.insert(other_bytes, dummy_auth_snapshot(2, 20));
        caches.user_status_l1.insert(10, ("active".into(), "member".into(), 1));

        // Invalid hex does nothing
        caches.invalidate_auth_key_hex(&format!("{}a", "中".repeat(21)));
        assert!(caches.auth_l1.get(&k_bytes).is_some());

        caches.invalidate_auth_key_hex(&k_hex);
        assert!(caches.auth_l1.get(&k_bytes).is_none());
        assert!(caches.auth_negative_l1.get(&k_bytes).is_none());
        assert!(caches.auth_l1.get(&other_bytes).is_some());

        caches.invalidate_all_auth();
        assert!(caches.auth_l1.get(&other_bytes).is_none());
        assert!(caches.user_status_l1.get(&10).is_none());
    }

    #[test]
    fn test_invalidation_event_serde_all_variants() {
        let events = vec![
            InvalidationEvent::AuthAll,
            InvalidationEvent::AuthKey {
                key_hash_hex: "11".repeat(32),
            },
            InvalidationEvent::Scheduler,
            InvalidationEvent::Settings,
            InvalidationEvent::ModelsCache,
            InvalidationEvent::EwmaReset { account_id: 42 },
            InvalidationEvent::ProxyEvict { proxy_id: 7 },
            InvalidationEvent::PricingOverrides,
        ];
        for ev in events {
            let json = serde_json::to_string(&ev).unwrap();
            let round: InvalidationEvent = serde_json::from_str(&json).unwrap();
            assert_eq!(serde_json::to_string(&round).unwrap(), json);
        }
        let proxy_json = serde_json::to_string(&InvalidationEvent::ProxyEvict { proxy_id: 7 }).unwrap();
        assert_eq!(proxy_json, r#"{"kind":"proxy_evict","proxy_id":7}"#);
        assert!(matches!(
            serde_json::from_str::<InvalidationEvent>(&proxy_json).unwrap(),
            InvalidationEvent::ProxyEvict { proxy_id: 7 }
        ));
    }

    #[tokio::test]
    async fn test_pubsub_listener_events_self_echo_malformed_and_reconnect_resync() {
        let _guard = global_redis_lock().lock().await;
        let proxy = ControllableRedisProxy::start_from_test_url().await;
        let proxy_redis = Arc::new(RedisPool::connect(&proxy.url).await.unwrap());
        let pub_redis = connect_test_redis().await;
        let caches = Arc::new(GatewayCaches::new());

        let received = Arc::new(Mutex::new(Vec::<String>::new()));
        let reconnects = Arc::new(AtomicUsize::new(0));
        let rec_c = received.clone();
        let reconn_c = reconnects.clone();

        let node_id = format!("node-test-{}", unique_id());
        let handle = spawn_pubsub_listener_with_resync(
            proxy_redis,
            caches.clone(),
            node_id.clone(),
            move |ev| {
                let rec_c = rec_c.clone();
                tokio::spawn(async move {
                    rec_c
                        .lock()
                        .await
                        .push(serde_json::to_string(&ev).unwrap());
                });
            },
            move || {
                reconn_c.fetch_add(1, Ordering::SeqCst);
            },
        );

        // Wait deterministically until listener subscribes to apicloud:invalidate (no blind sleep)
        let mut conn = pub_redis.manager();
        let mut sub_ready = false;
        for _ in 0..100 {
            let res: Vec<redis::Value> = redis::cmd("PUBSUB")
                .arg("NUMSUB")
                .arg(INVALIDATE_CHANNEL)
                .query_async(&mut conn)
                .await
                .unwrap_or_default();
            if let Some(redis::Value::Int(cnt)) = res.get(1)
                && *cnt >= 1
            {
                sub_ready = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(sub_ready, "Pub/Sub listener failed to subscribe in time");

        // 1. Slot released channel (valid + non-numeric account_id)
        let aid = unique_id();
        let notifier = caches.slot_notifier(aid);
        let woken = Arc::new(AtomicUsize::new(0));
        let woken_c = woken.clone();
        let waiter = tokio::spawn(async move {
            notifier.notified().await;
            woken_c.fetch_add(1, Ordering::SeqCst);
        });
        tokio::task::yield_now().await;
        let _: i64 = redis::cmd("PUBLISH")
            .arg("apicloud:slot_released:not_a_number")
            .arg("1")
            .query_async(&mut conn)
            .await
            .unwrap();
        let _: i64 = redis::cmd("PUBLISH")
            .arg(format!("apicloud:slot_released:{aid}"))
            .arg("1")
            .query_async(&mut conn)
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), waiter)
            .await
            .expect("slot notifier woken")
            .unwrap();
        assert_eq!(woken.load(Ordering::SeqCst), 1);

        // 2. Self-echo filtering (origin == node_id must be skipped)
        publish_invalidation_from(&pub_redis, &InvalidationEvent::Scheduler, Some(&node_id))
            .await
            .unwrap();

        // 3. Non-self events: AuthKey, AuthAll, Settings, ModelsCache, EwmaReset, PricingOverrides
        let k_hex = "cc".repeat(32);
        let k_bytes = [0xcc_u8; 32];
        caches.auth_l1.insert(k_bytes, dummy_auth_snapshot(10, 100));
        publish_invalidation_from(
            &pub_redis,
            &InvalidationEvent::AuthKey {
                key_hash_hex: k_hex.clone(),
            },
            Some("other-node"),
        )
        .await
        .unwrap();

        publish_invalidation(&pub_redis, &InvalidationEvent::ModelsCache)
            .await
            .unwrap();
        publish_invalidation(&pub_redis, &InvalidationEvent::EwmaReset { account_id: 99 })
            .await
            .unwrap();
        publish_invalidation(&pub_redis, &InvalidationEvent::ProxyEvict { proxy_id: 17 })
            .await
            .unwrap();
        publish_invalidation(&pub_redis, &InvalidationEvent::PricingOverrides)
            .await
            .unwrap();

        // 4. Malformed payloads: non-JSON, unknown kind JSON, invalid UTF-8 bytes
        let _: i64 = redis::cmd("PUBLISH")
            .arg(INVALIDATE_CHANNEL)
            .arg("not-json-at-all")
            .query_async(&mut conn)
            .await
            .unwrap();
        let _: i64 = redis::cmd("PUBLISH")
            .arg(INVALIDATE_CHANNEL)
            .arg(r#"{"kind":"unknown_kind_xyz"}"#)
            .query_async(&mut conn)
            .await
            .unwrap();
        let _: i64 = redis::cmd("PUBLISH")
            .arg(INVALIDATE_CHANNEL)
            .arg(&b"\xff\xfe\xfd"[..])
            .query_async(&mut conn)
            .await
            .unwrap();

        // 5. AuthAll after malformed payloads confirms listener survived
        caches.user_status_l1.insert(100, ("active".into(), "member".into(), 1));
        publish_invalidation(&pub_redis, &InvalidationEvent::AuthAll)
            .await
            .unwrap();

        // Poll deterministically until AuthAll has been processed
        for _ in 0..100 {
            if received.lock().await.iter().any(|s| s.contains("auth_all")) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(caches.auth_l1.get(&k_bytes).is_none());
        assert!(caches.user_status_l1.get(&100).is_none());

        let evs = received.lock().await.clone();
        assert!(
            !evs.iter().any(|s| s.contains("scheduler")),
            "self-echo Scheduler event should have been filtered: {evs:?}"
        );
        assert!(evs.iter().any(|s| s.contains("models_cache")));
        assert!(evs.iter().any(|s| s.contains("ewma_reset")));
        assert!(evs.iter().any(|s| s.contains("proxy_evict")));
        assert!(evs.iter().any(|s| s.contains("pricing_overrides")));
        assert!(evs.iter().any(|s| s.contains("auth_all")));

        // 6. R2-193: Simulate disconnect -> reconnect resync
        caches
            .user_status_l1
            .insert(200, ("active".into(), "admin".into(), 1));
        proxy.cut_connections();

        // Wait up to 4s for reconnect cycle (1s sleep + connect)
        for _ in 0..40 {
            if reconnects.load(Ordering::SeqCst) >= 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(
            reconnects.load(Ordering::SeqCst) >= 1,
            "on_reconnect must be invoked after Pub/Sub disconnect/reconnect"
        );
        assert!(
            caches.user_status_l1.get(&200).is_none(),
            "caches.invalidate_all_auth must run on reconnect"
        );

        // Verify listener still delivers events after reconnect
        publish_invalidation(&pub_redis, &InvalidationEvent::Settings)
            .await
            .unwrap();
        for _ in 0..20 {
            if received.lock().await.iter().any(|s| s.contains("settings")) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(received.lock().await.iter().any(|s| s.contains("settings")));

        handle.abort();
    }

    #[tokio::test]
    async fn test_publish_invalidation_error_and_pubsub_error_paths() {
        // 1. Publish failure via mock RESP server
        let mock_pub_err = MockRespServer::start(|cmd, _| match cmd {
            "CLIENT" | "SELECT" | "AUTH" => Some(b"+OK\r\n".to_vec()),
            "HELLO" => Some(b"-ERR unknown command\r\n".to_vec()),
            "PUBLISH" => Some(b"-ERR publish_denied\r\n".to_vec()),
            _ => Some(b"+OK\r\n".to_vec()),
        })
        .await;
        let pool = RedisPool::connect(&mock_pub_err.url).await.unwrap();
        let err = publish_invalidation(&pool, &InvalidationEvent::AuthAll)
            .await
            .unwrap_err();
        assert!(matches!(err, AppError::Redis(ref m) if m.contains("Publish invalidation failed")));

        // 2. PSUBSCRIBE error & timeout branches
        let psub_hits = Arc::new(AtomicUsize::new(0));
        let ph = psub_hits.clone();
        let mock_psub_err = MockRespServer::start(move |cmd, _| match cmd {
            "CLIENT" | "SELECT" | "AUTH" => Some(b"+OK\r\n".to_vec()),
            "HELLO" => Some(b"-ERR unknown command\r\n".to_vec()),
            "PSUBSCRIBE" => {
                ph.fetch_add(1, Ordering::SeqCst);
                None // Drop connection -> PSUBSCRIBE returns IO Err
            }
            _ => Some(b"+OK\r\n".to_vec()),
        })
        .await;
        let p1 = Arc::new(RedisPool::connect(&mock_psub_err.url).await.unwrap());
        let h1 = spawn_pubsub_listener_with_timings(
            p1,
            Arc::new(GatewayCaches::new()),
            "n1".into(),
            Box::new(|_| {}),
            Box::new(|| {}),
            Duration::from_millis(200),
            Duration::from_millis(80),
            Duration::from_secs(10),
            Duration::from_millis(80),
            Duration::from_millis(20),
            None,
        );
        for _ in 0..100 {
            if psub_hits.load(Ordering::SeqCst) >= 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(psub_hits.load(Ordering::SeqCst) >= 1);
        h1.abort();

        // PSUBSCRIBE silent hang -> subscribe_timeout branch
        let psub_to_hits = Arc::new(AtomicUsize::new(0));
        let pth = psub_to_hits.clone();
        let mock_psub_to = MockRespServer::start(move |cmd, _| match cmd {
            "CLIENT" | "SELECT" | "AUTH" => Some(b"+OK\r\n".to_vec()),
            "HELLO" => Some(b"-ERR unknown command\r\n".to_vec()),
            "PSUBSCRIBE" => {
                pth.fetch_add(1, Ordering::SeqCst);
                // Keep socket open without replying by sleeping would block; instead drop only after timeout by sending nothing?
                // Returning empty bytes writes 0 bytes and keeps socket alive until next read -> forces timeout!
                Some(Vec::new())
            }
            _ => Some(b"+OK\r\n".to_vec()),
        })
        .await;
        let p1_to = Arc::new(RedisPool::connect(&mock_psub_to.url).await.unwrap());
        let h1_to = spawn_pubsub_listener_with_timings(
            p1_to,
            Arc::new(GatewayCaches::new()),
            "n1-to".into(),
            Box::new(|_| {}),
            Box::new(|| {}),
            Duration::from_millis(200),
            Duration::from_millis(50),
            Duration::from_secs(10),
            Duration::from_millis(50),
            Duration::from_millis(20),
            None,
        );
        for _ in 0..100 {
            if psub_to_hits.load(Ordering::SeqCst) >= 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert!(psub_to_hits.load(Ordering::SeqCst) >= 2, "PSUBSCRIBE timeout must retry");
        h1_to.abort();

        // 3. SUBSCRIBE error & timeout branches after successful PSUBSCRIBE
        let sub_hits = Arc::new(AtomicUsize::new(0));
        let sh = sub_hits.clone();
        let mock_sub_err = MockRespServer::start(move |cmd, _| match cmd {
            "CLIENT" | "SELECT" | "AUTH" => Some(b"+OK\r\n".to_vec()),
            "HELLO" => Some(b"-ERR unknown command\r\n".to_vec()),
            "PSUBSCRIBE" => Some(
                b"*3\r\n$10\r\npsubscribe\r\n$24\r\napicloud:slot_released:*\r\n:1\r\n".to_vec(),
            ),
            "SUBSCRIBE" => {
                let n = sh.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    None // Drop connection -> SUBSCRIBE returns IO Err
                } else {
                    // Second attempt hangs -> exercises SUBSCRIBE timeout branch!
                    Some(Vec::new())
                }
            }
            _ => Some(b"+OK\r\n".to_vec()),
        })
        .await;
        let p2 = Arc::new(RedisPool::connect(&mock_sub_err.url).await.unwrap());
        let h2 = spawn_pubsub_listener_with_timings(
            p2,
            Arc::new(GatewayCaches::new()),
            "n2".into(),
            Box::new(|_| {}),
            Box::new(|| {}),
            Duration::from_millis(200),
            Duration::from_millis(50),
            Duration::from_secs(10),
            Duration::from_millis(50),
            Duration::from_millis(20),
            None,
        );
        for _ in 0..100 {
            if sub_hits.load(Ordering::SeqCst) >= 3 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert!(
            sub_hits.load(Ordering::SeqCst) >= 3,
            "expected >= 3 SUBSCRIBE attempts (IO err + timeout + retry), got {}",
            sub_hits.load(Ordering::SeqCst)
        );
        h2.abort();

        // 4. Active heartbeat PING (R2-192): success -> error -> timeout reconnect cycle!
        let ping_count = Arc::new(AtomicUsize::new(0));
        let pc = ping_count.clone();
        let hb_reconnects = Arc::new(AtomicUsize::new(0));
        let hbr = hb_reconnects.clone();
        let mock_hb = MockRespServer::start(move |cmd, _| match cmd {
            "CLIENT" | "SELECT" | "AUTH" => Some(b"+OK\r\n".to_vec()),
            "HELLO" => Some(b"-ERR unknown command\r\n".to_vec()),
            "PSUBSCRIBE" => Some(
                b"*3\r\n$10\r\npsubscribe\r\n$24\r\napicloud:slot_released:*\r\n:1\r\n".to_vec(),
            ),
            "SUBSCRIBE" => Some(
                b"*3\r\n$9\r\nsubscribe\r\n$19\r\napicloud:invalidate\r\n:2\r\n".to_vec(),
            ),
            "PING" => {
                let n = pc.fetch_add(1, Ordering::SeqCst);
                match n {
                    0 => Some(b"*2\r\n$4\r\npong\r\n$0\r\n\r\n".to_vec()), // real RESP2 subscribed PING reply (BE-01)
                    1 => Some(b"+UNEXPECTED\r\n".to_vec()),                 // unexpected reply -> reconnect
                    2 => Some(b"-ERR ping_broken\r\n".to_vec()),            // heartbeat Err -> reconnect
                    _ => Some(Vec::new()),                                  // heartbeat Timeout -> reconnect
                }
            }
            _ => Some(b"+OK\r\n".to_vec()),
        })
        .await;
        let p_hb = Arc::new(RedisPool::connect(&mock_hb.url).await.unwrap());
        let h_hb = spawn_pubsub_listener_with_timings(
            p_hb,
            Arc::new(GatewayCaches::new()),
            "n-hb".into(),
            Box::new(|_| {}),
            Box::new(move || {
                hbr.fetch_add(1, Ordering::SeqCst);
            }),
            Duration::from_millis(200),
            Duration::from_millis(100),
            Duration::from_millis(30),
            Duration::from_millis(50),
            Duration::from_millis(20),
            None,
        );
        for _ in 0..150 {
            if hb_reconnects.load(Ordering::SeqCst) >= 3 && ping_count.load(Ordering::SeqCst) >= 4
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            ping_count.load(Ordering::SeqCst) >= 4 && hb_reconnects.load(Ordering::SeqCst) >= 3,
            "expected heartbeat ok + unexpected + err + timeout reconnects, got pings={} reconnects={}",
            ping_count.load(Ordering::SeqCst),
            hb_reconnects.load(Ordering::SeqCst)
        );
        h_hb.abort();

        // 5. Connect failure & connect timeout branches in Pub/Sub loop (deterministically counted)
        let conn_drop_phase = Arc::new(AtomicUsize::new(0));
        let conn_drop_hits = Arc::new(AtomicUsize::new(0));
        let cdp = conn_drop_phase.clone();
        let cdh = conn_drop_hits.clone();
        let mock_conn_drop = MockRespServer::start(move |cmd, _| {
            if cdp.load(Ordering::SeqCst) == 0 {
                match cmd {
                    "CLIENT" | "SELECT" | "AUTH" => Some(b"+OK\r\n".to_vec()),
                    "HELLO" => Some(b"-ERR unknown command\r\n".to_vec()),
                    _ => Some(b"+OK\r\n".to_vec()),
                }
            } else {
                cdh.fetch_add(1, Ordering::SeqCst);
                None // Drop TCP immediately -> get_async_pubsub() returns Err
            }
        })
        .await;
        let pool_drop = Arc::new(RedisPool::connect(&mock_conn_drop.url).await.unwrap());
        conn_drop_phase.store(1, Ordering::SeqCst);
        let h_conn_err = spawn_pubsub_listener_with_timings(
            pool_drop,
            Arc::new(GatewayCaches::new()),
            "n-cerr".into(),
            Box::new(|_| {}),
            Box::new(|| {}),
            Duration::from_millis(80),
            Duration::from_millis(80),
            Duration::from_secs(10),
            Duration::from_millis(80),
            Duration::from_millis(20),
            None,
        );
        for _ in 0..100 {
            if conn_drop_hits.load(Ordering::SeqCst) >= 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert!(
            conn_drop_hits.load(Ordering::SeqCst) >= 2,
            "connect Err branch must retry pubsub connection"
        );
        h_conn_err.abort();

        // Build a mock that succeeds initial ConnectionManager connect, then hangs subsequent pubsub connects
        let conn_idx = Arc::new(AtomicUsize::new(0));
        let conn_to_hits = Arc::new(AtomicUsize::new(0));
        let ci = conn_idx.clone();
        let cth = conn_to_hits.clone();
        let mock_to_after_init = MockRespServer::start(move |cmd, _| {
            if ci.load(Ordering::SeqCst) == 0 {
                match cmd {
                    "CLIENT" | "SELECT" | "AUTH" => Some(b"+OK\r\n".to_vec()),
                    "HELLO" => Some(b"-ERR unknown command\r\n".to_vec()),
                    _ => Some(b"+OK\r\n".to_vec()),
                }
            } else {
                cth.fetch_add(1, Ordering::SeqCst);
                Some(Vec::new()) // Hang silently -> triggers connect_timeout
            }
        })
        .await;
        let pool_to = Arc::new(RedisPool::connect(&mock_to_after_init.url).await.unwrap());
        conn_idx.store(1, Ordering::SeqCst);
        let h_cto = spawn_pubsub_listener_with_timings(
            pool_to,
            Arc::new(GatewayCaches::new()),
            "n-cto".into(),
            Box::new(|_| {}),
            Box::new(|| {}),
            Duration::from_millis(50),
            Duration::from_millis(50),
            Duration::from_secs(10),
            Duration::from_millis(50),
            Duration::from_millis(20),
            None,
        );
        for _ in 0..100 {
            if conn_to_hits.load(Ordering::SeqCst) >= 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert!(
            conn_to_hits.load(Ordering::SeqCst) >= 2,
            "connect timeout branch must retry pubsub connection"
        );
        h_cto.abort();

        // 6. Backward-compatible wrapper spawn_pubsub_listener smoke
        let real_pool = Arc::new(connect_test_redis().await);
        spawn_pubsub_listener(real_pool, Arc::new(GatewayCaches::new()), |_| {});
    }

    #[test]
    fn test_is_valid_pubsub_pong_resp2_and_resp3_variants_be01() {
        assert!(is_valid_pubsub_pong(&redis::Value::SimpleString("PONG".into())));
        assert!(is_valid_pubsub_pong(&redis::Value::SimpleString("pong".into())));
        assert!(is_valid_pubsub_pong(&redis::Value::BulkString(b"PONG".to_vec())));
        assert!(is_valid_pubsub_pong(&redis::Value::BulkString(b"pong".to_vec())));
        assert!(is_valid_pubsub_pong(&redis::Value::Array(vec![
            redis::Value::BulkString(b"pong".to_vec()),
            redis::Value::BulkString(Vec::new()),
        ])));
        assert!(is_valid_pubsub_pong(&redis::Value::Array(vec![
            redis::Value::SimpleString("PONG".into()),
            redis::Value::SimpleString(String::new()),
        ])));

        assert!(!is_valid_pubsub_pong(&redis::Value::SimpleString("OK".into())));
        assert!(!is_valid_pubsub_pong(&redis::Value::BulkString(b"PING".to_vec())));
        assert!(!is_valid_pubsub_pong(&redis::Value::Array(vec![])));
        assert!(!is_valid_pubsub_pong(&redis::Value::Array(vec![
            redis::Value::BulkString(b"message".to_vec()),
        ])));
        assert!(!is_valid_pubsub_pong(&redis::Value::Int(1)));
        assert!(!is_valid_pubsub_pong(&redis::Value::Nil));
    }

    #[tokio::test]
    async fn test_pubsub_real_redis_heartbeat_survives_multiple_cycles_zero_reconnects_be01() {
        let _guard = global_redis_lock().lock().await;
        let sub_redis = Arc::new(connect_test_redis().await);
        let pub_redis = connect_test_redis().await;
        let caches = Arc::new(GatewayCaches::new());

        let received = Arc::new(Mutex::new(Vec::<String>::new()));
        let reconnects = Arc::new(AtomicUsize::new(0));
        let hb_ok = Arc::new(AtomicUsize::new(0));
        let rec_c = received.clone();
        let reconn_c = reconnects.clone();

        let node_id = format!("node-hb-real-{}", unique_id());
        let handle = spawn_pubsub_listener_with_timings(
            sub_redis,
            caches,
            node_id,
            Box::new(move |ev| {
                let rec_c = rec_c.clone();
                tokio::spawn(async move {
                    rec_c
                        .lock()
                        .await
                        .push(serde_json::to_string(&ev).unwrap());
                });
            }),
            Box::new(move || {
                reconn_c.fetch_add(1, Ordering::SeqCst);
            }),
            Duration::from_secs(5),
            Duration::from_secs(5),
            Duration::from_millis(50),
            Duration::from_secs(2),
            Duration::from_millis(20),
            Some(hb_ok.clone()),
        );

        // Wait deterministically for subscription readiness
        let mut conn = pub_redis.manager();
        let mut sub_ready = false;
        for _ in 0..100 {
            let res: Vec<redis::Value> = redis::cmd("PUBSUB")
                .arg("NUMSUB")
                .arg(INVALIDATE_CHANNEL)
                .query_async(&mut conn)
                .await
                .unwrap_or_default();
            if let Some(redis::Value::Int(cnt)) = res.get(1)
                && *cnt >= 1
            {
                sub_ready = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(sub_ready, "Pub/Sub listener failed to subscribe in time");

        // Wait deterministically for at least 3 real RESP2 heartbeat PING/PONG cycles
        let mut cycles_done = false;
        for _ in 0..200 {
            if hb_ok.load(Ordering::SeqCst) >= 3 {
                cycles_done = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            cycles_done,
            "expected >= 3 successful real Redis heartbeat cycles, got {}",
            hb_ok.load(Ordering::SeqCst)
        );
        assert_eq!(
            reconnects.load(Ordering::SeqCst),
            0,
            "real Redis RESP2 Pub/Sub heartbeat must not trigger reconnects"
        );

        // Verify Pub/Sub event delivery still works cleanly after >= 3 heartbeats
        publish_invalidation(&pub_redis, &InvalidationEvent::PricingOverrides)
            .await
            .unwrap();
        let mut delivered = false;
        for _ in 0..100 {
            if received
                .lock()
                .await
                .iter()
                .any(|s| s.contains("pricing_overrides"))
            {
                delivered = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(delivered, "Pub/Sub message must be delivered after heartbeat cycles");
        assert_eq!(reconnects.load(Ordering::SeqCst), 0);

        handle.abort();
    }
}
