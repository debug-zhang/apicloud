use std::io::ErrorKind;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::Ordering;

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
use tracing::debug;
use url::Url;

use crate::http_proxy::{
    EdgeAppState, handle_http_request, is_hop_by_hop_header, json_error_response,
};
use crate::models_cache::inspect_403_body_for_revocation;
use crate::router::{EDGE_LOOP_HEADER, RouteHandle};
use crate::ws_tunnel::{WS_TUNNEL_CONNECT_TIMEOUT, WsTransportKey, dial_ws_transport};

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

    state.router.mark_traffic_activity();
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
    let auth_hmac = state.models_cache.auth_hmac_from_headers(&req_headers);

    // Pre-upgrade upstream WSS handshake: NEVER call `ws_upgrade.on_upgrade(...)` until upstream returns 101!
    let handshake_res = dial_and_handshake_upstream_ws(
        &state,
        initial_route,
        &path_and_query,
        &req_headers,
        auth_hmac,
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
    let mut resp = configured.on_upgrade(move |client_ws| async move {
        relay_bidirectional_ws(client_ws, upstream_ws, router_for_relay).await;
    });

    for (name, val) in safe_resp_headers {
        resp.headers_mut().append(name, val);
    }
    resp
}

type UpstreamWsSocket = tokio_tungstenite::WebSocketStream<crate::ws_tunnel::WsStream>;

async fn dial_and_handshake_upstream_ws(
    state: &EdgeAppState,
    initial_route: RouteHandle,
    path_and_query: &str,
    client_headers: &HeaderMap,
    auth_hmac: Option<[u8; 32]>,
) -> Result<(UpstreamWsSocket, Option<String>, Vec<(HeaderName, HeaderValue)>), Response> {
    let mut active = initial_route;
    let tls_ctx = state.router.tls_context();
    let ws_cfg = upstream_ws_config();

    for route_attempt in 0..2 {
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
            let hs = tokio::time::timeout(
                WS_TUNNEL_CONNECT_TIMEOUT,
                tokio_tungstenite::client_async_with_config(req, warm_stream, Some(ws_cfg)),
            )
            .await
            .unwrap_or_else(|_| Err(WsError::Io(std::io::Error::from(ErrorKind::TimedOut))));
            match hs
            {
                Ok(ok) => {
                    state
                        .router
                        .metrics
                        .ws_prewarm_hits
                        .fetch_add(1, Ordering::Relaxed);
                    Ok(ok)
                }
                Err(ref err) if is_prewarm_stale_ws_error(err) => {
                    // Peer silently FIN'd idle pre-warmed tunnel (during write or before reading 101 headers;
                    // 0 application frames sent) -> transparently fall back to a fresh dial once!
                    debug!(route = %active.id, error = %err, "Pre-warmed WS tunnel went stale before 101; redialing fresh");
                    fresh_ws_handshake(
                        &active,
                        path_and_query,
                        client_headers,
                        state.router.instance_id(),
                        &tls_ctx,
                        ws_cfg,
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
                &tls_ctx,
                ws_cfg,
            )
            .await
        };

        match attempt_res {
            Ok((ws_stream, resp)) => {
                state.router.record_request_success(&active.id);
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
                return Err(build_non_101_ws_error_response(state, *resp, auth_hmac));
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
) -> Result<
    (
        UpstreamWsSocket,
        tokio_tungstenite::tungstenite::handshake::client::Response,
    ),
    WsError,
> {
    let stream = dial_ws_transport(
        &route.upstream,
        route.proxy_url.as_deref(),
        tls_ctx,
        WS_TUNNEL_CONNECT_TIMEOUT,
    )
    .await
    .map_err(|e| WsError::Io(std::io::Error::other(e.to_string())))?;

    let req = build_upstream_ws_request(&route.upstream, path_and_query, client_headers, instance_id)
        .map_err(|_| WsError::Io(std::io::Error::other("invalid upstream WS URL")))?;

    tokio::time::timeout(
        WS_TUNNEL_CONNECT_TIMEOUT,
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
    const ALLOWED: &[&str] = &[
        "x-codex-websocket-max-message-bytes",
        "x-request-id",
        "cf-ray",
        "openai-processing-ms",
    ];
    let mut out = Vec::new();
    for (name, val) in src {
        if ALLOWED.contains(&name.as_str()) {
            out.push((name.clone(), val.clone()));
        }
    }
    out
}

fn build_non_101_ws_error_response(
    state: &EdgeAppState,
    resp: http::Response<Option<Vec<u8>>>,
    auth_hmac: Option<[u8; 32]>,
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

    if let Some(ah) = auth_hmac
        && (status == StatusCode::UNAUTHORIZED
            || (status == StatusCode::FORBIDDEN
                && inspect_403_body_for_revocation(enc.as_deref(), &raw_body)))
    {
        state.models_cache.evict_by_auth_hmac(&ah);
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

/// Full-duplex WebSocket relay using two independent tasks (prevents bidirectional backpressure
/// deadlocks) while continuously refreshing router traffic activity for long-lived WS sessions.
async fn relay_bidirectional_ws(
    client_ws: WebSocket,
    upstream_ws: UpstreamWsSocket,
    router: Arc<crate::router::RouteManager>,
) {
    let (mut c_sink, mut c_stream) = client_ws.split();
    let (mut u_sink, mut u_stream) = upstream_ws.split();

    let r_c2u = Arc::clone(&router);
    let mut c2u = tokio::spawn(async move {
        while let Some(next) = c_stream.next().await {
            match next {
                Ok(msg) => {
                    r_c2u.mark_traffic_activity();
                    let is_close = matches!(msg, AxumMsg::Close(_));
                    if let Some(t_msg) = axum_to_tung_msg(msg)
                        && u_sink.send(t_msg).await.is_err()
                    {
                        break;
                    }
                    if is_close {
                        break;
                    }
                }
                Err(_) => {
                    let _ = u_sink.send(TungMsg::Close(None)).await;
                    break;
                }
            }
        }
        let _ = u_sink.close().await;
    });

    let r_u2c = router;
    let mut u2c = tokio::spawn(async move {
        while let Some(next) = u_stream.next().await {
            match next {
                Ok(msg) => {
                    r_u2c.mark_traffic_activity();
                    let is_close = matches!(msg, TungMsg::Close(_));
                    if let Some(a_msg) = tung_to_axum_msg(msg)
                        && c_sink.send(a_msg).await.is_err()
                    {
                        break;
                    }
                    if is_close {
                        break;
                    }
                }
                Err(_) => {
                    let _ = c_sink.send(AxumMsg::Close(None)).await;
                    break;
                }
            }
        }
        let _ = c_sink.close().await;
    });

    tokio::select! {
        _ = &mut c2u => {
            u2c.abort();
        }
        _ = &mut u2c => {
            c2u.abort();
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
