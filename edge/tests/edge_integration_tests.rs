use std::io::Write;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Bytes;
use axum::extract::ws::rejection::WebSocketUpgradeRejection;
use axum::extract::ws::{Message as AxumWsMsg, WebSocketUpgrade};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use futures_util::{SinkExt, StreamExt};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message as TungMsg;
use tokio_util::sync::CancellationToken;

use apicloud_edge::codex_cfg::{LoopbackQuadCheck, verify_loopback_four_tuple_direct};
use apicloud_edge::config::{EdgeConfig, RouteMode};
use apicloud_edge::ctl::{CtlRequest, CtlResponse, send_ctl_request, serve_ctl_uds};
use apicloud_edge::http_proxy::EdgeAppState;
use apicloud_edge::models_cache::ModelsCache;
use apicloud_edge::proxy_macos::{EnvProxySnapshot, ScutilProxyState, SystemProxyProvider};
use apicloud_edge::router::{EDGE_LOOP_HEADER, RouteManager};
use apicloud_edge::server::{bind_loopback_listener, serve_edge_http};
use apicloud_edge::tls::SharedTlsContext;

struct NoopProxyProvider;
impl SystemProxyProvider for NoopProxyProvider {
    fn query(&self) -> ScutilProxyState {
        ScutilProxyState::default()
    }
}

struct RunningEdge {
    addr: SocketAddr,
    cfg_path: std::path::PathBuf,
    sock_path: std::path::PathBuf,
    state: EdgeAppState,
    shutdown: CancellationToken,
    _tmp: tempfile::TempDir,
}

