use super::*;
use crate::test_support::{MockHttpAction, mk_test_proxy, spawn_mock_http_server};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

#[test]
fn test_proxy_config_fingerprint_changes_on_every_field() {
    assert_eq!(proxy_config_fingerprint(None), 0);
    let base = mk_test_proxy(1, "http", "1.2.3.4", 8080, Some("user"), Some("pass"));
    let fp_base = proxy_config_fingerprint(Some(&base));
    assert_ne!(fp_base, 0);
    assert_eq!(fp_base, proxy_config_fingerprint(Some(&base)));

    let mut diff_id = base.clone();
    diff_id.id = 2;
    assert_ne!(fp_base, proxy_config_fingerprint(Some(&diff_id)));

    let mut diff_proto = base.clone();
    diff_proto.protocol = "socks5".into();
    assert_ne!(fp_base, proxy_config_fingerprint(Some(&diff_proto)));

    let mut diff_host = base.clone();
    diff_host.host = "5.6.7.8".into();
    assert_ne!(fp_base, proxy_config_fingerprint(Some(&diff_host)));

    let mut diff_port = base.clone();
    diff_port.port = 8081;
    assert_ne!(fp_base, proxy_config_fingerprint(Some(&diff_port)));

    let mut diff_user = base.clone();
    diff_user.username = Some("user2".into());
    assert_ne!(fp_base, proxy_config_fingerprint(Some(&diff_user)));

    let mut diff_pass = base.clone();
    diff_pass.password_plain = Some("pass2".into());
    assert_ne!(fp_base, proxy_config_fingerprint(Some(&diff_pass)));
}

#[test]
fn test_pool_builds_all_protocols_special_credentials_and_h1_fallback_modes() {
    let pool = UpstreamClientPool::default();

    // Direct + HTTP + HTTPS + SOCKS5 + SOCKS5H + special characters & password-only (R2-187)
    let proxies = vec![
        mk_test_proxy(1, "http", "1.2.3.4", 8080, Some("u#/@:%"), Some("p#/@:% space中文")),
        mk_test_proxy(2, "https", "proxy.example.com", 8443, Some("only-user"), None),
        mk_test_proxy(3, "socks5", "1.2.3.5", 1080, None, Some("only#pass/1")),
        mk_test_proxy(4, "socks5h", "2001:db8::1", 1081, None, None),
    ];

    for p in &proxies {
        let og = pool.acquire_oauth_client(100 + p.id, Some(p)).unwrap();
        let ag = pool.acquire_apikey_client(100 + p.id, Some(p)).unwrap();
        assert!(!Arc::ptr_eq(&og.entry, &ag.entry));
        // Accessing client() works cleanly
        let _ = og.client();
        let _ = ag.client();
    }

    // Trigger H1 fallback on proxy 1 and verify both OAuthFirefoxH1Fallback & ApiKeyH1Fallback build
    let cfg = TransportCooldownSettings {
        h2_fallback_error_threshold: 2,
        h2_fallback_window_seconds: 60,
        h2_fallback_ttl_seconds: 600,
        ..Default::default()
    };
    let t0 = Instant::now();
    pool.record_proxy_h2_error_at(1, &cfg, t0);
    assert!(!pool.is_proxy_in_h1_fallback(Some(1)));
    assert!(!pool.is_proxy_in_h1_fallback(None));
    tracing::subscriber::with_default(crate::test_support::EnabledTracingSubscriber, || {
        pool.record_proxy_h2_error_at(1, &cfg, t0 + Duration::from_secs(4));
    });
    assert!(pool.is_proxy_in_h1_fallback(Some(1)));

    let h1_oauth = pool.acquire_oauth_client(200, Some(&proxies[0])).unwrap();
    let h1_api = pool.acquire_apikey_client(200, Some(&proxies[0])).unwrap();
    assert!(!Arc::ptr_eq(&h1_oauth.entry, &h1_api.entry));

    // Proxy config edit (different password) immediately isolates pool key (R2-023)
    let mut edited = proxies[1].clone();
    edited.password_plain = Some("rotated-secret".into());
    let before = pool.acquire_oauth_client(102, Some(&proxies[1])).unwrap();
    let after = pool.acquire_oauth_client(102, Some(&edited)).unwrap();
    assert!(!Arc::ptr_eq(&before.entry, &after.entry));
}

#[test]
fn test_invalid_proxy_url_returns_sanitized_upstream_error_without_leak() {
    let pool = UpstreamClientPool::new();
    let bad_proxy = mk_test_proxy(
        99,
        "http",
        "bad host\r\nsecret.internal",
        -1,
        Some("topsecret_user"),
        Some("topsecret_password"),
    );
    let err = pool.acquire_oauth_client(1, Some(&bad_proxy)).err().unwrap();
    match err {
        AppError::Api {
            status,
            code,
            message,
            phase,
            ..
        } => {
            assert_eq!(status, 503);
            assert_eq!(phase, ErrorPhase::Upstream);
            assert_eq!(code, "UPSTREAM_PROXY_INVALID");
            assert!(!message.contains("topsecret"));
            assert!(!message.contains("secret.internal"));
        }
        other => panic!("expected AppError::Api 503 Upstream, got {other:?}"),
    }
}

