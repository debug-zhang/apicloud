use super::*;
use crate::fingerprint::{
    CODEX_FINGERPRINT_MODE_KEY, CODEX_FINGERPRINT_SEED_KEY, apply_fingerprint_headers,
    generate_fingerprint_seed, resolve_codex_fingerprint_ids,
};
use crate::pool::UpstreamClientPool;
use crate::test_support::{
    MockWsHandshakeAction, RawWsFrame, mk_test_account, mk_test_proxy, read_ws_frame,
    spawn_mock_ws_server, write_ws_frame,
};
use crate::upstream_error::{UpstreamErrorAction, classify_upstream_error};
use apicloud_core::domain::AccountAuthType;
use http::{HeaderMap, HeaderValue};
use serde_json::json;
use std::sync::{
    Arc, Mutex as StdMutex,
    atomic::{AtomicUsize, Ordering},
};
use tokio::io::AsyncWriteExt;

#[test]
fn test_handshake_compat_key_isolates_all_dimensions_and_ignores_unrelated_headers() {
    let mut base_hdrs = HeaderMap::new();
    base_hdrs.insert("session-id", HeaderValue::from_static("s1"));
    base_hdrs.insert("x-unrelated", HeaderValue::from_static("foo"));

    let base = compute_handshake_compat_key(1, &base_hdrs, "wss://up/v1", "full", "tok-a");
    assert_eq!(base.len(), 32);

    // Unrelated header & surrounding whitespace do not alter compat key
    let mut same_hdrs = HeaderMap::new();
    same_hdrs.insert("session-id", HeaderValue::from_static("  s1  "));
    same_hdrs.insert("x-unrelated", HeaderValue::from_static("bar"));
    assert_eq!(
        base,
        compute_handshake_compat_key(1, &same_hdrs, "wss://up/v1", "full", "tok-a")
    );

    // Varying api_key_id, ws_url, fingerprint_mode, bearer_token each produces a distinct key (R2-060)
    assert_ne!(
        base,
        compute_handshake_compat_key(2, &base_hdrs, "wss://up/v1", "full", "tok-a")
    );
    assert_ne!(
        base,
        compute_handshake_compat_key(1, &base_hdrs, "wss://up/v2", "full", "tok-a")
    );
    assert_ne!(
        base,
        compute_handshake_compat_key(1, &base_hdrs, "wss://up/v1", "device", "tok-a")
    );
    assert_ne!(
        base,
        compute_handshake_compat_key(1, &base_hdrs, "wss://up/v1", "full", "tok-b")
    );

    // Every single tracked header participates in key derivation
    for name in [
        "session-id",
        "session_id",
        "conversation_id",
        "x-codex-installation-id",
        "x-codex-beta-features",
        "x-openai-internal-codex-responses-lite",
        "openai-beta",
        "originator",
        "user-agent",
    ] {
        let mut h = base_hdrs.clone();
        h.insert(name, HeaderValue::from_static("mutated-val"));
        assert_ne!(
            base,
            compute_handshake_compat_key(1, &h, "wss://up/v1", "full", "tok-a"),
            "header {name} must affect compat key"
        );
    }

    // Key helper matches UpstreamWsPool::make_key
    let proxy = mk_test_proxy(5, "http", "1.2.3.4", 8080, None, None);
    assert_eq!(
        make_ws_pool_key_helper(1, Some(&proxy), base.clone()),
        UpstreamWsPool::make_key(1, Some(&proxy), base)
    );
}

#[tokio::test]
async fn test_mock_ws_server_fingerprint_headers_frames_reuse_and_force_fresh() {
    let dial_count = Arc::new(AtomicUsize::new(0));
    let seen_headers = Arc::new(StdMutex::new(Vec::<std::collections::HashMap<String, String>>::new()));
    let dc_srv = dial_count.clone();
    let sh_srv = seen_headers.clone();

    let server = spawn_mock_ws_server(move |req| {
        dc_srv.fetch_add(1, Ordering::SeqCst);
        sh_srv.lock().unwrap().push(req.headers);
        MockWsHandshakeAction::Accept(Box::new(|mut stream, _req| {
            Box::pin(async move {
                while let Some(frame) = read_ws_frame(&mut stream).await {
                    match frame.opcode {
                        0x1 => {
                            let txt = String::from_utf8_lossy(&frame.payload);
                            let reply = format!("echo:{txt}");
                            let _ = write_ws_frame(&mut stream, &RawWsFrame::text(&reply)).await;
                        }
                        0x2 => {
                            let _ =
                                write_ws_frame(&mut stream, &RawWsFrame::binary(frame.payload))
                                    .await;
                        }
                        0x9 => {
                            let _ =
                                write_ws_frame(&mut stream, &RawWsFrame::pong(frame.payload)).await;
                        }
                        0x8 => {
                            let _ = write_ws_frame(&mut stream, &RawWsFrame::close(1000, "")).await;
                            break;
                        }
                        _ => {}
                    }
                }
            })
        }))
    })
    .await;

    let http_pool = UpstreamClientPool::new();
    let ws_pool = UpstreamWsPool::default();

    // Build converged Codex fingerprint headers (checking WS header fingerprint consistency)
    let seed = generate_fingerprint_seed();
    let acc = mk_test_account(
        10,
        AccountAuthType::Oauth,
        json!({}),
        json!({
            CODEX_FINGERPRINT_MODE_KEY: "full",
            CODEX_FINGERPRINT_SEED_KEY: seed,
        }),
    );
    let fp = resolve_codex_fingerprint_ids(&acc, &HeaderMap::new(), "off").unwrap();
    let mut extra_hdrs = vec![(
        "x-codex-turn-metadata".to_string(),
        r#"{"installation_id":"old"}"#.to_string(),
    )];
    apply_fingerprint_headers(&mut extra_hdrs, &fp);

    let key = UpstreamWsPool::make_key(10, None, "compat-1".into());
    let ws_url = server.ws_url("/v1/responses");

    // 1. Fresh dial (is_oauth = true) -> text + binary + ping/pong frames
    let mut conn = ws_pool
        .checkout_or_dial(
            &http_pool,
            key.clone(),
            true,
            None,
            &ws_url,
            "oauth-bearer-1",
            &extra_hdrs,
            false,
        )
        .await
        .unwrap();
    assert!(!conn.reused);
    assert!(!conn.is_expired());
    assert_eq!(dial_count.load(Ordering::SeqCst), 1);

    // Assert server received converged fingerprint headers + Authorization
    {
        let hdrs = &seen_headers.lock().unwrap()[0];
        assert_eq!(
            hdrs.get("authorization").map(String::as_str),
            Some("Bearer oauth-bearer-1")
        );
        assert_eq!(
            hdrs.get("x-codex-installation-id").map(String::as_str),
            Some(fp.installation_id.as_str())
        );
        assert_eq!(
            hdrs.get("session_id").map(String::as_str),
            fp.session_id.as_deref()
        );
        assert_eq!(
            hdrs.get("x-codex-window-id").map(String::as_str),
            fp.window_id.as_deref()
        );
    }

    // Text frame (with multi-byte UTF-8)
    conn.ws
        .send(WreqWsMsg::text("你好 WS 🚀"))
        .await
        .unwrap();
    let msg1 = conn.ws.next().await.unwrap().unwrap();
    assert_eq!(msg1.into_text().unwrap().as_str(), "echo:你好 WS 🚀");

    // Binary frame
    conn.ws
        .send(WreqWsMsg::binary(vec![1u8, 2, 3, 255]))
        .await
        .unwrap();
    let msg2 = conn.ws.next().await.unwrap().unwrap();
    assert_eq!(msg2.into_data().as_ref(), &[1u8, 2, 3, 255]);

    // Ping -> Pong
    conn.ws
        .send(WreqWsMsg::Ping(bytes::Bytes::from_static(b"ping-1")))
        .await
        .unwrap();
    let msg3 = conn.ws.next().await.unwrap().unwrap();
    assert!(matches!(msg3, WreqWsMsg::Pong(ref b) if b.as_ref() == b"ping-1"));

    // 2. Checkin and reuse same connection (dial_count stays 1, reused == true)
    ws_pool.checkin(conn).await;
    let mut reused_conn = ws_pool
        .checkout_or_dial(
            &http_pool,
            key.clone(),
            true,
            None,
            &ws_url,
            "oauth-bearer-1",
            &extra_hdrs,
            false,
        )
        .await
        .unwrap();
    assert!(reused_conn.reused);
    assert_eq!(dial_count.load(Ordering::SeqCst), 1);

    reused_conn.ws.send(WreqWsMsg::text("turn2")).await.unwrap();
    let msg4 = reused_conn.ws.next().await.unwrap().unwrap();
    assert_eq!(msg4.into_text().unwrap().as_str(), "echo:turn2");
    ws_pool.checkin(reused_conn).await;

    // 3. force_fresh = true bypasses idle pool and dials fresh (is_oauth = false exercises API key client path)
    let fresh_conn = ws_pool
        .checkout_or_dial(
            &http_pool,
            key.clone(),
            false,
            None,
            &ws_url,
            "sk-apikey",
            &[],
            true,
        )
        .await
        .unwrap();
    assert!(!fresh_conn.reused);
    assert_eq!(dial_count.load(Ordering::SeqCst), 2);

    ws_close_with_timeout(fresh_conn.ws);
    ws_pool.evict_all();
    assert!(ws_pool.idle.is_empty());
}

