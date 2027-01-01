use std::collections::HashMap;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use futures_util::{Stream, StreamExt};
use serde::Serialize;
use serde_json::json;
use tokio::sync::Semaphore;
use tracing::debug;

use crate::models_cache::{
    CacheFreshness, CachedModelsEntry, MAX_403_INSPECT_BYTES, ModelsCache, ModelsCacheKey,
    if_none_match_matches, inspect_403_body_for_revocation, is_cacheable_models_path,
};
use crate::router::{EDGE_LOOP_HEADER, RouteHandle, RouteManager, ZstdSupport};

pub const PROBE_PATH: &str = "/_apicloud_edge_probe";
pub const PROBE_NONCE_HEADER: &str = "x-apicloud-edge-probe-nonce";
const MAX_CONCURRENT_COMPRESS: usize = 4;
const ZSTD_KEEP_RAW_RETRY_LIMIT: usize = 8 * 1024 * 1024;
const MAX_CACHEABLE_MODELS_BODY_BYTES: usize = 4 * 1024 * 1024;
const PROBE_NONCE_TTL: Duration = Duration::from_secs(10);
const MAX_PROBE_ENTRIES: usize = 16;

/// Exact 17 JSON POST routes mirrored from `backend/crates/apicloud-server/src/lib.rs:733-795`.
/// Explicitly excludes `multipart/form-data` routes (`/v1/images/edits`, `/images/edits`) and
/// telemetry endpoints.
pub fn is_zstd_eligible_path(path: &str) -> bool {
    matches!(
        path,
        "/v1/responses"
            | "/responses"
            | "/backend-api/codex/responses"
            | "/v1/responses/compact"
            | "/responses/compact"
            | "/backend-api/codex/responses/compact"
            | "/v1/responses/input_tokens"
            | "/responses/input_tokens"
            | "/v1/chat/completions"
            | "/chat/completions"
            | "/v1/embeddings"
            | "/embeddings"
            | "/v1/alpha/search"
            | "/alpha/search"
            | "/backend-api/codex/alpha/search"
            | "/v1/images/generations"
            | "/images/generations"
    )
}

pub fn is_json_content_type(headers: &HeaderMap) -> bool {
    let Some(val) = headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()) else {
        return false;
    };
    let media_type = val
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    media_type == "application/json" || media_type.ends_with("+json")
}

pub fn is_identity_or_absent_content_encoding(headers: &HeaderMap) -> bool {
    for val in headers.get_all(header::CONTENT_ENCODING) {
        let Ok(s) = val.to_str() else {
            return false;
        };
        for tok in s.split(',') {
            let t = tok.trim();
            if !t.is_empty() && !t.eq_ignore_ascii_case("identity") {
                return false;
            }
        }
    }
    true
}

pub fn is_hop_by_hop_header(name: &HeaderName) -> bool {
    let s = name.as_str();
    matches!(
        s,
        "connection"
            | "keep-alive"
            | "proxy-connection"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
            | "host"
    )
}

#[derive(Debug, Clone, Serialize, serde::Deserialize)]
pub struct ProbeObservation {
    pub peer_addr: SocketAddr,
    pub is_absolute_form: bool,
    pub has_proxy_headers: bool,
}

struct ProbeSlot {
    created_at: Instant,
    observation: Option<ProbeObservation>,
}

#[derive(Default)]
pub struct ProbeRegistry {
    slots: Mutex<HashMap<String, ProbeSlot>>,
}

impl ProbeRegistry {
    pub fn register_nonce(&self, nonce: String) {
        let mut guard = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        guard.retain(|_, v| v.created_at.elapsed() <= PROBE_NONCE_TTL);
        while guard.len() >= MAX_PROBE_ENTRIES {
            if let Some(oldest) = guard
                .iter()
                .min_by_key(|(_, v)| v.created_at)
                .map(|(k, _)| k.clone())
            {
                guard.remove(&oldest);
            } else {
                break;
            }
        }
        guard.insert(
            nonce,
            ProbeSlot {
                created_at: Instant::now(),
                observation: None,
            },
        );
    }

    pub fn record_observation(&self, nonce: &str, obs: ProbeObservation) -> bool {
        let mut guard = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = guard.get_mut(nonce)
            && slot.created_at.elapsed() <= PROBE_NONCE_TTL
            && slot.observation.is_none()
        {
            slot.observation = Some(obs);
            return true;
        }
        false
    }

    pub fn take_observation(&self, nonce: &str) -> Option<ProbeObservation> {
        let mut guard = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        let slot = guard.remove(nonce)?;
        if slot.created_at.elapsed() <= PROBE_NONCE_TTL {
            slot.observation
        } else {
            None
        }
    }
}

