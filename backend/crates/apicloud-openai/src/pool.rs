use apicloud_core::config::TransportCooldownSettings;
use apicloud_core::domain::ProxySnapshot;
use apicloud_core::error::{AppError, AppResult, ErrorPhase};
use apicloud_core::validation::is_forbidden_outbound_ip;
use bytes::{Bytes, BytesMut};
use dashmap::DashMap;
use futures_util::StreamExt;
use std::collections::HashMap;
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

/// Delimited token matcher: requires a non-alphanumeric ASCII left boundary (or start-of-string),
/// and when `token` ends with an ASCII alphanumeric byte (e.g. `"stream error"`), also requires a
/// non-alphanumeric ASCII right boundary (or end-of-string). Prevents false positives such as
/// `"upstream error"`, `"downstream error"`, `"stream errorcode"`, or `"oauth2"`.
fn contains_delimited_h2_token(lower: &str, token: &str) -> bool {
    let Some(first_ch) = token.chars().next() else {
        return false;
    };
    let step = first_ch.len_utf8();
    let bytes = lower.as_bytes();
    let check_right = token.as_bytes().last().is_some_and(u8::is_ascii_alphanumeric);
    let mut start = 0usize;
    while let Some(rel) = lower[start..].find(token) {
        let idx = start + rel;
        let end = idx + token.len();
        let left_ok = idx == 0 || !bytes[idx - 1].is_ascii_alphanumeric();
        let right_ok = !check_right || end == bytes.len() || !bytes[end].is_ascii_alphanumeric();
        if left_ok && right_ok {
            return true;
        }
        start = idx + step;
    }
    false
}

/// Strict HTTP/2 protocol error detector shared across gateway data plane, OAuth, and WHAM calls.
/// Excludes generic TCP resets, timeouts, DNS/refused/canceled errors, and non-delimited substrings.
pub fn is_h2_protocol_error_message(err_str: &str) -> bool {
    let lower = err_str.to_ascii_lowercase();
    let has_hard_h2_proto = [
        "goaway",
        "rst_stream",
        "refused_stream",
        "protocol_error",
        "protocol error",
        "frame_size_error",
        "frame too large",
    ]
    .iter()
    .any(|kw| lower.contains(kw));
    if has_hard_h2_proto {
        return true;
    }
    if [
        "timed out",
        "timeout",
        "connection refused",
        "dns",
        "canceled",
        "cancelled",
    ]
    .iter()
    .any(|excl| lower.contains(excl))
    {
        return false;
    }
    lower.contains("http2")
        || lower.contains("http/2")
        || contains_delimited_h2_token(&lower, "stream error")
        || lower.contains("alpn")
        || contains_delimited_h2_token(&lower, "h2:")
        || contains_delimited_h2_token(&lower, "h2 ")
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
    last_error_at: Option<Instant>,
    fallback_until: Option<Instant>,
}

const DNS_CACHE_TTL: Duration = Duration::from_secs(30);
const DNS_CACHE_MAX_ENTRIES: usize = 256;

/// Runtime DNS resolver that rejects any loopback/private/link-local/metadata/reserved IP
/// on every outbound dial, eliminating DNS rebinding TOCTOU for both proxies and custom `base_url` (R2-007).
/// Maintains a bounded short-TTL cache for validated public addresses to avoid repeated blocking
/// DNS lookups on every reconnect while re-checking `is_forbidden_outbound_ip` on every return.
#[derive(Debug, Default)]
pub struct SsrfSafeDnsResolver {
    cache: Arc<DashMap<String, (Instant, Vec<SocketAddr>)>>,
}

impl SsrfSafeDnsResolver {
    fn get_cached_safe_addrs(&self, host_key: &str, now: Instant) -> Option<Vec<SocketAddr>> {
        let stale_or_unsafe = {
            let entry = self.cache.get(host_key)?;
            let (cached_at, addrs) = entry.value();
            if now.saturating_duration_since(*cached_at) < DNS_CACHE_TTL
                && !addrs.is_empty()
                && !addrs.iter().any(|a| is_forbidden_outbound_ip(a.ip()))
            {
                return Some(addrs.clone());
            }
            true
        };
        if stale_or_unsafe {
            // Atomic predicate eviction prevents deleting a fresh entry inserted concurrently (TOCTOU-safe).
            self.cache.remove_if(host_key, |_, (ts, addrs)| {
                now.saturating_duration_since(*ts) >= DNS_CACHE_TTL
                    || addrs.is_empty()
                    || addrs.iter().any(|a| is_forbidden_outbound_ip(a.ip()))
            });
        }
        None
    }

    fn insert_cached_safe_addrs(&self, host_key: String, addrs: Vec<SocketAddr>, now: Instant) {
        if addrs.is_empty() || addrs.iter().any(|a| is_forbidden_outbound_ip(a.ip())) {
            return;
        }
        if !self.cache.contains_key(&host_key) && self.cache.len() >= DNS_CACHE_MAX_ENTRIES {
            self.cache
                .retain(|_, (ts, _)| now.saturating_duration_since(*ts) < DNS_CACHE_TTL);
            if self.cache.len() >= DNS_CACHE_MAX_ENTRIES
                && let Some(oldest) = self
                    .cache
                    .iter()
                    .min_by_key(|e| e.value().0)
                    .map(|e| e.key().clone())
            {
                self.cache.remove(&oldest);
            }
        }
        self.cache.insert(host_key, (now, addrs));
    }
}

