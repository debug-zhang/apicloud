use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime};

use rand::Rng;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::config::{EdgeConfig, RouteMode, redact_proxy_url};
use crate::proxy_macos::{
    EnvProxySnapshot, ProxySource, ResolvedProxy, ScutilProxyState, SystemProxyProvider,
    resolve_upstream_proxy,
};
use crate::tls::SharedTlsContext;
use crate::ws_tunnel::WsTransportPool;

pub const EDGE_LOOP_HEADER: &str = "x-apicloud-edge-hop";
pub const H2_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
pub const H2_POOL_IDLE_TIMEOUT: Duration = Duration::from_secs(900);
pub const H2_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(25);
pub const H2_KEEPALIVE_TIMEOUT: Duration = Duration::from_secs(10);
pub const ACTIVE_TRAFFIC_WINDOW: Duration = Duration::from_secs(900);
pub const PROBE_HTTP_TIMEOUT: Duration = Duration::from_secs(4);
pub const ZSTD_UNSUPPORTED_TTL: Duration = Duration::from_secs(1800);
const EWMA_ALPHA: f64 = 0.30;
const SWITCH_RATIO_THRESHOLD: f64 = 0.80;
const SWITCH_MIN_DELTA_MS: f64 = 40.0;
const SWITCH_REQUIRED_STREAK: u32 = 2;
const FAILOVER_ERROR_THRESHOLD: u32 = 2;
const SLEEP_JUMP_THRESHOLD_SECS: i64 = 15;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ZstdSupport {
    Unknown,
    Confirmed,
    Unsupported(Instant),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RouteKind {
    Proxy,
    Direct,
}

#[derive(Clone)]
pub struct RouteHandle {
    pub id: String,
    pub upstream: String,
    pub kind: RouteKind,
    pub proxy_url: Option<String>,
    pub proxy_redacted: Option<String>,
    pub proxy_source: Option<&'static str>,
    pub tls_ctx: SharedTlsContext,
    pub client: reqwest::Client,
}

#[derive(Debug, Clone, Default)]
pub struct RouteStats {
    pub ewma_rtt_ms: Option<f64>,
    pub last_rtt_ms: Option<f64>,
    pub last_cf_pop: Option<String>,
    pub last_http_status: Option<u16>,
    pub consecutive_errors: u32,
    pub better_streak: u32,
    pub healthy: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RouteStatusItem {
    pub id: String,
    pub upstream: String,
    pub kind: RouteKind,
    pub proxy_redacted: Option<String>,
    pub proxy_source: Option<String>,
    pub active: bool,
    pub healthy: bool,
    pub ewma_rtt_ms: Option<f64>,
    pub last_rtt_ms: Option<f64>,
    pub cf_pop: Option<String>,
    pub last_http_status: Option<u16>,
    pub consecutive_errors: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MetricsSnapshot {
    pub requests_total: u64,
    pub ws_connections_total: u64,
    pub ws_prewarm_hits: u64,
    pub zstd_compressed_requests: u64,
    pub zstd_raw_bytes: u64,
    pub zstd_compressed_bytes: u64,
    pub models_cache_hits: u64,
    pub models_cache_misses: u64,
}

#[derive(Default)]
pub struct EdgeMetrics {
    pub requests_total: AtomicU64,
    pub ws_connections_total: AtomicU64,
    pub ws_prewarm_hits: AtomicU64,
    pub zstd_compressed_requests: AtomicU64,
    pub zstd_raw_bytes: AtomicU64,
    pub zstd_compressed_bytes: AtomicU64,
    pub models_cache_hits: AtomicU64,
    pub models_cache_misses: AtomicU64,
}

impl EdgeMetrics {
    pub fn snapshot(&self) -> MetricsSnapshot {
        MetricsSnapshot {
            requests_total: self.requests_total.load(Ordering::Relaxed),
            ws_connections_total: self.ws_connections_total.load(Ordering::Relaxed),
            ws_prewarm_hits: self.ws_prewarm_hits.load(Ordering::Relaxed),
            zstd_compressed_requests: self.zstd_compressed_requests.load(Ordering::Relaxed),
            zstd_raw_bytes: self.zstd_raw_bytes.load(Ordering::Relaxed),
            zstd_compressed_bytes: self.zstd_compressed_bytes.load(Ordering::Relaxed),
            models_cache_hits: self.models_cache_hits.load(Ordering::Relaxed),
            models_cache_misses: self.models_cache_misses.load(Ordering::Relaxed),
        }
    }
}

struct RouterState {
    config: EdgeConfig,
    listen_addr: SocketAddr,
    routes: Vec<RouteHandle>,
    stats: HashMap<String, RouteStats>,
    active_route_id: Option<String>,
    last_scutil: ScutilProxyState,
}

pub struct RouteManager {
    instance_id: String,
    started_at: Instant,
    last_traffic_elapsed_secs: AtomicU64,
    topology_epoch: AtomicU64,
    tls_ctx: SharedTlsContext,
    env_snap: EnvProxySnapshot,
    proxy_provider: Arc<dyn SystemProxyProvider>,
    pool_idle_timeout: Duration,
    inner: RwLock<RouterState>,
    zstd_support: Mutex<HashMap<String, ZstdSupport>>,
    pub ws_transport_pool: Arc<WsTransportPool>,
    pub metrics: Arc<EdgeMetrics>,
}

impl RouteManager {
    pub fn new(
        config: EdgeConfig,
        listen_addr: SocketAddr,
        tls_ctx: SharedTlsContext,
        env_snap: EnvProxySnapshot,
        proxy_provider: Arc<dyn SystemProxyProvider>,
    ) -> anyhow::Result<Self> {
        Self::with_pool_idle_timeout(
            config,
            listen_addr,
            tls_ctx,
            env_snap,
            proxy_provider,
            H2_POOL_IDLE_TIMEOUT,
        )
    }

    pub fn with_pool_idle_timeout(
        mut config: EdgeConfig,
        listen_addr: SocketAddr,
        tls_ctx: SharedTlsContext,
        env_snap: EnvProxySnapshot,
        proxy_provider: Arc<dyn SystemProxyProvider>,
        pool_idle_timeout: Duration,
    ) -> anyhow::Result<Self> {
        config.validate_and_normalize()?;
        let mut id_bytes = [0u8; 16];
        rand::rng().fill_bytes(&mut id_bytes);
        let instance_id = hex::encode(id_bytes);

        let scutil = proxy_provider.query();
        let routes = build_routes(
            &config,
            listen_addr,
            &tls_ctx,
            &env_snap,
            &scutil,
            pool_idle_timeout,
        )?;
        let active_route_id = routes.first().map(|r| r.id.clone());
        let stats = routes
            .iter()
            .map(|r| (r.id.clone(), RouteStats { healthy: true, ..Default::default() }))
            .collect();

        Ok(Self {
            instance_id,
            started_at: Instant::now(),
            last_traffic_elapsed_secs: AtomicU64::new(0),
            topology_epoch: AtomicU64::new(1),
            tls_ctx,
            env_snap,
            proxy_provider,
            pool_idle_timeout,
            inner: RwLock::new(RouterState {
                config,
                listen_addr,
                routes,
                stats,
                active_route_id,
                last_scutil: scutil,
            }),
            zstd_support: Mutex::new(HashMap::new()),
            ws_transport_pool: Arc::new(WsTransportPool::default()),
            metrics: Arc::new(EdgeMetrics::default()),
        })
    }

    pub fn instance_id(&self) -> &str {
        &self.instance_id
    }

    /// Monotonically incremented whenever outbound network topology or egress IP may have changed
    /// (sleep/wake, scutil change, config topology rebuild) so `/models` caches invalidate immediately.
    pub fn topology_epoch(&self) -> u64 {
        self.topology_epoch.load(Ordering::Acquire)
    }

    pub fn bump_topology_epoch(&self) -> u64 {
        self.topology_epoch.fetch_add(1, Ordering::AcqRel) + 1
    }

    pub fn clear_zstd_support(&self) {
        let mut guard = self.zstd_support.lock().unwrap_or_else(|e| e.into_inner());
        guard.clear();
    }

    pub fn tls_context(&self) -> SharedTlsContext {
        self.tls_ctx.clone()
    }

    pub fn config_snapshot(&self) -> EdgeConfig {
        self.inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .config
            .clone()
    }

    /// Record a new inbound HTTP request or WS connection AND refresh active traffic timestamp.
    pub fn record_inbound_request(&self) {
        self.metrics.requests_total.fetch_add(1, Ordering::Relaxed);
        self.touch_traffic_activity();
    }

    /// Refresh active traffic timestamp WITHOUT incrementing `requests_total` (safe to call per WS frame).
    pub fn touch_traffic_activity(&self) {
        let secs = self.started_at.elapsed().as_secs().max(1);
        self.last_traffic_elapsed_secs.store(secs, Ordering::Relaxed);
    }

    /// Speculatively pre-warm 1 clean TCP+Proxy+TLS(ALPN=http/1.1) WS tunnel on the active route
    /// using that route's isolated `SharedTlsContext` (zero HTTP bytes, zero server concurrency slots).
    pub fn prewarm_active_ws_tunnel(&self) {
        if let Some(route) = self.active_route() {
            self.ws_transport_pool.maybe_spawn_prewarm(
                route.upstream,
                route.id,
                route.proxy_url,
                route.tls_ctx,
            );
        }
    }

    pub fn is_within_active_window(&self) -> bool {
        let last = self.last_traffic_elapsed_secs.load(Ordering::Relaxed);
        if last == 0 {
            return false;
        }
        let now = self.started_at.elapsed().as_secs();
        now.saturating_sub(last) <= ACTIVE_TRAFFIC_WINDOW.as_secs()
    }

    pub fn zstd_state(&self, upstream: &str) -> ZstdSupport {
        let mut guard = self.zstd_support.lock().unwrap_or_else(|e| e.into_inner());
        match guard.get(upstream).copied() {
            Some(ZstdSupport::Unsupported(until)) if Instant::now() >= until => {
                guard.remove(upstream);
                ZstdSupport::Unknown
            }
            Some(other) => other,
            None => ZstdSupport::Unknown,
        }
    }

    pub fn mark_zstd_confirmed(&self, upstream: &str) {
        let mut guard = self.zstd_support.lock().unwrap_or_else(|e| e.into_inner());
        guard.insert(upstream.to_string(), ZstdSupport::Confirmed);
    }

    pub fn mark_zstd_unsupported(&self, upstream: &str) {
        let mut guard = self.zstd_support.lock().unwrap_or_else(|e| e.into_inner());
        guard.insert(
            upstream.to_string(),
            ZstdSupport::Unsupported(Instant::now() + ZSTD_UNSUPPORTED_TTL),
        );
    }

    pub fn active_route(&self) -> Option<RouteHandle> {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        if let Some(ref aid) = guard.active_route_id
            && let Some(r) = guard.routes.iter().find(|r| &r.id == aid)
        {
            return Some(r.clone());
        }
        guard.routes.first().cloned()
    }

    pub fn secondary_route(&self, exclude_id: &str) -> Option<RouteHandle> {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let mut candidates: Vec<(&RouteHandle, f64)> = guard
            .routes
            .iter()
            .filter(|r| r.id != exclude_id)
            .filter_map(|r| {
                let st = guard.stats.get(&r.id)?;
                if st.consecutive_errors >= FAILOVER_ERROR_THRESHOLD {
                    return None;
                }
                Some((r, st.ewma_rtt_ms.unwrap_or(5_000.0)))
            })
            .collect();
        candidates.sort_by(|a, b| a.1.total_cmp(&b.1));
        candidates.first().map(|(r, _)| (*r).clone())
    }

    pub fn status_snapshot(&self) -> (EdgeConfig, Option<String>, Vec<RouteStatusItem>, MetricsSnapshot) {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let active_id = guard.active_route_id.clone();
        let items = guard
            .routes
            .iter()
            .map(|r| {
                let st = guard.stats.get(&r.id).cloned().unwrap_or_default();
                RouteStatusItem {
                    id: r.id.clone(),
                    upstream: r.upstream.clone(),
                    kind: r.kind,
                    proxy_redacted: r.proxy_redacted.clone(),
                    proxy_source: r.proxy_source.map(ToString::to_string),
                    active: active_id.as_deref() == Some(r.id.as_str()),
                    healthy: st.healthy,
                    ewma_rtt_ms: st.ewma_rtt_ms,
                    last_rtt_ms: st.last_rtt_ms,
                    cf_pop: st.last_cf_pop,
                    last_http_status: st.last_http_status,
                    consecutive_errors: st.consecutive_errors,
                }
            })
            .collect();
        (guard.config.clone(), active_id, items, self.metrics.snapshot())
    }

    /// Record a real upstream transport error (NEVER call on downstream client cancellation).
    /// Fails over to the best healthy secondary route on 2 consecutive errors.
    pub async fn record_transport_error(&self, route_id: &str) {
        let switched = {
            let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
            let mut trigger_failover = false;
            if let Some(st) = guard.stats.get_mut(route_id) {
                st.consecutive_errors = st.consecutive_errors.saturating_add(1);
                st.better_streak = 0;
                if st.consecutive_errors >= FAILOVER_ERROR_THRESHOLD {
                    st.healthy = false;
                    if guard.active_route_id.as_deref() == Some(route_id) {
                        trigger_failover = true;
                    }
                }
            }
            if trigger_failover {
                let next_id = pick_best_healthy_excluding(&guard, Some(route_id));
                if let Some(nid) = next_id {
                    warn!(from = %route_id, to = %nid, "Failing over to secondary healthy route");
                    guard.active_route_id = Some(nid);
                    true
                } else {
                    false
                }
            } else {
                false
            }
        };
        if switched {
            self.ws_transport_pool.clear_all().await;
            self.prewarm_active_ws_tunnel();
        }
    }

    pub fn record_request_success(&self, route_id: &str) {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        if let Some(st) = guard.stats.get_mut(route_id) {
            st.consecutive_errors = 0;
            st.healthy = true;
        }
    }

    /// Update configuration (e.g. `route auto|proxy|direct`, `set-proxy`, or `reload` / `SIGHUP`).
    /// Preserves existing hot HTTP/2 pools & TLS session caches when routing topology is unchanged;
    /// rebuilds pools and clears prewarmed WS slots only when upstreams/proxy/route_mode changed.
    pub async fn reload_config(&self, mut new_cfg: EdgeConfig) -> anyhow::Result<bool> {
        let listen = new_cfg.validate_and_normalize()?;
        let provider = Arc::clone(&self.proxy_provider);
        let scutil = tokio::task::spawn_blocking(move || provider.query())
            .await
            .unwrap_or_default();

        let topology_changed = {
            let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
            guard.config.upstreams != new_cfg.upstreams
                || guard.config.route_mode != new_cfg.route_mode
                || guard.config.explicit_proxy != new_cfg.explicit_proxy
                || guard.config.proxy_discovery != new_cfg.proxy_discovery
                || guard.last_scutil != scutil
        };

        if !topology_changed {
            let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
            guard.config = new_cfg;
            guard.listen_addr = listen;
            return Ok(false);
        }

        let new_routes = build_routes(
            &new_cfg,
            listen,
            &self.tls_ctx,
            &self.env_snap,
            &scutil,
            self.pool_idle_timeout,
        )?;
        {
            let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
            guard.config = new_cfg;
            guard.listen_addr = listen;
            guard.last_scutil = scutil;
            guard.routes = new_routes;
            guard.stats = guard
                .routes
                .iter()
                .map(|r| (r.id.clone(), RouteStats { healthy: true, ..Default::default() }))
                .collect();
            guard.active_route_id = guard.routes.first().map(|r| r.id.clone());
        }
        self.clear_zstd_support();
        self.bump_topology_epoch();
        self.ws_transport_pool.clear_all().await;
        self.probe_all_once().await;
        Ok(true)
    }

    /// Rebuild all HTTP pools & clear WS prewarmed slots (e.g. after macOS sleep/wake or proxy change).
    pub async fn invalidate_pools_and_reprobe(&self) {
        let provider = Arc::clone(&self.proxy_provider);
        let scutil = tokio::task::spawn_blocking(move || provider.query())
            .await
            .unwrap_or_default();
        let rebuilt = {
            let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
            build_routes(
                &guard.config,
                guard.listen_addr,
                &self.tls_ctx,
                &self.env_snap,
                &scutil,
                self.pool_idle_timeout,
            )
        };
        if let Ok(new_routes) = rebuilt {
            let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
            let prev_active = guard.active_route_id.clone();
            guard.last_scutil = scutil;
            guard.routes = new_routes;
            let mut next_stats = HashMap::new();
            for r in &guard.routes {
                let st = guard
                    .stats
                    .get(&r.id)
                    .cloned()
                    .unwrap_or(RouteStats { healthy: true, ..Default::default() });
                next_stats.insert(r.id.clone(), st);
            }
            guard.stats = next_stats;
            if !prev_active
                .as_deref()
                .is_some_and(|aid| guard.routes.iter().any(|r| r.id == aid))
            {
                guard.active_route_id = guard.routes.first().map(|r| r.id.clone());
            }
        }
        // Egress public IP may have changed across Wi-Fi switch / sleep-wake -> invalidate `/models` cache!
        self.bump_topology_epoch();
        self.ws_transport_pool.clear_all().await;
        self.probe_all_once().await;
    }

    /// Probe all candidate routes concurrently (startup, `bench`, or sleep/wake recovery),
    /// then immediately pre-warm 1 clean WS TLS tunnel on the winning active route.
    pub async fn probe_all_once(&self) -> Vec<RouteStatusItem> {
        let routes: Vec<RouteHandle> = self
            .inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .routes
            .clone();
        self.probe_route_subset(&routes, true).await;
        self.prewarm_active_ws_tunnel();
        self.status_snapshot().2
    }

    /// Probe all candidate routes (active + standby) during active traffic window when >= 2 candidates exist,
    /// keeping the active route's `ewma_rtt_ms` fresh for accurate steady-state hysteresis switching
    /// while remaining completely silent on single-route configs (zero idle `/health` noise).
    pub async fn probe_standby_once(&self) {
        let targets: Vec<RouteHandle> = {
            let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
            if guard.routes.len() < 2 {
                return;
            }
            guard.routes.clone()
        };
        if !targets.is_empty() {
            self.probe_route_subset(&targets, false).await;
        }
    }

    async fn probe_route_subset(&self, targets: &[RouteHandle], allow_initial_pick: bool) {
        let mut futs = Vec::with_capacity(targets.len());
        let hop = self.instance_id.clone();
        for r in targets {
            let route = r.clone();
            let hop_id = hop.clone();
            futs.push(tokio::spawn(async move {
                let res = probe_single_route(&route, &hop_id).await;
                (route.id, res)
            }));
        }

        let mut results = Vec::with_capacity(futs.len());
        for f in futs {
            if let Ok(item) = f.await {
                results.push(item);
            }
        }

        let switched = {
            let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
            for (rid, res) in results {
                if let Some(st) = guard.stats.get_mut(&rid) {
                    match res {
                        Ok((rtt_ms, status, cf_pop)) => {
                            st.last_rtt_ms = Some(rtt_ms);
                            st.last_http_status = Some(status);
                            st.last_cf_pop = cf_pop;
                            if (200..500).contains(&status) {
                                st.healthy = true;
                                st.consecutive_errors = 0;
                                st.ewma_rtt_ms = Some(match st.ewma_rtt_ms {
                                    Some(prev) => EWMA_ALPHA * rtt_ms + (1.0 - EWMA_ALPHA) * prev,
                                    None => rtt_ms,
                                });
                            } else {
                                if allow_initial_pick && st.ewma_rtt_ms.is_none() {
                                    st.consecutive_errors = FAILOVER_ERROR_THRESHOLD;
                                    st.healthy = false;
                                } else {
                                    st.consecutive_errors = st.consecutive_errors.saturating_add(1);
                                    if st.consecutive_errors >= FAILOVER_ERROR_THRESHOLD {
                                        st.healthy = false;
                                    }
                                }
                            }
                        }
                        Err(_) => {
                            st.better_streak = 0;
                            if allow_initial_pick && st.ewma_rtt_ms.is_none() {
                                st.consecutive_errors = FAILOVER_ERROR_THRESHOLD;
                                st.healthy = false;
                            } else {
                                st.consecutive_errors = st.consecutive_errors.saturating_add(1);
                                if st.consecutive_errors >= FAILOVER_ERROR_THRESHOLD {
                                    st.healthy = false;
                                }
                            }
                        }
                    }
                }
            }
            apply_route_selection(&mut guard, allow_initial_pick)
        };

        if switched {
            self.ws_transport_pool.clear_all().await;
            self.prewarm_active_ws_tunnel();
        }
    }

    /// Background maintenance loop:
    /// - Every 5s: actively sweeps expired `WsTransportPool` slots (>30s TTL) and checks wall-vs-monotonic
    ///   clock jumps (>15s macOS sleep/wake -> invalidate pools & reprobe)
    /// - Every 30s: refreshes `scutil --proxy` and rebuilds pools if system proxy changed
    /// - Only when >= 2 routes exist AND within 15m active traffic window: probes standby routes at `probe_interval_secs`
    pub fn spawn_maintenance(self: &Arc<Self>, shutdown: CancellationToken) {
        let mgr = Arc::clone(self);
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(5));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let mut last_mono = Instant::now();
            let mut last_wall = SystemTime::now();
            let mut last_scutil_check = Instant::now();
            let mut last_standby_probe = Instant::now();

            loop {
                tokio::select! {
                    _ = shutdown.cancelled() => {
                        mgr.ws_transport_pool.clear_all().await;
                        break;
                    }
                    _ = ticker.tick() => {
                        let swept = mgr.ws_transport_pool.sweep_expired().await;
                        if swept > 0 {
                            debug!(swept, "Swept expired pre-warmed WS transport slots");
                        }

                        // Detect macOS sleep/wake wall-clock jump (> 15s skew vs monotonic clock)
                        let now_mono = Instant::now();
                        let now_wall = SystemTime::now();
                        let mono_delta = now_mono.saturating_duration_since(last_mono).as_secs() as i64;
                        let wall_delta = now_wall
                            .duration_since(last_wall)
                            .map(|d| d.as_secs() as i64)
                            .unwrap_or(mono_delta);
                        last_mono = now_mono;
                        last_wall = now_wall;
                        if (wall_delta - mono_delta).abs() > SLEEP_JUMP_THRESHOLD_SECS {
                            info!(wall_delta, mono_delta, "Detected macOS sleep/wake clock jump; invalidating pools");
                            mgr.invalidate_pools_and_reprobe().await;
                            last_scutil_check = Instant::now();
                            last_standby_probe = Instant::now();
                            continue;
                        }

                        if last_scutil_check.elapsed() >= Duration::from_secs(30) {
                            last_scutil_check = Instant::now();
                            let provider = Arc::clone(&mgr.proxy_provider);
                            let current = tokio::task::spawn_blocking(move || provider.query())
                                .await
                                .unwrap_or_default();
                            let changed = {
                                let guard = mgr.inner.read().unwrap_or_else(|e| e.into_inner());
                                guard.last_scutil != current
                            };
                            if changed {
                                info!("Detected macOS system proxy change; rebuilding route pools");
                                mgr.invalidate_pools_and_reprobe().await;
                                last_standby_probe = Instant::now();
                                continue;
                            }
                        }

                        let interval_secs = mgr.config_snapshot().probe_interval_secs;
                        if mgr.is_within_active_window()
                            && last_standby_probe.elapsed() >= Duration::from_secs(interval_secs)
                        {
                            last_standby_probe = Instant::now();
                            mgr.probe_standby_once().await;
                        }
                    }
                }
            }
        });
    }
}

