use std::io::ErrorKind;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use axum::body::Body;
use axum::extract::ws::rejection::WebSocketUpgradeRejection;
use axum::extract::ws::{CloseFrame as AxumCloseFrame, Message as AxumMsg, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use futures_util::{SinkExt, StreamExt};
use tokio_tungstenite::tungstenite::Error as WsError;
use tokio_tungstenite::tungstenite::Message as TungMsg;
use tokio_tungstenite::tungstenite::error::ProtocolError;
use tokio_tungstenite::tungstenite::handshake::client::generate_key;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode as TungCloseCode;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame as TungCloseFrame, WebSocketConfig};
use tokio_util::sync::CancellationToken;
use tracing::debug;
use url::Url;

use crate::http_proxy::{
    EdgeAppState, handle_http_request, is_hop_by_hop_header, json_error_response,
};
use crate::models_cache::inspect_403_body_for_revocation;
use crate::router::{EDGE_LOOP_HEADER, RouteHandle};
use crate::ws_tunnel::{WsTransportKey, dial_ws_transport};

/// Exact alignment with `backend/crates/apicloud-server/src/routes/gateway_routes.rs:6188-6190`
/// and `backend/crates/apicloud-openai/src/ws.rs:30-32`.
pub const WS_MAX_FRAME_SIZE: usize = 16 * 1024 * 1024;
pub const WS_MAX_MESSAGE_SIZE: usize = 32 * 1024 * 1024;
pub const WS_MAX_WRITE_BUFFER_SIZE: usize = 16 * 1024 * 1024;
const MAX_NON_101_ERROR_BODY_BYTES: usize = 64 * 1024;

fn upstream_ws_config() -> WebSocketConfig {
    let mut cfg = WebSocketConfig::default();
    cfg.max_frame_size = Some(WS_MAX_FRAME_SIZE);
    cfg.max_message_size = Some(WS_MAX_MESSAGE_SIZE);
    cfg.max_write_buffer_size = WS_MAX_WRITE_BUFFER_SIZE;
    cfg
}

/// Unified GET handler for `/v1/responses`, `/responses`, `/backend-api/codex/responses`.
/// Uses `Result<WebSocketUpgrade, WebSocketUpgradeRejection>` so non-Upgrade GET probes fall back
/// cleanly to HTTP passthrough instead of returning a local Axum 400.
pub async fn handle_responses_get(
    State(state): State<EdgeAppState>,
    ConnectInfo(peer_addr): ConnectInfo<SocketAddr>,
    ws: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
    req: Request,
) -> Response {
    let Ok(ws_upgrade) = ws else {
        return handle_http_request(State(state), ConnectInfo(peer_addr), req).await;
    };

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

    state.router.record_inbound_request();
    state
        .router
        .metrics
        .ws_connections_total
        .fetch_add(1, Ordering::Relaxed);

    let Some(initial_route) = state.router.active_route() else {
        return json_error_response(
            StatusCode::BAD_GATEWAY,
            "EDGE_NO_UPSTREAM",
            "No upstream gateway configured in apicloud-edge",
        );
    };

    let path_and_query = req
        .uri()
        .path_and_query()
        .map(|pq| pq.as_str().to_string())
        .unwrap_or_else(|| req.uri().path().to_string());
    let req_headers = req.headers().clone();
    let evict_hmacs = state.models_cache.extract_all_eviction_auth_hmacs(&req_headers);

    // Pre-upgrade upstream WSS handshake: NEVER call `ws_upgrade.on_upgrade(...)` until upstream returns 101!
    let handshake_res = dial_and_handshake_upstream_ws(
        &state,
        initial_route,
        &path_and_query,
        &req_headers,
        &evict_hmacs,
    )
    .await;

    let (upstream_ws, selected_protocol, safe_resp_headers) = match handshake_res {
        Ok(ok) => ok,
        Err(http_err_response) => return http_err_response,
    };

    let mut configured = ws_upgrade
        .max_frame_size(WS_MAX_FRAME_SIZE)
        .max_message_size(WS_MAX_MESSAGE_SIZE)
        .max_write_buffer_size(WS_MAX_WRITE_BUFFER_SIZE);

    if let Some(proto) = selected_protocol {
        configured = configured.protocols([proto]);
    }

    let router_for_relay = Arc::clone(&state.router);
    let shutdown_for_relay = state.shutdown.clone();
    let mut resp = configured.on_upgrade(move |client_ws| async move {
        relay_bidirectional_ws(client_ws, upstream_ws, router_for_relay, shutdown_for_relay).await;
    });

    for (name, val) in safe_resp_headers {
        resp.headers_mut().append(name, val);
    }
    resp
}