impl Resolve for SsrfSafeDnsResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_string();
        let host_key = host.to_ascii_lowercase();
        let cache = self.cache.clone();
        let cached = self.get_cached_safe_addrs(&host_key, Instant::now());
        Box::pin(async move {
            if let Some(safe_addrs) = cached {
                let iter: Addrs = Box::new(safe_addrs.into_iter());
                return Ok(iter);
            }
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
                if is_forbidden_outbound_ip(addr.ip()) {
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
            let resolver_view = SsrfSafeDnsResolver { cache };
            resolver_view.insert_cached_safe_addrs(host_key, safe_addrs.clone(), Instant::now());
            let iter: Addrs = Box::new(safe_addrs.into_iter());
            Ok(iter)
        })
    }
}

/// Redact any embedded `user:pass@` authority credentials inside URLs within transport error strings.
pub fn redact_transport_error_for_log(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(scheme_sep) = rest.find("://") {
        let after_scheme = scheme_sep + 3;
        out.push_str(&rest[..after_scheme]);
        rest = &rest[after_scheme..];
        let authority_end = rest
            .find(|c: char| {
                c.is_ascii_whitespace()
                    || matches!(c, '/' | '?' | '#' | '"' | '\'' | ',' | ')' | ']')
            })
            .unwrap_or(rest.len());
        let authority = &rest[..authority_end];
        if let Some(at_pos) = authority.rfind('@') {
            out.push_str("<redacted>");
            out.push_str(&authority[at_pos..]);
        } else {
            out.push_str(authority);
        }
        rest = &rest[authority_end..];
    }
    out.push_str(rest);
    out
}

fn join_error_source_chain(err: &(dyn std::error::Error + 'static)) -> String {
    let mut chain = err.to_string();
    let mut cur = err.source();
    while let Some(src) = cur {
        chain.push_str(": ");
        chain.push_str(&src.to_string());
        cur = src.source();
    }
    chain
}

/// Format an error and its full `.source()` chain joined by `": "`, truncated char-safely to 400 chars.
pub fn format_error_source_chain(err: &(dyn std::error::Error + 'static)) -> String {
    let chain = join_error_source_chain(err);
    if chain.chars().count() > 400 {
        chain.chars().take(400).collect()
    } else {
        chain
    }
}

/// Format an error and its full `.source()` chain, redacting URL credentials BEFORE truncating
/// to 400 chars so a `user:pass@host` spanning the 400-char boundary can never leak plaintext secrets.
pub fn format_redacted_error_source_chain(err: &(dyn std::error::Error + 'static)) -> String {
    let redacted = redact_transport_error_for_log(&join_error_source_chain(err));
    if redacted.chars().count() > 400 {
        redacted.chars().take(400).collect()
    } else {
        redacted
    }
}

const INFRA_COOKIE_DEFAULT_TTL: Duration = Duration::from_secs(1800);
const INFRA_COOKIE_MAX_TTL_SECS: i64 = 1800;
const INFRA_COOKIE_MAX_VALUE_BYTES: usize = 8192;
const INFRA_COOKIE_MAX_PER_KEY: usize = 16;
const INFRA_COOKIE_MAX_TOTAL: usize = 4096;
const ROUTING_AFFINITY_DEFAULT_TTL: Duration = Duration::from_secs(900);
const ROUTING_AFFINITY_MAX_TTL_SECS: i64 = 900;
const ROUTING_AFFINITY_MAX_PER_KEY: usize = 4;
const ROUTING_AFFINITY_MAX_TOTAL: usize = 4096;

#[derive(Debug, Clone)]
struct StoredInfraCookie {
    value: String,
    expires_at: Instant,
}

/// Load-balancer routing affinity cookies that must be isolated per `(account, proxy, path, scope)`
/// when an affinity scope is supplied (aligning with `codex-rs` `ChatGptRoutingAffinity`).
pub fn is_routing_affinity_cookie_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    matches!(lower.as_str(), "__oailb" | "__cflb")
}

/// Normalize a trusted URL into its routing-affinity path bucket (stripping scheme, host, port,
/// query, fragment, and trailing `/`) so HTTP and WS calls to `/responses` share routing affinity,
/// `/models` stays isolated from `/responses`, and WHAM control-plane endpoints stay grouped
/// within their own `"__wham__"` scope.
pub fn normalized_cookie_url_path(url: &str) -> String {
    let Ok(parsed) = url::Url::parse(url) else {
        return "/".to_string();
    };
    let lower = parsed.path().trim_end_matches('/').to_ascii_lowercase();
    if lower.is_empty() {
        "/".to_string()
    } else if lower.contains("/responses") {
        "/responses".to_string()
    } else if lower.contains("/models") {
        "/models".to_string()
    } else if lower.contains("/wham") || lower.contains("/subscriptions") {
        "/wham".to_string()
    } else {
        lower
    }
}

fn hash_affinity_scope(scope: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    scope.hash(&mut hasher);
    hasher.finish()
}

/// Strictly allow only Cloudflare / ChatGPT load-balancer infrastructure cookies (ASCII case-insensitive).
/// Never stores auth/session/identity cookies.
pub fn is_allowed_chatgpt_infra_cookie_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "__cf_bm"
            | "__cflb"
            | "__cfruid"
            | "__cfseq"
            | "__cfwaitingroom"
            | "__oailb"
            | "_cfuvid"
            | "cf_clearance"
            | "cf_ob_info"
            | "cf_use_ob"
    ) || lower.starts_with("cf_chl_")
}