fn apply_route_selection(guard: &mut RouterState, allow_initial_pick: bool) -> bool {
    let prev_active = guard.active_route_id.clone();

    // If current active route is unhealthy or has no EWMA yet during startup probe, pick best healthy immediately
    let active_unhealthy = prev_active
        .as_deref()
        .and_then(|aid| guard.stats.get(aid))
        .is_none_or(|st| !st.healthy || (allow_initial_pick && st.ewma_rtt_ms.is_none()));

    if active_unhealthy || allow_initial_pick && prev_active.is_none() {
        if let Some(best) = pick_best_healthy_excluding(guard, None)
            && prev_active.as_deref() != Some(best.as_str())
        {
            guard.active_route_id = Some(best);
            return true;
        }
        return false;
    }

    if guard.config.route_mode != RouteMode::Auto {
        return false;
    }

    let Some(ref aid) = prev_active else {
        return false;
    };
    let Some(active_ewma) = guard.stats.get(aid).and_then(|s| s.ewma_rtt_ms) else {
        return false;
    };

    if allow_initial_pick {
        // On explicit full probe (`bench` / startup), pick strictly fastest healthy route immediately
        if let Some(best) = pick_best_healthy_excluding(guard, None)
            && best != *aid
            && let Some(best_ewma) = guard.stats.get(&best).and_then(|s| s.ewma_rtt_ms)
            && best_ewma < active_ewma
        {
            guard.active_route_id = Some(best);
            return true;
        }
        return false;
    }

    // Steady-state hysteresis: candidate must beat active by >=20% AND >=40ms for 2 consecutive probes
    let mut switch_to: Option<String> = None;
    for r in &guard.routes {
        if r.id == *aid {
            continue;
        }
        if let Some(st) = guard.stats.get_mut(&r.id) {
            if let Some(cand_ewma) = st.ewma_rtt_ms
                && st.healthy
                && cand_ewma < active_ewma * SWITCH_RATIO_THRESHOLD
                && (active_ewma - cand_ewma) >= SWITCH_MIN_DELTA_MS
            {
                st.better_streak = st.better_streak.saturating_add(1);
                if st.better_streak >= SWITCH_REQUIRED_STREAK && switch_to.is_none() {
                    switch_to = Some(r.id.clone());
                }
            } else {
                st.better_streak = 0;
            }
        }
    }

    if let Some(target) = switch_to {
        for st in guard.stats.values_mut() {
            st.better_streak = 0;
        }
        info!(from = %aid, to = %target, "Switching active route after hysteresis threshold");
        guard.active_route_id = Some(target);
        return true;
    }
    false
}

