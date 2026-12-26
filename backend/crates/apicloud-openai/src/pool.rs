use apicloud_core::config::TransportCooldownSettings;
use apicloud_core::domain::ProxySnapshot;
use apicloud_core::error::{AppError, AppResult, ErrorPhase};
use apicloud_core::validation::{allow_private_upstream_for_tests, is_forbidden_outbound_ip};
use bytes::{Bytes, BytesMut};
use dashmap::DashMap;
use futures_util::StreamExt;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tokio::task::JoinHandle;
use tracing::{debug, warn};
use wreq::{
    Client, IntoEmulation, Proxy,
    dns::{Addrs, Name, Resolve, Resolving},
    http2::Http2Options,
    redirect,
};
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
    pub proxy_fingerprint: u64,
    pub mode: UpstreamProtocolMode,
}

/// Stable fingerprint of proxy connection fields so proxy host/port/password edits
/// immediately isolate new clients across all nodes without stale credential reuse (R2-023).
pub fn proxy_config_fingerprint(proxy: Option<&ProxySnapshot>) -> u64 {
    let Some(p) = proxy else {
        return 0;
    };
    let mut hasher = DefaultHasher::new();
    p.id.hash(&mut hasher);
    p.protocol.hash(&mut hasher);
    p.host.hash(&mut hasher);
    p.port.hash(&mut hasher);
    p.username.hash(&mut hasher);
    p.password_plain.hash(&mut hasher);
    hasher.finish()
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

/// Runtime DNS resolver that rejects any loopback/private/link-local/metadata/reserved IP
/// on every outbound dial, eliminating DNS rebinding TOCTOU for both proxies and custom `base_url` (R2-007).
#[derive(Debug, Default)]
pub struct SsrfSafeDnsResolver;

impl Resolve for SsrfSafeDnsResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_string();
        Box::pin(async move {
            let allow_private = allow_private_upstream_for_tests();
            let resolved = match tokio::time::timeout(
                Duration::from_secs(5),
                tokio::net::lookup_host((host.as_str(), 0)),
            )
            .await
            {
                Ok(Ok(addrs)) => addrs,
                Ok(Err(e)) => {
                    let err: Box<dyn std::error::Error + Send + Sync> = Box::new(e);
                    return Err(err);
                }
                Err(_) => {
                    let err: Box<dyn std::error::Error + Send + Sync> = Box::new(
                        std::io::Error::new(std::io::ErrorKind::TimedOut, "DNS resolution timed out"),
                    );
                    return Err(err);
                }
            };

            let mut safe_addrs: Vec<SocketAddr> = Vec::new();
            for addr in resolved {
                if !allow_private && is_forbidden_outbound_ip(addr.ip()) {
                    let err: Box<dyn std::error::Error + Send + Sync> =
                        Box::new(std::io::Error::new(
                            std::io::ErrorKind::PermissionDenied,
                            "Blocked outbound connection to non-public IP address",
                        ));
                    return Err(err);
                }
                safe_addrs.push(addr);
            }
            if safe_addrs.is_empty() {
                let err: Box<dyn std::error::Error + Send + Sync> = Box::new(
                    std::io::Error::new(std::io::ErrorKind::NotFound, "DNS resolution returned no addresses"),
                );
                return Err(err);
            }
            let iter: Addrs = Box::new(safe_addrs.into_iter());
            Ok(iter)
        })
    }
}