/// Allow storing/replaying infra cookies only for `chatgpt.com` (`*.chatgpt.com`), `chat.openai.com`
/// over `https`/`wss`, or strict loopback IP literals (`127.0.0.1` / `[::1]`) for local tests.
pub fn is_trusted_chatgpt_cookie_url(url: &str) -> bool {
    let Ok(parsed) = url::Url::parse(url) else {
        return false;
    };
    let scheme = parsed.scheme();
    if !matches!(scheme, "http" | "https" | "ws" | "wss") {
        return false;
    }
    match parsed.host() {
        Some(url::Host::Ipv4(ip)) => ip == std::net::Ipv4Addr::LOCALHOST,
        Some(url::Host::Ipv6(ip)) => ip == std::net::Ipv6Addr::LOCALHOST,
        Some(url::Host::Domain(host)) => {
            if !matches!(scheme, "https" | "wss") {
                return false;
            }
            let hl = host.to_ascii_lowercase();
            hl == "chatgpt.com"
                || (hl.ends_with(".chatgpt.com") && hl.len() > ".chatgpt.com".len())
                || hl == "chat.openai.com"
        }
        None => false,
    }
}

fn parse_cookie_expires_datetime(raw: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    let trimmed = raw.trim();
    if let Ok(dt) = chrono::DateTime::parse_from_rfc2822(trimmed) {
        return Some(dt.with_timezone(&chrono::Utc));
    }
    for fmt in [
        "%a, %d %b %Y %H:%M:%S GMT",
        "%a, %d-%b-%Y %H:%M:%S GMT",
        "%A, %d-%b-%y %H:%M:%S GMT",
    ] {
        if let Ok(ndt) = chrono::NaiveDateTime::parse_from_str(trimmed, fmt) {
            return Some(ndt.and_utc());
        }
    }
    None
}

type RoutingAffinityKey = (i64, Option<i64>, String, u64);