#[derive(Clone)]
pub struct EdgeAppState {
    pub router: Arc<RouteManager>,
    pub models_cache: Arc<ModelsCache>,
    pub probes: Arc<ProbeRegistry>,
    pub compress_sem: Arc<Semaphore>,
}

impl EdgeAppState {
    pub fn new(router: Arc<RouteManager>, models_cache: Arc<ModelsCache>) -> Self {
        Self {
            router,
            models_cache,
            probes: Arc::new(ProbeRegistry::default()),
            compress_sem: Arc::new(Semaphore::new(MAX_CONCURRENT_COMPRESS)),
        }
    }
}

pub fn json_error_response(status: StatusCode, code: &str, message: &str) -> Response {
    let body = json!({
        "error": {
            "message": message,
            "type": "edge_proxy_error",
            "code": code,
        }
    })
    .to_string();
    (
        status,
        [(header::CONTENT_TYPE, HeaderValue::from_static("application/json"))],
        body,
    )
        .into_response()
}

/// Stream adapter that replays an already-buffered prefix chunk before yielding the rest of an inner stream.
pub struct PrefixBodyStream<S, E> {
    prefix: Option<Bytes>,
    rest: Pin<Box<S>>,
    _err: std::marker::PhantomData<fn() -> E>,
}

impl<S, E> Unpin for PrefixBodyStream<S, E> {}

impl<S, E> PrefixBodyStream<S, E>
where
    S: Stream<Item = Result<Bytes, E>> + Send + 'static,
{
    pub fn new(prefix: Bytes, rest: S) -> Self {
        Self {
            prefix: if prefix.is_empty() { None } else { Some(prefix) },
            rest: Box::pin(rest),
            _err: std::marker::PhantomData,
        }
    }
}

impl<S, E> Stream for PrefixBodyStream<S, E>
where
    S: Stream<Item = Result<Bytes, E>> + Send + 'static,
{
    type Item = Result<Bytes, E>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        if let Some(p) = this.prefix.take() {
            return Poll::Ready(Some(Ok(p)));
        }
        this.rest.as_mut().poll_next(cx)
    }
}

pub async fn handle_http_request(
    State(state): State<EdgeAppState>,
    ConnectInfo(peer_addr): ConnectInfo<SocketAddr>,
    req: Request,
) -> Response {
    let path = req.uri().path().to_string();
    let path_and_query = req
        .uri()
        .path_and_query()
        .map(|pq| pq.as_str().to_string())
        .unwrap_or_else(|| path.clone());

    // 1. Local 4-tuple loopback anti-hijack probe interception (NEVER forwarded upstream!)
    if path == PROBE_PATH {
        let is_absolute_form = req.uri().scheme().is_some();
        let has_proxy_headers = req.headers().contains_key(header::VIA)
            || req.headers().contains_key("proxy-connection")
            || req.headers().contains_key("x-forwarded-for");
        if let Some(nonce) = req
            .headers()
            .get(PROBE_NONCE_HEADER)
            .and_then(|v| v.to_str().ok())
            && state.probes.record_observation(
                nonce,
                ProbeObservation {
                    peer_addr,
                    is_absolute_form,
                    has_proxy_headers,
                },
            )
        {
            return StatusCode::NO_CONTENT.into_response();
        }
        return StatusCode::NOT_FOUND.into_response();
    }

    // 2. Dynamic loop prevention (`508 Loop Detected`) checking ALL hop header instances
    if req
        .headers()
        .get_all(EDGE_LOOP_HEADER)
        .iter()
        .any(|v| v.as_bytes() == state.router.instance_id().as_bytes())
    {
        return json_error_response(
            StatusCode::LOOP_DETECTED,
            "EDGE_LOOP_DETECTED",
            "Loopback proxy routing loop detected by apicloud-edge",
        );
    }

    state.router.mark_traffic_activity();

    let Some(route) = state.router.active_route() else {
        return json_error_response(
            StatusCode::BAD_GATEWAY,
            "EDGE_NO_UPSTREAM",
            "No upstream gateway configured in apicloud-edge",
        );
    };

    let (parts, body) = req.into_parts();
    let method = parts.method;
    let headers = parts.headers;
    let auth_hmac = state.models_cache.auth_hmac_from_headers(&headers);

    // 3. Local gate-safe SWR cache for the 3 `/models` list endpoints
    if method == Method::GET && is_cacheable_models_path(&path) {
        return handle_models_get(&state, &route, &path_and_query, &headers, auth_hmac).await;
    }

    // 4. General HTTP/SSE forwarding with transparent single-frame Zstd compression on eligible JSON POSTs
    forward_http_with_optional_zstd(
        &state,
        route,
        method,
        &path,
        &path_and_query,
        headers,
        body,
        auth_hmac,
    )
    .await
}