type UpstreamWsSocket = tokio_tungstenite::WebSocketStream<crate::ws_tunnel::WsStream>;

// Tiered wall-clock budgets aligned with Codex CLI's `websocket_connect_timeout_ms = 5000`:
// - With a healthy secondary route: primary <= 2200ms + secondary <= 2300ms = 4500ms < 5000ms
//   so failover completes BEFORE Codex gives up and falls back to HTTP SSE!
// - Without a secondary route: single route gets up to 4500ms.
// - Prewarmed TLS tunnel 101 handshake gets at most 1200ms so a silent NAT/proxy blackhole on an
//   idle tunnel fails fast and redials fresh within the remaining primary hop budget.
const WS_PRIMARY_HOP_WITH_FALLBACK_BUDGET: Duration = Duration::from_millis(2_200);
const WS_SECONDARY_HOP_BUDGET: Duration = Duration::from_millis(2_300);
const WS_SINGLE_ROUTE_HOP_BUDGET: Duration = Duration::from_millis(4_500);
const WS_WARM_SLOT_HANDSHAKE_TIMEOUT: Duration = Duration::from_millis(1_200);

async fn dial_and_handshake_upstream_ws(
    state: &EdgeAppState,
    initial_route: RouteHandle,
    path_and_query: &str,
    client_headers: &HeaderMap,
    evict_hmacs: &[[u8; 32]],
) -> Result<(UpstreamWsSocket, Option<String>, Vec<(HeaderName, HeaderValue)>), Response> {
    let mut active = initial_route;
    let ws_cfg = upstream_ws_config();

    for route_attempt in 0..2 {
        let has_secondary =
            route_attempt == 0 && state.router.secondary_route(&active.id).is_some();
        let hop_budget = if route_attempt == 0 {
            if has_secondary {
                WS_PRIMARY_HOP_WITH_FALLBACK_BUDGET
            } else {
                WS_SINGLE_ROUTE_HOP_BUDGET
            }
        } else {
            WS_SECONDARY_HOP_BUDGET
        };
        let hop_deadline = tokio::time::Instant::now() + hop_budget;

        let key = WsTransportKey {
            upstream: active.upstream.clone(),
            route_id: active.id.clone(),
        };
        let prewarmed = state.router.ws_transport_pool.take_fresh(&key);

        let attempt_res = if let Some(warm_stream) = prewarmed {
            let req = build_upstream_ws_request(
                &active.upstream,
                path_and_query,
                client_headers,
                state.router.instance_id(),
            )?;
            let warm_timeout = WS_WARM_SLOT_HANDSHAKE_TIMEOUT
                .min(hop_deadline.saturating_duration_since(tokio::time::Instant::now()));
            let hs = tokio::time::timeout(
                warm_timeout,
                tokio_tungstenite::client_async_with_config(req, warm_stream, Some(ws_cfg)),
            )
            .await
            .unwrap_or_else(|_| Err(WsError::Io(std::io::Error::from(ErrorKind::TimedOut))));
            match hs {
                Ok(ok) => {
                    state
                        .router
                        .metrics
                        .ws_prewarm_hits
                        .fetch_add(1, Ordering::Relaxed);
                    Ok(ok)
                }
                Err(ref err) if is_prewarm_stale_ws_error(err) => {
                    // Peer silently FIN'd or NAT-blackholed idle pre-warmed tunnel (0 application frames
                    // sent) -> transparently fall back to a fresh dial once within remaining hop budget!
                    debug!(route = %active.id, error = %err, "Pre-warmed WS tunnel went stale before 101; redialing fresh");
                    fresh_ws_handshake(
                        &active,
                        path_and_query,
                        client_headers,
                        state.router.instance_id(),
                        &active.tls_ctx,
                        ws_cfg,
                        hop_deadline,
                    )
                    .await
                }
                Err(other) => Err(other),
            }
        } else {
            fresh_ws_handshake(
                &active,
                path_and_query,
                client_headers,
                state.router.instance_id(),
                &active.tls_ctx,
                ws_cfg,
                hop_deadline,
            )
            .await
        };

        match attempt_res {
            Ok((ws_stream, resp)) => {
                state.router.record_request_success(&active.id);
                // Replenish-on-Take: immediately pre-warm 1 fresh TLS tunnel slot asynchronously
                // so the next Codex WS session also skips cold TCP+Proxy+TLS handshake latency!
                state.router.prewarm_active_ws_tunnel();
                let selected_protocol = resp
                    .headers()
                    .get(header::SEC_WEBSOCKET_PROTOCOL)
                    .and_then(|v| v.to_str().ok())
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());
                let safe_headers = extract_safe_ws_upgrade_response_headers(resp.headers());
                return Ok((ws_stream, selected_protocol, safe_headers));
            }
            Err(WsError::Http(resp)) => {
                // Upstream actively responded with non-101 HTTP status (401/403/426/429/5xx):
                // preserve exact status, cleaned headers, and bounded JSON body so Codex handles
                // 426 WS_FALLBACK_TO_HTTP and diagnostics accurately.
                state.router.record_request_success(&active.id);
                return Err(build_non_101_ws_error_response(state, *resp, evict_hmacs));
            }
            Err(_transport_err) => {
                state.router.record_transport_error(&active.id).await;
                if route_attempt == 0
                    && let Some(sec) = state.router.secondary_route(&active.id)
                {
                    active = sec;
                    continue;
                }
                return Err(json_error_response(
                    StatusCode::BAD_GATEWAY,
                    "UPSTREAM_WS_DIAL_FAILED",
                    "Failed to establish upstream WebSocket connection",
                ));
            }
        }
    }

    Err(json_error_response(
        StatusCode::BAD_GATEWAY,
        "UPSTREAM_WS_DIAL_FAILED",
        "Failed to establish upstream WebSocket connection",
    ))
}

