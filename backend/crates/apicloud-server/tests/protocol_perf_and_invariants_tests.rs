//! Shift-Left v2 protocol performance, SIGTERM poll-budget, dual-channel SSE<->WS replay,
//! real dual-node Redis Pub/Sub cluster sync, quota write-amplification, and OAuth CAS tests.

use apicloud_core::config::{BootstrapConfig, EmailVerificationMode, TransportCooldownSettings};
use apicloud_core::crypto::{decrypt_secret, encrypt_secret, hash_api_key};
use apicloud_core::domain::{ModelAllowlist, SystemRole};
use apicloud_redis::lua::sticky_session_key;
use apicloud_server::auth::issue_jwt;
use apicloud_server::routes::gateway_routes::{
    override_stream_idle_timeout_ms_for_tests, start_sse_loop_counter_for_tests,
};
use apicloud_server::state::{AppState, OAuthRefreshOutcome, TestUpstreamOverrides};
use apicloud_server::{bootstrap_initial_admin_and_group, build_router, init_app_state};
use axum::Router;
use axum::body::Body;
use axum::extract::ws::{Message as AxumWsMsg, WebSocketUpgrade};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::Response;
use axum::routing::{get, post};
use bytes::Bytes;
use chrono::Utc;
use futures_util::StreamExt;
use futures_util::stream::Stream;
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, Notify, mpsc};
use wreq::ws::message::{CloseCode, Message as WreqWsMsg};

static PERF_INV_TEST_MUTEX: Mutex<()> = Mutex::const_new(());
const CODEX_UA: &str = "codex_cli_rs/0.180.0 (macOS; arm64) (codex-tui; 0.180.0)";
const ADMIN_EMAIL: &str = "admin@test.local";
const ADMIN_PASSWORD: &str = "AdminPassword123!";
const TEST_JWT_SECRET: &str = "perfinv-jwt-secret-0123456789abcdef0123456789ab";

fn assert_safe_test_targets(db_url: &str, redis_url: &str) {
    let allow_destructive = std::env::var("APICLOUD_ALLOW_DESTRUCTIVE_TESTS")
        .ok()
        .map(|v| matches!(v.as_str(), "1" | "true" | "TRUE" | "yes"))
        .unwrap_or(false);
    if allow_destructive {
        return;
    }
    let db_name = db_url
        .rsplit('/')
        .next()
        .unwrap_or("")
        .split('?')
        .next()
        .unwrap_or("");
    assert!(
        !db_name.is_empty() && db_name != "apicloud",
        "Refusing to run destructive tests against default database '{db_name}'."
    );
    let redis_db = redis_url
        .rsplit('/')
        .next()
        .unwrap_or("0")
        .split('?')
        .next()
        .unwrap_or("0");
    assert!(
        !redis_db.is_empty() && redis_db != "0",
        "Refusing to run destructive tests against Redis DB 0."
    );
}

fn test_bootstrap_config() -> BootstrapConfig {
    let test_db_url = std::env::var("TEST_DATABASE_URL")
        .expect("TEST_DATABASE_URL must be explicitly set for protocol_perf_and_invariants_tests");
    let test_redis_url = std::env::var("TEST_REDIS_URL")
        .expect("TEST_REDIS_URL must be explicitly set for protocol_perf_and_invariants_tests");
    assert_safe_test_targets(&test_db_url, &test_redis_url);

    BootstrapConfig {
        server_host: "127.0.0.1".into(),
        server_port: 0,
        database_url: test_db_url,
        database_max_connections: 16,
        redis_url: test_redis_url,
        jwt_secret: TEST_JWT_SECRET.into(),
        jwt_expire_hours: 24,
        encryption_key: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".into(),
        admin_email: ADMIN_EMAIL.into(),
        admin_password: ADMIN_PASSWORD.into(),
        api_key_prefix: "sk-".into(),
        timezone: chrono_tz::Asia::Shanghai,
        static_dir: "/nonexistent".into(),
        trust_proxy_headers: true,
        email_verification_mode: EmailVerificationMode::DevLog,
        smtp: Default::default(),
        max_body_size_bytes: 8 * 1024 * 1024,
        body_memory_budget_mb: 32,
        cors_allowed_origins: Vec::new(),
        public_base_url: None,
    }
}

async fn scan_del_redis(redis: &apicloud_redis::client::RedisPool) {
    let mut conn = redis.manager();
    let mut cursor: u64 = 0;
    loop {
        let (next_cursor, keys): (u64, Vec<String>) = redis::cmd("SCAN")
            .arg(cursor)
            .arg("COUNT")
            .arg(500)
            .query_async(&mut conn)
            .await
            .unwrap();
        if !keys.is_empty() {
            let _: i64 = redis::cmd("DEL")
                .arg(&keys)
                .query_async(&mut conn)
                .await
                .unwrap();
        }
        if next_cursor == 0 {
            break;
        }
        cursor = next_cursor;
    }
}

async fn reset_db_and_redis(state: &AppState, cfg: &BootstrapConfig) {
    scan_del_redis(&state.redis).await;
    sqlx::query(
        "TRUNCATE audit_logs, email_verifications, api_keys, team_groups, team_members, account_groups, accounts, proxies, teams, groups, settings, users RESTART IDENTITY CASCADE",
    )
    .execute(&state.db)
    .await
    .unwrap();
    sqlx::query("TRUNCATE usage_logs, ops_error_logs, usage_rollups_hourly, usage_billing_dedup")
        .execute(&state.db)
        .await
        .unwrap();
    bootstrap_initial_admin_and_group(&state.db, cfg)
        .await
        .unwrap();
    state.reload_runtime_settings().await;
    state.reload_scheduler_snapshot().await;
}

fn http_client() -> wreq::Client {
    wreq::Client::builder().build().unwrap()
}

async fn spawn_server(state: AppState) -> (SocketAddr, tokio::task::JoinHandle<()>) {
    let app = build_router(state);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await;
    });
    (addr, handle)
}

async fn seed_group_team_user_key(
    state: &AppState,
    group_name: &str,
    email: &str,
    raw_key: &str,
) -> (i64, i64, i64) {
    let gid: i64 = sqlx::query_scalar(
        "INSERT INTO groups (name, status, model_allowlist) VALUES ($1, 'active', $2) RETURNING id",
    )
    .bind(group_name)
    .bind(serde_json::to_value(ModelAllowlist::default()).unwrap())
    .fetch_one(&state.db)
    .await
    .unwrap();
    let slug = format!(
        "t-{}",
        group_name
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
            .collect::<String>()
            .to_ascii_lowercase()
    );
    let tid: i64 = sqlx::query_scalar(
        "INSERT INTO teams (name, slug, status, join_policy, default_quota_7d, default_concurrency, default_group_id) VALUES ($1, $2, 'active', 'open', 500.0, 20, $3) RETURNING id",
    )
    .bind(format!("Team-{group_name}"))
    .bind(slug)
    .bind(gid)
    .fetch_one(&state.db)
    .await
    .unwrap();
    sqlx::query("INSERT INTO team_groups (team_id, group_id) VALUES ($1, $2)")
        .bind(tid)
        .bind(gid)
        .execute(&state.db)
        .await
        .unwrap();
    let uid: i64 = sqlx::query_scalar(
        "INSERT INTO users (email, username, password_hash, role, status, quota_limit_7d, concurrency_limit) VALUES ($1, $2, 'hash', 'member', 'active', 500.0, 20) RETURNING id",
    )
    .bind(email)
    .bind(email.split('@').next().unwrap_or("usr"))
    .fetch_one(&state.db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO team_members (team_id, user_id, team_role, join_status) VALUES ($1, $2, 'member', 'active')",
    )
    .bind(tid)
    .bind(uid)
    .execute(&state.db)
    .await
    .unwrap();
    let kh = hash_api_key(raw_key);
    let kid: i64 = sqlx::query_scalar(
        "INSERT INTO api_keys (user_id, group_id, name, key_hash, key_prefix, key_last4, status) VALUES ($1, $2, $3, $4, 'sk-perf', '1111', 'active') RETURNING id",
    )
    .bind(uid)
    .bind(gid)
    .bind(format!("key-{group_name}"))
    .bind(&kh[..])
    .fetch_one(&state.db)
    .await
    .unwrap();
    (gid, uid, kid)
}

async fn seed_apikey_account(
    state: &AppState,
    name: &str,
    base_url: &str,
    priority: i32,
    group_ids: &[i64],
) -> i64 {
    let enc = encrypt_secret(
        state.aes_key_ref(),
        &json!({"api_key": format!("sk-{name}"), "base_url": base_url}).to_string(),
    )
    .unwrap();
    let aid: i64 = sqlx::query_scalar(
        "INSERT INTO accounts (name, auth_type, status, credentials_encrypted, extra, priority, concurrency, schedulable) VALUES ($1, 'apikey', 'active', $2, '{}', $3, 10, TRUE) RETURNING id",
    )
    .bind(name)
    .bind(enc)
    .bind(priority)
    .fetch_one(&state.db)
    .await
    .unwrap();
    for gid in group_ids {
        sqlx::query("INSERT INTO account_groups (account_id, group_id) VALUES ($1, $2)")
            .bind(aid)
            .bind(*gid)
            .execute(&state.db)
            .await
            .unwrap();
    }
    aid
}

async fn recv_ws_until_terminal(
    ws: &mut wreq::ws::WebSocket,
    per_frame_timeout: Duration,
) -> Vec<Value> {
    let mut frames = Vec::new();
    let total_deadline = tokio::time::Instant::now() + per_frame_timeout * 4;
    loop {
        let rem_total = total_deadline.saturating_duration_since(tokio::time::Instant::now());
        if rem_total.is_zero() {
            break;
        }
        let step_to = per_frame_timeout.min(rem_total);
        match tokio::time::timeout(step_to, ws.next()).await {
            Ok(Some(Ok(WreqWsMsg::Text(t)))) => {
                let v: Value = serde_json::from_str(&t).unwrap_or(Value::Null);
                let is_term = matches!(
                    v.get("type").and_then(|x| x.as_str()).unwrap_or(""),
                    "response.completed"
                        | "response.done"
                        | "response.failed"
                        | "response.cancelled"
                        | "response.canceled"
                        | "response.incomplete"
                        | "error"
                );
                frames.push(v);
                if is_term {
                    break;
                }
            }
            Ok(Some(Ok(WreqWsMsg::Ping(p)))) => {
                let _ = ws.send(WreqWsMsg::Pong(p)).await;
            }
            Ok(Some(Ok(WreqWsMsg::Close(_)))) | Ok(None) | Ok(Some(Err(_))) | Err(_) => break,
            _ => continue,
        }
    }
    frames
}

async fn assert_no_extra_terminal_frame(ws: &mut wreq::ws::WebSocket, wait: Duration) {
    let deadline = tokio::time::Instant::now() + wait;
    loop {
        let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
        if rem.is_zero() {
            break;
        }
        match tokio::time::timeout(rem, ws.next()).await {
            Ok(Some(Ok(WreqWsMsg::Text(t)))) => {
                let v: Value = serde_json::from_str(&t).unwrap_or(Value::Null);
                let ty = v.get("type").and_then(|x| x.as_str()).unwrap_or("");
                panic!(
                    "Expected NO extra frame after terminal frame, got type={ty:?} payload={t:?}"
                );
            }
            Ok(Some(Ok(WreqWsMsg::Ping(p)))) => {
                let _ = ws.send(WreqWsMsg::Pong(p)).await;
            }
            Ok(Some(Ok(WreqWsMsg::Pong(_)))) => continue,
            Ok(Some(Ok(WreqWsMsg::Close(_)))) | Ok(None) | Ok(Some(Err(_))) | Err(_) => break,
            _ => continue,
        }
    }
}

/// Wrapper stream that counts exact `poll_next` invocations on mock upstream SSE streams.
struct PollCountingStream {
    rx: mpsc::Receiver<Result<Bytes, std::io::Error>>,
    polls: Arc<AtomicUsize>,
}

impl Stream for PollCountingStream {
    type Item = Result<Bytes, std::io::Error>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.polls.fetch_add(1, Ordering::SeqCst);
        Pin::new(&mut self.rx).poll_recv(cx)
    }
}

// =============================================================================
// Test 1: Deterministic SIGTERM Zero-Busy-Spin Poll Budget Test (`libc`-free)
// Proves removing `, if !client_alive` from `gateway_routes.rs` fails deterministically!
// =============================================================================