impl Drop for RunningEdge {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

async fn start_edge_instance(
    mut cfg: EdgeConfig,
    pool_idle_timeout: Duration,
) -> RunningEdge {
    let tmp = tempfile::tempdir().unwrap();
    let cfg_path = tmp.path().join("config.toml");
    let sock_path = tmp.path().join("ctl.sock");
    cfg.listen_addr = "127.0.0.1:0".to_string();
    let tls_ctx = SharedTlsContext::load_native().unwrap();

    let listener = bind_loopback_listener("127.0.0.1:0".parse().unwrap())
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    cfg.listen_addr = addr.to_string();
    cfg.save_atomic(&cfg_path).unwrap();

    let router = Arc::new(
        RouteManager::with_pool_idle_timeout(
            cfg.clone(),
            addr,
            tls_ctx,
            EnvProxySnapshot::default(),
            Arc::new(NoopProxyProvider),
            pool_idle_timeout,
        )
        .unwrap(),
    );
    let cache = Arc::new(ModelsCache::new(
        Duration::from_secs(cfg.models_soft_ttl_secs),
        Duration::from_secs(cfg.models_hard_ttl_secs),
    ));
    let shutdown = CancellationToken::new();
    let state = EdgeAppState::new_with_shutdown(router, cache, shutdown.clone());

    let http_st = state.clone();
    let http_sd = shutdown.clone();
    tokio::spawn(async move {
        let _ = serve_edge_http(listener, http_st, http_sd).await;
    });

    let uds_st = state.clone();
    let uds_sd = shutdown.clone();
    let uds_sock = sock_path.clone();
    let uds_cfg = cfg_path.clone();
    tokio::spawn(async move {
        let _ = serve_ctl_uds(uds_sock, uds_cfg, uds_st, uds_sd).await;
    });

    let deadline = Instant::now() + Duration::from_secs(3);
    while !sock_path.exists() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    RunningEdge {
        addr,
        cfg_path,
        sock_path,
        state,
        shutdown,
        _tmp: tmp,
    }
}

#[tokio::test]
async fn test_e2e_zstd_415_fallback_models_swr_403_gzip_eviction_and_loop_508() {
    let models_hits = Arc::new(AtomicUsize::new(0));
    let post_hits = Arc::new(AtomicUsize::new(0));
    let reject_zstd_once = Arc::new(AtomicUsize::new(1));

    let m_hits = Arc::clone(&models_hits);
    let p_hits = Arc::clone(&post_hits);
    let r_zstd = Arc::clone(&reject_zstd_once);

    let mock_upstream = Router::new()
        .route("/health", get(|| async { (StatusCode::OK, [("cf-ray", "1234-nrt")], r#"{"status":"ok"}"#) }))
        .route(
            "/backend-api/codex/models",
            get(move |headers: HeaderMap| {
                let m_hits = Arc::clone(&m_hits);
                async move {
                    m_hits.fetch_add(1, Ordering::SeqCst);
                    if headers.contains_key("anthropic-version") {
                        return (
                            StatusCode::FORBIDDEN,
                            [(header::CONTENT_TYPE, HeaderValue::from_static("application/json"))],
                            r#"{"error":{"code":"CLIENT_NOT_ALLOWED"}}"#.to_string(),
                        )
                            .into_response();
                    }
                    let etag = r#""m-etag-v1""#;
                    if headers
                        .get(header::IF_NONE_MATCH)
                        .and_then(|v| v.to_str().ok())
                        == Some(etag)
                    {
                        return (StatusCode::NOT_MODIFIED, [(header::ETAG, etag)]).into_response();
                    }
                    (
                        StatusCode::OK,
                        [
                            (header::CONTENT_TYPE, HeaderValue::from_static("application/json")),
                            (header::ETAG, HeaderValue::from_static(etag)),
                            (
                                header::VARY,
                                HeaderValue::from_static("Authorization, x-api-key, Accept-Encoding"),
                            ),
                        ],
                        r#"{"object":"list","data":[{"id":"gpt-6.3-astra"}]}"#,
                    )
                        .into_response()
                }
            }),
        )
        .route(
            "/v1/responses",
            post(move |headers: HeaderMap, body: Bytes| {
                let p_hits = Arc::clone(&p_hits);
                let r_zstd = Arc::clone(&r_zstd);
                async move {
                    p_hits.fetch_add(1, Ordering::SeqCst);
                    let enc = headers
                        .get(header::CONTENT_ENCODING)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    if enc == "zstd" {
                        if r_zstd.swap(0, Ordering::SeqCst) == 1 {
                            return (
                                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                                [(header::CONTENT_TYPE, HeaderValue::from_static("application/json"))],
                                r#"{"error":{"code":"UNSUPPORTED_CONTENT_ENCODING"}}"#,
                            )
                                .into_response();
                        }
                        // Verify valid single-frame Zstd decodes cleanly and Content-Length matched
                        let cl: usize = headers
                            .get(header::CONTENT_LENGTH)
                            .and_then(|v| v.to_str().ok())
                            .and_then(|s| s.parse().ok())
                            .unwrap_or(0);
                        assert_eq!(cl, body.len());
                        let decoded = zstd::stream::decode_all(&body[..]).expect("valid zstd");
                        return (
                            StatusCode::OK,
                            [(header::CONTENT_TYPE, HeaderValue::from_static("application/json"))],
                            format!(r#"{{"decoded_len":{},"compressed":true}}"#, decoded.len()),
                        )
                            .into_response();
                    }
                    (
                        StatusCode::OK,
                        [(header::CONTENT_TYPE, HeaderValue::from_static("application/json"))],
                        format!(r#"{{"decoded_len":{},"compressed":false}}"#, body.len()),
                    )
                        .into_response()
                }
            }),
        )
        .route(
            "/v1/responses/input_tokens",
            post(|headers: HeaderMap| async move {
                let mode = headers
                    .get("x-test-403-mode")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                if mode == "client_gate" {
                    return (
                        StatusCode::FORBIDDEN,
                        [(header::CONTENT_TYPE, HeaderValue::from_static("application/json"))],
                        r#"{"error":{"code":"CLIENT_NOT_ALLOWED"}}"#.to_string(),
                    )
                        .into_response();
                }
                if mode == "gzip_revoked" {
                    let payload = format!(
                        r#"{{"error":{{"code":"USER_INACTIVE","pad":"{}"}}}}"#,
                        "x".repeat(9000)
                    );
                    let mut gz = Vec::new();
                    {
                        let mut enc =
                            flate2::write::GzEncoder::new(&mut gz, flate2::Compression::fast());
                        enc.write_all(payload.as_bytes()).unwrap();
                        enc.finish().unwrap();
                    }
                    return (
                        StatusCode::FORBIDDEN,
                        [
                            (header::CONTENT_TYPE, HeaderValue::from_static("application/json")),
                            (header::CONTENT_ENCODING, HeaderValue::from_static("gzip")),
                        ],
                        gz,
                    )
                        .into_response();
                }
                StatusCode::OK.into_response()
            }),
        )
        .route(
            "/v1/images/edits",
            post(|headers: HeaderMap, body: Bytes| async move {
                // Multipart must NEVER be zstd-compressed
                assert!(headers.get(header::CONTENT_ENCODING).is_none());
                (StatusCode::OK, format!("multipart:{}", body.len()))
            }),
        );

    let up_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let up_addr = up_listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(up_listener, mock_upstream).await;
    });

    let cfg = EdgeConfig {
        upstreams: vec![format!("http://{up_addr}")],
        zstd_min_bytes: 1024,
        zstd_max_bytes: 16 * 1024 * 1024,
        models_soft_ttl_secs: 60,
        models_hard_ttl_secs: 180,
        ..Default::default()
    };
    let edge = start_edge_instance(cfg, Duration::from_secs(30)).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let base = format!("http://{}", edge.addr);

    // 1. `/models` cache miss -> hit -> client `If-None-Match` 304 -> Anthropic bypass zero pollution
    let r1 = client
        .get(format!("{base}/backend-api/codex/models"))
        .header("Authorization", "Bearer sk-user-a")
        .header("User-Agent", "codex_cli_rs/0.180.0")
        .send()
        .await
        .unwrap();
    assert_eq!(r1.status(), StatusCode::OK);
    assert_eq!(models_hits.load(Ordering::SeqCst), 1);

    let r2 = client
        .get(format!("{base}/backend-api/codex/models"))
        .header("Authorization", "Bearer sk-user-a")
        .header("User-Agent", "codex_cli_rs/0.180.0")
        .send()
        .await
        .unwrap();
    assert_eq!(r2.status(), StatusCode::OK);
    assert_eq!(models_hits.load(Ordering::SeqCst), 1, "must hit local cache");

    // Client If-None-Match matches cached ETag -> 304 without upstream hit
    let r_304 = client
        .get(format!("{base}/backend-api/codex/models"))
        .header("Authorization", "Bearer sk-user-a")
        .header("User-Agent", "codex_cli_rs/0.180.0")
        .header("If-None-Match", r#"W/"m-etag-v1""#)
        .send()
        .await
        .unwrap();
    assert_eq!(r_304.status(), StatusCode::NOT_MODIFIED);
    assert_eq!(models_hits.load(Ordering::SeqCst), 1);

    // Anthropic header with SAME API key MUST bypass cache and get upstream 403 without evicting user-a!
    let r_anth = client
        .get(format!("{base}/backend-api/codex/models"))
        .header("Authorization", "Bearer sk-user-a")
        .header("User-Agent", "codex_cli_rs/0.180.0")
        .header("anthropic-version", "2023-06-01")
        .send()
        .await
        .unwrap();
    assert_eq!(r_anth.status(), StatusCode::FORBIDDEN);
    assert_eq!(models_hits.load(Ordering::SeqCst), 2);

    // Non-revocation 403 (`CLIENT_NOT_ALLOWED`) on data-plane POST does NOT evict `/models` cache
    let r_cg = client
        .post(format!("{base}/v1/responses/input_tokens"))
        .header("Authorization", "Bearer sk-user-a")
        .header("x-test-403-mode", "client_gate")
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(r_cg.status(), StatusCode::FORBIDDEN);
    let r_still_cached = client
        .get(format!("{base}/backend-api/codex/models"))
        .header("Authorization", "Bearer sk-user-a")
        .header("User-Agent", "codex_cli_rs/0.180.0")
        .send()
        .await
        .unwrap();
    assert_eq!(r_still_cached.status(), StatusCode::OK);
    assert_eq!(models_hits.load(Ordering::SeqCst), 2, "still cached");

    // Gzip-compressed real revocation 403 (`USER_INACTIVE`, > 8 KiB) MUST evict cache AND stream intact!
    let r_rev = client
        .post(format!("{base}/v1/responses/input_tokens"))
        .header("Authorization", "Bearer sk-user-a")
        .header("x-test-403-mode", "gzip_revoked")
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(r_rev.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        r_rev.headers().get(header::CONTENT_ENCODING).unwrap(),
        "gzip"
    );
    let gz_bytes = r_rev.bytes().await.unwrap();
    let mut dec_txt = String::new();
    flate2::read::MultiGzDecoder::new(&gz_bytes[..])
        .read_to_string(&mut dec_txt)
        .unwrap();
    assert!(dec_txt.contains("USER_INACTIVE") && dec_txt.len() > 9000);

    // Next /models request MUST miss cache and hit upstream (count 2 -> 3)
    let r_after_evict = client
        .get(format!("{base}/backend-api/codex/models"))
        .header("Authorization", "Bearer sk-user-a")
        .header("User-Agent", "codex_cli_rs/0.180.0")
        .send()
        .await
        .unwrap();
    assert_eq!(r_after_evict.status(), StatusCode::OK);
    assert_eq!(models_hits.load(Ordering::SeqCst), 3);

    // 2. Zstd 415 transparent plaintext retry + subsequent confirmed zstd compression
    let big_json = format!(r#"{{"input":"{}"}}"#, "A".repeat(16_384));
    let rp1 = client
        .post(format!("{base}/v1/responses"))
        .header("Content-Type", "application/json")
        .body(big_json.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(rp1.status(), StatusCode::OK);
    let rp1_txt = rp1.text().await.unwrap();
    assert!(rp1_txt.contains("\"compressed\":false"), "415 must retry plaintext: {rp1_txt}");
    assert_eq!(post_hits.load(Ordering::SeqCst), 2, "415 + plaintext retry");

    // Reset upstream zstd flag to Confirmed and confirm next POST compresses cleanly
    edge.state
        .router
        .mark_zstd_confirmed(&format!("http://{up_addr}"));
    let rp2 = client
        .post(format!("{base}/v1/responses"))
        .header("Content-Type", "application/json")
        .body(big_json.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(rp2.status(), StatusCode::OK);
    let rp2_txt = rp2.text().await.unwrap();
    assert!(rp2_txt.contains("\"compressed\":true"), "expected zstd upload: {rp2_txt}");
    assert!(rp2_txt.contains(&format!("\"decoded_len\":{}", big_json.len())));

    // 3. Multipart upload is never compressed
    let mp_body = vec![b'P'; 16_384];
    let r_mp = client
        .post(format!("{base}/v1/images/edits"))
        .header("Content-Type", "multipart/form-data; boundary=xyz")
        .body(mp_body)
        .send()
        .await
        .unwrap();
    assert_eq!(r_mp.status(), StatusCode::OK);
    assert_eq!(r_mp.text().await.unwrap(), "multipart:16384");

    // 4. Dynamic loop header -> 508 Loop Detected
    let r_loop = client
        .get(format!("{base}/health"))
        .header(EDGE_LOOP_HEADER, edge.state.router.instance_id())
        .send()
        .await
        .unwrap();
    assert_eq!(r_loop.status(), StatusCode::LOOP_DETECTED);

    // 5. UDS status + bench + set route mode
    let st = send_ctl_request(&edge.sock_path, &CtlRequest::Status)
        .await
        .unwrap();
    match st {
        CtlResponse::Status(payload) => {
            assert_eq!(payload.metrics.models_cache_hits, 3);
            assert_eq!(payload.metrics.zstd_compressed_requests, 1);
            assert!(payload.metrics.zstd_compressed_bytes < payload.metrics.zstd_raw_bytes / 5);
        }
        other => panic!("unexpected UDS status: {other:?}"),
    }
    let bench = send_ctl_request(&edge.sock_path, &CtlRequest::Bench)
        .await
        .unwrap();
    match bench {
        CtlResponse::Bench { routes } => {
            assert_eq!(routes.len(), 1);
            assert_eq!(routes[0].cf_pop.as_deref(), Some("NRT"));
        }
        other => panic!("unexpected bench response: {other:?}"),
    }
    let set_mode = send_ctl_request(
        &edge.sock_path,
        &CtlRequest::SetRouteMode {
            mode: RouteMode::Direct,
        },
    )
    .await
    .unwrap();
    assert!(matches!(set_mode, CtlResponse::Ok { .. }));
}

use std::io::Read as _;

#[tokio::test]
async fn test_e2e_ws_pre_upgrade_426_protocol_prewarm_hit_and_stale_redial() {
    let ws_mode = Arc::new(AtomicUsize::new(0)); // 0=ok 101, 1=426 fallback
    let mode_bg = Arc::clone(&ws_mode);

    let mock_upstream = Router::new()
        .route("/backend-api/codex/models", get(|| async { (StatusCode::OK, r#"{"data":[]}"#) }))
        .route(
            "/v1/responses",
            get(move |ws: Result<WebSocketUpgrade, WebSocketUpgradeRejection>, headers: HeaderMap| {
                let mode_bg = Arc::clone(&mode_bg);
                async move {
                    let Ok(ws) = ws else {
                        return (StatusCode::OK, "plain-get-ok").into_response();
                    };
                    // Verify `Sec-WebSocket-Extensions` was stripped and `session_id` preserved!
                    assert!(headers.get("sec-websocket-extensions").is_none());
                    assert_eq!(
                        headers.get("session_id").and_then(|v| v.to_str().ok()),
                        Some("sess-real-42")
                    );
                    if mode_bg.load(Ordering::SeqCst) == 1 {
                        return Response::builder()
                            .status(StatusCode::UPGRADE_REQUIRED)
                            .header(header::UPGRADE, "HTTP/1.1")
                            .header(header::CONTENT_TYPE, "application/json")
                            .body(axum::body::Body::from(
                                r#"{"error":{"code":"WS_FALLBACK_TO_HTTP"}}"#,
                            ))
                            .unwrap();
                    }
                    let mut resp = ws
                        .protocols(["openai-beta.responses.v1"])
                        .on_upgrade(|mut sock| async move {
                            while let Some(Ok(msg)) = sock.recv().await {
                                if let AxumWsMsg::Text(t) = msg {
                                    let _ = sock.send(AxumWsMsg::Text(format!("echo:{t}").into())).await;
                                }
                            }
                        });
                    resp.headers_mut().insert(
                        "x-codex-websocket-max-message-bytes",
                        HeaderValue::from_static("33554432"),
                    );
                    resp
                }
            }),
        );

    let up_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let up_addr = up_listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(up_listener, mock_upstream).await;
    });

    let cfg = EdgeConfig {
        upstreams: vec![format!("http://{up_addr}")],
        ..Default::default()
    };
    let edge = start_edge_instance(cfg, Duration::from_secs(30)).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();

    // 1. Non-Upgrade plain GET /v1/responses falls through to HTTP passthrough (NOT local 400!)
    let plain = client
        .get(format!("http://{}/v1/responses", edge.addr))
        .send()
        .await
        .unwrap();
    assert_eq!(plain.status(), StatusCode::OK);
    assert_eq!(plain.text().await.unwrap(), "plain-get-ok");

    // 2. `/models` triggers background single-slot WS transport prewarm!
    let r_m = client
        .get(format!("http://{}/backend-api/codex/models", edge.addr))
        .header("Authorization", "Bearer sk-ws-1")
        .header("User-Agent", "codex_cli_rs/0.180.0")
        .send()
        .await
        .unwrap();
    assert_eq!(r_m.status(), StatusCode::OK);

    let deadline = Instant::now() + Duration::from_secs(2);
    while edge.state.router.ws_transport_pool.active_slot_count() == 0 && Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(edge.state.router.ws_transport_pool.active_slot_count(), 1);

    // 3. Real WS Upgrade claims the prewarmed tunnel, preserves `session_id` + `Sec-WebSocket-Protocol`,
    //    strips `Sec-WebSocket-Extensions`, and relays messages bidirectionally
    let ws_req = http::Request::builder()
        .uri(format!("ws://{}/v1/responses", edge.addr))
        .header("Host", edge.addr.to_string())
        .header("Connection", "Upgrade")
        .header("Upgrade", "websocket")
        .header("Sec-WebSocket-Version", "13")
        .header("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==")
        .header("Sec-WebSocket-Protocol", "openai-beta.responses.v1")
        .header("Sec-WebSocket-Extensions", "permessage-deflate")
        .header("session_id", "sess-real-42")
        .header("Authorization", "Bearer sk-ws-1")
        .body(())
        .unwrap();
    let (mut ws_stream, ws_resp) = tokio_tungstenite::connect_async(ws_req).await.unwrap();
    assert_eq!(ws_resp.status(), StatusCode::SWITCHING_PROTOCOLS);
    assert_eq!(
        ws_resp.headers().get(header::SEC_WEBSOCKET_PROTOCOL).unwrap(),
        "openai-beta.responses.v1"
    );
    assert_eq!(
        ws_resp
            .headers()
            .get("x-codex-websocket-max-message-bytes")
            .unwrap(),
        "33554432"
    );
    assert_eq!(
        edge.state
            .router
            .metrics
            .ws_prewarm_hits
            .load(Ordering::Relaxed),
        1,
        "WS handshake should have consumed the prewarmed transport slot"
    );
    ws_stream.send(TungMsg::Text("hello".into())).await.unwrap();
    let reply = ws_stream.next().await.unwrap().unwrap();
    assert_eq!(reply, TungMsg::Text("echo:hello".into()));
    let _ = ws_stream.close(None).await;

    // 4. Upstream returns 426 WS_FALLBACK_TO_HTTP -> edge returns exact HTTP 426 + JSON + Upgrade header!
    ws_mode.store(1, Ordering::SeqCst);
    let ws_req_426 = http::Request::builder()
        .uri(format!("ws://{}/v1/responses", edge.addr))
        .header("Host", edge.addr.to_string())
        .header("Connection", "Upgrade")
        .header("Upgrade", "websocket")
        .header("Sec-WebSocket-Version", "13")
        .header("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==")
        .header("session_id", "sess-real-42")
        .body(())
        .unwrap();
    let err = tokio_tungstenite::connect_async(ws_req_426)
        .await
        .err()
        .unwrap();
    match err {
        tokio_tungstenite::tungstenite::Error::Http(resp) => {
            assert_eq!(resp.status(), StatusCode::UPGRADE_REQUIRED);
            assert_eq!(resp.headers().get(header::UPGRADE).unwrap(), "HTTP/1.1");
            let body = String::from_utf8_lossy(resp.body().as_deref().unwrap_or(&[]));
            assert!(body.contains("WS_FALLBACK_TO_HTTP"), "body={body}");
        }
        other => panic!("expected HTTP 426 pass-through, got {other:?}"),
    }
}

#[tokio::test]
async fn test_four_tuple_probe_detects_transparent_local_proxy_relay_like_clash() {
    let upstream_hits = Arc::new(AtomicUsize::new(0));
    let uh = Arc::clone(&upstream_hits);
    let mock_up = Router::new().fallback(move || {
        let uh = Arc::clone(&uh);
        async move {
            uh.fetch_add(1, Ordering::SeqCst);
            StatusCode::OK
        }
    });
    let up_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let up_addr = up_listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(up_listener, mock_up).await;
    });

    let cfg = EdgeConfig {
        upstreams: vec![format!("http://{up_addr}")],
        ..Default::default()
    };
    let edge = start_edge_instance(cfg, Duration::from_secs(30)).await;

    // 1. Clean direct environment -> DirectVerified AND 0 upstream hits
    let ok = verify_loopback_four_tuple_direct(
        edge.addr,
        &edge.sock_path,
        &EnvProxySnapshot::default(),
    )
    .await;
    assert!(matches!(ok, LoopbackQuadCheck::DirectVerified { .. }), "{ok:?}");
    assert_eq!(upstream_hits.load(Ordering::SeqCst), 0);

    // 2. Spin up a mock transparent local HTTP proxy (simulating Clash/Mihomo 127.0.0.1:7897)
    //    that accepts the absolute-form GET and relays it to `edge.addr` preserving the nonce header!
    let clash_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let clash_addr = clash_listener.local_addr().unwrap();
    let target_edge = edge.addr;
    tokio::spawn(async move {
        if let Ok((mut client_sock, _)) = clash_listener.accept().await {
            let mut buf = [0u8; 2048];
            if let Ok(n) = client_sock.read(&mut buf).await {
                let raw = String::from_utf8_lossy(&buf[..n]);
                // Even if proxy rewrites absolute-form to origin-form and strips Via,
                // its outbound source port to `target_edge` differs from `client_sock`'s port!
                let rewritten = raw.replace(&format!("http://{target_edge}"), "");
                if let Ok(mut out) = tokio::net::TcpStream::connect(target_edge).await {
                    let _ = out.write_all(rewritten.as_bytes()).await;
                    let mut resp_buf = [0u8; 512];
                    if let Ok(rn) = out.read(&mut resp_buf).await {
                        let _ = client_sock.write_all(&resp_buf[..rn]).await;
                    }
                }
            }
        }
    });

    let hijacked_env = EnvProxySnapshot::from_pairs([(
        "HTTP_PROXY",
        format!("http://{clash_addr}"),
    )]);
    let check = verify_loopback_four_tuple_direct(edge.addr, &edge.sock_path, &hijacked_env).await;
    assert!(
        matches!(check, LoopbackQuadCheck::HijackedByProxy { ref reason } if reason.contains("4-tuple source port mismatch")),
        "4-tuple check MUST catch local transparent proxy forwarding nonce intact; got {check:?}"
    );
    assert_eq!(upstream_hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn test_pool_idle_timeout_closes_idle_connection_without_infinite_ping_extension() {
    let conn_count = Arc::new(AtomicUsize::new(0));
    let cc = Arc::clone(&conn_count);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let up_addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            cc.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                loop {
                    match sock.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {
                            let resp = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: keep-alive\r\n\r\nok";
                            if sock.write_all(resp.as_bytes()).await.is_err() {
                                break;
                            }
                        }
                    }
                }
            });
        }
    });

    let cfg = EdgeConfig {
        upstreams: vec![format!("http://{up_addr}")],
        ..Default::default()
    };
    // Short 150ms pool_idle_timeout to prove idle pooled connections really close and do not leak forever
    let edge = start_edge_instance(cfg, Duration::from_millis(150)).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();

    let r1 = client
        .get(format!("http://{}/health", edge.addr))
        .send()
        .await
        .unwrap();
    assert_eq!(r1.status(), StatusCode::OK);
    assert_eq!(conn_count.load(Ordering::SeqCst), 1);

    // Immediate second request reuses the warm pooled connection
    let r2 = client
        .get(format!("http://{}/health", edge.addr))
        .send()
        .await
        .unwrap();
    assert_eq!(r2.status(), StatusCode::OK);
    assert_eq!(conn_count.load(Ordering::SeqCst), 1);

    // After pool_idle_timeout elapses, the idle connection is evicted and next request dials fresh
    tokio::time::sleep(Duration::from_millis(300)).await;
    let r3 = client
        .get(format!("http://{}/health", edge.addr))
        .send()
        .await
        .unwrap();
    assert_eq!(r3.status(), StatusCode::OK);
    assert_eq!(conn_count.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn test_e2e_ws_prewarm_stale_fin_fallback_redial_and_swr_304_refresh() {
    let accept_idx = Arc::new(AtomicUsize::new(0));
    let ai = Arc::clone(&accept_idx);
    let models_calls = Arc::new(AtomicUsize::new(0));
    let mc = Arc::clone(&models_calls);
    let saw_inm_304 = Arc::new(AtomicUsize::new(0));
    let s304 = Arc::clone(&saw_inm_304);

    // Custom TCP listener for WS: drops the 1st TCP connection (prewarmed slot) with immediate FIN
    // once any byte arrives, and completes full WS 101 handshake on the 2nd (fresh redial)!
    let ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws_addr = ws_listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = ws_listener.accept().await else {
                break;
            };
            let n = ai.fetch_add(1, Ordering::SeqCst);
            let mc = Arc::clone(&mc);
            let s304 = Arc::clone(&s304);
            tokio::spawn(async move {
                // First connection is the /models HTTP request, second is prewarmed WS slot (drop on read -> FIN!),
                // third is fresh redial WS handshake (succeed 101!).
                let mut buf = [0u8; 2048];
                let Ok(read_n) = stream.read(&mut buf).await else {
                    return;
                };
                if read_n == 0 {
                    return;
                }
                let text = String::from_utf8_lossy(&buf[..read_n]);
                if text.starts_with("GET /backend-api/codex/models") {
                    mc.fetch_add(1, Ordering::SeqCst);
                    if text.to_ascii_lowercase().contains("if-none-match: \"etag-swr\"") {
                        s304.fetch_add(1, Ordering::SeqCst);
                        let _ = stream
                            .write_all(b"HTTP/1.1 304 Not Modified\r\nETag: \"etag-swr\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                            .await;
                    } else {
                        let body = r#"{"object":"list","data":[]}"#;
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nETag: \"etag-swr\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = stream.write_all(resp.as_bytes()).await;
                    }
                    return;
                }
                if n == 1 {
                    // Simulate silent peer FIN on the prewarmed WS tunnel before sending 101!
                    drop(stream);
                    return;
                }
                // Extract Sec-WebSocket-Key and complete genuine RFC 6455 101 handshake
                let key = text
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.trim()
                            .eq_ignore_ascii_case("sec-websocket-key")
                            .then(|| v.trim().to_string())
                    })
                    .unwrap_or_default();
                use base64::Engine as _;
                let h = sha1_minimal(&format!("{key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11"));
                let accept_val = base64::engine::general_purpose::STANDARD.encode(h);
                let resp = format!(
                    "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept_val}\r\n\r\n"
                );
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.flush().await;
                tokio::time::sleep(Duration::from_millis(200)).await;
            });
        }
    });

    let cfg = EdgeConfig {
        upstreams: vec![format!("http://{ws_addr}")],
        models_soft_ttl_secs: 0, // immediately stale -> triggers SWR background 304 on 2nd request
        models_hard_ttl_secs: 60,
        ..Default::default()
    };
    let edge = start_edge_instance(cfg, Duration::from_secs(30)).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();

    // 1. First `/models` populates cache and triggers WS prewarm (conn #1)
    let r1 = client
        .get(format!("http://{}/backend-api/codex/models", edge.addr))
        .header("Authorization", "Bearer sk-swr")
        .header("User-Agent", "codex_cli_rs/0.180.0")
        .header("Accept-Encoding", "gzip")
        .send()
        .await
        .unwrap();
    assert_eq!(r1.status(), StatusCode::OK);

    let deadline = Instant::now() + Duration::from_secs(2);
    while edge.state.router.ws_transport_pool.active_slot_count() == 0 && Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(edge.state.router.ws_transport_pool.active_slot_count(), 1);

    // 2. Real WS Upgrade claims stale prewarmed slot (conn #1 drops with FIN) -> MUST transparently
    //    redial fresh (conn #2) and return HTTP 101 without surfacing any error!
    let ws_req = http::Request::builder()
        .uri(format!("ws://{}/v1/responses", edge.addr))
        .header("Host", edge.addr.to_string())
        .header("Connection", "Upgrade")
        .header("Upgrade", "websocket")
        .header("Sec-WebSocket-Version", "13")
        .header("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==")
        .header("Authorization", "Bearer sk-swr")
        .body(())
        .unwrap();
    let (_ws_stream, ws_resp) = tokio_tungstenite::connect_async(ws_req).await.unwrap();
    assert_eq!(ws_resp.status(), StatusCode::SWITCHING_PROTOCOLS);

    // 3. Second `/models` serves stale cache immediately AND triggers background `If-None-Match` 304 refresh
    tokio::time::sleep(Duration::from_millis(20)).await;
    let r2 = client
        .get(format!("http://{}/backend-api/codex/models", edge.addr))
        .header("Authorization", "Bearer sk-swr")
        .header("User-Agent", "codex_cli_rs/0.180.0")
        .header("Accept-Encoding", "gzip")
        .send()
        .await
        .unwrap();
    assert_eq!(r2.status(), StatusCode::OK);

    let swr_deadline = Instant::now() + Duration::from_secs(2);
    while saw_inm_304.load(Ordering::SeqCst) == 0 && Instant::now() < swr_deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(saw_inm_304.load(Ordering::SeqCst), 1, "SWR must send If-None-Match 304 refresh");
    assert!(models_calls.load(Ordering::SeqCst) >= 2);
}

/// Minimal RFC 3174 SHA-1 used only in test mock server for RFC 6455 Sec-WebSocket-Accept.
fn sha1_minimal(input: &str) -> [u8; 20] {
    let mut msg = input.as_bytes().to_vec();
    let bit_len = (msg.len() as u64) * 8;
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    let mut h: [u32; 5] = [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0];
    for chunk in msg.as_chunks::<64>().0 {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[4 * i],
                chunk[4 * i + 1],
                chunk[4 * i + 2],
                chunk[4 * i + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A827999),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDC),
                _ => (b ^ c ^ d, 0xCA62C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }
    let mut out = [0u8; 20];
    for (i, word) in h.iter().enumerate() {
        out[4 * i..4 * i + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

#[tokio::test]
async fn test_e2e_https_connect_proxy_tls_alpn_http11_tunnel() {
    use apicloud_edge::tls::SharedTlsContext;
    use apicloud_edge::ws_tunnel::dial_ws_transport;
    use rustls_pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
    use tokio_rustls::TlsAcceptor;

    // 1. Generate ephemeral localhost TLS cert with rcgen
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    let cert_der = CertificateDer::from(cert.cert.der().to_vec());
    let key_der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(cert.key_pair.serialize_der()));

    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut server_tls = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert_der.clone()], key_der)
        .unwrap();
    server_tls.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    let acceptor = TlsAcceptor::from(Arc::new(server_tls));

    // 2. Origin HTTPS server returning ALPN-negotiated protocol name over the TLS stream
    let origin_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin_addr = origin_listener.local_addr().unwrap();
    tokio::spawn(async move {
        let Ok((tcp, _)) = origin_listener.accept().await else {
            return;
        };
        let mut tls = acceptor.accept(tcp).await.unwrap();
        let alpn = tls
            .get_ref()
            .1
            .alpn_protocol()
            .map(|b| String::from_utf8_lossy(b).to_string())
            .unwrap_or_default();
        let _ = tls.write_all(alpn.as_bytes()).await;
        let _ = tls.shutdown().await;
    });

    // 3. HTTP CONNECT proxy forwarding to origin_addr and verifying Basic proxy auth
    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();
    let saw_connect_auth = Arc::new(AtomicUsize::new(0));
    let sca = Arc::clone(&saw_connect_auth);
    tokio::spawn(async move {
        let Ok((mut client_sock, _)) = proxy_listener.accept().await else {
            return;
        };
        let mut buf = [0u8; 2048];
        let n = client_sock.read(&mut buf).await.unwrap();
        let req_text = String::from_utf8_lossy(&buf[..n]);
        assert!(req_text.starts_with(&format!("CONNECT localhost:{} HTTP/1.1", origin_addr.port())));
        if req_text.contains("Proxy-Authorization: Basic ") {
            sca.fetch_add(1, Ordering::SeqCst);
        }
        let mut upstream_sock = tokio::net::TcpStream::connect(origin_addr).await.unwrap();
        client_sock
            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .await
            .unwrap();
        let _ = tokio::io::copy_bidirectional(&mut client_sock, &mut upstream_sock).await;
    });

    // 4. Dial through SharedTlsContext(from_root_store([cert_der])) + HTTP CONNECT proxy
    let mut roots = rustls::RootCertStore::empty();
    roots.add(cert_der).unwrap();
    let tls_ctx = SharedTlsContext::from_root_store(Arc::new(roots));
    let proxy_url = format!("http://user:pass@127.0.0.1:{}", proxy_addr.port());
    let mut tunnel = dial_ws_transport(
        &format!("https://localhost:{}", origin_addr.port()),
        Some(&proxy_url),
        &tls_ctx,
        Duration::from_secs(5),
    )
    .await
    .unwrap();

    let mut negotiated = String::new();
    tunnel.read_to_string(&mut negotiated).await.unwrap();
    assert_eq!(negotiated, "http/1.1", "WS tunnel MUST force ALPN http/1.1 even when server offers h2");
    assert_eq!(saw_connect_auth.load(Ordering::SeqCst), 1);
}

#[test]
fn test_cli_binary_version_help_and_unknown_flag() {
    let bin = env!("CARGO_BIN_EXE_apicloud-edge");

    let ver = std::process::Command::new(bin)
        .arg("--version")
        .output()
        .expect("run apicloud-edge --version");
    assert!(ver.status.success());
    let ver_out = String::from_utf8_lossy(&ver.stdout);
    assert!(
        ver_out.starts_with("apicloud-edge "),
        "unexpected --version stdout: {ver_out}"
    );

    let help = std::process::Command::new(bin)
        .arg("--help")
        .output()
        .expect("run apicloud-edge --help");
    assert!(help.status.success());
    let help_out = String::from_utf8_lossy(&help.stdout);
    for sub in ["daemon", "status", "bench", "route", "reload", "enable", "disable", "doctor", "version"] {
        assert!(help_out.contains(sub), "missing subcommand {sub} in --help");
    }

    let bad = std::process::Command::new(bin)
        .arg("--unknown-flag-xyz")
        .output()
        .expect("run apicloud-edge unknown flag");
    assert_eq!(bad.status.code(), Some(2));

    // Subcommands MUST reject typo/unknown flags rather than silently mutating config
    for sub_args in [
        &["status", "--bogus"][..],
        &["bench", "--bogus"][..],
        &["reload", "--bogus"][..],
        &["disable", "--no-codex-edi"][..],
        &["doctor", "--bogus"][..],
        &["route", "auto", "extra"][..],
    ] {
        let out = std::process::Command::new(bin)
            .args(sub_args)
            .output()
            .expect("run apicloud-edge with bad subcommand args");
        assert!(
            !out.status.success(),
            "expected failure for args {sub_args:?}, got success"
        );
    }
}

#[tokio::test]
async fn test_cr_regressions_purge_cache_multi_hop_508_zstd_401_and_parent_mode() {
    use apicloud_edge::config::write_atomic_preserving_parent_mode;
    use apicloud_edge::ctl::{CtlRequest, CtlResponse, send_ctl_request};
    use apicloud_edge::router::ZstdSupport;
    use std::os::unix::fs::PermissionsExt;

    // 1. write_atomic_preserving_parent_mode MUST NOT chmod an existing 0755 parent directory to 0700
    let tmp = tempfile::tempdir().unwrap();
    let launch_agents = tmp.path().join("LaunchAgents");
    std::fs::create_dir_all(&launch_agents).unwrap();
    std::fs::set_permissions(&launch_agents, std::fs::Permissions::from_mode(0o755)).unwrap();
    let plist_file = launch_agents.join("io.apicloud.edge.plist");
    write_atomic_preserving_parent_mode(&plist_file, b"<plist/>", 0o644).unwrap();
    let dir_mode = std::fs::metadata(&launch_agents).unwrap().permissions().mode() & 0o777;
    assert_eq!(dir_mode, 0o755, "parent dir permissions must stay untouched");

    // 2. Upstream mock for /models hit counting + 401 on POST /v1/responses
    let models_hits = Arc::new(AtomicUsize::new(0));
    let mh = Arc::clone(&models_hits);
    let up_app = Router::new()
        .route(
            "/v1/models",
            get(move || {
                let mh = Arc::clone(&mh);
                async move {
                    mh.fetch_add(1, Ordering::SeqCst);
                    (
                        StatusCode::OK,
                        [(header::CONTENT_TYPE, "application/json")],
                        r#"{"object":"list","data":[{"id":"gpt-6.3-astra"}]}"#,
                    )
                }
            }),
        )
        .route(
            "/v1/responses",
            post(|| async {
                (
                    StatusCode::UNAUTHORIZED,
                    [(header::CONTENT_TYPE, "application/json")],
                    r#"{"error":{"code":"INVALID_API_KEY"}}"#,
                )
            }),
        );
    let up_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let up_addr = up_listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(up_listener, up_app).await;
    });

    let up_origin = format!("http://{up_addr}");
    let cfg = EdgeConfig {
        upstreams: vec![up_origin.clone()],
        zstd_min_bytes: 128,
        ..Default::default()
    };
    let edge = start_edge_instance(cfg, Duration::from_secs(30)).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();

    // 2a. Multi-header `x-apicloud-edge-hop` with spoofed first value + own instance_id second MUST return 508
    let mut hop_headers = HeaderMap::new();
    hop_headers.append("x-apicloud-edge-hop", HeaderValue::from_static("other-edge-node"));
    hop_headers.append(
        "x-apicloud-edge-hop",
        HeaderValue::from_str(edge.state.router.instance_id()).unwrap(),
    );
    let r508 = client
        .get(format!("http://{}/v1/models", edge.addr))
        .headers(hop_headers)
        .send()
        .await
        .unwrap();
    assert_eq!(r508.status(), StatusCode::LOOP_DETECTED);

    // 2b. Zstd POST receiving 401 MUST NOT promote ZstdSupport to Confirmed or increment zstd savings
    let big_body = serde_json::json!({
        "model": "gpt-6.3-astra",
        "input": "hello ".repeat(400),
    })
    .to_string();
    let r401 = client
        .post(format!("http://{}/v1/responses", edge.addr))
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::AUTHORIZATION, "Bearer sk-invalid")
        .body(big_body)
        .send()
        .await
        .unwrap();
    assert_eq!(r401.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        edge.state.router.zstd_state(&up_origin),
        ZstdSupport::Unknown,
        "401 must not lock ZstdSupport::Confirmed"
    );
    assert_eq!(
        edge.state
            .router
            .metrics
            .zstd_compressed_requests
            .load(Ordering::Relaxed),
        0
    );