async fn fresh_ws_handshake(
    route: &RouteHandle,
    path_and_query: &str,
    client_headers: &HeaderMap,
    instance_id: &str,
    tls_ctx: &crate::tls::SharedTlsContext,
    ws_cfg: WebSocketConfig,
    hop_deadline: tokio::time::Instant,
) -> Result<
    (
        UpstreamWsSocket,
        tokio_tungstenite::tungstenite::handshake::client::Response,
    ),
    WsError,
> {
    let dial_rem = hop_deadline.saturating_duration_since(tokio::time::Instant::now());
    if dial_rem.is_zero() {
        return Err(WsError::Io(std::io::Error::from(ErrorKind::TimedOut)));
    }
    let stream = dial_ws_transport(
        &route.upstream,
        route.proxy_url.as_deref(),
        tls_ctx,
        dial_rem,
    )
    .await
    .map_err(|e| WsError::Io(std::io::Error::other(e.to_string())))?;

    let req = build_upstream_ws_request(&route.upstream, path_and_query, client_headers, instance_id)
        .map_err(|_| WsError::Io(std::io::Error::other("invalid upstream WS URL")))?;

    let hs_rem = hop_deadline.saturating_duration_since(tokio::time::Instant::now());
    if hs_rem.is_zero() {
        return Err(WsError::Io(std::io::Error::from(ErrorKind::TimedOut)));
    }
    tokio::time::timeout(
        hs_rem,
        tokio_tungstenite::client_async_with_config(req, stream, Some(ws_cfg)),
    )
    .await
    .unwrap_or_else(|_| Err(WsError::Io(std::io::Error::from(ErrorKind::TimedOut))))
}