fn pick_best_healthy_excluding(guard: &RouterState, exclude_id: Option<&str>) -> Option<String> {
    guard
        .routes
        .iter()
        .filter(|r| exclude_id != Some(r.id.as_str()))
        .filter_map(|r| {
            let st = guard.stats.get(&r.id)?;
            if !st.healthy {
                return None;
            }
            Some((r.id.clone(), st.ewma_rtt_ms.unwrap_or(10_000.0)))
        })
        .min_by(|a, b| a.1.total_cmp(&b.1))
        .map(|(id, _)| id)
}

async fn probe_single_route(
    route: &RouteHandle,
    hop_id: &str,
) -> anyhow::Result<(f64, u16, Option<String>)> {
    let url = format!("{}/health", route.upstream);
    let t0 = Instant::now();
    let resp = route
        .client
        .get(&url)
        .header(EDGE_LOOP_HEADER, hop_id)
        .timeout(PROBE_HTTP_TIMEOUT)
        .send()
        .await?;
    let rtt_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let status = resp.status().as_u16();
    let cf_pop = resp
        .headers()
        .get("cf-ray")
        .and_then(|v| v.to_str().ok())
        .and_then(parse_cf_pop);
    let _ = resp.bytes().await;
    Ok((rtt_ms, status, cf_pop))
}