#[tokio::test]
async fn test_sigterm_active_sse_zero_busy_spin_poll_budget() {
    let _lock = PERF_INV_TEST_MUTEX.lock().await;
    let cfg = Arc::new(test_bootstrap_config());
    let state = init_app_state(cfg.clone(), Arc::new(|_| {}), false)
        .await
        .unwrap();
    reset_db_and_redis(&state, &cfg).await;

    let upstream_polls = Arc::new(AtomicUsize::new(0));
    let send_second = Arc::new(Notify::new());
    let second_sent = Arc::new(Notify::new());
    let release_end = Arc::new(Notify::new());

    let mock_polls = upstream_polls.clone();
    let mock_s2 = send_second.clone();
    let mock_s2_done = second_sent.clone();
    let mock_end = release_end.clone();

    let mock_app = Router::new().route(
        "/v1/responses",
        post(move || {
            let polls = mock_polls.clone();
            let s2 = mock_s2.clone();
            let s2_done = mock_s2_done.clone();
            let end = mock_end.clone();
            async move {
                let (tx, rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(8);
                tokio::spawn(async move {
                    let _ = tx
                        .send(Ok(Bytes::from_static(
                            b"event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_sig_poll\"}}\n\nevent: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"before-sigterm\"}\n\n",
                        )))
                        .await;
                    s2.notified().await;
                    let _ = tx
                        .send(Ok(Bytes::from_static(
                            b"event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"after-sigterm\"}\n\nevent: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_sig_poll\",\"usage\":{\"input_tokens\":80,\"output_tokens\":20}}}\n\n",
                        )))
                        .await;
                    s2_done.notify_one();
                    end.notified().await;
                });
                let stream = PollCountingStream { rx, polls };
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "text/event-stream")
                    .body(Body::from_stream(stream))
                    .unwrap()
            }
        }),
    );
    let up_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let up_addr = up_listener.local_addr().unwrap();
    let up_handle = tokio::spawn(async move {
        let _ = axum::serve(up_listener, mock_app).await;
    });

    let (gid, _uid, _kid) =
        seed_group_team_user_key(&state, "sig-poll-pool", "sigpoll@corp.test", "sk-perf-sig-11111111111111")
            .await;
    let _aid = seed_apikey_account(&state, "sig-poll-acc", &format!("http://{up_addr}"), 1, &[gid])
        .await;
    state.reload_scheduler_snapshot().await;

    let (srv_addr, srv_handle) = spawn_server(state.clone()).await;
    let loop_guard = start_sse_loop_counter_for_tests();

    let mut tcp = TcpStream::connect(srv_addr).await.unwrap();
    let body_str = json!({"model": "gpt-5.4", "stream": true, "input": "sigterm poll budget"}).to_string();
    let raw_http = format!(
        "POST /v1/responses HTTP/1.1\r\nHost: 127.0.0.1\r\nUser-Agent: {CODEX_UA}\r\nAuthorization: Bearer sk-perf-sig-11111111111111\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body_str}",
        body_str.len()
    );
    tcp.write_all(raw_http.as_bytes()).await.unwrap();

    let mut recv_buf = Vec::new();
    let mut tmp = [0u8; 2048];
    let got_first = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let n = tcp.read(&mut tmp).await.unwrap();
            assert!(n > 0, "unexpected EOF before first delta");
            recv_buf.extend_from_slice(&tmp[..n]);
            if String::from_utf8_lossy(&recv_buf).contains("before-sigterm") {
                return true;
            }
        }
    })
    .await
    .unwrap();
    assert!(got_first);

    // Reset loop & poll counters right before cancelling shutdown_token while client_alive == true.
    // Without `, if !client_alive`, `shutdown_token.cancelled()` is level-triggered ready on every
    // iteration and loop_iters spikes to >100,000 in 300ms. With the guard, loop_iters stays <= 2.
    loop_guard.reset();
    let polls_before = upstream_polls.load(Ordering::SeqCst);
    state.shutdown_token.cancel();

    let hold_start = Instant::now();
    let mut timer_ticks = 0usize;
    while hold_start.elapsed() < Duration::from_millis(300) {
        tokio::time::sleep(Duration::from_millis(20)).await;
        timer_ticks += 1;
    }

    let loop_iters_during_sigterm = loop_guard.count();
    let upstream_polls_during_sigterm = upstream_polls.load(Ordering::SeqCst) - polls_before;
    assert!(
        loop_iters_during_sigterm <= 5,
        "SIGTERM busy-spin detected in SSE post-commit select! loop: {loop_iters_during_sigterm} iterations in 300ms (budget <= 5)"
    );
    assert!(
        upstream_polls_during_sigterm <= 10,
        "Unexpected mock upstream stream re-polling during SIGTERM hold: {upstream_polls_during_sigterm} polls (budget <= 10)"
    );
    assert!(
        timer_ticks >= 10,
        "Runtime timers starved during SIGTERM hold: only {timer_ticks} ticks"
    );

    // Finish the stream cleanly and confirm zero errors + full delivery
    send_second.notify_one();
    tokio::time::timeout(Duration::from_secs(5), second_sent.notified())
        .await
        .unwrap();
    release_end.notify_one();

    let full_body = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let n = tcp.read(&mut tmp).await.unwrap();
            if n == 0 {
                break;
            }
            recv_buf.extend_from_slice(&tmp[..n]);
        }
        String::from_utf8_lossy(&recv_buf).to_string()
    })
    .await
    .unwrap();
    assert!(
        full_body.contains("after-sigterm") && full_body.contains("resp_sig_poll"),
        "Active SSE stream must drain to completion after SIGTERM: {full_body:?}"
    );

    state.bg_tasks.close();
    tokio::time::timeout(Duration::from_secs(5), state.bg_tasks.wait())
        .await
        .unwrap();
    state.batcher.flush_now().await.unwrap();
    let err_cnt: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM ops_error_logs")
        .fetch_one(&state.db)
        .await
        .unwrap();
    assert_eq!(err_cnt, 0, "Clean SIGTERM drain must record zero error logs");

    drop(loop_guard);
    srv_handle.abort();
    up_handle.abort();
}

// =============================================================================
// Test 2: SSE <-> WS Dual-Channel Real Protocol Replay Matrix (+ Non-Stream Read Timeout
//         & `first_output_timeout_seconds` `.max(5)` Lower-Bound Verification)
// =============================================================================

#[derive(Clone)]
enum DualScenario {
    /// Hold for `delay_ms` silently (no semantic frame) -> verifies 5s first_output_timeout floor
    SilentHang(u64),
    /// Emit `response.created` + `response.compaction.compacting` + keepalive, wait 6.2s (>5s), then complete
    CompactionWithKeepalive,
    /// Emit `: ping\n` / `\r\r` SSE half-frame keepalive or WS Ping before delta & completion
    HalfFrameKeepalive,
    /// Emit delta then `response.failed` with `context_length_exceeded`
    PostCommitContextLimit,
    /// Emit delta then `response.failed` with `slow_down` + `rate_limit_error` + `retry_after`
    PostCommitCapacityShed,
    /// Emit delta then hang indefinitely -> triggers post-commit idle timeout
    PostCommitIdleHang,
    /// Non-stream 200 OK headers + partial body then hang -> triggers non-stream read timeout
    NonStreamReadHang,
}