    // 2c. Populate /models cache, then call UDS `PurgeModelsCache` -> MUST genuinely clear cache!
    let rm1 = client
        .get(format!("http://{}/v1/models", edge.addr))
        .header(header::AUTHORIZATION, "Bearer sk-valid")
        .header(header::USER_AGENT, "codex_cli_rs/0.180.0")
        .send()
        .await
        .unwrap();
    assert_eq!(rm1.status(), StatusCode::OK);
    assert_eq!(models_hits.load(Ordering::SeqCst), 1);

    let rm2 = client
        .get(format!("http://{}/v1/models", edge.addr))
        .header(header::AUTHORIZATION, "Bearer sk-valid")
        .header(header::USER_AGENT, "codex_cli_rs/0.180.0")
        .send()
        .await
        .unwrap();
    assert_eq!(rm2.status(), StatusCode::OK);
    assert_eq!(models_hits.load(Ordering::SeqCst), 1, "expected cache hit");

    let purge_resp = send_ctl_request(&edge.sock_path, &CtlRequest::PurgeModelsCache)
        .await
        .unwrap();
    assert!(matches!(purge_resp, CtlResponse::Ok { .. }));

    let rm3 = client
        .get(format!("http://{}/v1/models", edge.addr))
        .header(header::AUTHORIZATION, "Bearer sk-valid")
        .header(header::USER_AGENT, "codex_cli_rs/0.180.0")
        .send()
        .await
        .unwrap();
    assert_eq!(rm3.status(), StatusCode::OK);
    assert_eq!(
        models_hits.load(Ordering::SeqCst),
        2,
        "PurgeModelsCache must force next /models request to hit upstream"
    );

