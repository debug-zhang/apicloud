use std::future::IntoFuture as _;
use std::net::SocketAddr;
use std::time::Duration;

use anyhow::bail;
use axum::Router;
use axum::extract::DefaultBodyLimit;
use axum::routing::get;
use axum::serve::ListenerExt;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use tracing::warn;

use crate::http_proxy::{EdgeAppState, handle_http_request};
use crate::ws_proxy::handle_responses_get;

const GRACEFUL_SHUTDOWN_HARD_CAP: Duration = Duration::from_secs(3);

pub fn build_edge_router(state: EdgeAppState) -> Router {
    Router::new()
        .route(
            "/v1/responses",
            get(handle_responses_get).post(handle_http_request),
        )
        .route(
            "/responses",
            get(handle_responses_get).post(handle_http_request),
        )
        .route(
            "/backend-api/codex/responses",
            get(handle_responses_get).post(handle_http_request),
        )
        .fallback(handle_http_request)
        .layer(DefaultBodyLimit::disable())
        .with_state(state)
}

pub async fn bind_loopback_listener(addr: SocketAddr) -> anyhow::Result<TcpListener> {
    if !addr.ip().is_loopback() {
        bail!("refusing to bind non-loopback address {addr}");
    }
    let listener = TcpListener::bind(addr).await?;
    Ok(listener)
}

pub async fn serve_edge_http(
    listener: TcpListener,
    state: EdgeAppState,
    shutdown: CancellationToken,
) -> anyhow::Result<()> {
    // Enable TCP_NODELAY on every accepted loopback socket to eliminate Nagle + Delayed ACK jitter
    // for low-latency SSE token chunks and small WebSocket frames.
    let nodelay_listener = listener.tap_io(|tcp_stream| {
        let _ = tcp_stream.set_nodelay(true);
    });
    let app = build_edge_router(state);
    let graceful_token = shutdown.clone();
    let mut serve_fut = Box::pin(
        axum::serve(
            nodelay_listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async move {
            graceful_token.cancelled().await;
        })
        .into_future(),
    );

    tokio::select! {
        res = &mut serve_fut => {
            res?;
            Ok(())
        }
        _ = shutdown.cancelled() => {
            // Bound drain wait so lingering upgraded WS/SSE sockets never stall launchd restarts into 20s SIGKILL.
            match tokio::time::timeout(GRACEFUL_SHUTDOWN_HARD_CAP, serve_fut).await {
                Ok(res) => {
                    res?;
                    Ok(())
                }
                Err(_) => {
                    warn!("Graceful HTTP/WS drain hit 3s hard cap; exiting cleanly to release port");
                    Ok(())
                }
            }
        }
    }
}