async fn handle_models_get(
    state: &EdgeAppState,
    route: &RouteHandle,
    path_and_query: &str,
    headers: &HeaderMap,
    auth_hmac: Option<[u8; 32]>,
) -> Response {
    let cache_key = state
        .models_cache
        .build_key(&route.upstream, path_and_query, headers);

    if let Some(ref key) = cache_key
        && let Some((entry, freshness)) = state.models_cache.get(key)
    {
        state
            .router
            .metrics
            .models_cache_hits
            .fetch_add(1, Ordering::Relaxed);

        // Speculatively pre-warm a single clean TCP+Proxy+TLS(ALPN=http/1.1) WS tunnel
        state.router.ws_transport_pool.maybe_spawn_prewarm(
            route.upstream.clone(),
            route.id.clone(),
            route.proxy_url.clone(),
            state.router.tls_context(),
        );

        if freshness == CacheFreshness::StaleNeedsRefresh
            && state.models_cache.try_begin_swr_refresh(key)
        {
            spawn_models_swr_refresh(
                state.clone(),
                route.clone(),
                key.clone(),
                headers.clone(),
                entry.etag.clone(),
            );
        }

        return build_cached_models_response(&entry, headers);
    }

    state
        .router
        .metrics
        .models_cache_misses
        .fetch_add(1, Ordering::Relaxed);

    let upstream_resp = match send_simple_get_with_failover(
        state,
        route,
        path_and_query,
        headers,
    )
    .await
    {
        Ok((r, used_route)) => (r, used_route),
        Err(err_resp) => return err_resp,
    };

    let (resp, used_route) = upstream_resp;
    let status = resp.status();

    if status == StatusCode::UNAUTHORIZED {
        if let Some(ah) = auth_hmac {
            state.models_cache.evict_by_auth_hmac(&ah);
        }
        return stream_reqwest_response_passthrough(resp, None, None).await;
    }

    if status == StatusCode::FORBIDDEN {
        return stream_reqwest_response_passthrough(
            resp,
            Some(Arc::clone(&state.models_cache)),
            auth_hmac,
        )
        .await;
    }

    // 304 Not Modified: pass through untouched without overwriting cache
    if status == StatusCode::NOT_MODIFIED || status != StatusCode::OK {
        return stream_reqwest_response_passthrough(resp, None, None).await;
    }

    // 200 OK: buffer up to 4 MiB for caching (otherwise stream directly)
    let resp_headers = resp.headers().clone();
    let content_len_hint = resp.content_length();
    if cache_key.is_none()
        || content_len_hint.is_some_and(|l| l > MAX_CACHEABLE_MODELS_BODY_BYTES as u64)
    {
        state.router.ws_transport_pool.maybe_spawn_prewarm(
            used_route.upstream.clone(),
            used_route.id.clone(),
            used_route.proxy_url.clone(),
            state.router.tls_context(),
        );
        return stream_reqwest_response_passthrough(resp, None, None).await;
    }

    let (prefix_bytes, overflow_stream) =
        read_reqwest_prefix_up_to(resp, MAX_CACHEABLE_MODELS_BODY_BYTES).await;
    let Some(bytes) = prefix_bytes else {
        return json_error_response(
            StatusCode::BAD_GATEWAY,
            "UPSTREAM_READ_ERROR",
            "Failed reading upstream /models response",
        );
    };

    // Pre-warm single clean WS TLS transport slot upon successful /models 200
    state.router.ws_transport_pool.maybe_spawn_prewarm(
        used_route.upstream.clone(),
        used_route.id.clone(),
        used_route.proxy_url.clone(),
        state.router.tls_context(),
    );

    if let Some(rest) = overflow_stream {
        // Response exceeded 4 MiB: stream seamlessly without caching
        return build_streaming_response(status, &resp_headers, PrefixBodyStream::new(bytes, rest));
    }

    if let Some(key) = cache_key {
        let entry = CachedModelsEntry {
            body: bytes.clone(),
            content_type: resp_headers.get(header::CONTENT_TYPE).cloned(),
            content_encoding: resp_headers.get(header::CONTENT_ENCODING).cloned(),
            etag: resp_headers.get(header::ETAG).cloned(),
            x_models_etag: resp_headers.get("x-models-etag").cloned(),
            vary: resp_headers.get(header::VARY).cloned(),
            cache_control: resp_headers.get(header::CACHE_CONTROL).cloned(),
            cached_at: Instant::now(),
        };
        state.models_cache.insert(key, entry);
    }

    let mut builder = Response::builder().status(status);
    copy_safe_response_headers(&resp_headers, builder.headers_mut().unwrap());
    builder
        .body(Body::from(bytes))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn build_cached_models_response(entry: &CachedModelsEntry, req_headers: &HeaderMap) -> Response {
    if let Some(etag_str) = entry.etag.as_ref().and_then(|v| v.to_str().ok())
        && if_none_match_matches(req_headers, etag_str)
    {
        let mut builder = Response::builder().status(StatusCode::NOT_MODIFIED);
        let h = builder.headers_mut().unwrap();
        if let Some(ref v) = entry.etag {
            h.insert(header::ETAG, v.clone());
        }
        if let Some(ref v) = entry.x_models_etag {
            h.insert(HeaderName::from_static("x-models-etag"), v.clone());
        }
        if let Some(ref v) = entry.vary {
            h.insert(header::VARY, v.clone());
        } else {
            h.insert(
                header::VARY,
                HeaderValue::from_static("Authorization, x-api-key, Accept-Encoding"),
            );
        }
        if let Some(ref v) = entry.cache_control {
            h.insert(header::CACHE_CONTROL, v.clone());
        }
        return builder
            .body(Body::empty())
            .unwrap_or_else(|_| StatusCode::NOT_MODIFIED.into_response());
    }

    let mut builder = Response::builder().status(StatusCode::OK);
    let h = builder.headers_mut().unwrap();
    if let Some(ref v) = entry.content_type {
        h.insert(header::CONTENT_TYPE, v.clone());
    } else {
        h.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
    }
    if let Some(ref v) = entry.content_encoding {
        h.insert(header::CONTENT_ENCODING, v.clone());
    }
    if let Some(ref v) = entry.etag {
        h.insert(header::ETAG, v.clone());
    }
    if let Some(ref v) = entry.x_models_etag {
        h.insert(HeaderName::from_static("x-models-etag"), v.clone());
    }
    if let Some(ref v) = entry.vary {
        h.insert(header::VARY, v.clone());
    } else {
        h.insert(
            header::VARY,
            HeaderValue::from_static("Authorization, x-api-key, Accept-Encoding"),
        );
    }
    if let Some(ref v) = entry.cache_control {
        h.insert(header::CACHE_CONTROL, v.clone());
    }
    h.insert(
        header::CONTENT_LENGTH,
        HeaderValue::from_str(&entry.body.len().to_string()).unwrap(),
    );
    builder
        .body(Body::from(entry.body.clone()))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn spawn_models_swr_refresh(
    state: EdgeAppState,
    route: RouteHandle,
    key: ModelsCacheKey,
    orig_headers: HeaderMap,
    cached_etag: Option<HeaderValue>,
) {
    tokio::spawn(async move {
        struct SwrGuard {
            cache: Arc<ModelsCache>,
            key: ModelsCacheKey,
        }
        impl Drop for SwrGuard {
            fn drop(&mut self) {
                self.cache.finish_swr_refresh(&self.key);
            }
        }
        let _guard = SwrGuard {
            cache: Arc::clone(&state.models_cache),
            key: key.clone(),
        };

        let url = format!("{}{}", route.upstream, key.path_and_query);
        let mut req = route.client.get(&url);
        for (name, val) in &orig_headers {
            if is_hop_by_hop_header(name) || name == header::IF_NONE_MATCH {
                continue;
            }
            req = req.header(name, val);
        }
        if let Some(etag) = cached_etag {
            req = req.header(header::IF_NONE_MATCH, etag);
        }
        req = req.header(EDGE_LOOP_HEADER, state.router.instance_id());

        let Ok(resp) = req.timeout(Duration::from_secs(10)).send().await else {
            return;
        };
        let status = resp.status();
        if status == StatusCode::NOT_MODIFIED {
            state.models_cache.touch_cached_at(&key);
            return;
        }
        if status == StatusCode::UNAUTHORIZED {
            state.models_cache.evict_by_auth_hmac(&key.auth_hmac);
            return;
        }
        if status == StatusCode::FORBIDDEN {
            let enc = resp
                .headers()
                .get(header::CONTENT_ENCODING)
                .and_then(|v| v.to_str().ok())
                .map(ToString::to_string);
            let (prefix, _) = read_reqwest_prefix_up_to(resp, MAX_403_INSPECT_BYTES).await;
            if let Some(bytes) = prefix
                && inspect_403_body_for_revocation(enc.as_deref(), &bytes)
            {
                state.models_cache.evict_by_auth_hmac(&key.auth_hmac);
            }
            return;
        }
        if status == StatusCode::OK {
            let resp_headers = resp.headers().clone();
            let (bytes, overflow) =
                read_reqwest_prefix_up_to(resp, MAX_CACHEABLE_MODELS_BODY_BYTES).await;
            if let Some(body) = bytes
                && overflow.is_none()
            {
                state.models_cache.insert(
                    key,
                    CachedModelsEntry {
                        body,
                        content_type: resp_headers.get(header::CONTENT_TYPE).cloned(),
                        content_encoding: resp_headers.get(header::CONTENT_ENCODING).cloned(),
                        etag: resp_headers.get(header::ETAG).cloned(),
                        x_models_etag: resp_headers.get("x-models-etag").cloned(),
                        vary: resp_headers.get(header::VARY).cloned(),
                        cache_control: resp_headers.get(header::CACHE_CONTROL).cloned(),
                        cached_at: Instant::now(),
                    },
                );
            }
        }
    });
}

async fn send_simple_get_with_failover(
    state: &EdgeAppState,
    initial_route: &RouteHandle,
    path_and_query: &str,
    headers: &HeaderMap,
) -> Result<(reqwest::Response, RouteHandle), Response> {
    let mut active = initial_route.clone();
    for attempt in 0..2 {
        let url = format!("{}{}", active.upstream, path_and_query);
        let mut req = active.client.get(&url);
        for (name, val) in headers {
            if is_hop_by_hop_header(name) {
                continue;
            }
            req = req.header(name, val);
        }
        req = req.header(EDGE_LOOP_HEADER, state.router.instance_id());
        match req.send().await {
            Ok(resp) => {
                state.router.record_request_success(&active.id);
                return Ok((resp, active));
            }
            Err(e) => {
                state.router.record_transport_error(&active.id).await;
                if attempt == 0 && (e.is_connect() || is_stale_http1_retryable(&e)) {
                    if let Some(sec) = state.router.secondary_route(&active.id) {
                        active = sec;
                    }
                    // Idempotent GET allows 1 reconnect retry even on single-route stale HTTP/1.1 reset
                    continue;
                }
                return Err(json_error_response(
                    StatusCode::BAD_GATEWAY,
                    "UPSTREAM_TRANSPORT_ERROR",
                    "Failed to reach upstream APICloud gateway",
                ));
            }
        }
    }
    Err(json_error_response(
        StatusCode::BAD_GATEWAY,
        "UPSTREAM_TRANSPORT_ERROR",
        "Failed to reach upstream APICloud gateway",
    ))
}

#[allow(clippy::too_many_arguments)]
async fn forward_http_with_optional_zstd(
    state: &EdgeAppState,
    route: RouteHandle,
    method: Method,
    path: &str,
    path_and_query: &str,
    headers: HeaderMap,
    body: Body,
    auth_hmac: Option<[u8; 32]>,
) -> Response {
    let cfg = state.router.config_snapshot();
    let content_len_hdr = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<usize>().ok());

    let eligible_for_zstd = method == Method::POST
        && cfg.zstd_min_bytes > 0
        && cfg.zstd_max_bytes >= cfg.zstd_min_bytes
        && is_zstd_eligible_path(path)
        && is_json_content_type(&headers)
        && is_identity_or_absent_content_encoding(&headers)
        && content_len_hdr.is_none_or(|len| len >= cfg.zstd_min_bytes && len <= cfg.zstd_max_bytes);

    let zstd_state = state.router.zstd_state(&route.upstream);
    let can_attempt_zstd = eligible_for_zstd
        && !matches!(zstd_state, ZstdSupport::Unsupported(_))
        && !(zstd_state == ZstdSupport::Unknown
            && content_len_hdr.is_some_and(|len| len > ZSTD_KEEP_RAW_RETRY_LIMIT));

    if can_attempt_zstd
        && let Ok(compress_permit) = state.compress_sem.clone().try_acquire_owned()
    {
        // Bounded read up to `cfg.zstd_max_bytes` (or 8 MiB if upstream Zstd support is still Unknown)
        let read_cap = match zstd_state {
            ZstdSupport::Confirmed => cfg.zstd_max_bytes,
            ZstdSupport::Unknown => cfg.zstd_max_bytes.min(ZSTD_KEEP_RAW_RETRY_LIMIT),
            ZstdSupport::Unsupported(_) => 0,
        };
        let mut data_stream = body.into_data_stream();
        let mut buf = Vec::with_capacity(
            content_len_hdr
                .unwrap_or(0)
                .min(read_cap)
                .min(256 * 1024),
        );
        let mut overflowed = false;
        while let Some(chunk_res) = data_stream.next().await {
            let Ok(chunk) = chunk_res else {
                drop(compress_permit);
                return json_error_response(
                    StatusCode::BAD_REQUEST,
                    "CLIENT_BODY_READ_ERROR",
                    "Failed reading request body from local client",
                );
            };
            if buf.len().saturating_add(chunk.len()) > read_cap {
                buf.extend_from_slice(&chunk);
                overflowed = true;
                break;
            }
            buf.extend_from_slice(&chunk);
        }

        if overflowed {
            drop(compress_permit);
            // Stream seamlessly without further buffering
            let prefix = Bytes::from(buf);
            let client_errored = Arc::new(AtomicBool::new(false));
            let stream = TrackedBodyStream::new(
                PrefixBodyStream::new(prefix, data_stream),
                Arc::clone(&client_errored),
            );
            return send_streaming_body_request(
                state,
                route,
                method,
                path_and_query,
                &headers,
                reqwest::Body::wrap_stream(stream),
                client_errored,
                auth_hmac,
            )
            .await;
        }

        let raw_bytes = Bytes::from(buf);
        let compressed_candidate = if raw_bytes.len() >= cfg.zstd_min_bytes {
            let raw_len = raw_bytes.len();
            let raw_for_compress = raw_bytes.clone();
            let compressed_res =
                tokio::task::spawn_blocking(move || zstd::bulk::compress(&raw_for_compress, 1))
                    .await;
            // Release CPU compression permit immediately — NEVER hold across network RTT!
            drop(compress_permit);
            match compressed_res {
                Ok(Ok(comp_vec)) if comp_vec.len() * 10 < raw_len * 9 => {
                    Some((Bytes::from(comp_vec), raw_len))
                }
                _ => None,
            }
        } else {
            drop(compress_permit);
            None
        };

        if let Some((comp_bytes, raw_len)) = compressed_candidate {
            let comp_len = comp_bytes.len();
            let keep_raw_for_415 = raw_len <= ZSTD_KEEP_RAW_RETRY_LIMIT;
            let fallback_raw = if keep_raw_for_415 {
                Some(raw_bytes)
            } else {
                // For 8-16 MiB on Confirmed upstream, release raw buffer immediately before dispatch
                drop(raw_bytes);
                None
            };

            let resp = send_buffered_body_with_0byte_failover(
                state,
                route.clone(),
                method.clone(),
                path_and_query,
                &headers,
                comp_bytes,
                true,
            )
            .await;

            return match resp {
                Ok((upstream_resp, used_route)) => {
                    if upstream_resp.status() == StatusCode::UNSUPPORTED_MEDIA_TYPE {
                        state.router.mark_zstd_unsupported(&used_route.upstream);
                        if let Some(plain_raw) = fallback_raw {
                            debug!(upstream = %used_route.upstream, "Upstream returned 415 for zstd; retrying transparently with plaintext");
                            return match send_buffered_body_with_0byte_failover(
                                state,
                                used_route,
                                method,
                                path_and_query,
                                &headers,
                                plain_raw,
                                false,
                            )
                            .await
                            {
                                Ok((retry_resp, _)) => {
                                    finalize_upstream_http_response(state, retry_resp, auth_hmac)
                                        .await
                                }
                                Err(err_resp) => err_resp,
                            };
                        }
                        return finalize_upstream_http_response(state, upstream_resp, auth_hmac)
                            .await;
                    }
                    // Only confirm Zstd support & count savings when upstream returned 2xx,
                    // preventing pre-decompression 401/403/5xx from falsely locking Confirmed state.
                    if upstream_resp.status().is_success() {
                        state.router.mark_zstd_confirmed(&used_route.upstream);
                        state
                            .router
                            .metrics
                            .zstd_compressed_requests
                            .fetch_add(1, Ordering::Relaxed);
                        state
                            .router
                            .metrics
                            .zstd_raw_bytes
                            .fetch_add(raw_len as u64, Ordering::Relaxed);
                        state
                            .router
                            .metrics
                            .zstd_compressed_bytes
                            .fetch_add(comp_len as u64, Ordering::Relaxed);
                    }
                    finalize_upstream_http_response(state, upstream_resp, auth_hmac).await
                }
                Err(err_resp) => err_resp,
            };
        }

        // Did not compress (below threshold or high entropy) -> forward buffered plaintext with 0-byte failover
        return match send_buffered_body_with_0byte_failover(
            state,
            route,
            method,
            path_and_query,
            &headers,
            raw_bytes,
            false,
        )
        .await
        {
            Ok((resp, _)) => finalize_upstream_http_response(state, resp, auth_hmac).await,
            Err(err_resp) => err_resp,
        };
    }

    // Zero-buffer streaming passthrough (multipart/form-data, >16 MiB, GET/DELETE/etc., or semaphore busy)
    let client_errored = Arc::new(AtomicBool::new(false));
    let stream_body = reqwest::Body::wrap_stream(TrackedBodyStream::new(
        body.into_data_stream(),
        Arc::clone(&client_errored),
    ));
    send_streaming_body_request(
        state,
        route,
        method,
        path_and_query,
        &headers,
        stream_body,
        client_errored,
        auth_hmac,
    )
    .await
}

async fn send_buffered_body_with_0byte_failover(
    state: &EdgeAppState,
    initial_route: RouteHandle,
    method: Method,
    path_and_query: &str,
    orig_headers: &HeaderMap,
    payload: Bytes,
    is_zstd: bool,
) -> Result<(reqwest::Response, RouteHandle), Response> {
    let mut active = initial_route;
    let is_idempotent = matches!(method, Method::GET | Method::HEAD | Method::OPTIONS);

    for attempt in 0..2 {
        let url = format!("{}{}", active.upstream, path_and_query);
        let mut req = active.client.request(method.clone(), &url);
        for (name, val) in orig_headers {
            if is_hop_by_hop_header(name)
                || name == header::CONTENT_LENGTH
                || (is_zstd && name == header::CONTENT_ENCODING)
            {
                continue;
            }
            req = req.header(name, val);
        }
        if is_zstd {
            req = req.header(header::CONTENT_ENCODING, HeaderValue::from_static("zstd"));
        }
        req = req
            .header(header::CONTENT_LENGTH, payload.len().to_string())
            .header(EDGE_LOOP_HEADER, state.router.instance_id())
            .body(payload.clone());

        match req.send().await {
            Ok(resp) => {
                state.router.record_request_success(&active.id);
                return Ok((resp, active));
            }
            Err(e) => {
                state.router.record_transport_error(&active.id).await;
                // Non-idempotent POST may retry ONLY on pre-send connection failure (`e.is_connect()`).
                let can_retry = attempt == 0
                    && (e.is_connect() || (is_idempotent && is_stale_http1_retryable(&e)));
                if can_retry {
                    if let Some(sec) = state.router.secondary_route(&active.id) {
                        active = sec;
                        continue;
                    }
                    if e.is_connect() || is_idempotent {
                        // Single stale-connection reconnect retry on same route when 0 bytes sent
                        continue;
                    }
                }
                return Err(json_error_response(
                    StatusCode::BAD_GATEWAY,
                    "UPSTREAM_TRANSPORT_ERROR",
                    "Failed to reach upstream APICloud gateway",
                ));
            }
        }
    }
    Err(json_error_response(
        StatusCode::BAD_GATEWAY,
        "UPSTREAM_TRANSPORT_ERROR",
        "Failed to reach upstream APICloud gateway",
    ))
}

#[allow(clippy::too_many_arguments)]
async fn send_streaming_body_request(
    state: &EdgeAppState,
    route: RouteHandle,
    method: Method,
    path_and_query: &str,
    orig_headers: &HeaderMap,
    stream_body: reqwest::Body,
    client_errored: Arc<AtomicBool>,
    auth_hmac: Option<[u8; 32]>,
) -> Response {
    let url = format!("{}{}", route.upstream, path_and_query);
    let mut req = route.client.request(method, &url);
    for (name, val) in orig_headers {
        if is_hop_by_hop_header(name) {
            continue;
        }
        req = req.header(name, val);
    }
    req = req
        .header(EDGE_LOOP_HEADER, state.router.instance_id())
        .body(stream_body);

    match req.send().await {
        Ok(resp) => {
            state.router.record_request_success(&route.id);
            finalize_upstream_http_response(state, resp, auth_hmac).await
        }
        Err(e) => {
            // Client body read error / cancellation must NEVER penalize the upstream route!
            if client_errored.load(Ordering::Acquire) || e.is_body() {
                return json_error_response(
                    StatusCode::BAD_REQUEST,
                    "CLIENT_BODY_READ_ERROR",
                    "Local client disconnected while streaming request body",
                );
            }
            state.router.record_transport_error(&route.id).await;
            json_error_response(
                StatusCode::BAD_GATEWAY,
                "UPSTREAM_TRANSPORT_ERROR",
                "Failed to stream request to upstream APICloud gateway",
            )
        }
    }
}

struct TrackedBodyStream<S> {
    inner: S,
    errored: Arc<AtomicBool>,
}

impl<S> TrackedBodyStream<S> {
    fn new(inner: S, errored: Arc<AtomicBool>) -> Self {
        Self { inner, errored }
    }
}

impl<S, E> Stream for TrackedBodyStream<S>
where
    S: Stream<Item = Result<Bytes, E>> + Unpin,
{
    type Item = Result<Bytes, E>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        match Pin::new(&mut self.inner).poll_next(cx) {
            Poll::Ready(Some(Err(e))) => {
                self.errored.store(true, Ordering::Release);
                Poll::Ready(Some(Err(e)))
            }
            other => other,
        }
    }
}