/// Strictly account+proxy+mode isolated HTTP/2 + WebSocket connection pool.
pub struct UpstreamClientPool {
    clients: DashMap<PoolKey, Arc<PooledClient>>,
    h2_fallbacks: DashMap<i64, H2FallbackState>,
    infra_cookies: DashMap<(i64, Option<i64>), HashMap<String, StoredInfraCookie>>,
    routing_affinity_cookies: DashMap<RoutingAffinityKey, HashMap<String, StoredInfraCookie>>,
    dns_resolver: Arc<SsrfSafeDnsResolver>,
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
            infra_cookies: DashMap::new(),
            routing_affinity_cookies: DashMap::new(),
            dns_resolver: Arc::new(SsrfSafeDnsResolver::default()),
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
                self.prune_expired_infra_cookies(now_inst);
                self.dns_resolver
                    .cache
                    .retain(|_, (ts, _)| now_inst.saturating_duration_since(*ts) < DNS_CACHE_TTL);
            }
        })
    }

    fn prune_expired_infra_cookies(&self, now: Instant) {
        self.infra_cookies.retain(|_, bucket| {
            bucket.retain(|_, c| c.expires_at > now);
            !bucket.is_empty()
        });
        self.routing_affinity_cookies.retain(|_, bucket| {
            bucket.retain(|_, c| c.expires_at > now);
            !bucket.is_empty()
        });
    }

    fn enforce_global_routing_affinity_cap(&self, now: Instant) {
        let mut total: usize = self
            .routing_affinity_cookies
            .iter()
            .map(|r| r.value().len())
            .sum();
        if total <= ROUTING_AFFINITY_MAX_TOTAL {
            return;
        }
        self.routing_affinity_cookies.retain(|_, bucket| {
            bucket.retain(|_, c| c.expires_at > now);
            !bucket.is_empty()
        });
        total = self
            .routing_affinity_cookies
            .iter()
            .map(|r| r.value().len())
            .sum();
        if total <= ROUTING_AFFINITY_MAX_TOTAL {
            return;
        }
        let excess = total - ROUTING_AFFINITY_MAX_TOTAL;
        let mut candidates: Vec<(RoutingAffinityKey, String, Instant)> = Vec::with_capacity(total);
        for entry in self.routing_affinity_cookies.iter() {
            let key = entry.key().clone();
            for (name, c) in entry.value() {
                candidates.push((key.clone(), name.clone(), c.expires_at));
            }
        }
        candidates.sort_unstable_by_key(|(_, _, exp)| *exp);
        for (key, name, _) in candidates.into_iter().take(excess) {
            let mut remove_bucket = false;
            if let Some(mut bucket) = self.routing_affinity_cookies.get_mut(&key) {
                bucket.remove(&name);
                remove_bucket = bucket.is_empty();
            }
            if remove_bucket {
                self.routing_affinity_cookies
                    .remove_if(&key, |_, m| m.is_empty());
            }
        }
    }

    fn enforce_global_infra_cookie_cap(&self, now: Instant) {
        let mut total: usize = self.infra_cookies.iter().map(|r| r.value().len()).sum();
        if total <= INFRA_COOKIE_MAX_TOTAL {
            return;
        }
        self.prune_expired_infra_cookies(now);
        total = self.infra_cookies.iter().map(|r| r.value().len()).sum();
        if total <= INFRA_COOKIE_MAX_TOTAL {
            return;
        }
        let excess = total - INFRA_COOKIE_MAX_TOTAL;
        let mut candidates: Vec<((i64, Option<i64>), String, Instant)> = Vec::with_capacity(total);
        for entry in self.infra_cookies.iter() {
            let key = *entry.key();
            for (name, c) in entry.value() {
                candidates.push((key, name.clone(), c.expires_at));
            }
        }
        candidates.sort_unstable_by_key(|(_, _, exp)| *exp);
        for (key, name, _) in candidates.into_iter().take(excess) {
            let mut remove_bucket = false;
            if let Some(mut bucket) = self.infra_cookies.get_mut(&key) {
                bucket.remove(&name);
                remove_bucket = bucket.is_empty();
            }
            if remove_bucket {
                self.infra_cookies.remove_if(&key, |_, m| m.is_empty());
            }
        }
    }

    /// Store allowlisted Cloudflare/ChatGPT infra cookies scoped strictly to `(account_id, proxy_id)`.
    pub fn record_infra_cookies_from_response(
        &self,
        account_id: i64,
        proxy_id: Option<i64>,
        url: &str,
        headers: &http::HeaderMap,
    ) {
        self.record_infra_cookies_from_response_with_affinity(
            account_id, proxy_id, url, headers, None,
        );
    }

    /// Store allowlisted Cloudflare/ChatGPT infra cookies, isolating LB routing cookies (`__oailb` /
    /// `__cflb`) into `(account_id, proxy_id, normalized_url_path, scope_hash)` when `affinity_scope`
    /// is provided so sibling users sharing an account never overwrite each other's routing affinity.
    pub fn record_infra_cookies_from_response_with_affinity(
        &self,
        account_id: i64,
        proxy_id: Option<i64>,
        url: &str,
        headers: &http::HeaderMap,
        affinity_scope: Option<&str>,
    ) {
        if !is_trusted_chatgpt_cookie_url(url) {
            return;
        }
        let now = Instant::now();
        let now_utc = chrono::Utc::now();
        let bucket_key = (account_id, proxy_id);
        let scoped_key = affinity_scope
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|scope| {
                (
                    account_id,
                    proxy_id,
                    normalized_cookie_url_path(url),
                    hash_affinity_scope(scope),
                )
            });
        let mut inserted_infra = false;
        let mut inserted_affinity = false;

        for val in headers.get_all(http::header::SET_COOKIE) {
            let Ok(raw) = val.to_str() else {
                continue;
            };
            if raw.bytes().any(|b| matches!(b, b'\r' | b'\n' | 0)) {
                continue;
            }
            let mut parts = raw.split(';');
            let Some(first) = parts.next() else {
                continue;
            };
            let Some((raw_name, raw_val)) = first.split_once('=') else {
                continue;
            };
            let name_trimmed = raw_name.trim();
            if !is_allowed_chatgpt_infra_cookie_name(name_trimmed) {
                continue;
            }
            let value = raw_val.trim();
            if value.len() > INFRA_COOKIE_MAX_VALUE_BYTES
                || value
                    .bytes()
                    .any(|b| matches!(b, b'\r' | b'\n' | b';' | b'\t' | 0))
            {
                continue;
            }

            let mut max_age: Option<i64> = None;
            let mut expires: Option<chrono::DateTime<chrono::Utc>> = None;
            for attr in parts {
                let attr = attr.trim();
                if let Some((ak, av)) = attr.split_once('=') {
                    let ak_lower = ak.trim().to_ascii_lowercase();
                    if ak_lower == "max-age" {
                        if let Ok(secs) = av.trim().parse::<i64>() {
                            max_age = Some(secs);
                        }
                    } else if ak_lower == "expires" {
                        expires = parse_cookie_expires_datetime(av);
                    }
                }
            }

            let cookie_name = name_trimmed.to_ascii_lowercase();
            let is_routing_cookie = is_routing_affinity_cookie_name(&cookie_name);
            let (default_ttl, max_ttl_secs) = if is_routing_cookie && scoped_key.is_some() {
                (ROUTING_AFFINITY_DEFAULT_TTL, ROUTING_AFFINITY_MAX_TTL_SECS)
            } else {
                (INFRA_COOKIE_DEFAULT_TTL, INFRA_COOKIE_MAX_TTL_SECS)
            };

            let ttl_opt: Option<Duration> = if value.is_empty() {
                None
            } else if let Some(ma) = max_age {
                if ma <= 0 {
                    None
                } else {
                    Some(Duration::from_secs(ma.min(max_ttl_secs) as u64))
                }
            } else if let Some(exp_dt) = expires {
                let delta = exp_dt.signed_duration_since(now_utc).num_seconds();
                if delta <= 0 {
                    None
                } else {
                    Some(Duration::from_secs(delta.min(max_ttl_secs) as u64))
                }
            } else {
                Some(default_ttl)
            };

            if is_routing_cookie && let Some(ref skey) = scoped_key {
                let Some(ttl) = ttl_opt else {
                    let mut remove_bucket = false;
                    if let Some(mut bucket) = self.routing_affinity_cookies.get_mut(skey) {
                        bucket.remove(&cookie_name);
                        remove_bucket = bucket.is_empty();
                    }
                    if remove_bucket {
                        self.routing_affinity_cookies
                            .remove_if(skey, |_, m| m.is_empty());
                    }
                    continue;
                };
                {
                    let mut bucket = self
                        .routing_affinity_cookies
                        .entry(skey.clone())
                        .or_default();
                    bucket.retain(|_, c| c.expires_at > now);
                    if !bucket.contains_key(&cookie_name)
                        && bucket.len() >= ROUTING_AFFINITY_MAX_PER_KEY
                        && let Some(oldest_key) = bucket
                            .iter()
                            .min_by_key(|(_, c)| c.expires_at)
                            .map(|(k, _)| k.clone())
                    {
                        bucket.remove(&oldest_key);
                    }
                    bucket.insert(
                        cookie_name,
                        StoredInfraCookie {
                            value: value.to_string(),
                            expires_at: now + ttl,
                        },
                    );
                }
                inserted_affinity = true;
                continue;
            }

            let Some(ttl) = ttl_opt else {
                let mut remove_bucket = false;
                if let Some(mut bucket) = self.infra_cookies.get_mut(&bucket_key) {
                    bucket.remove(&cookie_name);
                    remove_bucket = bucket.is_empty();
                }
                if remove_bucket {
                    self.infra_cookies.remove_if(&bucket_key, |_, m| m.is_empty());
                }
                continue;
            };

            {
                let mut bucket = self.infra_cookies.entry(bucket_key).or_default();
                bucket.retain(|_, c| c.expires_at > now);
                if !bucket.contains_key(&cookie_name) && bucket.len() >= INFRA_COOKIE_MAX_PER_KEY
                    && let Some(oldest_key) = bucket
                        .iter()
                        .min_by_key(|(_, c)| c.expires_at)
                        .map(|(k, _)| k.clone())
                {
                    bucket.remove(&oldest_key);
                }
                bucket.insert(
                    cookie_name,
                    StoredInfraCookie {
                        value: value.to_string(),
                        expires_at: now + ttl,
                    },
                );
            }
            inserted_infra = true;
        }

        if inserted_infra {
            self.enforce_global_infra_cookie_cap(now);
        }
        if inserted_affinity {
            self.enforce_global_routing_affinity_cap(now);
        }
    }

    /// Build a deterministic `Cookie` header from non-expired infra cookies for `(account_id, proxy_id)`
    /// if `url` is a trusted ChatGPT/loopback endpoint.
    pub fn infra_cookie_header_for_request(
        &self,
        account_id: i64,
        proxy_id: Option<i64>,
        url: &str,
    ) -> Option<String> {
        self.infra_cookie_header_for_request_with_affinity(account_id, proxy_id, url, None)
    }

    /// Build a deterministic `Cookie` header combining account-scoped WAF cookies with
    /// `(account_id, proxy_id, normalized_url_path, scope_hash)`-scoped routing affinity cookies.
    pub fn infra_cookie_header_for_request_with_affinity(
        &self,
        account_id: i64,
        proxy_id: Option<i64>,
        url: &str,
        affinity_scope: Option<&str>,
    ) -> Option<String> {
        if !is_trusted_chatgpt_cookie_url(url) {
            return None;
        }
        let now = Instant::now();
        let bucket_key = (account_id, proxy_id);
        let mut merged: HashMap<String, String> = HashMap::new();

        let mut infra_empty = false;
        if let Some(mut bucket) = self.infra_cookies.get_mut(&bucket_key) {
            bucket.retain(|_, c| c.expires_at > now);
            if bucket.is_empty() {
                infra_empty = true;
            } else {
                for (k, v) in bucket.iter() {
                    merged.insert(k.clone(), v.value.clone());
                }
            }
        }
        if infra_empty {
            self.infra_cookies.remove_if(&bucket_key, |_, m| m.is_empty());
        }

        if let Some(scope) = affinity_scope.map(str::trim).filter(|s| !s.is_empty()) {
            let skey = (
                account_id,
                proxy_id,
                normalized_cookie_url_path(url),
                hash_affinity_scope(scope),
            );
            let mut scoped_empty = false;
            if let Some(mut bucket) = self.routing_affinity_cookies.get_mut(&skey) {
                bucket.retain(|_, c| c.expires_at > now);
                if bucket.is_empty() {
                    scoped_empty = true;
                } else {
                    for (k, v) in bucket.iter() {
                        merged.insert(k.clone(), v.value.clone());
                    }
                }
            }
            if scoped_empty {
                self.routing_affinity_cookies
                    .remove_if(&skey, |_, m| m.is_empty());
            }
        }

        if merged.is_empty() {
            return None;
        }
        let mut pairs: Vec<(&str, &str)> = merged
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        pairs.sort_unstable_by(|a, b| a.0.cmp(b.0));
        let mut out = String::new();
        for (idx, (k, v)) in pairs.into_iter().enumerate() {
            if idx > 0 {
                out.push_str("; ");
            }
            out.push_str(k);
            out.push('=');
            out.push_str(v);
        }
        Some(out)
    }

    /// Evict all pooled clients and infra cookies for an account (e.g., immediately after `proxy_id` changes).
    pub fn evict_account(&self, account_id: i64) {
        self.clients.retain(|k, _| k.account_id != account_id);
        self.infra_cookies.retain(|(aid, _), _| *aid != account_id);
        self.routing_affinity_cookies
            .retain(|(aid, _, _, _), _| *aid != account_id);
    }

    /// Evict pooled clients and infra cookies matching both `account_id` and `proxy_id`, leaving other
    /// accounts and other proxies bound to the same account intact.
    pub fn evict_account_for_proxy(&self, account_id: i64, proxy_id: Option<i64>) {
        self.clients
            .retain(|k, _| !(k.account_id == account_id && k.proxy_id == proxy_id));
        self.infra_cookies.remove(&(account_id, proxy_id));
        self.routing_affinity_cookies
            .retain(|(aid, pid, _, _), _| !(*aid == account_id && *pid == proxy_id));
    }

    /// Evict all pooled clients and infra cookies using a specific proxy (e.g., immediately after proxy config/password changes).
    pub fn evict_proxy(&self, proxy_id: i64) {
        self.clients.retain(|k, _| k.proxy_id != Some(proxy_id));
        self.infra_cookies.retain(|(_, pid), _| *pid != Some(proxy_id));
        self.routing_affinity_cookies
            .retain(|(_, pid, _, _), _| *pid != Some(proxy_id));
        self.h2_fallbacks.remove(&proxy_id);
    }

    /// Record an HTTP/2 stream/protocol error on a proxy; trips H2 -> H1 fallback if threshold met.
    pub fn record_proxy_h2_error(&self, proxy_id: i64, cfg: &TransportCooldownSettings) {
        self.record_proxy_h2_error_at(proxy_id, cfg, Instant::now());
    }

    /// Inspect an error message and, if `proxy_id` is `Some` and the message matches a strict
    /// HTTP/2 protocol failure, record it against `proxy_id` (using `transport_cfg` or defaults).
    pub fn record_proxy_h2_error_if_detected(
        &self,
        proxy_id: Option<i64>,
        err_msg: &str,
        transport_cfg: Option<&TransportCooldownSettings>,
    ) -> bool {
        let Some(pid) = proxy_id else {
            return false;
        };
        if !is_h2_protocol_error_message(err_msg) {
            return false;
        }
        let defaults;
        let cfg = match transport_cfg {
            Some(c) => c,
            None => {
                defaults = TransportCooldownSettings::default();
                &defaults
            }
        };
        self.record_proxy_h2_error(pid, cfg);
        true
    }

    /// Inspect an `std::error::Error` and its full `.source()` chain for strict HTTP/2 protocol
    /// failures, recording the proxy H2 error when detected.
    pub fn record_proxy_h2_transport_error(
        &self,
        proxy_id: Option<i64>,
        err: &(dyn std::error::Error + 'static),
        transport_cfg: Option<&TransportCooldownSettings>,
    ) -> bool {
        let Some(pid) = proxy_id else {
            return false;
        };
        let chain = join_error_source_chain(err);
        self.record_proxy_h2_error_if_detected(Some(pid), &chain, transport_cfg)
    }

    /// Unified transport error handler for all upstream HTTP/WS/OAuth send & stream-read failures:
    /// 1. detects H2 protocol errors across the full `.source()` chain and updates proxy cooldown;
    /// 2. evicts only the affected `(account_id, proxy_id)` pooled client without touching siblings;
    /// 3. returns `(h2_recorded, redacted_truncated_error_chain)` with redaction run BEFORE truncation.
    pub fn handle_transport_error(
        &self,
        account_id: i64,
        proxy_id: Option<i64>,
        err: &(dyn std::error::Error + 'static),
        transport_cfg: Option<&TransportCooldownSettings>,
    ) -> (bool, String) {
        self.handle_transport_error_with_options(account_id, proxy_id, err, transport_cfg, true)
    }

    /// Variant of `handle_transport_error` allowing speculative pre-dials (`record_h2 = false`) to
    /// obtain a redacted error chain WITHOUT polluting proxy H2 downgrade counters or evicting
    /// active sibling HTTP clients before a real turn is dispatched.
    pub fn handle_transport_error_with_options(
        &self,
        account_id: i64,
        proxy_id: Option<i64>,
        err: &(dyn std::error::Error + 'static),
        transport_cfg: Option<&TransportCooldownSettings>,
        record_h2: bool,
    ) -> (bool, String) {
        let h2_recorded = if record_h2 {
            self.record_proxy_h2_transport_error(proxy_id, err, transport_cfg)
        } else {
            false
        };
        if record_h2 {
            self.evict_account_for_proxy(account_id, proxy_id);
        }
        let safe_err = format_redacted_error_source_chain(err);
        (h2_recorded, safe_err)
    }

    pub(crate) fn record_proxy_h2_error_at(
        &self,
        proxy_id: i64,
        cfg: &TransportCooldownSettings,
        now: Instant,
    ) {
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
                    last_error_at: None,
                    fallback_until: None,
                });
            // Ignore late/concurrent H2 errors while the proxy is already in active H1 fallback
            // so fallback TTL is never repeatedly extended or jittered.
            if entry.fallback_until.is_some_and(|until| now < until) {
                return;
            }
            if entry.errors == 0 || now.saturating_duration_since(entry.window_start) > window {
                entry.window_start = now;
                entry.errors = 0;
                entry.last_error_at = None;
            }
            // Collapse concurrent same-source H2 error bursts within 3s into a single event
            // so one transient H2 drop across N in-flight requests never trips fallback immediately.
            if entry.errors > 0
                && entry
                    .last_error_at
                    .is_some_and(|prev| now.saturating_duration_since(prev) < Duration::from_secs(3))
            {
                return;
            }
            entry.errors = entry.errors.saturating_add(1);
            entry.last_error_at = Some(now);
            if entry.errors >= threshold {
                if let Some(until) = now.checked_add(ttl) {
                    entry.fallback_until = Some(until);
                }
                // Reset counter & window immediately upon tripping so `ttl < window` recovery
                // requires a fresh `threshold` errors instead of re-tripping on the first error.
                entry.errors = 0;
                entry.window_start = now;
                entry.last_error_at = None;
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

    /// Returns remaining HTTP/1.1 fallback seconds for `proxy_id`, or `None` when not in fallback.
    pub fn proxy_h1_fallback_remaining_secs(&self, proxy_id: i64) -> Option<u64> {
        self.proxy_h1_fallback_remaining_secs_at(proxy_id, Instant::now())
    }

    pub(crate) fn proxy_h1_fallback_remaining_secs_at(
        &self,
        proxy_id: i64,
        now: Instant,
    ) -> Option<u64> {
        let st = self.h2_fallbacks.get(&proxy_id)?;
        let until = st.fallback_until?;
        let rem = until.checked_duration_since(now)?;
        if rem.is_zero() {
            return None;
        }
        let secs = rem.as_secs() + u64::from(rem.subsec_nanos() > 0);
        Some(secs.max(1))
    }

    fn is_proxy_in_h1_fallback(&self, proxy_id: Option<i64>) -> bool {
        proxy_id
            .and_then(|pid| self.proxy_h1_fallback_remaining_secs(pid))
            .is_some()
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

        let client = build_wreq_client(key.mode, proxy, self.dns_resolver.clone())?;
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
    dns_resolver: Arc<SsrfSafeDnsResolver>,
) -> AppResult<Client> {
    let mut builder = Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(Duration::from_secs(300))
        .pool_idle_timeout(Duration::from_secs(300))
        .pool_max_idle_per_host(32)
        .tcp_nodelay(true)
        .tcp_keepalive(Duration::from_secs(30))
        .tcp_keepalive_interval(Duration::from_secs(15))
        .tcp_keepalive_retries(4)
        // R2-007: Disable 3xx auto-redirects globally and enforce runtime SSRF-safe DNS resolution.
        .redirect(redirect::Policy::none())
        .dns_resolver(dns_resolver);

    match mode {
        UpstreamProtocolMode::OAuthFirefoxH2 => {
            let mut emu = Emulation::Firefox136.into_emulation();
            if let Some(h2) = emu.http2_options.as_mut() {
                h2.keep_alive_interval = Some(Duration::from_secs(30));
                h2.keep_alive_timeout = Duration::from_secs(20);
                h2.keep_alive_while_idle = true;
            } else {
                emu.http2_options = Some(
                    Http2Options::builder()
                        .keep_alive_interval(Duration::from_secs(30))
                        .keep_alive_timeout(Duration::from_secs(20))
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
                .keep_alive_interval(Duration::from_secs(30))
                .keep_alive_timeout(Duration::from_secs(20))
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
    read_response_bytes_bounded_inner(resp, max_bytes, timeout, None).await
}

/// Variant of `read_response_bytes_bounded` that reports mid-body transport errors (e.g., H2
/// `GOAWAY`/`RST_STREAM` during DATA frames) to `UpstreamClientPool::handle_transport_error`.
pub async fn read_response_bytes_bounded_tracked(
    resp: wreq::Response,
    max_bytes: usize,
    timeout: Duration,
    pool: &UpstreamClientPool,
    account_id: i64,
    proxy_id: Option<i64>,
    cooldowns: Option<&TransportCooldownSettings>,
) -> AppResult<Bytes> {
    read_response_bytes_bounded_inner(
        resp,
        max_bytes,
        timeout,
        Some((pool, account_id, proxy_id, cooldowns)),
    )
    .await
}

async fn read_response_bytes_bounded_inner(
    resp: wreq::Response,
    max_bytes: usize,
    timeout: Duration,
    pool_ctx: Option<(
        &UpstreamClientPool,
        i64,
        Option<i64>,
        Option<&TransportCooldownSettings>,
    )>,
) -> AppResult<Bytes> {
    tokio::time::timeout(timeout, async move {
        let mut stream = resp.bytes_stream();
        let mut out = BytesMut::new();
        while let Some(chunk_res) = stream.next().await {
            let chunk = chunk_res.map_err(|e| {
                if let Some((pool, account_id, proxy_id, cooldowns)) = pool_ctx {
                    let (h2_recorded, safe_err) =
                        pool.handle_transport_error(account_id, proxy_id, &e, cooldowns);
                    warn!(
                        account_id,
                        proxy_id = ?proxy_id,
                        h2_recorded,
                        error = %safe_err,
                        "Upstream response body stream failed"
                    );
                } else {
                    let safe_err = format_redacted_error_source_chain(&e);
                    warn!(error = %safe_err, "Upstream response body stream failed");
                }
                AppError::bad_gateway(
                    "UPSTREAM_BODY_READ_ERROR",
                    "Upstream response body stream failed",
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
        assert!(pool.proxy_h1_fallback_remaining_secs(42).is_some());
        assert!(pool.clients.is_empty());
    }

    #[test]
    fn test_h2_fallback_ttl_shorter_than_window_no_jitter_and_no_reextension() {
        let pool = UpstreamClientPool::new();
        let cfg = TransportCooldownSettings {
            h2_fallback_error_threshold: 2,
            h2_fallback_window_seconds: 600,
            h2_fallback_ttl_seconds: 30,
            ..Default::default()
        };
        let t0 = Instant::now();
        assert_eq!(pool.proxy_h1_fallback_remaining_secs_at(77, t0), None);

        // First error within window does not trip
        pool.record_proxy_h2_error_at(77, &cfg, t0);
        assert_eq!(pool.proxy_h1_fallback_remaining_secs_at(77, t0), None);

        // Second error trips 30s fallback and resets `errors` to 0
        let t1 = t0 + Duration::from_secs(5);
        pool.record_proxy_h2_error_at(77, &cfg, t1);
        assert_eq!(pool.proxy_h1_fallback_remaining_secs_at(77, t1), Some(30));
        assert_eq!(pool.h2_fallbacks.get(&77).unwrap().errors, 0);

        // Late concurrent H2 error while already in fallback MUST NOT extend TTL or bump errors
        let t2 = t1 + Duration::from_secs(10);
        pool.record_proxy_h2_error_at(77, &cfg, t2);
        assert_eq!(pool.proxy_h1_fallback_remaining_secs_at(77, t2), Some(20));
        assert_eq!(pool.h2_fallbacks.get(&77).unwrap().errors, 0);

        // Sub-second remaining rounds up to 1s; exact expiry returns None
        assert_eq!(
            pool.proxy_h1_fallback_remaining_secs_at(77, t1 + Duration::from_millis(29_500)),
            Some(1)
        );
        let t_after_ttl = t1 + Duration::from_secs(30);
        assert_eq!(pool.proxy_h1_fallback_remaining_secs_at(77, t_after_ttl), None);

        // After TTL expires (still inside the 600s window!), a single error must NOT re-trip fallback
        let t_recover = t1 + Duration::from_secs(31);
        pool.record_proxy_h2_error_at(77, &cfg, t_recover);
        assert_eq!(pool.proxy_h1_fallback_remaining_secs_at(77, t_recover), None);
        assert_eq!(pool.h2_fallbacks.get(&77).unwrap().errors, 1);

        // A second fresh error (>= 3s later) trips fallback again
        pool.record_proxy_h2_error_at(77, &cfg, t_recover + Duration::from_secs(4));
        assert_eq!(
            pool.proxy_h1_fallback_remaining_secs_at(77, t_recover + Duration::from_secs(4)),
            Some(30)
        );

        // Regression: `window=60s, ttl=50s, threshold=2` — first post-recovery error at t=55s
        // must refresh `window_start = t+55s` so a second error 6s later (t=61s > 60s) still trips!
        let cfg_short_window = TransportCooldownSettings {
            h2_fallback_error_threshold: 2,
            h2_fallback_window_seconds: 60,
            h2_fallback_ttl_seconds: 50,
            ..Default::default()
        };
        pool.record_proxy_h2_error_at(88, &cfg_short_window, t0);
        let t4 = t0 + Duration::from_secs(4);
        pool.record_proxy_h2_error_at(88, &cfg_short_window, t4);
        assert_eq!(pool.proxy_h1_fallback_remaining_secs_at(88, t4), Some(50));

        // After TTL expires at t=54s: error 1 at t=55s starts a fresh 60s window
        let t55 = t0 + Duration::from_secs(55);
        pool.record_proxy_h2_error_at(88, &cfg_short_window, t55);
        assert_eq!(pool.proxy_h1_fallback_remaining_secs_at(88, t55), None);
        assert_eq!(pool.h2_fallbacks.get(&88).unwrap().errors, 1);

        // Error 2 at t=61s (only 6s after error 1, despite >60s after t0) MUST trip fallback
        let t61 = t0 + Duration::from_secs(61);
        pool.record_proxy_h2_error_at(88, &cfg_short_window, t61);
        assert_eq!(pool.proxy_h1_fallback_remaining_secs_at(88, t61), Some(50));
    }

    #[test]
    fn test_h2_burst_collapse_within_3s() {
        let pool = UpstreamClientPool::new();
        let cfg = TransportCooldownSettings {
            h2_fallback_error_threshold: 2,
            h2_fallback_window_seconds: 60,
            h2_fallback_ttl_seconds: 30,
            ..Default::default()
        };
        let t0 = Instant::now();

        // First error records errors=1
        pool.record_proxy_h2_error_at(99, &cfg, t0);
        assert_eq!(pool.h2_fallbacks.get(&99).unwrap().errors, 1);
        assert_eq!(pool.proxy_h1_fallback_remaining_secs_at(99, t0), None);

        // Burst errors within 3s (same instant, +500ms, +2999ms) collapse into the first event
        for delta_ms in [0u64, 500, 2_999] {
            let t = t0 + Duration::from_millis(delta_ms);
            pool.record_proxy_h2_error_at(99, &cfg, t);
            assert_eq!(
                pool.h2_fallbacks.get(&99).unwrap().errors,
                1,
                "burst error at +{delta_ms}ms must collapse"
            );
            assert_eq!(pool.proxy_h1_fallback_remaining_secs_at(99, t), None);
        }

        // At exact 3s boundary, a fresh error increments and trips fallback, resetting last_error_at
        let t3 = t0 + Duration::from_secs(3);
        pool.record_proxy_h2_error_at(99, &cfg, t3);
        assert_eq!(pool.proxy_h1_fallback_remaining_secs_at(99, t3), Some(30));
        let st = pool.h2_fallbacks.get(&99).unwrap();
        assert_eq!(st.errors, 0);
        assert_eq!(st.last_error_at, None);
    }

    #[tokio::test]
    async fn test_read_response_bytes_bounded_sanitizes_transport_error() {
        let server = crate::test_support::spawn_mock_http_server(|_| {
            crate::test_support::MockHttpAction::RawAndClose(
                b"HTTP/1.1 200 OK\r\nContent-Length: 500\r\n\r\nhalf".to_vec(),
            )
        })
        .await;
        let pool = UpstreamClientPool::new();
        let guard = pool.acquire_apikey_client(1, None).unwrap();
        let resp = guard
            .client()
            .get(server.http_url("/trunc"))
            .send()
            .await
            .unwrap();
        let err = read_response_bytes_bounded(resp, 4096, Duration::from_secs(5))
            .await
            .unwrap_err();
        match err {
            AppError::Api {
                status,
                code,
                message,
                ..
            } => {
                assert_eq!(status, 502);
                assert_eq!(code, "UPSTREAM_BODY_READ_ERROR");
                assert_eq!(message, "Upstream response body stream failed");
                assert!(!message.contains("127.0.0.1"));
            }
            other => panic!("expected sanitized UPSTREAM_BODY_READ_ERROR, got {other:?}"),
        }
    }
}

#[cfg(test)]
#[path = "tests/pool_tests.rs"]
mod exhaustive_tests;