/// Strictly account+proxy+mode isolated HTTP/2 + WebSocket connection pool.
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

    pub fn spawn_evictor(self: Arc<Self>) -> JoinHandle<()> {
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
                // R2-205: Prune expired H2 fallback breaker states so DashMap never grows unbounded.
                let now_inst = Instant::now();
                self.h2_fallbacks.retain(|_, st| {
                    let in_fallback = st.fallback_until.is_some_and(|u| now_inst < u);
                    let recent_window = now_inst.duration_since(st.window_start) < Duration::from_secs(3600);
                    in_fallback || recent_window
                });
            }
        })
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
        // R2-125: Clamp durations and use checked_add so huge runtime settings can never panic Instant::add.
        let window_secs = cfg.h2_fallback_window_seconds.clamp(10, 3_600);
        let ttl_secs = cfg.h2_fallback_ttl_seconds.clamp(10, 86_400);
        let threshold = cfg.h2_fallback_error_threshold.clamp(1, 100);
        let window = Duration::from_secs(window_secs);
        let ttl = Duration::from_secs(ttl_secs);

        let mut tripped = false;
        {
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
            entry.errors = entry.errors.saturating_add(1);
            if entry.errors >= threshold {
                if let Some(until) = now.checked_add(ttl) {
                    entry.fallback_until = Some(until);
                }
                tripped = true;
            }
        }

        if tripped {
            // R2-205: Evict broken H2 clients immediately so recovery after TTL dials fresh connections.
            self.clients.retain(|k, _| {
                !(k.proxy_id == Some(proxy_id)
                    && matches!(
                        k.mode,
                        UpstreamProtocolMode::OAuthFirefoxH2 | UpstreamProtocolMode::ApiKeyH2
                    ))
            });
            warn!(
                proxy_id,
                ttl_secs,
                "Proxy tripped HTTP/2 -> HTTP/1.1 automatic fallback and evicted broken H2 clients"
            );
        }
    }

    fn is_proxy_in_h1_fallback(&self, proxy_id: Option<i64>) -> bool {
        let Some(pid) = proxy_id else {
            return false;
        };
        if let Some(st) = self.h2_fallbacks.get(&pid)
            && let Some(until) = st.fallback_until
        {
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
        let proxy_fingerprint = proxy_config_fingerprint(proxy);
        let mode = if self.is_proxy_in_h1_fallback(proxy_id) {
            UpstreamProtocolMode::OAuthFirefoxH1Fallback
        } else {
            UpstreamProtocolMode::OAuthFirefoxH2
        };
        self.acquire_inner(
            PoolKey {
                account_id,
                proxy_id,
                proxy_fingerprint,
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
        let proxy_fingerprint = proxy_config_fingerprint(proxy);
        let mode = if self.is_proxy_in_h1_fallback(proxy_id) {
            UpstreamProtocolMode::ApiKeyH1Fallback
        } else {
            UpstreamProtocolMode::ApiKeyH2
        };
        self.acquire_inner(
            PoolKey {
                account_id,
                proxy_id,
                proxy_fingerprint,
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
        .tcp_keepalive(Duration::from_secs(30))
        // R2-007: Disable 3xx auto-redirects globally and enforce runtime SSRF-safe DNS resolution.
        .redirect(redirect::Policy::none())
        .dns_resolver(Arc::new(SsrfSafeDnsResolver));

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
        // R2-007 / R2-187: Classify proxy URI failure as Upstream (never Client) and never leak proxy URL/credentials.
        let wreq_proxy = Proxy::all(&url).map_err(|_| {
            warn!(proxy_id = p.id, "Failed to construct wreq proxy from snapshot");
            AppError::service_unavailable(
                ErrorPhase::Upstream,
                "UPSTREAM_PROXY_INVALID",
                "Configured upstream proxy is unavailable",
                Some(10),
            )
        })?;
        builder = builder.proxy(wreq_proxy);
    }

    builder
        .build()
        .map_err(|e| AppError::Internal(anyhow::anyhow!("Failed to build wreq client: {e}")))
}

/// Bounded streaming response body reader preventing gzip/brotli/zstd decompression bombs
/// and surfacing transport/truncation errors explicitly instead of silently returning empty bytes (R2-121, R2-122).
pub async fn read_response_bytes_bounded(
    resp: wreq::Response,
    max_bytes: usize,
    timeout: Duration,
) -> AppResult<Bytes> {
    tokio::time::timeout(timeout, async move {
        let mut stream = resp.bytes_stream();
        let mut out = BytesMut::new();
        while let Some(chunk_res) = stream.next().await {
            let chunk = chunk_res.map_err(|e| {
                AppError::bad_gateway(
                    "UPSTREAM_BODY_READ_ERROR",
                    format!("Upstream response body stream failed: {e}"),
                )
            })?;
            if out.len().saturating_add(chunk.len()) > max_bytes {
                return Err(AppError::bad_gateway(
                    "UPSTREAM_BODY_TOO_LARGE",
                    format!("Upstream response exceeded maximum allowed size ({max_bytes} bytes)"),
                ));
            }
            out.extend_from_slice(&chunk);
        }
        Ok(out.freeze())
    })
    .await
    .map_err(|_| {
        AppError::gateway_timeout(
            "UPSTREAM_BODY_READ_TIMEOUT",
            "Timed out reading upstream response body",
        )
    })?
}

/// Bounded UTF-8 text response reader (R2-121, R2-122).
pub async fn read_response_text_bounded(
    resp: wreq::Response,
    max_bytes: usize,
    timeout: Duration,
) -> AppResult<String> {
    let bytes = read_response_bytes_bounded(resp, max_bytes, timeout).await?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_wreq_firefox_and_apikey_clients_build_and_isolate() {
        let pool = UpstreamClientPool::new();
        let g1 = pool.acquire_oauth_client(1, None).unwrap();
        let g2 = pool.acquire_oauth_client(2, None).unwrap();
        assert!(!Arc::ptr_eq(&g1.entry, &g2.entry));
        let g1_again = pool.acquire_oauth_client(1, None).unwrap();
        assert!(Arc::ptr_eq(&g1.entry, &g1_again.entry));
        drop(g1);
        drop(g1_again);
        drop(g2);
        let ak = pool.acquire_apikey_client(3, None).unwrap();
        assert_eq!(ak.entry.in_flight.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn test_h2_fallback_does_not_panic_on_huge_ttl_and_evicts_h2_clients() {
        let pool = UpstreamClientPool::new();
        let p = ProxySnapshot {
            id: 42,
            name: "p".into(),
            protocol: "http".into(),
            host: "1.2.3.4".into(),
            port: 8080,
            username: None,
            password_plain: None,
            status: "active".into(),
            backup_proxy_id: None,
            fallback_mode: "none".into(),
        };
        let _g = pool.acquire_oauth_client(1, Some(&p)).unwrap();
        let cfg = TransportCooldownSettings {
            h2_fallback_error_threshold: 1,
            h2_fallback_window_seconds: u64::MAX,
            h2_fallback_ttl_seconds: u64::MAX,
            ..Default::default()
        };
        pool.record_proxy_h2_error(42, &cfg);
        assert!(pool.is_proxy_in_h1_fallback(Some(42)));
        assert!(pool.clients.is_empty());
    }
}

#[cfg(test)]
#[path = "tests/pool_tests.rs"]
mod exhaustive_tests;