async fn finalize_upstream_http_response(
    state: &EdgeAppState,
    resp: reqwest::Response,
    auth_hmac: Option<[u8; 32]>,
) -> Response {
    let status = resp.status();
    if status == StatusCode::UNAUTHORIZED {
        if let Some(ah) = auth_hmac {
            state.models_cache.evict_by_auth_hmac(&ah);
        }
        return stream_reqwest_response_passthrough(resp, None, None).await;
    }
    if status == StatusCode::FORBIDDEN {
        return stream_reqwest_response_passthrough(
            resp,
            Some(Arc::clone(&state.models_cache)),
            auth_hmac,
        )
        .await;
    }
    stream_reqwest_response_passthrough(resp, None, None).await
}

async fn stream_reqwest_response_passthrough(
    resp: reqwest::Response,
    evict_403_cache: Option<Arc<ModelsCache>>,
    auth_hmac: Option<[u8; 32]>,
) -> Response {
    let status = resp.status();
    let resp_headers = resp.headers().clone();

    if status == StatusCode::FORBIDDEN
        && let (Some(cache), Some(ah)) = (evict_403_cache, auth_hmac)
    {
        let enc = resp_headers
            .get(header::CONTENT_ENCODING)
            .and_then(|v| v.to_str().ok())
            .map(ToString::to_string);
        let (prefix_opt, rest_opt) = read_reqwest_prefix_up_to(resp, MAX_403_INSPECT_BYTES).await;
        if let Some(prefix) = prefix_opt {
            if inspect_403_body_for_revocation(enc.as_deref(), &prefix) {
                cache.evict_by_auth_hmac(&ah);
            }
            if let Some(rest) = rest_opt {
                return build_streaming_response(
                    status,
                    &resp_headers,
                    PrefixBodyStream::new(prefix, rest),
                );
            }
            let mut builder = Response::builder().status(status);
            copy_safe_response_headers(&resp_headers, builder.headers_mut().unwrap());
            return builder
                .body(Body::from(prefix))
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
        }
        return json_error_response(
            StatusCode::BAD_GATEWAY,
            "UPSTREAM_READ_ERROR",
            "Failed reading upstream error response",
        );
    }

    let stream = resp.bytes_stream();
    build_streaming_response(status, &resp_headers, stream)
}

