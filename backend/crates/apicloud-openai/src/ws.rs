use apicloud_core::domain::ProxySnapshot;
use apicloud_core::error::{AppError, AppResult, ErrorPhase};
use dashmap::DashMap;
use futures_util::StreamExt;
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, oneshot};
use tracing::debug;
use wreq::ws::{
    WebSocket as WreqWebSocket,
    message::{CloseCode, Message as WreqWsMsg},
};

use crate::pool::UpstreamClientPool;

const MAX_WS_CONN_AGE: Duration = Duration::from_secs(60 * 60); // 60m max_age retirement
const WS_IDLE_PING_INTERVAL: Duration = Duration::from_secs(30);

/// Handshake compatibility key preventing cross-user context bleeding on pooled upstream WS connections.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct WsPoolKey {
    pub account_id: i64,
    pub proxy_id: Option<i64>,
    pub handshake_compat_key: String,
}

pub fn compute_handshake_compat_key(api_key_id: i64, headers: &http::HeaderMap) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"api_key_id=");
    hasher.update(api_key_id.to_string().as_bytes());
    hasher.update(b"\n");
    for name in [
        "session-id",
        "session_id",
        "x-codex-installation-id",
        "x-codex-beta-features",
        "openai-beta",
        "originator",
        "user-agent",
    ] {
        hasher.update(name.as_bytes());
        hasher.update(b"=");
        if let Some(v) = headers.get(name).and_then(|h| h.to_str().ok()) {
            hasher.update(v.trim().as_bytes());
        }
        hasher.update(b"\n");
    }
    let d = hasher.finalize();
    let mut s = String::with_capacity(32);
    for &b in &d[..16] {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

/// An idle upstream WS connection supervised by a background Tokio reader task that
/// answers upstream `Ping -> Pong`, sends 30s keepalive pings, and immediately evicts
/// the connection on unexpected business frames or 60m max_age.
struct IdleWsEntry {
    created_at: Instant,
    checkout_tx: oneshot::Sender<oneshot::Sender<Option<WreqWebSocket>>>,
}

pub struct CheckedOutWs {
    pub ws: WreqWebSocket,
    pub created_at: Instant,
    pub key: WsPoolKey,
}

impl CheckedOutWs {
    pub fn is_expired(&self) -> bool {
        self.created_at.elapsed() >= MAX_WS_CONN_AGE
    }
}

/// Upstream `ctx_pool` WebSocket manager sharing the EXACT SAME `wreq` BoringSSL Firefox client pool
/// for `wss://chatgpt.com/backend-api/codex/responses` (single-turn exclusive checkout + idle reader loop).
pub struct UpstreamWsPool {
    idle: DashMap<WsPoolKey, Arc<Mutex<VecDeque<IdleWsEntry>>>>,
}

impl Default for UpstreamWsPool {
    fn default() -> Self {
        Self::new()
    }
}

impl UpstreamWsPool {
    pub fn new() -> Self {
        Self {
            idle: DashMap::new(),
        }
    }

    /// Checkout an exclusively-owned upstream WS connection (or dial a fresh one via `wreq`).
    #[allow(clippy::too_many_arguments)]
    pub async fn checkout_or_dial(
        &self,
        http_pool: &UpstreamClientPool,
        key: WsPoolKey,
        is_oauth: bool,
        proxy: Option<&ProxySnapshot>,
        ws_url: &str,
        bearer_token: &str,
        extra_headers: &[(String, String)],
    ) -> AppResult<CheckedOutWs> {
        // Try reusing a healthy idle connection first
        if let Some(bucket) = self.idle.get(&key).map(|r| r.clone()) {
            let mut guard = bucket.lock().await;
            while let Some(entry) = guard.pop_front() {
                if entry.created_at.elapsed() >= MAX_WS_CONN_AGE {
                    continue;
                }
                let (ret_tx, ret_rx) = oneshot::channel();
                if entry.checkout_tx.send(ret_tx).is_ok()
                    && let Ok(Some(ws)) = ret_rx.await
                {
                    let now_empty = guard.is_empty();
                    drop(guard);
                    if now_empty {
                        self.idle.remove_if(&key, |_, v| Arc::ptr_eq(v, &bucket));
                    }
                    debug!(?key, "Reused pooled upstream WS connection");
                    return Ok(CheckedOutWs {
                        ws,
                        created_at: entry.created_at,
                        key,
                    });
                }
            }
            let now_empty = guard.is_empty();
            drop(guard);
            if now_empty {
                self.idle.remove_if(&key, |_, v| Arc::ptr_eq(v, &bucket));
            }
        }

        // Dial fresh upstream WS using unified wreq client (BoringSSL Firefox for OAuth!)
        let client_guard = if is_oauth {
            http_pool.acquire_oauth_client(key.account_id, proxy)?
        } else {
            http_pool.acquire_apikey_client(key.account_id, proxy)?
        };

        let mut req = client_guard
            .client()
            .websocket(ws_url)
            .header("Authorization", format!("Bearer {bearer_token}"));
        for (k, v) in extra_headers {
            req = req.header(k.as_str(), v.as_str());
        }

        let resp = req.send().await.map_err(|e| {
            let status_hint = e
                .status()
                .map(|s| format!(" (HTTP {})", s.as_u16()))
                .unwrap_or_default();
            AppError::service_unavailable(
                ErrorPhase::Upstream,
                "UPSTREAM_WS_DIAL_FAILED",
                format!("Upstream WebSocket dial failed{status_hint}: {e}"),
                Some(10),
            )
        })?;

        let up_status = resp.status();
        let ws = resp.into_websocket().await.map_err(|e| {
            AppError::service_unavailable(
                ErrorPhase::Upstream,
                "UPSTREAM_WS_UPGRADE_FAILED",
                format!("Upstream WebSocket upgrade failed (HTTP {}): {e}", up_status.as_u16()),
                Some(10),
            )
        })?;

        Ok(CheckedOutWs {
            ws,
            created_at: Instant::now(),
            key,
        })
    }

    /// Return a healthy connection to `ctx_pool` after a turn finishes, spawning its
    /// background reader loop (answers Ping -> Pong, evicts on dirty frames or 60m max_age).
    pub async fn checkin(&self, conn: CheckedOutWs) {
        if conn.is_expired() {
            let ws = conn.ws;
            let _ = ws.close(CloseCode::NORMAL, "").await;
            return;
        }
        let created_at = conn.created_at;
        let key = conn.key;
        let mut ws = conn.ws;

        let (checkout_tx, mut checkout_rx) = oneshot::channel::<oneshot::Sender<Option<WreqWebSocket>>>();

        tokio::spawn(async move {
            let mut ping_interval = tokio::time::interval(WS_IDLE_PING_INTERVAL);
            ping_interval.tick().await;
            loop {
                if created_at.elapsed() >= MAX_WS_CONN_AGE {
                    let _ = ws.close(CloseCode::NORMAL, "").await;
                    return;
                }
                tokio::select! {
                    req = &mut checkout_rx => {
                        if let Ok(reply) = req {
                            let _ = reply.send(Some(ws));
                        } else {
                            let _ = ws.close(CloseCode::NORMAL, "").await;
                        }
                        return;
                    }
                    _ = ping_interval.tick() => {
                        if ws.send(WreqWsMsg::Ping(bytes::Bytes::new())).await.is_err() {
                            return;
                        }
                    }
                    frame = ws.next() => {
                        match frame {
                            Some(Ok(WreqWsMsg::Ping(payload))) => {
                                if ws.send(WreqWsMsg::Pong(payload)).await.is_err() {
                                    return;
                                }
                            }
                            Some(Ok(WreqWsMsg::Pong(_))) => {}
                            // Any unexpected business frame, close, or error during idle -> evict immediately!
                            _ => {
                                let _ = ws.close(CloseCode::NORMAL, "").await;
                                return;
                            }
                        }
                    }
                }
            }
        });

        // Periodically prune expired/empty idle buckets to prevent unbounded DashMap growth (GW-06)
        if self.idle.len() > 1024 {
            self.idle.retain(|_, v| {
                v.try_lock()
                    .map(|mut g| {
                        g.retain(|e| e.created_at.elapsed() < MAX_WS_CONN_AGE);
                        !g.is_empty()
                    })
                    .unwrap_or(true)
            });
        }
        let bucket = self
            .idle
            .entry(key)
            .or_insert_with(|| Arc::new(Mutex::new(VecDeque::with_capacity(4))))
            .clone();
        let mut guard = bucket.lock().await;
        if guard.len() >= 4 {
            guard.pop_front();
        }
        guard.push_back(IdleWsEntry {
            created_at,
            checkout_tx,
        });
    }

    pub fn evict_account(&self, account_id: i64) {
        self.idle.retain(|k, _| k.account_id != account_id);
    }

    pub fn evict_proxy(&self, proxy_id: i64) {
        self.idle.retain(|k, _| k.proxy_id != Some(proxy_id));
    }
}