    // 2d. Real DaemonStatusPayload JSON includes running/listen_addr/active_upstream/zstd_saved_bytes
    let st_resp = send_ctl_request(&edge.sock_path, &CtlRequest::Status)
        .await
        .unwrap();
    let CtlResponse::Status(payload) = st_resp else {
        panic!("expected Status response");
    };
    assert!(payload.running);
    assert_eq!(payload.active_upstream.as_deref(), Some(up_origin.as_str()));
    assert_eq!(payload.zstd_saved_bytes, 0);
}

#[tokio::test]
async fn test_e2e_models_singleflight_zstd_to_gzip_transcode_reload_and_ws_shutdown() {
    use std::io::Read as _;

    // 1. Upstream returning zstd when offered `zstd` (simulating Cloudflare 49KB zstd vs 186KB gzip)
    //    with a 120ms delay to verify 4 concurrent cold requests coalesce via Singleflight into 1 upstream hit!
    let upstream_models_hits = Arc::new(AtomicUsize::new(0));
    let umh = Arc::clone(&upstream_models_hits);
    let saw_zstd_ae = Arc::new(AtomicUsize::new(0));
    let sza = Arc::clone(&saw_zstd_ae);

    let up_app = Router::new()
        .route(
            "/backend-api/codex/models",
            get(move |headers: HeaderMap| {
                let umh = Arc::clone(&umh);
                let sza = Arc::clone(&sza);
                async move {
                    umh.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(120)).await;
                    let ae = headers
                        .get(header::ACCEPT_ENCODING)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    let json_body = format!(
                        r#"{{"models":[{{"slug":"gpt-6.3-astra","desc":"{}"}}]}}"#,
                        "codex-catalog-entry ".repeat(200)
                    );
                    if ae.contains("zstd") {
                        sza.fetch_add(1, Ordering::SeqCst);
                        let comp = zstd::bulk::compress(json_body.as_bytes(), 1).unwrap();
                        (
                            StatusCode::OK,
                            [
                                (header::CONTENT_TYPE, HeaderValue::from_static("application/json")),
                                (header::CONTENT_ENCODING, HeaderValue::from_static("zstd")),
                                (header::ETAG, HeaderValue::from_static("\"up-zstd-1\"")),
                            ],
                            Bytes::from(comp),
                        )
                    } else {
                        (
                            StatusCode::OK,
                            [
                                (header::CONTENT_TYPE, HeaderValue::from_static("application/json")),
                                (header::CONTENT_ENCODING, HeaderValue::from_static("identity")),
                                (header::ETAG, HeaderValue::from_static("\"up-id-1\"")),
                            ],
                            Bytes::from(json_body),
                        )
                    }
                }
            }),
        )
        .route(
            "/v1/responses",
            get(|ws: Result<WebSocketUpgrade, WebSocketUpgradeRejection>| async move {
                let Ok(ws) = ws else {
                    return StatusCode::BAD_REQUEST.into_response();
                };
                ws.on_upgrade(|mut sock| async move {
                    while let Some(Ok(msg)) = sock.recv().await {
                        if let AxumWsMsg::Text(t) = msg {
                            let _ = sock.send(AxumWsMsg::Text(t)).await;
                        } else if matches!(msg, AxumWsMsg::Close(_)) {
                            break;
                        }
                    }
                })
            })
            .post(|| async {
                (
                    StatusCode::OK,
                    [(header::CONTENT_TYPE, "application/json")],
                    r#"{"ok":true}"#,
                )
            }),
        );

    let up_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let up_addr = up_listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(up_listener, up_app).await;
    });

    let cfg = EdgeConfig {
        upstreams: vec![format!("http://{up_addr}")],
        zstd_min_bytes: 8192,
        ..Default::default()
    };
    let edge = start_edge_instance(cfg, Duration::from_secs(30)).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();

    // 1a. Fire 4 concurrent cold `/backend-api/codex/models` requests with `Accept-Encoding: gzip`:
    //     - Singleflight MUST coalesce into exactly 1 upstream request
    //     - Upstream MUST receive `zstd, gzip` and return zstd
    //     - Edge MUST transcode locally to valid `gzip` + derived `"edge-gz-..."` ETag
    let mut futs = Vec::new();
    for _ in 0..4 {
        let c = client.clone();
        let url = format!("http://{}/backend-api/codex/models", edge.addr);
        futs.push(tokio::spawn(async move {
            let resp = c
                .get(url)
                .header(header::AUTHORIZATION, "Bearer sk-sf-test")
                .header(header::USER_AGENT, "codex_cli_rs/0.180.0")
                .header(header::ACCEPT_ENCODING, "gzip")
                .send()
                .await
                .unwrap();
            let status = resp.status();
            let ce = resp
                .headers()
                .get(header::CONTENT_ENCODING)
                .and_then(|v| v.to_str().ok())
                .map(ToString::to_string);
            let etag = resp
                .headers()
                .get(header::ETAG)
                .and_then(|v| v.to_str().ok())
                .map(ToString::to_string);
            let bytes = resp.bytes().await.unwrap();
            (status, ce, etag, bytes)
        }));
    }

    let mut local_etag = String::new();
    for f in futs {
        let (status, ce, etag, bytes) = f.await.unwrap();
        assert_eq!(status, StatusCode::OK);
        assert_eq!(ce.as_deref(), Some("gzip"));
        let et = etag.unwrap();
        assert!(et.starts_with("\"edge-gz-"), "expected edge-derived gzip ETag, got {et}");
        local_etag = et;
        let mut dec = flate2::read::MultiGzDecoder::new(bytes.as_ref());
        let mut plain = String::new();
        dec.read_to_string(&mut plain).unwrap();
        assert!(plain.contains("gpt-6.3-astra"));
    }
    assert_eq!(
        upstream_models_hits.load(Ordering::SeqCst),
        1,
        "4 concurrent cold misses must coalesce into 1 upstream request via Singleflight"
    );
    assert_eq!(saw_zstd_ae.load(Ordering::SeqCst), 1);

    // 1b. Client `If-None-Match` with derived `"edge-gz-..."` ETag -> instant local 304
    let r304 = client
        .get(format!("http://{}/backend-api/codex/models", edge.addr))
        .header(header::AUTHORIZATION, "Bearer sk-sf-test")
        .header(header::USER_AGENT, "codex_cli_rs/0.180.0")
        .header(header::ACCEPT_ENCODING, "gzip")
        .header(header::IF_NONE_MATCH, &local_etag)
        .send()
        .await
        .unwrap();
    assert_eq!(r304.status(), StatusCode::NOT_MODIFIED);
    assert_eq!(upstream_models_hits.load(Ordering::SeqCst), 1);

    // 2. `CtlRequest::ReloadConfig` with unchanged topology MUST preserve /models cache!
    let reload_resp = send_ctl_request(&edge.sock_path, &CtlRequest::ReloadConfig)
        .await
        .unwrap();
    assert!(
        matches!(reload_resp, CtlResponse::Ok { ref message } if message.contains("preserved")),
        "unexpected reload response: {reload_resp:?}"
    );
    assert_eq!(edge.state.models_cache.entry_count(), 1);

    // 3. Active WS session: sending 10 frames MUST NOT inflate `requests_total`, AND cancelling
    //    `edge.shutdown` MUST actively close the WS with Close(1001) well under 2 seconds!
    let reqs_before_ws = edge
        .state
        .router
        .metrics
        .requests_total
        .load(Ordering::Relaxed);
    let ws_req = http::Request::builder()
        .uri(format!("ws://{}/v1/responses", edge.addr))
        .header("Host", edge.addr.to_string())
        .header("Connection", "Upgrade")
        .header("Upgrade", "websocket")
        .header("Sec-WebSocket-Version", "13")
        .header("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==")
        .header("Authorization", "Bearer sk-sf-test")
        .body(())
        .unwrap();
    let (mut ws_stream, ws_resp) = tokio_tungstenite::connect_async(ws_req).await.unwrap();
    assert_eq!(ws_resp.status(), StatusCode::SWITCHING_PROTOCOLS);

    for i in 0..10 {
        ws_stream
            .send(TungMsg::Text(format!("msg-{i}").into()))
            .await
            .unwrap();
        let echoed = ws_stream.next().await.unwrap().unwrap();
        assert_eq!(echoed, TungMsg::Text(format!("msg-{i}").into()));
    }
    let reqs_after_ws = edge
        .state
        .router
        .metrics
        .requests_total
        .load(Ordering::Relaxed);
    assert_eq!(
        reqs_after_ws - reqs_before_ws,
        1,
        "10 WS frames must count as 1 inbound connection, NOT 21 requests"
    );

    // Trigger graceful shutdown while WS is actively open -> client must promptly receive Close(1001)
    let t_sd = Instant::now();
    edge.shutdown.cancel();
    let next_frame = tokio::time::timeout(Duration::from_secs(2), ws_stream.next())
        .await
        .expect("WS relay must not hang on daemon shutdown");
    assert!(t_sd.elapsed() < Duration::from_secs(2));
    match next_frame {
        Some(Ok(TungMsg::Close(Some(cf)))) => {
            assert_eq!(u16::from(cf.code), 1001);
        }
        Some(Ok(TungMsg::Close(None))) | None => {}
        other => panic!("expected graceful Close on shutdown, got {other:?}"),
    }
}

