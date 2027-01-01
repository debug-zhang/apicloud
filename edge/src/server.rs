use std::net::SocketAddr;

use anyhow::bail;
use axum::Router;
use axum::extract::DefaultBodyLimit;
use axum::routing::get;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

use crate::http_proxy::{EdgeAppState, handle_http_request};
use crate::ws_proxy::handle_responses_get;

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
    let app = build_edge_router(state);
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        shutdown.cancelled().await;
    })
    .await?;
    Ok(())
}