async fn wait_until_idle_entry_closed(ws_pool: &UpstreamWsPool, key: &WsPoolKey, label: &str) {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let closed = match ws_pool.idle.get(key) {
            None => true,
            Some(bucket) => {
                let guard = bucket.lock().await;
                guard.iter().all(|e| e.checkout_tx.is_closed())
            }
        };
        if closed {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for idle WS background task to close ({label})"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn test_ws_idle_keepalive_ping_pong_timeout_and_eviction_paths() {
    let ping_from_client_seen = Arc::new(AtomicUsize::new(0));
    let pong_from_client_seen = Arc::new(AtomicUsize::new(0));
    let pfc = ping_from_client_seen.clone();
    let pofc = pong_from_client_seen.clone();

    let server = spawn_mock_ws_server(move |req| {
        let pfc = pfc.clone();
        let pofc = pofc.clone();
        match req.path.as_str() {
            "/server-ping-and-client-pong" => MockWsHandshakeAction::Accept(Box::new(move |mut stream, _| {
                Box::pin(async move {
                    // Server sends Ping -> client idle task must respond Pong
                    let _ = write_ws_frame(&mut stream, &RawWsFrame::ping(b"srv-ping".to_vec())).await;
                    let mut answered_first_client_ping = false;
                    while let Some(frame) = read_ws_frame(&mut stream).await {
                        match frame.opcode {
                            0xA => {
                                if frame.payload == b"srv-ping" {
                                    pofc.fetch_add(1, Ordering::SeqCst);
                                }
                            }
                            0x9 => {
                                pfc.fetch_add(1, Ordering::SeqCst);
                                // Answer first client Ping with Pong (clears awaiting_pong_since),
                                // ignore second client Ping to trigger WS_IDLE_PONG_TIMEOUT!
                                if !answered_first_client_ping {
                                    answered_first_client_ping = true;
                                    let _ = write_ws_frame(&mut stream, &RawWsFrame::pong(frame.payload)).await;
                                }
                            }
                            0x8 => break,
                            _ => {}
                        }
                    }
                })
            })),
            "/server-close" => MockWsHandshakeAction::Accept(Box::new(|mut stream, _| {
                Box::pin(async move {
                    tokio::time::sleep(Duration::from_millis(15)).await;
                    let _ = write_ws_frame(&mut stream, &RawWsFrame::close(1000, "bye")).await;
                })
            })),
            "/oversized-frame" => MockWsHandshakeAction::Accept(Box::new(|mut stream, _| {
                Box::pin(async move {
                    // Emit RFC 6455 frame header declaring 20 MiB (> UPSTREAM_WS_MAX_FRAME_SIZE 16 MiB)
                    let declared_len: u64 = 20 * 1024 * 1024;
                    let mut hdr = vec![0x81u8, 127u8];
                    hdr.extend_from_slice(&declared_len.to_be_bytes());
                    let _ = stream.write_all(&hdr).await;
                    let _ = stream.flush().await;
                    tokio::time::sleep(Duration::from_millis(200)).await;
                })
            })),
            _ => MockWsHandshakeAction::Accept(Box::new(|mut stream, _| {
                Box::pin(async move {
                    while let Some(frame) = read_ws_frame(&mut stream).await {
                        if frame.opcode == 0x8 {
                            break;
                        }
                    }
                })
            })),
        }
    })
    .await;

    let http_pool = UpstreamClientPool::new();
    let ws_pool = UpstreamWsPool::new();

    // 1. Idle task handles server Ping -> client Pong, client Ping -> server Pong, and then Pong timeout -> dead close (R2-060)
    // Use pong_timeout (30ms) < ping_interval (70ms), mirroring production (15s < 30s), so sleep_until(pong_deadline) fires.
    let k1 = UpstreamWsPool::make_key(1, None, "keepalive".into());
    let c1 = ws_pool
        .checkout_or_dial(
            &http_pool,
            k1.clone(),
            false,
            None,
            &server.ws_url("/server-ping-and-client-pong"),
            "tok",
            &[],
            false,
        )
        .await
        .unwrap();
    ws_pool
        .checkin_with_timings(
            c1,
            Duration::from_millis(70),
            Duration::from_millis(30),
            Duration::from_millis(200),
            Duration::from_millis(200),
        )
        .await;

    // Deterministic poll (up to 2s) waiting for:
    // server Ping -> client Pong, client Ping #1 -> Pong, client Ping #2 -> sleep_until Pong timeout -> task exit
    let k1_deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let pongs = pong_from_client_seen.load(Ordering::SeqCst);
        let pings = ping_from_client_seen.load(Ordering::SeqCst);
        let closed = match ws_pool.idle.get(&k1) {
            None => true,
            Some(bucket) => bucket.lock().await.iter().all(|e| e.checkout_tx.is_closed()),
        };
        if pongs >= 1 && pings >= 2 && closed {
            break;
        }
        assert!(
            Instant::now() < k1_deadline,
            "k1 keepalive timeout did not converge: pongs={pongs}, pings={pings}, closed={closed}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(pong_from_client_seen.load(Ordering::SeqCst) >= 1);
    assert!(ping_from_client_seen.load(Ordering::SeqCst) >= 2);

    // After Pong timeout killed the idle task, checkout_or_dial skips dead entry, removes empty bucket, and dials fresh
    let c1_redial = ws_pool
        .checkout_or_dial(
            &http_pool,
            k1.clone(),
            false,
            None,
            &server.ws_url("/plain"),
            "tok",
            &[],
            false,
        )
        .await
        .unwrap();
    assert!(!c1_redial.reused);

    // 2. Expired CheckedOutWs passed to checkin closes immediately without entering pool
    let mut expired = c1_redial;
    expired.created_at = Instant::now() - MAX_WS_CONN_REUSE_AGE - Duration::from_secs(1);
    assert!(expired.is_expired());
    ws_pool.checkin(expired).await;
    assert!(!ws_pool.idle.contains_key(&k1));

    // 3. Server-initiated Close while idle terminates background task cleanly
    let k2 = UpstreamWsPool::make_key(2, None, "srv-close".into());
    let c2 = ws_pool
        .checkout_or_dial(
            &http_pool,
            k2.clone(),
            false,
            None,
            &server.ws_url("/server-close"),
            "tok",
            &[],
            false,
        )
        .await
        .unwrap();
    ws_pool.checkin(c2).await;
    wait_until_idle_entry_closed(&ws_pool, &k2, "k2 server-close").await;

    // 4. Bucket cap (> 4 idle entries pops oldest) & idle map > 256 periodic pruning branch (R2-060)
    for i in 0..260i64 {
        let stale_key = UpstreamWsPool::make_key(1000 + i, None, "dead".into());
        let (tx, rx) = oneshot::channel();
        drop(rx); // closed channel -> dead entry
        let mut q = VecDeque::new();
        q.push_back(IdleWsEntry {
            created_at: Instant::now(),
            checkout_tx: tx,
            max_message_bytes: None,
            last_response_id: None,
            owner_conn_id: None,
        });
        ws_pool.idle.insert(stale_key, Arc::new(Mutex::new(q)));
    }
    let k_cap = UpstreamWsPool::make_key(3, None, "cap".into());
    for _ in 0..(MAX_IDLE_WS_PER_BUCKET + 1) {
        let c = ws_pool
            .checkout_or_dial(
                &http_pool,
                k_cap.clone(),
                false,
                None,
                &server.ws_url("/plain"),
                "tok",
                &[],
                true,
            )
            .await
            .unwrap();
        ws_pool.checkin(c).await;
    }
    // Periodic pruning cleaned up the 260 dead buckets; k_cap retained at most MAX_IDLE_WS_PER_BUCKET entries
    assert!(ws_pool.idle.len() < 10);
    assert_eq!(ws_pool.idle.get(&k_cap).unwrap().lock().await.len(), MAX_IDLE_WS_PER_BUCKET);

    // 5. evict_account and evict_proxy
    let proxy = mk_test_proxy(55, "http", "1.2.3.4", 8080, None, None);
    let k_proxy = UpstreamWsPool::make_key(4, Some(&proxy), "px".into());
    let (tx_p, _rx_p) = oneshot::channel();
    ws_pool.idle.insert(
        k_proxy.clone(),
        Arc::new(Mutex::new(VecDeque::from([IdleWsEntry {
            created_at: Instant::now(),
            checkout_tx: tx_p,
            max_message_bytes: None,
            last_response_id: None,
            owner_conn_id: None,
        }]))),
    );
    ws_pool.evict_account(3);
    assert!(!ws_pool.idle.contains_key(&k_cap));
    assert!(ws_pool.idle.contains_key(&k_proxy));
    ws_pool.evict_proxy(55);
    assert!(!ws_pool.idle.contains_key(&k_proxy));

    // 6. R2-221: Stalled idle handoff times out without holding bucket lock and falls back to fresh dial
    let k_stall = UpstreamWsPool::make_key(5, None, "stall".into());
    let (stall_tx, stall_rx) = oneshot::channel();
    // Hold stall_rx without replying to simulate a wedged keepalive task
    let _hold_rx = tokio::spawn(async move {
        let _reply_tx = stall_rx.await;
        tokio::time::sleep(Duration::from_secs(5)).await; // MOCK-LATENCY: simulate wedged keepalive task
    });
    ws_pool.idle.insert(
        k_stall.clone(),
        Arc::new(Mutex::new(VecDeque::from([IdleWsEntry {
            created_at: Instant::now(),
            checkout_tx: stall_tx,
            max_message_bytes: None,
            last_response_id: None,
            owner_conn_id: None,
        }]))),
    );
    let recovered = ws_pool
        .checkout_or_dial_with_timeouts(
            &http_pool,
            k_stall,
            false,
            None,
            &server.ws_url("/plain"),
            "tok",
            &[],
            false,
            None,
            true,
            WsCheckoutAffinity::default(),
            Duration::from_millis(40),
            Duration::from_secs(5),
            Duration::from_secs(5),
        )
        .await
        .unwrap();
    assert!(!recovered.reused);
    ws_close_with_timeout(recovered.ws);

    // 7. R2-229: Oversized frame (> 16 MiB UPSTREAM_WS_MAX_FRAME_SIZE) rejected by client reader
    let k_big = UpstreamWsPool::make_key(6, None, "big".into());
    let mut c_big = ws_pool
        .checkout_or_dial(
            &http_pool,
            k_big,
            false,
            None,
            &server.ws_url("/oversized-frame"),
            "tok",
            &[],
            false,
        )
        .await
        .unwrap();
    let frame_res = c_big.ws.next().await;
    assert!(matches!(frame_res, Some(Err(_)) | None));

    // 8. Idle loop MAX_WS_CONN_REUSE_AGE retirement inside background task + ping_interval tick while awaiting_pong_since is set
    let k_age = UpstreamWsPool::make_key(7, None, "age-retire".into());
    let mut c_age = ws_pool
        .checkout_or_dial(
            &http_pool,
            k_age.clone(),
            false,
            None,
            &server.ws_url("/plain"),
            "tok",
            &[],
            false,
        )
        .await
        .unwrap();
    // Nearly expired (25ms left) so checkin spawns task, then ping tick wakes loop after MAX_WS_CONN_REUSE_AGE
    c_age.created_at = Instant::now() - MAX_WS_CONN_REUSE_AGE + Duration::from_millis(25);
    ws_pool
        .checkin_with_timings(
            c_age,
            Duration::from_millis(45),
            Duration::from_millis(200),
            Duration::from_millis(200),
            Duration::from_millis(200),
        )
        .await;

    // ping_interval (25ms) < pong_timeout (200ms) with server never replying Pong -> second ping_interval tick hits awaiting_pong_since.is_some() close branch
    let k_ping2 = UpstreamWsPool::make_key(8, None, "ping2-timeout".into());
    let c_ping2 = ws_pool
        .checkout_or_dial(
            &http_pool,
            k_ping2.clone(),
            false,
            None,
            &server.ws_url("/plain"),
            "tok",
            &[],
            false,
        )
        .await
        .unwrap();
    ws_pool
        .checkin_with_timings(
            c_ping2,
            Duration::from_millis(25),
            Duration::from_millis(200),
            Duration::from_millis(200),
            Duration::from_millis(200),
        )
        .await;

    // 9. Loop-top pong expiry check (`sent_at.elapsed() >= pong_timeout_dur`) + zero control_send_timeout error exit
    let k_zero_ctrl = UpstreamWsPool::make_key(9, None, "zero-ctrl".into());
    let c_zero_ctrl = ws_pool
        .checkout_or_dial(
            &http_pool,
            k_zero_ctrl.clone(),
            false,
            None,
            &server.ws_url("/plain"),
            "tok",
            &[],
            false,
        )
        .await
        .unwrap();
    ws_pool
        .checkin_with_timings(
            c_zero_ctrl,
            Duration::from_millis(15),
            Duration::from_millis(100),
            Duration::ZERO,
            Duration::from_millis(100),
        )
        .await;

    let k_zero_pong = UpstreamWsPool::make_key(10, None, "zero-pong".into());
    let c_zero_pong = ws_pool
        .checkout_or_dial(
            &http_pool,
            k_zero_pong.clone(),
            false,
            None,
            &server.ws_url("/server-ping-and-client-pong"),
            "tok",
            &[],
            false,
        )
        .await
        .unwrap();
    ws_pool
        .checkin_with_timings(
            c_zero_pong,
            Duration::from_millis(15),
            Duration::ZERO,
            Duration::from_millis(200),
            Duration::from_millis(200),
        )
        .await;

    // Deterministically verify every single background keepalive retirement task actually terminated!
    wait_until_idle_entry_closed(&ws_pool, &k_age, "k_age MAX_WS_CONN_REUSE_AGE").await;
    wait_until_idle_entry_closed(&ws_pool, &k_ping2, "k_ping2 second-tick pong timeout").await;
    wait_until_idle_entry_closed(&ws_pool, &k_zero_ctrl, "k_zero_ctrl send timeout").await;
    wait_until_idle_entry_closed(&ws_pool, &k_zero_pong, "k_zero_pong loop-top expiry").await;
}

#[tokio::test]
async fn test_ws_handshake_error_branches_and_upstream_error_classification() {
    let server = spawn_mock_ws_server(|req| match req.path.as_str() {
        "/reject-401" => MockWsHandshakeAction::RejectHttp {
            status: 401,
            headers: vec![("Content-Type".into(), "application/json".into())],
            body: br#"{"error":"invalid_token"}"#.to_vec(),
        },
        "/reject-403-html" => MockWsHandshakeAction::RejectHttp {
            status: 403,
            headers: vec![("Content-Type".into(), "text/html; charset=utf-8".into())],
            body: b"<html>Just a moment</html>".to_vec(),
        },
        "/reject-429" => MockWsHandshakeAction::RejectHttp {
            status: 429,
            headers: vec![("Retry-After".into(), "45".into())],
            body: b"rate limited".to_vec(),
        },
        "/reject-oversized" => MockWsHandshakeAction::RejectHttp {
            status: 503,
            headers: vec![("Content-Type".into(), "text/plain".into())],
            body: vec![b'x'; WS_REJECTION_BODY_MAX_BYTES + 1],
        },
        "/reject-empty" => MockWsHandshakeAction::RejectHttp {
            status: 502,
            headers: vec![],
            body: Vec::new(),
        },
        "/bad-accept" => MockWsHandshakeAction::BadAcceptKey,
        "/hang" => MockWsHandshakeAction::HangHandshake,
        "/drop" => MockWsHandshakeAction::DropImmediately,
        _ => MockWsHandshakeAction::RejectHttp {
            status: 503,
            headers: vec![],
            body: b"unavailable".to_vec(),
        },
    })
    .await;

    let http_pool = UpstreamClientPool::new();
    let ws_pool = UpstreamWsPool::new();
    let key = UpstreamWsPool::make_key(20, None, "err-test".into());

    // 1. Invalid proxy -> WsDialFailure with status=None and UPSTREAM_PROXY_INVALID
    let bad_proxy = mk_test_proxy(88, "http", "bad host\r\n", -1, None, None);
    let f_proxy = ws_pool
        .checkout_or_dial(
            &http_pool,
            key.clone(),
            true,
            Some(&bad_proxy),
            &server.ws_url("/reject-401"),
            "tok",
            &[],
            false,
        )
        .await
        .err()
        .unwrap();
    assert_eq!(f_proxy.status, None);
    assert!(matches!(f_proxy.error, AppError::Api { ref code, .. } if code == "UPSTREAM_PROXY_INVALID"));

    // 2. HTTP 401 JSON rejection preserves status + body for classify_upstream_error (R2-061)
    let f_401 = ws_pool
        .checkout_or_dial(
            &http_pool,
            key.clone(),
            false,
            None,
            &server.ws_url("/reject-401"),
            "tok",
            &[],
            false,
        )
        .await
        .err()
        .unwrap();
    assert_eq!(f_401.status, Some(401));
    assert!(f_401.body.contains("invalid_token"));
    assert!(matches!(
        classify_upstream_error(401, &f_401.headers, &f_401.body),
        UpstreamErrorAction::OAuthTokenInvalid { .. }
    ));

    // 3. HTTP 403 HTML rejection preserves real body (and falls back cleanly when oversized/empty) (R2-061 + R2-250)
    let f_403 = ws_pool
        .checkout_or_dial(
            &http_pool,
            key.clone(),
            false,
            None,
            &server.ws_url("/reject-403-html"),
            "tok",
            &[],
            false,
        )
        .await
        .err()
        .unwrap();
    assert_eq!(f_403.status, Some(403));
    assert!(f_403.body.contains("Just a moment"));
    assert_eq!(
        classify_upstream_error(403, &f_403.headers, &f_403.body),
        UpstreamErrorAction::CloudflareHtml403 { cooldown_secs: 60 }
    );

    // 4. HTTP 429 preserves Retry-After header and rejection body
    let f_429 = ws_pool
        .checkout_or_dial(
            &http_pool,
            key.clone(),
            false,
            None,
            &server.ws_url("/reject-429"),
            "tok",
            &[],
            false,
        )
        .await
        .err()
        .unwrap();
    assert_eq!(f_429.status, Some(429));
    assert_eq!(f_429.body, "rate limited");
    assert_eq!(
        classify_upstream_error(429, &f_429.headers, &f_429.body),
        UpstreamErrorAction::UsageLimitOrQuota {
            retry_after_secs: Some(45)
        }
    );

    // 4b. Oversized (>256 KiB) and empty rejection bodies fall back to controlled placeholder
    let f_over = ws_pool
        .checkout_or_dial(
            &http_pool,
            key.clone(),
            false,
            None,
            &server.ws_url("/reject-oversized"),
            "tok",
            &[],
            false,
        )
        .await
        .err()
        .unwrap();
    assert_eq!(f_over.status, Some(503));
    assert_eq!(f_over.body, "HTTP 503 websocket handshake rejected");

    let f_empty = ws_pool
        .checkout_or_dial(
            &http_pool,
            key.clone(),
            false,
            None,
            &server.ws_url("/reject-empty"),
            "tok",
            &[],
            false,
        )
        .await
        .err()
        .unwrap();
    assert_eq!(f_empty.status, Some(502));
    assert_eq!(f_empty.body, "HTTP 502 websocket handshake rejected");

    // 5. Bad Sec-WebSocket-Accept -> UPSTREAM_WS_UPGRADE_FAILED (sanitized message, no raw error)
    let f_bad = ws_pool
        .checkout_or_dial(
            &http_pool,
            key.clone(),
            false,
            None,
            &server.ws_url("/bad-accept"),
            "tok",
            &[],
            false,
        )
        .await
        .err()
        .unwrap();
    assert!(matches!(
        f_bad.error,
        AppError::Api { ref code, ref message, .. }
            if (code == "UPSTREAM_WS_UPGRADE_FAILED" && message == "Upstream WebSocket upgrade failed (HTTP 101)")
                || code == "UPSTREAM_WS_DIAL_FAILED"
    ));

    // 6. Drop immediately -> UPSTREAM_WS_DIAL_FAILED (sanitized message, no raw transport error)
    let f_drop = ws_pool
        .checkout_or_dial(
            &http_pool,
            key.clone(),
            false,
            None,
            &server.ws_url("/drop"),
            "tok",
            &[],
            false,
        )
        .await
        .err()
        .unwrap();
    assert!(matches!(
        f_drop.error,
        AppError::Api { ref code, ref message, .. }
            if code == "UPSTREAM_WS_DIAL_FAILED" && message == "Upstream WebSocket dial failed"
    ));

    // 7. Handshake hang -> UPSTREAM_WS_DIAL_TIMEOUT
    let f_to = ws_pool
        .checkout_or_dial_with_timeouts(
            &http_pool,
            key,
            false,
            None,
            &server.ws_url("/hang"),
            "tok",
            &[],
            false,
            None,
            true,
            WsCheckoutAffinity::default(),
            Duration::from_millis(50),
            Duration::from_millis(80),
            Duration::from_millis(80),
        )
        .await
        .err()
        .unwrap();
    assert!(matches!(f_to.error, AppError::Api { ref code, status: 504, .. } if code == "UPSTREAM_WS_DIAL_TIMEOUT"));
}

#[test]
fn test_rewrite_capacity_shed_ws_frame() {
    assert!(rewrite_capacity_shed_ws_frame("not json").is_none());
    assert!(
        rewrite_capacity_shed_ws_frame(r#"{"type":"response.output_text.delta","delta":"hi"}"#)
            .is_none()
    );
    let raw = r#"{"type":"error","error":{"code":"server_is_overloaded","type":"overloaded_error","retry_after":42,"headers":{"retry-after":"42","x-trace":"ok"}}}"#;
    let rewritten = rewrite_capacity_shed_ws_frame(raw).expect("must rewrite");
    let v: serde_json::Value = serde_json::from_str(&rewritten).unwrap();
    assert_eq!(v["error"]["code"], "server_error");
    assert_eq!(v["error"]["type"], "server_error");
    assert!(v["error"].get("retry_after").is_none());
    assert!(v["error"]["headers"].get("retry-after").is_none());
    assert_eq!(v["error"]["headers"]["x-trace"], "ok");

    // Mixed-case & whitespace-padded markers pass the ASCII fast-screen and rewrite cleanly
    for case in [
        r#"{"type":"error","error":{"code":"SERVER_IS_OVERLOADED","retry_after":10,"resets_in_seconds":20,"resets_at":1999999999}}"#,
        r#"{"type":"response.failed","response":{"error":{"code":"Model_At_Capacity","retry_after":11}}}"#,
        r#"{"type":"error","error":{"code":" SlOw_DoWn ","type":"RATE_LIMIT_ERROR","retry_after":12}}"#,
        r#"{"type":"response.failed","response":{"error":{"code":"POLICY_CAPACITY_UNAVAILABLE","resets_in_seconds":30}}}"#,
        r#"{"type":"error","error":{"type":"Overloaded_Error","retry_after":15}}"#,
        r#"{"type":"error","error":{"message":"Upstream SERVER_IS_OVERLOADED now","retry_after":25}}"#,
        r#"{"type":"response.failed","response":{"error":{"message":"Upstream Model_At_Capacity","resets_at":1999999999}}}"#,
    ] {
        let out = rewrite_capacity_shed_ws_frame(case)
            .unwrap_or_else(|| panic!("expected WS capacity-shed rewrite for {case}"));
        let parsed: serde_json::Value = serde_json::from_str(&out).unwrap();
        let err_obj = parsed
            .pointer("/response/error")
            .or_else(|| parsed.get("error"))
            .unwrap();
        assert_eq!(err_obj["code"], "server_error", "case={case}");
        assert!(err_obj.get("retry_after").is_none(), "case={case}");
        assert!(err_obj.get("resets_in_seconds").is_none(), "case={case}");
        assert!(err_obj.get("resets_at").is_none(), "case={case}");
    }

    // Fast-screen false-positive safety: non-error delta mentioning capacity markers MUST stay untouched
    assert!(
        rewrite_capacity_shed_ws_frame(
            r#"{"type":"response.output_text.delta","delta":"Handle server_is_overloaded and SLOW_DOWN gracefully"}"#
        )
        .is_none()
    );

    // Rate-limit frames (even when diagnostic message mentions capacity marker) MUST NOT be rewritten
    for untouched in [
        r#"{"type":"error","error":{"type":"rate_limit_error","message":"limit hit","retry_after":60}}"#,
        r#"{"type":"error","error":{"type":"insufficient_quota","message":"quota empty"}}"#,
        r#"{"type":"error","error":{"code":"usage_limit_reached","message":"server_is_overloaded","retry_after":90}}"#,
    ] {
        assert!(
            rewrite_capacity_shed_ws_frame(untouched).is_none(),
            "rate-limit WS frame must not be rewritten: {untouched}"
        );
    }
}

#[test]
fn test_outbound_handshake_compat_key_semantics_and_isolation() {
    let base_out = vec![
        ("X-Codex-Installation-Id".into(), "inst-1".into()),
        ("User-Agent".into(), "codex_cli_rs/0.1 (Mac OS 15.3.0; arm64) Ghostty".into()),
        ("session_id".into(), "s-old".into()),
        ("SESSION_ID".into(), "  s-final  ".into()),
        ("x-unrelated".into(), "ignored-1".into()),
    ];
    let key_base = compute_outbound_handshake_compat_key(
        7,
        &base_out,
        "wss://chatgpt.com/backend-api/codex/responses",
        "full",
        "tok-1",
    );
    assert_eq!(key_base.len(), 32);

    // Same effective values in different order / casing / unrelated header produce identical key
    let reordered = vec![
        ("session_id".into(), "s-final".into()),
        ("user-agent".into(), "codex_cli_rs/0.1 (Mac OS 15.3.0; arm64) Ghostty".into()),
        ("x-codex-installation-id".into(), "inst-1".into()),
        ("x-unrelated".into(), "ignored-2".into()),
    ];
    assert_eq!(
        key_base,
        compute_outbound_handshake_compat_key(
            7,
            &reordered,
            "wss://chatgpt.com/backend-api/codex/responses",
            "full",
            "tok-1",
        )
    );

    // Matches HeaderMap-based compute_handshake_compat_key for equivalent header map
    let mut hm = HeaderMap::new();
    hm.insert("x-codex-installation-id", HeaderValue::from_static("inst-1"));
    hm.insert(
        "user-agent",
        HeaderValue::from_static("codex_cli_rs/0.1 (Mac OS 15.3.0; arm64) Ghostty"),
    );
    hm.insert("session_id", HeaderValue::from_static("s-final"));
    assert_eq!(
        key_base,
        compute_handshake_compat_key(
            7,
            &hm,
            "wss://chatgpt.com/backend-api/codex/responses",
            "full",
            "tok-1",
        )
    );

    // Duplicate header override semantics: using last value differs from first value
    let first_only = vec![
        ("x-codex-installation-id".into(), "inst-1".into()),
        ("user-agent".into(), "codex_cli_rs/0.1 (Mac OS 15.3.0; arm64) Ghostty".into()),
        ("session_id".into(), "s-old".into()),
    ];
    assert_ne!(
        key_base,
        compute_outbound_handshake_compat_key(
            7,
            &first_only,
            "wss://chatgpt.com/backend-api/codex/responses",
            "full",
            "tok-1",
        )
    );

    // Isolates api_key_id, ws_url, fingerprint_mode, bearer_token, and tracked headers
    assert_ne!(
        key_base,
        compute_outbound_handshake_compat_key(
            8,
            &reordered,
            "wss://chatgpt.com/backend-api/codex/responses",
            "full",
            "tok-1",
        )
    );
    assert_ne!(
        key_base,
        compute_outbound_handshake_compat_key(
            7,
            &reordered,
            "wss://api.openai.com/v1/responses",
            "full",
            "tok-1",
        )
    );
    assert_ne!(
        key_base,
        compute_outbound_handshake_compat_key(
            7,
            &reordered,
            "wss://chatgpt.com/backend-api/codex/responses",
            "device",
            "tok-1",
        )
    );
    assert_ne!(
        key_base,
        compute_outbound_handshake_compat_key(
            7,
            &reordered,
            "wss://chatgpt.com/backend-api/codex/responses",
            "full",
            "tok-2",
        )
    );
    for tracked in [
        "session-id",
        "session_id",
        "conversation_id",
        "x-codex-installation-id",
        "x-codex-beta-features",
        "x-codex-exclude",
        "x-codex-exclude-stream-fields",
        "x-openai-internal-codex-responses-lite",
        "openai-beta",
        "originator",
        "user-agent",
    ] {
        let mut h = reordered.clone();
        h.push((tracked.into(), "mutated-value".into()));
        assert_ne!(
            key_base,
            compute_outbound_handshake_compat_key(
                7,
                &h,
                "wss://chatgpt.com/backend-api/codex/responses",
                "full",
                "tok-1",
            ),
            "tracked header {tracked} must isolate compat key"
        );
    }
}

#[test]
fn test_parse_ws_max_message_bytes_and_exclude_header_isolation() {
    // 1. HeaderMap compat key isolates x-codex-exclude and x-codex-exclude-stream-fields
    let base_hdrs = HeaderMap::new();
    let base_key = compute_handshake_compat_key(1, &base_hdrs, "wss://up/v1", "full", "tok");
    for name in ["x-codex-exclude", "x-codex-exclude-stream-fields"] {
        let mut h = base_hdrs.clone();
        h.insert(name, HeaderValue::from_static("reasoning.encrypted_content"));
        assert_ne!(
            base_key,
            compute_handshake_compat_key(1, &h, "wss://up/v1", "full", "tok"),
            "compat key must isolate {name}"
        );
    }

    // 2. parse_ws_max_message_bytes boundary checks
    assert_eq!(parse_ws_max_message_bytes(&HeaderMap::new()), None);
    for (raw, expected) in [
        ("", None),
        ("   ", None),
        ("abc", None),
        ("-1024", None),
        ("0", None),
        ("4095", None),
        ("4096", Some(4096)),
        ("  65536  ", Some(65536)),
        ("33554432", Some(UPSTREAM_WS_MAX_MESSAGE_SIZE)),
        ("99999999", Some(UPSTREAM_WS_MAX_MESSAGE_SIZE)),
    ] {
        let mut h = HeaderMap::new();
        h.insert(
            "x-codex-websocket-max-message-bytes",
            HeaderValue::from_str(raw).unwrap(),
        );
        assert_eq!(parse_ws_max_message_bytes(&h), expected, "raw={raw:?}");
    }
}

#[tokio::test]
async fn test_ws_pool_preserves_max_message_bytes_across_reuse() {
    use tokio::io::AsyncReadExt;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut buf = vec![0u8; 4096];
        let mut len = 0usize;
        while len < buf.len() {
            let n = stream.read(&mut buf[len..]).await.unwrap();
            if n == 0 {
                return;
            }
            len += n;
            if buf[..len].windows(4).any(|w| w == b"\r\n\r\n") {
                break;
            }
        }
        let req_text = String::from_utf8_lossy(&buf[..len]);
        let ws_key = req_text
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.trim()
                    .eq_ignore_ascii_case("sec-websocket-key")
                    .then(|| v.trim().to_string())
            })
            .unwrap();
        let accept = crate::test_support::ws_accept_key(&ws_key);
        let resp = format!(
            "HTTP/1.1 101 Switching Protocols\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Accept: {accept}\r\n\
             x-codex-websocket-max-message-bytes: 16384\r\n\r\n"
        );
        stream.write_all(resp.as_bytes()).await.unwrap();
        stream.flush().await.unwrap();
        while let Some(frame) = read_ws_frame(&mut stream).await {
            if frame.opcode == 0x8 {
                let _ = write_ws_frame(&mut stream, &RawWsFrame::close(1000, "")).await;
                break;
            }
        }
    });

    let http_pool = UpstreamClientPool::new();
    let ws_pool = UpstreamWsPool::new();
    let key = UpstreamWsPool::make_key(42, None, "max-msg-reuse".into());
    let ws_url = format!("ws://{addr}/v1/responses");

    let conn1 = ws_pool
        .checkout_or_dial(&http_pool, key.clone(), false, None, &ws_url, "tok", &[], false)
        .await
        .unwrap();
    assert!(!conn1.reused);
    assert_eq!(conn1.max_message_bytes, Some(16384));

    ws_pool.checkin(conn1).await;

    let conn2 = ws_pool
        .checkout_or_dial(&http_pool, key, false, None, &ws_url, "tok", &[], false)
        .await
        .unwrap();
    assert!(conn2.reused);
    assert_eq!(conn2.max_message_bytes, Some(16384));

    ws_close_with_timeout(conn2.ws);
    ws_pool.evict_all();
    let _ = tokio::time::timeout(Duration::from_secs(2), srv).await;
}