#[tokio::test]
async fn test_e2e_short_json_post_gets_0byte_connect_failover_to_secondary_route() {
    // Secondary (healthy) upstream server
    let good_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let good_addr = good_listener.local_addr().unwrap();
    let good_app = Router::new().route(
        "/v1/responses",
        post(|| async {
            (
                StatusCode::OK,
                [(header::CONTENT_TYPE, "application/json")],
                r#"{"id":"resp_failover_ok"}"#,
            )
        }),
    );
    tokio::spawn(async move {
        let _ = axum::serve(good_listener, good_app).await;
    });

    // Dead local port for primary proxy (immediate ECONNREFUSED -> `e.is_connect() == true`)
    let dead_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead_port = dead_listener.local_addr().unwrap().port();
    drop(dead_listener);

    // Auto mode with dead explicit proxy + direct route to `good_addr`:
    // Primary route is `proxy:127.0.0.1:<dead_port>`, secondary is `direct`!
    let cfg = EdgeConfig {
        upstreams: vec![format!("http://{good_addr}")],
        route_mode: RouteMode::Auto,
        explicit_proxy: format!("http://127.0.0.1:{dead_port}"),
        zstd_min_bytes: 8192, // short body (< 8 KiB) does NOT compress, yet MUST still failover!
        ..Default::default()
    };
    let edge = start_edge_instance(cfg, Duration::from_secs(30)).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();

    let short_body = r#"{"model":"gpt-6.3-astra","input":"hi"}"#;
    let resp = client
        .post(format!("http://{}/v1/responses", edge.addr))
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::AUTHORIZATION, "Bearer sk-short")
        .body(short_body)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let txt = resp.text().await.unwrap();
    assert!(txt.contains("resp_failover_ok"), "{txt}");
}

