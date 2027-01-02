use apicloud_core::config::TransportCooldownSettings;
use apicloud_core::domain::ProxySnapshot;
use apicloud_core::error::{AppError, ErrorPhase};
use dashmap::{DashMap, DashSet};
use futures_util::StreamExt;
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, oneshot};
use tracing::debug;
use wreq::ws::{
    WebSocket as WreqWebSocket,
    message::{CloseCode, Message as WreqWsMsg},
};

use crate::pool::{UpstreamClientPool, proxy_config_fingerprint};

pub const MAX_WS_CONN_REUSE_AGE: Duration = Duration::from_secs(45 * 60); // 45m safe reuse retirement (15m margin before upstream 60m cap)
const WS_IDLE_PING_INTERVAL: Duration = Duration::from_secs(30);
const WS_IDLE_PONG_TIMEOUT: Duration = Duration::from_secs(15);
const WS_CONTROL_SEND_TIMEOUT: Duration = Duration::from_secs(5);
const WS_CLOSE_TIMEOUT: Duration = Duration::from_secs(2);
const WS_CHECKOUT_HANDOFF_TIMEOUT: Duration = Duration::from_millis(500);
const WS_DIAL_TIMEOUT: Duration = Duration::from_secs(15);
const WS_UPGRADE_TIMEOUT: Duration = Duration::from_secs(10);
const WS_REJECTION_BODY_MAX_BYTES: usize = 256 * 1024;
const WS_REJECTION_BODY_TIMEOUT: Duration = Duration::from_secs(5);
pub const UPSTREAM_WS_MAX_FRAME_SIZE: usize = 16 * 1024 * 1024; // 16 MiB
pub const UPSTREAM_WS_MAX_MESSAGE_SIZE: usize = 32 * 1024 * 1024; // 32 MiB
pub const UPSTREAM_WS_MAX_WRITE_BUFFER_SIZE: usize = 16 * 1024 * 1024; // 16 MiB
const WS_PREDIAL_MAX_INFLIGHT: usize = 64;
const MAX_IDLE_WS_PER_BUCKET: usize = 8;
const MIN_WS_MAX_MESSAGE_BYTES: usize = 4096;

/// Parse `x-codex-websocket-max-message-bytes` response header into a validated message-size cap.
/// Values below `MIN_WS_MAX_MESSAGE_BYTES` or malformed values return `None`; values above
/// `UPSTREAM_WS_MAX_MESSAGE_SIZE` are clamped down to `UPSTREAM_WS_MAX_MESSAGE_SIZE`.
pub fn parse_ws_max_message_bytes(headers: &http::HeaderMap) -> Option<usize> {
    let raw = headers
        .get("x-codex-websocket-max-message-bytes")?
        .to_str()
        .ok()?
        .trim();
    let parsed = raw.parse::<usize>().ok()?;
    if parsed < MIN_WS_MAX_MESSAGE_BYTES {
        return None;
    }
    Some(parsed.min(UPSTREAM_WS_MAX_MESSAGE_SIZE))
}

/// Structured upstream WS handshake failure preserving HTTP status, headers, and body
/// so gateway callers can run `classify_upstream_error` accurately (R2-061).
#[derive(Debug)]
pub struct WsDialFailure {
    pub status: Option<u16>,
    pub headers: http::HeaderMap,
    pub body: String,
    pub error: AppError,
}

/// Handshake compatibility key preventing cross-user / cross-credential / cross-fingerprint bleeding.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct WsPoolKey {
    pub account_id: i64,
    pub proxy_id: Option<i64>,
    pub proxy_fingerprint: u64,
    pub handshake_compat_key: String,
}

const COMPAT_KEY_HEADERS: &[&str] = &[
    "session-id",
    "session_id",
    "conversation_id",
    "x-codex-installation-id",
    "x-codex-beta-features",
    "x-codex-exclude",
    "x-codex-exclude-stream-fields",
    "x-openai-internal-codex-responses-lite",
    "openai-beta",
    "originator",
    "user-agent",
];