pub fn parse_cf_pop(cf_ray: &str) -> Option<String> {
    let pop = cf_ray.trim().rsplit('-').next()?.trim().to_ascii_uppercase();
    if (2..=8).contains(&pop.len()) && pop.bytes().all(|b| b.is_ascii_alphanumeric()) {
        Some(pop)
    } else {
        None
    }
}

fn build_routes(
    config: &EdgeConfig,
    listen_addr: SocketAddr,
    tls_ctx: &SharedTlsContext,
    env_snap: &EnvProxySnapshot,
    scutil: &ScutilProxyState,
    pool_idle_timeout: Duration,
) -> anyhow::Result<Vec<RouteHandle>> {
    let mut routes = Vec::new();
    for upstream in &config.upstreams {
        let resolved_proxy: Option<ResolvedProxy> =
            resolve_upstream_proxy(upstream, config, env_snap, scutil, listen_addr);

        let add_proxy = matches!(config.route_mode, RouteMode::Auto | RouteMode::Proxy);
        let add_direct = matches!(config.route_mode, RouteMode::Auto | RouteMode::Direct);

        if add_proxy && let Some(ref rp) = resolved_proxy {
            let redacted = redact_proxy_url(&rp.url);
            let source_str = match rp.source {
                ProxySource::Explicit => "explicit",
                ProxySource::Env => "env",
                ProxySource::Scutil => "scutil",
            };
            // Route-isolated TLS session cache so Proxy vs Direct never share PSK tickets across exit IPs
            let route_tls = tls_ctx.clone_with_fresh_session_cache();
            let client = build_http_client(&route_tls, Some(&rp.url), pool_idle_timeout)?;
            routes.push(RouteHandle {
                id: format!("{upstream}|proxy:{redacted}"),
                upstream: upstream.clone(),
                kind: RouteKind::Proxy,
                proxy_url: Some(rp.url.clone()),
                proxy_redacted: Some(redacted),
                proxy_source: Some(source_str),
                tls_ctx: route_tls,
                client,
            });
        }

        // Fail-closed: `RouteMode::Proxy` MUST NOT silently fall back to Direct when no proxy is available.
        if add_direct {
            let route_tls = tls_ctx.clone_with_fresh_session_cache();
            let client = build_http_client(&route_tls, None, pool_idle_timeout)?;
            routes.push(RouteHandle {
                id: format!("{upstream}|direct"),
                upstream: upstream.clone(),
                kind: RouteKind::Direct,
                proxy_url: None,
                proxy_redacted: None,
                proxy_source: None,
                tls_ctx: route_tls,
                client,
            });
        }
    }
    Ok(routes)
}