fn is_prewarm_stale_ws_error(err: &WsError) -> bool {
    match err {
        WsError::Io(e) => matches!(
            e.kind(),
            ErrorKind::UnexpectedEof
                | ErrorKind::BrokenPipe
                | ErrorKind::ConnectionReset
                | ErrorKind::ConnectionAborted
                | ErrorKind::TimedOut
        ),
        WsError::ConnectionClosed | WsError::AlreadyClosed => true,
        WsError::Protocol(
            ProtocolError::HandshakeIncomplete | ProtocolError::ResetWithoutClosingHandshake,
        ) => true,
        _ => false,
    }
}

#[allow(clippy::result_large_err)]
fn build_upstream_ws_request(
    upstream_origin: &str,
    path_and_query: &str,
    client_headers: &HeaderMap,
    instance_id: &str,
) -> Result<http::Request<()>, Response> {
    let parsed = Url::parse(upstream_origin).map_err(|_| {
        json_error_response(
            StatusCode::BAD_GATEWAY,
            "INVALID_UPSTREAM_URL",
            "Configured upstream URL is invalid",
        )
    })?;
    let ws_scheme = match parsed.scheme() {
        "https" | "wss" => "wss",
        _ => "ws",
    };
    let host = parsed.host_str().unwrap_or("127.0.0.1");
    let host_hdr = match parsed.port() {
        Some(p) => format!("{host}:{p}"),
        None => host.to_string(),
    };
    let full_ws_url = format!("{ws_scheme}://{host_hdr}{path_and_query}");

    let mut builder = http::Request::builder()
        .method("GET")
        .uri(&full_ws_url)
        .header(header::HOST, &host_hdr)
        .header(header::CONNECTION, "Upgrade")
        .header(header::UPGRADE, "websocket")
        .header(header::SEC_WEBSOCKET_VERSION, "13")
        .header(header::SEC_WEBSOCKET_KEY, generate_key())
        .header(EDGE_LOOP_HEADER, instance_id);

    for (name, val) in client_headers {
        let lower = name.as_str();
        // Strip hop-by-hop headers, client WS handshake keys, and `sec-websocket-extensions`
        // (strips `permessage-deflate` to prevent RSV1=1 `Protocol(RsvNonZero)` crashes).
        // Explicitly PRESERVES `sec-websocket-protocol` and all Codex/auth/sticky headers.
        if is_hop_by_hop_header(name)
            || matches!(
                lower,
                "sec-websocket-key"
                    | "sec-websocket-version"
                    | "sec-websocket-accept"
                    | "sec-websocket-extensions"
            )
        {
            continue;
        }
        builder = builder.header(name, val);
    }

    builder.body(()).map_err(|_| {
        json_error_response(
            StatusCode::BAD_GATEWAY,
            "UPSTREAM_WS_REQUEST_ERROR",
            "Failed to build upstream WebSocket handshake request",
        )
    })
}

fn extract_safe_ws_upgrade_response_headers(src: &HeaderMap) -> Vec<(HeaderName, HeaderValue)> {
    let mut out = Vec::new();
    for (name, val) in src {
        if is_hop_by_hop_header(name) {
            continue;
        }
        let lower = name.as_str();
        if lower == "x-request-id"
            || lower == "cf-ray"
            || lower.starts_with("x-codex-")
            || lower.starts_with("openai-")
        {
            out.push((name.clone(), val.clone()));
        }
    }
    out
}