#[tokio::test]
async fn test_e2e_models_swr_if_none_match_zstd_identity_gzip_and_large_overflow_fallback() {
    use std::io::{Read as _, Write as _};

    let gzip_route_hits = Arc::new(AtomicUsize::new(0));
    let grh = Arc::clone(&gzip_route_hits);
    let large_hits = Arc::new(AtomicUsize::new(0));
    let lh = Arc::clone(&large_hits);

    let up_app = Router::new()
        .route(
            "/v1/models",
            get(move |headers: HeaderMap| {
                let grh = Arc::clone(&grh);
                async move {
                    let hit = grh.fetch_add(1, Ordering::SeqCst) + 1;
                    let ua = headers
                        .get(header::USER_AGENT)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    if ua == "identity-only-client" {
                        // Simulate upstream that ignores zstd and returns gzip to an Identity client
                        let body = r#"{"object":"list","data":[{"id":"identity-decoded-ok"}]}"#;
                        let mut gz = Vec::new();
                        let mut enc =
                            flate2::write::GzEncoder::new(&mut gz, flate2::Compression::fast());
                        enc.write_all(body.as_bytes()).unwrap();
                        enc.finish().unwrap();
                        return (
                            StatusCode::OK,
                            [
                                (header::CONTENT_TYPE, HeaderValue::from_static("application/json")),
                                (header::CONTENT_ENCODING, HeaderValue::from_static("gzip")),
                                (header::ETAG, HeaderValue::from_static("\"up-gz-id\"")),
                            ],
                            Bytes::from(gz),
                        );
                    }
                    // Gzip client: first hit returns v1 zstd, second (SWR refresh) returns v2 zstd
                    let version = if hit == 1 { "v1-catalog" } else { "v2-catalog" };
                    let json_body = format!(r#"{{"version":"{version}"}}"#);
                    let comp = zstd::bulk::compress(json_body.as_bytes(), 1).unwrap();
                    let etag = if hit == 1 {
                        HeaderValue::from_static("\"up-zstd-v1\"")
                    } else {
                        HeaderValue::from_static("\"up-zstd-v2\"")
                    };
                    (
                        StatusCode::OK,
                        [
                            (header::CONTENT_TYPE, HeaderValue::from_static("application/json")),
                            (header::CONTENT_ENCODING, HeaderValue::from_static("zstd")),
                            (header::ETAG, etag),
                        ],
                        Bytes::from(comp),
                    )
                }
            }),
        )
        .route(
            "/backend-api/codex/models",
            get(move |headers: HeaderMap| {
                let lh = Arc::clone(&lh);
                async move {
                    lh.fetch_add(1, Ordering::SeqCst);
                    let ae = headers
                        .get(header::ACCEPT_ENCODING)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    if ae.contains("zstd") {
                        // > 4 MiB body with zstd triggers content_len_hint > 4 MiB verbatim fallback!
                        let huge = vec![b'z'; 4 * 1024 * 1024 + 64];
                        (
                            StatusCode::OK,
                            [
                                (header::CONTENT_TYPE, HeaderValue::from_static("application/json")),
                                (header::CONTENT_ENCODING, HeaderValue::from_static("zstd")),
                            ],
                            Bytes::from(huge),
                        )
                    } else {
                        // Verbatim fallback with client's original `Accept-Encoding: gzip`
                        let mut gz = Vec::new();
                        let mut enc =
                            flate2::write::GzEncoder::new(&mut gz, flate2::Compression::fast());
                        enc.write_all(br#"{"fallback":"gzip-ok"}"#).unwrap();
                        enc.finish().unwrap();
                        (
                            StatusCode::OK,
                            [
                                (header::CONTENT_TYPE, HeaderValue::from_static("application/json")),
                                (header::CONTENT_ENCODING, HeaderValue::from_static("gzip")),
                            ],
                            Bytes::from(gz),
                        )
                    }
                }
            }),
        );

    let up_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let up_addr = up_listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(up_listener, up_app).await;
    });

    let cfg = EdgeConfig {
        upstreams: vec![format!("http://{up_addr}")],
        ..Default::default()
    };
    let edge = start_edge_instance(cfg, Duration::from_secs(30)).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();

    // 1. Blocker #1 regression: Gzip client fetches v1 (zstd->gzip), soft TTL expires, client sends
    //    `If-None-Match: "edge-gz-..."` -> gets 304 + triggers SWR -> upstream sends v2 zstd ->
    //    SWR MUST transcode v2 zstd -> gzip instead of poisoning cache with raw zstd!
    let r1 = client
        .get(format!("http://{}/v1/models", edge.addr))
        .header(header::AUTHORIZATION, "Bearer sk-swr-gz")
        .header(header::USER_AGENT, "codex_cli_rs/0.180.0")
        .header(header::ACCEPT_ENCODING, "gzip")
        .send()
        .await
        .unwrap();
    assert_eq!(r1.status(), StatusCode::OK);
    assert_eq!(
        r1.headers()
            .get(header::CONTENT_ENCODING)
            .and_then(|v| v.to_str().ok()),
        Some("gzip")
    );
    let etag_v1 = r1
        .headers()
        .get(header::ETAG)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(etag_v1.starts_with("\"edge-gz-"));
    let b1 = r1.bytes().await.unwrap();
    let mut s1 = String::new();
    flate2::read::MultiGzDecoder::new(b1.as_ref())
        .read_to_string(&mut s1)
        .unwrap();
    assert!(s1.contains("v1-catalog"));

    // Force entry stale immediately without waiting 300s
    edge.state
        .models_cache
        .update_ttls(Duration::from_millis(0), Duration::from_secs(60));

    // Trigger SWR via an `If-None-Match` hit!
    let r_304 = client
        .get(format!("http://{}/v1/models", edge.addr))
        .header(header::AUTHORIZATION, "Bearer sk-swr-gz")
        .header(header::USER_AGENT, "codex_cli_rs/0.180.0")
        .header(header::ACCEPT_ENCODING, "gzip")
        .header(header::IF_NONE_MATCH, &etag_v1)
        .send()
        .await
        .unwrap();
    assert_eq!(r_304.status(), StatusCode::NOT_MODIFIED);

    // Wait deterministically for background SWR refresh to replace cached v1 with v2
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut got_v2 = false;
    while Instant::now() < deadline {
        let r2 = client
            .get(format!("http://{}/v1/models", edge.addr))
            .header(header::AUTHORIZATION, "Bearer sk-swr-gz")
            .header(header::USER_AGENT, "codex_cli_rs/0.180.0")
            .header(header::ACCEPT_ENCODING, "gzip")
            .send()
            .await
            .unwrap();
        assert_eq!(r2.status(), StatusCode::OK);
        assert_eq!(
            r2.headers()
                .get(header::CONTENT_ENCODING)
                .and_then(|v| v.to_str().ok()),
            Some("gzip"),
            "SWR refresh triggered by If-None-Match must NEVER poison gzip slot with raw zstd!"
        );
        let b2 = r2.bytes().await.unwrap();
        let mut s2 = String::new();
        flate2::read::MultiGzDecoder::new(b2.as_ref())
            .read_to_string(&mut s2)
            .expect("cached gzip payload must remain valid gzip after SWR");
        if s2.contains("v2-catalog") {
            got_v2 = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert!(got_v2, "background SWR refresh should have installed transcoded v2 gzip");

    // 2. Blocker #2a regression: Identity client vs upstream returning gzip -> Edge MUST decompress to plain JSON
    let r_id = client
        .get(format!("http://{}/v1/models", edge.addr))
        .header(header::AUTHORIZATION, "Bearer sk-id-client")
        .header(header::USER_AGENT, "identity-only-client")
        .send()
        .await
        .unwrap();
    assert_eq!(r_id.status(), StatusCode::OK);
    assert!(
        r_id.headers().get(header::CONTENT_ENCODING).is_none(),
        "Identity client must receive plain body without Content-Encoding"
    );
    let et_id = r_id
        .headers()
        .get(header::ETAG)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(et_id.starts_with("\"edge-id-"), "got {et_id}");
    let txt_id = r_id.text().await.unwrap();
    assert!(txt_id.contains("identity-decoded-ok"), "{txt_id}");

    // 3. Blocker #2b regression: > 4 MiB Content-Length zstd response must trigger verbatim fallback
    let r_large = client
        .get(format!("http://{}/backend-api/codex/models", edge.addr))
        .header(header::AUTHORIZATION, "Bearer sk-large")
        .header(header::USER_AGENT, "codex_cli_rs/0.180.0")
        .header(header::ACCEPT_ENCODING, "gzip")
        .send()
        .await
        .unwrap();
    assert_eq!(r_large.status(), StatusCode::OK);
    assert_eq!(
        r_large
            .headers()
            .get(header::CONTENT_ENCODING)
            .and_then(|v| v.to_str().ok()),
        Some("gzip")
    );
    let b_large = r_large.bytes().await.unwrap();
    let mut s_large = String::new();
    flate2::read::MultiGzDecoder::new(b_large.as_ref())
        .read_to_string(&mut s_large)
        .unwrap();
    assert!(s_large.contains("gzip-ok"), "{s_large}");
    assert_eq!(large_hits.load(Ordering::SeqCst), 2, "expected 1 negotiated + 1 verbatim fallback");
}

#[tokio::test]
async fn test_e2e_reload_hot_updates_ttls_and_ws_replenish_on_take_clears_debounce() {
    let up_app = Router::new()
        .route(
            "/v1/models",
            get(|| async {
                (
                    StatusCode::OK,
                    [(header::CONTENT_TYPE, "application/json")],
                    r#"{"object":"list","data":[]}"#,
                )
            }),
        )
        .route(
            "/v1/responses",
            get(|ws: Result<WebSocketUpgrade, WebSocketUpgradeRejection>| async move {
                let Ok(ws) = ws else {
                    return StatusCode::BAD_REQUEST.into_response();
                };
                ws.on_upgrade(|mut sock| async move {
                    while let Some(Ok(msg)) = sock.recv().await {
                        if let AxumWsMsg::Text(t) = msg {
                            let _ = sock.send(AxumWsMsg::Text(t)).await;
                        } else if matches!(msg, AxumWsMsg::Close(_)) {
                            break;
                        }
                    }
                })
            }),
        );
    let up_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let up_addr = up_listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(up_listener, up_app).await;
    });

    let cfg = EdgeConfig {
        upstreams: vec![format!("http://{up_addr}")],
        models_soft_ttl_secs: 300,
        models_hard_ttl_secs: 1800,
        ..Default::default()
    };
    let edge = start_edge_instance(cfg, Duration::from_secs(30)).await;

    // 1. Major #2 regression: update TTLs & non-canonical whitespace listen_addr on disk, then ReloadConfig
    let mut disk_cfg = EdgeConfig::load_or_default(&edge.cfg_path).unwrap();
    disk_cfg.listen_addr = format!("  {}  ", edge.addr);
    disk_cfg.models_soft_ttl_secs = 120;
    disk_cfg.models_hard_ttl_secs = 900;
    // Write raw TOML with spaces around listen_addr to prove SocketAddr normalization
    let raw_toml = toml::to_string_pretty(&disk_cfg).unwrap();
    std::fs::write(&edge.cfg_path, raw_toml).unwrap();

    let reload_resp = send_ctl_request(&edge.sock_path, &CtlRequest::ReloadConfig)
        .await
        .unwrap();
    assert!(
        matches!(reload_resp, CtlResponse::Ok { ref message } if message.contains("preserved")),
        "expected hot reload preserved response, got {reload_resp:?}"
    );
    assert_eq!(
        edge.state.models_cache.ttl_pair(),
        (Duration::from_secs(120), Duration::from_secs(900)),
        "reload must hot-apply updated models_soft_ttl_secs and models_hard_ttl_secs"
    );

    // 2. Major #3 regression: /models triggers prewarm -> immediate WS upgrade takes slot ->
    //    Replenish-on-Take MUST refill slot in < 1.5s (breaking through 2s debounce!)
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let rm = client
        .get(format!("http://{}/v1/models", edge.addr))
        .header(header::AUTHORIZATION, "Bearer sk-replenish")
        .header(header::USER_AGENT, "codex_cli_rs/0.180.0")
        .send()
        .await
        .unwrap();
    assert_eq!(rm.status(), StatusCode::OK);

    // Wait for initial prewarmed slot
    let t0 = Instant::now();
    while edge.state.router.ws_transport_pool.active_slot_count() == 0
        && t0.elapsed() < Duration::from_secs(2)
    {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(edge.state.router.ws_transport_pool.active_slot_count(), 1);

    // Consume slot immediately via WS upgrade (< 200ms after prewarm, well inside 2s debounce!)
    let ws_req = http::Request::builder()
        .uri(format!("ws://{}/v1/responses", edge.addr))
        .header("Host", edge.addr.to_string())
        .header("Connection", "Upgrade")
        .header("Upgrade", "websocket")
        .header("Sec-WebSocket-Version", "13")
        .header("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==")
        .header("Authorization", "Bearer sk-replenish")
        .body(())
        .unwrap();
    let (mut ws_stream, ws_resp) = tokio_tungstenite::connect_async(ws_req).await.unwrap();
    assert_eq!(ws_resp.status(), StatusCode::SWITCHING_PROTOCOLS);
    assert_eq!(
        edge.state
            .router
            .metrics
            .ws_prewarm_hits
            .load(Ordering::Relaxed),
        1
    );

    // Replenish-on-Take MUST refill slot well before 2s debounce expires!
    let t_replenish = Instant::now();
    while edge.state.router.ws_transport_pool.active_slot_count() == 0
        && t_replenish.elapsed() < Duration::from_millis(1500)
    {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        edge.state.router.ws_transport_pool.active_slot_count(),
        1,
        "Replenish-on-Take must refill 1 hot WS slot immediately after take_fresh without being blocked by 2s debounce"
    );

    let _ = ws_stream.close(None).await;
}

#[tokio::test]
async fn test_e2e_b1_cold_if_none_match_transcode_m1_epoch_invalidation_and_m2_ws_blackhole_failover() {
    use std::io::Read as _;

    // 1. Upstream serving zstd when offered `zstd` (fails loudly if cold cache leaked If-None-Match!)
    let models_hits = Arc::new(AtomicUsize::new(0));
    let mh = Arc::clone(&models_hits);
    let saw_inm = Arc::new(AtomicUsize::new(0));
    let si = Arc::clone(&saw_inm);

    let up_app = Router::new()
        .route(
            "/backend-api/codex/models",
            get(move |headers: HeaderMap| {
                let mh = Arc::clone(&mh);
                let si = Arc::clone(&si);
                async move {
                    mh.fetch_add(1, Ordering::SeqCst);
                    if headers.contains_key(header::IF_NONE_MATCH) {
                        si.fetch_add(1, Ordering::SeqCst);
                    }
                    tokio::time::sleep(Duration::from_millis(80)).await;
                    let ae = headers
                        .get(header::ACCEPT_ENCODING)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    assert!(
                        ae.contains("zstd"),
                        "cold /models miss must negotiate zstd even when client sent If-None-Match, got AE={ae}"
                    );
                    let json_body = r#"{"models":[{"slug":"gpt-6.3-astra","ok":true}]}"#;
                    let comp = zstd::bulk::compress(json_body.as_bytes(), 1).unwrap();
                    (
                        StatusCode::OK,
                        [
                            (header::CONTENT_TYPE, HeaderValue::from_static("application/json")),
                            (header::CONTENT_ENCODING, HeaderValue::from_static("zstd")),
                            (header::ETAG, HeaderValue::from_static("\"up-zstd-b1\"")),
                        ],
                        Bytes::from(comp),
                    )
                }
            }),
        )
        .route(
            "/v1/responses",
            get(|ws: Result<WebSocketUpgrade, WebSocketUpgradeRejection>| async move {
                let Ok(ws) = ws else {
                    return StatusCode::BAD_REQUEST.into_response();
                };
                ws.on_upgrade(|mut sock| async move {
                    while let Some(Ok(msg)) = sock.recv().await {
                        if let AxumWsMsg::Text(t) = msg {
                            let _ = sock.send(AxumWsMsg::Text(format!("ok:{t}").into())).await;
                        } else if matches!(msg, AxumWsMsg::Close(_)) {
                            break;
                        }
                    }
                })
            }),
        );

    let up_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let up_addr = up_listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(up_listener, up_app).await;
    });

    // Blackhole HTTP proxy: accepts TCP connections and NEVER replies (simulates hung/dropped proxy node)
    let blackhole_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let blackhole_addr = blackhole_listener.local_addr().unwrap();
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((sock, _)) = blackhole_listener.accept().await {
            held.push(sock);
        }
    });

    // Part A (B1 + M1 + m2): normal direct upstream
    let cfg = EdgeConfig {
        upstreams: vec![format!("http://{up_addr}")],
        ..Default::default()
    };
    let edge = start_edge_instance(cfg, Duration::from_secs(30)).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();

    // First populate to discover exact derived `"edge-gz-..."` ETag, then purge cache (simulating restart!)
    let seed_resp = client
        .get(format!("http://{}/backend-api/codex/models", edge.addr))
        .header(header::AUTHORIZATION, "Bearer sk-b1")
        .header(header::USER_AGENT, "codex_cli_rs/0.180.0")
        .header(header::ACCEPT_ENCODING, "gzip")
        .send()
        .await
        .unwrap();
    assert_eq!(seed_resp.status(), StatusCode::OK);
    let derived_etag = seed_resp
        .headers()
        .get(header::ETAG)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(derived_etag.starts_with("\"edge-gz-"), "{derived_etag}");
    edge.state.models_cache.invalidate_all();
    models_hits.store(0, Ordering::SeqCst);

    // Fire 3 concurrent cold requests after "restart":
    // - Request 0 carries persisted `If-None-Match: "edge-gz-..."` -> MUST get local 304 (0 B)!
    // - Requests 1 & 2 carry no `If-None-Match` -> MUST coalesce via Singleflight & get valid gzip 200!
    // - Upstream MUST be hit EXACTLY ONCE without `If-None-Match`!
    let mut futs = Vec::new();
    for idx in 0..3 {
        let c = client.clone();
        let url = format!("http://{}/backend-api/codex/models", edge.addr);
        let et = derived_etag.clone();
        futs.push(tokio::spawn(async move {
            let mut req = c
                .get(url)
                .header(header::AUTHORIZATION, "Bearer sk-b1")
                .header(header::USER_AGENT, "codex_cli_rs/0.180.0")
                .header(header::ACCEPT_ENCODING, "gzip");
            if idx == 0 {
                req = req.header(header::IF_NONE_MATCH, et);
            }
            let resp = req.send().await.unwrap();
            let st = resp.status();
            let ce = resp
                .headers()
                .get(header::CONTENT_ENCODING)
                .and_then(|v| v.to_str().ok())
                .map(ToString::to_string);
            let bytes = resp.bytes().await.unwrap();
            (idx, st, ce, bytes)
        }));
    }
    for f in futs {
        let (idx, st, ce, bytes) = f.await.unwrap();
        if idx == 0 {
            assert_eq!(st, StatusCode::NOT_MODIFIED, "matching persisted edge-gz ETag must return 304 locally");
            assert!(bytes.is_empty());
        } else {
            assert_eq!(st, StatusCode::OK);
            assert_eq!(ce.as_deref(), Some("gzip"));
            let mut dec = flate2::read::MultiGzDecoder::new(bytes.as_ref());
            let mut s = String::new();
            dec.read_to_string(&mut s).unwrap();
            assert!(s.contains("gpt-6.3-astra"));
        }
    }
    assert_eq!(
        models_hits.load(Ordering::SeqCst),
        1,
        "3 concurrent cold misses (including If-None-Match) must coalesce into 1 upstream hit"
    );
    assert_eq!(
        saw_inm.load(Ordering::SeqCst),
        0,
        "cold cache fetch must strip client If-None-Match before hitting upstream"
    );

    // Part B (M1): `invalidate_pools_and_reprobe` (sleep/wake / Wi-Fi change) bumps topology_epoch
    // so cached `/models` entry cannot bypass server-side `ip_whitelist` across network switches!
    edge.state.router.invalidate_pools_and_reprobe().await;
    let after_net_switch = client
        .get(format!("http://{}/backend-api/codex/models", edge.addr))
        .header(header::AUTHORIZATION, "Bearer sk-b1")
        .header(header::USER_AGENT, "codex_cli_rs/0.180.0")
        .header(header::ACCEPT_ENCODING, "gzip")
        .send()
        .await
        .unwrap();
    assert_eq!(after_net_switch.status(), StatusCode::OK);
    assert_eq!(
        models_hits.load(Ordering::SeqCst),
        2,
        "network switch / invalidate_pools_and_reprobe must force fresh /models validation"
    );

    // Part C (m2): malformed Content-Length (including RFC-illegal leading `+`) returns 400 locally
    // with ZERO penalty to healthy route
    for bad_cl_val in ["not-a-number", "+10"] {
        let bad_cl = client
            .post(format!("http://{}/v1/responses", edge.addr))
            .header(header::CONTENT_LENGTH, bad_cl_val)
            .send()
            .await
            .unwrap();
        assert_eq!(bad_cl.status(), StatusCode::BAD_REQUEST, "value={bad_cl_val}");
    }
    let (_, _, routes_after_bad_cl, _) = edge.state.router.status_snapshot();
    assert_eq!(
        routes_after_bad_cl[0].consecutive_errors, 0,
        "malformed client Content-Length must never penalize healthy upstream route"
    );

    // Part D (M2): Primary proxy is a silent TCP blackhole, secondary direct route is healthy ->
    // WS upgrade MUST fail over and succeed in < 3.5s (well inside Codex's 5000ms WS connect timeout!)
    let cfg_ws = EdgeConfig {
        upstreams: vec![format!("http://{up_addr}")],
        route_mode: RouteMode::Auto,
        explicit_proxy: format!("http://{blackhole_addr}"),
        ..Default::default()
    };
    let edge_ws = start_edge_instance(cfg_ws, Duration::from_secs(30)).await;
    let t_ws = Instant::now();
    let ws_req = http::Request::builder()
        .uri(format!("ws://{}/v1/responses", edge_ws.addr))
        .header("Host", edge_ws.addr.to_string())
        .header("Connection", "Upgrade")
        .header("Upgrade", "websocket")
        .header("Sec-WebSocket-Version", "13")
        .header("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==")
        .header("Authorization", "Bearer sk-ws-blackhole")
        .body(())
        .unwrap();
    let (mut ws_stream, ws_resp) = tokio::time::timeout(
        Duration::from_millis(4500),
        tokio_tungstenite::connect_async(ws_req),
    )
    .await
    .expect("WS failover across blackhole primary must finish within Codex 5000ms timeout")
    .unwrap();
    assert_eq!(ws_resp.status(), StatusCode::SWITCHING_PROTOCOLS);
    assert!(
        t_ws.elapsed() < Duration::from_millis(3800),
        "WS failover took {:?}, too close to Codex 5000ms timeout",
        t_ws.elapsed()
    );
    ws_stream.send(TungMsg::Text("ping".into())).await.unwrap();
    let reply = ws_stream.next().await.unwrap().unwrap();
    assert_eq!(reply, TungMsg::Text("ok:ping".into()));
    let _ = ws_stream.close(None).await;

    // Part E (M3): `apicloud-edge enable` rejects non-OpenAI `model_provider` and `doctor --json` flags it
    let bin = env!("CARGO_BIN_EXE_apicloud-edge");
    let iso_home = tempfile::tempdir().unwrap();
    let iso_codex = iso_home.path().join(".codex");
    std::fs::create_dir_all(&iso_codex).unwrap();
    std::fs::write(
        iso_codex.join("config.toml"),
        "model_provider = \"other\"\n\n[model_providers.OpenAI]\nbase_url = \"https://api.example/v1\"\n",
    )
    .unwrap();

    let enable_out = std::process::Command::new(bin)
        .args(["enable", "--upstream", "https://api.example"])
        .env("HOME", iso_home.path())
        .env("CODEX_HOME", &iso_codex)
        .output()
        .expect("run apicloud-edge enable");
    assert!(
        !enable_out.status.success(),
        "enable must fail closed when model_provider != OpenAI"
    );
    let enable_err = String::from_utf8_lossy(&enable_out.stderr);
    assert!(
        enable_err.contains("model_provider"),
        "unexpected enable stderr: {enable_err}"
    );

    let doctor_out = std::process::Command::new(bin)
        .args(["doctor", "--json"])
        .env("HOME", iso_home.path())
        .env("CODEX_HOME", &iso_codex)
        .output()
        .expect("run apicloud-edge doctor --json");
    assert!(doctor_out.status.success());
    let doc_json: serde_json::Value = serde_json::from_slice(&doctor_out.stdout).unwrap();
    assert_eq!(doc_json["codex_model_provider_is_openai"], false);
    assert_eq!(doc_json["codex_model_provider"], "other");
}