type ReqwestByteStream =
    Pin<Box<dyn Stream<Item = Result<Bytes, reqwest::Error>> + Send + 'static>>;

async fn read_reqwest_prefix_up_to(
    resp: reqwest::Response,
    limit: usize,
) -> (Option<Bytes>, Option<ReqwestByteStream>) {
    let mut stream: ReqwestByteStream = Box::pin(resp.bytes_stream());
    let mut buf = Vec::with_capacity(limit.min(8192));
    while let Some(item) = stream.next().await {
        let Ok(chunk) = item else {
            return (None, None);
        };
        if buf.len().saturating_add(chunk.len()) > limit {
            buf.extend_from_slice(&chunk);
            return (Some(Bytes::from(buf)), Some(stream));
        }
        buf.extend_from_slice(&chunk);
    }
    (Some(Bytes::from(buf)), None)
}

fn build_streaming_response<S, E>(status: StatusCode, headers: &HeaderMap, stream: S) -> Response
where
    S: Stream<Item = Result<Bytes, E>> + Send + 'static,
    E: Into<Box<dyn std::error::Error + Send + Sync>> + 'static,
{
    let mut builder = Response::builder().status(status);
    copy_safe_response_headers(headers, builder.headers_mut().unwrap());
    builder
        .body(Body::from_stream(stream))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

pub fn copy_safe_response_headers(src: &HeaderMap, dst: &mut HeaderMap) {
    for (name, val) in src {
        if is_hop_by_hop_header(name) {
            continue;
        }
        dst.append(name.clone(), val.clone());
    }
}

fn is_stale_http1_retryable(e: &reqwest::Error) -> bool {
    let msg = e.to_string().to_ascii_lowercase();
    msg.contains("connection closed before message completed")
        || msg.contains("broken pipe")
        || msg.contains("connection reset")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_zstd_eligible_paths_cover_all_17_json_routes_and_exclude_multipart() {
        let all_17 = [
            "/v1/responses",
            "/responses",
            "/backend-api/codex/responses",
            "/v1/responses/compact",
            "/responses/compact",
            "/backend-api/codex/responses/compact",
            "/v1/responses/input_tokens",
            "/responses/input_tokens",
            "/v1/chat/completions",
            "/chat/completions",
            "/v1/embeddings",
            "/embeddings",
            "/v1/alpha/search",
            "/alpha/search",
            "/backend-api/codex/alpha/search",
            "/v1/images/generations",
            "/images/generations",
        ];
        assert_eq!(all_17.len(), 17);
        for p in all_17 {
            assert!(is_zstd_eligible_path(p), "missing {p}");
        }
        assert!(!is_zstd_eligible_path("/v1/images/edits"));
        assert!(!is_zstd_eligible_path("/images/edits"));
        assert!(!is_zstd_eligible_path("/v1/analytics/codex/turn-costs"));

        let mut h = HeaderMap::new();
        h.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json; charset=utf-8"),
        );
        assert!(is_json_content_type(&h));
        h.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("multipart/form-data; boundary=abc"),
        );
        assert!(!is_json_content_type(&h));
    }
}
