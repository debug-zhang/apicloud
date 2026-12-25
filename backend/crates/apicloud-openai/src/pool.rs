use apicloud_core::config::TransportCooldownSettings;
use apicloud_core::domain::ProxySnapshot;
use apicloud_core::error::{AppError, AppResult};
use dashmap::DashMap;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::{debug, warn};
use wreq::{Client, IntoEmulation, Proxy, http2::Http2Options};
use wreq_util::Emulation;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UpstreamProtocolMode {
    OAuthFirefoxH2,
    OAuthFirefoxH1Fallback,
    ApiKeyH2,
    ApiKeyH1Fallback,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PoolKey {
    pub account_id: i64,
    pub proxy_id: Option<i64>,
    pub mode: UpstreamProtocolMode,
}

pub struct PooledClient {
    pub client: Client,
    pub in_flight: AtomicUsize,
    pub last_used_sec: AtomicI64,
}

pub struct InFlightClientGuard {
    entry: Arc<PooledClient>,
}

impl InFlightClientGuard {
    pub fn client(&self) -> &Client {
        &self.entry.client
    }
}

impl Drop for InFlightClientGuard {
    fn drop(&mut self) {
        self.entry.in_flight.fetch_sub(1, Ordering::Relaxed);
    }
}

#[derive(Debug, Clone)]
struct H2FallbackState {
    window_start: Instant,
    errors: u32,
    fallback_until: Option<Instant>,
}

/// Strictly account+proxy+mode isolated HTTP/2 + WebSocket connection pool.
/// - OAuth / Codex traffic to BOTH `chatgpt.com` (HTTP + WSS) and `auth.openai.com`
///   shares the same BoringSSL Firefox-impersonated `wreq::Client` per `(account_id, proxy_id)`.
/// - API Key traffic uses standard `wreq::Client` isolated per `(account_id, proxy_id)`.
/// - Active HTTP/2 Keep-Alive PING (15s idle / 15s timeout) prevents silent NAT dead connections.
/// - Per-proxy H2 -> H1 automatic fallback breaker recovers proxy H2 instability automatically.
pub struct UpstreamClientPool {
    clients: DashMap<PoolKey, Arc<PooledClient>>,
    h2_fallbacks: DashMap<i64, H2FallbackState>,
}

impl Default for UpstreamClientPool {
    fn default() -> Self {
        Self::new()
    }
}

impl UpstreamClientPool {
    pub fn new() -> Self {
        Self {
            clients: DashMap::new(),
            h2_fallbacks: DashMap::new(),
        }
    }

    pub fn spawn_evictor(self: Arc<Self>) {
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(60));
            loop {
                interval.tick().await;
                let now = chrono::Utc::now().timestamp();
                self.clients.retain(|_, v| {
                    let in_flight = v.in_flight.load(Ordering::Relaxed);
                    let idle = now - v.last_used_sec.load(Ordering::Relaxed);
                    in_flight > 0 || idle < 900 // 15-minute idle TTL
                });
            }
        });
    }

    /// Evict all pooled clients for an account (e.g., immediately after `proxy_id` changes).
    pub fn evict_account(&self, account_id: i64) {
        self.clients.retain(|k, _| k.account_id != account_id);
    }

    /// Evict all pooled clients using a specific proxy (e.g., immediately after proxy config/password changes).
    pub fn evict_proxy(&self, proxy_id: i64) {
        self.clients.retain(|k, _| k.proxy_id != Some(proxy_id));
        self.h2_fallbacks.remove(&proxy_id);
    }

    /// Record an HTTP/2 stream/protocol error on a proxy; trips H2 -> H1 fallback if threshold met.
    pub fn record_proxy_h2_error(&self, proxy_id: i64, cfg: &TransportCooldownSettings) {
        let now = Instant::now();
        let window = Duration::from_secs(cfg.h2_fallback_window_seconds);
        let ttl = Duration::from_secs(cfg.h2_fallback_ttl_seconds);
        let mut entry = self
            .h2_fallbacks
            .entry(proxy_id)
            .or_insert_with(|| H2FallbackState {
                window_start: now,
                errors: 0,
                fallback_until: None,
            });
        if now.duration_since(entry.window_start) > window {
            entry.window_start = now;
            entry.errors = 0;
        }
        entry.errors += 1;
        if entry.errors >= cfg.h2_fallback_error_threshold {
            entry.fallback_until = Some(now + ttl);
            warn!(
                proxy_id,
                ttl_secs = cfg.h2_fallback_ttl_seconds,
                "Proxy tripped HTTP/2 -> HTTP/1.1 automatic fallback"
            );
        }
    }

    fn is_proxy_in_h1_fallback(&self, proxy_id: Option<i64>) -> bool {
        let Some(pid) = proxy_id else {
            return false;
        };
        if let Some(st) = self.h2_fallbacks.get(&pid)
            && let Some(until) = st.fallback_until {
                return Instant::now() < until;
            }
        false
    }

    pub fn acquire_oauth_client(
        &self,
        account_id: i64,
        proxy: Option<&ProxySnapshot>,
    ) -> AppResult<InFlightClientGuard> {
        let proxy_id = proxy.map(|p| p.id);
        let mode = if self.is_proxy_in_h1_fallback(proxy_id) {
            UpstreamProtocolMode::OAuthFirefoxH1Fallback
        } else {
            UpstreamProtocolMode::OAuthFirefoxH2
        };
        self.acquire_inner(
            PoolKey {
                account_id,
                proxy_id,
                mode,
            },
            proxy,
        )
    }

    pub fn acquire_apikey_client(
        &self,
        account_id: i64,
        proxy: Option<&ProxySnapshot>,
    ) -> AppResult<InFlightClientGuard> {
        let proxy_id = proxy.map(|p| p.id);
        let mode = if self.is_proxy_in_h1_fallback(proxy_id) {
            UpstreamProtocolMode::ApiKeyH1Fallback
        } else {
            UpstreamProtocolMode::ApiKeyH2
        };
        self.acquire_inner(
            PoolKey {
                account_id,
                proxy_id,
                mode,
            },
            proxy,
        )
    }

    fn acquire_inner(
        &self,
        key: PoolKey,
        proxy: Option<&ProxySnapshot>,
    ) -> AppResult<InFlightClientGuard> {
        let now = chrono::Utc::now().timestamp();
        if let Some(existing) = self.clients.get(&key) {
            let entry = existing.clone();
            entry.in_flight.fetch_add(1, Ordering::Relaxed);
            entry.last_used_sec.store(now, Ordering::Relaxed);
            return Ok(InFlightClientGuard { entry });
        }

        let client = build_wreq_client(key.mode, proxy)?;
        debug!(?key, "Created isolated upstream connection pool entry");
        let entry = Arc::new(PooledClient {
            client,
            in_flight: AtomicUsize::new(1),
            last_used_sec: AtomicI64::new(now),
        });
        let stored = self
            .clients
            .entry(key)
            .or_insert_with(|| entry.clone())
            .clone();
        if !Arc::ptr_eq(&stored, &entry) {
            stored.in_flight.fetch_add(1, Ordering::Relaxed);
            stored.last_used_sec.store(now, Ordering::Relaxed);
        }
        Ok(InFlightClientGuard { entry: stored })
    }
}