#[tokio::test]
async fn test_e2e_m1_pipe_stderr_m2_epoch_reclaim_singleflight_failover_and_m3_initial_dead_probe() {
    // 1. Upstream with 100ms delay so 3 concurrent cold requests reliably enter Singleflight together
    let models_hits = Arc::new(AtomicUsize::new(0));
    let mh = Arc::clone(&models_hits);
    let up_app = Router::new()
        .route(
            "/health",
            get(|| async { (StatusCode::OK, "ok") }),
        )
        .route(
            "/backend-api/codex/models",
            get(move || {
                let mh = Arc::clone(&mh);
                async move {
                    mh.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    (
                        StatusCode::OK,
                        [(header::CONTENT_TYPE, HeaderValue::from_static("application/json"))],
                        r#"{"models":[{"slug":"gpt-6.3-astra"}]}"#,
                    )
                }
            }),
        );
    let up_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let up_addr = up_listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(up_listener, up_app).await;
    });

    // Dead local proxy port (immediate ECONNREFUSED)
    let dead_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead_port = dead_listener.local_addr().unwrap().port();
    drop(dead_listener);

    // 2. M2b: Singleflight Leader fails over once from dead primary proxy -> healthy direct secondary;
    //    both concurrent Waiters MUST hit the secondary-keyed cache entry (total upstream hits == 1)!
    let cfg = EdgeConfig {
        upstreams: vec![format!("http://{up_addr}")],
        route_mode: RouteMode::Auto,
        explicit_proxy: format!("http://127.0.0.1:{dead_port}"),
        ..Default::default()
    };
    let edge = start_edge_instance(cfg, Duration::from_secs(30)).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();

    let mut futs = Vec::new();
    for _ in 0..3 {
        let c = client.clone();
        let url = format!("http://{}/backend-api/codex/models", edge.addr);
        futs.push(tokio::spawn(async move {
            let resp = c
                .get(url)
                .header(header::AUTHORIZATION, "Bearer sk-sf-fo")
                .header(header::USER_AGENT, "codex_cli_rs/0.180.0")
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            let txt = resp.text().await.unwrap();
            assert!(txt.contains("gpt-6.3-astra"), "{txt}");
        }));
    }
    for f in futs {
        f.await.unwrap();
    }
    assert_eq!(
        models_hits.load(Ordering::SeqCst),
        1,
        "Singleflight waiters must hit Leader's secondary-route cache entry instead of re-hitting upstream"
    );

    // 3. M2a + m3: `invalidate_pools_and_reprobe()` bumps topology_epoch AND runs initial full probe:
    //    - UDS `Status` must reclaim zombie cache entries (`models_cache_entries == 0`)
    //    - Dead proxy route that failed on initial probe MUST be marked `healthy == false` immediately!
    edge.state.router.invalidate_pools_and_reprobe().await;
    let CtlResponse::Status(st) = send_ctl_request(&edge.sock_path, &CtlRequest::Status)
        .await
        .unwrap()
    else {
        panic!("expected Status");
    };
    assert_eq!(
        st.models_cache_entries, 0,
        "Status must reclaim stale topology_epoch zombie entries"
    );
    let dead_route = st
        .routes
        .iter()
        .find(|r| r.id.contains(&dead_port.to_string()))
        .expect("dead proxy route present");
    assert!(
        !dead_route.healthy && dead_route.consecutive_errors >= 2,
        "dead route failing initial probe must immediately become unhealthy, got {dead_route:?}"
    );

    // 4. M1: Spawning `apicloud-edge daemon` with piped stderr (NOT bound to daemon.log) MUST keep
    //    logs on stderr/stdout without creating or polluting `$HOME/Library/Logs/apicloud-edge/daemon.log`!
    let bin = env!("CARGO_BIN_EXE_apicloud-edge");
    let iso_home = tempfile::tempdir().unwrap();
    let probe_l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let free_port = probe_l.local_addr().unwrap().port();
    drop(probe_l);
    let iso_cfg_path = iso_home.path().join("custom.toml");
    std::fs::write(
        &iso_cfg_path,
        format!("listen_addr = \"127.0.0.1:{free_port}\"\nupstreams = [\"http://{up_addr}\"]\n"),
    )
    .unwrap();
    let mut child = std::process::Command::new(bin)
        .args(["daemon", "--config", iso_cfg_path.to_str().unwrap()])
        .env("HOME", iso_home.path())
        .env("RUST_LOG", "info")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn daemon with piped stdio");

    // Wait for daemon TCP listener to bind
    let bind_deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < bind_deadline {
        if tokio::net::TcpStream::connect(("127.0.0.1", free_port))
            .await
            .is_ok()
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let _ = child.kill();
    let out = child.wait_with_output().unwrap();
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        combined.contains(&format!("127.0.0.1:{free_port}")),
        "piped daemon startup log must stay on stdio, got: {combined}"
    );
    let default_log = iso_home
        .path()
        .join("Library/Logs/apicloud-edge/daemon.log");
    assert!(
        !default_log.exists(),
        "piped daemon invocation must NOT hijack or create default daemon.log"
    );
}