#[tokio::test]
async fn test_ws_pool_predial_slot_dedup_cap_idle_gate_and_eviction_epoch() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let srv = tokio::spawn(async move {
        if let Ok((mut stream, _)) = listener.accept().await {
            let mut req_buf = [0u8; 4096];
            let n = stream.read(&mut req_buf).await.unwrap_or(0);
            let req_str = String::from_utf8_lossy(&req_buf[..n]);
            let ws_key = req_str
                .lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.trim()
                        .eq_ignore_ascii_case("sec-websocket-key")
                        .then(|| v.trim().to_string())
                })
                .unwrap();
            let accept = crate::test_support::ws_accept_key(&ws_key);
            let resp = format!(
                "HTTP/1.1 101 Switching Protocols\r\n\
                 Upgrade: websocket\r\n\
                 Connection: Upgrade\r\n\
                 Sec-WebSocket-Accept: {accept}\r\n\r\n"
            );
            stream.write_all(resp.as_bytes()).await.unwrap();
            stream.flush().await.unwrap();
            while let Some(frame) = read_ws_frame(&mut stream).await {
                if frame.opcode == 0x8 {
                    let _ = write_ws_frame(&mut stream, &RawWsFrame::close(1000, "")).await;
                    break;
                }
            }
        }
    });

    let http_pool = UpstreamClientPool::new();
    let ws_pool = UpstreamWsPool::new();
    let key = UpstreamWsPool::make_key(77, None, "predial-slot-key".into());
    let ws_url = format!("ws://{addr}/v1/responses");

    // 1. Per-key dedup & RAII drop release
    assert!(!ws_pool.has_idle(&key).await);
    let slot1 = ws_pool.try_acquire_predial_slot(key.clone()).await;
    assert!(slot1.is_some());
    assert!(
        ws_pool.try_acquire_predial_slot(key.clone()).await.is_none(),
        "duplicate in-flight pre-dial for same WsPoolKey must be rejected"
    );
    drop(slot1);
    assert!(
        ws_pool.try_acquire_predial_slot(key.clone()).await.is_some(),
        "dropping WsPredialSlotGuard must immediately release key"
    );

    // 2. Global WS_PREDIAL_MAX_INFLIGHT cap enforcement
    let mut held = Vec::new();
    for i in 0..WS_PREDIAL_MAX_INFLIGHT {
        let k = UpstreamWsPool::make_key(1000 + i as i64, None, format!("cap-{i}"));
        held.push(
            ws_pool
                .try_acquire_predial_slot(k)
                .await
                .expect("under cap must succeed"),
        );
    }
    let overflow_key = UpstreamWsPool::make_key(9999, None, "overflow".into());
    assert!(
        ws_pool.try_acquire_predial_slot(overflow_key).await.is_none(),
        "global WS_PREDIAL_MAX_INFLIGHT cap must reject excess pre-dials"
    );
    drop(held);

    // 3. Once a live socket is checked in, has_idle is true and slot acquisition returns None
    let conn = ws_pool
        .checkout_or_dial(&http_pool, key.clone(), false, None, &ws_url, "tok", &[], true)
        .await
        .unwrap();
    ws_pool.checkin(conn).await;
    assert!(ws_pool.has_idle(&key).await);
    assert!(ws_pool.try_acquire_predial_slot(key.clone()).await.is_none());

    // 4. Eviction bumps monotonic eviction_epoch across all eviction APIs
    let ep0 = ws_pool.eviction_epoch();
    ws_pool.evict_account(77);
    let ep1 = ws_pool.eviction_epoch();
    assert!(ep1 > ep0);
    ws_pool.evict_proxy(1);
    let ep2 = ws_pool.eviction_epoch();
    assert!(ep2 > ep1);
    ws_pool.evict_all();
    let ep3 = ws_pool.eviction_epoch();
    assert!(ep3 > ep2);

    let _ = tokio::time::timeout(Duration::from_secs(2), srv).await;
}