fn build_http_client(
    tls_ctx: &SharedTlsContext,
    proxy_url: Option<&str>,
    pool_idle_timeout: Duration,
) -> anyhow::Result<reqwest::Client> {
    let mut builder = reqwest::Client::builder()
        .use_preconfigured_tls(tls_ctx.h2_client_config())
        .connect_timeout(H2_CONNECT_TIMEOUT)
        .tcp_nodelay(true)
        .pool_idle_timeout(pool_idle_timeout)
        .http2_adaptive_window(true)
        .http2_keep_alive_interval(Some(H2_KEEPALIVE_INTERVAL))
        .http2_keep_alive_timeout(H2_KEEPALIVE_TIMEOUT)
        .http2_keep_alive_while_idle(true)
        .redirect(reqwest::redirect::Policy::none());

    if let Some(p) = proxy_url {
        builder = builder.proxy(reqwest::Proxy::all(p)?);
    } else {
        builder = builder.no_proxy();
    }
    Ok(builder.build()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockProxyProvider(ScutilProxyState);
    impl SystemProxyProvider for MockProxyProvider {
        fn query(&self) -> ScutilProxyState {
            self.0.clone()
        }
    }

    #[tokio::test]
    async fn test_route_hysteresis_and_failover() {
        let cfg = EdgeConfig {
            upstreams: vec!["http://127.0.0.1:19991".into(), "http://127.0.0.1:19992".into()],
            ..Default::default()
        };
        let mgr = RouteManager::new(
            cfg,
            "127.0.0.1:18789".parse().unwrap(),
            SharedTlsContext::load_native().unwrap(),
            EnvProxySnapshot::default(),
            Arc::new(MockProxyProvider(ScutilProxyState::default())),
        )
        .unwrap();

        {
            let mut g = mgr.inner.write().unwrap();
            let id_a = g.routes[0].id.clone();
            let id_b = g.routes[1].id.clone();
            g.active_route_id = Some(id_a.clone());
            g.stats.get_mut(&id_a).unwrap().ewma_rtt_ms = Some(500.0);
            g.stats.get_mut(&id_b).unwrap().ewma_rtt_ms = Some(200.0);

            // First steady-state check builds streak to 1 -> must NOT switch yet
            assert!(!apply_route_selection(&mut g, false));
            assert_eq!(g.active_route_id.as_deref(), Some(id_a.as_str()));

            // Second consecutive check hits threshold -> switches to B
            assert!(apply_route_selection(&mut g, false));
            assert_eq!(g.active_route_id.as_deref(), Some(id_b.as_str()));
        }

        // 2 consecutive real transport errors trigger failover back to A
        let active_now = mgr.active_route().unwrap().id;
        mgr.record_transport_error(&active_now).await;
        assert_eq!(mgr.active_route().unwrap().id, active_now);
        mgr.record_transport_error(&active_now).await;
        assert_ne!(mgr.active_route().unwrap().id, active_now);
    }

    #[test]
    fn test_parse_cf_pop_and_zstd_state_machine() {
        assert_eq!(parse_cf_pop("a73010771982e350-nrt").as_deref(), Some("NRT"));
        assert_eq!(parse_cf_pop("bad-pop\x1b[31m"), None);

        let cfg = EdgeConfig::default();
        let mgr = RouteManager::new(
            cfg,
            "127.0.0.1:18789".parse().unwrap(),
            SharedTlsContext::load_native().unwrap(),
            EnvProxySnapshot::default(),
            Arc::new(MockProxyProvider(ScutilProxyState::default())),
        )
        .unwrap();
        assert_eq!(mgr.zstd_state("https://api.example"), ZstdSupport::Unknown);
        mgr.mark_zstd_confirmed("https://api.example");
        assert_eq!(mgr.zstd_state("https://api.example"), ZstdSupport::Confirmed);
        mgr.mark_zstd_unsupported("https://api.example");
        assert!(matches!(
            mgr.zstd_state("https://api.example"),
            ZstdSupport::Unsupported(_)
        ));
    }

    #[test]
    fn test_route_mode_proxy_fails_closed_without_direct_fallback() {
        let cfg = EdgeConfig {
            upstreams: vec!["https://api.example".into()],
            route_mode: RouteMode::Proxy,
            ..Default::default()
        };
        let mgr = RouteManager::new(
            cfg,
            "127.0.0.1:18789".parse().unwrap(),
            SharedTlsContext::load_native().unwrap(),
            EnvProxySnapshot::default(),
            Arc::new(MockProxyProvider(ScutilProxyState::default())),
        )
        .unwrap();
        assert!(
            mgr.active_route().is_none(),
            "RouteMode::Proxy without any available proxy must fail closed (no silent Direct fallback)"
        );
    }
}
