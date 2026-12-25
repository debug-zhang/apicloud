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
    tokio::spawn(async move {
        let mut ever_connected = false;
        loop {
            let connect_res =
                tokio::time::timeout(Duration::from_secs(10), redis.client().get_async_pubsub())
                    .await;
            match connect_res {
                Ok(Ok(mut pubsub)) => {
                    if let Err(e) = tokio::time::timeout(
                        Duration::from_secs(5),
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
                        tokio::time::sleep(Duration::from_secs(1)).await;
                        continue;
                    }
                    if let Err(e) = tokio::time::timeout(
                        Duration::from_secs(5),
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
                        tokio::time::sleep(Duration::from_secs(1)).await;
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
                    let mut hb = tokio::time::interval(Duration::from_secs(30));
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
                                // Active heartbeat PING to detect half-open TCP connections (R2-192)
                                match tokio::time::timeout(Duration::from_secs(5), sink.ping::<String>()).await {
                                    Ok(Ok(_)) => {}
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
            tokio::time::sleep(Duration::from_secs(1)).await;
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