#[tokio::test]
async fn test_ws_pool_response_id_affinity_and_stateful_bucket_protection() {
    assert!(
        MAX_WS_CONN_REUSE_AGE <= Duration::from_secs(50 * 60),
        "MAX_WS_CONN_REUSE_AGE must leave safe headroom before upstream 60m hard limit"
    );
    assert_eq!(MAX_WS_CONN_REUSE_AGE, Duration::from_secs(45 * 60));

    let server = spawn_mock_ws_server(|_req| {
        MockWsHandshakeAction::Accept(Box::new(|mut stream, _| {
            Box::pin(async move {
                while let Some(frame) = read_ws_frame(&mut stream).await {
                    if frame.opcode == 0x8 {
                        break;
                    }
                }
            })
        }))
    })
    .await;
    let http_pool = UpstreamClientPool::new();
    let ws_pool = UpstreamWsPool::new();
    let key = UpstreamWsPool::make_key(99, None, "affinity-bucket".into());
    let ws_url = server.ws_url("/plain");

    // 1. Check in a stateful connection bound to resp_main_1 (owner conn_main) and a stateless connection.
    let mut c_main = ws_pool
        .checkout_or_dial(&http_pool, key.clone(), false, None, &ws_url, "tok", &[], true)
        .await
        .unwrap();
    c_main.set_affinity(Some("resp_main_1".into()), Some("conn_main".into()));
    ws_pool.checkin(c_main).await;

    let mut c_sub = ws_pool
        .checkout_or_dial(&http_pool, key.clone(), false, None, &ws_url, "tok", &[], true)
        .await
        .unwrap();
    c_sub.set_affinity(Some("resp_sub_1".into()), Some("conn_sub".into()));
    ws_pool.checkin(c_sub).await;

    // 2. Concurrent SubAgent/Prewarm turn (owner conn_other, no previous_response_id) must NOT steal
    //    either stateful connection; it dials a fresh socket instead.
    let c_other = ws_pool
        .checkout_or_dial_with_affinity(
            &http_pool,
            key.clone(),
            false,
            None,
            &ws_url,
            "tok",
            &[],
            false,
            None,
            true,
            WsCheckoutAffinity {
                expected_prev_resp_id: None,
                downstream_conn_id: Some("conn_other"),
            },
        )
        .await
        .unwrap();
    assert!(!c_other.reused, "must not steal another session's stateful WS socket");
    assert_eq!(c_other.last_response_id, None);
    ws_pool.checkin(c_other).await;

    // 3. Main session requesting `resp_main_1` via `checkout_idle_exact_response_id` gets its exact socket
    //    without disturbing `resp_sub_1`.
    let got_main = ws_pool
        .checkout_idle_exact_response_id(&key, "resp_main_1")
        .await
        .expect("exact affinity hit for resp_main_1");
    assert!(got_main.reused);
    assert_eq!(got_main.last_response_id.as_deref(), Some("resp_main_1"));
    assert_eq!(got_main.owner_conn_id.as_deref(), Some("conn_main"));
    ws_pool.checkin(got_main).await;

    // 4. Requesting an unknown `previous_response_id` picks the stateless socket (never steals resp_main_1/resp_sub_1).
    let got_miss = ws_pool
        .checkout_or_dial_with_affinity(
            &http_pool,
            key.clone(),
            false,
            None,
            &ws_url,
            "tok",
            &[],
            false,
            None,
            true,
            WsCheckoutAffinity {
                expected_prev_resp_id: Some("resp_unknown_999"),
                downstream_conn_id: Some("conn_other"),
            },
        )
        .await
        .unwrap();
    assert!(got_miss.reused, "should reuse stateless idle socket");
    assert_eq!(got_miss.last_response_id, None);
    ws_close_with_timeout(got_miss.ws);

    // 5. Sub session still finds its exact `resp_sub_1` socket intact!
    let got_sub = ws_pool
        .checkout_idle_exact_response_id(&key, "resp_sub_1")
        .await
        .expect("resp_sub_1 must remain untouched in bucket");
    assert_eq!(got_sub.last_response_id.as_deref(), Some("resp_sub_1"));
    ws_pool.checkin(got_sub).await;

    // 6. Bucket overflow (`MAX_IDLE_WS_PER_BUCKET = 8`) evicts stateless entries first, protecting stateful ones.
    let mut stateless_extras = Vec::new();
    for _ in 0..(MAX_IDLE_WS_PER_BUCKET - 2) {
        let c = ws_pool
            .checkout_or_dial(&http_pool, key.clone(), false, None, &ws_url, "tok", &[], true)
            .await
            .unwrap();
        stateless_extras.push(c);
    }
    for c in stateless_extras {
        ws_pool.checkin(c).await;
    }
    // Check in one more stateful socket when bucket is full (8/8) -> stateless socket must be evicted, not resp_main_1!
    let mut c_extra_stateful = ws_pool
        .checkout_or_dial(&http_pool, key.clone(), false, None, &ws_url, "tok", &[], true)
        .await
        .unwrap();
    c_extra_stateful.set_affinity(Some("resp_third".into()), Some("conn_third".into()));
    ws_pool.checkin(c_extra_stateful).await;

    assert!(
        ws_pool
            .checkout_idle_exact_response_id(&key, "resp_main_1")
            .await
            .is_some(),
        "stateful resp_main_1 must survive bucket overflow when stateless entries can be evicted"
    );
    ws_pool.evict_all();
}