#[tokio::test]
async fn test_sse_ws_dual_channel_real_protocol_replay_matrix() {
    let _lock = PERF_INV_TEST_MUTEX.lock().await;
    let cfg = Arc::new(test_bootstrap_config());
    let state = init_app_state(cfg.clone(), Arc::new(|_| {}), false)
        .await
        .unwrap();
    reset_db_and_redis(&state, &cfg).await;

    // Disable weighted scheduling for deterministic routing and set first_output_timeout_seconds = 5
    // to prove the `.max(5)` floor (no longer silently clamped up to 10s!).
    {
        let mut s = (**state.settings.load()).clone();
        s.scheduler.weighted_enabled = false;
        s.codex_client.first_output_timeout_seconds = 5;
        s.codex_client.high_reasoning_first_output_timeout_seconds = 10;
        state.settings.store(Arc::new(s));
    }

    let scenarios: Arc<Mutex<HashMap<String, DualScenario>>> = Arc::new(Mutex::new(HashMap::new()));
    let hit_counts: Arc<Mutex<HashMap<String, usize>>> = Arc::new(Mutex::new(HashMap::new()));

    let http_scenarios = scenarios.clone();
    let http_hits = hit_counts.clone();
    let ws_scenarios = scenarios.clone();
    let ws_hits = hit_counts.clone();

    let mock_router = Router::new().route(
        "/v1/responses",
        post(move |axum::Json(body): axum::Json<Value>| {
            let sc_map = http_scenarios.clone();
            let hits = http_hits.clone();
            async move {
                let tag = body
                    .get("input")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                *hits.lock().await.entry(format!("http:{tag}")).or_insert(0) += 1;
                let sc = sc_map.lock().await.get(&tag).cloned();
                let (tx, rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(16);
                match sc {
                    Some(DualScenario::SilentHang(ms)) => {
                        tokio::spawn(async move {
                            let _ = tx
                                .send(Ok(Bytes::from_static(
                                    b"event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_hang\"}}\n\n",
                                )))
                                .await;
                            // MOCK-LATENCY: intentional upstream silence exceeding 5s first_output_timeout
                            tokio::time::sleep(Duration::from_millis(ms)).await;
                        });
                    }
                    Some(DualScenario::CompactionWithKeepalive) => {
                        tokio::spawn(async move {
                            let _ = tx
                                .send(Ok(Bytes::from_static(
                                    b"event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_sse_cmp\",\"model\":\"gpt-5.4\"}}\n\nevent: response.compaction.compacting\ndata: {\"type\":\"response.compaction.compacting\",\"item_id\":\"cmp_sse_1\"}\n\n",
                                )))
                                .await;
                            // MOCK-LATENCY: 6.2s compaction (>5s first_output_timeout) with comment keepalive
                            tokio::time::sleep(Duration::from_millis(3_100)).await;
                            let _ = tx.send(Ok(Bytes::from_static(b": keepalive\n\n"))).await;
                            // MOCK-LATENCY: second half of compaction pause
                            tokio::time::sleep(Duration::from_millis(3_100)).await;
                            let _ = tx
                                .send(Ok(Bytes::from_static(
                                    b"event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"sse-compacted-ok\"}\n\nevent: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_sse_cmp\",\"model\":\"gpt-5.4\",\"usage\":{\"input_tokens\":120,\"output_tokens\":30}}}\n\n",
                                )))
                                .await;
                        });
                    }
                    Some(DualScenario::HalfFrameKeepalive) => {
                        tokio::spawn(async move {
                            // Emit `: ping\n` half-frame + `\r\r` CR-CR event boundary before delta
                            let _ = tx.send(Ok(Bytes::from_static(b": ping\n"))).await;
                            // MOCK-LATENCY: short split before finishing comment + CR-CR event
                            tokio::time::sleep(Duration::from_millis(40)).await;
                            let _ = tx
                                .send(Ok(Bytes::from_static(
                                    b"\nevent: response.output_text.delta\rdata: {\"type\":\"response.output_text.delta\",\"delta\":\"sse-cr-ok\"}\r\revent: response.completed\rdata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_sse_cr\",\"model\":\"gpt-5.4\",\"usage\":{\"input_tokens\":40,\"output_tokens\":10}}}\r\r",
                                )))
                                .await;
                        });
                    }
                    Some(DualScenario::PostCommitContextLimit) => {
                        tokio::spawn(async move {
                            let _ = tx
                                .send(Ok(Bytes::from_static(
                                    b"event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_sse_ctx\"}}\n\nevent: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"partial-sse\"}\n\n",
                                )))
                                .await;
                            // MOCK-LATENCY: brief gap before post-commit client 4xx error frame
                            tokio::time::sleep(Duration::from_millis(20)).await;
                            let _ = tx
                                .send(Ok(Bytes::from_static(
                                    b"event: response.failed\ndata: {\"type\":\"response.failed\",\"response\":{\"id\":\"resp_sse_ctx\",\"error\":{\"code\":\"context_length_exceeded\",\"type\":\"invalid_request_error\",\"message\":\"Input exceeds context window\"}}}\n\n",
                                )))
                                .await;
                        });
                    }
                    Some(DualScenario::PostCommitCapacityShed) => {
                        tokio::spawn(async move {
                            let _ = tx
                                .send(Ok(Bytes::from_static(
                                    b"event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_sse_cs\"}}\n\nevent: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"partial-cs\"}\n\n",
                                )))
                                .await;
                            // MOCK-LATENCY: brief gap before post-commit slow_down + rate_limit_error frame
                            tokio::time::sleep(Duration::from_millis(20)).await;
                            let _ = tx
                                .send(Ok(Bytes::from_static(
                                    b"event: response.failed\ndata: {\"type\":\"response.failed\",\"response\":{\"id\":\"resp_sse_cs\",\"error\":{\"code\":\"slow_down\",\"type\":\"rate_limit_error\",\"message\":\"Temporarily shedding capacity\",\"retry_after\":120}}}\n\n",
                                )))
                                .await;
                        });
                    }
                    Some(DualScenario::PostCommitIdleHang) => {
                        tokio::spawn(async move {
                            let _ = tx
                                .send(Ok(Bytes::from_static(
                                    b"event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_sse_idle\"}}\n\nevent: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"half-sse\"}\n\n",
                                )))
                                .await;
                            // MOCK-LATENCY: hang past 250ms test idle timeout
                            tokio::time::sleep(Duration::from_secs(5)).await;
                        });
                    }
                    Some(DualScenario::NonStreamReadHang) => {
                        tokio::spawn(async move {
                            let _ = tx.send(Ok(Bytes::from_static(b"{\"id\":\"resp_ns_hang\""))).await;
                            // MOCK-LATENCY: hang body stream past 250ms read timeout
                            tokio::time::sleep(Duration::from_secs(5)).await;
                        });
                        let stream = tokio_stream::wrappers::ReceiverStream::new(rx);
                        return Response::builder()
                            .status(StatusCode::OK)
                            .header(header::CONTENT_TYPE, "application/json")
                            .body(Body::from_stream(stream))
                            .unwrap();
                    }
                    None => {
                        tokio::spawn(async move {
                            let _ = tx
                                .send(Ok(Bytes::from_static(
                                    b"event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_default\",\"usage\":{\"input_tokens\":10,\"output_tokens\":5}}}\n\n",
                                )))
                                .await;
                        });
                    }
                }
                let stream = tokio_stream::wrappers::ReceiverStream::new(rx);
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "text/event-stream")
                    .body(Body::from_stream(stream))
                    .unwrap()
            }
        })
        .get(move |ws: WebSocketUpgrade| {
            let sc_map = ws_scenarios.clone();
            let hits = ws_hits.clone();
            async move {
                ws.on_upgrade(move |mut sock| async move {
                    while let Ok(Some(Ok(msg))) =
                        tokio::time::timeout(Duration::from_secs(15), sock.next()).await
                    {
                        let AxumWsMsg::Text(txt) = msg else {
                            continue;
                        };
                        let v: Value = serde_json::from_str(&txt).unwrap_or(Value::Null);
                        let tag = v
                            .get("input")
                            .and_then(|x| x.as_str())
                            .or_else(|| {
                                v.pointer("/input/0/content/0/text").and_then(|x| x.as_str())
                            })
                            .unwrap_or("")
                            .to_string();
                        *hits.lock().await.entry(format!("ws:{tag}")).or_insert(0) += 1;
                        let sc = sc_map.lock().await.get(&tag).cloned();
                        match sc {
                            Some(DualScenario::SilentHang(ms)) => {
                                let _ = sock
                                    .send(AxumWsMsg::Text(
                                        json!({"type":"response.created","response":{"id":"resp_ws_hang"}})
                                            .to_string()
                                            .into(),
                                    ))
                                    .await;
                                // MOCK-LATENCY: hang past 5s first_output_timeout
                                tokio::time::sleep(Duration::from_millis(ms)).await;
                            }
                            Some(DualScenario::CompactionWithKeepalive) => {
                                let _ = sock
                                    .send(AxumWsMsg::Text(
                                        json!({"type":"response.created","response":{"id":"resp_ws_cmp","model":"gpt-5.4"}})
                                            .to_string()
                                            .into(),
                                    ))
                                    .await;
                                let _ = sock
                                    .send(AxumWsMsg::Text(
                                        json!({"type":"response.compaction.compacting","item_id":"cmp_ws_1"})
                                            .to_string()
                                            .into(),
                                    ))
                                    .await;
                                // MOCK-LATENCY: 6.2s compaction (>5s) with Ping keepalive
                                tokio::time::sleep(Duration::from_millis(3_100)).await;
                                let _ = sock.send(AxumWsMsg::Ping(Bytes::from_static(b"up-ka"))).await;
                                // MOCK-LATENCY: second half of compaction pause
                                tokio::time::sleep(Duration::from_millis(3_100)).await;
                                let _ = sock
                                    .send(AxumWsMsg::Text(
                                        json!({"type":"response.output_text.delta","delta":"ws-compacted-ok"})
                                            .to_string()
                                            .into(),
                                    ))
                                    .await;
                                let _ = sock
                                    .send(AxumWsMsg::Text(
                                        json!({"type":"response.completed","response":{"id":"resp_ws_cmp","model":"gpt-5.4","usage":{"input_tokens":120,"output_tokens":30}}})
                                            .to_string()
                                            .into(),
                                    ))
                                    .await;
                            }
                            Some(DualScenario::HalfFrameKeepalive) => {
                                let _ = sock.send(AxumWsMsg::Ping(Bytes::from_static(b"ping-ka"))).await;
                                let _ = sock
                                    .send(AxumWsMsg::Text(
                                        json!({"type":"response.output_text.delta","delta":"ws-ka-ok"})
                                            .to_string()
                                            .into(),
                                    ))
                                    .await;
                                let _ = sock
                                    .send(AxumWsMsg::Text(
                                        json!({"type":"response.completed","response":{"id":"resp_ws_ka","model":"gpt-5.4","usage":{"input_tokens":40,"output_tokens":10}}})
                                            .to_string()
                                            .into(),
                                    ))
                                    .await;
                            }
                            Some(DualScenario::PostCommitContextLimit) => {
                                let _ = sock
                                    .send(AxumWsMsg::Text(
                                        json!({"type":"response.created","response":{"id":"resp_ws_ctx"}})
                                            .to_string()
                                            .into(),
                                    ))
                                    .await;
                                let _ = sock
                                    .send(AxumWsMsg::Text(
                                        json!({"type":"response.output_text.delta","delta":"partial-ws"})
                                            .to_string()
                                            .into(),
                                    ))
                                    .await;
                                let _ = sock
                                    .send(AxumWsMsg::Text(
                                        json!({
                                            "type": "response.failed",
                                            "response": {
                                                "id": "resp_ws_ctx",
                                                "error": {
                                                    "code": "context_length_exceeded",
                                                    "type": "invalid_request_error",
                                                    "message": "Input exceeds context window"
                                                }
                                            }
                                        })
                                        .to_string()
                                        .into(),
                                    ))
                                    .await;
                            }
                            Some(DualScenario::PostCommitCapacityShed) => {
                                let _ = sock
                                    .send(AxumWsMsg::Text(
                                        json!({"type":"response.created","response":{"id":"resp_ws_cs"}})
                                            .to_string()
                                            .into(),
                                    ))
                                    .await;
                                let _ = sock
                                    .send(AxumWsMsg::Text(
                                        json!({"type":"response.output_text.delta","delta":"partial-ws-cs"})
                                            .to_string()
                                            .into(),
                                    ))
                                    .await;
                                let _ = sock
                                    .send(AxumWsMsg::Text(
                                        json!({
                                            "type": "response.failed",
                                            "response": {
                                                "id": "resp_ws_cs",
                                                "error": {
                                                    "code": "slow_down",
                                                    "type": "rate_limit_error",
                                                    "message": "Temporarily shedding capacity",
                                                    "retry_after": 120
                                                }
                                            }
                                        })
                                        .to_string()
                                        .into(),
                                    ))
                                    .await;
                            }
                            Some(DualScenario::PostCommitIdleHang) => {
                                let _ = sock
                                    .send(AxumWsMsg::Text(
                                        json!({"type":"response.created","response":{"id":"resp_ws_idle"}})
                                            .to_string()
                                            .into(),
                                    ))
                                    .await;
                                let _ = sock
                                    .send(AxumWsMsg::Text(
                                        json!({"type":"response.output_text.delta","delta":"half-ws"})
                                            .to_string()
                                            .into(),
                                    ))
                                    .await;
                                // MOCK-LATENCY: hang past 250ms test idle timeout
                                tokio::time::sleep(Duration::from_secs(5)).await;
                            }
                            _ => {
                                let _ = sock
                                    .send(AxumWsMsg::Text(
                                        json!({"type":"response.completed","response":{"id":"resp_ws_def","usage":{"input_tokens":10,"output_tokens":5}}})
                                            .to_string()
                                            .into(),
                                    ))
                                    .await;
                            }
                        }
                    }
                })
            }
        }),
    );

    {
        let mut m = scenarios.lock().await;
        m.insert("hang-5s".into(), DualScenario::SilentHang(7_000));
        m.insert("cmp-6s".into(), DualScenario::CompactionWithKeepalive);
        m.insert("half-ka".into(), DualScenario::HalfFrameKeepalive);
        m.insert("post-ctx".into(), DualScenario::PostCommitContextLimit);
        m.insert("post-cs".into(), DualScenario::PostCommitCapacityShed);
        m.insert("post-idle".into(), DualScenario::PostCommitIdleHang);
        m.insert("ns-idle".into(), DualScenario::NonStreamReadHang);
    }

    let up_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let up_addr = up_listener.local_addr().unwrap();
    let up_url = format!("http://{up_addr}");
    let up_handle = tokio::spawn(async move {
        let _ = axum::serve(up_listener, mock_router).await;
    });

    // Dedicated pools per scenario so EWMA/sticky/error-log assertions stay 100% isolated.
    let (g_hang, _, _) =
        seed_group_team_user_key(&state, "dual-hang", "dhang@corp.test", "sk-perf-dhang-1111111111").await;
    let aid_hang = seed_apikey_account(&state, "acc-hang", &up_url, 1, &[g_hang]).await;

    let (g_cmp, _, _) =
        seed_group_team_user_key(&state, "dual-cmp", "dcmp@corp.test", "sk-perf-dcmp-11111111111").await;
    let aid_cmp = seed_apikey_account(&state, "acc-cmp", &up_url, 1, &[g_cmp]).await;

    let (g_ctx_sse, _, _) =
        seed_group_team_user_key(&state, "dual-ctx-sse", "dctxs@corp.test", "sk-perf-dctxs-1111111111").await;
    let aid_ctx_sse = seed_apikey_account(&state, "acc-ctx-sse", &up_url, 1, &[g_ctx_sse]).await;

    let (g_ctx_ws, _, _) =
        seed_group_team_user_key(&state, "dual-ctx-ws", "dctxw@corp.test", "sk-perf-dctxw-1111111111").await;
    let aid_ctx_ws = seed_apikey_account(&state, "acc-ctx-ws", &up_url, 1, &[g_ctx_ws]).await;

    let (g_cs_sse, _, _) =
        seed_group_team_user_key(&state, "dual-cs-sse", "dcss@corp.test", "sk-perf-dcss-11111111111").await;
    let aid_cs_sse = seed_apikey_account(&state, "acc-cs-sse", &up_url, 1, &[g_cs_sse]).await;

    let (g_cs_ws, _, _) =
        seed_group_team_user_key(&state, "dual-cs-ws", "dcsw@corp.test", "sk-perf-dcsw-11111111111").await;
    let aid_cs_ws = seed_apikey_account(&state, "acc-cs-ws", &up_url, 1, &[g_cs_ws]).await;

    let (g_idle_sse, _, _) =
        seed_group_team_user_key(&state, "dual-idle-sse", "didles@corp.test", "sk-perf-didles-111111111").await;
    let aid_idle_sse = seed_apikey_account(&state, "acc-idle-sse", &up_url, 1, &[g_idle_sse]).await;

    let (g_idle_ws, _, _) =
        seed_group_team_user_key(&state, "dual-idle-ws", "didlew@corp.test", "sk-perf-didlew-111111111").await;
    let aid_idle_ws = seed_apikey_account(&state, "acc-idle-ws", &up_url, 1, &[g_idle_ws]).await;

    let (g_idle_ns, _, _) =
        seed_group_team_user_key(&state, "dual-idle-ns", "didlen@corp.test", "sk-perf-didlen-111111111").await;
    let aid_idle_ns = seed_apikey_account(&state, "acc-idle-ns", &up_url, 1, &[g_idle_ns]).await;

    state.reload_scheduler_snapshot().await;
    let (srv_addr, srv_handle) = spawn_server(state.clone()).await;
    let base_http = format!("http://{srv_addr}/v1/responses");
    let base_ws = format!("ws://{srv_addr}/v1/responses");
    let client = http_client();

    // Helper: pre-pin sticky session key in Redis
    let pin_sticky = |gid: i64, sid: &str, aid: i64| {
        let redis = state.redis.clone();
        let sh = apicloud_openai::transform::derive_session_hash(&HeaderMap::new(), Some(sid))
            .expect("session hash");
        let sk = sticky_session_key(gid, &sh);
        async move {
            let mut conn = redis.manager();
            let _: () = redis::cmd("SET")
                .arg(&sk)
                .arg(aid.to_string())
                .arg("EX")
                .arg(600)
                .query_async(&mut conn)
                .await
                .unwrap();
            sk
        }
    };
    let read_sticky = |sk: String| {
        let redis = state.redis.clone();
        async move {
            let mut conn = redis.manager();
            redis::cmd("GET")
                .arg(&sk)
                .query_async::<Option<String>>(&mut conn)
                .await
                .unwrap()
        }
    };

    // --- Run slow 5s/6.2s trajectories concurrently (hang-5s SSE+WS + compaction 6.2s SSE+WS) ---
    let (res_hang_sse, res_hang_ws, res_cmp_sse, res_cmp_ws) = tokio::join!(
        async {
            let t0 = Instant::now();
            let resp = tokio::time::timeout(
                Duration::from_secs(9),
                client
                    .post(&base_http)
                    .header("User-Agent", CODEX_UA)
                    .bearer_auth("sk-perf-dhang-1111111111")
                    .json(&json!({"model": "gpt-5.4", "stream": true, "input": "hang-5s"}))
                    .send(),
            )
            .await
            .unwrap()
            .unwrap();
            let st = resp.status();
            let _ = tokio::time::timeout(Duration::from_secs(3), resp.text()).await;
            (st, t0.elapsed())
        },
        async {
            let t0 = Instant::now();
            let mut ws = tokio::time::timeout(
                Duration::from_secs(5),
                client
                    .websocket(&base_ws)
                    .header("User-Agent", CODEX_UA)
                    .header("Authorization", "Bearer sk-perf-dhang-1111111111")
                    .send(),
            )
            .await
            .unwrap()
            .unwrap()
            .into_websocket()
            .await
            .unwrap();
            ws.send(WreqWsMsg::text(
                json!({"type": "response.create", "model": "gpt-5.4", "input": "hang-5s"})
                    .to_string(),
            ))
            .await
            .unwrap();
            let frames = recv_ws_until_terminal(&mut ws, Duration::from_secs(8)).await;
            assert_no_extra_terminal_frame(&mut ws, Duration::from_millis(80)).await;
            let _ = ws.close(CloseCode::NORMAL, "").await;
            (frames, t0.elapsed())
        },
        async {
            let resp = tokio::time::timeout(
                Duration::from_secs(12),
                client
                    .post(&base_http)
                    .header("User-Agent", CODEX_UA)
                    .bearer_auth("sk-perf-dcmp-11111111111")
                    .json(&json!({"model": "gpt-5.4", "stream": true, "input": "cmp-6s"}))
                    .send(),
            )
            .await
            .unwrap()
            .unwrap();
            let st = resp.status();
            let txt = tokio::time::timeout(Duration::from_secs(12), resp.text())
                .await
                .unwrap()
                .unwrap();
            (st, txt)
        },
        async {
            let mut ws = tokio::time::timeout(
                Duration::from_secs(5),
                client
                    .websocket(&base_ws)
                    .header("User-Agent", CODEX_UA)
                    .header("Authorization", "Bearer sk-perf-dcmp-11111111111")
                    .send(),
            )
            .await
            .unwrap()
            .unwrap()
            .into_websocket()
            .await
            .unwrap();
            ws.send(WreqWsMsg::text(
                json!({"type": "response.create", "model": "gpt-5.4", "input": "cmp-6s"})
                    .to_string(),
            ))
            .await
            .unwrap();
            let frames = recv_ws_until_terminal(&mut ws, Duration::from_secs(10)).await;
            assert_no_extra_terminal_frame(&mut ws, Duration::from_millis(80)).await;
            let _ = ws.close(CloseCode::NORMAL, "").await;
            frames
        }
    );

    // 1. Verify `.max(5)` floor took effect (both SSE & WS timed out around 5s, NOT 10s!)
    // On a 1-account pool, SSE hop-1 times out at 5s (504 logged to ops_error_logs & stream_timeout_10m)
    // and hop-2 pool exhaustion returns 503 NO_AVAILABLE_ACCOUNT in ~5s (well under 10s!).
    assert_eq!(res_hang_sse.0, StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        res_hang_sse.1 >= Duration::from_millis(4_500)
            && res_hang_sse.1 < Duration::from_millis(8_500),
        "SSE first_output_timeout=5s must fire around 5s (not clamped to 10s): {:?}",
        res_hang_sse.1
    );
    assert_eq!(res_hang_ws.0.last().unwrap()["type"], "error");
    assert!(
        matches!(
            res_hang_ws.0.last().unwrap()["error"]["code"].as_str(),
            Some("UPSTREAM_WS_FIRST_OUTPUT_TIMEOUT" | "UPSTREAM_WS_ERROR")
        ),
        "Unexpected WS timeout exhaustion error frame: {:?}",
        res_hang_ws.0
    );
    assert!(
        res_hang_ws.1 >= Duration::from_millis(4_500)
            && res_hang_ws.1 < Duration::from_millis(8_500),
        "WS first_output_timeout=5s must fire around 5s (not clamped to 10s): {:?}",
        res_hang_ws.1
    );
    assert!(state.ewma.get(aid_hang).stream_timeout_10m >= 2);

    // 2. Verify `response.compaction.compacting` + keepalive survived 6.2s (>5s) on BOTH channels
    assert_eq!(res_cmp_sse.0, StatusCode::OK);
    assert!(res_cmp_sse.1.contains("sse-compacted-ok"));
    assert_eq!(
        res_cmp_ws.last().unwrap()["response"]["id"],
        "resp_ws_cmp",
        "WS compaction.compacting must commit stream and survive >5s silence: {res_cmp_ws:?}"
    );
    assert_eq!(state.ewma.get(aid_cmp).stream_timeout_10m, 0);

    // 3. Half-frame `: ping\n` + `\r\r` CR-CR boundary (SSE) and Ping keepalive (WS)
    {
        let resp = tokio::time::timeout(
            Duration::from_secs(5),
            client
                .post(&base_http)
                .header("User-Agent", CODEX_UA)
                .bearer_auth("sk-perf-dcmp-11111111111")
                .json(&json!({"model": "gpt-5.4", "stream": true, "input": "half-ka"}))
                .send(),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = tokio::time::timeout(Duration::from_secs(5), resp.text())
            .await
            .unwrap()
            .unwrap();
        assert!(body.contains("sse-cr-ok") && body.contains("resp_sse_cr"));

        let mut ws = tokio::time::timeout(
            Duration::from_secs(5),
            client
                .websocket(&base_ws)
                .header("User-Agent", CODEX_UA)
                .header("Authorization", "Bearer sk-perf-dcmp-11111111111")
                .send(),
        )
        .await
        .unwrap()
        .unwrap()
        .into_websocket()
        .await
        .unwrap();
        ws.send(WreqWsMsg::text(
            json!({"type": "response.create", "model": "gpt-5.4", "input": "half-ka"}).to_string(),
        ))
        .await
        .unwrap();
        let frames = recv_ws_until_terminal(&mut ws, Duration::from_secs(5)).await;
        assert_eq!(frames.last().unwrap()["response"]["id"], "resp_ws_ka");
        assert_no_extra_terminal_frame(&mut ws, Duration::from_millis(80)).await;
        let _ = ws.close(CloseCode::NORMAL, "").await;
    }

    // 4. Post-commit `context_length_exceeded` across SSE & WS:
    //    400 / upstream=200 / client / context_limit / count_in_sla=false / zero EWMA / sticky kept / single terminal frame
    let sk_ctx_sse = pin_sticky(g_ctx_sse, "sess-ctx-sse", aid_ctx_sse).await;
    let sk_ctx_ws = pin_sticky(g_ctx_ws, "sess-ctx-ws", aid_ctx_ws).await;
    {
        let resp = tokio::time::timeout(
            Duration::from_secs(5),
            client
                .post(&base_http)
                .header("User-Agent", CODEX_UA)
                .header("Session-Id", "sess-ctx-sse")
                .bearer_auth("sk-perf-dctxs-1111111111")
                .json(&json!({"model": "gpt-5.4", "stream": true, "input": "post-ctx"}))
                .send(),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = tokio::time::timeout(Duration::from_secs(5), resp.text())
            .await
            .unwrap()
            .unwrap();
        assert!(body.contains("context_length_exceeded"));
        assert_eq!(
            body.matches("response.failed").count(),
            2, // `event: response.failed` + `"type":"response.failed"`
            "SSE must emit single terminal response.failed frame: {body:?}"
        );

        let mut ws = tokio::time::timeout(
            Duration::from_secs(5),
            client
                .websocket(&base_ws)
                .header("User-Agent", CODEX_UA)
                .header("Authorization", "Bearer sk-perf-dctxw-1111111111")
                .header("session-id", "sess-ctx-ws")
                .send(),
        )
        .await
        .unwrap()
        .unwrap()
        .into_websocket()
        .await
        .unwrap();
        ws.send(WreqWsMsg::text(
            json!({"type": "response.create", "model": "gpt-5.4", "input": "post-ctx"}).to_string(),
        ))
        .await
        .unwrap();
        let frames = recv_ws_until_terminal(&mut ws, Duration::from_secs(5)).await;
        assert_eq!(frames.last().unwrap()["type"], "response.failed");
        assert_eq!(
            frames.last().unwrap()["response"]["error"]["code"],
            "context_length_exceeded"
        );
        // Critical regression check: NO duplicate UPSTREAM_WS_INTERRUPTED frame!
        assert_no_extra_terminal_frame(&mut ws, Duration::from_millis(80)).await;
        let _ = ws.close(CloseCode::NORMAL, "").await;
    }

    // 5. Post-commit CapacityShed (`slow_down` + `rate_limit_error`) across SSE & WS:
    //    rewritten to `server_error`, retry_after stripped, 503/upstream=200/capacity_shed/SLA=true, zero EWMA, sticky kept
    let sk_cs_sse = pin_sticky(g_cs_sse, "sess-cs-sse", aid_cs_sse).await;
    let sk_cs_ws = pin_sticky(g_cs_ws, "sess-cs-ws", aid_cs_ws).await;
    {
        let resp = tokio::time::timeout(
            Duration::from_secs(5),
            client
                .post(&base_http)
                .header("User-Agent", CODEX_UA)
                .header("Session-Id", "sess-cs-sse")
                .bearer_auth("sk-perf-dcss-11111111111")
                .json(&json!({"model": "gpt-5.4", "stream": true, "input": "post-cs"}))
                .send(),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = tokio::time::timeout(Duration::from_secs(5), resp.text())
            .await
            .unwrap()
            .unwrap();
        assert!(
            body.contains("\"server_error\"") && !body.contains("\"slow_down\"") && !body.contains("retry_after"),
            "SSE CapacityShed must rewrite code/type to server_error and strip retry_after: {body:?}"
        );

        let mut ws = tokio::time::timeout(
            Duration::from_secs(5),
            client
                .websocket(&base_ws)
                .header("User-Agent", CODEX_UA)
                .header("Authorization", "Bearer sk-perf-dcsw-11111111111")
                .header("session-id", "sess-cs-ws")
                .send(),
        )
        .await
        .unwrap()
        .unwrap()
        .into_websocket()
        .await
        .unwrap();
        ws.send(WreqWsMsg::text(
            json!({"type": "response.create", "model": "gpt-5.4", "input": "post-cs"}).to_string(),
        ))
        .await
        .unwrap();
        let frames = recv_ws_until_terminal(&mut ws, Duration::from_secs(5)).await;
        let term = frames.last().unwrap();
        assert_eq!(term["type"], "response.failed");
        assert_eq!(term["response"]["error"]["code"], "server_error");
        assert_eq!(term["response"]["error"]["type"], "server_error");
        assert!(term["response"]["error"].get("retry_after").is_none());
        assert_no_extra_terminal_frame(&mut ws, Duration::from_millis(80)).await;
        let _ = ws.close(CloseCode::NORMAL, "").await;
    }

    // 6. Post-commit Idle Timeout across SSE, WS, and Non-Stream (`stream: false`) via 250ms RAII guard:
    //    504 / upstream=200 / timeout / SLA=true / record_stream_timeout == 1 (samples == 0) / sticky cleared / single terminal frame
    let sk_idle_sse = pin_sticky(g_idle_sse, "sess-idle-sse", aid_idle_sse).await;
    let sk_idle_ws = pin_sticky(g_idle_ws, "sess-idle-ws", aid_idle_ws).await;
    let sk_idle_ns = pin_sticky(g_idle_ns, "sess-idle-ns", aid_idle_ns).await;
    {
        let _idle_guard = override_stream_idle_timeout_ms_for_tests(250);

        let resp_sse = tokio::time::timeout(
            Duration::from_secs(5),
            client
                .post(&base_http)
                .header("User-Agent", CODEX_UA)
                .header("Session-Id", "sess-idle-sse")
                .bearer_auth("sk-perf-didles-111111111")
                .json(&json!({"model": "gpt-5.4", "stream": true, "input": "post-idle"}))
                .send(),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(resp_sse.status(), StatusCode::OK);
        let body_sse = tokio::time::timeout(Duration::from_secs(5), resp_sse.text())
            .await
            .unwrap()
            .unwrap();
        assert!(
            body_sse.contains("UPSTREAM_SSE_IDLE_TIMEOUT")
                && body_sse.matches("event: error").count() == 1,
            "SSE post-commit idle timeout must emit single UPSTREAM_SSE_IDLE_TIMEOUT frame: {body_sse:?}"
        );

        let mut ws = tokio::time::timeout(
            Duration::from_secs(5),
            client
                .websocket(&base_ws)
                .header("User-Agent", CODEX_UA)
                .header("Authorization", "Bearer sk-perf-didlew-111111111")
                .header("session-id", "sess-idle-ws")
                .send(),
        )
        .await
        .unwrap()
        .unwrap()
        .into_websocket()
        .await
        .unwrap();
        ws.send(WreqWsMsg::text(
            json!({"type": "response.create", "model": "gpt-5.4", "input": "post-idle"}).to_string(),
        ))
        .await
        .unwrap();
        let ws_frames = recv_ws_until_terminal(&mut ws, Duration::from_secs(5)).await;
        assert_eq!(ws_frames.last().unwrap()["type"], "error");
        assert_eq!(
            ws_frames.last().unwrap()["error"]["code"],
            "UPSTREAM_WS_IDLE_TIMEOUT"
        );
        assert_no_extra_terminal_frame(&mut ws, Duration::from_millis(80)).await;
        let _ = ws.close(CloseCode::NORMAL, "").await;

        let resp_ns = tokio::time::timeout(
            Duration::from_secs(5),
            client
                .post(&base_http)
                .header("User-Agent", CODEX_UA)
                .header("Session-Id", "sess-idle-ns")
                .bearer_auth("sk-perf-didlen-111111111")
                .json(&json!({"model": "gpt-5.4", "stream": false, "input": "ns-idle"}))
                .send(),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(resp_ns.status(), StatusCode::GATEWAY_TIMEOUT);
    }

    // Wait for background tasks to finish and flush error batcher
    state.bg_tasks.close();
    tokio::time::timeout(Duration::from_secs(5), state.bg_tasks.wait())
        .await
        .unwrap();
    state.batcher.flush_now().await.unwrap();

    // --- Unified dual-channel DB, EWMA, and Sticky invariants ---
    for (label, aid, sk) in [
        ("SSE context_limit", aid_ctx_sse, sk_ctx_sse),
        ("WS context_limit", aid_ctx_ws, sk_ctx_ws),
    ] {
        let row: (i32, Option<i32>, String, String, bool) = sqlx::query_as(
            "SELECT status_code, upstream_status_code, error_phase, error_category, count_in_sla FROM ops_error_logs WHERE account_id = $1",
        )
        .bind(aid)
        .fetch_one(&state.db)
        .await
        .unwrap();
        assert_eq!(
            row,
            (400, Some(200), "client".into(), "context_limit".into(), false),
            "{label}: ops_error_logs mismatch"
        );
        assert_eq!(state.ewma.get(aid).samples, 0, "{label}: zero EWMA penalty");
        assert_eq!(
            read_sticky(sk).await.as_deref(),
            Some(aid.to_string().as_str()),
            "{label}: sticky session must be preserved"
        );
    }

    for (label, aid, sk) in [
        ("SSE CapacityShed", aid_cs_sse, sk_cs_sse),
        ("WS CapacityShed", aid_cs_ws, sk_cs_ws),
    ] {
        let row: (i32, Option<i32>, String, bool) = sqlx::query_as(
            "SELECT status_code, upstream_status_code, error_category, count_in_sla FROM ops_error_logs WHERE account_id = $1",
        )
        .bind(aid)
        .fetch_one(&state.db)
        .await
        .unwrap();
        assert_eq!(
            row,
            (503, Some(200), "capacity_shed".into(), true),
            "{label}: ops_error_logs mismatch"
        );
        assert_eq!(state.ewma.get(aid).samples, 0, "{label}: zero EWMA penalty");
        assert_eq!(
            read_sticky(sk).await.as_deref(),
            Some(aid.to_string().as_str()),
            "{label}: sticky session must be preserved"
        );
        let cooldowns: (Option<chrono::DateTime<Utc>>, Option<chrono::DateTime<Utc>>) =
            sqlx::query_as("SELECT rate_limit_reset_at, overload_until FROM accounts WHERE id = $1")
                .bind(aid)
                .fetch_one(&state.db)
                .await
                .unwrap();
        assert_eq!(cooldowns, (None, None), "{label}: CapacityShed must not set cooldowns");
    }

    for (label, aid, sk) in [
        ("SSE IdleTimeout", aid_idle_sse, sk_idle_sse),
        ("WS IdleTimeout", aid_idle_ws, sk_idle_ws),
        ("NonStream ReadTimeout", aid_idle_ns, sk_idle_ns),
    ] {
        let row: (i32, Option<i32>, String, bool) = sqlx::query_as(
            "SELECT status_code, upstream_status_code, error_category, count_in_sla FROM ops_error_logs WHERE account_id = $1",
        )
        .bind(aid)
        .fetch_one(&state.db)
        .await
        .unwrap();
        assert_eq!(
            row,
            (504, Some(200), "timeout".into(), true),
            "{label}: ops_error_logs mismatch"
        );
        assert_eq!(
            state.ewma.get(aid).stream_timeout_10m,
            1,
            "{label}: must record_stream_timeout"
        );
        assert_eq!(
            state.ewma.get(aid).samples,
            0,
            "{label}: must use stream_timeout window rather than ewma.record_error"
        );
        assert!(
            read_sticky(sk).await.is_none(),
            "{label}: timeout must clear sticky session"
        );
    }

    srv_handle.abort();
    up_handle.abort();
}

// =============================================================================
// Test 3: Real Dual-AppState Cross-Node Redis Pub/Sub Cluster Sync + Hot-Reloaded WHAM Headers
// =============================================================================

#[tokio::test]
async fn test_dual_node_redis_pubsub_cluster_invalidation_sync() {
    let _lock = PERF_INV_TEST_MUTEX.lock().await;
    let cfg = Arc::new(test_bootstrap_config());

    // Start two distinct cluster nodes with real background Redis Pub/Sub listeners enabled.
    let node_a = init_app_state(cfg.clone(), Arc::new(|_| {}), true)
        .await
        .unwrap();
    reset_db_and_redis(&node_a, &cfg).await;

    // Mock WHAM server to verify hot-reloaded CodexClientPolicy headers propagate to peer node_b!
    let wham_headers_seen: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let wham_seen_clone = wham_headers_seen.clone();
    let wham_router = Router::new()
        .route(
            "/wham/usage",
            get(move |hdrs: HeaderMap| {
                let seen = wham_seen_clone.clone();
                async move {
                    let mut guard = seen.lock().await;
                    for (k, v) in hdrs.iter() {
                        if let Ok(vs) = v.to_str() {
                            guard.push((k.as_str().to_string(), vs.to_string()));
                        }
                    }
                    axum::Json(json!({
                        "rate_limit": {
                            "primary_window": {"used_percent": 14.0, "reset_at": Utc::now().timestamp() + 3600},
                            "secondary_window": {"used_percent": 22.0, "reset_at": Utc::now().timestamp() + 86400}
                        },
                        "credits": {"has_credits": false, "unlimited": false, "balance": "0"}
                    }))
                }
            }),
        )
        .route(
            "/subscriptions",
            get(|| async {
                axum::Json(json!({
                    "plan_type": "plus",
                    "active_until": (Utc::now() + chrono::Duration::days(20)).to_rfc3339()
                }))
            }),
        );
    let wham_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let wham_addr = wham_listener.local_addr().unwrap();
    let wham_handle = tokio::spawn(async move {
        let _ = axum::serve(wham_listener, wham_router).await;
    });

    let node_b = init_app_state(cfg.clone(), Arc::new(|_| {}), true)
        .await
        .unwrap()
        .with_test_upstream_overrides(TestUpstreamOverrides {
            wham_usage_url: Some(format!("http://{wham_addr}/wham/usage")),
            subscriptions_url: Some(format!("http://{wham_addr}/subscriptions")),
            ..Default::default()
        });
    for node in [&node_a, &node_b] {
        let mut s = (**node.settings.load()).clone();
        s.scheduler.weighted_enabled = false;
        node.settings.store(Arc::new(s));
    }
    assert_ne!(
        node_a.node_id, node_b.node_id,
        "Dual cluster nodes must have distinct node_ids"
    );

    let (addr_a, handle_a) = spawn_server(node_a.clone()).await;
    let (addr_b, handle_b) = spawn_server(node_b.clone()).await;
    let base_a = format!("http://{addr_a}");
    let base_b = format!("http://{addr_b}");

    // Deterministic Pub/Sub subscription readiness barrier (zero fixed sleep assumptions)
    node_b
        .models_l1
        .insert("probe".into(), ("etag".into(), "{}".into()));
    let mut pubsub_ready = false;
    for _ in 0..80 {
        node_a
            .publish_invalidation_cluster(&apicloud_redis::cache::InvalidationEvent::ModelsCache)
            .await;
        if node_b.models_l1.get("probe").is_none() {
            pubsub_ready = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(pubsub_ready, "node_b Pub/Sub subscriber failed to become ready");

    // Seed admin JWT (using exact DB token_version), 2 proxies, 1 group, 2 accounts (apikey + oauth)
    let (admin_uid, admin_tv): (i64, i32) =
        sqlx::query_as("SELECT id, token_version FROM users WHERE email = $1")
            .bind(ADMIN_EMAIL)
            .fetch_one(&node_a.db)
            .await
            .unwrap();
    let admin_jwt = issue_jwt(
        TEST_JWT_SECRET,
        admin_uid,
        ADMIN_EMAIL,
        SystemRole::Admin,
        admin_tv,
        24,
    )
    .unwrap();
    let gid: i64 = sqlx::query_scalar("SELECT id FROM groups LIMIT 1")
        .fetch_one(&node_a.db)
        .await
        .unwrap();
    let px1: i64 = sqlx::query_scalar(
        "INSERT INTO proxies (name, protocol, host, port, status, max_accounts, fallback_mode) VALUES ('px-node-1', 'http', '198.51.100.11', 8080, 'active', 5, 'none') RETURNING id",
    )
    .fetch_one(&node_a.db)
    .await
    .unwrap();
    let px2: i64 = sqlx::query_scalar(
        "INSERT INTO proxies (name, protocol, host, port, status, max_accounts, fallback_mode) VALUES ('px-node-2', 'http', '198.51.100.12', 8080, 'active', 5, 'none') RETURNING id",
    )
    .fetch_one(&node_a.db)
    .await
    .unwrap();
    let aid_main = seed_apikey_account(&node_a, "cluster-acc-main", "http://127.0.0.1:9", 1, &[gid]).await;
    sqlx::query("UPDATE accounts SET proxy_id = $1, status = 'error' WHERE id = $2")
        .bind(px1)
        .bind(aid_main)
        .execute(&node_a.db)
        .await
        .unwrap();
    let oauth_enc = encrypt_secret(
        node_a.aes_key_ref(),
        &json!({
            "access_token": "tok-cluster-wham",
            "refresh_token": "rt-cluster-wham",
            "chatgpt_account_id": "acct_cluster_1",
            "token_expires_at": (Utc::now() + chrono::Duration::hours(2)).to_rfc3339()
        })
        .to_string(),
    )
    .unwrap();
    let aid_oauth: i64 = sqlx::query_scalar(
        "INSERT INTO accounts (name, auth_type, status, credentials_encrypted, extra, priority, concurrency, schedulable) VALUES ('cluster-oauth', 'oauth', 'active', $1, '{}', 5, 5, TRUE) RETURNING id",
    )
    .bind(oauth_enc)
    .fetch_one(&node_a.db)
    .await
    .unwrap();
    sqlx::query("INSERT INTO account_groups (account_id, group_id) VALUES ($1, $2)")
        .bind(aid_oauth)
        .bind(gid)
        .execute(&node_a.db)
        .await
        .unwrap();

    node_a.reload_scheduler_snapshot().await;
    node_b.reload_scheduler_snapshot().await;

    let client = http_client();

    // 1. node_a: update_account(status = "active") -> node_b clears EWMA, invalidates account_usage_l1, reloads snapshot
    node_b.ewma.record_error(aid_main);
    node_b
        .account_usage_l1
        .insert((), Arc::new(HashMap::new()));
    assert!(node_b.ewma.get(aid_main).samples > 0);
    let r1 = tokio::time::timeout(
        Duration::from_secs(5),
        client
            .put(format!("{base_a}/api/v1/admin/accounts/{aid_main}"))
            .bearer_auth(&admin_jwt)
            .json(&json!({"status": "active"}))
            .send(),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(r1.status(), StatusCode::OK);
    let mut synced_active = false;
    for _ in 0..80 {
        let ewma_zero = node_b.ewma.get(aid_main).samples == 0;
        let usage_evicted = node_b.account_usage_l1.get(&()).is_none();
        let snap_active = node_b
            .snapshots
            .load()
            .by_id
            .get(&aid_main)
            .is_some_and(|a| a.status == "active");
        if ewma_zero && usage_evicted && snap_active {
            synced_active = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(synced_active, "node_b failed to sync update_account(active)");

    // 2. node_a: update_account(status = "disabled") -> BOTH local node_a AND peer node_b MUST reset EWMA + evict pools + reload snapshot
    node_a.ewma.record_error(aid_main);
    node_b.ewma.record_error(aid_main);
    node_b
        .account_usage_l1
        .insert((), Arc::new(HashMap::new()));
    assert!(node_a.ewma.get(aid_main).samples > 0);
    let r2 = tokio::time::timeout(
        Duration::from_secs(5),
        client
            .put(format!("{base_a}/api/v1/admin/accounts/{aid_main}"))
            .bearer_auth(&admin_jwt)
            .json(&json!({"status": "disabled"}))
            .send(),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(r2.status(), StatusCode::OK);
    assert_eq!(
        node_a.ewma.get(aid_main).samples,
        0,
        "local node_a must symmetrically reset EWMA on update_account(disabled)"
    );
    let mut synced_disabled = false;
    for _ in 0..80 {
        let ewma_reset = node_b.ewma.get(aid_main).samples == 0;
        let snap_disabled = node_b
            .snapshots
            .load()
            .by_id
            .get(&aid_main)
            .is_some_and(|a| a.status == "disabled");
        let usage_evicted = node_b.account_usage_l1.get(&()).is_none();
        if ewma_reset && snap_disabled && usage_evicted {
            synced_disabled = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        synced_disabled,
        "node_b failed to receive EwmaReset + pool eviction + snapshot on update_account(disabled)"
    );

    // 3. node_a: update_account(proxy_id = px2) -> node_b resets EWMA & syncs proxy_id
    node_b.ewma.record_error(aid_main);
    let r3 = tokio::time::timeout(
        Duration::from_secs(5),
        client
            .put(format!("{base_a}/api/v1/admin/accounts/{aid_main}"))
            .bearer_auth(&admin_jwt)
            .json(&json!({"proxy_id": px2, "confirm_proxy_change": true}))
            .send(),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(r3.status(), StatusCode::OK);
    let mut synced_proxy_change = false;
    for _ in 0..80 {
        let ewma_zero = node_b.ewma.get(aid_main).samples == 0;
        let px_ok = node_b
            .snapshots
            .load()
            .by_id
            .get(&aid_main)
            .is_some_and(|a| a.proxy_id == Some(px2));
        if ewma_zero && px_ok {
            synced_proxy_change = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(synced_proxy_change, "node_b failed to sync update_account(proxy_change)");

    // 4. node_a: update_proxy(px1) -> node_b clears http_pool H1 fallback via ProxyEvict + invalidates account_usage_l1
    let cd = TransportCooldownSettings {
        h2_fallback_error_threshold: 1,
        h2_fallback_ttl_seconds: 300,
        ..Default::default()
    };
    node_b.http_pool.record_proxy_h2_error(px1, &cd);
    assert!(node_b.http_pool.proxy_h1_fallback_remaining_secs(px1).is_some());
    node_b
        .account_usage_l1
        .insert((), Arc::new(HashMap::new()));
    let r4 = tokio::time::timeout(
        Duration::from_secs(5),
        client
            .put(format!("{base_a}/api/v1/admin/proxies/{px1}"))
            .bearer_auth(&admin_jwt)
            .json(&json!({"name": "px-node-1-renamed"}))
            .send(),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(r4.status(), StatusCode::OK);
    let mut synced_proxy_evict = false;
    for _ in 0..80 {
        let h1_cleared = node_b.http_pool.proxy_h1_fallback_remaining_secs(px1).is_none();
        let usage_evicted = node_b.account_usage_l1.get(&()).is_none();
        if h1_cleared && usage_evicted {
            synced_proxy_evict = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        synced_proxy_evict,
        "node_b failed to clear http_pool H1 fallback on update_proxy"
    );

    // 5. node_a: update_admin_settings(public_status_enabled=false + hot-reloaded Codex policy)
    //    -> node_b MUST invalidate `channel_monitor_l1`, reload settings, and pass hot-reloaded headers to WHAM!
    node_b
        .channel_monitor_l1
        .insert("24h".into(), json!({"cached": true}));
    assert!(node_b.channel_monitor_l1.get("24h").is_some());
    let r5 = tokio::time::timeout(
        Duration::from_secs(5),
        client
            .put(format!("{base_a}/api/v1/admin/settings"))
            .bearer_auth(&admin_jwt)
            .json(&json!({
                "public_status_enabled": false,
                "codex_client": {
                    "canonical_client_version": "0.299.0",
                    "canonical_originator": "codex_hot_reload"
                }
            }))
            .send(),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(r5.status(), StatusCode::OK);
    let mut synced_settings = false;
    for _ in 0..80 {
        let cm_evicted = node_b.channel_monitor_l1.get("24h").is_none();
        let s_b = node_b.settings.load();
        if cm_evicted
            && !s_b.public_status_enabled
            && s_b.codex_client.canonical_client_version == "0.299.0"
            && s_b.codex_client.canonical_originator == "codex_hot_reload"
        {
            synced_settings = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        synced_settings,
        "node_b failed to invalidate channel_monitor_l1 and reload runtime_settings on InvalidationEvent::Settings"
    );

    // Verify WHAM call on node_b immediately uses the hot-reloaded canonical_client_version / originator!
    let r_wham = tokio::time::timeout(
        Duration::from_secs(5),
        client
            .post(format!("{base_b}/api/v1/admin/accounts/{aid_oauth}/quota/refresh"))
            .bearer_auth(&admin_jwt)
            .send(),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(r_wham.status(), StatusCode::OK);
    let seen = wham_headers_seen.lock().await;
    assert!(
        seen.iter()
            .any(|(k, v)| k.eq_ignore_ascii_case("version") && v == "0.299.0"),
        "WHAM must use hot-reloaded canonical_client_version=0.299.0: {seen:?}"
    );
    assert!(
        seen.iter()
            .any(|(k, v)| k.eq_ignore_ascii_case("originator") && v == "codex_hot_reload"),
        "WHAM must use hot-reloaded canonical_originator=codex_hot_reload: {seen:?}"
    );
    drop(seen);

    // 6. node_a: delete_account -> node_b clears EWMA, invalidates account_usage_l1, removes from snapshots
    node_b.ewma.record_error(aid_main);
    node_b
        .account_usage_l1
        .insert((), Arc::new(HashMap::new()));
    let r6 = tokio::time::timeout(
        Duration::from_secs(5),
        client
            .delete(format!("{base_a}/api/v1/admin/accounts/{aid_main}"))
            .bearer_auth(&admin_jwt)
            .send(),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(r6.status(), StatusCode::OK);
    let mut synced_delete = false;
    for _ in 0..80 {
        let ewma_zero = node_b.ewma.get(aid_main).samples == 0;
        let usage_evicted = node_b.account_usage_l1.get(&()).is_none();
        let gone_in_snap = !node_b.snapshots.load().by_id.contains_key(&aid_main);
        if ewma_zero && usage_evicted && gone_in_snap {
            synced_delete = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(synced_delete, "node_b failed to sync delete_account");

    node_a.shutdown_token.cancel();
    node_b.shutdown_token.cancel();
    handle_a.abort();
    handle_b.abort();
    wham_handle.abort();
}

// =============================================================================
// Test 4: Quota-Header Write Amplification Budget (20 identical headers <= 1 DB write;
//         threshold crossing inside 5s debounce writes immediately)
//         + Concurrent `refresh_account_quota` vs OAuth Single-Use Refresh-Token CAS Protection
// =============================================================================

#[tokio::test]
async fn test_quota_header_write_amplification_and_concurrent_oauth_cas_protection() {
    let _lock = PERF_INV_TEST_MUTEX.lock().await;
    let cfg = Arc::new(test_bootstrap_config());
    let state = init_app_state(cfg.clone(), Arc::new(|_| {}), false)
        .await
        .unwrap();
    reset_db_and_redis(&state, &cfg).await;

    // --- Part A: Quota header write-amplification budget ---
    {
        let mut s = (**state.settings.load()).clone();
        s.scheduler.weighted_enabled = false;
        s.quota_auto_pause.default_threshold_5h = 90.0;
        s.quota_auto_pause.default_threshold_7d = 85.0;
        state.settings.store(Arc::new(s));
    }

    let quota_headers_queue: Arc<Mutex<VecDeque<(String, String)>>> =
        Arc::new(Mutex::new(VecDeque::new()));
    let q_clone = quota_headers_queue.clone();
    let quota_up = Router::new().route(
        "/v1/responses",
        post(move || {
            let qq = q_clone.clone();
            async move {
                let (p5, p7) = qq
                    .lock()
                    .await
                    .pop_front()
                    .unwrap_or_else(|| ("25.0".into(), "15.0".into()));
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "application/json")
                    .header("x-codex-primary-used-percent", p5)
                    .header("x-codex-secondary-used-percent", p7)
                    .body(Body::from(
                        json!({
                            "id": "resp_qamp",
                            "object": "response",
                            "model": "gpt-5.4",
                            "status": "completed",
                            "output": [],
                            "usage": {"input_tokens": 10, "output_tokens": 5}
                        })
                        .to_string(),
                    ))
                    .unwrap()
            }
        }),
    );
    let q_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let q_addr = q_listener.local_addr().unwrap();
    let q_handle = tokio::spawn(async move {
        let _ = axum::serve(q_listener, quota_up).await;
    });

    // --- Part B mock OAuth + WHAM endpoints with deterministic interleaving barriers ---
    let sub_entered = Arc::new(Notify::new());
    let sub_release = Arc::new(Notify::new());
    let oauth_hits = Arc::new(AtomicUsize::new(0));
    let expected_rt = Arc::new(Mutex::new("rt-single-use-v1".to_string()));

    let sub_entered_c = sub_entered.clone();
    let sub_release_c = sub_release.clone();
    let oauth_hits_c = oauth_hits.clone();
    let expected_rt_c = expected_rt.clone();

    let cas_mock = Router::new()
        .route(
            "/wham/usage",
            get(|| async {
                axum::Json(json!({
                    "rate_limit": {
                        "primary_window": {"used_percent": 42.0, "reset_at": Utc::now().timestamp() + 3600},
                        "secondary_window": {"used_percent": 18.0, "reset_at": Utc::now().timestamp() + 86400}
                    },
                    "credits": {"has_credits": false, "unlimited": false, "balance": "0"}
                }))
            }),
        )
        .route(
            "/subscriptions",
            get(move || {
                let entered = sub_entered_c.clone();
                let release = sub_release_c.clone();
                async move {
                    entered.notify_one();
                    let _ = tokio::time::timeout(Duration::from_secs(5), release.notified()).await;
                    axum::Json(json!({
                        "plan_type": "team",
                        "active_until": (Utc::now() + chrono::Duration::days(30)).to_rfc3339()
                    }))
                }
            }),
        )
        .route(
            "/oauth/token",
            post(move |body: String| {
                let hits = oauth_hits_c.clone();
                let exp_rt = expected_rt_c.clone();
                async move {
                    let n = hits.fetch_add(1, Ordering::SeqCst) + 1;
                    let mut guard = exp_rt.lock().await;
                    assert!(
                        body.contains(guard.as_str()),
                        "Single-use refresh_token violated! expected '{}' in body '{}'",
                        *guard,
                        body
                    );
                    let next_ver = n + 1;
                    let next_rt = format!("rt-single-use-v{next_ver}");
                    let next_at = format!("tok-rotated-v{next_ver}");
                    *guard = next_rt.clone();
                    // MOCK-LATENCY: tiny delay to force concurrent callers onto the Redis lock wait path
                    tokio::time::sleep(Duration::from_millis(80)).await;
                    axum::Json(json!({
                        "access_token": next_at,
                        "refresh_token": next_rt,
                        "expires_in": 3600
                    }))
                }
            }),
        );
    let cas_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let cas_addr = cas_listener.local_addr().unwrap();
    let cas_handle = tokio::spawn(async move {
        let _ = axum::serve(cas_listener, cas_mock).await;
    });

    let state = state.with_test_upstream_overrides(TestUpstreamOverrides {
        oauth_token_url: Some(format!("http://{cas_addr}/oauth/token")),
        wham_usage_url: Some(format!("http://{cas_addr}/wham/usage")),
        subscriptions_url: Some(format!("http://{cas_addr}/subscriptions")),
        ..Default::default()
    });

    let (gid_q, _, _) =
        seed_group_team_user_key(&state, "qamp-pool", "qamp@corp.test", "sk-perf-qamp-11111111111").await;
    let aid_q = seed_apikey_account(&state, "acc-qamp", &format!("http://{q_addr}"), 1, &[gid_q]).await;

    let oauth_enc = encrypt_secret(
        state.aes_key_ref(),
        &json!({
            "access_token": "tok-old-v1",
            "refresh_token": "rt-single-use-v1",
            "chatgpt_account_id": "acct_cas_1",
            "plan_type": "plus",
            "token_expires_at": (Utc::now() + chrono::Duration::hours(2)).to_rfc3339()
        })
        .to_string(),
    )
    .unwrap();
    // Keep CAS OAuth account isolated in its own group so Part A's /v1/responses traffic never dispatches to it
    let gid_cas: i64 = sqlx::query_scalar(
        "INSERT INTO groups (name, status, model_allowlist) VALUES ('cas-oauth-pool', 'active', $1) RETURNING id",
    )
    .bind(serde_json::to_value(ModelAllowlist::default()).unwrap())
    .fetch_one(&state.db)
    .await
    .unwrap();
    let aid_cas: i64 = sqlx::query_scalar(
        "INSERT INTO accounts (name, auth_type, status, credentials_encrypted, extra, priority, concurrency, schedulable) VALUES ('cas-oauth-acc', 'oauth', 'active', $1, '{}', 1, 5, TRUE) RETURNING id",
    )
    .bind(oauth_enc)
    .fetch_one(&state.db)
    .await
    .unwrap();
    sqlx::query("INSERT INTO account_groups (account_id, group_id) VALUES ($1, $2)")
        .bind(aid_cas)
        .bind(gid_cas)
        .execute(&state.db)
        .await
        .unwrap();
    state.reload_scheduler_snapshot().await;

    let (srv_addr, srv_handle) = spawn_server(state.clone()).await;
    let base_url = format!("http://{srv_addr}");
    let client = http_client();

    // --- Execute Part A: 1 initial + 20 identical quota headers -> strictly <= 1 DB write ---
    let send_q = |idx: usize| {
        let c = client.clone();
        let u = format!("{base_url}/v1/responses");
        async move {
            let r = tokio::time::timeout(
                Duration::from_secs(5),
                c.post(&u)
                    .header("User-Agent", CODEX_UA)
                    .bearer_auth("sk-perf-qamp-11111111111")
                    .json(&json!({"model": "gpt-5.4", "stream": false, "input": format!("q-{idx}")}))
                    .send(),
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(r.status(), StatusCode::OK);
        }
    };

    // Request 1 persists initial sample (25.0 / 15.0)
    send_q(0).await;
    let mut initial_ts: Option<String> = None;
    let mut initial_updated_at: Option<chrono::DateTime<Utc>> = None;
    for _ in 0..80 {
        let row: (Value, chrono::DateTime<Utc>) =
            sqlx::query_as("SELECT extra, updated_at FROM accounts WHERE id = $1")
                .bind(aid_q)
                .fetch_one(&state.db)
                .await
                .unwrap();
        if row.0["codex_5h_used_percent"].as_f64() == Some(25.0) {
            initial_ts = row.0["codex_usage_updated_at"]
                .as_str()
                .map(ToString::to_string);
            initial_updated_at = Some(row.1);
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let initial_ts = initial_ts.expect("initial quota sample must persist");
    let initial_updated_at = initial_updated_at.unwrap();
    state.reload_scheduler_snapshot().await;

    // Fire 20 identical requests (all return 25.0 / 15.0) -> 0 extra DB writes!
    for i in 1..=20 {
        send_q(i).await;
    }
    // Also fire 1 minor delta (+1.0% -> 26.0%, below step threshold and below 90% pause threshold)
    quota_headers_queue
        .lock()
        .await
        .push_back(("26.0".into(), "15.0".into()));
    send_q(21).await;

    // MOCK-LATENCY: settle window to verify no background write fires for the 20 identical + 1 sub-step samples
    tokio::time::sleep(Duration::from_millis(120)).await;
    let after_20: (Value, chrono::DateTime<Utc>) =
        sqlx::query_as("SELECT extra, updated_at FROM accounts WHERE id = $1")
            .bind(aid_q)
            .fetch_one(&state.db)
            .await
            .unwrap();
    assert_eq!(
        after_20.0["codex_usage_updated_at"].as_str(),
        Some(initial_ts.as_str()),
        "20 identical + 1 sub-step quota headers must produce 0 extra DB writes"
    );
    assert_eq!(
        after_20.1, initial_updated_at,
        "accounts.updated_at must not advance for throttled quota headers"
    );

    // Threshold crossing (25.0 -> 93.0 >= 90.0) INSIDE the 5s debounce window MUST persist immediately!
    quota_headers_queue
        .lock()
        .await
        .push_back(("93.0".into(), "20.0".into()));
    send_q(22).await;
    let mut crossed = false;
    for _ in 0..80 {
        let extra: Value = sqlx::query_scalar("SELECT extra FROM accounts WHERE id = $1")
            .bind(aid_q)
            .fetch_one(&state.db)
            .await
            .unwrap();
        if extra["codex_5h_used_percent"].as_f64() == Some(93.0) {
            crossed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        crossed,
        "Threshold-crossing quota header inside 5s debounce window must persist immediately"
    );

    // --- Execute Part B: Interleaved refresh_account_quota + OAuth token rotation CAS protection ---
    let (admin_uid, admin_tv): (i64, i32) =
        sqlx::query_as("SELECT id, token_version FROM users WHERE email = $1")
            .bind(ADMIN_EMAIL)
            .fetch_one(&state.db)
            .await
            .unwrap();
    let admin_jwt = issue_jwt(
        TEST_JWT_SECRET,
        admin_uid,
        ADMIN_EMAIL,
        SystemRole::Admin,
        admin_tv,
        24,
    )
    .unwrap();

    // Start refresh_account_quota; it pauses inside `/subscriptions` right before writing extra to DB
    let refresh_task = {
        let c = client.clone();
        let jwt = admin_jwt.clone();
        let url = format!("{base_url}/api/v1/admin/accounts/{aid_cas}/quota/refresh");
        tokio::spawn(async move {
            tokio::time::timeout(
                Duration::from_secs(10),
                c.post(&url).bearer_auth(&jwt).send(),
            )
            .await
            .unwrap()
            .unwrap()
        })
    };
    tokio::time::timeout(Duration::from_secs(5), sub_entered.notified())
        .await
        .unwrap();

    // While refresh_account_quota is mid-flight, concurrently rotate the single-use OAuth refresh_token (v1 -> v2)
    let rot_outcome = state.refresh_and_persist_oauth_token(aid_cas).await;
    match rot_outcome {
        OAuthRefreshOutcome::Refreshed(ref tok) => assert_eq!(tok, "tok-rotated-v2"),
        OAuthRefreshOutcome::InProgressOrTransient(_) => {
            panic!("Expected Refreshed(tok-rotated-v2), got InProgressOrTransient")
        }
        OAuthRefreshOutcome::PermanentlyRejected(_) => {
            panic!("Expected Refreshed(tok-rotated-v2), got PermanentlyRejected")
        }
    }

    // Release `/subscriptions` so refresh_account_quota writes extra (plan_type = "team", 5h = 42.0)
    sub_release.notify_one();
    let refresh_resp = refresh_task.await.unwrap();
    assert_eq!(refresh_resp.status(), StatusCode::OK);

    // Verify credentials_encrypted was NOT clobbered back to v1 and extra.plan_type="team" persisted!
    let (enc_after, extra_after): (String, Value) =
        sqlx::query_as("SELECT credentials_encrypted, extra FROM accounts WHERE id = $1")
            .bind(aid_cas)
            .fetch_one(&state.db)
            .await
            .unwrap();
    let creds_after: Value =
        serde_json::from_str(&decrypt_secret(state.aes_key_ref(), &enc_after).unwrap()).unwrap();
    assert_eq!(
        creds_after["refresh_token"], "rt-single-use-v2",
        "Concurrent refresh_account_quota MUST NEVER clobber rotated single-use refresh_token"
    );
    assert_eq!(creds_after["access_token"], "tok-rotated-v2");
    assert_eq!(extra_after["codex_5h_used_percent"], 42.0);
    assert_eq!(extra_after["plan_type"], "team");
    assert_eq!(
        state
            .snapshots
            .load()
            .by_id
            .get(&aid_cas)
            .unwrap()
            .plan_type(),
        Some("team")
    );

    // Now fire 5 concurrent OAuth rotations simultaneously (v2 -> v3): Redis lock must allow strictly 1 upstream hit!
    let hits_before_5 = oauth_hits.load(Ordering::SeqCst);
    let futs = (0..5).map(|_| state.refresh_and_persist_oauth_token(aid_cas));
    let outcomes = futures_util::future::join_all(futs).await;
    assert_eq!(
        oauth_hits.load(Ordering::SeqCst) - hits_before_5,
        1,
        "5 concurrent OAuth rotations must coalesce via Redis distributed lock into exactly 1 upstream token exchange"
    );
    for (idx, out) in outcomes.into_iter().enumerate() {
        match out {
            OAuthRefreshOutcome::Refreshed(tok) => {
                assert_eq!(tok, "tok-rotated-v3", "caller {idx} must observe rotated v3 token")
            }
            OAuthRefreshOutcome::InProgressOrTransient(_) => {
                panic!("caller {idx} expected Refreshed(tok-rotated-v3), got InProgressOrTransient")
            }
            OAuthRefreshOutcome::PermanentlyRejected(_) => {
                panic!("caller {idx} expected Refreshed(tok-rotated-v3), got PermanentlyRejected")
            }
        }
    }
    let enc_final: String =
        sqlx::query_scalar("SELECT credentials_encrypted FROM accounts WHERE id = $1")
            .bind(aid_cas)
            .fetch_one(&state.db)
            .await
            .unwrap();
    let creds_final: Value =
        serde_json::from_str(&decrypt_secret(state.aes_key_ref(), &enc_final).unwrap()).unwrap();
    assert_eq!(creds_final["refresh_token"], "rt-single-use-v3");

    state.shutdown_token.cancel();
    srv_handle.abort();
    q_handle.abort();
    cas_handle.abort();
}

// =============================================================================
// Test 5: Zero-used Quota Reset Drift Suppression, Quiet Refresh (310s),
//         and Zero Scheduler Broadcast Storm over Real Redis Pub/Sub
// =============================================================================

#[tokio::test]
async fn test_quota_zero_used_reset_drift_zero_broadcast_storm() {
    let _lock = PERF_INV_TEST_MUTEX.lock().await;
    let cfg = Arc::new(test_bootstrap_config());
    let state = init_app_state(cfg.clone(), Arc::new(|_| {}), false)
        .await
        .unwrap();
    reset_db_and_redis(&state, &cfg).await;

    // G15: deterministic scheduling
    {
        let mut s = (**state.settings.load()).clone();
        s.scheduler.weighted_enabled = false;
        s.quota_auto_pause.default_threshold_5h = 90.0;
        s.quota_auto_pause.default_threshold_7d = 85.0;
        state.settings.store(Arc::new(s));
    }

    // Real Redis Pub/Sub subscriber counting `{"kind":"scheduler"}` broadcasts on `apicloud:invalidate`
    let scheduler_bcasts = Arc::new(AtomicUsize::new(0));
    let sentinel_seen = Arc::new(AtomicUsize::new(0));
    let redis_client = redis::Client::open(cfg.redis_url.clone()).unwrap();
    let mut pubsub = redis_client.get_async_pubsub().await.unwrap();
    pubsub
        .subscribe(apicloud_redis::cache::INVALIDATE_CHANNEL)
        .await
        .unwrap();
    let mut pubsub_stream = pubsub.into_on_message();
    let bcasts_c = scheduler_bcasts.clone();
    let sentinel_c = sentinel_seen.clone();
    let sub_task = tokio::spawn(async move {
        while let Some(msg) = pubsub_stream.next().await {
            if let Ok(payload) = msg.get_payload::<String>()
                && let Ok(v) = serde_json::from_str::<Value>(&payload)
            {
                match v.get("kind").and_then(Value::as_str) {
                    Some("scheduler") => {
                        bcasts_c.fetch_add(1, Ordering::SeqCst);
                    }
                    Some("probe_sentinel") => {
                        sentinel_c.fetch_add(1, Ordering::SeqCst);
                    }
                    _ => {}
                }
            }
        }
    });

    // Wait deterministically until Redis registers our subscriber (no blind sleep)
    let mut sub_ready = false;
    for _ in 0..100 {
        let mut conn = state.redis.manager();
        let res: Vec<redis::Value> = redis::cmd("PUBSUB")
            .arg("NUMSUB")
            .arg(apicloud_redis::cache::INVALIDATE_CHANNEL)
            .query_async(&mut conn)
            .await
            .unwrap_or_default();
        if matches!(res.get(1), Some(redis::Value::Int(n)) if *n >= 1) {
            sub_ready = true;
            break;
        }
        // POLL-LOOP: wait for Redis SUBSCRIBE registration
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(sub_ready, "Redis Pub/Sub subscriber failed to register");

    let flush_pubsub_barrier = |redis: Arc<apicloud_redis::client::RedisPool>,
                                sent: Arc<AtomicUsize>| async move {
        let target = sent.load(Ordering::SeqCst) + 1;
        let mut conn = redis.manager();
        let _: i64 = redis::cmd("PUBLISH")
            .arg(apicloud_redis::cache::INVALIDATE_CHANNEL)
            .arg(r#"{"kind":"probe_sentinel"}"#)
            .query_async(&mut conn)
            .await
            .unwrap();
        let mut seen = false;
        for _ in 0..100 {
            if sent.load(Ordering::SeqCst) >= target {
                seen = true;
                break;
            }
            // POLL-LOOP: wait for Pub/Sub FIFO sentinel delivery
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert!(seen, "timed out waiting for Pub/Sub sentinel barrier");
    };

    // Mock upstream returning configurable primary_used_percent with real beta zero-used reset drift headers
    let primary_pct = Arc::new(Mutex::new("0.0".to_string()));
    let secondary_reset_at = Utc::now().timestamp() + 86_400;
    let pct_c = primary_pct.clone();
    let mock_up = Router::new().route(
        "/v1/responses",
        post(move || {
            let pct_c = pct_c.clone();
            async move {
                let p5 = pct_c.lock().await.clone();
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "application/json")
                    .header("x-codex-primary-used-percent", p5)
                    .header("x-codex-primary-reset-after-seconds", "0")
                    .header("x-codex-secondary-used-percent", "0.0")
                    .header(
                        "x-codex-secondary-reset-at",
                        secondary_reset_at.to_string(),
                    )
                    .body(Body::from(
                        json!({
                            "id": "resp_drift",
                            "object": "response",
                            "model": "gpt-5.4",
                            "status": "completed",
                            "output": [],
                            "usage": {"input_tokens": 10, "output_tokens": 5}
                        })
                        .to_string(),
                    ))
                    .unwrap()
            }
        }),
    );
    let up_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let up_addr = up_listener.local_addr().unwrap();
    let up_handle = tokio::spawn(async move {
        let _ = axum::serve(up_listener, mock_up).await;
    });

    let (gid, _, _) = seed_group_team_user_key(
        &state,
        "drift-pool",
        "drift@corp.test",
        "sk-perf-drift-11111111111",
    )
    .await;
    let aid =
        seed_apikey_account(&state, "acc-drift", &format!("http://{up_addr}"), 1, &[gid]).await;
    state.reload_scheduler_snapshot().await;

    let (srv_addr, srv_handle) = spawn_server(state.clone()).await;
    let base_url = format!("http://{srv_addr}");
    let client = http_client();

    let send_req = |idx: usize| {
        let c = client.clone();
        let u = format!("{base_url}/v1/responses");
        async move {
            let r = tokio::time::timeout(
                Duration::from_secs(5),
                c.post(&u)
                    .header("User-Agent", CODEX_UA)
                    .bearer_auth("sk-perf-drift-11111111111")
                    .json(&json!({"model": "gpt-5.4", "stream": false, "input": format!("d-{idx}")}))
                    .send(),
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(r.status(), StatusCode::OK);
        }
    };

    // 1. First request persists initial 0.0/0.0 quota sample and emits initial scheduler broadcast
    send_req(0).await;
    let mut persisted_initial = false;
    for _ in 0..80 {
        let extra: Value = sqlx::query_scalar("SELECT extra FROM accounts WHERE id = $1")
            .bind(aid)
            .fetch_one(&state.db)
            .await
            .unwrap();
        if extra["codex_5h_used_percent"].as_f64() == Some(0.0)
            && extra["codex_usage_updated_at"].as_str().is_some()
        {
            persisted_initial = true;
            break;
        }
        // POLL-LOOP: wait for initial async quota persistence
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(persisted_initial, "initial 0.0% quota sample must persist");
    // Record timestamp strictly AFTER DB persistence confirms the background debounce entry is written.
    let first_write_inst = Instant::now();
    let mut saw_initial_bcast = false;
    for _ in 0..80 {
        if scheduler_bcasts.load(Ordering::SeqCst) >= 1 {
            saw_initial_bcast = true;
            break;
        }
        // POLL-LOOP: wait for initial scheduler broadcast
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        saw_initial_bcast,
        "initial quota persistence must emit scheduler broadcast"
    );
    state.reload_scheduler_snapshot().await;
    flush_pubsub_barrier(state.redis.clone(), sentinel_seen.clone()).await;
    scheduler_bcasts.store(0, Ordering::SeqCst);

    // 2. Rewind codex_usage_updated_at and codex_5h_reset_at by 45s and reload snapshot.
    // Wait past the 5s debounce window first so the 10-request zero-write proof genuinely
    // verifies zero-used reset-drift suppression (QuotaPersistDecision::Skip), not debounce masking.
    let ts_45s = (Utc::now() - chrono::Duration::seconds(45)).to_rfc3339();
    sqlx::query(
        "UPDATE accounts SET extra = jsonb_set(jsonb_set(extra, '{codex_usage_updated_at}', to_jsonb($2::text), true), '{codex_5h_reset_at}', to_jsonb($2::text), true) WHERE id = $1",
    )
    .bind(aid)
    .bind(&ts_45s)
    .execute(&state.db)
    .await
    .unwrap();
    let base_row_45: (Value, chrono::DateTime<Utc>) =
        sqlx::query_as("SELECT extra, updated_at FROM accounts WHERE id = $1")
            .bind(aid)
            .fetch_one(&state.db)
            .await
            .unwrap();
    state.reload_scheduler_snapshot().await;

    for _ in 0..140 {
        if first_write_inst.elapsed() >= Duration::from_millis(5_150) {
            break;
        }
        // POLL-LOOP: advance past the 5s CODEX_QUOTA_PERSIST_DEBOUNCE window
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(first_write_inst.elapsed() >= Duration::from_secs(5));

    // Fire 10 identical requests with 45s reset drift -> 0 DB writes, 0 scheduler broadcasts
    for i in 1..=10 {
        send_req(i).await;
    }
    flush_pubsub_barrier(state.redis.clone(), sentinel_seen.clone()).await;
    let after_10: (Value, chrono::DateTime<Utc>) =
        sqlx::query_as("SELECT extra, updated_at FROM accounts WHERE id = $1")
            .bind(aid)
            .fetch_one(&state.db)
            .await
            .unwrap();
    assert_eq!(
        after_10.0["codex_usage_updated_at"], base_row_45.0["codex_usage_updated_at"],
        "10 identical zero-used drifted requests (45s) must cause 0 DB writes"
    );
    assert_eq!(
        after_10.1, base_row_45.1,
        "accounts.updated_at must not advance on zero-used 45s reset drift"
    );
    assert_eq!(
        scheduler_bcasts.load(Ordering::SeqCst),
        0,
        "10 identical zero-used drifted requests (45s) must emit 0 scheduler broadcasts"
    );

    // 3. Rewind codex_usage_updated_at and codex_5h_reset_at by 310s and reload snapshot.
    // Request triggers PersistQuiet: PG codex_usage_updated_at updates, scheduler broadcasts STILL 0!
    let ts_310s = (Utc::now() - chrono::Duration::seconds(310)).to_rfc3339();
    sqlx::query(
        "UPDATE accounts SET extra = jsonb_set(jsonb_set(extra, '{codex_usage_updated_at}', to_jsonb($2::text), true), '{codex_5h_reset_at}', to_jsonb($2::text), true) WHERE id = $1",
    )
    .bind(aid)
    .bind(&ts_310s)
    .execute(&state.db)
    .await
    .unwrap();
    state.reload_scheduler_snapshot().await;

    send_req(11).await;
    let mut quiet_persisted = false;
    for _ in 0..80 {
        let extra: Value = sqlx::query_scalar("SELECT extra FROM accounts WHERE id = $1")
            .bind(aid)
            .fetch_one(&state.db)
            .await
            .unwrap();
        if extra["codex_usage_updated_at"].as_str() != Some(ts_310s.as_str()) {
            quiet_persisted = true;
            break;
        }
        // POLL-LOOP: wait for PersistQuiet DB timestamp refresh
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        quiet_persisted,
        "310s stale zero-used quota sample must silently update codex_usage_updated_at (PersistQuiet)"
    );
    // Record timestamp strictly AFTER PersistQuiet DB write completes so the 5s debounce wait is exact.
    let quiet_write_inst = Instant::now();
    flush_pubsub_barrier(state.redis.clone(), sentinel_seen.clone()).await;
    // Covers both any trailing in-flight spawn from step 2 and step 3's PersistQuiet refresh.
    assert_eq!(
        scheduler_bcasts.load(Ordering::SeqCst),
        0,
        "zero-used drift (step 2 trailing spawns) and PersistQuiet refresh (310s) must emit 0 scheduler broadcasts"
    );

    // 4. Advance past 5s debounce, then upstream reports 5.0% -> writes DB AND emits scheduler broadcast (>= 1)
    for _ in 0..140 {
        if quiet_write_inst.elapsed() >= Duration::from_millis(5_150) {
            break;
        }
        // POLL-LOOP: advance past 5s debounce after PersistQuiet write
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        quiet_write_inst.elapsed() >= Duration::from_secs(5),
        "must advance past 5s CODEX_QUOTA_PERSIST_DEBOUNCE window before sending 5.0% delta"
    );
    *primary_pct.lock().await = "5.0".into();
    send_req(12).await;
    let mut wrote_5 = false;
    for _ in 0..80 {
        let extra: Value = sqlx::query_scalar("SELECT extra FROM accounts WHERE id = $1")
            .bind(aid)
            .fetch_one(&state.db)
            .await
            .unwrap();
        if extra["codex_5h_used_percent"].as_f64() == Some(5.0)
            && scheduler_bcasts.load(Ordering::SeqCst) >= 1
        {
            wrote_5 = true;
            break;
        }
        // POLL-LOOP: wait for 5.0% persistence and scheduler broadcast
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        wrote_5,
        "5.0% quota delta must write PG and trigger scheduler broadcast"
    );

    // 5. Immediately report threshold-crossing 92.0% (>= 90.0%) -> bypasses debounce, writes DB and broadcasts again!
    let bcasts_before_92 = scheduler_bcasts.load(Ordering::SeqCst);
    *primary_pct.lock().await = "92.0".into();
    send_req(13).await;
    let mut wrote_92 = false;
    for _ in 0..80 {
        let extra: Value = sqlx::query_scalar("SELECT extra FROM accounts WHERE id = $1")
            .bind(aid)
            .fetch_one(&state.db)
            .await
            .unwrap();
        if extra["codex_5h_used_percent"].as_f64() == Some(92.0)
            && scheduler_bcasts.load(Ordering::SeqCst) > bcasts_before_92
        {
            wrote_92 = true;
            break;
        }
        // POLL-LOOP: wait for threshold-crossing 92.0% immediate write and broadcast
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        wrote_92,
        "92.0% threshold-crossing quota must write PG immediately and trigger scheduler broadcast"
    );

    sub_task.abort();
    state.shutdown_token.cancel();
    srv_handle.abort();
    up_handle.abort();
}