#[test]
fn test_evict_account_evict_proxy_and_h2_window_expiry() {
    let pool = UpstreamClientPool::new();
    let p1 = mk_test_proxy(10, "http", "1.2.3.10", 8080, None, None);
    let p2 = mk_test_proxy(20, "http", "1.2.3.20", 8080, None, None);

    let g1 = pool.acquire_oauth_client(1, Some(&p1)).unwrap();
    let g2 = pool.acquire_oauth_client(2, Some(&p2)).unwrap();
    assert_eq!(g1.entry.in_flight.load(Ordering::Relaxed), 1);
    drop(g1);
    drop(g2);

    // Evict account 1 only
    pool.evict_account(1);
    assert_eq!(pool.clients.len(), 1);
    assert!(pool.clients.iter().all(|r| r.key().account_id == 2));

    // Trip H2 fallback on proxy 20 then evict proxy 20 -> clears both clients and h2_fallbacks
    let cfg = TransportCooldownSettings {
        h2_fallback_error_threshold: 1,
        h2_fallback_window_seconds: 60,
        h2_fallback_ttl_seconds: 600,
        ..Default::default()
    };
    pool.record_proxy_h2_error(20, &cfg);
    assert!(pool.is_proxy_in_h1_fallback(Some(20)));
    let _h1 = pool.acquire_oauth_client(2, Some(&p2)).unwrap();
    pool.evict_proxy(20);
    assert!(!pool.is_proxy_in_h1_fallback(Some(20)));
    assert!(pool.clients.is_empty());

    // Window expiration resets error counter instead of falsely tripping on stale errors
    let cfg2 = TransportCooldownSettings {
        h2_fallback_error_threshold: 2,
        h2_fallback_window_seconds: 10,
        h2_fallback_ttl_seconds: 60,
        ..Default::default()
    };
    let t_base = Instant::now();
    pool.record_proxy_h2_error_at(30, &cfg2, t_base);
    let t_after_win = t_base + Duration::from_secs(30);
    pool.record_proxy_h2_error_at(30, &cfg2, t_after_win);
    assert_eq!(pool.proxy_h1_fallback_remaining_secs_at(30, t_after_win), None);
    assert_eq!(pool.h2_fallbacks.get(&30).unwrap().errors, 1);

    // Second error >= 3s later trips fallback; TTL expiration returns None
    let t_trip = t_after_win + Duration::from_secs(4);
    pool.record_proxy_h2_error_at(30, &cfg2, t_trip);
    assert!(pool.proxy_h1_fallback_remaining_secs_at(30, t_trip).is_some());
    assert_eq!(
        pool.proxy_h1_fallback_remaining_secs_at(30, t_trip + Duration::from_secs(61)),
        None
    );
}