fn build_wreq_client(
    mode: UpstreamProtocolMode,
    proxy: Option<&ProxySnapshot>,
) -> AppResult<Client> {
    let mut builder = Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(Duration::from_secs(300))
        .pool_idle_timeout(Duration::from_secs(90))
        .pool_max_idle_per_host(16)
        .tcp_keepalive(Duration::from_secs(30));

    match mode {
        UpstreamProtocolMode::OAuthFirefoxH2 => {
            let mut emu = Emulation::Firefox136.into_emulation();
            if let Some(h2) = emu.http2_options.as_mut() {
                h2.keep_alive_interval = Some(Duration::from_secs(15));
                h2.keep_alive_timeout = Duration::from_secs(15);
                h2.keep_alive_while_idle = true;
            } else {
                emu.http2_options = Some(
                    Http2Options::builder()
                        .keep_alive_interval(Duration::from_secs(15))
                        .keep_alive_timeout(Duration::from_secs(15))
                        .keep_alive_while_idle(true)
                        .build(),
                );
            }
            builder = builder.emulation(emu);
        }
        UpstreamProtocolMode::OAuthFirefoxH1Fallback => {
            builder = builder.emulation(Emulation::Firefox136).http1_only();
        }
        UpstreamProtocolMode::ApiKeyH2 => {
            let h2 = Http2Options::builder()
                .keep_alive_interval(Duration::from_secs(15))
                .keep_alive_timeout(Duration::from_secs(15))
                .keep_alive_while_idle(true)
                .build();
            builder = builder.http2_options(h2);
        }
        UpstreamProtocolMode::ApiKeyH1Fallback => {
            builder = builder.http1_only();
        }
    }

    if let Some(p) = proxy {
        let url = p.to_proxy_url();
        let wreq_proxy = Proxy::all(&url)
            .map_err(|e| AppError::bad_request("INVALID_PROXY_URL", format!("Proxy error: {e}")))?;
        builder = builder.proxy(wreq_proxy);
    }

    builder
        .build()
        .map_err(|e| AppError::Internal(anyhow::anyhow!("Failed to build wreq client: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_wreq_firefox_and_apikey_clients_build_and_isolate() {
        let pool = UpstreamClientPool::new();
        let g1 = pool.acquire_oauth_client(1, None).unwrap();
        let g2 = pool.acquire_oauth_client(2, None).unwrap();
        // Distinct accounts must never share the same PooledClient instance
        assert!(!Arc::ptr_eq(&g1.entry, &g2.entry));
        let g1_again = pool.acquire_oauth_client(1, None).unwrap();
        assert!(Arc::ptr_eq(&g1.entry, &g1_again.entry));
        drop(g1);
        drop(g1_again);
        drop(g2);
        let ak = pool.acquire_apikey_client(3, None).unwrap();
        assert_eq!(ak.entry.in_flight.load(Ordering::Relaxed), 1);
    }
}