fn build_non_101_ws_error_response(
    state: &EdgeAppState,
    resp: http::Response<Option<Vec<u8>>>,
    evict_hmacs: &[[u8; 32]],
) -> Response {
    let status = resp.status();
    let enc = resp
        .headers()
        .get(header::CONTENT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .map(ToString::to_string);
    let mut raw_body = resp.body().clone().unwrap_or_default();
    let was_truncated = raw_body.len() > MAX_NON_101_ERROR_BODY_BYTES;
    if was_truncated {
        raw_body.truncate(MAX_NON_101_ERROR_BODY_BYTES);
    }

    if !evict_hmacs.is_empty()
        && (status == StatusCode::UNAUTHORIZED
            || (status == StatusCode::FORBIDDEN
                && inspect_403_body_for_revocation(
                    enc.as_deref(),
                    &raw_body[..raw_body.len().min(crate::models_cache::MAX_403_INSPECT_BYTES)],
                )))
    {
        state.models_cache.evict_all_hmacs(evict_hmacs);
    }

    let mut builder = Response::builder().status(status);
    let dst = builder.headers_mut().unwrap();
    for (name, val) in resp.headers() {
        // Strip hop-by-hop + Content-Length (recomputed accurately below),
        // and strip Content-Encoding if the error body was truncated (prevents downstream decode errors),
        // BUT keep `Upgrade` header on `426 Upgrade Required`!
        if (is_hop_by_hop_header(name)
            && !(status == StatusCode::UPGRADE_REQUIRED && name == header::UPGRADE))
            || name == header::CONTENT_LENGTH
            || (was_truncated && name == header::CONTENT_ENCODING)
        {
            continue;
        }
        dst.append(name.clone(), val.clone());
    }
    dst.insert(
        header::CONTENT_LENGTH,
        HeaderValue::from_str(&raw_body.len().to_string()).unwrap(),
    );
    builder
        .body(Body::from(raw_body))
        .unwrap_or_else(|_| StatusCode::BAD_GATEWAY.into_response())
}

const WS_HALF_CLOSE_DRAIN_TIMEOUT: Duration = Duration::from_millis(2_500);

/// Full-duplex WebSocket relay using two independent tasks:
/// - Eliminates bidirectional backpressure deadlocks
/// - Calls `touch_traffic_activity()` (never inflating `requests_total` per WS frame)
/// - Preserves RFC 6455 half-close tail frames with a 2.5s drain window when one side finishes first
/// - Listens to `shutdown` and sends Close(1001 GoingAway) so daemon restarts never hang into SIGKILL
async fn relay_bidirectional_ws(
    client_ws: WebSocket,
    upstream_ws: UpstreamWsSocket,
    router: Arc<crate::router::RouteManager>,
    shutdown: CancellationToken,
) {
    let (mut c_sink, mut c_stream) = client_ws.split();
    let (mut u_sink, mut u_stream) = upstream_ws.split();

    let r_c2u = Arc::clone(&router);
    let sd_c2u = shutdown.clone();
    let mut c2u = tokio::spawn(async move {
        let mut graceful_close_forwarded = false;
        loop {
            tokio::select! {
                _ = sd_c2u.cancelled() => {
                    let _ = u_sink
                        .send(TungMsg::Close(Some(TungCloseFrame {
                            code: TungCloseCode::Away,
                            reason: "edge daemon shutting down".into(),
                        })))
                        .await;
                    break;
                }
                next = c_stream.next() => {
                    match next {
                        Some(Ok(msg)) => {
                            r_c2u.touch_traffic_activity();
                            let is_close = matches!(msg, AxumMsg::Close(_));
                            if let Some(t_msg) = axum_to_tung_msg(msg)
                                && u_sink.send(t_msg).await.is_err()
                            {
                                break;
                            }
                            if is_close {
                                // `send()` already flushed the Close frame; avoid calling `u_sink.close()`
                                // here so we do not trigger TLS close_notify / TCP FIN before upstream
                                // finishes draining tail frames or Close ACK within WS_HALF_CLOSE_DRAIN_TIMEOUT.
                                graceful_close_forwarded = true;
                                break;
                            }
                        }
                        Some(Err(_)) | None => {
                            let _ = u_sink.send(TungMsg::Close(None)).await;
                            break;
                        }
                    }
                }
            }
        }
        if !graceful_close_forwarded {
            let _ = u_sink.close().await;
        }
    });

    let r_u2c = router;
    let sd_u2c = shutdown;
    let mut u2c = tokio::spawn(async move {
        let mut graceful_close_forwarded = false;
        loop {
            tokio::select! {
                _ = sd_u2c.cancelled() => {
                    let _ = c_sink
                        .send(AxumMsg::Close(Some(AxumCloseFrame {
                            code: 1001,
                            reason: "edge daemon shutting down".into(),
                        })))
                        .await;
                    break;
                }
                next = u_stream.next() => {
                    match next {
                        Some(Ok(msg)) => {
                            r_u2c.touch_traffic_activity();
                            let is_close = matches!(msg, TungMsg::Close(_));
                            if let Some(a_msg) = tung_to_axum_msg(msg)
                                && c_sink.send(a_msg).await.is_err()
                            {
                                break;
                            }
                            if is_close {
                                graceful_close_forwarded = true;
                                break;
                            }
                        }
                        Some(Err(_)) | None => {
                            let _ = c_sink.send(AxumMsg::Close(None)).await;
                            break;
                        }
                    }
                }
            }
        }
        if !graceful_close_forwarded {
            let _ = c_sink.close().await;
        }
    });

    tokio::select! {
        _ = &mut c2u => {
            if tokio::time::timeout(WS_HALF_CLOSE_DRAIN_TIMEOUT, &mut u2c).await.is_err() {
                u2c.abort();
            }
        }
        _ = &mut u2c => {
            if tokio::time::timeout(WS_HALF_CLOSE_DRAIN_TIMEOUT, &mut c2u).await.is_err() {
                c2u.abort();
            }
        }
    }
}

fn axum_to_tung_msg(msg: AxumMsg) -> Option<TungMsg> {
    match msg {
        AxumMsg::Text(t) => Some(TungMsg::Text(t.as_str().into())),
        AxumMsg::Binary(b) => Some(TungMsg::Binary(b)),
        AxumMsg::Ping(p) => Some(TungMsg::Ping(p)),
        AxumMsg::Pong(p) => Some(TungMsg::Pong(p)),
        AxumMsg::Close(frame) => Some(TungMsg::Close(frame.map(|f| TungCloseFrame {
            code: TungCloseCode::from(f.code),
            reason: f.reason.as_str().into(),
        }))),
    }
}

fn tung_to_axum_msg(msg: TungMsg) -> Option<AxumMsg> {
    match msg {
        TungMsg::Text(t) => Some(AxumMsg::Text(t.as_str().into())),
        TungMsg::Binary(b) => Some(AxumMsg::Binary(b)),
        TungMsg::Ping(p) => Some(AxumMsg::Ping(p)),
        TungMsg::Pong(p) => Some(AxumMsg::Pong(p)),
        TungMsg::Close(frame) => Some(AxumMsg::Close(frame.map(|f| AxumCloseFrame {
            code: f.code.into(),
            reason: f.reason.as_str().into(),
        }))),
        TungMsg::Frame(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_build_upstream_ws_request_preserves_protocol_and_strips_extensions() {
        let mut h = HeaderMap::new();
        h.insert(
            header::SEC_WEBSOCKET_PROTOCOL,
            HeaderValue::from_static("openai-beta.responses.v1"),
        );
        h.insert(
            HeaderName::from_static("sec-websocket-extensions"),
            HeaderValue::from_static("permessage-deflate; client_max_window_bits"),
        );
        h.insert(
            HeaderName::from_static("session_id"),
            HeaderValue::from_static("sess-123"),
        );
        h.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer sk-test"),
        );

        let req = build_upstream_ws_request(
            "https://api.example.com",
            "/v1/responses",
            &h,
            "inst-abc",
        )
        .unwrap();
        assert_eq!(req.uri().to_string(), "wss://api.example.com/v1/responses");
        assert_eq!(
            req.headers().get(header::SEC_WEBSOCKET_PROTOCOL).unwrap(),
            "openai-beta.responses.v1"
        );
        assert!(req.headers().get("sec-websocket-extensions").is_none());
        assert_eq!(req.headers().get("session_id").unwrap(), "sess-123");
        assert_eq!(req.headers().get(EDGE_LOOP_HEADER).unwrap(), "inst-abc");
    }
}