#[tokio::test]
async fn test_concurrent_acquire_same_key_shares_entry_and_tracks_in_flight() {
    let pool = Arc::new(UpstreamClientPool::new());
    // Multi-thread barrier races acquire_inner across OS threads so at least two callers
    // simultaneously miss the initial get() and exercise the DashMap entry().or_insert_with race branch.
    let barrier = Arc::new(std::sync::Barrier::new(6));
    let ptrs: Vec<usize> = std::thread::scope(|s| {
        let mut joins = Vec::new();
        for _ in 0..6 {
            let p = pool.clone();
            let b = barrier.clone();
            joins.push(s.spawn(move || {
                b.wait();
                let g = p.acquire_apikey_client(77, None).unwrap();
                Arc::as_ptr(&g.entry) as usize
            }));
        }
        joins.into_iter().map(|j| j.join().unwrap()).collect()
    });
    assert!(ptrs.iter().all(|&p| p == ptrs[0]));
    let final_g = pool.acquire_apikey_client(77, None).unwrap();
    assert_eq!(final_g.entry.in_flight.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn test_spawn_evictor_prunes_idle_clients_and_expired_h2_fallbacks() {
    let pool = Arc::new(UpstreamClientPool::new());
    let g_active = pool.acquire_oauth_client(1, None).unwrap();
    let g_idle = pool.acquire_oauth_client(2, None).unwrap();
    let g_recent = pool.acquire_oauth_client(3, None).unwrap();

    // Mark g_idle as last used 20 minutes ago (> 900s TTL) and release it
    g_idle
        .entry
        .last_used_sec
        .store(chrono::Utc::now().timestamp() - 1200, Ordering::Relaxed);
    drop(g_idle);
    // g_recent is released but recently used -> kept
    drop(g_recent);
    // g_active is kept because in_flight > 0 even if timestamp is old
    g_active
        .entry
        .last_used_sec
        .store(chrono::Utc::now().timestamp() - 2000, Ordering::Relaxed);

    // Insert one expired H2 fallback (> 3600s old and not in fallback) and one active H2 fallback
    pool.h2_fallbacks.insert(
        101,
        H2FallbackState {
            window_start: Instant::now() - Duration::from_secs(7200),
            errors: 1,
            last_error_at: None,
            fallback_until: None,
        },
    );
    pool.h2_fallbacks.insert(
        102,
        H2FallbackState {
            window_start: Instant::now(),
            errors: 3,
            last_error_at: Some(Instant::now()),
            fallback_until: Some(Instant::now() + Duration::from_secs(600)),
        },
    );

    // tokio::time::interval fires its first tick immediately, executing a full eviction sweep
    let handle = pool.clone().spawn_evictor();
    for _ in 0..20 {
        if !pool.clients.iter().any(|r| r.key().account_id == 2)
            && !pool.h2_fallbacks.contains_key(&101)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    assert!(pool.clients.iter().any(|r| r.key().account_id == 1));
    assert!(!pool.clients.iter().any(|r| r.key().account_id == 2));
    assert!(pool.clients.iter().any(|r| r.key().account_id == 3));
    assert!(!pool.h2_fallbacks.contains_key(&101));
    assert!(pool.h2_fallbacks.contains_key(&102));

    handle.abort();
    drop(g_active);
}

#[tokio::test]
async fn test_ssrf_safe_dns_resolver_blocks_loopback_and_unresolvable_hosts() {
    let resolver = SsrfSafeDnsResolver::default();

    // BE-04: Non-public hosts MUST be unconditionally blocked
    for blocked in ["localhost", "127.0.0.1", "169.254.169.254", "::1"] {
        let name = Name::new(blocked.into());
        let err = resolver.resolve(name).await.err().unwrap();
        assert!(
            err.to_string().contains("non-public IP"),
            "unexpected resolver error for {blocked}: {err}"
        );
    }
    assert!(
        resolver.cache.is_empty(),
        "blocked private addresses must never be cached"
    );

    // Public IP literal resolves locally without external DNS, passes SSRF gate, and populates cache
    let public_ip = Name::new("1.1.1.1".into());
    let addrs: Vec<SocketAddr> = resolver.resolve(public_ip).await.unwrap().collect();
    assert!(!addrs.is_empty());
    assert_eq!(addrs[0].ip().to_string(), "1.1.1.1");
    assert!(resolver.cache.contains_key("1.1.1.1"));

    // Second lookup hits short-TTL cache and still returns the validated public address
    let cached_addrs: Vec<SocketAddr> = resolver
        .resolve(Name::new("1.1.1.1".into()))
        .await
        .unwrap()
        .collect();
    assert_eq!(cached_addrs, addrs);

    // Defense-in-depth: even if a forbidden IP were somehow present in cache, get_cached_safe_addrs evicts & rejects it
    resolver.cache.insert(
        "poisoned.example".into(),
        (Instant::now(), vec!["127.0.0.1:0".parse().unwrap()]),
    );
    assert!(
        resolver
            .get_cached_safe_addrs("poisoned.example", Instant::now())
            .is_none()
    );
    assert!(!resolver.cache.contains_key("poisoned.example"));

    // Write-side defense-in-depth rejects private IPs and normalizes/evicts by TTL and capacity bound
    let base_t = Instant::now();
    resolver.insert_cached_safe_addrs(
        "private-insert.example".into(),
        vec!["10.0.0.1:0".parse().unwrap()],
        base_t,
    );
    assert!(!resolver.cache.contains_key("private-insert.example"));

    // Case-insensitive lookup hits normalized lowercase entry and expires after DNS_CACHE_TTL
    resolver.insert_cached_safe_addrs(
        "case.example".into(),
        vec!["1.1.1.1:0".parse().unwrap()],
        base_t,
    );
    let ci_addrs: Vec<SocketAddr> = resolver
        .resolve(Name::new("CASE.EXAMPLE".into()))
        .await
        .unwrap()
        .collect();
    assert_eq!(ci_addrs, vec!["1.1.1.1:0".parse::<SocketAddr>().unwrap()]);
    assert!(
        resolver
            .get_cached_safe_addrs("case.example", base_t + DNS_CACHE_TTL)
            .is_none(),
        "entry must expire at DNS_CACHE_TTL"
    );
    assert!(!resolver.cache.contains_key("case.example"));

    // Capacity bound evicts oldest entry once DNS_CACHE_MAX_ENTRIES (256) is reached
    let cap_resolver = SsrfSafeDnsResolver::default();
    let cap_base = Instant::now();
    for i in 0..(DNS_CACHE_MAX_ENTRIES + 5) {
        cap_resolver.insert_cached_safe_addrs(
            format!("h{i}.example"),
            vec!["1.1.1.1:0".parse().unwrap()],
            cap_base + Duration::from_millis(i as u64),
        );
    }
    assert!(cap_resolver.cache.len() <= DNS_CACHE_MAX_ENTRIES);
    assert!(!cap_resolver.cache.contains_key("h0.example"));
    assert!(cap_resolver.cache.contains_key(&format!("h{}.example", DNS_CACHE_MAX_ENTRIES + 4)));

    // Unresolvable TLD (.invalid per RFC 2606) returns DNS lookup error
    let bad_name = Name::new("nonexistent-apicloud-test.invalid".into());
    assert!(resolver.resolve(bad_name).await.is_err());
}

#[tokio::test]
async fn test_be04_dns_resolver_ignores_private_upstream_env_in_subprocess() {
    // Verify in an isolated child process (zero in-process `unsafe` env mutation / UB)
    // that `APICLOUD_ALLOW_PRIVATE_UPSTREAM=1` never weakens `SsrfSafeDnsResolver`.
    if std::env::var_os("APICLOUD_BE04_DNS_CHILD_CHECK").is_some() {
        assert_eq!(
            std::env::var("APICLOUD_ALLOW_PRIVATE_UPSTREAM").as_deref(),
            Ok("1")
        );
        let resolver = SsrfSafeDnsResolver::default();
        for blocked in ["localhost", "127.0.0.1", "169.254.169.254", "::1"] {
            let name = Name::new(blocked.into());
            let err = resolver.resolve(name).await.err().unwrap();
            assert!(
                err.to_string().contains("non-public IP"),
                "BE-04: resolver must reject {blocked} even when env var is set: {err}"
            );
        }
        return;
    }

    let exe = std::env::current_exe().expect("resolve current test binary");
    let output = std::process::Command::new(exe)
        .args([
            "--exact",
            "pool::exhaustive_tests::test_be04_dns_resolver_ignores_private_upstream_env_in_subprocess",
            "--nocapture",
        ])
        .env("APICLOUD_BE04_DNS_CHILD_CHECK", "1")
        .env("APICLOUD_ALLOW_PRIVATE_UPSTREAM", "1")
        .output()
        .expect("spawn isolated BE-04 DNS child check");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "BE-04 DNS child check failed: status={:?}\nstdout={stdout}\nstderr={stderr}",
        output.status
    );
}

#[tokio::test]
async fn test_bounded_readers_redirects_decompression_bomb_and_truncation() {
    // Prepare a real zstd-compressed payload (4 KiB of zeros compresses tiny, expands to 4096B)
    // and test both normal read, non-UTF8 lossy text, oversized rejection, 302 no-redirect,
    // truncated stream error, and read timeout.
    let big_plain = vec![b'A'; 4096];
    let zstd_bomb = zstd::stream::encode_all(&big_plain[..], 3).unwrap();

    let server = spawn_mock_http_server(move |req| match req.path.as_str() {
        "/ok" => MockHttpAction::Respond {
            status: 200,
            headers: vec![],
            body: b"hello \xff\xfe world".to_vec(),
        },
        "/redirect" => MockHttpAction::Respond {
            status: 302,
            headers: vec![("Location".into(), "/secret".into())],
            body: b"redirecting".to_vec(),
        },
        "/bomb" => MockHttpAction::Respond {
            status: 200,
            headers: vec![("Content-Encoding".into(), "zstd".into())],
            body: zstd_bomb.clone(),
        },
        "/truncated" => MockHttpAction::RawAndClose(
            b"HTTP/1.1 200 OK\r\nContent-Length: 1000\r\n\r\npartial".to_vec(),
        ),
        "/bad-gzip" => MockHttpAction::Respond {
            status: 200,
            headers: vec![("Content-Encoding".into(), "gzip".into())],
            body: b"not valid gzip bytes at all".to_vec(),
        },
        "/slow-body" => MockHttpAction::HeadersThenHang {
            status: 200,
            headers: vec![],
            declared_content_length: 100,
            initial_chunk: b"hi".to_vec(),
        },
        _ => MockHttpAction::Respond {
            status: 404,
            headers: vec![],
            body: b"not found".to_vec(),
        },
    })
    .await;

    let pool = UpstreamClientPool::new();
    let guard = pool.acquire_apikey_client(1, None).unwrap();

    // 1. Normal text read with lossy non-UTF-8 handling
    let resp = guard.client().get(server.http_url("/ok")).send().await.unwrap();
    let text = read_response_text_bounded(resp, 1024, Duration::from_secs(5))
        .await
        .unwrap();
    assert!(text.starts_with("hello ") && text.ends_with(" world"));

    // 2. R2-007: 302 redirect is NOT followed automatically
    let redir = guard
        .client()
        .get(server.http_url("/redirect"))
        .send()
        .await
        .unwrap();
    assert_eq!(redir.status().as_u16(), 302);

    // 3. R2-121: Decompression bomb exceeding max_bytes rejected with 502 UPSTREAM_BODY_TOO_LARGE
    let bomb_resp = guard
        .client()
        .get(server.http_url("/bomb"))
        .send()
        .await
        .unwrap();
    let err = read_response_bytes_bounded(bomb_resp, 512, Duration::from_secs(5))
        .await
        .unwrap_err();
    match err {
        AppError::Api { status, code, .. } => {
            assert_eq!(status, 502);
            assert_eq!(code, "UPSTREAM_BODY_TOO_LARGE");
        }
        other => panic!("expected UPSTREAM_BODY_TOO_LARGE, got {other:?}"),
    }

    // 4. R2-122: Truncated body & corrupt gzip surface UPSTREAM_BODY_READ_ERROR (never silent empty bytes)
    for path in ["/truncated", "/bad-gzip"] {
        let resp = guard
            .client()
            .get(server.http_url(path))
            .send()
            .await
            .unwrap();
        let err = read_response_bytes_bounded(resp, 4096, Duration::from_secs(5))
            .await
            .unwrap_err();
        match err {
            AppError::Api { status, code, .. } => {
                assert_eq!(status, 502);
                assert_eq!(code, "UPSTREAM_BODY_READ_ERROR");
            }
            other => panic!("expected UPSTREAM_BODY_READ_ERROR for {path}, got {other:?}"),
        }
    }

    // 5. Slow body times out cleanly with 504 UPSTREAM_BODY_READ_TIMEOUT
    let slow_resp = guard
        .client()
        .get(server.http_url("/slow-body"))
        .send()
        .await
        .unwrap();
    let err = read_response_bytes_bounded(slow_resp, 4096, Duration::from_millis(60))
        .await
        .unwrap_err();
    match err {
        AppError::Api { status, code, .. } => {
            assert_eq!(status, 504);
            assert_eq!(code, "UPSTREAM_BODY_READ_TIMEOUT");
        }
        other => panic!("expected UPSTREAM_BODY_READ_TIMEOUT, got {other:?}"),
    }
}

#[test]
fn test_shared_is_h2_protocol_error_message_strict_boundaries_and_pool_recording() {
    // Must NOT trigger H2 fallback on TCP reset, timeouts, oauth2, upstream/downstream error, DNS, or canceled
    for non_h2 in [
        "tcp connection reset by peer",
        "read error: reset",
        "operation timed out",
        "http2 request timeout",
        "stream error: timed out",
        "upstream error: connection dropped",
        "downstream error",
        "stream errorcode 500",
        "alpn negotiation timeout",
        "alpn: connection refused",
        "proxyconnect tcp: h2",
        "oauth2 handshake failed",
        "oauth2: invalid_grant",
        "connection refused",
        "dns lookup failed",
        "request canceled",
        "context cancelled",
    ] {
        assert!(
            !is_h2_protocol_error_message(non_h2),
            "must NOT classify as H2 protocol error: {non_h2}"
        );
    }

    // Genuine HTTP/2 protocol errors MUST match (including Connect-wrapped errors)
    for h2_err in [
        "client error (Connect): http2 protocol error",
        "error trying to connect: received GOAWAY",
        "connect error: http2",
        "http2 protocol error",
        "HTTP/2 stream error: REFUSED_STREAM",
        "received GOAWAY frame",
        "RST_STREAM error code 0x2",
        "FRAME_SIZE_ERROR",
        "frame too large",
        "ALPN negotiation failed",
        "h2 handshake failed",
        "h2: protocol error",
        "stream error: INTERNAL_ERROR",
    ] {
        assert!(
            is_h2_protocol_error_message(h2_err),
            "MUST classify as H2 protocol error: {h2_err}"
        );
    }

    // Pool helper: proxy_id = None is a safe no-op; non-H2 message is ignored; H2 error trips fallback
    let pool = UpstreamClientPool::new();
    let cfg = TransportCooldownSettings {
        h2_fallback_error_threshold: 2,
        h2_fallback_window_seconds: 60,
        h2_fallback_ttl_seconds: 120,
        ..Default::default()
    };
    assert!(!pool.record_proxy_h2_error_if_detected(None, "received GOAWAY", Some(&cfg)));
    assert!(!pool.record_proxy_h2_error_if_detected(
        Some(501),
        "tcp connection reset by peer",
        Some(&cfg),
    ));
    assert_eq!(pool.proxy_h1_fallback_remaining_secs(501), None);

    // Nested std::error::Error chain walks `.source()` to detect H2 errors wrapped by transport layer
    #[derive(Debug)]
    struct InnerErr(&'static str);
    impl std::fmt::Display for InnerErr {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(self.0)
        }
    }
    impl std::error::Error for InnerErr {}

    #[derive(Debug)]
    struct OuterErr(&'static str, InnerErr);
    impl std::fmt::Display for OuterErr {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(self.0)
        }
    }
    impl std::error::Error for OuterErr {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            Some(&self.1)
        }
    }

    let non_h2_wrapped = OuterErr("error sending request", InnerErr("operation timed out"));
    assert!(!pool.record_proxy_h2_transport_error(Some(501), &non_h2_wrapped, Some(&cfg)));
    assert!(!pool.record_proxy_h2_transport_error(None, &non_h2_wrapped, Some(&cfg)));

    let h2_wrapped = OuterErr("error sending request", InnerErr("http2 error: received GOAWAY"));
    assert!(pool.record_proxy_h2_transport_error(Some(501), &h2_wrapped, Some(&cfg)));
    assert_eq!(pool.proxy_h1_fallback_remaining_secs(501), None);
    // Advance past 3s burst-collapse window before recording the second H2 error
    if let Some(mut st) = pool.h2_fallbacks.get_mut(&501) {
        st.last_error_at = Some(Instant::now() - Duration::from_secs(4));
    }
    assert!(pool.record_proxy_h2_transport_error(Some(501), &h2_wrapped, Some(&cfg)));
    assert!(pool.proxy_h1_fallback_remaining_secs(501).is_some());

    // Default `transport_cfg = None` uses TransportCooldownSettings::default() without panic
    assert!(pool.record_proxy_h2_transport_error(Some(502), &h2_wrapped, None));

    // `handle_transport_error_with_options(..., record_h2 = false)` MUST NOT record H2 cooldowns
    // or evict sibling pooled clients while still redacting credentials from the returned error chain.
    let h2_secret = OuterErr(
        "proxy socks5://alice:supersecret@10.0.0.1:1080 failed",
        InnerErr("http2 error: received GOAWAY"),
    );
    let (h2_rec_false, redacted_false) =
        pool.handle_transport_error_with_options(99, Some(503), &h2_secret, Some(&cfg), false);
    assert!(
        !h2_rec_false,
        "record_h2 = false must skip proxy H2 downgrade recording"
    );
    assert!(
        !pool.h2_fallbacks.contains_key(&503),
        "proxy 503 must have zero H2 fallback state when record_h2 = false"
    );
    assert!(
        !redacted_false.contains("supersecret"),
        "error chain must remain redacted when record_h2 = false: {redacted_false}"
    );
    let (h2_rec_true, _) =
        pool.handle_transport_error_with_options(99, Some(503), &h2_secret, Some(&cfg), true);
    assert!(h2_rec_true, "record_h2 = true must record proxy H2 error normally");
    assert!(pool.h2_fallbacks.contains_key(&503));
}

#[test]
fn test_format_error_source_chain_and_utf8_char_safe_truncation() {
    #[derive(Debug)]
    struct ChainErr {
        msg: String,
        src: Option<Box<ChainErr>>,
    }
    impl std::fmt::Display for ChainErr {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(&self.msg)
        }
    }
    impl std::error::Error for ChainErr {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            self.src.as_deref().map(|s| s as &(dyn std::error::Error + 'static))
        }
    }

    let single = ChainErr {
        msg: "single failure".into(),
        src: None,
    };
    assert_eq!(format_error_source_chain(&single), "single failure");

    let multi = ChainErr {
        msg: "outer".into(),
        src: Some(Box::new(ChainErr {
            msg: "middle".into(),
            src: Some(Box::new(ChainErr {
                msg: "root cause".into(),
                src: None,
            })),
        })),
    };
    assert_eq!(
        format_error_source_chain(&multi),
        "outer: middle: root cause"
    );

    // Multi-byte UTF-8 chain exceeding 400 chars must truncate on char boundary to exactly 400 chars
    let long_utf8 = ChainErr {
        msg: "前置错误".into(),
        src: Some(Box::new(ChainErr {
            msg: "中🔥".repeat(250),
            src: None,
        })),
    };
    let formatted = format_error_source_chain(&long_utf8);
    assert_eq!(formatted.chars().count(), 400);
    assert!(formatted.starts_with("前置错误: 中🔥"));
    assert!(formatted.is_char_boundary(formatted.len()));
}

#[test]
fn test_evict_account_for_proxy_is_precisely_isolated() {
    let pool = UpstreamClientPool::new();
    let p1 = mk_test_proxy(10, "http", "1.2.3.10", 8080, None, None);
    let p2 = mk_test_proxy(20, "http", "1.2.3.20", 8080, None, None);

    let g_a1_p1 = pool.acquire_oauth_client(1, Some(&p1)).unwrap();
    let g_a1_p2 = pool.acquire_oauth_client(1, Some(&p2)).unwrap();
    let g_a1_direct = pool.acquire_oauth_client(1, None).unwrap();
    let g_a2_p1 = pool.acquire_oauth_client(2, Some(&p1)).unwrap();
    drop(g_a1_p1);
    drop(g_a1_p2);
    drop(g_a1_direct);
    drop(g_a2_p1);

    assert_eq!(pool.clients.len(), 4);

    // Evict only (account=1, proxy=Some(10))
    pool.evict_account_for_proxy(1, Some(10));
    assert_eq!(pool.clients.len(), 3);
    assert!(
        !pool
            .clients
            .iter()
            .any(|r| r.key().account_id == 1 && r.key().proxy_id == Some(10))
    );
    assert!(
        pool.clients
            .iter()
            .any(|r| r.key().account_id == 1 && r.key().proxy_id == Some(20))
    );
    assert!(
        pool.clients
            .iter()
            .any(|r| r.key().account_id == 1 && r.key().proxy_id.is_none())
    );
    assert!(
        pool.clients
            .iter()
            .any(|r| r.key().account_id == 2 && r.key().proxy_id == Some(10))
    );

    // Evict only (account=1, proxy=None)
    pool.evict_account_for_proxy(1, None);
    assert_eq!(pool.clients.len(), 2);
    assert!(
        !pool
            .clients
            .iter()
            .any(|r| r.key().account_id == 1 && r.key().proxy_id.is_none())
    );
    assert!(
        pool.clients
            .iter()
            .any(|r| r.key().account_id == 1 && r.key().proxy_id == Some(20))
    );
    assert!(
        pool.clients
            .iter()
            .any(|r| r.key().account_id == 2 && r.key().proxy_id == Some(10))
    );
}

#[test]
fn test_format_redacted_error_source_chain_boundary_over_400_chars() {
    #[derive(Debug)]
    struct ChainErr {
        msg: String,
        src: Option<Box<ChainErr>>,
    }
    impl std::fmt::Display for ChainErr {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(&self.msg)
        }
    }
    impl std::error::Error for ChainErr {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            self.src.as_deref().map(|s| s as &(dyn std::error::Error + 'static))
        }
    }

    // Place `socks5h://super_user:super_secret_pw@198.51.100.7:1080/x` so the `@host` sits PAST char 400
    let pad = "a".repeat(380);
    let err = ChainErr {
        msg: pad,
        src: Some(Box::new(ChainErr {
            msg: "proxy connect socks5h://super_user:super_secret_pw@198.51.100.7:1080/path".into(),
            src: None,
        })),
    };
    let redacted = crate::pool::format_redacted_error_source_chain(&err);
    assert!(
        !redacted.contains("super_secret_pw") && !redacted.contains("super_user"),
        "credential spanning 400-char boundary must NEVER leak plaintext: {redacted}"
    );
    assert!(redacted.chars().count() <= 400);

    // Unified handle_transport_error records H2 fallback from `.source()` AND evicts only target (acc, proxy)
    let pool = UpstreamClientPool::new();
    let p10 = mk_test_proxy(10, "http", "127.0.0.1", 1080, None, None);
    let _ = pool.acquire_oauth_client(1, Some(&p10)).unwrap();
    let _ = pool.acquire_oauth_client(2, Some(&p10)).unwrap();
    let h2_err = ChainErr {
        msg: "client error (SendRequest)".into(),
        src: Some(Box::new(ChainErr {
            msg: "http2 protocol error: received GOAWAY".into(),
            src: None,
        })),
    };
    let (h2_recorded, safe_msg) = pool.handle_transport_error(1, Some(10), &h2_err, None);
    assert!(h2_recorded, "must detect H2 error inside .source() chain");
    assert!(safe_msg.contains("GOAWAY"));
    assert!(
        !pool.clients.iter().any(|r| r.key().account_id == 1 && r.key().proxy_id == Some(10)),
        "affected (account=1, proxy=10) client must be evicted"
    );
    assert!(
        pool.clients.iter().any(|r| r.key().account_id == 2 && r.key().proxy_id == Some(10)),
        "sibling (account=2, proxy=10) client must remain untouched"
    );
}

#[test]
fn test_infra_cookie_allowlist_url_trust_isolation_ttl_eviction_and_caps() {
    // 1. Allowlist exact names + cf_chl_ prefix (ASCII case-insensitive) and reject sensitive cookies
    for allowed in [
        "__cf_bm",
        "__CF_BM",
        "__cflb",
        "__cfruid",
        "__cfseq",
        "__cfwaitingroom",
        "__oailb",
        "_cfuvid",
        "cf_clearance",
        "cf_ob_info",
        "cf_use_ob",
        "cf_chl_2",
        "CF_CHL_rc_ni",
    ] {
        assert!(
            is_allowed_chatgpt_infra_cookie_name(allowed),
            "must allow infra cookie: {allowed}"
        );
    }
    for denied in [
        "__Secure-next-auth.session-token",
        "session_id",
        "oai-did",
        "_puid",
        "cf_fake",
        "my_cf_chl_x",
        "",
    ] {
        assert!(
            !is_allowed_chatgpt_infra_cookie_name(denied),
            "must reject non-infra cookie: {denied}"
        );
    }

    // 2. Trusted URL validation
    for ok_url in [
        "https://chatgpt.com/backend-api/wham/usage",
        "wss://chatgpt.com/backend-api/codex/responses",
        "https://api.chatgpt.com/v1/test",
        "https://chat.openai.com/backend-api/wham/usage",
        "http://127.0.0.1:18080/test",
        "https://127.0.0.1:8443/test",
        "ws://[::1]:18080/ws",
        "wss://[::1]:8443/ws",
    ] {
        assert!(is_trusted_chatgpt_cookie_url(ok_url), "must trust {ok_url}");
    }
    for bad_url in [
        "not-a-url",
        "http://chatgpt.com/backend-api/wham/usage",
        "ws://chat.openai.com/ws",
        "https://evilchatgpt.com/",
        "https://chatgpt.com.evil.com/",
        "https://.chatgpt.com/",
        "https://api.openai.com/v1/responses",
        "https://localhost/test",
        "ftp://chatgpt.com/",
    ] {
        assert!(!is_trusted_chatgpt_cookie_url(bad_url), "must reject {bad_url}");
    }

    // 3. Isolation, deterministic sorting, Max-Age/Expires handling, size/char rejection
    let pool = UpstreamClientPool::new();
    let url = "https://chatgpt.com/backend-api/wham/usage";
    let untrusted = "https://evil.example.com/backend-api/wham/usage";

    let future_exp = (chrono::Utc::now() + chrono::TimeDelta::seconds(600)).to_rfc2822();
    let past_exp = (chrono::Utc::now() - chrono::TimeDelta::seconds(60)).to_rfc2822();

    let mut hdrs = http::HeaderMap::new();
    hdrs.append(http::header::SET_COOKIE, "__oailb=lb1; Max-Age=300".parse().unwrap());
    hdrs.append(http::header::SET_COOKIE, "__cf_bm=bm1; Max-Age=99999".parse().unwrap());
    hdrs.append(
        http::header::SET_COOKIE,
        format!("cf_clearance=clr1; Expires={future_exp}").parse().unwrap(),
    );
    hdrs.append(
        http::header::SET_COOKIE,
        "__Secure-next-auth.session-token=SECRET; Max-Age=300".parse().unwrap(),
    );
    hdrs.append(
        http::header::SET_COOKIE,
        format!("__cfruid=huge_{}", "a".repeat(INFRA_COOKIE_MAX_VALUE_BYTES)).parse().unwrap(),
    );
    hdrs.append(
        http::header::SET_COOKIE,
        "__cfruid=bad\tval; Max-Age=300".parse().unwrap(),
    );
    hdrs.append(http::header::SET_COOKIE, "_cfuvid=ok_val; val; Max-Age=300".parse().unwrap());

    // Untrusted URL is ignored
    pool.record_infra_cookies_from_response(1, Some(10), untrusted, &hdrs);
    assert_eq!(pool.infra_cookie_header_for_request(1, Some(10), url), None);

    pool.record_infra_cookies_from_response(1, Some(10), url, &hdrs);
    let header_a1_p10 = pool
        .infra_cookie_header_for_request(1, Some(10), url)
        .expect("must return cookies");
    // Unrecognized `; val` attribute is ignored and never injected into cookie value
    assert_eq!(header_a1_p10, "__cf_bm=bm1; __oailb=lb1; _cfuvid=ok_val; cf_clearance=clr1");
    // Untrusted URL never receives cookies
    assert_eq!(pool.infra_cookie_header_for_request(1, Some(10), untrusted), None);
    // Strict cross-account and cross-proxy isolation
    assert_eq!(pool.infra_cookie_header_for_request(2, Some(10), url), None);
    assert_eq!(pool.infra_cookie_header_for_request(1, Some(20), url), None);
    assert_eq!(pool.infra_cookie_header_for_request(1, None, url), None);

    // Max-Age=0 deletes cookie (even if Expires is future), and past Expires deletes cookie
    let mut del_hdrs = http::HeaderMap::new();
    del_hdrs.append(
        http::header::SET_COOKIE,
        format!("__oailb=gone; Max-Age=0; Expires={future_exp}").parse().unwrap(),
    );
    del_hdrs.append(
        http::header::SET_COOKIE,
        format!("cf_clearance=old; Expires={past_exp}").parse().unwrap(),
    );
    del_hdrs.append(
        http::header::SET_COOKIE,
        "_cfuvid=; Max-Age=300".parse().unwrap(),
    );
    pool.record_infra_cookies_from_response(1, Some(10), url, &del_hdrs);
    assert_eq!(
        pool.infra_cookie_header_for_request(1, Some(10), url).as_deref(),
        Some("__cf_bm=bm1")
    );

    // Eviction methods: evict_account_for_proxy, evict_proxy, evict_account
    pool.record_infra_cookies_from_response(1, Some(20), url, &hdrs);
    pool.record_infra_cookies_from_response(2, Some(10), url, &hdrs);
    pool.record_infra_cookies_from_response(2, Some(30), url, &hdrs);

    pool.evict_account_for_proxy(1, Some(10));
    assert_eq!(pool.infra_cookie_header_for_request(1, Some(10), url), None);
    assert!(pool.infra_cookie_header_for_request(1, Some(20), url).is_some());
    assert!(pool.infra_cookie_header_for_request(2, Some(10), url).is_some());

    pool.evict_proxy(10);
    assert_eq!(pool.infra_cookie_header_for_request(2, Some(10), url), None);
    assert!(pool.infra_cookie_header_for_request(2, Some(30), url).is_some());

    pool.evict_account(1);
    assert_eq!(pool.infra_cookie_header_for_request(1, Some(20), url), None);
    assert!(pool.infra_cookie_header_for_request(2, Some(30), url).is_some());

    // 4. Per-key cap (16) and global cap (4096)
    let cap_pool = UpstreamClientPool::new();
    let mut many_hdrs = http::HeaderMap::new();
    for i in 0..20 {
        many_hdrs.append(
            http::header::SET_COOKIE,
            format!("cf_chl_{i}=v{i}; Max-Age={}", 100 + i).parse().unwrap(),
        );
    }
    cap_pool.record_infra_cookies_from_response(1, None, url, &many_hdrs);
    assert_eq!(cap_pool.infra_cookies.get(&(1, None)).unwrap().len(), INFRA_COOKIE_MAX_PER_KEY);

    let mut one_cookie = http::HeaderMap::new();
    one_cookie.append(http::header::SET_COOKIE, "__cf_bm=v; Max-Age=300".parse().unwrap());
    for acc in 1..=(INFRA_COOKIE_MAX_TOTAL as i64 + 10) {
        cap_pool.record_infra_cookies_from_response(acc, None, url, &one_cookie);
    }
    let total_cookies: usize = cap_pool.infra_cookies.iter().map(|r| r.value().len()).sum();
    assert!(total_cookies <= INFRA_COOKIE_MAX_TOTAL, "global cap exceeded: {total_cookies}");
}

#[test]
fn test_routing_affinity_cookie_isolation_across_scopes_paths_and_evictions() {
    let pool = UpstreamClientPool::new();
    let resp_http = "https://chatgpt.com/backend-api/codex/responses";
    let resp_ws = "wss://chatgpt.com/backend-api/codex/responses";
    let models_url = "https://chatgpt.com/backend-api/codex/models?client_version=0.180.0";

    // Path normalizer groups HTTP and WS `/responses` together while isolating `/models` and `/wham`
    assert_eq!(
        normalized_cookie_url_path("http://127.0.0.1:8080/backend-api/codex/responses/"),
        "/responses"
    );
    assert_eq!(
        normalized_cookie_url_path("ws://127.0.0.1:9999/backend-api/codex/responses?foo=1"),
        "/responses"
    );
    assert_eq!(
        normalized_cookie_url_path("https://chatgpt.com/backend-api/codex/models?client_version=0.180.0"),
        "/models"
    );
    assert_eq!(
        normalized_cookie_url_path("https://chatgpt.com/backend-api/wham/usage"),
        "/wham"
    );

    // Scope A and Scope B share account 1 / proxy 10: WAF `__cf_bm` is shared while `__oailb`/`__cflb` are isolated
    let mut h_a = http::HeaderMap::new();
    h_a.append(http::header::SET_COOKIE, "__cf_bm=waf_shared; Max-Age=300".parse().unwrap());
    h_a.append(http::header::SET_COOKIE, "__oailb=pod_a; Max-Age=300".parse().unwrap());
    h_a.append(http::header::SET_COOKIE, "__cflb=edge_a; Max-Age=300".parse().unwrap());
    pool.record_infra_cookies_from_response_with_affinity(1, Some(10), resp_http, &h_a, Some("k1:sA"));

    let mut h_b = http::HeaderMap::new();
    h_b.append(http::header::SET_COOKIE, "__oailb=pod_b; Max-Age=300".parse().unwrap());
    pool.record_infra_cookies_from_response_with_affinity(1, Some(10), resp_http, &h_b, Some("k2:sB"));

    // Scope A keeps pod_a + shared waf_shared across both HTTP and WS schemes on same path
    assert_eq!(
        pool.infra_cookie_header_for_request_with_affinity(1, Some(10), resp_ws, Some("k1:sA"))
            .as_deref(),
        Some("__cf_bm=waf_shared; __cflb=edge_a; __oailb=pod_a")
    );
    // Scope B sees pod_b + shared waf_shared (never sees pod_a or edge_a)
    assert_eq!(
        pool.infra_cookie_header_for_request_with_affinity(1, Some(10), resp_http, Some("k2:sB"))
            .as_deref(),
        Some("__cf_bm=waf_shared; __oailb=pod_b")
    );
    // `/models` path does NOT inherit `/responses` routing affinity cookie (only shared WAF cookie)
    assert_eq!(
        pool.infra_cookie_header_for_request_with_affinity(
            1,
            Some(10),
            models_url,
            Some("k1:sA")
        )
        .as_deref(),
        Some("__cf_bm=waf_shared")
    );

    // All 3 eviction APIs clear routing_affinity_cookies cleanly
    pool.record_infra_cookies_from_response_with_affinity(1, Some(20), resp_http, &h_a, Some("k1:sA"));
    pool.record_infra_cookies_from_response_with_affinity(2, Some(10), resp_http, &h_b, Some("k2:sB"));
    pool.record_infra_cookies_from_response_with_affinity(2, Some(30), resp_http, &h_b, Some("k2:sB"));

    pool.evict_account_for_proxy(1, Some(10));
    assert_eq!(
        pool.infra_cookie_header_for_request_with_affinity(1, Some(10), resp_http, Some("k1:sA")),
        None
    );
    assert!(
        pool.infra_cookie_header_for_request_with_affinity(1, Some(20), resp_http, Some("k1:sA"))
            .is_some()
    );
    pool.evict_proxy(10);
    assert_eq!(
        pool.infra_cookie_header_for_request_with_affinity(2, Some(10), resp_http, Some("k2:sB")),
        None
    );
    assert!(
        pool.infra_cookie_header_for_request_with_affinity(2, Some(30), resp_http, Some("k2:sB"))
            .is_some()
    );
    pool.evict_account(1);
    assert_eq!(
        pool.infra_cookie_header_for_request_with_affinity(1, Some(20), resp_http, Some("k1:sA")),
        None
    );
    assert!(
        pool.infra_cookie_header_for_request_with_affinity(2, Some(30), resp_http, Some("k2:sB"))
            .is_some()
    );
}