fn compute_compat_key_with_lookup<'a>(
    api_key_id: i64,
    ws_url: &str,
    fingerprint_mode: &str,
    bearer_token: &str,
    mut lookup: impl FnMut(&str) -> Option<&'a str>,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"api_key_id=");
    hasher.update(api_key_id.to_string().as_bytes());
    hasher.update(b"\nws_url=");
    hasher.update(ws_url.as_bytes());
    hasher.update(b"\nfp_mode=");
    hasher.update(fingerprint_mode.as_bytes());
    hasher.update(b"\ntoken_hash=");
    let tok_digest = Sha256::digest(bearer_token.as_bytes());
    hasher.update(&tok_digest[..8]);
    hasher.update(b"\n");
    for &name in COMPAT_KEY_HEADERS {
        hasher.update(name.as_bytes());
        hasher.update(b"=");
        if let Some(v) = lookup(name) {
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

/// Compute handshake compatibility key including `ws_url`, `fingerprint_mode`, and token digest (R2-060).
pub fn compute_handshake_compat_key(
    api_key_id: i64,
    headers: &http::HeaderMap,
    ws_url: &str,
    fingerprint_mode: &str,
    bearer_token: &str,
) -> String {
    compute_compat_key_with_lookup(api_key_id, ws_url, fingerprint_mode, bearer_token, |name| {
        headers.get(name).and_then(|h| h.to_str().ok())
    })
}

/// Compute handshake compatibility key from the converged/sanitized outbound header list.
/// Matches headers ASCII case-insensitively and uses the last value on duplicate header names
/// to mirror HTTP override semantics.
pub fn compute_outbound_handshake_compat_key(
    api_key_id: i64,
    outbound_headers: &[(String, String)],
    ws_url: &str,
    fingerprint_mode: &str,
    bearer_token: &str,
) -> String {
    compute_compat_key_with_lookup(api_key_id, ws_url, fingerprint_mode, bearer_token, |name| {
        outbound_headers
            .iter()
            .rev()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    })
}

/// Optional session/response affinity hints for `UpstreamWsPool::checkout_or_dial_with_affinity`.
#[derive(Debug, Clone, Copy, Default)]
pub struct WsCheckoutAffinity<'a> {
    pub expected_prev_resp_id: Option<&'a str>,
    pub downstream_conn_id: Option<&'a str>,
}

struct IdleWsEntry {
    created_at: Instant,
    checkout_tx: oneshot::Sender<oneshot::Sender<Option<WreqWebSocket>>>,
    pub max_message_bytes: Option<usize>,
    last_response_id: Option<String>,
    owner_conn_id: Option<String>,
}

pub struct CheckedOutWs {
    pub ws: WreqWebSocket,
    pub created_at: Instant,
    pub key: WsPoolKey,
    pub reused: bool,
    pub response_headers: http::HeaderMap,
    pub max_message_bytes: Option<usize>,
    pub last_response_id: Option<String>,
    pub owner_conn_id: Option<String>,
}

impl CheckedOutWs {
    pub fn is_expired(&self) -> bool {
        self.created_at.elapsed() >= MAX_WS_CONN_REUSE_AGE
    }

    pub fn set_affinity(
        &mut self,
        last_response_id: Option<String>,
        owner_conn_id: Option<String>,
    ) {
        self.last_response_id = last_response_id;
        self.owner_conn_id = owner_conn_id;
    }

    pub fn clear_last_response_id(&mut self) {
        self.last_response_id = None;
    }
}

/// Upstream `ctx_pool` WebSocket manager sharing the EXACT SAME `wreq` BoringSSL Firefox client pool.
pub struct UpstreamWsPool {
    idle: DashMap<WsPoolKey, Arc<Mutex<VecDeque<IdleWsEntry>>>>,
    pre_dial_inflight: Arc<DashSet<WsPoolKey>>,
    eviction_epoch: AtomicU64,
}

/// RAII permit holding a per-key speculative pre-dial slot in `UpstreamWsPool`.
/// Automatically releases the key on drop (normal completion, error, cancellation, or panic).
pub struct WsPredialSlotGuard {
    set: Arc<DashSet<WsPoolKey>>,
    key: WsPoolKey,
}

impl Drop for WsPredialSlotGuard {
    fn drop(&mut self) {
        self.set.remove(&self.key);
    }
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
            pre_dial_inflight: Arc::new(DashSet::new()),
            eviction_epoch: AtomicU64::new(0),
        }
    }

    /// Monotonic counter bumped on every `evict_account` / `evict_proxy` / `evict_all` call
    /// so in-flight speculative pre-dials can detect concurrent pool invalidations and discard
    /// stale connections instead of handing them out or checking them back in.
    pub fn eviction_epoch(&self) -> u64 {
        self.eviction_epoch.load(Ordering::Acquire)
    }

    /// Return true if at least one live, non-expired idle upstream WS connection exists for `key`.
    pub async fn has_idle(&self, key: &WsPoolKey) -> bool {
        let Some(bucket) = self.idle.get(key).map(|r| r.clone()) else {
            return false;
        };
        let guard = bucket.lock().await;
        guard
            .iter()
            .any(|e| e.created_at.elapsed() < MAX_WS_CONN_REUSE_AGE && !e.checkout_tx.is_closed())
    }

    /// Try to acquire a bounded, per-key deduplicated speculative pre-dial permit.
    /// Returns `None` if an idle socket already exists, another pre-dial for `key` is already
    /// in flight, or the global `WS_PREDIAL_MAX_INFLIGHT` cap is reached.
    pub async fn try_acquire_predial_slot(&self, key: WsPoolKey) -> Option<WsPredialSlotGuard> {
        if self.has_idle(&key).await {
            return None;
        }
        if self.pre_dial_inflight.len() >= WS_PREDIAL_MAX_INFLIGHT
            || !self.pre_dial_inflight.insert(key.clone())
        {
            return None;
        }
        let guard = WsPredialSlotGuard {
            set: self.pre_dial_inflight.clone(),
            key: key.clone(),
        };
        if self.has_idle(&key).await {
            return None;
        }
        Some(guard)
    }

    /// Checkout an exclusively-owned upstream WS connection (or dial a fresh one via `wreq`).
    /// Never holds `bucket.lock()` across `ret_rx.await` (R2-221) and preserves HTTP handshake errors (R2-061).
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
        force_fresh: bool,
    ) -> Result<CheckedOutWs, Box<WsDialFailure>> {
        self.checkout_or_dial_with_cooldowns(
            http_pool,
            key,
            is_oauth,
            proxy,
            ws_url,
            bearer_token,
            extra_headers,
            force_fresh,
            None,
        )
        .await
    }

    /// Checkout or dial an upstream WS connection using runtime `TransportCooldownSettings`
    /// for H2 protocol fallback detection on dial/upgrade errors.
    #[allow(clippy::too_many_arguments)]
    pub async fn checkout_or_dial_with_cooldowns(
        &self,
        http_pool: &UpstreamClientPool,
        key: WsPoolKey,
        is_oauth: bool,
        proxy: Option<&ProxySnapshot>,
        ws_url: &str,
        bearer_token: &str,
        extra_headers: &[(String, String)],
        force_fresh: bool,
        cooldowns: Option<&TransportCooldownSettings>,
    ) -> Result<CheckedOutWs, Box<WsDialFailure>> {
        self.checkout_or_dial_with_options(
            http_pool,
            key,
            is_oauth,
            proxy,
            ws_url,
            bearer_token,
            extra_headers,
            force_fresh,
            cooldowns,
            true,
        )
        .await
    }

    /// Try to check out an idle upstream WS connection that specifically owns `expected_resp_id`
    /// without dialing a new connection or disturbing unrelated stateful idle connections.
    pub async fn checkout_idle_exact_response_id(
        &self,
        key: &WsPoolKey,
        expected_resp_id: &str,
    ) -> Option<CheckedOutWs> {
        let trimmed = expected_resp_id.trim();
        if trimmed.is_empty() {
            return None;
        }
        let bucket = self.idle.get(key).map(|r| r.clone())?;
        loop {
            let maybe_entry = {
                let mut guard = bucket.lock().await;
                guard.retain(|e| {
                    e.created_at.elapsed() < MAX_WS_CONN_REUSE_AGE && !e.checkout_tx.is_closed()
                });
                let idx = guard
                    .iter()
                    .rposition(|e| e.last_response_id.as_deref() == Some(trimmed));
                idx.and_then(|i| guard.remove(i))
            };
            let Some(entry) = maybe_entry else {
                self.idle.remove_if(key, |_, v| {
                    Arc::ptr_eq(v, &bucket)
                        && v.try_lock().map(|g| g.is_empty()).unwrap_or(false)
                });
                return None;
            };
            let (ret_tx, ret_rx) = oneshot::channel();
            if entry.checkout_tx.send(ret_tx).is_ok()
                && let Ok(Ok(Some(ws))) =
                    tokio::time::timeout(WS_CHECKOUT_HANDOFF_TIMEOUT, ret_rx).await
            {
                debug!(?key, expected_resp_id = %trimmed, "Reused exact-affinity upstream WS connection");
                return Some(CheckedOutWs {
                    ws,
                    created_at: entry.created_at,
                    key: key.clone(),
                    reused: true,
                    response_headers: http::HeaderMap::new(),
                    max_message_bytes: entry.max_message_bytes,
                    last_response_id: entry.last_response_id,
                    owner_conn_id: entry.owner_conn_id,
                });
            }
        }
    }

    /// Checkout or dial an upstream WS connection with explicit control over whether transport
    /// dial/upgrade failures record proxy H2 downgrade cooldowns (`record_h2_cooldowns = false`
    /// for speculative pre-dials before a real turn is submitted).
    #[allow(clippy::too_many_arguments)]
    pub async fn checkout_or_dial_with_options(
        &self,
        http_pool: &UpstreamClientPool,
        key: WsPoolKey,
        is_oauth: bool,
        proxy: Option<&ProxySnapshot>,
        ws_url: &str,
        bearer_token: &str,
        extra_headers: &[(String, String)],
        force_fresh: bool,
        cooldowns: Option<&TransportCooldownSettings>,
        record_h2_cooldowns: bool,
    ) -> Result<CheckedOutWs, Box<WsDialFailure>> {
        self.checkout_or_dial_with_affinity(
            http_pool,
            key,
            is_oauth,
            proxy,
            ws_url,
            bearer_token,
            extra_headers,
            force_fresh,
            cooldowns,
            record_h2_cooldowns,
            WsCheckoutAffinity::default(),
        )
        .await
    }

    /// Checkout or dial an upstream WS connection with response/session affinity matching so
    /// concurrent sessions sharing an account never steal each other's `previous_response_id` state.
    #[allow(clippy::too_many_arguments)]
    pub async fn checkout_or_dial_with_affinity(
        &self,
        http_pool: &UpstreamClientPool,
        key: WsPoolKey,
        is_oauth: bool,
        proxy: Option<&ProxySnapshot>,
        ws_url: &str,
        bearer_token: &str,
        extra_headers: &[(String, String)],
        force_fresh: bool,
        cooldowns: Option<&TransportCooldownSettings>,
        record_h2_cooldowns: bool,
        affinity: WsCheckoutAffinity<'_>,
    ) -> Result<CheckedOutWs, Box<WsDialFailure>> {
        self.checkout_or_dial_with_timeouts(
            http_pool,
            key,
            is_oauth,
            proxy,
            ws_url,
            bearer_token,
            extra_headers,
            force_fresh,
            cooldowns,
            record_h2_cooldowns,
            affinity,
            WS_CHECKOUT_HANDOFF_TIMEOUT,
            WS_DIAL_TIMEOUT,
            WS_UPGRADE_TIMEOUT,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn checkout_or_dial_with_timeouts(
        &self,
        http_pool: &UpstreamClientPool,
        key: WsPoolKey,
        is_oauth: bool,
        proxy: Option<&ProxySnapshot>,
        ws_url: &str,
        bearer_token: &str,
        extra_headers: &[(String, String)],
        force_fresh: bool,
        cooldowns: Option<&TransportCooldownSettings>,
        record_h2_cooldowns: bool,
        affinity: WsCheckoutAffinity<'_>,
        handoff_timeout: Duration,
        dial_timeout: Duration,
        upgrade_timeout: Duration,
    ) -> Result<CheckedOutWs, Box<WsDialFailure>> {
        // 1. Try reusing a healthy idle connection (unless caller requested a fresh dial after stale write)
        if !force_fresh && let Some(bucket) = self.idle.get(&key).map(|r| r.clone()) {
            let expected_rid = affinity
                .expected_prev_resp_id
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let owner_cid = affinity
                .downstream_conn_id
                .map(str::trim)
                .filter(|s| !s.is_empty());
            loop {
                let maybe_entry = {
                    let mut guard = bucket.lock().await;
                    guard.retain(|e| {
                        e.created_at.elapsed() < MAX_WS_CONN_REUSE_AGE && !e.checkout_tx.is_closed()
                    });
                    let chosen_idx = if let Some(rid) = expected_rid {
                        // Prefer exact `last_response_id == rid`; otherwise only take a stateless
                        // connection (`last_response_id.is_none()`, LIFO) and never steal another
                        // session's stateful connection.
                        guard
                            .iter()
                            .rposition(|e| e.last_response_id.as_deref() == Some(rid))
                            .or_else(|| guard.iter().rposition(|e| e.last_response_id.is_none()))
                    } else if let Some(cid) = owner_cid {
                        // New turn without `previous_response_id`: prefer LIFO same downstream owner
                        // or stateless connection; avoid stealing another owner's stateful connection.
                        guard
                            .iter()
                            .rposition(|e| e.owner_conn_id.as_deref() == Some(cid))
                            .or_else(|| guard.iter().rposition(|e| e.last_response_id.is_none()))
                    } else {
                        // Legacy/unscoped caller: prefer LIFO stateless, else LIFO any live connection.
                        guard
                            .iter()
                            .rposition(|e| e.last_response_id.is_none())
                            .or_else(|| guard.len().checked_sub(1))
                    };
                    chosen_idx.and_then(|idx| guard.remove(idx))
                };
                // Bucket lock is released BEFORE awaiting handoff (R2-221).
                let Some(entry) = maybe_entry else {
                    // Clean up empty bucket safely without TOCTOU (R2-060).
                    self.idle.remove_if(&key, |_, v| {
                        Arc::ptr_eq(v, &bucket)
                            && v.try_lock().map(|g| g.is_empty()).unwrap_or(false)
                    });
                    break;
                };
                let (ret_tx, ret_rx) = oneshot::channel();
                if entry.checkout_tx.send(ret_tx).is_ok()
                    && let Ok(Ok(Some(ws))) =
                        tokio::time::timeout(handoff_timeout, ret_rx).await
                {
                    debug!(?key, "Reused pooled upstream WS connection");
                    return Ok(CheckedOutWs {
                        ws,
                        created_at: entry.created_at,
                        key,
                        reused: true,
                        response_headers: http::HeaderMap::new(),
                        max_message_bytes: entry.max_message_bytes,
                        last_response_id: entry.last_response_id,
                        owner_conn_id: entry.owner_conn_id,
                    });
                }
            }
        }

        // 2. Dial fresh upstream WS using unified wreq client
        let client_guard = (if is_oauth {
            http_pool.acquire_oauth_client(key.account_id, proxy)
        } else {
            http_pool.acquire_apikey_client(key.account_id, proxy)
        })
        .map_err(|error| {
            Box::new(WsDialFailure {
                status: None,
                headers: http::HeaderMap::new(),
                body: String::new(),
                error,
            })
        })?;

        let mut req = client_guard
            .client()
            .websocket(ws_url)
            .max_frame_size(UPSTREAM_WS_MAX_FRAME_SIZE)
            .max_message_size(UPSTREAM_WS_MAX_MESSAGE_SIZE)
            .max_write_buffer_size(UPSTREAM_WS_MAX_WRITE_BUFFER_SIZE)
            .header("Authorization", format!("Bearer {bearer_token}"));
        for (k, v) in extra_headers {
            req = req.header(k.as_str(), v.as_str());
        }

        let mut resp = tokio::time::timeout(dial_timeout, req.send())
            .await
            .map_err(|_| {
                Box::new(WsDialFailure {
                    status: None,
                    headers: http::HeaderMap::new(),
                    body: String::new(),
                    error: AppError::gateway_timeout(
                        "UPSTREAM_WS_DIAL_TIMEOUT",
                        "Upstream WebSocket handshake timed out",
                    ),
                })
            })?
            .map_err(|e| {
                let st = e.status().map(|s| s.as_u16());
                let status_hint = st.map(|c| format!(" (HTTP {c})")).unwrap_or_default();
                let proxy_id = proxy.map(|p| p.id);
                let (h2_recorded, safe_err) = if record_h2_cooldowns {
                    http_pool.handle_transport_error(key.account_id, proxy_id, &e, cooldowns)
                } else {
                    http_pool.handle_transport_error_with_options(
                        key.account_id,
                        proxy_id,
                        &e,
                        None,
                        false,
                    )
                };
                tracing::warn!(
                    account_id = key.account_id,
                    proxy_id = ?proxy_id,
                    status = ?st,
                    h2_recorded,
                    error = %safe_err,
                    "Upstream WebSocket dial failed"
                );
                Box::new(WsDialFailure {
                    status: st,
                    headers: http::HeaderMap::new(),
                    body: String::new(),
                    error: AppError::service_unavailable(
                        ErrorPhase::Upstream,
                        "UPSTREAM_WS_DIAL_FAILED",
                        format!("Upstream WebSocket dial failed{status_hint}"),
                        Some(10),
                    ),
                })
            })?;

        let up_status = resp.status();
        let up_headers = resp.headers().clone();
        let is_expected_upgrade = (resp.version() == http::Version::HTTP_2
            && up_status == http::StatusCode::OK)
            || (resp.version() != http::Version::HTTP_2
                && up_status == http::StatusCode::SWITCHING_PROTOCOLS);
        if !is_expected_upgrade {
            // Preserve HTTP status, headers, and bounded body (<=256 KiB) for classify_upstream_error (R2-061).
            let ct_hint = up_headers
                .get(http::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            let body_hint = read_ws_rejection_body_bounded(
                &mut resp,
                WS_REJECTION_BODY_MAX_BYTES,
                WS_REJECTION_BODY_TIMEOUT,
            )
            .await
            .unwrap_or_else(|| {
                if ct_hint.to_ascii_lowercase().contains("text/html") {
                    "<html>websocket handshake rejected</html>".to_string()
                } else {
                    format!("HTTP {} websocket handshake rejected", up_status.as_u16())
                }
            });
            return Err(Box::new(WsDialFailure {
                status: Some(up_status.as_u16()),
                headers: up_headers,
                body: body_hint,
                error: AppError::service_unavailable(
                    ErrorPhase::Upstream,
                    "UPSTREAM_WS_UPGRADE_REJECTED",
                    format!(
                        "Upstream WebSocket upgrade rejected (HTTP {})",
                        up_status.as_u16()
                    ),
                    Some(10),
                ),
            }));
        }

        let ws = tokio::time::timeout(upgrade_timeout, resp.into_websocket())
            .await
            .map_err(|_| {
                Box::new(WsDialFailure {
                    status: Some(up_status.as_u16()),
                    headers: up_headers.clone(),
                    body: String::new(),
                    error: AppError::gateway_timeout(
                        "UPSTREAM_WS_UPGRADE_TIMEOUT",
                        "Upstream WebSocket upgrade timed out",
                    ),
                })
            })?
            .map_err(|e| {
                let proxy_id = proxy.map(|p| p.id);
                let (h2_recorded, safe_err) = if record_h2_cooldowns {
                    http_pool.handle_transport_error(key.account_id, proxy_id, &e, cooldowns)
                } else {
                    http_pool.handle_transport_error_with_options(
                        key.account_id,
                        proxy_id,
                        &e,
                        None,
                        false,
                    )
                };
                tracing::warn!(
                    account_id = key.account_id,
                    proxy_id = ?proxy_id,
                    status = up_status.as_u16(),
                    h2_recorded,
                    error = %safe_err,
                    "Upstream WebSocket upgrade failed"
                );
                Box::new(WsDialFailure {
                    status: Some(up_status.as_u16()),
                    headers: up_headers.clone(),
                    body: String::new(),
                    error: AppError::service_unavailable(
                        ErrorPhase::Upstream,
                        "UPSTREAM_WS_UPGRADE_FAILED",
                        format!(
                            "Upstream WebSocket upgrade failed (HTTP {})",
                            up_status.as_u16()
                        ),
                        Some(10),
                    ),
                })
            })?;

        let max_message_bytes = parse_ws_max_message_bytes(&up_headers);
        Ok(CheckedOutWs {
            ws,
            created_at: Instant::now(),
            key,
            reused: false,
            response_headers: up_headers,
            max_message_bytes,
            last_response_id: None,
            owner_conn_id: affinity
                .downstream_conn_id
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string),
        })
    }

    /// Return a healthy connection to `ctx_pool` after a turn finishes, spawning its
    /// background reader loop with Ping/Pong liveness timeout and bounded close timeout (R2-060, R2-204, R2-221).
    pub async fn checkin(&self, conn: CheckedOutWs) {
        self.checkin_with_timings(
            conn,
            WS_IDLE_PING_INTERVAL,
            WS_IDLE_PONG_TIMEOUT,
            WS_CONTROL_SEND_TIMEOUT,
            WS_CLOSE_TIMEOUT,
        )
        .await;
    }

    async fn checkin_with_timings(
        &self,
        conn: CheckedOutWs,
        ping_interval_dur: Duration,
        pong_timeout_dur: Duration,
        control_send_timeout: Duration,
        close_timeout: Duration,
    ) {
        if conn.is_expired() {
            let ws = conn.ws;
            let _ = tokio::time::timeout(close_timeout, ws.close(CloseCode::NORMAL, "")).await;
            return;
        }
        let created_at = conn.created_at;
        let key = conn.key;
        let max_message_bytes = conn.max_message_bytes;
        let last_response_id = conn.last_response_id;
        let owner_conn_id = conn.owner_conn_id;
        let mut ws = conn.ws;

        let (checkout_tx, mut checkout_rx) =
            oneshot::channel::<oneshot::Sender<Option<WreqWebSocket>>>();

        tokio::spawn(async move {
            let mut ping_interval = tokio::time::interval(ping_interval_dur);
            ping_interval.tick().await;
            let mut awaiting_pong_since: Option<Instant> = None;

            loop {
                if created_at.elapsed() >= MAX_WS_CONN_REUSE_AGE {
                    let _ = tokio::time::timeout(close_timeout, ws.close(CloseCode::NORMAL, ""))
                        .await;
                    return;
                }
                if let Some(sent_at) = awaiting_pong_since
                    && sent_at.elapsed() >= pong_timeout_dur
                {
                    // R2-060: Peer stopped answering Pong -> terminate dead idle socket immediately.
                    let _ = tokio::time::timeout(close_timeout, ws.close(CloseCode::AWAY, ""))
                        .await;
                    return;
                }

                let pong_deadline = awaiting_pong_since
                    .map(|t| t + pong_timeout_dur)
                    .unwrap_or_else(|| Instant::now() + Duration::from_secs(3600));

                tokio::select! {
                    req = &mut checkout_rx => {
                        if let Ok(reply) = req {
                            let _ = reply.send(Some(ws));
                        } else {
                            let _ = tokio::time::timeout(close_timeout, ws.close(CloseCode::NORMAL, "")).await;
                        }
                        return;
                    }
                    _ = tokio::time::sleep_until(tokio::time::Instant::from_std(pong_deadline)), if awaiting_pong_since.is_some() => {
                        let _ = tokio::time::timeout(close_timeout, ws.close(CloseCode::AWAY, "")).await;
                        return;
                    }
                    _ = ping_interval.tick() => {
                        if awaiting_pong_since.is_some() {
                            let _ = tokio::time::timeout(close_timeout, ws.close(CloseCode::AWAY, "")).await;
                            return;
                        }
                        match tokio::time::timeout(
                            control_send_timeout,
                            ws.send(WreqWsMsg::Ping(bytes::Bytes::new())),
                        ).await {
                            Ok(Ok(())) => {
                                awaiting_pong_since = Some(Instant::now());
                            }
                            _ => return,
                        }
                    }
                    frame = ws.next() => {
                        match frame {
                            Some(Ok(WreqWsMsg::Ping(payload))) => {
                                match tokio::time::timeout(
                                    control_send_timeout,
                                    ws.send(WreqWsMsg::Pong(payload)),
                                ).await {
                                    Ok(Ok(())) => {}
                                    _ => return,
                                }
                            }
                            Some(Ok(WreqWsMsg::Pong(_))) => {
                                awaiting_pong_since = None;
                            }
                            _ => {
                                let _ = tokio::time::timeout(close_timeout, ws.close(CloseCode::NORMAL, "")).await;
                                return;
                            }
                        }
                    }
                }
            }
        });

        // R2-060: Periodically prune expired or dead (closed) idle entries.
        if self.idle.len() > 256 {
            self.idle.retain(|_, v| {
                v.try_lock()
                    .map(|mut g| {
                        g.retain(|e| {
                            e.created_at.elapsed() < MAX_WS_CONN_REUSE_AGE
                                && !e.checkout_tx.is_closed()
                        });
                        !g.is_empty()
                    })
                    .unwrap_or(true)
            });
        }
        let bucket = self
            .idle
            .entry(key)
            .or_insert_with(|| Arc::new(Mutex::new(VecDeque::with_capacity(MAX_IDLE_WS_PER_BUCKET))))
            .clone();
        let mut guard = bucket.lock().await;
        guard.retain(|e| {
            e.created_at.elapsed() < MAX_WS_CONN_REUSE_AGE && !e.checkout_tx.is_closed()
        });
        if guard.len() >= MAX_IDLE_WS_PER_BUCKET {
            // Prefer evicting the oldest stateless idle socket before evicting a stateful socket
            // holding an active `last_response_id` context.
            if let Some(evict_idx) = guard.iter().position(|e| e.last_response_id.is_none()) {
                guard.remove(evict_idx);
            } else {
                guard.pop_front();
            }
        }
        guard.push_back(IdleWsEntry {
            created_at,
            checkout_tx,
            max_message_bytes,
            last_response_id,
            owner_conn_id,
        });
    }

    pub fn evict_account(&self, account_id: i64) {
        self.eviction_epoch.fetch_add(1, Ordering::Release);
        self.idle.retain(|k, _| k.account_id != account_id);
    }

    pub fn evict_proxy(&self, proxy_id: i64) {
        self.eviction_epoch.fetch_add(1, Ordering::Release);
        self.idle.retain(|k, _| k.proxy_id != Some(proxy_id));
    }

    pub fn evict_all(&self) {
        self.eviction_epoch.fetch_add(1, Ordering::Release);
        self.idle.clear();
    }

    pub fn make_key(
        account_id: i64,
        proxy: Option<&ProxySnapshot>,
        handshake_compat_key: String,
    ) -> WsPoolKey {
        WsPoolKey {
            account_id,
            proxy_id: proxy.map(|p| p.id),
            proxy_fingerprint: proxy_config_fingerprint(proxy),
            handshake_compat_key,
        }
    }
}

pub fn make_ws_pool_key_helper(
    account_id: i64,
    proxy: Option<&ProxySnapshot>,
    handshake_compat_key: String,
) -> WsPoolKey {
    UpstreamWsPool::make_key(account_id, proxy, handshake_compat_key)
}

async fn read_ws_rejection_body_bounded(
    resp: &mut wreq::Response,
    max_bytes: usize,
    timeout: Duration,
) -> Option<String> {
    let bytes = tokio::time::timeout(timeout, async {
        let mut out = bytes::BytesMut::new();
        while let Some(frame_res) = std::future::poll_fn(|cx| {
            http_body::Body::poll_frame(std::pin::Pin::new(&mut *resp), cx)
        })
        .await
        {
            let frame = frame_res.ok()?;
            if let Ok(data) = frame.into_data() {
                if out.len().saturating_add(data.len()) > max_bytes {
                    return None;
                }
                out.extend_from_slice(&data);
            }
        }
        Some(out.freeze())
    })
    .await
    .ok()??;
    if bytes.is_empty() {
        None
    } else {
        Some(String::from_utf8_lossy(&bytes).into_owned())
    }
}

/// Rewrite an upstream WebSocket JSON text frame carrying a capacity-shed error so clients
/// receive `server_error` without account-specific retry hints. Returns `None` with zero heap
/// allocation on the hot path when no capacity-shed marker is present.
pub fn rewrite_capacity_shed_ws_frame(raw_text: &str) -> Option<String> {
    if !crate::sse::may_contain_capacity_shed_marker(raw_text.as_bytes()) {
        return None;
    }
    let mut val = serde_json::from_str::<serde_json::Value>(raw_text).ok()?;
    if crate::sse::rewrite_capacity_shed_json_event(&mut val) {
        serde_json::to_string(&val).ok()
    } else {
        None
    }
}

#[allow(dead_code)]
pub fn ws_close_with_timeout(ws: WreqWebSocket) {
    tokio::spawn(async move {
        let _ = tokio::time::timeout(WS_CLOSE_TIMEOUT, ws.close(CloseCode::NORMAL, "")).await;
    });
}

#[cfg(test)]
#[path = "tests/ws_tests.rs"]
mod exhaustive_tests;
