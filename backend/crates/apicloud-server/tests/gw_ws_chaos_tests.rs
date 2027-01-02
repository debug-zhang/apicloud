use apicloud_core::config::BootstrapConfig;
use apicloud_core::crypto::{encrypt_secret, hash_api_key};
use apicloud_core::domain::ModelAllowlist;
use apicloud_redis::lua::{account_concurrency_key, user_concurrency_key};
use apicloud_server::state::{AppState, TestUpstreamOverrides};
use apicloud_server::{bootstrap_initial_admin_and_group, build_router, init_app_state};
use axum::Router;
use axum::body::Body;
use axum::extract::State as AxumState;
use axum::extract::ws::{Message as AxumWsMsg, WebSocket as AxumWebSocket, WebSocketUpgrade};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get};
use chrono::Utc;
use futures_util::StreamExt;
use rust_decimal::Decimal;
use serde_json::{Value, json};
use sqlx::Row;
use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::net::TcpListener;
use tokio::sync::{Mutex, Notify};
use wreq::ws::message::{CloseCode, Message as WreqWsMsg};

static WS_TEST_MUTEX: Mutex<()> = Mutex::const_new(());
static INIT_WS_DEBUG_TRACING: std::sync::Once = std::sync::Once::new();

fn ensure_ws_debug_tracing() {
    INIT_WS_DEBUG_TRACING.call_once(|| {
        let _ = tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::new("apicloud_server=debug"))
            .with_writer(std::io::sink)
            .try_init();
    });
}

const CODEX_UA: &str = "codex_cli_rs/0.177.3 (macOS; arm64) (codex-tui; 0.177.3)";
const OPENAI_PY_UA: &str = "OpenAI/Python 1.66.0";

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
        .expect("TEST_DATABASE_URL must be explicitly set for gw_ws_chaos_tests");
    let test_redis_url = std::env::var("TEST_REDIS_URL")
        .expect("TEST_REDIS_URL must be explicitly set for gw_ws_chaos_tests");
    assert_safe_test_targets(&test_db_url, &test_redis_url);

    BootstrapConfig {
        server_host: "127.0.0.1".into(),
        server_port: 0,
        database_url: test_db_url,
        database_max_connections: 16,
        redis_url: test_redis_url,
        jwt_secret: "test-jwt-secret-0123456789abcdef0123456789abcdef".into(),
        jwt_expire_hours: 24,
        encryption_key: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".into(),
        admin_email: "admin@test.local".into(),
        admin_password: "AdminPassword123!".into(),
        api_key_prefix: "sk-".into(),
        timezone: chrono_tz::Asia::Shanghai,
        static_dir: "/nonexistent-static".into(),
        trust_proxy_headers: true,
        email_verification_mode: apicloud_core::config::EmailVerificationMode::DevLog,
        smtp: Default::default(),
        max_body_size_bytes: 8 * 1024 * 1024,
        body_memory_budget_mb: 32,
        cors_allowed_origins: Vec::new(),
        public_base_url: None,
    }
}

struct WsTestEnv {
    state: AppState,
    ws_url: String,
    _srv_handle: tokio::task::JoinHandle<()>,
}

impl WsTestEnv {
    async fn setup() -> Self {
        Self::setup_with_overrides(TestUpstreamOverrides::default()).await
    }

    async fn setup_with_overrides(overrides: TestUpstreamOverrides) -> Self {
        ensure_ws_debug_tracing();
        let cfg = Arc::new(test_bootstrap_config());
        let state = init_app_state(cfg.clone(), Arc::new(|_| {}), false)
            .await
            .expect("init_app_state failed")
            .with_test_upstream_overrides(overrides);

        // Clean Redis DB via SCAN + DEL (never FLUSHDB/FLUSHALL)
        let mut conn = state.redis.manager();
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
                let _: i64 = redis::cmd("DEL").arg(&keys).query_async(&mut conn).await.unwrap();
            }
            if next_cursor == 0 {
                break;
            }
            cursor = next_cursor;
        }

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

        bootstrap_initial_admin_and_group(&state.db, &cfg)
            .await
            .unwrap();
        state.reload_runtime_settings().await;
        state.reload_scheduler_snapshot().await;

        let app = build_router(state.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await;
        });

        Self {
            state,
            ws_url: format!("ws://{addr}/v1/responses"),
            _srv_handle: handle,
        }
    }

    async fn shutdown(self) {
        self.state.shutdown_token.cancel();
        self.state.bg_tasks.close();
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            self.state.bg_tasks.wait(),
        )
        .await;
        self.state.batcher.shutdown().await;
        self._srv_handle.abort();
    }

    async fn create_group(
        &self,
        name: &str,
        allowlist: ModelAllowlist,
        force_fast: bool,
        require_oauth_only: bool,
    ) -> i64 {
        self.create_group_ext(name, allowlist, force_fast, false, require_oauth_only)
            .await
    }

    async fn create_group_ext(
        &self,
        name: &str,
        allowlist: ModelAllowlist,
        force_fast: bool,
        force_ultrafast: bool,
        require_oauth_only: bool,
    ) -> i64 {
        let gid: i64 = sqlx::query_scalar(
            r#"
            INSERT INTO groups (name, status, model_allowlist, force_openai_fast, force_openai_ultrafast, require_oauth_only)
            VALUES ($1, 'active', $2, $3, $4, $5)
            RETURNING id
            "#,
        )
        .bind(name)
        .bind(serde_json::to_value(&allowlist).unwrap())
        .bind(force_fast)
        .bind(force_ultrafast)
        .bind(require_oauth_only)
        .fetch_one(&self.state.db)
        .await
        .unwrap();
        gid
    }

    async fn create_team(&self, name: &str, slug: &str, group_ids: &[i64]) -> i64 {
        let tid: i64 = sqlx::query_scalar(
            r#"
            INSERT INTO teams (name, slug, status, join_policy, default_quota_7d, default_concurrency, default_group_id)
            VALUES ($1, $2, 'active', 'open', 100.0, 10, $3)
            RETURNING id
            "#,
        )
        .bind(name)
        .bind(slug)
        .bind(group_ids.first().copied())
        .fetch_one(&self.state.db)
        .await
        .unwrap();
        for &gid in group_ids {
            sqlx::query("INSERT INTO team_groups (team_id, group_id) VALUES ($1, $2)")
                .bind(tid)
                .bind(gid)
                .execute(&self.state.db)
                .await
                .unwrap();
        }
        tid
    }

    async fn create_user(&self, email: &str, team_id: i64, concurrency: i32) -> i64 {
        let uid: i64 = sqlx::query_scalar(
            r#"
            INSERT INTO users (email, username, password_hash, role, status, quota_limit_7d, concurrency_limit)
            VALUES ($1, $2, 'dummy_hash', 'member', 'active', 200.0, $3)
            RETURNING id
            "#,
        )
        .bind(email)
        .bind(email.split('@').next().unwrap_or("wsuser"))
        .bind(concurrency)
        .fetch_one(&self.state.db)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO team_members (team_id, user_id, team_role, join_status) VALUES ($1, $2, 'member', 'active')",
        )
        .bind(team_id)
        .bind(uid)
        .execute(&self.state.db)
        .await
        .unwrap();
        uid
    }

    async fn create_api_key(&self, user_id: i64, group_id: i64, raw_key: &str) -> i64 {
        let key_hash = hash_api_key(raw_key);
        let prefix = raw_key.chars().take(10).collect::<String>();
        let last4: String = raw_key
            .chars()
            .rev()
            .take(4)
            .collect::<String>()
            .chars()
            .rev()
            .collect();
        sqlx::query_scalar(
            r#"
            INSERT INTO api_keys (user_id, group_id, name, key_hash, key_prefix, key_last4, status)
            VALUES ($1, $2, $3, $4, $5, $6, 'active')
            RETURNING id
            "#,
        )
        .bind(user_id)
        .bind(group_id)
        .bind(format!("ws-key-{last4}"))
        .bind(&key_hash[..])
        .bind(prefix)
        .bind(last4)
        .fetch_one(&self.state.db)
        .await
        .unwrap()
    }

    #[allow(clippy::too_many_arguments)]
    async fn create_account(
        &self,
        name: &str,
        auth_type: &str,
        creds: Value,
        extra: Value,
        priority: i32,
        concurrency: i32,
        group_ids: &[i64],
    ) -> i64 {
        let enc = encrypt_secret(self.state.aes_key_ref(), &creds.to_string()).unwrap();
        let aid: i64 = sqlx::query_scalar(
            r#"
            INSERT INTO accounts (name, auth_type, status, credentials_encrypted, extra, priority, concurrency, schedulable)
            VALUES ($1, $2, 'active', $3, $4, $5, $6, TRUE)
            RETURNING id
            "#,
        )
        .bind(name)
        .bind(auth_type)
        .bind(enc)
        .bind(extra)
        .bind(priority)
        .bind(concurrency)
        .fetch_one(&self.state.db)
        .await
        .unwrap();
        for &gid in group_ids {
            sqlx::query("INSERT INTO account_groups (account_id, group_id) VALUES ($1, $2)")
                .bind(aid)
                .bind(gid)
                .execute(&self.state.db)
                .await
                .unwrap();
        }
        self.state.reload_scheduler_snapshot().await;
        aid
    }

    async fn assert_ws_leases_zero(
        &self,
        user_id: i64,
        api_key_ids: &[i64],
        account_ids: &[i64],
    ) {
        for _ in 0..40 {
            let mut conn = self.state.redis.manager();
            let ws_u: i64 = redis::cmd("ZCARD")
                .arg(format!("concurrency:ws_ingress:user:{user_id}"))
                .query_async(&mut conn)
                .await
                .unwrap();
            let u_conc: i64 = redis::cmd("ZCARD")
                .arg(user_concurrency_key(user_id))
                .query_async(&mut conn)
                .await
                .unwrap();
            let u_inf: i64 = redis::cmd("ZCARD")
                .arg(format!("inflight:user:{user_id}"))
                .query_async(&mut conn)
                .await
                .unwrap();

            let mut k_sum = 0i64;
            for &kid in api_key_ids {
                let ws_k: i64 = redis::cmd("ZCARD")
                    .arg(format!("concurrency:ws_ingress:key:{kid}"))
                    .query_async(&mut conn)
                    .await
                    .unwrap();
                let k_inf: i64 = redis::cmd("ZCARD")
                    .arg(format!("inflight:key:{kid}"))
                    .query_async(&mut conn)
                    .await
                    .unwrap();
                k_sum += ws_k + k_inf;
            }
            let mut a_sum = 0i64;
            for &aid in account_ids {
                let c: i64 = redis::cmd("ZCARD")
                    .arg(account_concurrency_key(aid))
                    .query_async(&mut conn)
                    .await
                    .unwrap();
                a_sum += c;
            }
            if ws_u == 0 && u_conc == 0 && u_inf == 0 && k_sum == 0 && a_sum == 0 {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        }
        let mut conn = self.state.redis.manager();
        let ws_u: i64 = redis::cmd("ZCARD")
            .arg(format!("concurrency:ws_ingress:user:{user_id}"))
            .query_async(&mut conn)
            .await
            .unwrap();
        let u_conc: i64 = redis::cmd("ZCARD")
            .arg(user_concurrency_key(user_id))
            .query_async(&mut conn)
            .await
            .unwrap();
        let u_inf: i64 = redis::cmd("ZCARD")
            .arg(format!("inflight:user:{user_id}"))
            .query_async(&mut conn)
            .await
            .unwrap();
        let mut k_diag = Vec::new();
        for &kid in api_key_ids {
            let ws_k: i64 = redis::cmd("ZCARD")
                .arg(format!("concurrency:ws_ingress:key:{kid}"))
                .query_async(&mut conn)
                .await
                .unwrap();
            let k_inf: i64 = redis::cmd("ZCARD")
                .arg(format!("inflight:key:{kid}"))
                .query_async(&mut conn)
                .await
                .unwrap();
            k_diag.push((kid, ws_k, k_inf));
        }
        let mut a_diag = Vec::new();
        for &aid in account_ids {
            let c: i64 = redis::cmd("ZCARD")
                .arg(account_concurrency_key(aid))
                .query_async(&mut conn)
                .await
                .unwrap();
            a_diag.push((aid, c));
        }
        panic!(
            "WS lease/slot leak! ws_user={ws_u} user_conc={u_conc} user_inf={u_inf} keys={k_diag:?} accounts={a_diag:?}"
        );
    }
}

// =============================================================================
// Programmable Mock OpenAI WebSocket Upstream
// =============================================================================

#[derive(Clone)]
enum MockWsHandshake {
    Accept,
    AcceptWithHeaders {
        headers: Vec<(String, String)>,
    },
    RejectHttp {
        status: u16,
        headers: Vec<(String, String)>,
        body: String,
    },
}

#[derive(Clone)]
enum MockWsTurn {
    Normal {
        resp_id: String,
        delta: String,
        input_tokens: i64,
        output_tokens: i64,
        delay_before_complete_ms: u64,
        /// Optional server-side ping before delta
        send_ping: bool,
        /// Optional close socket shortly after completing turn (to exercise stale pool redial)
        close_after_ms: Option<u64>,
    },
    /// Send `response.created` then abruptly drop the upstream WS socket (R2-038 pre-output EOF)
    SilentDropPreOutput,
    /// Send `response.created` + one delta, then abruptly drop the upstream WS socket (R2-038 post-commit EOF)
    SilentDropPostCommit,
    /// Emit a pre-output `response.failed` / `error` JSON frame
    PreOutputError {
        frame: Value,
    },
    /// Delay while listening for `response.cancel`, returning `response.cancelled` if cancelled
    SlowCancellable {
        wait_ms: u64,
    },
    /// Emit `response.created` + semantic delta (committing turn), then emit a terminal error frame
    /// (exercises WS post-commit overload & rate-limit cooldown + sticky clear paths).
    PostCommitError {
        frame: Value,
    },
    /// Emit a stray Binary frame + `response.incomplete` or `response.done` terminal frame.
    BinaryAndCustomTerminal {
        terminal_type: String,
    },
    /// Emit `response.created` + `response.content_part.added` + `response.completed`.
    ContentPartAddedAndComplete {
        resp_id: String,
    },
    /// Emit `response.created` then send an explicit WS `Close` frame (pre-output).
    ExplicitClosePreOutput,
    /// Emit `response.created` + semantic delta then send an explicit WS `Close` frame (post-commit).
    ExplicitClosePostCommit,
    /// Deterministic Notify-gated turn for testing mid-turn Ping->Pong or shutdown_token cancellation.
    WaitNotifyThenComplete {
        ready_notify: Arc<Notify>,
        proceed_notify: Arc<Notify>,
        resp_id: String,
    },
    /// Deterministic Notify-gated burst turn: sends `response.created` + first delta, waits for
    /// `burst_notify`, then sends multiple large deltas + `response.completed` (exercises
    /// `send_client_ws_bounded` failure on abrupt client drop at L3611-3613).
    BurstAfterNotify {
        first_sent: Arc<Notify>,
        burst_notify: Arc<Notify>,
        burst_done: Arc<Notify>,
        resp_id: String,
    },
    /// Send initial frames, optionally sleep (mock upstream latency), send tail frames, and hold socket open until notified.
    SendFramesThenWait {
        frames: Vec<Value>,
        delay_ms: u64,
        tail_frames: Vec<Value>,
        hold_until: Option<Arc<Notify>>,
    },
}

type RecordedHeaders = Vec<(String, String)>;

#[derive(Clone)]
struct MockWsState {
    handshake_queue: Arc<Mutex<VecDeque<MockWsHandshake>>>,
    turn_queue: Arc<Mutex<VecDeque<MockWsTurn>>>,
    default_turn: Arc<Mutex<MockWsTurn>>,
    received_turns: Arc<Mutex<Vec<Value>>>,
    handshake_headers: Arc<Mutex<Vec<RecordedHeaders>>>,
    received_cancels: Arc<AtomicUsize>,
    connections_accepted: Arc<AtomicUsize>,
}

impl MockWsState {
    fn new(default_turn: MockWsTurn) -> Self {
        Self {
            handshake_queue: Arc::new(Mutex::new(VecDeque::new())),
            turn_queue: Arc::new(Mutex::new(VecDeque::new())),
            default_turn: Arc::new(Mutex::new(default_turn)),
            received_turns: Arc::new(Mutex::new(Vec::new())),
            handshake_headers: Arc::new(Mutex::new(Vec::new())),
            received_cancels: Arc::new(AtomicUsize::new(0)),
            connections_accepted: Arc::new(AtomicUsize::new(0)),
        }
    }

    async fn push_handshake(&self, hs: MockWsHandshake) {
        self.handshake_queue.lock().await.push_back(hs);
    }

    async fn push_turn(&self, turn: MockWsTurn) {
        self.turn_queue.lock().await.push_back(turn);
    }

    async fn received(&self) -> Vec<Value> {
        self.received_turns.lock().await.clone()
    }

    async fn recorded_handshakes(&self) -> Vec<Vec<(String, String)>> {
        self.handshake_headers.lock().await.clone()
    }
}

async fn mock_ws_handler(
    AxumState(ms): AxumState<MockWsState>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    let hdr_pairs: Vec<(String, String)> = headers
        .iter()
        .filter_map(|(k, v)| v.to_str().ok().map(|s| (k.as_str().to_string(), s.to_string())))
        .collect();
    ms.handshake_headers.lock().await.push(hdr_pairs);

    let hs = ms
        .handshake_queue
        .lock()
        .await
        .pop_front()
        .unwrap_or(MockWsHandshake::Accept);

    match hs {
        MockWsHandshake::RejectHttp {
            status,
            headers,
            body,
        } => {
            let mut b = Response::builder()
                .status(StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY));
            for (k, v) in headers {
                b = b.header(k, v);
            }
            b.body(Body::from(body)).unwrap()
        }
        MockWsHandshake::Accept => {
            ms.connections_accepted.fetch_add(1, Ordering::SeqCst);
            ws.on_upgrade(move |socket| run_mock_ws_conn(ms, socket))
                .into_response()
        }
        MockWsHandshake::AcceptWithHeaders { headers: resp_hdrs } => {
            ms.connections_accepted.fetch_add(1, Ordering::SeqCst);
            let mut resp = ws
                .on_upgrade(move |socket| run_mock_ws_conn(ms, socket))
                .into_response();
            for (k, v) in resp_hdrs {
                if let (Ok(hn), Ok(hv)) = (
                    http::HeaderName::try_from(k),
                    http::HeaderValue::try_from(v),
                ) {
                    resp.headers_mut().insert(hn, hv);
                }
            }
            resp
        }
    }
}

async fn run_mock_ws_conn(ms: MockWsState, mut socket: AxumWebSocket) {
    while let Some(Ok(msg)) = socket.recv().await {
        match msg {
            AxumWsMsg::Text(txt) => {
                let parsed: Value = serde_json::from_str(&txt).unwrap_or(Value::Null);
                let ev_t = parsed.get("type").and_then(|v| v.as_str()).unwrap_or("");
                if ev_t == "response.cancel" || ev_t == "response.interrupt" {
                    ms.received_cancels.fetch_add(1, Ordering::SeqCst);
                    continue;
                }
                ms.received_turns.lock().await.push(parsed.clone());

                let turn = {
                    let mut q = ms.turn_queue.lock().await;
                    if let Some(t) = q.pop_front() {
                        t
                    } else {
                        ms.default_turn.lock().await.clone()
                    }
                };

                let req_model = parsed
                    .get("model")
                    .or_else(|| parsed.pointer("/response/model"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("gpt-5.4")
                    .to_string();
                let req_tier = parsed
                    .get("service_tier")
                    .or_else(|| parsed.pointer("/response/service_tier"))
                    .and_then(|v| v.as_str())
                    .map(ToString::to_string);

                match turn {
                    MockWsTurn::Normal {
                        resp_id,
                        delta,
                        input_tokens,
                        output_tokens,
                        delay_before_complete_ms,
                        send_ping,
                        close_after_ms,
                    } => {
                        if send_ping {
                            let _ = socket.send(AxumWsMsg::Ping(b"hi".to_vec().into())).await;
                        }
                        let created = json!({
                            "type": "response.created",
                            "response": {
                                "id": resp_id,
                                "model": req_model,
                                "service_tier": req_tier,
                            }
                        });
                        if socket.send(AxumWsMsg::Text(created.to_string().into())).await.is_err() {
                            return;
                        }
                        let delta_f = json!({
                            "type": "response.output_text.delta",
                            "delta": delta
                        });
                        if socket.send(AxumWsMsg::Text(delta_f.to_string().into())).await.is_err() {
                            return;
                        }
                        if delay_before_complete_ms > 0 {
                            tokio::time::sleep(std::time::Duration::from_millis(
                                delay_before_complete_ms,
                            ))
                            .await;
                        }
                        let completed = json!({
                            "type": "response.completed",
                            "response": {
                                "id": resp_id,
                                "status": "completed",
                                "model": req_model,
                                "service_tier": req_tier,
                                "usage": {
                                    "input_tokens": input_tokens,
                                    "output_tokens": output_tokens,
                                    "input_tokens_details": { "cached_tokens": 50 }
                                }
                            }
                        });
                        if socket
                            .send(AxumWsMsg::Text(completed.to_string().into()))
                            .await
                            .is_err()
                        {
                            return;
                        }
                        if let Some(ms_wait) = close_after_ms {
                            tokio::time::sleep(std::time::Duration::from_millis(ms_wait)).await;
                            let _ = socket.send(AxumWsMsg::Close(None)).await;
                            return;
                        }
                    }
                    MockWsTurn::SilentDropPreOutput => {
                        let created = json!({
                            "type": "response.created",
                            "response": {"id": "resp_pre_drop"}
                        });
                        let _ = socket.send(AxumWsMsg::Text(created.to_string().into())).await;
                        // Drop socket abruptly without Close frame
                        return;
                    }
                    MockWsTurn::SilentDropPostCommit => {
                        let created = json!({
                            "type": "response.created",
                            "response": {"id": "resp_post_drop"}
                        });
                        let _ = socket.send(AxumWsMsg::Text(created.to_string().into())).await;
                        let delta = json!({
                            "type": "response.output_text.delta",
                            "delta": "partial ws text before upstream crash"
                        });
                        let _ = socket.send(AxumWsMsg::Text(delta.to_string().into())).await;
                        return;
                    }
                    MockWsTurn::PreOutputError { frame } => {
                        let _ = socket.send(AxumWsMsg::Text(frame.to_string().into())).await;
                    }
                    MockWsTurn::SlowCancellable { wait_ms } => {
                        let created = json!({
                            "type": "response.created",
                            "response": {"id": "resp_cancel_target"}
                        });
                        let _ = socket.send(AxumWsMsg::Text(created.to_string().into())).await;
                        let delta = json!({
                            "type": "response.output_text.delta",
                            "delta": "working..."
                        });
                        let _ = socket.send(AxumWsMsg::Text(delta.to_string().into())).await;

                        let deadline = tokio::time::Instant::now()
                            + std::time::Duration::from_millis(wait_ms);
                        let mut cancelled = false;
                        while tokio::time::Instant::now() < deadline {
                            let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
                            match tokio::time::timeout(rem, socket.recv()).await {
                                Ok(Some(Ok(AxumWsMsg::Text(ctrl)))) => {
                                    if let Ok(v) = serde_json::from_str::<Value>(&ctrl)
                                        && matches!(
                                            v.get("type").and_then(|x| x.as_str()),
                                            Some("response.cancel" | "response.interrupt")
                                        )
                                    {
                                        ms.received_cancels.fetch_add(1, Ordering::SeqCst);
                                        cancelled = true;
                                        break;
                                    }
                                }
                                Ok(Some(Ok(AxumWsMsg::Ping(p)))) => {
                                    let _ = socket.send(AxumWsMsg::Pong(p)).await;
                                }
                                _ => break,
                            }
                        }
                        if cancelled {
                            let cancel_ev = json!({
                                "type": "response.cancelled",
                                "response": {
                                    "id": "resp_cancel_target",
                                    "status": "cancelled",
                                    "usage": {"input_tokens": 100, "output_tokens": 10}
                                }
                            });
                            let _ = socket
                                .send(AxumWsMsg::Text(cancel_ev.to_string().into()))
                                .await;
                        } else {
                            let done_ev = json!({
                                "type": "response.completed",
                                "response": {
                                    "id": "resp_cancel_target",
                                    "status": "completed",
                                    "usage": {"input_tokens": 100, "output_tokens": 20}
                                }
                            });
                            let _ = socket
                                .send(AxumWsMsg::Text(done_ev.to_string().into()))
                                .await;
                        }
                    }
                    MockWsTurn::PostCommitError { frame } => {
                        let created = json!({
                            "type": "response.created",
                            "response": {"id": "resp_post_err"}
                        });
                        let _ = socket.send(AxumWsMsg::Text(created.to_string().into())).await;
                        let delta = json!({
                            "type": "response.output_text.delta",
                            "delta": "committed before error"
                        });
                        let _ = socket.send(AxumWsMsg::Text(delta.to_string().into())).await;
                        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                        let _ = socket.send(AxumWsMsg::Text(frame.to_string().into())).await;
                    }
                    MockWsTurn::BinaryAndCustomTerminal { terminal_type } => {
                        static CUSTOM_TERM_SEQ: std::sync::atomic::AtomicU64 =
                            std::sync::atomic::AtomicU64::new(1);
                        let term_id = format!(
                            "resp_custom_term_{}",
                            CUSTOM_TERM_SEQ.fetch_add(1, Ordering::Relaxed)
                        );
                        let _ = socket.send(AxumWsMsg::Binary(b"\x01\x02\x03".to_vec().into())).await;
                        let term = json!({
                            "type": terminal_type,
                            "response": {
                                "id": term_id,
                                "usage": {"input_tokens": 200, "output_tokens": 40}
                            }
                        });
                        let _ = socket.send(AxumWsMsg::Text(term.to_string().into())).await;
                    }
                    MockWsTurn::ContentPartAddedAndComplete { resp_id } => {
                        let created = json!({
                            "type": "response.created",
                            "response": {"id": resp_id, "model": req_model}
                        });
                        let _ = socket.send(AxumWsMsg::Text(created.to_string().into())).await;
                        let cp = json!({
                            "type": "response.content_part.added",
                            "part": {"type": "output_text", "text": ""}
                        });
                        let _ = socket.send(AxumWsMsg::Text(cp.to_string().into())).await;
                        let done = json!({
                            "type": "response.completed",
                            "response": {
                                "id": resp_id,
                                "status": "completed",
                                "model": req_model,
                                "usage": {"input_tokens": 120, "output_tokens": 30}
                            }
                        });
                        let _ = socket.send(AxumWsMsg::Text(done.to_string().into())).await;
                    }
                    MockWsTurn::ExplicitClosePreOutput => {
                        let created = json!({
                            "type": "response.created",
                            "response": {"id": "resp_close_pre"}
                        });
                        let _ = socket.send(AxumWsMsg::Text(created.to_string().into())).await;
                        let _ = socket.send(AxumWsMsg::Close(None)).await;
                        return;
                    }
                    MockWsTurn::ExplicitClosePostCommit => {
                        let created = json!({
                            "type": "response.created",
                            "response": {"id": "resp_close_post"}
                        });
                        let _ = socket.send(AxumWsMsg::Text(created.to_string().into())).await;
                        let delta = json!({
                            "type": "response.output_text.delta",
                            "delta": "before explicit close"
                        });
                        let _ = socket.send(AxumWsMsg::Text(delta.to_string().into())).await;
                        let _ = socket.send(AxumWsMsg::Close(None)).await;
                        return;
                    }
                    MockWsTurn::WaitNotifyThenComplete {
                        ready_notify,
                        proceed_notify,
                        resp_id,
                    } => {
                        let created = json!({
                            "type": "response.created",
                            "response": {"id": resp_id, "model": req_model}
                        });
                        let _ = socket.send(AxumWsMsg::Text(created.to_string().into())).await;
                        ready_notify.notify_one();
                        proceed_notify.notified().await;
                        let delta = json!({
                            "type": "response.output_text.delta",
                            "delta": "notified-ok"
                        });
                        if socket.send(AxumWsMsg::Text(delta.to_string().into())).await.is_err() {
                            return;
                        }
                        let done = json!({
                            "type": "response.completed",
                            "response": {
                                "id": resp_id,
                                "status": "completed",
                                "model": req_model,
                                "usage": {"input_tokens": 150, "output_tokens": 25}
                            }
                        });
                        let _ = socket.send(AxumWsMsg::Text(done.to_string().into())).await;
                    }
                    MockWsTurn::BurstAfterNotify {
                        first_sent,
                        burst_notify,
                        burst_done,
                        resp_id,
                    } => {
                        let created = json!({
                            "type": "response.created",
                            "response": {"id": resp_id, "model": req_model}
                        });
                        let _ = socket.send(AxumWsMsg::Text(created.to_string().into())).await;
                        let delta1 = json!({
                            "type": "response.output_text.delta",
                            "delta": "burst-start"
                        });
                        let _ = socket.send(AxumWsMsg::Text(delta1.to_string().into())).await;
                        first_sent.notify_one();
                        burst_notify.notified().await;
                        let big_delta = json!({
                            "type": "response.output_text.delta",
                            "delta": "b".repeat(32 * 1024)
                        })
                        .to_string();
                        for _ in 0..8 {
                            if socket.send(AxumWsMsg::Text(big_delta.clone().into())).await.is_err() {
                                break;
                            }
                            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                        }
                        let done = json!({
                            "type": "response.completed",
                            "response": {
                                "id": resp_id,
                                "status": "completed",
                                "model": req_model,
                                "usage": {"input_tokens": 500, "output_tokens": 90}
                            }
                        });
                        let _ = socket.send(AxumWsMsg::Text(done.to_string().into())).await;
                        burst_done.notify_one();
                    }
                    MockWsTurn::SendFramesThenWait {
                        frames,
                        delay_ms,
                        tail_frames,
                        hold_until,
                    } => {
                        for f in frames {
                            if socket.send(AxumWsMsg::Text(f.to_string().into())).await.is_err() {
                                return;
                            }
                        }
                        if delay_ms > 0 {
                            // MOCK-LATENCY: simulate upstream buffering or slow Hop 1 before tail frame
                            tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                        }
                        for f in tail_frames {
                            if socket.send(AxumWsMsg::Text(f.to_string().into())).await.is_err() {
                                return;
                            }
                        }
                        if let Some(n) = hold_until {
                            n.notified().await;
                        }
                    }
                }
            }
            AxumWsMsg::Ping(p) => {
                let _ = socket.send(AxumWsMsg::Pong(p)).await;
            }
            AxumWsMsg::Close(_) => return,
            _ => {}
        }
    }
}

async fn spawn_mock_ws_upstream(default_turn: MockWsTurn) -> (String, MockWsState) {
    let ms = MockWsState::new(default_turn);
    let router = Router::new()
        .route("/v1/responses", get(mock_ws_handler))
        .with_state(ms.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    (format!("http://{addr}"), ms)
}

fn ws_client() -> wreq::Client {
    wreq::Client::builder().build().unwrap()
}

async fn recv_ws_json_until_terminal(ws: &mut wreq::ws::WebSocket) -> Vec<Value> {
    recv_ws_json_until_terminal_with_timeout(ws, std::time::Duration::from_secs(5)).await
}

async fn recv_ws_json_until_terminal_with_timeout(
    ws: &mut wreq::ws::WebSocket,
    per_frame_timeout: std::time::Duration,
) -> Vec<Value> {
    let mut frames = Vec::new();
    while let Ok(Some(Ok(msg))) = tokio::time::timeout(per_frame_timeout, ws.next()).await {
        match msg {
            WreqWsMsg::Text(t) => {
                let v: Value = serde_json::from_str(&t).unwrap_or(Value::Null);
                let ty = v.get("type").and_then(|x| x.as_str()).unwrap_or("");
                frames.push(v.clone());
                if matches!(
                    ty,
                    "response.completed"
                        | "response.done"
                        | "response.failed"
                        | "response.cancelled"
                        | "response.canceled"
                        | "response.incomplete"
                        | "error"
                ) {
                    break;
                }
            }
            WreqWsMsg::Ping(p) => {
                let _ = ws.send(WreqWsMsg::Pong(p)).await;
            }
            WreqWsMsg::Close(_) => break,
            _ => {}
        }
    }
    frames
}

async fn assert_no_extra_terminal_frame(
    ws: &mut wreq::ws::WebSocket,
    wait: std::time::Duration,
) {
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
                    "Expected NO extra frame after terminal frame, but received type={ty:?} payload={t:?}"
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

// =============================================================================
// Test 1: WS Handshake Gates (Valid Key + Protocol Negotiation, Invalid Key, Bad Client,
//         Codex-CLI-Only 403, Unavailable Pool 426 Upgrade Required)
// =============================================================================

#[tokio::test]
async fn test_ws_handshake_gates_and_protocol_negotiation() {
    let _lock = WS_TEST_MUTEX.lock().await;
    let env = WsTestEnv::setup().await;
    {
        let mut s = (**env.state.settings.load()).clone();
        s.scheduler.weighted_enabled = false;
        env.state.settings.store(Arc::new(s));
    }

    let (up_url, _up_state) = spawn_mock_ws_upstream(MockWsTurn::Normal {
        resp_id: "resp_hs_1".into(),
        delta: "hello".into(),
        input_tokens: 100,
        output_tokens: 20,
        delay_before_complete_ms: 0,
        send_ping: false,
        close_after_ms: None,
    })
    .await;

    let g_ok = env
        .create_group("ws-ok", ModelAllowlist::default(), false, false)
        .await;
    let g_empty = env
        .create_group("ws-empty", ModelAllowlist::default(), false, true)
        .await;
    let g_codex_only = env
        .create_group("ws-codex-only", ModelAllowlist::default(), false, false)
        .await;

    let tid = env
        .create_team("WsHsTeam", "ws-hs-team", &[g_ok, g_empty, g_codex_only])
        .await;
    let uid = env.create_user("wshs@corp.test", tid, 5).await;

    let key_ok = "sk-wshs-ok-1111111111111111111111";
    let key_empty = "sk-wshs-empty-2222222222222222222";
    let key_codex = "sk-wshs-codex-3333333333333333333";

    let kid_ok = env.create_api_key(uid, g_ok, key_ok).await;
    let kid_empty = env.create_api_key(uid, g_empty, key_empty).await;
    let kid_codex = env.create_api_key(uid, g_codex_only, key_codex).await;

    let aid_ok = env
        .create_account(
            "ws-up-ok",
            "apikey",
            json!({"api_key": "sk-up-ws", "base_url": up_url}),
            json!({}),
            1,
            5,
            &[g_ok, g_empty],
        )
        .await;
    let _aid_codex = env
        .create_account(
            "ws-up-codex-oauth",
            "oauth",
            json!({"access_token": "tok-dummy"}),
            json!({"codex_cli_only": true}),
            1,
            5,
            &[g_codex_only],
        )
        .await;

    let client = ws_client();

    // 1. Missing API Key -> 401
    let r_no_key = client
        .websocket(&env.ws_url)
        .header("User-Agent", CODEX_UA)
        .send()
        .await
        .unwrap();
    assert_eq!(r_no_key.status(), StatusCode::UNAUTHORIZED);

    // 2. Invalid API Key -> 401
    let r_bad_key = client
        .websocket(&env.ws_url)
        .header("User-Agent", CODEX_UA)
        .header("Authorization", "Bearer sk-invalid-ws-00000000")
        .send()
        .await
        .unwrap();
    assert_eq!(r_bad_key.status(), StatusCode::UNAUTHORIZED);

    // 3. Disallowed clients (curl, browser, claude-code) -> 403 CLIENT_NOT_ALLOWED
    for ua in ["curl/8.7.1", "Mozilla/5.0 Chrome/130", "claude-code/1.0"] {
        let r = client
            .websocket(&env.ws_url)
            .header("User-Agent", ua)
            .header("Authorization", format!("Bearer {key_ok}"))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::FORBIDDEN, "expected 403 for UA={ua}");
    }

    // 4. Codex-CLI-only OAuth pool rejects OpenAI SDK with 403 CODEX_CLI_ONLY (R2-199/R2-235)
    let r_codex = client
        .websocket(&env.ws_url)
        .header("User-Agent", OPENAI_PY_UA)
        .header("Authorization", format!("Bearer {key_codex}"))
        .send()
        .await
        .unwrap();
    assert_eq!(r_codex.status(), StatusCode::FORBIDDEN);

    // 5. Pool with no eligible WS accounts (`require_oauth_only` with only apikey account) -> 426 Upgrade Required
    let r_426 = client
        .websocket(&env.ws_url)
        .header("User-Agent", CODEX_UA)
        .header("Authorization", format!("Bearer {key_empty}"))
        .send()
        .await
        .unwrap();
    assert_eq!(r_426.status(), StatusCode::UPGRADE_REQUIRED);

    // 6. Valid Key + Codex CLI + Sec-WebSocket-Protocol negotiation -> 101 Switching Protocols + echoed subprotocol (R2-229)
    let r_ok = client
        .websocket(&env.ws_url)
        .header("User-Agent", CODEX_UA)
        .header("Authorization", format!("Bearer {key_ok}"))
        .protocols(["openai-beta.responses.v1"])
        .send()
        .await
        .unwrap();
    assert_eq!(r_ok.status(), StatusCode::SWITCHING_PROTOCOLS);
    assert_eq!(
        r_ok.headers()
            .get(header::SEC_WEBSOCKET_PROTOCOL)
            .and_then(|v| v.to_str().ok()),
        Some("openai-beta.responses.v1"),
        "R2-229: Gateway must echo negotiated Sec-WebSocket-Protocol"
    );
    let ws = r_ok.into_websocket().await.unwrap();
    let _ = ws.close(CloseCode::NORMAL, "done").await;

    env.assert_ws_leases_zero(uid, &[kid_ok, kid_empty, kid_codex], &[aid_ok])
        .await;
    env.shutdown().await;
}

// =============================================================================
// Test 2: Multi-Turn Billing, Model Mapping, Force Tier, Validation Guardrails & Cancel
// =============================================================================

#[tokio::test]
async fn test_ws_multi_turn_billing_model_mapping_tier_and_validation() {
    let _lock = WS_TEST_MUTEX.lock().await;
    let env = WsTestEnv::setup().await;

    let (up_url, up_state) = spawn_mock_ws_upstream(MockWsTurn::Normal {
        resp_id: "resp_ws_turn_1".into(),
        delta: "Turn reply".into(),
        input_tokens: 2000,
        output_tokens: 400,
        delay_before_complete_ms: 0,
        send_ping: true,
        close_after_ms: None,
    })
    .await;

    let gid = env
        .create_group(
            "ws-billing-pool",
            ModelAllowlist {
                enabled: true,
                models: vec!["gpt-5.4".into()],
            },
            true, // force_openai_fast = true (R2-029)
            false,
        )
        .await;
    let tid = env.create_team("WsBillTeam", "ws-bill-team", &[gid]).await;
    let uid = env.create_user("wsbill@corp.test", tid, 5).await;
    let key = "sk-wsbill-key-1111111111111111111";
    let kid = env.create_api_key(uid, gid, key).await;
    let aid = env
        .create_account(
            "ws-bill-acc",
            "apikey",
            json!({
                "api_key": "sk-up-bill",
                "base_url": up_url,
                "model_mapping": { "gpt-5.4": "gpt-5.4-mapped" }
            }),
            json!({}),
            1,
            5,
            &[gid],
        )
        .await;

    let resp = ws_client()
        .websocket(&env.ws_url)
        .header("User-Agent", CODEX_UA)
        .header("Authorization", format!("Bearer {key}"))
        .header("session-id", "ws-multiturn-sess")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::SWITCHING_PROTOCOLS);
    let mut ws = resp.into_websocket().await.unwrap();

    // 1. Validation guardrails (all return structured error frame WITHOUT killing the session) (R2-243)
    // Duplicate top-level key
    ws.send(WreqWsMsg::text(
        r#"{"type":"response.create","model":"gpt-5.4","model":"o3","input":"dup"}"#,
    ))
    .await
    .unwrap();
    let f_dup = recv_ws_json_until_terminal(&mut ws).await;
    assert_eq!(f_dup.last().unwrap()["error"]["code"], "INVALID_JSON");

    // Empty / missing model
    ws.send(WreqWsMsg::text(
        json!({"type": "response.create", "input": "no model"}).to_string(),
    ))
    .await
    .unwrap();
    let f_nomodel = recv_ws_json_until_terminal(&mut ws).await;
    assert_eq!(f_nomodel.last().unwrap()["error"]["code"], "MODEL_REQUIRED");

    // Conflicting top-level `model` and nested `response.model`
    ws.send(WreqWsMsg::text(
        json!({"type": "response.create", "model": "gpt-5.4", "response": {"model": "o3"}})
            .to_string(),
    ))
    .await
    .unwrap();
    let f_conflict = recv_ws_json_until_terminal(&mut ws).await;
    assert_eq!(f_conflict.last().unwrap()["error"]["code"], "CONFLICTING_MODEL");

    // Disallowed model
    ws.send(WreqWsMsg::text(
        json!({"type": "response.create", "model": "o3", "input": "blocked"}).to_string(),
    ))
    .await
    .unwrap();
    let f_disallowed = recv_ws_json_until_terminal(&mut ws).await;
    assert_eq!(f_disallowed.last().unwrap()["error"]["code"], "MODEL_NOT_ALLOWED");

    // NUL byte in model
    ws.send(WreqWsMsg::text(
        json!({"type": "response.create", "model": "gpt-5.4\u{0000}x"}).to_string(),
    ))
    .await
    .unwrap();
    let f_nul = recv_ws_json_until_terminal(&mut ws).await;
    assert_eq!(f_nul.last().unwrap()["error"]["code"], "INVALID_MODEL");

    // Ping/Pong heartbeat on session loop
    ws.send(WreqWsMsg::Ping(b"ping-check".to_vec().into()))
        .await
        .unwrap();
    let pong = tokio::time::timeout(std::time::Duration::from_secs(2), ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(matches!(pong, WreqWsMsg::Pong(_)));

    // 2. Turn 1: nested `response.model` + `reasoning.effort` -> mapped to `gpt-5.4-mapped` & `service_tier="priority"` (F-011, R2-029, R2-236)
    up_state
        .push_turn(MockWsTurn::Normal {
            resp_id: "resp_ws_t1".into(),
            delta: "Hello turn 1".into(),
            input_tokens: 3000,
            output_tokens: 500,
            delay_before_complete_ms: 0,
            send_ping: true,
            close_after_ms: None,
        })
        .await;
    ws.send(WreqWsMsg::text(
        json!({
            "type": "response.create",
            "model": "gpt-5.4",
            "response": {
                "model": "gpt-5.4",
                "reasoning": {"effort": "high"}
            },
            "input": "turn 1 prompt"
        })
        .to_string(),
    ))
    .await
    .unwrap();
    let t1_frames = recv_ws_json_until_terminal(&mut ws).await;
    assert_eq!(t1_frames.last().unwrap()["type"], "response.completed");

    // 3. Turn 2: reuses ctx_pool upstream connection + passes `previous_response_id`
    up_state
        .push_turn(MockWsTurn::Normal {
            resp_id: "resp_ws_t2".into(),
            delta: "Hello turn 2".into(),
            input_tokens: 4000,
            output_tokens: 600,
            delay_before_complete_ms: 0,
            send_ping: false,
            close_after_ms: None,
        })
        .await;
    ws.send(WreqWsMsg::text(
        json!({
            "type": "response.create",
            "model": "gpt-5.4",
            "previous_response_id": "resp_ws_t1",
            "input": "turn 2 prompt"
        })
        .to_string(),
    ))
    .await
    .unwrap();
    let t2_frames = recv_ws_json_until_terminal(&mut ws).await;
    assert_eq!(t2_frames.last().unwrap()["type"], "response.completed");

    // 4. Turn 3: mid-turn pipelined `response.create` rejected with CONCURRENT_TURN_NOT_SUPPORTED (R2-132),
    //    and `response.cancel` forwarded cleanly to upstream!
    up_state
        .push_turn(MockWsTurn::SlowCancellable { wait_ms: 2000 })
        .await;
    ws.send(WreqWsMsg::text(
        json!({"type": "response.create", "model": "gpt-5.4", "input": "slow turn"}).to_string(),
    ))
    .await
    .unwrap();
    // Wait for first semantic delta so turn is actively in-flight
    let mut got_delta = false;
    while let Ok(Some(Ok(WreqWsMsg::Text(t)))) =
        tokio::time::timeout(std::time::Duration::from_secs(2), ws.next()).await
    {
        let v: Value = serde_json::from_str(&t).unwrap_or(Value::Null);
        if v["type"] == "response.output_text.delta" {
            got_delta = true;
            break;
        }
    }
    assert!(got_delta);
    // Pipelined response.create mid-turn -> error frame
    ws.send(WreqWsMsg::text(
        json!({"type": "response.create", "model": "gpt-5.4", "input": "pipelined"}).to_string(),
    ))
    .await
    .unwrap();
    let pipe_err = tokio::time::timeout(std::time::Duration::from_secs(2), ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    if let WreqWsMsg::Text(t) = pipe_err {
        let v: Value = serde_json::from_str(&t).unwrap();
        assert_eq!(v["error"]["code"], "CONCURRENT_TURN_NOT_SUPPORTED");
    } else {
        panic!("expected text error frame for concurrent turn");
    }
    // Send response.cancel -> upstream receives cancel and finishes with response.cancelled
    ws.send(WreqWsMsg::text(json!({"type": "response.cancel"}).to_string()))
        .await
        .unwrap();
    let t3_tail = recv_ws_json_until_terminal(&mut ws).await;
    assert_eq!(t3_tail.last().unwrap()["type"], "response.cancelled");
    assert_eq!(up_state.received_cancels.load(Ordering::SeqCst), 1);

    let _ = ws.close(CloseCode::NORMAL, "done").await;
    env.assert_ws_leases_zero(uid, &[kid], &[aid]).await;
    env.state.batcher.flush_now().await.unwrap();

    // Verify upstream received mapped model + force_tier on BOTH top-level and nested `response`!
    let rec = up_state.received().await;
    assert_eq!(rec.len(), 3);
    assert_eq!(rec[0]["model"], "gpt-5.4-mapped");
    assert_eq!(rec[0]["response"]["model"], "gpt-5.4-mapped");
    assert_eq!(rec[0]["service_tier"], "priority");
    assert_eq!(rec[0]["response"]["service_tier"], "priority");
    // Verify ctx_pool connection reuse across turns!
    assert_eq!(
        up_state.connections_accepted.load(Ordering::SeqCst),
        1,
        "ctx_pool must reuse single upstream WS connection across turns"
    );

    // Verify PG usage_logs recorded all 3 turns with `openai_ws_mode='ctx_pool'` and `service_tier='priority'`
    let rows = sqlx::query(
        "SELECT input_tokens, output_tokens, openai_ws_mode, service_tier, reasoning_effort, actual_cost, first_token_ms FROM usage_logs WHERE user_id = $1 ORDER BY created_at ASC",
    )
    .bind(uid)
    .fetch_all(&env.state.db)
    .await
    .unwrap();
    assert_eq!(rows.len(), 3, "Expected 3 WS turns billed in usage_logs");
    assert_eq!(rows[0].get::<i64, _>("input_tokens"), 2950);
    assert_eq!(
        rows[0].get::<Option<String>, _>("openai_ws_mode").as_deref(),
        Some("ctx_pool")
    );
    assert_eq!(
        rows[0].get::<Option<String>, _>("service_tier").as_deref(),
        Some("priority"),
        "R2-029: WS turn must bill with effective priority tier"
    );
    assert_eq!(
        rows[0].get::<Option<String>, _>("reasoning_effort").as_deref(),
        Some("high")
    );
    assert!(rows[0].get::<Option<i32>, _>("first_token_ms").is_some());
    assert!(rows[0].get::<Decimal, _>("actual_cost") > Decimal::ZERO);
    assert_eq!(rows[1].get::<i64, _>("input_tokens"), 3950);

    env.shutdown().await;
}

// =============================================================================
// Test 3: Core Security Invariant — Per-Turn Re-Authentication on Active WS
//         (a) Revoke API Key, (b) Disable User, (c) Switch Team -> Cross-Pool Unauthorized
// =============================================================================

#[tokio::test]
async fn test_ws_per_turn_reauth_security_invariants() {
    let _lock = WS_TEST_MUTEX.lock().await;
    let env = WsTestEnv::setup().await;

    let (up_url, up_state) = spawn_mock_ws_upstream(MockWsTurn::Normal {
        resp_id: "resp_reauth".into(),
        delta: "ok".into(),
        input_tokens: 100,
        output_tokens: 20,
        delay_before_complete_ms: 0,
        send_ping: false,
        close_after_ms: None,
    })
    .await;

    let gid1 = env
        .create_group("ws-sec-g1", ModelAllowlist::default(), false, false)
        .await;
    let gid2 = env
        .create_group("ws-sec-g2", ModelAllowlist::default(), false, false)
        .await;
    let tid1 = env.create_team("WsSecTeam1", "ws-sec-t1", &[gid1]).await;
    let tid2 = env.create_team("WsSecTeam2", "ws-sec-t2", &[gid2]).await;

    let aid = env
        .create_account(
            "ws-sec-acc",
            "apikey",
            json!({"api_key": "sk-up-sec", "base_url": up_url}),
            json!({}),
            1,
            10,
            &[gid1, gid2],
        )
        .await;

    // Helper: open WS, complete turn 1, execute mutation closure, send turn 2, assert AUTH_REVOKED + disconnect!
    for scenario in ["revoke_key", "disable_user", "switch_team_cross_pool"] {
        let email = format!("sec_{scenario}@corp.test");
        let raw_key = format!("sk-wssec-{scenario}-1234567890");
        let uid = env.create_user(&email, tid1, 5).await;
        let kid = env.create_api_key(uid, gid1, &raw_key).await;

        let resp = ws_client()
            .websocket(&env.ws_url)
            .header("User-Agent", CODEX_UA)
            .header("Authorization", format!("Bearer {raw_key}"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::SWITCHING_PROTOCOLS);
        let mut ws = resp.into_websocket().await.unwrap();

        // Turn 1 succeeds
        let turns_before = up_state.received().await.len();
        ws.send(WreqWsMsg::text(
            json!({"type": "response.create", "model": "gpt-5.4", "input": "turn 1"}).to_string(),
        ))
        .await
        .unwrap();
        let t1 = recv_ws_json_until_terminal(&mut ws).await;
        assert_eq!(
            t1.last().unwrap()["type"],
            "response.completed",
            "{scenario}: turn 1 must succeed"
        );
        assert_eq!(up_state.received().await.len(), turns_before + 1);

        // Apply security revocation between Turn 1 and Turn 2!
        match scenario {
            "revoke_key" => {
                sqlx::query("UPDATE api_keys SET status = 'disabled' WHERE id = $1")
                    .bind(kid)
                    .execute(&env.state.db)
                    .await
                    .unwrap();
                env.state.caches.invalidate_all_auth();
            }
            "disable_user" => {
                sqlx::query("UPDATE users SET status = 'disabled' WHERE id = $1")
                    .bind(uid)
                    .execute(&env.state.db)
                    .await
                    .unwrap();
                env.state.caches.user_status_l1.invalidate(&uid);
                env.state.caches.invalidate_all_auth();
            }
            "switch_team_cross_pool" => {
                // Move user from Team 1 (gid1) to Team 2 (gid2); key still targets gid1 -> cross-pool forbidden!
                sqlx::query("UPDATE team_members SET team_id = $1 WHERE user_id = $2")
                    .bind(tid2)
                    .bind(uid)
                    .execute(&env.state.db)
                    .await
                    .unwrap();
                env.state.caches.invalidate_all_auth();
            }
            _ => unreachable!(),
        }

        // Turn 2 MUST be rejected immediately with AUTH_REVOKED and socket closed — NEVER reaching upstream!
        ws.send(WreqWsMsg::text(
            json!({"type": "response.create", "model": "gpt-5.4", "input": "turn 2 forbidden"})
                .to_string(),
        ))
        .await
        .unwrap();

        let mut saw_auth_revoked = false;
        let mut saw_closed = false;
        for _ in 0..5 {
            match tokio::time::timeout(std::time::Duration::from_secs(3), ws.next()).await {
                Ok(Some(Ok(WreqWsMsg::Text(t)))) => {
                    let v: Value = serde_json::from_str(&t).unwrap_or(Value::Null);
                    if v["error"]["code"] == "AUTH_REVOKED" {
                        saw_auth_revoked = true;
                    }
                }
                Ok(Some(Ok(WreqWsMsg::Close(_)))) | Ok(None) | Ok(Some(Err(_))) => {
                    saw_closed = true;
                    break;
                }
                _ => break,
            }
        }
        assert!(
            saw_auth_revoked,
            "{scenario}: Turn 2 MUST emit AUTH_REVOKED error frame"
        );
        assert!(
            saw_closed,
            "{scenario}: Gateway MUST immediately close WS connection after AUTH_REVOKED"
        );
        assert_eq!(
            up_state.received().await.len(),
            turns_before + 1,
            "{scenario}: Revoked Turn 2 MUST NEVER be dispatched upstream!"
        );

        env.assert_ws_leases_zero(uid, &[kid], &[aid]).await;
    }

    env.shutdown().await;
}

// =============================================================================
// Test 4: Bidirectional Close, Client Drop Drain (R2-034), Upstream EOF/Overload/429/401/
//         Encrypted-Strip Failover & Stale Pool Connection Redial (R2-038, R2-061, F-045)
// =============================================================================

#[tokio::test]
async fn test_ws_bidirectional_close_upstream_faults_and_failover() {
    let _lock = WS_TEST_MUTEX.lock().await;
    let env = WsTestEnv::setup().await;
    {
        let mut s = (**env.state.settings.load()).clone();
        s.scheduler.weighted_enabled = false;
        env.state.settings.store(Arc::new(s));
    }

    let (up1_url, up1) = spawn_mock_ws_upstream(MockWsTurn::Normal {
        resp_id: "resp_up1".into(),
        delta: "From UP1".into(),
        input_tokens: 500,
        output_tokens: 100,
        delay_before_complete_ms: 0,
        send_ping: false,
        close_after_ms: None,
    })
    .await;
    let (up2_url, up2) = spawn_mock_ws_upstream(MockWsTurn::Normal {
        resp_id: "resp_up2".into(),
        delta: "From Backup UP2".into(),
        input_tokens: 500,
        output_tokens: 100,
        delay_before_complete_ms: 0,
        send_ping: false,
        close_after_ms: None,
    })
    .await;

    let gid = env
        .create_group("ws-fault-pool", ModelAllowlist::default(), false, false)
        .await;
    let tid = env.create_team("WsFaultTeam", "ws-fault-team", &[gid]).await;
    let uid = env.create_user("wsfault@corp.test", tid, 10).await;
    let key = "sk-wsfault-key-111111111111111111";
    let kid = env.create_api_key(uid, gid, key).await;

    let aid1 = env
        .create_account(
            "ws-fault-acc1",
            "apikey",
            json!({"api_key": "sk-up-wf1", "base_url": up1_url}),
            json!({}),
            1,
            5,
            &[gid],
        )
        .await;
    let aid2 = env
        .create_account(
            "ws-fault-acc2",
            "apikey",
            json!({"api_key": "sk-up-wf2", "base_url": up2_url}),
            json!({}),
            10,
            5,
            &[gid],
        )
        .await;

    let pin_aid1 = |state: AppState, sid: &str| {
        let sid = sid.to_string();
        async move {
            sqlx::query("UPDATE accounts SET status='active', schedulable=TRUE, error_message=NULL, overload_until=NULL, rate_limit_reset_at=NULL, temp_unschedulable_until=NULL WHERE id=$1")
                .bind(aid1)
                .execute(&state.db)
                .await
                .unwrap();
            state.ewma.reset_account(aid1);
            state.ws_pool.evict_account(aid1);
            state.reload_scheduler_snapshot().await;
            let mut h = axum::http::HeaderMap::new();
            h.insert("session-id", HeaderValue::from_str(&sid).unwrap());
            let sh = apicloud_openai::transform::derive_session_hash(&h, None).unwrap();
            let mut conn = state.redis.manager();
            let _: () = redis::cmd("SET")
                .arg(apicloud_redis::lua::sticky_session_key(gid, &sh))
                .arg(aid1.to_string())
                .arg("EX")
                .arg(300)
                .query_async(&mut conn)
                .await
                .unwrap();
        }
    };

    // --- 4a. R2-038: Upstream Pre-Output Silent EOF -> MUST failover to UP2 cleanly ---
    pin_aid1(env.state.clone(), "ws-pre-eof").await;
    up1.push_turn(MockWsTurn::SilentDropPreOutput).await;
    {
        let mut ws = ws_client()
            .websocket(&env.ws_url)
            .header("User-Agent", CODEX_UA)
            .header("Authorization", format!("Bearer {key}"))
            .header("session-id", "ws-pre-eof")
            .send()
            .await
            .unwrap()
            .into_websocket()
            .await
            .unwrap();
        ws.send(WreqWsMsg::text(
            json!({"type": "response.create", "model": "gpt-5.4", "input": "pre eof"}).to_string(),
        ))
        .await
        .unwrap();
        let frames = recv_ws_json_until_terminal(&mut ws).await;
        assert_eq!(frames.last().unwrap()["type"], "response.completed");
        assert_eq!(
            frames.last().unwrap()["response"]["id"],
            "resp_up2",
            "R2-038: Pre-output silent EOF must failover to UP2"
        );
        let _ = ws.close(CloseCode::NORMAL, "").await;
    }
    env.assert_ws_leases_zero(uid, &[kid], &[aid1, aid2]).await;

    // --- 4b. R2-038: Upstream Post-Commit Silent Drop -> Client receives UPSTREAM_WS_INTERRUPTED (no hang!) ---
    pin_aid1(env.state.clone(), "ws-post-eof").await;
    up1.push_turn(MockWsTurn::SilentDropPostCommit).await;
    {
        let mut ws = ws_client()
            .websocket(&env.ws_url)
            .header("User-Agent", CODEX_UA)
            .header("Authorization", format!("Bearer {key}"))
            .header("session-id", "ws-post-eof")
            .send()
            .await
            .unwrap()
            .into_websocket()
            .await
            .unwrap();
        ws.send(WreqWsMsg::text(
            json!({"type": "response.create", "model": "gpt-5.4", "input": "post eof prompt"}).to_string(),
        ))
        .await
        .unwrap();
        let frames = recv_ws_json_until_terminal(&mut ws).await;
        assert_eq!(
            frames.last().unwrap()["error"]["code"],
            "UPSTREAM_WS_INTERRUPTED",
            "R2-038: Post-commit upstream EOF must notify client instead of hanging: {frames:?}"
        );
        assert_no_extra_terminal_frame(&mut ws, std::time::Duration::from_millis(80)).await;
        let _ = ws.close(CloseCode::NORMAL, "").await;
    }
    env.assert_ws_leases_zero(uid, &[kid], &[aid1, aid2]).await;

    // --- 4c. CapacityShed (`server_is_overloaded`) fails over to UP2 WITHOUT cooling down primary ---
    pin_aid1(env.state.clone(), "ws-pre-ov").await;
    up1.push_turn(MockWsTurn::PreOutputError {
        frame: json!({
            "type": "response.failed",
            "response": {
                "error": {
                    "code": "server_is_overloaded",
                    "message": "Server overloaded",
                    "retry_after": 300
                }
            }
        }),
    })
    .await;
    {
        let mut ws = ws_client()
            .websocket(&env.ws_url)
            .header("User-Agent", CODEX_UA)
            .header("Authorization", format!("Bearer {key}"))
            .header("session-id", "ws-pre-ov")
            .send()
            .await
            .unwrap()
            .into_websocket()
            .await
            .unwrap();
        ws.send(WreqWsMsg::text(
            json!({"type": "response.create", "model": "gpt-5.4", "input": "overload"}).to_string(),
        ))
        .await
        .unwrap();
        let frames = recv_ws_json_until_terminal(&mut ws).await;
        assert_eq!(frames.last().unwrap()["response"]["id"], "resp_up2");
        let _ = ws.close(CloseCode::NORMAL, "").await;
    }
    let ov_until: Option<chrono::DateTime<Utc>> =
        sqlx::query_scalar("SELECT overload_until FROM accounts WHERE id = $1")
            .bind(aid1)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert!(
        ov_until.is_none(),
        "CapacityShed (server_is_overloaded) must NOT set overload_until, got {ov_until:?}"
    );
    env.assert_ws_leases_zero(uid, &[kid], &[aid1, aid2]).await;

    // --- 4d. Pre-output rate limit (`usage_limit_reached`) -> sets rate_limit_reset_at & fails over to UP2 ---
    pin_aid1(env.state.clone(), "ws-pre-rl").await;
    up1.push_turn(MockWsTurn::PreOutputError {
        frame: json!({
            "type": "error",
            "error": {"code": "usage_limit_reached", "message": "Quota hit", "retry_after": 120}
        }),
    })
    .await;
    {
        let mut ws = ws_client()
            .websocket(&env.ws_url)
            .header("User-Agent", CODEX_UA)
            .header("Authorization", format!("Bearer {key}"))
            .header("session-id", "ws-pre-rl")
            .send()
            .await
            .unwrap()
            .into_websocket()
            .await
            .unwrap();
        ws.send(WreqWsMsg::text(
            json!({"type": "response.create", "model": "gpt-5.4", "input": "rl"}).to_string(),
        ))
        .await
        .unwrap();
        let frames = recv_ws_json_until_terminal(&mut ws).await;
        assert_eq!(frames.last().unwrap()["response"]["id"], "resp_up2");
        let _ = ws.close(CloseCode::NORMAL, "").await;
    }
    let rl_until: Option<chrono::DateTime<Utc>> =
        sqlx::query_scalar("SELECT rate_limit_reset_at FROM accounts WHERE id = $1")
            .bind(aid1)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert!(rl_until.is_some());
    env.assert_ws_leases_zero(uid, &[kid], &[aid1, aid2]).await;

    // --- 4e. R2-206: Pre-output `invalid_encrypted_content` self-heals by stripping encrypted_content ---
    pin_aid1(env.state.clone(), "ws-enc-heal").await;
    up1.push_turn(MockWsTurn::PreOutputError {
        frame: json!({
            "type": "error",
            "error": {"code": "invalid_encrypted_content", "message": "invalid_encrypted_content"}
        }),
    })
    .await;
    up1.push_turn(MockWsTurn::Normal {
        resp_id: "resp_up1_healed".into(),
        delta: "Healed".into(),
        input_tokens: 200,
        output_tokens: 40,
        delay_before_complete_ms: 0,
        send_ping: false,
        close_after_ms: None,
    })
    .await;
    {
        let mut ws = ws_client()
            .websocket(&env.ws_url)
            .header("User-Agent", CODEX_UA)
            .header("Authorization", format!("Bearer {key}"))
            .header("session-id", "ws-enc-heal")
            .send()
            .await
            .unwrap()
            .into_websocket()
            .await
            .unwrap();
        ws.send(WreqWsMsg::text(
            json!({
                "type": "response.create",
                "model": "gpt-5.4",
                "input": [
                    {"type": "reasoning", "encrypted_content": "bad_blob", "summary": []},
                    {"type": "message", "role": "user", "content": "hi"}
                ]
            })
            .to_string(),
        ))
        .await
        .unwrap();
        let frames = recv_ws_json_until_terminal(&mut ws).await;
        assert_eq!(frames.last().unwrap()["type"], "response.completed");
        let _ = ws.close(CloseCode::NORMAL, "").await;
    }
    env.assert_ws_leases_zero(uid, &[kid], &[aid1, aid2]).await;

    // --- 4f. R2-061: Upstream WS handshake HTTP 429 & 503 & 401 -> classifies & fails over to UP2 ---
    for (sid, hs_status) in [("ws-hs-429", 429u16), ("ws-hs-503", 503), ("ws-hs-401", 401)] {
        pin_aid1(env.state.clone(), sid).await;
        up1.push_handshake(MockWsHandshake::RejectHttp {
            status: hs_status,
            headers: vec![("retry-after".into(), "60".into())],
            body: format!("handshake {hs_status}"),
        })
        .await;
        let mut ws = ws_client()
            .websocket(&env.ws_url)
            .header("User-Agent", CODEX_UA)
            .header("Authorization", format!("Bearer {key}"))
            .header("session-id", sid)
            .send()
            .await
            .unwrap()
            .into_websocket()
            .await
            .unwrap();
        ws.send(WreqWsMsg::text(
            json!({"type": "response.create", "model": "gpt-5.4", "input": "hs fault"}).to_string(),
        ))
        .await
        .unwrap();
        let frames = recv_ws_json_until_terminal(&mut ws).await;
        assert_eq!(
            frames.last().unwrap()["response"]["id"],
            "resp_up2",
            "R2-061: WS handshake HTTP {hs_status} must failover to UP2"
        );
        let _ = ws.close(CloseCode::NORMAL, "").await;
        env.assert_ws_leases_zero(uid, &[kid], &[aid1, aid2]).await;
    }

    // --- 4g. R2-034: Client abruptly closes WS mid-turn -> gateway drains 15s window & bills actual usage (no $0 bypass!) ---
    pin_aid1(env.state.clone(), "ws-client-drop-bill").await;
    up1.push_turn(MockWsTurn::Normal {
        resp_id: "resp_ws_drained_999".into(),
        delta: "Slow finish".into(),
        input_tokens: 9123,
        output_tokens: 456,
        delay_before_complete_ms: 250,
        send_ping: false,
        close_after_ms: None,
    })
    .await;
    {
        let mut ws = ws_client()
            .websocket(&env.ws_url)
            .header("User-Agent", CODEX_UA)
            .header("Authorization", format!("Bearer {key}"))
            .header("session-id", "ws-client-drop-bill")
            .send()
            .await
            .unwrap()
            .into_websocket()
            .await
            .unwrap();
        let big_input = "x".repeat(8000);
        ws.send(WreqWsMsg::text(
            json!({"type": "response.create", "model": "gpt-5.4", "input": big_input}).to_string(),
        ))
        .await
        .unwrap();
        // MOCK-LATENCY: close immediately before upstream sends response.completed (250ms delay)
        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
        let _ = ws.close(CloseCode::NORMAL, "bye early").await;
    }
    // Poll deterministically until upstream drain finishes and batcher persists real usage (9073+50/456)
    env.assert_ws_leases_zero(uid, &[kid], &[aid1, aid2]).await;
    let mut drop_cost: Option<Decimal> = None;
    for _ in 0..80 {
        env.state.batcher.flush_now().await.unwrap();
        drop_cost = sqlx::query_scalar(
            "SELECT actual_cost FROM usage_logs WHERE input_tokens = 9073 AND cache_read_tokens = 50 AND output_tokens = 456",
        )
        .fetch_optional(&env.state.db)
        .await
        .unwrap();
        if drop_cost.is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert!(
        drop_cost.is_some_and(|c| c > Decimal::ZERO),
        "R2-034: Early WS client close must drain upstream and bill real usage (9073+50/456), got {drop_cost:?}"
    );

    // --- 4h. R2-038: Stale pooled upstream WS connection closed by server -> redials fresh cleanly ---
    pin_aid1(env.state.clone(), "ws-stale-redial").await;
    up1.push_turn(MockWsTurn::Normal {
        resp_id: "resp_stale_1".into(),
        delta: "First".into(),
        input_tokens: 100,
        output_tokens: 10,
        delay_before_complete_ms: 0,
        send_ping: false,
        close_after_ms: Some(40), // closes server side shortly after checkin
    })
    .await;
    up1.push_turn(MockWsTurn::Normal {
        resp_id: "resp_stale_2".into(),
        delta: "Second after redial".into(),
        input_tokens: 100,
        output_tokens: 10,
        delay_before_complete_ms: 0,
        send_ping: false,
        close_after_ms: None,
    })
    .await;
    {
        let mut ws = ws_client()
            .websocket(&env.ws_url)
            .header("User-Agent", CODEX_UA)
            .header("Authorization", format!("Bearer {key}"))
            .header("session-id", "ws-stale-redial")
            .send()
            .await
            .unwrap()
            .into_websocket()
            .await
            .unwrap();
        ws.send(WreqWsMsg::text(
            json!({"type": "response.create", "model": "gpt-5.4", "input": "t1"}).to_string(),
        ))
        .await
        .unwrap();
        let f1 = recv_ws_json_until_terminal(&mut ws).await;
        assert_eq!(f1.last().unwrap()["response"]["id"], "resp_stale_1");

        // MOCK-LATENCY: let upstream close the idle pooled connection (close_after_ms = 40)
        tokio::time::sleep(std::time::Duration::from_millis(120)).await;

        ws.send(WreqWsMsg::text(
            json!({"type": "response.create", "model": "gpt-5.4", "input": "t2"}).to_string(),
        ))
        .await
        .unwrap();
        let f2 = recv_ws_json_until_terminal(&mut ws).await;
        assert_eq!(f2.last().unwrap()["type"], "response.completed");
        let _ = ws.close(CloseCode::NORMAL, "").await;
    }

    env.assert_ws_leases_zero(uid, &[kid], &[aid1, aid2]).await;
    let _ = up2.received().await;

    // Three-table conservation invariant across WS faults, failovers, client drop drain, and stale redial
    env.state.batcher.flush_now().await.unwrap();
    let usage_cnt: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM usage_logs WHERE user_id = $1 AND api_key_id = $2",
    )
    .bind(uid)
    .bind(kid)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    let sla_err_cnt: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM ops_error_logs WHERE user_id = $1 AND count_in_sla = TRUE",
    )
    .bind(uid)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    let non_sla_err_cnt: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM ops_error_logs WHERE user_id = $1 AND count_in_sla = FALSE",
    )
    .bind(uid)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    let (rollup_req, rollup_err): (i64, i64) = sqlx::query_as(
        "SELECT COALESCE(SUM(request_count), 0)::bigint, COALESCE(SUM(error_count), 0)::bigint FROM usage_rollups_hourly WHERE team_id = $1 AND group_id = $2",
    )
    .bind(tid)
    .bind(gid)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert!(usage_cnt >= 9, "expected completed WS turns + drained drop in usage_logs, got {usage_cnt}");
    assert_eq!(
        usage_cnt + sla_err_cnt,
        rollup_req,
        "usage_logs + ops_error_logs(count_in_sla=true) must equal usage_rollups_hourly request_count (usage={usage_cnt}, sla_err={sla_err_cnt}, rollup_req={rollup_req})"
    );
    assert_eq!(sla_err_cnt, rollup_err, "ops_error_logs(count_in_sla=true) must equal usage_rollups_hourly error_count");
    assert!(
        non_sla_err_cnt >= 5,
        "WS pre-output failovers (eof, overload, rl, 429/503/401 handshakes) must record non-SLA ops_error_logs, got {non_sla_err_cnt}"
    );
    env.shutdown().await;
}

// =============================================================================
// Test 5: WS Lease Parameter Order Regression (user_id vs api_key_id), Dual-Layer
//         Concurrency Cap (R2-005), and High-Concurrency 20-Client Chaos Zero-Leak Check
// =============================================================================

#[tokio::test]
async fn test_ws_lease_param_order_concurrency_cap_and_high_concurrency_chaos() {
    let _lock = WS_TEST_MUTEX.lock().await;
    let env = WsTestEnv::setup().await;

    let (up_url, up_state) = spawn_mock_ws_upstream(MockWsTurn::Normal {
        resp_id: "resp_chaos".into(),
        delta: "chaos-ok".into(),
        input_tokens: 150,
        output_tokens: 30,
        delay_before_complete_ms: 15,
        send_ping: false,
        close_after_ms: None,
    })
    .await;

    let gid = env
        .create_group("ws-chaos-pool", ModelAllowlist::default(), false, false)
        .await;
    let tid = env.create_team("WsChaosTeam", "ws-chaos-team", &[gid]).await;

    // Create dummy users/keys first so our target user_id != api_key_id by a wide margin!
    let _spacer_u1 = env.create_user("spacer1@corp.test", tid, 2).await;
    let _spacer_u2 = env.create_user("spacer2@corp.test", tid, 2).await;
    let uid = env.create_user("wslease@corp.test", tid, 2).await; // concurrency_limit = 2

    let key1 = "sk-wslease-k1-1111111111111111111";
    let key2 = "sk-wslease-k2-2222222222222222222";
    let key3 = "sk-wslease-k3-3333333333333333333";
    let kid1 = env.create_api_key(uid, gid, key1).await;
    let kid2 = env.create_api_key(uid, gid, key2).await;
    let kid3 = env.create_api_key(uid, gid, key3).await;
    assert_ne!(uid, kid1, "Test requires distinct user_id and api_key_id");
    assert_ne!(uid, kid2, "Test requires distinct user_id and api_key_id");

    let aid = env
        .create_account(
            "ws-chaos-acc",
            "apikey",
            json!({"api_key": "sk-up-chaos", "base_url": up_url}),
            json!({}),
            1,
            40,
            &[gid],
        )
        .await;

    // Pin ws_ingress_max_conns_multiplier = 1 for this legacy dual-layer cap test so
    // user_concurrency_limit = 2 enforces exact 2-connection ingress cap across keys.
    {
        let mut next = (**env.state.settings.load()).clone();
        next.codex_client.ws_ingress_max_conns_multiplier = 1;
        env.state.settings.store(Arc::new(next));
    }

    // --- 5a. Parameter-order regression: verify (user_id, api_key_id) are NOT swapped in Redis! ---
    let ws1 = ws_client()
        .websocket(&env.ws_url)
        .header("User-Agent", CODEX_UA)
        .header("Authorization", format!("Bearer {key1}"))
        .send()
        .await
        .unwrap();
    assert_eq!(ws1.status(), StatusCode::SWITCHING_PROTOCOLS);
    let ws1 = ws1.into_websocket().await.unwrap();

    {
        let mut conn = env.state.redis.manager();
        let user_card: i64 = redis::cmd("ZCARD")
            .arg(format!("concurrency:ws_ingress:user:{uid}"))
            .query_async(&mut conn)
            .await
            .unwrap();
        let key_card: i64 = redis::cmd("ZCARD")
            .arg(format!("concurrency:ws_ingress:key:{kid1}"))
            .query_async(&mut conn)
            .await
            .unwrap();
        // Swapped keys MUST have 0 cardinality!
        let swapped_user_card: i64 = redis::cmd("ZCARD")
            .arg(format!("concurrency:ws_ingress:user:{kid1}"))
            .query_async(&mut conn)
            .await
            .unwrap();
        let swapped_key_card: i64 = redis::cmd("ZCARD")
            .arg(format!("concurrency:ws_ingress:key:{uid}"))
            .query_async(&mut conn)
            .await
            .unwrap();
        assert_eq!(user_card, 1, "concurrency:ws_ingress:user:{{user_id}} must be 1");
        assert_eq!(key_card, 1, "concurrency:ws_ingress:key:{{api_key_id}} must be 1");
        assert_eq!(swapped_user_card, 0, "(user_id, api_key_id) MUST NOT be swapped!");
        assert_eq!(swapped_key_card, 0, "(user_id, api_key_id) MUST NOT be swapped!");
    }

    // --- 5b. R2-005 Dual-layer WS concurrency cap: user_concurrency_limit = 2 across MULTIPLE API keys! ---
    // Connection 2 using key2 succeeds (total user WS conns = 2)
    let ws2 = ws_client()
        .websocket(&env.ws_url)
        .header("User-Agent", CODEX_UA)
        .header("Authorization", format!("Bearer {key2}"))
        .send()
        .await
        .unwrap();
    assert_eq!(ws2.status(), StatusCode::SWITCHING_PROTOCOLS);
    let ws2 = ws2.into_websocket().await.unwrap();

    // Connection 3 using key3 (different key, SAME user!) MUST be rejected with 429 WS_INGRESS_LIMIT!
    let ws3_rej = ws_client()
        .websocket(&env.ws_url)
        .header("User-Agent", CODEX_UA)
        .header("Authorization", format!("Bearer {key3}"))
        .send()
        .await
        .unwrap();
    assert_eq!(
        ws3_rej.status(),
        StatusCode::TOO_MANY_REQUESTS,
        "R2-005: Multi-key WS connections must NOT bypass user concurrency cap!"
    );

    // Close ws1 -> poll Redis deterministically until user WS ingress ZCARD drops to 1 -> key3 succeeds!
    let _ = ws1.close(CloseCode::NORMAL, "free slot").await;
    let mut freed = false;
    for _ in 0..60 {
        let mut conn = env.state.redis.manager();
        let cur: i64 = redis::cmd("ZCARD")
            .arg(format!("concurrency:ws_ingress:user:{uid}"))
            .query_async(&mut conn)
            .await
            .unwrap();
        if cur == 1 {
            freed = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(freed, "Closing ws1 must release its WS ingress lease");
    let ws3_ok = ws_client()
        .websocket(&env.ws_url)
        .header("User-Agent", CODEX_UA)
        .header("Authorization", format!("Bearer {key3}"))
        .send()
        .await
        .unwrap();
    assert_eq!(ws3_ok.status(), StatusCode::SWITCHING_PROTOCOLS);
    let ws3_ok = ws3_ok.into_websocket().await.unwrap();

    let _ = ws2.close(CloseCode::NORMAL, "").await;
    let _ = ws3_ok.close(CloseCode::NORMAL, "").await;
    env.assert_ws_leases_zero(uid, &[kid1, kid2, kid3], &[aid])
        .await;

    // --- 5c. High-Concurrency 20-Client Chaos Storm: mix of clean 2-turn, mid-turn abrupt drops, & bad frames ---
    let chaos_uid = env.create_user("wsstorm@corp.test", tid, 30).await;
    let chaos_key = "sk-wsstorm-key-999999999999999999";
    let chaos_kid = env.create_api_key(chaos_uid, gid, chaos_key).await;

    let mut handles = Vec::new();
    for i in 0..20usize {
        let url = env.ws_url.clone();
        let auth = format!("Bearer {chaos_key}");
        handles.push(tokio::spawn(async move {
            let cli = ws_client();
            let resp = cli
                .websocket(&url)
                .header("User-Agent", CODEX_UA)
                .header("Authorization", &auth)
                .header("session-id", format!("chaos-sess-{i}"))
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::SWITCHING_PROTOCOLS);
            let mut ws = resp.into_websocket().await.unwrap();

            match i % 4 {
                0 | 1 => {
                    // Two normal turns + graceful close
                    for turn_n in 1..=2 {
                        ws.send(WreqWsMsg::text(
                            json!({
                                "type": "response.create",
                                "model": "gpt-5.4",
                                "input": format!("chaos {i}-{turn_n}")
                            })
                            .to_string(),
                        ))
                        .await
                        .unwrap();
                        let frames = recv_ws_json_until_terminal(&mut ws).await;
                        assert_eq!(frames.last().unwrap()["type"], "response.completed");
                    }
                    let _ = ws.close(CloseCode::NORMAL, "clean").await;
                }
                2 => {
                    // Abrupt mid-turn socket drop without Close frame
                    ws.send(WreqWsMsg::text(
                        json!({
                            "type": "response.create",
                            "model": "gpt-5.4",
                            "input": format!("abrupt drop {i}")
                        })
                        .to_string(),
                    ))
                    .await
                    .unwrap();
                    let _ = tokio::time::timeout(std::time::Duration::from_millis(80), ws.next())
                        .await;
                    drop(ws);
                }
                _ => {
                    // Invalid frame + valid turn + abrupt drop
                    ws.send(WreqWsMsg::text(r#"{"type":"response.create"}"#))
                        .await
                        .unwrap();
                    let err_f = recv_ws_json_until_terminal(&mut ws).await;
                    assert_eq!(err_f.last().unwrap()["error"]["code"], "MODEL_REQUIRED");

                    ws.send(WreqWsMsg::text(
                        json!({"type": "response.create", "model": "gpt-5.4", "input": "recover"})
                            .to_string(),
                    ))
                    .await
                    .unwrap();
                    let ok_f = recv_ws_json_until_terminal(&mut ws).await;
                    assert_eq!(ok_f.last().unwrap()["type"], "response.completed");
                    drop(ws);
                }
            }
        }));
    }

    for h in handles {
        h.await.unwrap();
    }

    // Assert STRICT ZERO across all Redis leases & slots (with deterministic polling), then verify billed turns!
    env.assert_ws_leases_zero(chaos_uid, &[chaos_kid], &[aid])
        .await;
    let mut billed_turns = 0i64;
    for _ in 0..80 {
        env.state.batcher.flush_now().await.unwrap();
        billed_turns =
            sqlx::query_scalar("SELECT COUNT(*)::bigint FROM usage_logs WHERE user_id = $1")
                .bind(chaos_uid)
                .fetch_one(&env.state.db)
                .await
                .unwrap();
        if billed_turns >= 25 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert!(
        billed_turns >= 25,
        "Expected >=25 chaos turns billed (10*2 + 5 + 5 drained), got {billed_turns}"
    );
    assert!(up_state.received().await.len() >= 25);

    env.shutdown().await;
}

// =============================================================================
// Test 6: WS Post-Commit Faults, Handshake Error Matrix, OAuth Dead-Proxy Header Path,
//         Binary/Custom Terminal Frames & Full Pool Exhaustion (`UPSTREAM_WS_ERROR`)
// =============================================================================

#[tokio::test]
async fn test_ws_post_commit_faults_handshake_variants_and_exhaustion() {
    let _lock = WS_TEST_MUTEX.lock().await;
    let env = WsTestEnv::setup().await;
    {
        let mut s = (**env.state.settings.load()).clone();
        s.scheduler.weighted_enabled = false;
        env.state.settings.store(Arc::new(s));
    }

    let (up1_url, up1) = spawn_mock_ws_upstream(MockWsTurn::Normal {
        resp_id: "resp_ws6_1".into(),
        delta: "UP1".into(),
        input_tokens: 200,
        output_tokens: 40,
        delay_before_complete_ms: 0,
        send_ping: false,
        close_after_ms: None,
    })
    .await;
    let (up2_url, up2) = spawn_mock_ws_upstream(MockWsTurn::Normal {
        resp_id: "resp_ws6_2".into(),
        delta: "UP2 Backup".into(),
        input_tokens: 200,
        output_tokens: 40,
        delay_before_complete_ms: 0,
        send_ping: false,
        close_after_ms: None,
    })
    .await;

    let gid = env
        .create_group("ws-post-fault-pool", ModelAllowlist::default(), false, false)
        .await;
    let tid = env.create_team("WsPostTeam", "ws-post-team", &[gid]).await;
    let uid = env.create_user("wspost@corp.test", tid, 10).await;
    let key = "sk-wspost-key-1111111111111111111";
    let kid = env.create_api_key(uid, gid, key).await;

    let aid1 = env
        .create_account(
            "ws6-acc1",
            "apikey",
            json!({"api_key": "sk-up-w6-1", "base_url": up1_url}),
            json!({}),
            1,
            5,
            &[gid],
        )
        .await;
    let aid2 = env
        .create_account(
            "ws6-acc2",
            "apikey",
            json!({"api_key": "sk-up-w6-2", "base_url": up2_url}),
            json!({}),
            10,
            5,
            &[gid],
        )
        .await;

    let pin_aid = |state: AppState, sid: &str, target_aid: i64| {
        let sid = sid.to_string();
        async move {
            sqlx::query("UPDATE accounts SET status='active', schedulable=TRUE, error_message=NULL, overload_until=NULL, rate_limit_reset_at=NULL, temp_unschedulable_until=NULL WHERE id=$1")
                .bind(target_aid)
                .execute(&state.db)
                .await
                .unwrap();
            state.ewma.reset_account(target_aid);
            state.ws_pool.evict_account(target_aid);
            state.reload_scheduler_snapshot().await;
            let mut h = axum::http::HeaderMap::new();
            h.insert("session-id", HeaderValue::from_str(&sid).unwrap());
            let sh = apicloud_openai::transform::derive_session_hash(&h, None).unwrap();
            let mut conn = state.redis.manager();
            let _: () = redis::cmd("SET")
                .arg(apicloud_redis::lua::sticky_session_key(gid, &sh))
                .arg(target_aid.to_string())
                .arg("EX")
                .arg(300)
                .query_async(&mut conn)
                .await
                .unwrap();
        }
    };

    // 1. Post-commit `server_is_overloaded` & `usage_limit_reached` (covers L3747-L3794)
    for (sid, err_code) in [
        ("ws-post-ov", "server_is_overloaded"),
        ("ws-post-rl", "usage_limit_reached"),
    ] {
        pin_aid(env.state.clone(), sid, aid1).await;
        up1.push_turn(MockWsTurn::PostCommitError {
            frame: json!({
                "type": "response.failed",
                "response": {
                    "error": {
                        "code": err_code,
                        "message": "post commit failure",
                        "retry_after": 90
                    }
                }
            }),
        })
        .await;
        let mut ws = ws_client()
            .websocket(&env.ws_url)
            .header("User-Agent", CODEX_UA)
            .header("Authorization", format!("Bearer {key}"))
            .header("session-id", sid)
            .send()
            .await
            .unwrap()
            .into_websocket()
            .await
            .unwrap();
        ws.send(WreqWsMsg::text(
            json!({"type": "response.create", "model": "gpt-5.4", "input": sid}).to_string(),
        ))
        .await
        .unwrap();
        let frames = recv_ws_json_until_terminal(&mut ws).await;
        assert_eq!(frames.last().unwrap()["type"], "response.failed");
        assert_no_extra_terminal_frame(&mut ws, std::time::Duration::from_millis(80)).await;
        let _ = ws.close(CloseCode::NORMAL, "").await;
        env.assert_ws_leases_zero(uid, &[kid], &[aid1, aid2]).await;
    }

    // 2. Non-`response.create` text frame ignored + Binary upstream frame ignored + `response.incomplete` & `response.done`
    pin_aid(env.state.clone(), "ws-term-variants", aid1).await;
    up1.push_turn(MockWsTurn::BinaryAndCustomTerminal {
        terminal_type: "response.incomplete".into(),
    })
    .await;
    up1.push_turn(MockWsTurn::BinaryAndCustomTerminal {
        terminal_type: "response.done".into(),
    })
    .await;
    {
        let mut ws = ws_client()
            .websocket(&env.ws_url)
            .header("User-Agent", CODEX_UA)
            .header("Authorization", format!("Bearer {key}"))
            .header("session-id", "ws-term-variants")
            .send()
            .await
            .unwrap()
            .into_websocket()
            .await
            .unwrap();
        // Ignored event type
        ws.send(WreqWsMsg::text(json!({"type": "client.noop"}).to_string()))
            .await
            .unwrap();

        ws.send(WreqWsMsg::text(
            json!({"type": "response.create", "model": "gpt-5.4", "input": "incomplete"}).to_string(),
        ))
        .await
        .unwrap();
        let f1 = recv_ws_json_until_terminal(&mut ws).await;
        assert_eq!(f1.last().unwrap()["type"], "response.incomplete");

        ws.send(WreqWsMsg::text(
            json!({"type": "response.create", "model": "gpt-5.4", "input": "done"}).to_string(),
        ))
        .await
        .unwrap();
        let f2 = recv_ws_json_until_terminal(&mut ws).await;
        assert_eq!(f2.last().unwrap()["type"], "response.done");
        let _ = ws.close(CloseCode::NORMAL, "").await;
    }
    env.assert_ws_leases_zero(uid, &[kid], &[aid1, aid2]).await;

    // 3. Handshake HTTP 400 (ClientOrPolicyError -> zero account penalty, returns UPSTREAM_WS_ERROR) (L3105-L3120)
    pin_aid(env.state.clone(), "ws-hs-400", aid1).await;
    up1.push_handshake(MockWsHandshake::RejectHttp {
        status: 400,
        headers: vec![("content-type".into(), "application/json".into())],
        body: r#"{"error":{"message":"bad handshake header"}}"#.into(),
    })
    .await;
    {
        let mut ws = ws_client()
            .websocket(&env.ws_url)
            .header("User-Agent", CODEX_UA)
            .header("Authorization", format!("Bearer {key}"))
            .header("session-id", "ws-hs-400")
            .send()
            .await
            .unwrap()
            .into_websocket()
            .await
            .unwrap();
        ws.send(WreqWsMsg::text(
            json!({"type": "response.create", "model": "gpt-5.4", "input": "hs 400"}).to_string(),
        ))
        .await
        .unwrap();
        let frames = recv_ws_json_until_terminal(&mut ws).await;
        assert_eq!(
            frames.last().unwrap()["error"]["code"],
            "UPSTREAM_WS_ERROR",
            "unexpected frames: {frames:?}"
        );
        let _ = ws.close(CloseCode::NORMAL, "").await;
    }
    // Verify aid1 was NOT penalized by 400 handshake error
    let (st400, ov400): (String, Option<chrono::DateTime<Utc>>) =
        sqlx::query_as("SELECT status, overload_until FROM accounts WHERE id = $1")
            .bind(aid1)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(st400, "active");
    assert!(ov400.is_none());

    // 4. Handshake HTTP 403 HTML CF, 403 IP rejected, and 401 account_deactivated -> classify & failover to UP2
    for (sid, status, ct, body) in [
        (
            "ws-hs-cf403",
            403u16,
            "text/html",
            "<!DOCTYPE html><html>Just a moment</html>",
        ),
        (
            "ws-hs-ip403",
            403,
            "application/json",
            r#"{"error":{"code":"unsupported_country_region_territory","message":"Your IP is not authorized"}}"#,
        ),
        (
            "ws-hs-deact",
            401,
            "application/json",
            r#"{"error":{"code":"account_deactivated","message":"Account deactivated"}}"#,
        ),
    ] {
        pin_aid(env.state.clone(), sid, aid1).await;
        up1.push_handshake(MockWsHandshake::RejectHttp {
            status,
            headers: vec![("content-type".into(), ct.into())],
            body: body.into(),
        })
        .await;
        let mut ws = ws_client()
            .websocket(&env.ws_url)
            .header("User-Agent", CODEX_UA)
            .header("Authorization", format!("Bearer {key}"))
            .header("session-id", sid)
            .send()
            .await
            .unwrap()
            .into_websocket()
            .await
            .unwrap();
        ws.send(WreqWsMsg::text(
            json!({"type": "response.create", "model": "gpt-5.4", "input": sid}).to_string(),
        ))
        .await
        .unwrap();
        let frames = recv_ws_json_until_terminal(&mut ws).await;
        assert_eq!(
            frames.last().unwrap()["response"]["id"],
            "resp_ws6_2",
            "WS handshake {sid} must failover to UP2"
        );
        let _ = ws.close(CloseCode::NORMAL, "").await;
    }

    // 5. All candidate accounts fail -> exhaustion returns UPSTREAM_WS_ERROR (L3896-L3935)
    pin_aid(env.state.clone(), "ws-all-fail", aid1).await;
    up1.push_handshake(MockWsHandshake::RejectHttp {
        status: 503,
        headers: vec![],
        body: "down 1".into(),
    })
    .await;
    up2.push_handshake(MockWsHandshake::RejectHttp {
        status: 503,
        headers: vec![],
        body: "down 2".into(),
    })
    .await;
    {
        let mut ws = ws_client()
            .websocket(&env.ws_url)
            .header("User-Agent", CODEX_UA)
            .header("Authorization", format!("Bearer {key}"))
            .header("session-id", "ws-all-fail")
            .send()
            .await
            .unwrap()
            .into_websocket()
            .await
            .unwrap();
        ws.send(WreqWsMsg::text(
            json!({"type": "response.create", "model": "gpt-5.4", "input": "all down"}).to_string(),
        ))
        .await
        .unwrap();
        let frames = recv_ws_json_until_terminal(&mut ws).await;
        assert_eq!(
            frames.last().unwrap()["error"]["code"],
            "UPSTREAM_WS_ERROR",
            "unexpected frames: {frames:?}"
        );
        let _ = ws.close(CloseCode::NORMAL, "").await;
    }
    // Restore aid2
    sqlx::query("UPDATE accounts SET overload_until = NULL WHERE id = $1")
        .bind(aid2)
        .execute(&env.state.db)
        .await
        .unwrap();
    env.state.ewma.reset_account(aid2);
    env.state.reload_scheduler_snapshot().await;

    // 6. OAuth WS account with dead local proxy (zero external network!) + invalid base_url apikey account:
    //    exercises OAuth WS header/fingerprint/turn-state/responses-lite preparation (L2850-L2962, L3216-L3233)
    //    and fails over cleanly to healthy UP2!
    let dead_port = {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        l.local_addr().unwrap().port() as i32
    };
    let dead_px_id: i64 = sqlx::query_scalar(
        "INSERT INTO proxies (name, protocol, host, port, status, fallback_mode) VALUES ('ws-dead-px', 'http', '127.0.0.1', $1, 'active', 'none') RETURNING id",
    )
    .bind(dead_port)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    let aid_oauth_ws: i64 = sqlx::query_scalar(
        "INSERT INTO accounts (name, auth_type, status, credentials_encrypted, extra, proxy_id, priority, concurrency, schedulable) VALUES ('ws-oauth-deadpx', 'oauth', 'active', $1, $2, $3, 1, 5, TRUE) RETURNING id",
    )
    .bind(
        encrypt_secret(
            env.state.aes_key_ref(),
            &json!({"access_token": "tok-ws-oauth", "chatgpt_account_id": "acct_ws_1"}).to_string(),
        )
        .unwrap(),
    )
    .bind(json!({
        "codex_fingerprint_mode": "converged",
        "codex_fingerprint_seed": "12345678-1234-4123-8123-123456789abc"
    }))
    .bind(dead_px_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    sqlx::query("INSERT INTO account_groups (account_id, group_id) VALUES ($1, $2)")
        .bind(aid_oauth_ws)
        .bind(gid)
        .execute(&env.state.db)
        .await
        .unwrap();

    // Seed turn-state provenance owned by aid_oauth_ws so that branch is exercised too
    {
        let mut h = axum::http::HeaderMap::new();
        h.insert("session-id", HeaderValue::from_static("ws-oauth-hdrs"));
        let sh = apicloud_openai::transform::derive_session_hash(&h, None).unwrap();
        env.state
            .caches
            .turn_state_provenance
            .insert((kid, sh.clone()), aid_oauth_ws);
        let mut conn = env.state.redis.manager();
        let _: () = redis::cmd("SET")
            .arg(apicloud_redis::lua::sticky_session_key(gid, &sh))
            .arg(aid_oauth_ws.to_string())
            .arg("EX")
            .arg(300)
            .query_async(&mut conn)
            .await
            .unwrap();
    }
    env.state.reload_scheduler_snapshot().await;

    {
        let mut ws = ws_client()
            .websocket(&env.ws_url)
            .header("User-Agent", CODEX_UA)
            .header("Authorization", format!("Bearer {key}"))
            .header("session-id", "ws-oauth-hdrs")
            .header("conversation_id", "conv_ws_1")
            .header("x-responses-lite", "1")
            .header("x-codex-turn-state", "ts_oauth_ws")
            .send()
            .await
            .unwrap()
            .into_websocket()
            .await
            .unwrap();
        ws.send(WreqWsMsg::text(
            json!({"type": "response.create", "model": "gpt-5.4", "response": {"model": "gpt-5.4"}, "input": "oauth ws failover"}).to_string(),
        ))
        .await
        .unwrap();
        let frames = recv_ws_json_until_terminal(&mut ws).await;
        assert_eq!(
            frames.last().unwrap()["response"]["id"],
            "resp_ws6_2",
            "OAuth dead-proxy WS dial failure must failover to healthy UP2: {frames:?}"
        );
        let _ = ws.close(CloseCode::NORMAL, "").await;
    }

    // 7. Invalid `base_url` (`ftp://...`) & missing `api_key` apikey accounts skipped cleanly -> failover to UP2
    let aid_bad_url = env
        .create_account(
            "ws-bad-url",
            "apikey",
            json!({"api_key": "sk-bad", "base_url": "ftp://invalid.scheme"}),
            json!({}),
            1,
            5,
            &[gid],
        )
        .await;
    pin_aid(env.state.clone(), "ws-bad-url-sess", aid_bad_url).await;
    {
        let mut ws = ws_client()
            .websocket(&env.ws_url)
            .header("User-Agent", CODEX_UA)
            .header("Authorization", format!("Bearer {key}"))
            .header("session-id", "ws-bad-url-sess")
            .send()
            .await
            .unwrap()
            .into_websocket()
            .await
            .unwrap();
        ws.send(WreqWsMsg::text(
            json!({"type": "response.create", "model": "gpt-5.4", "input": "bad url skip"}).to_string(),
        ))
        .await
        .unwrap();
        let frames = recv_ws_json_until_terminal(&mut ws).await;
        assert_eq!(frames.last().unwrap()["response"]["id"], "resp_ws6_2");
        let _ = ws.close(CloseCode::NORMAL, "").await;
    }

    // 8. WS frame BodyMemoryBudget exceeded (`BODY_BUDGET_EXCEEDED`, L2629-L2635) +
    //    WS Admission rejected on $0 quota user (`ADMISSION_REJECTED`, L2782-L2788)
    {
        let _drain_budget = env
            .state
            .body_budget
            .try_acquire(32 * 1024 * 1024 - 16)
            .unwrap();
        let mut ws = ws_client()
            .websocket(&env.ws_url)
            .header("User-Agent", CODEX_UA)
            .header("Authorization", format!("Bearer {key}"))
            .send()
            .await
            .unwrap()
            .into_websocket()
            .await
            .unwrap();
        ws.send(WreqWsMsg::text(
            json!({"type": "response.create", "model": "gpt-5.4", "input": "exceeds budget"})
                .to_string(),
        ))
        .await
        .unwrap();
        let f_bud = recv_ws_json_until_terminal(&mut ws).await;
        assert_eq!(f_bud.last().unwrap()["error"]["code"], "BODY_BUDGET_EXCEEDED");
        let _ = ws.close(CloseCode::NORMAL, "").await;
    }

    let zero_uid: i64 = sqlx::query_scalar(
        "INSERT INTO users (email, username, password_hash, role, status, quota_limit_7d, concurrency_limit) VALUES ('wszero@corp.test', 'wszero', 'dummy', 'member', 'active', 0.0, 5) RETURNING id",
    )
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    sqlx::query("INSERT INTO team_members (team_id, user_id, team_role, join_status) VALUES ($1, $2, 'member', 'active')")
        .bind(tid)
        .bind(zero_uid)
        .execute(&env.state.db)
        .await
        .unwrap();
    let zero_key = "sk-wszero-key-0000000000000000000";
    let zero_kid = env.create_api_key(zero_uid, gid, zero_key).await;
    {
        let mut ws = ws_client()
            .websocket(&env.ws_url)
            .header("User-Agent", CODEX_UA)
            .header("Authorization", format!("Bearer {zero_key}"))
            .send()
            .await
            .unwrap()
            .into_websocket()
            .await
            .unwrap();
        ws.send(WreqWsMsg::text(
            json!({"type": "response.create", "model": "gpt-5.4", "input": "blocked quota"}).to_string(),
        ))
        .await
        .unwrap();
        let f_adm = recv_ws_json_until_terminal(&mut ws).await;
        assert_eq!(f_adm.last().unwrap()["error"]["code"], "ADMISSION_REJECTED");
        let _ = ws.close(CloseCode::NORMAL, "").await;
    }
    env.assert_ws_leases_zero(zero_uid, &[zero_kid], &[aid1, aid2, aid_oauth_ws, aid_bad_url])
        .await;

    env.assert_ws_leases_zero(uid, &[kid], &[aid1, aid2, aid_oauth_ws, aid_bad_url])
        .await;
    env.shutdown().await;
}

/// Minimal local mock OAuth token HTTP server for deterministic WS 401 refresh testing.
#[derive(Clone)]
struct MockOAuthTokenState {
    queue: Arc<Mutex<VecDeque<(u16, String)>>>,
    hits: Arc<AtomicUsize>,
}

async fn spawn_mock_oauth_token_server() -> (String, MockOAuthTokenState) {
    let st = MockOAuthTokenState {
        queue: Arc::new(Mutex::new(VecDeque::new())),
        hits: Arc::new(AtomicUsize::new(0)),
    };
    let router = Router::new()
        .fallback(any(|AxumState(ms): AxumState<MockOAuthTokenState>| async move {
            ms.hits.fetch_add(1, Ordering::SeqCst);
            let (status, body) = ms.queue.lock().await.pop_front().unwrap_or((
                200,
                json!({
                    "access_token": "ws-tok-default",
                    "refresh_token": "ws-rt-default",
                    "expires_in": 3600
                })
                .to_string(),
            ));
            Response::builder()
                .status(StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body))
                .unwrap()
        }))
        .with_state(st.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    (format!("http://{addr}/oauth/token"), st)
}

fn find_header<'a>(hdrs: &'a [(String, String)], name: &str) -> Option<&'a str> {
    hdrs.iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

// =============================================================================
// Test 7 (Round 2): OAuth WS Full Path — Converged Fingerprint, x-responses-lite,
//                   Ultrafast Tier, Missing-Creds/Codex-Gate Skips, & 401 Refresh Matrix
// =============================================================================

#[tokio::test]
async fn test_ws_oauth_fingerprint_lite_and_401_refresh_matrix() {
    let _lock = WS_TEST_MUTEX.lock().await;

    let (up_oauth_http, mock_oauth_ws) = spawn_mock_ws_upstream(MockWsTurn::Normal {
        resp_id: "resp_ws_oauth_ok".into(),
        delta: "OAuthWsOk".into(),
        input_tokens: 400,
        output_tokens: 60,
        delay_before_complete_ms: 0,
        send_ping: false,
        close_after_ms: None,
    })
    .await;
    let ws_oauth_url = format!("{}/v1/responses", up_oauth_http.replacen("http://", "ws://", 1));
    let (tok_url, mock_tok) = spawn_mock_oauth_token_server().await;

    let env = WsTestEnv::setup_with_overrides(TestUpstreamOverrides {
        codex_ws_url: Some(ws_oauth_url),
        oauth_token_url: Some(tok_url),
        ..Default::default()
    })
    .await;
    {
        let mut s = (**env.state.settings.load()).clone();
        s.scheduler.weighted_enabled = false;
        env.state.settings.store(Arc::new(s));
    }

    let gid = env
        .create_group_ext("ws-oauth-ultra", ModelAllowlist::default(), false, true, false)
        .await;
    let tid = env.create_team("WsOAuthTeam", "ws-oauth-team", &[gid]).await;
    let uid = env.create_user("wsoauth@corp.test", tid, 10).await;
    let key = "sk-ws-oauth-r2-11111111111111111";
    let kid = env.create_api_key(uid, gid, key).await;

    // Missing access_token OAuth (L2858-2859) + missing api_key apikey (L2870-2871) skipped cleanly
    let aid_empty_oauth = env
        .create_account(
            "ws-oauth-empty",
            "oauth",
            json!({"access_token": "  "}),
            json!({}),
            1,
            5,
            &[gid],
        )
        .await;
    let aid_empty_ak = env
        .create_account(
            "ws-ak-empty",
            "apikey",
            json!({"api_key": "", "base_url": up_oauth_http}),
            json!({}),
            2,
            5,
            &[gid],
        )
        .await;
    let aid1 = env
        .create_account(
            "ws-oauth-1",
            "oauth",
            json!({
                "access_token": "ws-tok-1",
                "refresh_token": "ws-rt-1",
                "chatgpt_account_id": "org-ws-oauth-1"
            }),
            json!({
                "codex_fingerprint_mode": "full",
                "codex_fingerprint_seed": "44444444-5555-4666-8777-888888888888"
            }),
            3,
            5,
            &[gid],
        )
        .await;
    let aid2 = env
        .create_account(
            "ws-oauth-2",
            "oauth",
            json!({
                "access_token": "ws-tok-2",
                "refresh_token": "ws-rt-2",
                "chatgpt_account_id": "org-ws-oauth-2"
            }),
            json!({}),
            10,
            5,
            &[gid],
        )
        .await;

    let reset_ws_o1 = |db: sqlx::PgPool, st: AppState, tok: &'static str| async move {
        let enc = encrypt_secret(
            st.aes_key_ref(),
            &json!({
                "access_token": tok,
                "refresh_token": "ws-rt-1",
                "chatgpt_account_id": "org-ws-oauth-1"
            })
            .to_string(),
        )
        .unwrap();
        sqlx::query(
            "UPDATE accounts SET status = 'active', schedulable = TRUE, credentials_encrypted = $2, rate_limit_reset_at = NULL, overload_until = NULL, temp_unschedulable_until = NULL, error_message = NULL WHERE id = $1",
        )
        .bind(aid1)
        .bind(enc)
        .execute(&db)
        .await
        .unwrap();
        st.ws_pool.evict_all();
        st.ewma.reset_account(aid1);
        st.reload_scheduler_snapshot().await;
    };

    // 7a. OAuth WS happy path with x-responses-lite + converged fingerprint + force_openai_ultrafast
    //     on BOTH top-level and nested `response` payloads (covers L3218-3231 + L2858/L2870 skips)
    {
        let mut ws = ws_client()
            .websocket(&env.ws_url)
            .header("User-Agent", CODEX_UA)
            .header("Authorization", format!("Bearer {key}"))
            .header("x-responses-lite", "1")
            .send()
            .await
            .unwrap()
            .into_websocket()
            .await
            .unwrap();

        // Turn 1: nested `response` object
        ws.send(WreqWsMsg::text(
            json!({
                "type": "response.create",
                "response": {"model": "gpt-5.4", "input": "nested oauth ws"}
            })
            .to_string(),
        ))
        .await
        .unwrap();
        let f1 = recv_ws_json_until_terminal(&mut ws).await;
        assert_eq!(f1.last().unwrap()["response"]["id"], "resp_ws_oauth_ok");

        // Turn 2: top-level `model` (no nested `response` object)
        ws.send(WreqWsMsg::text(
            json!({
                "type": "response.create",
                "model": "gpt-5.4",
                "input": "top-level oauth ws"
            })
            .to_string(),
        ))
        .await
        .unwrap();
        let f2 = recv_ws_json_until_terminal(&mut ws).await;
        assert_eq!(f2.last().unwrap()["response"]["id"], "resp_ws_oauth_ok");
        let _ = ws.close(CloseCode::NORMAL, "").await;

        let hs_all = mock_oauth_ws.recorded_handshakes().await;
        let hs = hs_all.last().unwrap();
        assert_eq!(find_header(hs, "authorization"), Some("Bearer ws-tok-1"));
        assert_eq!(find_header(hs, "chatgpt-account-id"), Some("org-ws-oauth-1"));
        assert_eq!(find_header(hs, "openai-beta"), Some("responses_websockets=2026-02-06"));

        let turns = mock_oauth_ws.received().await;
        assert_eq!(turns[0]["response"]["service_tier"], "ultrafast");
        assert_eq!(turns[0]["response"]["parallel_tool_calls"], false);
        assert!(turns[0]["response"]["client_metadata"].is_object());
        assert_eq!(turns[1]["service_tier"], "ultrafast");
        assert_eq!(turns[1]["parallel_tool_calls"], false);
        assert!(turns[1]["client_metadata"].is_object());
    }

    // Disable empty-cred accounts so subsequent refresh tests target aid1 directly
    sqlx::query("UPDATE accounts SET schedulable = FALSE WHERE id IN ($1, $2)")
        .bind(aid_empty_oauth)
        .bind(aid_empty_ak)
        .execute(&env.state.db)
        .await
        .unwrap();
    env.state.reload_scheduler_snapshot().await;

    // 7b. WS OAuth 401 -> Refreshed -> same account retries handshake with fresh token (L3015-3025)
    {
        reset_ws_o1(env.state.db.clone(), env.state.clone(), "ws-tok-expired").await;
        mock_oauth_ws
            .push_handshake(MockWsHandshake::RejectHttp {
                status: 401,
                headers: vec![("content-type".into(), "application/json".into())],
                body: r#"{"error":{"message":"invalid_token expired"}}"#.into(),
            })
            .await;
        mock_oauth_ws.push_handshake(MockWsHandshake::Accept).await;
        mock_tok.queue.lock().await.push_back((
            200,
            json!({
                "access_token": "ws-tok-refreshed-ok",
                "refresh_token": "ws-rt-refreshed-ok",
                "expires_in": 3600
            })
            .to_string(),
        ));

        let mut ws = ws_client()
            .websocket(&env.ws_url)
            .header("User-Agent", CODEX_UA)
            .header("Authorization", format!("Bearer {key}"))
            .send()
            .await
            .unwrap()
            .into_websocket()
            .await
            .unwrap();
        ws.send(WreqWsMsg::text(
            json!({"type": "response.create", "model": "gpt-5.4", "input": "ws 401 refresh"}).to_string(),
        ))
        .await
        .unwrap();
        let frames = recv_ws_json_until_terminal(&mut ws).await;
        assert_eq!(frames.last().unwrap()["response"]["id"], "resp_ws_oauth_ok");
        let _ = ws.close(CloseCode::NORMAL, "").await;

        let hs_all = mock_oauth_ws.recorded_handshakes().await;
        assert_eq!(
            find_header(hs_all.last().unwrap(), "authorization"),
            Some("Bearer ws-tok-refreshed-ok")
        );
    }

    // 7c. WS OAuth 401 -> Transient 503 -> temp_unschedulable + failover to aid2 (L3040-3046)
    {
        reset_ws_o1(env.state.db.clone(), env.state.clone(), "ws-tok-trans").await;
        mock_oauth_ws
            .push_handshake(MockWsHandshake::RejectHttp {
                status: 401,
                headers: vec![("content-type".into(), "application/json".into())],
                body: r#"{"error":{"message":"token expired"}}"#.into(),
            })
            .await;
        mock_oauth_ws.push_handshake(MockWsHandshake::Accept).await;
        mock_tok
            .queue
            .lock()
            .await
            .push_back((503, r#"{"error":"temporarily_unavailable"}"#.into()));

        let mut ws = ws_client()
            .websocket(&env.ws_url)
            .header("User-Agent", CODEX_UA)
            .header("Authorization", format!("Bearer {key}"))
            .send()
            .await
            .unwrap()
            .into_websocket()
            .await
            .unwrap();
        ws.send(WreqWsMsg::text(
            json!({"type": "response.create", "model": "gpt-5.4", "input": "ws 401 transient"})
                .to_string(),
        ))
        .await
        .unwrap();
        let frames = recv_ws_json_until_terminal(&mut ws).await;
        assert_eq!(frames.last().unwrap()["response"]["id"], "resp_ws_oauth_ok");
        let _ = ws.close(CloseCode::NORMAL, "").await;

        let (st_s, temp_u): (String, Option<chrono::DateTime<Utc>>) =
            sqlx::query_as("SELECT status, temp_unschedulable_until FROM accounts WHERE id = $1")
                .bind(aid1)
                .fetch_one(&env.state.db)
                .await
                .unwrap();
        assert_eq!(st_s, "active");
        assert!(temp_u.is_some());
    }

    // 7d. WS OAuth 401 -> PermanentlyRejected (invalid_grant) -> status='error' + failover (L3028-3035)
    {
        reset_ws_o1(env.state.db.clone(), env.state.clone(), "ws-tok-perm").await;
        mock_oauth_ws
            .push_handshake(MockWsHandshake::RejectHttp {
                status: 401,
                headers: vec![("content-type".into(), "application/json".into())],
                body: r#"{"error":{"message":"token expired"}}"#.into(),
            })
            .await;
        mock_oauth_ws.push_handshake(MockWsHandshake::Accept).await;
        mock_tok
            .queue
            .lock()
            .await
            .push_back((400, r#"{"error":"invalid_grant"}"#.into()));

        let mut ws = ws_client()
            .websocket(&env.ws_url)
            .header("User-Agent", CODEX_UA)
            .header("Authorization", format!("Bearer {key}"))
            .send()
            .await
            .unwrap()
            .into_websocket()
            .await
            .unwrap();
        ws.send(WreqWsMsg::text(
            json!({"type": "response.create", "model": "gpt-5.4", "input": "ws 401 perm"}).to_string(),
        ))
        .await
        .unwrap();
        let frames = recv_ws_json_until_terminal(&mut ws).await;
        assert_eq!(frames.last().unwrap()["response"]["id"], "resp_ws_oauth_ok");
        let _ = ws.close(CloseCode::NORMAL, "").await;

        let st_s: String = sqlx::query_scalar("SELECT status FROM accounts WHERE id = $1")
            .bind(aid1)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
        assert_eq!(st_s, "error");
    }

    // 7e. WS OAuth 401 -> refreshes ONCE -> second 401 hits `ws_refreshed` guard -> else branch L3059-3064
    //     marks status='error' (no infinite refresh loop) and fails over to aid2!
    {
        reset_ws_o1(env.state.db.clone(), env.state.clone(), "ws-tok-double-401").await;
        let tok_hits_before = mock_tok.hits.load(Ordering::SeqCst);
        mock_oauth_ws
            .push_handshake(MockWsHandshake::RejectHttp {
                status: 401,
                headers: vec![("content-type".into(), "application/json".into())],
                body: r#"{"error":{"message":"first 401"}}"#.into(),
            })
            .await;
        mock_oauth_ws
            .push_handshake(MockWsHandshake::RejectHttp {
                status: 401,
                headers: vec![("content-type".into(), "application/json".into())],
                body: r#"{"error":{"message":"still 401 after refresh"}}"#.into(),
            })
            .await;
        mock_oauth_ws.push_handshake(MockWsHandshake::Accept).await;
        mock_tok.queue.lock().await.push_back((
            200,
            json!({
                "access_token": "ws-tok-still-bad",
                "refresh_token": "ws-rt-still-bad",
                "expires_in": 3600
            })
            .to_string(),
        ));

        let mut ws = ws_client()
            .websocket(&env.ws_url)
            .header("User-Agent", CODEX_UA)
            .header("Authorization", format!("Bearer {key}"))
            .send()
            .await
            .unwrap()
            .into_websocket()
            .await
            .unwrap();
        ws.send(WreqWsMsg::text(
            json!({"type": "response.create", "model": "gpt-5.4", "input": "ws double 401"})
                .to_string(),
        ))
        .await
        .unwrap();
        let frames = recv_ws_json_until_terminal(&mut ws).await;
        assert_eq!(frames.last().unwrap()["response"]["id"], "resp_ws_oauth_ok");
        let _ = ws.close(CloseCode::NORMAL, "").await;
        assert_eq!(
            mock_tok.hits.load(Ordering::SeqCst),
            tok_hits_before + 1,
            "WS OAuth refresh must run at most once per account per turn"
        );
        let st_s: String = sqlx::query_scalar("SELECT status FROM accounts WHERE id = $1")
            .bind(aid1)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
        assert_eq!(st_s, "error");

        // Enforce codex_cli_only globally -> OpenAI SDK WS upgrade is rejected with 403 at handshake
        {
            let mut s = (**env.state.settings.load()).clone();
            s.codex_client.enforce_codex_cli_only = true;
            env.state.settings.store(Arc::new(s));
        }
        let sdk_resp = ws_client()
            .websocket(&env.ws_url)
            .header("User-Agent", OPENAI_PY_UA)
            .header("Authorization", format!("Bearer {key}"))
            .send()
            .await
            .unwrap();
        assert_eq!(sdk_resp.status().as_u16(), 403);
    }

    env.assert_ws_leases_zero(uid, &[kid], &[aid_empty_oauth, aid_empty_ak, aid1, aid2])
        .await;
    env.shutdown().await;
}

// =============================================================================
// Test 8 (Round 2): WS Mid-Turn Ping->Pong, content_part.added, model_at_capacity/slow_down,
//                   Explicit Upstream Close (Pre/Post Commit), Reused Stale Pool Redial, & Shutdown
// =============================================================================

#[tokio::test]
async fn test_ws_midturn_ping_explicit_close_capacity_content_part_reused_redial_and_shutdown() {
    let _lock = WS_TEST_MUTEX.lock().await;

    let (up1_http, mock1) = spawn_mock_ws_upstream(MockWsTurn::Normal {
        resp_id: "resp_ws8_up1".into(),
        delta: "Up1Ok".into(),
        input_tokens: 200,
        output_tokens: 40,
        delay_before_complete_ms: 0,
        send_ping: false,
        close_after_ms: None,
    })
    .await;
    let (up2_http, _mock2) = spawn_mock_ws_upstream(MockWsTurn::Normal {
        resp_id: "resp_ws8_up2".into(),
        delta: "Up2BackupOk".into(),
        input_tokens: 200,
        output_tokens: 40,
        delay_before_complete_ms: 0,
        send_ping: false,
        close_after_ms: None,
    })
    .await;

    let env = WsTestEnv::setup().await;
    {
        let mut s = (**env.state.settings.load()).clone();
        s.scheduler.weighted_enabled = false;
        env.state.settings.store(Arc::new(s));
    }

    let gid = env
        .create_group("ws8-chaos-pool", ModelAllowlist::default(), false, false)
        .await;
    let tid = env.create_team("Ws8Team", "ws8-team", &[gid]).await;
    let uid = env.create_user("ws8@corp.test", tid, 10).await;
    let key = "sk-ws8-r2-2222222222222222222222";
    let kid = env.create_api_key(uid, gid, key).await;

    let aid1 = env
        .create_account(
            "ws8-up1",
            "apikey",
            json!({"api_key": "sk-up1", "base_url": up1_http}),
            json!({}),
            1,
            5,
            &[gid],
        )
        .await;
    let aid2 = env
        .create_account(
            "ws8-up2",
            "apikey",
            json!({"api_key": "sk-up2", "base_url": up2_http}),
            json!({}),
            10,
            5,
            &[gid],
        )
        .await;

    let reset_up1 = |db: sqlx::PgPool, st: AppState| async move {
        sqlx::query(
            "UPDATE accounts SET status = 'active', schedulable = TRUE, overload_until = NULL, rate_limit_reset_at = NULL, temp_unschedulable_until = NULL WHERE id = $1",
        )
        .bind(aid1)
        .execute(&db)
        .await
        .unwrap();
        st.ws_pool.evict_all();
        st.ewma.reset_account(aid1);
        st.reload_scheduler_snapshot().await;
    };

    // 8a. Mid-turn Client Ping -> receives Pong (L3423-3427) + `response.content_part.added` (L3554-3555)
    {
        let ready = Arc::new(Notify::new());
        let proceed = Arc::new(Notify::new());
        mock1
            .push_turn(MockWsTurn::WaitNotifyThenComplete {
                ready_notify: ready.clone(),
                proceed_notify: proceed.clone(),
                resp_id: "resp_ws8_ping".into(),
            })
            .await;
        mock1
            .push_turn(MockWsTurn::ContentPartAddedAndComplete {
                resp_id: "resp_ws8_cp".into(),
            })
            .await;

        let mut ws = ws_client()
            .websocket(&env.ws_url)
            .header("User-Agent", CODEX_UA)
            .header("Authorization", format!("Bearer {key}"))
            .send()
            .await
            .unwrap()
            .into_websocket()
            .await
            .unwrap();

        ws.send(WreqWsMsg::text(
            json!({"type": "response.create", "model": "gpt-5.4", "input": "ping mid turn"}).to_string(),
        ))
        .await
        .unwrap();

        tokio::time::timeout(std::time::Duration::from_secs(5), ready.notified())
            .await
            .expect("upstream must reach active turn");

        // Send Ping while gateway is actively inside the turn select! loop -> must receive Pong
        ws.send(WreqWsMsg::ping(b"midturn-ping".to_vec()))
            .await
            .unwrap();
        let got_pong = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while let Some(Ok(msg)) = ws.next().await {
                if let WreqWsMsg::Pong(payload) = msg {
                    return payload.as_ref() == b"midturn-ping";
                }
            }
            false
        })
        .await
        .unwrap();
        assert!(got_pong, "Gateway must reply Pong to mid-turn client Ping");

        proceed.notify_one();
        let f_ping = recv_ws_json_until_terminal(&mut ws).await;
        assert_eq!(f_ping.last().unwrap()["response"]["id"], "resp_ws8_ping");

        // Turn 2: `response.content_part.added` commits semantic output
        ws.send(WreqWsMsg::text(
            json!({"type": "response.create", "model": "gpt-5.4", "input": "content part added"})
                .to_string(),
        ))
        .await
        .unwrap();
        let f_cp = recv_ws_json_until_terminal(&mut ws).await;
        assert!(
            f_cp.iter()
                .any(|v| v.get("type").and_then(|t| t.as_str()) == Some("response.content_part.added"))
        );
        assert_eq!(f_cp.last().unwrap()["response"]["id"], "resp_ws8_cp");
        let _ = ws.close(CloseCode::NORMAL, "").await;
    }

    // 8b. `response.failed` with `code = "model_at_capacity"`, `"slow_down"`, and message `"at capacity"` (L3535-3553) -> failover to UP2
    for (cap_code, cap_msg) in [
        ("model_at_capacity", "temporary capacity pressure"),
        ("slow_down", "please slow down"),
        ("server_error", "upstream cluster is currently at capacity"),
    ] {
        reset_up1(env.state.db.clone(), env.state.clone()).await;
        mock1
            .push_turn(MockWsTurn::PreOutputError {
                frame: json!({
                    "type": "response.failed",
                    "response": {
                        "error": {
                            "code": cap_code,
                            "message": cap_msg
                        }
                    }
                }),
            })
            .await;

        let mut ws = ws_client()
            .websocket(&env.ws_url)
            .header("User-Agent", CODEX_UA)
            .header("Authorization", format!("Bearer {key}"))
            .send()
            .await
            .unwrap()
            .into_websocket()
            .await
            .unwrap();
        ws.send(WreqWsMsg::text(
            json!({"type": "response.create", "model": "gpt-5.4", "input": format!("err {cap_code}")})
                .to_string(),
        ))
        .await
        .unwrap();
        let frames = recv_ws_json_until_terminal(&mut ws).await;
        assert_eq!(
            frames.last().unwrap()["response"]["id"],
            "resp_ws8_up2",
            "WS error '{cap_code}' must trigger overload failover to UP2: {frames:?}"
        );
        let _ = ws.close(CloseCode::NORMAL, "").await;
    }

    // 8c. Upstream explicit Close pre-output (failover to UP2) & post-commit (error frame + partial settle)
    {
        reset_up1(env.state.db.clone(), env.state.clone()).await;
        mock1.push_turn(MockWsTurn::ExplicitClosePreOutput).await;

        let mut ws = ws_client()
            .websocket(&env.ws_url)
            .header("User-Agent", CODEX_UA)
            .header("Authorization", format!("Bearer {key}"))
            .send()
            .await
            .unwrap()
            .into_websocket()
            .await
            .unwrap();
        ws.send(WreqWsMsg::text(
            json!({"type": "response.create", "model": "gpt-5.4", "input": "explicit close pre"})
                .to_string(),
        ))
        .await
        .unwrap();
        let f_pre = recv_ws_json_until_terminal(&mut ws).await;
        assert_eq!(f_pre.last().unwrap()["response"]["id"], "resp_ws8_up2");
        let _ = ws.close(CloseCode::NORMAL, "").await;

        reset_up1(env.state.db.clone(), env.state.clone()).await;
        mock1.push_turn(MockWsTurn::ExplicitClosePostCommit).await;

        let mut ws2 = ws_client()
            .websocket(&env.ws_url)
            .header("User-Agent", CODEX_UA)
            .header("Authorization", format!("Bearer {key}"))
            .send()
            .await
            .unwrap()
            .into_websocket()
            .await
            .unwrap();
        ws2.send(WreqWsMsg::text(
            json!({"type": "response.create", "model": "gpt-5.4", "input": "explicit close post"})
                .to_string(),
        ))
        .await
        .unwrap();
        let f_post = recv_ws_json_until_terminal(&mut ws2).await;
        assert_eq!(f_post.last().unwrap()["type"], "error");
        assert_no_extra_terminal_frame(&mut ws2, std::time::Duration::from_millis(80)).await;
        let _ = ws2.close(CloseCode::NORMAL, "").await;
    }

    // 8d. Reused pooled upstream WS socket dies while idle -> Turn 2 hits stale pool redial (L3249-3270)
    {
        reset_up1(env.state.db.clone(), env.state.clone()).await;
        let conns_before = mock1.connections_accepted.load(Ordering::SeqCst);
        mock1
            .push_turn(MockWsTurn::Normal {
                resp_id: "resp_ws8_stale1".into(),
                delta: "Stale1".into(),
                input_tokens: 100,
                output_tokens: 20,
                delay_before_complete_ms: 0,
                send_ping: false,
                close_after_ms: Some(15),
            })
            .await;
        mock1
            .push_turn(MockWsTurn::Normal {
                resp_id: "resp_ws8_redial2".into(),
                delta: "Redial2".into(),
                input_tokens: 100,
                output_tokens: 20,
                delay_before_complete_ms: 0,
                send_ping: false,
                close_after_ms: None,
            })
            .await;

        let mut ws = ws_client()
            .websocket(&env.ws_url)
            .header("User-Agent", CODEX_UA)
            .header("Authorization", format!("Bearer {key}"))
            .send()
            .await
            .unwrap()
            .into_websocket()
            .await
            .unwrap();
        ws.send(WreqWsMsg::text(
            json!({"type": "response.create", "model": "gpt-5.4", "input": "turn1 populate pool"})
                .to_string(),
        ))
        .await
        .unwrap();
        let f1 = recv_ws_json_until_terminal(&mut ws).await;
        assert_eq!(f1.last().unwrap()["response"]["id"], "resp_ws8_stale1");

        // MOCK-LATENCY: wait briefly for upstream to close the pooled idle socket before Turn 2 checks it out
        tokio::time::sleep(std::time::Duration::from_millis(60)).await;

        ws.send(WreqWsMsg::text(
            json!({"type": "response.create", "model": "gpt-5.4", "input": "turn2 stale redial"})
                .to_string(),
        ))
        .await
        .unwrap();
        let f2 = recv_ws_json_until_terminal(&mut ws).await;
        assert_eq!(
            f2.last().unwrap()["response"]["id"],
            "resp_ws8_redial2",
            "Stale pooled WS connection must transparently redial fresh: {f2:?}"
        );
        assert!(
            mock1.connections_accepted.load(Ordering::SeqCst) >= conns_before + 2,
            "Fresh redial must open a second upstream WS connection"
        );
        let _ = ws.close(CloseCode::NORMAL, "").await;
    }

    // 8d-2. Abrupt client WS drop (without Close frame) mid-turn while upstream bursts frames ->
    //       exercises `send_client_ws_bounded` failure (L3611-3613) + upstream drain + usage billing!
    {
        reset_up1(env.state.db.clone(), env.state.clone()).await;
        let first_sent = Arc::new(Notify::new());
        let burst_go = Arc::new(Notify::new());
        let burst_done = Arc::new(Notify::new());
        mock1
            .push_turn(MockWsTurn::BurstAfterNotify {
                first_sent: first_sent.clone(),
                burst_notify: burst_go.clone(),
                burst_done: burst_done.clone(),
                resp_id: "resp_ws8_abrupt_drop".into(),
            })
            .await;

        let mut ws_drop = ws_client()
            .websocket(&env.ws_url)
            .header("User-Agent", CODEX_UA)
            .header("Authorization", format!("Bearer {key}"))
            .send()
            .await
            .unwrap()
            .into_websocket()
            .await
            .unwrap();
        ws_drop
            .send(WreqWsMsg::text(
                json!({"type": "response.create", "model": "gpt-5.4", "input": "abrupt drop burst"})
                    .to_string(),
            ))
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), first_sent.notified())
            .await
            .unwrap();
        // Read first delta then abruptly drop WS socket without Close handshake
        let got_delta = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while let Some(Ok(WreqWsMsg::Text(t))) = ws_drop.next().await {
                if t.as_str().contains("burst-start") {
                    return true;
                }
            }
            false
        })
        .await
        .unwrap();
        assert!(got_delta);
        drop(ws_drop);

        burst_go.notify_one();
        tokio::time::timeout(std::time::Duration::from_secs(5), burst_done.notified())
            .await
            .unwrap();
        env.assert_ws_leases_zero(uid, &[kid], &[aid1, aid2]).await;
    }

    // 8d-3. Exhaust all 4 failover attempts with `last_ws_err == None` (4 pre-output closes) ->
    //       hits L3912-3918 default `UPSTREAM_WS_ERROR`!
    {
        let (close_up_http, _close_mock) =
            spawn_mock_ws_upstream(MockWsTurn::ExplicitClosePreOutput).await;
        let g_exh = env
            .create_group("ws8-exh-4", ModelAllowlist::default(), false, false)
            .await;
        sqlx::query("INSERT INTO team_groups (team_id, group_id) VALUES ($1, $2)")
            .bind(tid)
            .bind(g_exh)
            .execute(&env.state.db)
            .await
            .unwrap();
        let k_exh = "sk-ws8-exh4-44444444444444444444";
        let kid_exh = env.create_api_key(uid, g_exh, k_exh).await;
        let mut exh_aids = Vec::new();
        for i in 1..=4 {
            let a = env
                .create_account(
                    &format!("ws8-exh-{i}"),
                    "apikey",
                    json!({"api_key": format!("sk-exh-{i}"), "base_url": close_up_http}),
                    json!({}),
                    i,
                    5,
                    &[g_exh],
                )
                .await;
            exh_aids.push(a);
        }

        let mut ws_exh = ws_client()
            .websocket(&env.ws_url)
            .header("User-Agent", CODEX_UA)
            .header("Authorization", format!("Bearer {k_exh}"))
            .send()
            .await
            .unwrap()
            .into_websocket()
            .await
            .unwrap();
        ws_exh
            .send(WreqWsMsg::text(
                json!({"type": "response.create", "model": "gpt-5.4", "input": "exhaust 4 pre-output closes"})
                    .to_string(),
            ))
            .await
            .unwrap();
        let f_exh = recv_ws_json_until_terminal(&mut ws_exh).await;
        assert_eq!(f_exh.last().unwrap()["error"]["code"], "UPSTREAM_WS_ERROR");
        let _ = ws_exh.close(CloseCode::NORMAL, "").await;
        env.assert_ws_leases_zero(uid, &[kid_exh], &exh_aids).await;
    }

    // 8d-4. WS first-output timeout (10s clamped minimum) triggers overload failover to UP2 (L3398-3407)
    {
        reset_up1(env.state.db.clone(), env.state.clone()).await;
        {
            let mut s = (**env.state.settings.load()).clone();
            s.codex_client.first_output_timeout_seconds = 10;
            env.state.settings.store(Arc::new(s));
        }
        let hang_ready = Arc::new(Notify::new());
        let hang_release = Arc::new(Notify::new());
        mock1
            .push_turn(MockWsTurn::WaitNotifyThenComplete {
                ready_notify: hang_ready.clone(),
                proceed_notify: hang_release.clone(),
                resp_id: "resp_ws8_hang".into(),
            })
            .await;

        let mut ws_to = ws_client()
            .websocket(&env.ws_url)
            .header("User-Agent", CODEX_UA)
            .header("Authorization", format!("Bearer {key}"))
            .send()
            .await
            .unwrap()
            .into_websocket()
            .await
            .unwrap();
        ws_to
            .send(WreqWsMsg::text(
                json!({"type": "response.create", "model": "gpt-5.4", "input": "ws first output timeout"})
                    .to_string(),
            ))
            .await
            .unwrap();
        let f_to = recv_ws_json_until_terminal_with_timeout(
            &mut ws_to,
            std::time::Duration::from_secs(20),
        )
        .await;
        assert_eq!(
            f_to.last().unwrap()["response"]["id"],
            "resp_ws8_up2",
            "WS first-output timeout must failover to UP2: {f_to:?}"
        );
        hang_release.notify_one();
        let _ = ws_to.close(CloseCode::NORMAL, "").await;
        let ov: Option<chrono::DateTime<Utc>> =
            sqlx::query_scalar("SELECT overload_until FROM accounts WHERE id = $1")
                .bind(aid1)
                .fetch_one(&env.state.db)
                .await
                .unwrap();
        assert!(
            ov.is_none(),
            "Single WS first-output timeout must NOT set overload_until"
        );
        let tu: Option<chrono::DateTime<Utc>> =
            sqlx::query_scalar("SELECT temp_unschedulable_until FROM accounts WHERE id = $1")
                .bind(aid1)
                .fetch_one(&env.state.db)
                .await
                .unwrap();
        assert!(
            tu.is_none(),
            "Single WS first-output timeout must NOT set temp_unschedulable_until (requires 3x/10m)"
        );
    }

    env.assert_ws_leases_zero(uid, &[kid], &[aid1, aid2]).await;
    env.shutdown().await;

    // 8e. Server `shutdown_token.cancelled()` cleanly closes BOTH an active-turn WS (L3353-3356)
    //     AND an idle WS session (L2604-2605), freeing all Redis leases!
    let ready_sd = Arc::new(Notify::new());
    let proceed_sd = Arc::new(Notify::new());
    let (sd_up_http, _sd_mock) = spawn_mock_ws_upstream(MockWsTurn::WaitNotifyThenComplete {
        ready_notify: ready_sd.clone(),
        proceed_notify: proceed_sd.clone(),
        resp_id: "resp_ws8_sd".into(),
    })
    .await;

    let env_sd = WsTestEnv::setup().await;
    let g_sd = env_sd
        .create_group("ws8-sd-pool", ModelAllowlist::default(), false, false)
        .await;
    let tid_sd = env_sd.create_team("WsSdTeam", "ws-sd-team", &[g_sd]).await;
    let uid_sd = env_sd.create_user("wssd@corp.test", tid_sd, 10).await;
    let k_sd = "sk-ws8-sd-3333333333333333333333";
    let kid_sd = env_sd.create_api_key(uid_sd, g_sd, k_sd).await;
    let aid_sd = env_sd
        .create_account(
            "ws8-sd-acc",
            "apikey",
            json!({"api_key": "sk-sd", "base_url": sd_up_http}),
            json!({}),
            1,
            5,
            &[g_sd],
        )
        .await;

    let mut ws_idle = ws_client()
        .websocket(&env_sd.ws_url)
        .header("User-Agent", CODEX_UA)
        .header("Authorization", format!("Bearer {k_sd}"))
        .send()
        .await
        .unwrap()
        .into_websocket()
        .await
        .unwrap();
    let mut ws_sd = ws_client()
        .websocket(&env_sd.ws_url)
        .header("User-Agent", CODEX_UA)
        .header("Authorization", format!("Bearer {k_sd}"))
        .send()
        .await
        .unwrap()
        .into_websocket()
        .await
        .unwrap();
    ws_sd
        .send(WreqWsMsg::text(
            json!({"type": "response.create", "model": "gpt-5.4", "input": "active turn shutdown"})
                .to_string(),
        ))
        .await
        .unwrap();

    tokio::time::timeout(std::time::Duration::from_secs(5), ready_sd.notified())
        .await
        .expect("upstream must receive active turn");

    env_sd.state.shutdown_token.cancel();
    let (active_closed, idle_closed) = tokio::join!(
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                match ws_sd.next().await {
                    Some(Ok(WreqWsMsg::Close(_))) | None | Some(Err(_)) => return true,
                    Some(Ok(_)) => continue,
                }
            }
        }),
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                match ws_idle.next().await {
                    Some(Ok(WreqWsMsg::Close(_))) | None | Some(Err(_)) => return true,
                    Some(Ok(_)) => continue,
                }
            }
        })
    );
    assert!(active_closed.unwrap(), "Shutdown during active WS turn must close client promptly");
    assert!(idle_closed.unwrap(), "Shutdown on idle WS session must send Close promptly");
    proceed_sd.notify_one();

    env_sd
        .assert_ws_leases_zero(uid_sd, &[kid_sd], &[aid_sd])
        .await;
    env_sd.shutdown().await;
}

#[tokio::test]
async fn test_ws_conn_limit_zero_penalty_retry_and_codex_headers() {
    let _lock = WS_TEST_MUTEX.lock().await;
    let (up_http, mock) = spawn_mock_ws_upstream(MockWsTurn::Normal {
        resp_id: "resp_ws_conn_retry_ok".into(),
        delta: "conn retry ok".into(),
        input_tokens: 20,
        output_tokens: 10,
        delay_before_complete_ms: 0,
        send_ping: false,
        close_after_ms: None,
    })
    .await;
    let ws_url = format!("{}/v1/responses", up_http.replacen("http://", "ws://", 1));

    let env = WsTestEnv::setup_with_overrides(TestUpstreamOverrides {
        codex_ws_url: Some(ws_url),
        ..Default::default()
    })
    .await;
    let g = env
        .create_group("ws-conn-limit-pool", ModelAllowlist::default(), false, true)
        .await;
    let tid = env.create_team("WsClTeam", "ws-cl-team", &[g]).await;
    let uid = env.create_user("wscl@corp.test", tid, 10).await;
    let key = "sk-ws-conn-limit-1111111111111111";
    let kid = env.create_api_key(uid, g, key).await;
    let aid = env
        .create_account(
            "ws-cl-oauth-1",
            "oauth",
            json!({
                "access_token": "tok-ws-cl",
                "refresh_token": "rt-ws-cl",
                "chatgpt_account_id": "org-ws-cl"
            }),
            json!({}),
            1,
            5,
            &[g],
        )
        .await;

    // First turn returns websocket_connection_limit_reached; single transparent retry hits the SAME account
    mock.push_turn(MockWsTurn::PreOutputError {
        frame: json!({
            "type": "error",
            "error": {
                "code": "websocket_connection_limit_reached",
                "message": "Too many concurrent WebSocket connections"
            }
        }),
    })
    .await;

    let mut ws = ws_client()
        .websocket(&env.ws_url)
        .header("User-Agent", CODEX_UA)
        .header("Authorization", format!("Bearer {key}"))
        .header("x-client-request-id", "creq-1")
        .header("x-responsesapi-include-timing-metrics", "true")
        .header("traceparent", "00-11111111111111111111111111111111-2222222222222222-01")
        .header("tracestate", "vendor=val")
        .header("x-codex-routing-hint", "ws-hint")
        .header("x-codex-exclude", "ws-exc")
        .header("x-codex-exclude-stream-fields", "ws-field")
        .header("x-codex-parent-thread-id", "ws-parent")
        .header("x-openai-subagent", "ws-sub")
        .header("x-openai-memgen-request", "1")
        .header("x-oai-attestation", "ws-att")
        .send()
        .await
        .unwrap()
        .into_websocket()
        .await
        .unwrap();
    ws.send(WreqWsMsg::text(
        json!({"type": "response.create", "model": "gpt-5.4", "input": "conn limit retry"})
            .to_string(),
    ))
    .await
    .unwrap();
    let frames = recv_ws_json_until_terminal(&mut ws).await;
    assert_eq!(
        frames.last().unwrap()["response"]["id"],
        "resp_ws_conn_retry_ok",
        "WS connection limit must retry transparently on the same account: {frames:?}"
    );
    let _ = ws.close(CloseCode::NORMAL, "").await;

    // Verify zero account penalty
    let (st, ov, tu): (
        String,
        Option<chrono::DateTime<Utc>>,
        Option<chrono::DateTime<Utc>>,
    ) = sqlx::query_as(
        "SELECT status, overload_until, temp_unschedulable_until FROM accounts WHERE id = $1",
    )
    .bind(aid)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(st, "active");
    assert!(ov.is_none());
    assert!(tu.is_none());

    // Verify OAuth WS handshake headers
    let hs_all = mock.recorded_handshakes().await;
    let hs = hs_all.last().unwrap();
    assert_eq!(find_header(hs, "openai-beta"), Some("responses_websockets=2026-02-06"));
    assert_eq!(find_header(hs, "version"), Some("0.180.0"));
    for (k, expected) in [
        ("x-client-request-id", "creq-1"),
        ("x-responsesapi-include-timing-metrics", "true"),
        ("traceparent", "00-11111111111111111111111111111111-2222222222222222-01"),
        ("tracestate", "vendor=val"),
        ("x-codex-routing-hint", "ws-hint"),
        ("x-codex-exclude", "ws-exc"),
        ("x-codex-exclude-stream-fields", "ws-field"),
        ("x-codex-parent-thread-id", "ws-parent"),
        ("x-openai-subagent", "ws-sub"),
        ("x-openai-memgen-request", "1"),
        ("x-oai-attestation", "ws-att"),
    ] {
        assert_eq!(find_header(hs, k), Some(expected), "WS OAuth must forward header {k}");
    }

    env.assert_ws_leases_zero(uid, &[kid], &[aid]).await;
    env.shutdown().await;
}

#[tokio::test]
async fn test_ws_cr_regressions_overloaded_type_second_conn_limit_and_prev_resp_ewma() {
    let _lock = WS_TEST_MUTEX.lock().await;
    let (up1_http, up1) = spawn_mock_ws_upstream(MockWsTurn::Normal {
        resp_id: "resp_ws_cr_up1".into(),
        delta: "up1 ok".into(),
        input_tokens: 10,
        output_tokens: 5,
        delay_before_complete_ms: 0,
        send_ping: false,
        close_after_ms: None,
    })
    .await;
    let (up2_http, _up2) = spawn_mock_ws_upstream(MockWsTurn::Normal {
        resp_id: "resp_ws_cr_up2".into(),
        delta: "up2 failover ok".into(),
        input_tokens: 10,
        output_tokens: 5,
        delay_before_complete_ms: 0,
        send_ping: false,
        close_after_ms: None,
    })
    .await;

    let env = WsTestEnv::setup().await;
    {
        let mut s = (**env.state.settings.load()).clone();
        s.scheduler.weighted_enabled = false;
        env.state.settings.store(Arc::new(s));
    }
    let g1 = env
        .create_group("ws-cr-pool-1", ModelAllowlist::default(), false, false)
        .await;
    let g2 = env
        .create_group("ws-cr-pool-2", ModelAllowlist::default(), false, false)
        .await;
    let tid = env.create_team("WsCrTeam", "ws-cr-team", &[g1, g2]).await;
    let uid = env.create_user("wscr@corp.test", tid, 10).await;
    let key1 = "sk-ws-cr-key-1111111111111111111";
    let key2 = "sk-ws-cr-key-2222222222222222222";
    let kid1 = env.create_api_key(uid, g1, key1).await;
    let kid2 = env.create_api_key(uid, g2, key2).await;

    let aid1 = env
        .create_account(
            "ws-cr-acc-1",
            "apikey",
            json!({"api_key": "sk-up-cr1", "base_url": up1_http}),
            json!({}),
            1,
            5,
            &[g1],
        )
        .await;
    let aid2 = env
        .create_account(
            "ws-cr-acc-2",
            "apikey",
            json!({"api_key": "sk-up-cr2", "base_url": up2_http}),
            json!({}),
            10,
            5,
            &[g1],
        )
        .await;
    let aid_solo = env
        .create_account(
            "ws-cr-solo",
            "apikey",
            json!({"api_key": "sk-up-solo", "base_url": up1_http}),
            json!({}),
            1,
            5,
            &[g2],
        )
        .await;

    let mut ws1 = ws_client()
        .websocket(&env.ws_url)
        .header("User-Agent", CODEX_UA)
        .header("Authorization", format!("Bearer {key1}"))
        .header("session-id", "ws-cr-sess-1")
        .send()
        .await
        .unwrap()
        .into_websocket()
        .await
        .unwrap();

    let pin_aid1 = |state: AppState, sid: &'static str| async move {
        let mut conn = state.redis.manager();
        let mut h = HeaderMap::new();
        h.insert("session-id", HeaderValue::from_static(sid));
        let sh = apicloud_openai::transform::derive_session_hash(&h, None).unwrap();
        let _: () = redis::cmd("SET")
            .arg(apicloud_redis::lua::sticky_session_key(g1, &sh))
            .arg(aid1.to_string())
            .arg("EX")
            .arg(300)
            .query_async(&mut conn)
            .await
            .unwrap();
    };

    // 1) `type: "overloaded_error"` (without `code`) classifies as CapacityShed: fails over to up2, ZERO cooldown/EWMA
    pin_aid1(env.state.clone(), "ws-cr-sess-1").await;
    up1.push_turn(MockWsTurn::PreOutputError {
        frame: json!({
            "type": "error",
            "error": {
                "type": "overloaded_error",
                "message": "temporarily shed",
                "retry_after": 120
            }
        }),
    })
    .await;
    ws1.send(WreqWsMsg::text(
        json!({"type": "response.create", "model": "gpt-5.4", "input": "overloaded type"}).to_string(),
    ))
    .await
    .unwrap();
    let f1 = recv_ws_json_until_terminal(&mut ws1).await;
    assert_eq!(f1.last().unwrap()["response"]["id"], "resp_ws_cr_up2");
    let ov1: Option<chrono::DateTime<Utc>> =
        sqlx::query_scalar("SELECT overload_until FROM accounts WHERE id = $1")
            .bind(aid1)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert!(ov1.is_none(), "WS overloaded_error type must NOT cool down account");
    assert_eq!(env.state.ewma.get(aid1).samples, 0);

    // 2) Second consecutive `websocket_connection_limit_reached` fails over to up2 with ZERO EWMA/cooldown
    pin_aid1(env.state.clone(), "ws-cr-sess-1").await;
    for _ in 0..2 {
        up1.push_turn(MockWsTurn::PreOutputError {
            frame: json!({
                "type": "error",
                "error": {
                    "code": "websocket_connection_limit_reached",
                    "message": "conn limit"
                }
            }),
        })
        .await;
    }
    ws1.send(WreqWsMsg::text(
        json!({"type": "response.create", "model": "gpt-5.4", "input": "double conn limit"}).to_string(),
    ))
    .await
    .unwrap();
    let f2 = recv_ws_json_until_terminal(&mut ws1).await;
    assert_eq!(f2.last().unwrap()["response"]["id"], "resp_ws_cr_up2");
    assert_eq!(env.state.ewma.get(aid1).samples, 0, "2nd conn limit must NOT record EWMA");
    let (ov2, tu2): (Option<chrono::DateTime<Utc>>, Option<chrono::DateTime<Utc>>) =
        sqlx::query_as("SELECT overload_until, temp_unschedulable_until FROM accounts WHERE id = $1")
            .bind(aid1)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert!(ov2.is_none() && tu2.is_none(), "2nd conn limit must NOT cool down account");
    let _ = ws1.close(CloseCode::NORMAL, "").await;

    // 3) Second `previous_response_not_found` on solo group returns controlled error with ZERO EWMA penalty
    for _ in 0..2 {
        up1.push_turn(MockWsTurn::PreOutputError {
            frame: json!({
                "type": "error",
                "error": {
                    "code": "previous_response_not_found",
                    "message": "response missing"
                }
            }),
        })
        .await;
    }
    let mut ws2 = ws_client()
        .websocket(&env.ws_url)
        .header("User-Agent", CODEX_UA)
        .header("Authorization", format!("Bearer {key2}"))
        .send()
        .await
        .unwrap()
        .into_websocket()
        .await
        .unwrap();
    ws2.send(WreqWsMsg::text(
        json!({"type": "response.create", "model": "gpt-5.4", "input": "prev missing"}).to_string(),
    ))
    .await
    .unwrap();
    let f3 = recv_ws_json_until_terminal(&mut ws2).await;
    assert_eq!(f3.last().unwrap()["type"], "error");
    assert_eq!(
        env.state.ewma.get(aid_solo).samples,
        0,
        "2nd previous_response_not_found must NOT record EWMA error"
    );
    let _ = ws2.close(CloseCode::NORMAL, "").await;

    env.assert_ws_leases_zero(uid, &[kid1, kid2], &[aid1, aid2, aid_solo]).await;
    env.shutdown().await;
}

#[tokio::test]
async fn test_wave2b_ws_high_reasoning_timeout_pre_output_eof_sync_settle_and_capacity_shed() {
    let _lock = WS_TEST_MUTEX.lock().await;
    let env = WsTestEnv::setup().await;
    {
        let mut s = (**env.state.settings.load()).clone();
        s.scheduler.weighted_enabled = false;
        s.codex_client.first_output_timeout_seconds = 10;
        // Must NOT be overridden by any hardcoded `.max(300)`!
        s.codex_client.high_reasoning_first_output_timeout_seconds = 10;
        env.state.settings.store(Arc::new(s));
    }

    let hang_ready1 = Arc::new(Notify::new());
    let hang_rel1 = Arc::new(Notify::new());
    let hang_ready2 = Arc::new(Notify::new());
    let hang_rel2 = Arc::new(Notify::new());

    let (hang1_url, hang1_mock) = spawn_mock_ws_upstream(MockWsTurn::Normal {
        resp_id: "resp_ws_sync_recover".into(),
        delta: "sync-ok".into(),
        input_tokens: 20,
        output_tokens: 10,
        delay_before_complete_ms: 0,
        send_ping: false,
        close_after_ms: None,
    })
    .await;
    let (hang2_url, hang2_mock) = spawn_mock_ws_upstream(MockWsTurn::Normal {
        resp_id: "resp_ws_bkp_ok".into(),
        delta: "bkp-ok".into(),
        input_tokens: 20,
        output_tokens: 10,
        delay_before_complete_ms: 0,
        send_ping: false,
        close_after_ms: None,
    })
    .await;
    let (eof_url, eof_mock) = spawn_mock_ws_upstream(MockWsTurn::ExplicitClosePreOutput).await;
    let (cap_url, _cap_mock) = spawn_mock_ws_upstream(MockWsTurn::PreOutputError {
        frame: json!({
            "type": "error",
            "error": {
                // Intentionally uppercase to verify `.to_ascii_lowercase()` normalization
                "code": "SERVER_IS_OVERLOADED",
                "message": "cluster busy",
                "retry_after": 90
            }
        }),
    })
    .await;
    let (post_cap_url, _post_cap_mock) = spawn_mock_ws_upstream(MockWsTurn::PostCommitError {
        frame: json!({
            "type": "response.failed",
            "response": {
                "error": {
                    "code": "SERVER_IS_OVERLOADED",
                    "message": "post commit shed",
                    "retry_after": 60
                }
            }
        }),
    })
    .await;

    let g_to = env
        .create_group("w2b-ws-to", ModelAllowlist::default(), false, false)
        .await;
    let g_eof = env
        .create_group("w2b-ws-eof", ModelAllowlist::default(), false, false)
        .await;
    let g_cap = env
        .create_group("w2b-ws-cap", ModelAllowlist::default(), false, false)
        .await;
    let g_pcap = env
        .create_group("w2b-ws-pcap", ModelAllowlist::default(), false, false)
        .await;
    let tid = env
        .create_team("WsW2BTeam", "ws-w2b-team", &[g_to, g_eof, g_cap, g_pcap])
        .await;

    // Strict concurrency_limit = 1 user to verify synchronous `guard.settle_now(0).await` on early break!
    let uid_strict = env.create_user("wsstrict@corp.test", tid, 1).await;
    let uid_misc = env.create_user("wsmisc@corp.test", tid, 10).await;

    let k_to = "sk-w2b-ws-to-1111111111111111111";
    let k_eof = "sk-w2b-ws-eof-222222222222222222";
    let k_cap = "sk-w2b-ws-cap-333333333333333333";
    let k_pcap = "sk-w2b-ws-pcap-44444444444444444";

    let kid_to = env.create_api_key(uid_strict, g_to, k_to).await;
    let kid_eof = env.create_api_key(uid_misc, g_eof, k_eof).await;
    let kid_cap = env.create_api_key(uid_misc, g_cap, k_cap).await;
    let kid_pcap = env.create_api_key(uid_misc, g_pcap, k_pcap).await;

    let aid_to1 = env
        .create_account(
            "ws-to-1",
            "apikey",
            json!({"api_key": "sk-to1", "base_url": hang1_url}),
            json!({}),
            1,
            5,
            &[g_to],
        )
        .await;
    let aid_to2 = env
        .create_account(
            "ws-to-2",
            "apikey",
            json!({"api_key": "sk-to2", "base_url": hang2_url}),
            json!({}),
            2,
            5,
            &[g_to],
        )
        .await;
    let aid_eof1 = env
        .create_account(
            "ws-eof-1",
            "apikey",
            json!({"api_key": "sk-eof1", "base_url": eof_url}),
            json!({}),
            1,
            5,
            &[g_eof],
        )
        .await;
    let aid_eof2 = env
        .create_account(
            "ws-eof-2",
            "apikey",
            json!({"api_key": "sk-eof2", "base_url": hang2_url}),
            json!({}),
            10,
            5,
            &[g_eof],
        )
        .await;
    let aid_cap1 = env
        .create_account(
            "ws-cap-1",
            "apikey",
            json!({"api_key": "sk-cap1", "base_url": cap_url}),
            json!({}),
            1,
            5,
            &[g_cap],
        )
        .await;
    let aid_cap2 = env
        .create_account(
            "ws-cap-2",
            "apikey",
            json!({"api_key": "sk-cap2", "base_url": cap_url}),
            json!({}),
            2,
            5,
            &[g_cap],
        )
        .await;
    let aid_pcap = env
        .create_account(
            "ws-pcap-1",
            "apikey",
            json!({"api_key": "sk-pcap1", "base_url": post_cap_url}),
            json!({}),
            1,
            5,
            &[g_pcap],
        )
        .await;

    // Pre-pin sticky for post-commit CapacityShed test
    let sk_pcap = {
        let mut h = HeaderMap::new();
        h.insert("session-id", HeaderValue::from_static("ws-pcap-sess"));
        let sh = apicloud_openai::transform::derive_session_hash(&h, None).unwrap();
        let key = apicloud_redis::lua::sticky_session_key(g_pcap, &sh);
        let mut conn = env.state.redis.manager();
        let _: () = redis::cmd("SET")
            .arg(&key)
            .arg(aid_pcap.to_string())
            .arg("EX")
            .arg(300)
            .query_async(&mut conn)
            .await
            .unwrap();
        key
    };

    // Push 1 hanging turn on each timeout-group account so Turn 1 hits `ws_first_output_timeout_switches > 1`
    // in ~20s (proving `.max(300)` is gone!), then Turn 2 immediately succeeds on the same WS connection
    // with `concurrency_limit = 1` (proving synchronous `guard.settle_now(0).await`!).
    hang1_mock
        .push_turn(MockWsTurn::WaitNotifyThenComplete {
            ready_notify: hang_ready1.clone(),
            proceed_notify: hang_rel1.clone(),
            resp_id: "resp_hang_1".into(),
        })
        .await;
    hang2_mock
        .push_turn(MockWsTurn::WaitNotifyThenComplete {
            ready_notify: hang_ready2.clone(),
            proceed_notify: hang_rel2.clone(),
            resp_id: "resp_hang_2".into(),
        })
        .await;

    let started_to = std::time::Instant::now();
    let mut ws_to = ws_client()
        .websocket(&env.ws_url)
        .header("User-Agent", CODEX_UA)
        .header("Authorization", format!("Bearer {k_to}"))
        .send()
        .await
        .unwrap()
        .into_websocket()
        .await
        .unwrap();
    ws_to
        .send(WreqWsMsg::text(
            json!({
                "type": "response.create",
                "model": "gpt-5.4",
                "reasoning": {"effort": "high"},
                "input": "high reasoning timeout test"
            })
            .to_string(),
        ))
        .await
        .unwrap();
    let f_to_err =
        recv_ws_json_until_terminal_with_timeout(&mut ws_to, std::time::Duration::from_secs(35))
            .await;
    let elapsed_to = started_to.elapsed();
    assert_eq!(f_to_err.last().unwrap()["error"]["code"], "UPSTREAM_WS_ERROR");
    assert!(
        elapsed_to < std::time::Duration::from_secs(35),
        "WS high_reasoning_first_output_timeout=10 must NOT be overridden by .max(300); elapsed={elapsed_to:?}"
    );
    hang_rel1.notify_one();
    hang_rel2.notify_one();

    // Immediately send Turn 2 on the SAME WS connection (zero sleep, concurrency_limit = 1)!
    ws_to
        .send(WreqWsMsg::text(
            json!({
                "type": "response.create",
                "model": "gpt-5.4",
                "input": "immediate same-conn retry after break"
            })
            .to_string(),
        ))
        .await
        .unwrap();
    let f_to_ok =
        recv_ws_json_until_terminal_with_timeout(&mut ws_to, std::time::Duration::from_secs(10))
            .await;
    assert_eq!(
        f_to_ok.last().unwrap()["type"],
        "response.completed",
        "Same-connection immediate retry with concurrency_limit=1 must NOT hit stale slot: {f_to_ok:?}"
    );
    let _ = ws_to.close(CloseCode::NORMAL, "").await;

    // 2. WS pre-output EOF -> 30s `temp_unschedulable` (NOT 180s `overload_until`) + `upstream_status = 200`
    let _ = eof_mock.connections_accepted.load(Ordering::SeqCst);
    {
        let mut ws_eof = ws_client()
            .websocket(&env.ws_url)
            .header("User-Agent", CODEX_UA)
            .header("Authorization", format!("Bearer {k_eof}"))
            .send()
            .await
            .unwrap()
            .into_websocket()
            .await
            .unwrap();
        ws_eof
            .send(WreqWsMsg::text(
                json!({"type": "response.create", "model": "gpt-5.4", "input": "ws pre-output eof"})
                    .to_string(),
            ))
            .await
            .unwrap();
        let f_eof =
            recv_ws_json_until_terminal_with_timeout(&mut ws_eof, std::time::Duration::from_secs(10))
                .await;
        assert_eq!(f_eof.last().unwrap()["response"]["id"], "resp_ws_bkp_ok");
        let _ = ws_eof.close(CloseCode::NORMAL, "").await;
    }
    let (eof_ov, eof_tu, eof_reason): (
        Option<chrono::DateTime<Utc>>,
        Option<chrono::DateTime<Utc>>,
        Option<String>,
    ) = sqlx::query_as(
        "SELECT overload_until, temp_unschedulable_until, temp_unschedulable_reason FROM accounts WHERE id = $1",
    )
    .bind(aid_eof1)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert!(
        eof_ov.is_none(),
        "WS pre-output EOF must NOT set 180s overload_until"
    );
    let tu_ts = eof_tu.expect("WS pre-output EOF must set 30s temp_unschedulable_until");
    let tu_rem = (tu_ts - Utc::now()).num_seconds();
    assert!(
        (1..=35).contains(&tu_rem),
        "WS pre-output EOF temp_unschedulable cooldown must be ~30s, got {tu_rem}s"
    );
    assert_eq!(eof_reason.as_deref(), Some("ws_pre_output_closed"));

    // 3. All-CapacityShed WS pool (with uppercase error code) emits terminal `"code": "server_error"`, zero cooldown
    {
        let mut ws_cap = ws_client()
            .websocket(&env.ws_url)
            .header("User-Agent", CODEX_UA)
            .header("Authorization", format!("Bearer {k_cap}"))
            .send()
            .await
            .unwrap()
            .into_websocket()
            .await
            .unwrap();
        ws_cap
            .send(WreqWsMsg::text(
                json!({"type": "response.create", "model": "gpt-5.4", "input": "ws all cap shed"})
                    .to_string(),
            ))
            .await
            .unwrap();
        let f_cap =
            recv_ws_json_until_terminal_with_timeout(&mut ws_cap, std::time::Duration::from_secs(10))
                .await;
        assert_eq!(
            f_cap.last().unwrap()["error"]["code"],
            "server_error",
            "All-CapacityShed WS exhaustion must emit code `server_error`: {f_cap:?}"
        );
        let _ = ws_cap.close(CloseCode::NORMAL, "").await;
    }
    assert_eq!(env.state.ewma.get(aid_cap1).samples, 0);
    assert_eq!(env.state.ewma.get(aid_cap2).samples, 0);

    // 4. Post-commit WS CapacityShed preserves sticky session and records real `upstream_status = Some(200)`
    {
        let mut ws_pcap = ws_client()
            .websocket(&env.ws_url)
            .header("User-Agent", CODEX_UA)
            .header("Authorization", format!("Bearer {k_pcap}"))
            .header("session-id", "ws-pcap-sess")
            .send()
            .await
            .unwrap()
            .into_websocket()
            .await
            .unwrap();
        ws_pcap
            .send(WreqWsMsg::text(
                json!({"type": "response.create", "model": "gpt-5.4", "input": "ws post cap"})
                    .to_string(),
            ))
            .await
            .unwrap();
        let f_pcap =
            recv_ws_json_until_terminal_with_timeout(&mut ws_pcap, std::time::Duration::from_secs(10))
                .await;
        assert_eq!(f_pcap.last().unwrap()["type"], "response.failed");
        assert_no_extra_terminal_frame(&mut ws_pcap, std::time::Duration::from_millis(80)).await;
        let _ = ws_pcap.close(CloseCode::NORMAL, "").await;
    }
    {
        let mut conn = env.state.redis.manager();
        let sticky_val: Option<String> = redis::cmd("GET")
            .arg(&sk_pcap)
            .query_async(&mut conn)
            .await
            .unwrap();
        assert_eq!(
            sticky_val.as_deref(),
            Some(aid_pcap.to_string().as_str()),
            "WS post-commit CapacityShed must preserve sticky session"
        );
    }

    env.state.batcher.flush_now().await.unwrap();
    let eof_log: (i32, Option<i32>, String, bool) = sqlx::query_as(
        "SELECT status_code, upstream_status_code, error_category, count_in_sla FROM ops_error_logs WHERE account_id = $1",
    )
    .bind(aid_eof1)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(
        eof_log,
        (503, Some(200), "transport_or_stream".to_string(), false)
    );

    let pcap_log: (i32, Option<i32>, String) = sqlx::query_as(
        "SELECT status_code, upstream_status_code, error_category FROM ops_error_logs WHERE account_id = $1",
    )
    .bind(aid_pcap)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(pcap_log, (503, Some(200), "capacity_shed".to_string()));

    env.assert_ws_leases_zero(uid_strict, &[kid_to], &[aid_to1, aid_to2])
        .await;
    env.assert_ws_leases_zero(
        uid_misc,
        &[kid_eof, kid_cap, kid_pcap],
        &[aid_eof1, aid_eof2, aid_cap1, aid_cap2, aid_pcap],
    )
    .await;
    env.shutdown().await;
}

// =============================================================================
// Shift-Left v3 Comprehensive WS Regression Test:
// 1. codex-computer-use WS 101 allowlist + 101 x-codex-turn-state provenance
// 2. Per-hop EWMA TTFT isolation (Hop 1 450ms fail -> Hop 2 fast ok => ttft < 250ms)
// 3. WS `response.metadata` `safety_buffering` survives past 5s first_output_timeout
// 4. Real `account-bound history` strippable compaction retry & unstrippable raw frame passthrough
// 5. Client Close mid-turn 3s drain timeout -> 499 non-SLA, no usage_logs, zero EWMA
// 6. WS handshake JSON 403 `cyber_policy` -> 403 client non-SLA (not 503), zero cooldown/failover
// =============================================================================
#[tokio::test]
async fn test_v3_ws_ewma_isolation_safety_buffering_account_bound_499_and_403_policy() {
    let _lock = WS_TEST_MUTEX.lock().await;
    let env = WsTestEnv::setup().await;
    {
        let mut s = (**env.state.settings.load()).clone();
        s.scheduler.weighted_enabled = false;
        s.codex_client.first_output_timeout_seconds = 5;
        env.state.settings.store(Arc::new(s));
    }

    let (up1_url, up1_mock) = spawn_mock_ws_upstream(MockWsTurn::Normal {
        resp_id: "resp_ws_v3_def1".into(),
        delta: "def1".into(),
        input_tokens: 10,
        output_tokens: 5,
        delay_before_complete_ms: 0,
        send_ping: false,
        close_after_ms: None,
    })
    .await;
    let (up2_url, up2_mock) = spawn_mock_ws_upstream(MockWsTurn::Normal {
        resp_id: "resp_ws_v3_def2".into(),
        delta: "def2".into(),
        input_tokens: 10,
        output_tokens: 5,
        delay_before_complete_ms: 0,
        send_ping: false,
        close_after_ms: None,
    })
    .await;

    let gid_ewma = env
        .create_group("v3-ws-ewma", ModelAllowlist::default(), false, false)
        .await;
    let gid_misc = env
        .create_group("v3-ws-misc", ModelAllowlist::default(), false, false)
        .await;
    let gid_p403 = env
        .create_group("v3-ws-p403", ModelAllowlist::default(), false, false)
        .await;
    let tid = env
        .create_team("V3WsTeam", "v3-ws-team", &[gid_ewma, gid_misc, gid_p403])
        .await;
    let uid = env.create_user("v3ws@corp.test", tid, 10).await;

    let k_ewma = "sk-v3-ws-ewma-1111111111111111111";
    let k_misc = "sk-v3-ws-misc-2222222222222222222";
    let k_p403 = "sk-v3-ws-p403-3333333333333333333";
    let kid_ewma = env.create_api_key(uid, gid_ewma, k_ewma).await;
    let kid_misc = env.create_api_key(uid, gid_misc, k_misc).await;
    let kid_p403 = env.create_api_key(uid, gid_p403, k_p403).await;

    let aid_e1 = env
        .create_account(
            "v3-ws-e1",
            "apikey",
            json!({"api_key": "sk-e1", "base_url": up1_url}),
            json!({}),
            1,
            5,
            &[gid_ewma],
        )
        .await;
    let aid_e2 = env
        .create_account(
            "v3-ws-e2",
            "apikey",
            json!({"api_key": "sk-e2", "base_url": up2_url}),
            json!({}),
            2,
            5,
            &[gid_ewma],
        )
        .await;
    let aid_misc = env
        .create_account(
            "v3-ws-m1",
            "apikey",
            json!({"api_key": "sk-m1", "base_url": up1_url}),
            json!({}),
            1,
            5,
            &[gid_misc],
        )
        .await;
    let aid_p403 = env
        .create_account(
            "v3-ws-p1",
            "apikey",
            json!({"api_key": "sk-p1", "base_url": up1_url}),
            json!({}),
            1,
            5,
            &[gid_p403],
        )
        .await;
    env.state.reload_scheduler_snapshot().await;

    // 1. Per-hop EWMA TTFT isolation: Hop 1 delays 450ms then capacity_shed -> Hop 2 fast ok
    up1_mock
        .push_turn(MockWsTurn::SendFramesThenWait {
            frames: vec![],
            delay_ms: 450,
            tail_frames: vec![json!({
                "type": "error",
                "error": { "code": "server_is_overloaded", "message": "busy" }
            })],
            hold_until: None,
        })
        .await;
    up2_mock
        .push_handshake(MockWsHandshake::AcceptWithHeaders {
            headers: vec![("x-codex-turn-state".into(), "ts-ws-101".into())],
        })
        .await;
    up2_mock
        .push_turn(MockWsTurn::Normal {
            resp_id: "resp_ws_v3_hop2".into(),
            delta: "hop2-fast".into(),
            input_tokens: 10,
            output_tokens: 4,
            delay_before_complete_ms: 0,
            send_ping: false,
            close_after_ms: None,
        })
        .await;
    {
        let mut ws = ws_client()
            .websocket(&env.ws_url)
            .header("User-Agent", "codex-computer-use/0.180.0")
            .header("originator", "codex-computer-use")
            .header("Authorization", format!("Bearer {k_ewma}"))
            .send()
            .await
            .expect("codex-computer-use WS 101 must be allowed")
            .into_websocket()
            .await
            .unwrap();
        ws.send(WreqWsMsg::text(
            json!({"type": "response.create", "model": "gpt-5.4", "input": "ewma", "prompt_cache_key": "pk-ws-v3"})
                .to_string(),
        ))
        .await
        .unwrap();
        let frames = recv_ws_json_until_terminal(&mut ws).await;
        assert!(
            frames.iter().any(|f| f["response"]["id"] == "resp_ws_v3_hop2"),
            "Expected hop2 completion, got {frames:?}"
        );
        let _ = ws.close(CloseCode::NORMAL, "").await;
    }
    let e2_ttft = env.state.ewma.get(aid_e2).ttft_ms;
    assert!(
        e2_ttft < 300.0,
        "WS Hop 2 EWMA TTFT must exclude Hop 1 450ms wait (got {e2_ttft}ms)"
    );
    assert!(
        env.state
            .caches
            .turn_state_provenance
            .iter()
            .any(|(k, v)| k.0 == kid_ewma && v == aid_e2),
        "WS 101 x-codex-turn-state must populate turn_state_provenance"
    );

    // 2. WS safety_buffering survives >5s timeout; 3. strippable & unstrippable account-bound history
    let real_acct_bound_msg =
        "This request contains account-bound history or file references from another account.";
    up1_mock
        .push_turn(MockWsTurn::SendFramesThenWait {
            frames: vec![json!({
                "type": "response.metadata",
                "metadata": { "type": "safety_buffering" }
            })],
            delay_ms: 5_600,
            tail_frames: vec![
                json!({"type": "response.output_text.delta", "delta": "ws-sb-ok"}),
                json!({
                    "type": "response.completed",
                    "response": { "id": "resp_ws_sb", "model": "gpt-5.4", "usage": {"input_tokens": 6, "output_tokens": 2} }
                }),
            ],
            hold_until: None,
        })
        .await;
    up1_mock
        .push_turn(MockWsTurn::PreOutputError {
            frame: json!({
                "type": "response.failed",
                "response": { "error": { "code": "invalid_request_error", "message": real_acct_bound_msg } }
            }),
        })
        .await;
    up1_mock
        .push_turn(MockWsTurn::Normal {
            resp_id: "resp_ws_strip_ok".into(),
            delta: "ws-healed".into(),
            input_tokens: 6,
            output_tokens: 2,
            delay_before_complete_ms: 0,
            send_ping: false,
            close_after_ms: None,
        })
        .await;
    up1_mock
        .push_turn(MockWsTurn::PreOutputError {
            frame: json!({
                "type": "response.failed",
                "response": { "error": { "code": "invalid_request_error", "message": real_acct_bound_msg } }
            }),
        })
        .await;
    {
        let mut ws = ws_client()
            .websocket(&env.ws_url)
            .header("User-Agent", "codex_cli_rs/0.180.0")
            .header("Authorization", format!("Bearer {k_misc}"))
            .send()
            .await
            .unwrap()
            .into_websocket()
            .await
            .unwrap();

        // 2a. safety_buffering
        ws.send(WreqWsMsg::text(
            json!({"type": "response.create", "model": "gpt-5.4", "input": "sb"}).to_string(),
        ))
        .await
        .unwrap();
        let f_sb = recv_ws_json_until_terminal_with_timeout(&mut ws, std::time::Duration::from_secs(12)).await;
        assert!(f_sb.iter().any(|f| f["response"]["id"] == "resp_ws_sb"), "safety_buffering failed: {f_sb:?}");

        // 2b. strippable account-bound history (no previous_response_id)
        ws.send(WreqWsMsg::text(
            json!({
                "type": "response.create",
                "model": "gpt-5.4",
                "input": [
                    {"type": "compaction", "id": "cmp_ws", "encrypted_content": "enc_ws"},
                    {"type": "message", "role": "user", "content": "hi"}
                ]
            })
            .to_string(),
        ))
        .await
        .unwrap();
        let f_strip = recv_ws_json_until_terminal(&mut ws).await;
        assert!(f_strip.iter().any(|f| f["response"]["id"] == "resp_ws_strip_ok"), "ws strip retry failed: {f_strip:?}");

        // 2c. unstrippable account-bound history (file_id) -> raw frame forwarded, NO UPSTREAM_WS_INTERRUPTED
        ws.send(WreqWsMsg::text(
            json!({
                "type": "response.create",
                "model": "gpt-5.4",
                "input": [{
                    "type": "message",
                    "role": "user",
                    "content": [{"type": "input_file", "file_id": "file_ws_hard"}]
                }]
            })
            .to_string(),
        ))
        .await
        .unwrap();
        let f_unstrip = recv_ws_json_until_terminal(&mut ws).await;
        let f_unstrip_str = serde_json::to_string(&f_unstrip).unwrap();
        assert!(
            f_unstrip_str.contains("account-bound history"),
            "WS unstrippable must forward original upstream error frame: {f_unstrip_str}"
        );
        assert!(
            !f_unstrip_str.contains("UPSTREAM_WS_INTERRUPTED"),
            "WS unstrippable must NEVER emit synthetic UPSTREAM_WS_INTERRUPTED: {f_unstrip_str}"
        );
        let _ = ws.close(CloseCode::NORMAL, "").await;
    }

    // 4. Client Close mid-turn 3s drain timeout -> 499 non-SLA, NO usage_logs, zero EWMA
    let hold_499 = Arc::new(Notify::new());
    up1_mock
        .push_turn(MockWsTurn::SendFramesThenWait {
            frames: vec![
                json!({"type": "response.created", "response": {"id": "resp_ws_499", "model": "gpt-5.4"}}),
                json!({"type": "response.output_text.delta", "delta": "partial"}),
            ],
            delay_ms: 0,
            tail_frames: vec![],
            hold_until: Some(hold_499.clone()),
        })
        .await;
    let uid_499 = env.create_user("v3ws499@corp.test", tid, 5).await;
    let k_499 = "sk-v3-ws-499-44444444444444444444";
    let kid_499 = env.create_api_key(uid_499, gid_misc, k_499).await;
    {
        let mut ws = ws_client()
            .websocket(&env.ws_url)
            .header("User-Agent", "codex_cli_rs/0.180.0")
            .header("Authorization", format!("Bearer {k_499}"))
            .send()
            .await
            .unwrap()
            .into_websocket()
            .await
            .unwrap();
        ws.send(WreqWsMsg::text(
            json!({"type": "response.create", "model": "gpt-5.4", "input": "cancel-499"}).to_string(),
        ))
        .await
        .unwrap();
        // Wait until first delta arrives
        loop {
            if let Some(Ok(WreqWsMsg::Text(t))) = ws.next().await
                && t.contains("partial")
            {
                break;
            }
        }
        let t_close = std::time::Instant::now();
        let _ = ws.close(CloseCode::NORMAL, "").await;
        // Poll until 499 error row appears (must finish in ~3s drain timeout)
        let mut saw_499 = false;
        for _ in 0..80 {
            env.state.batcher.flush_now().await.unwrap();
            let c: i64 = sqlx::query_scalar(
                "SELECT COUNT(*)::bigint FROM ops_error_logs WHERE user_id = $1 AND status_code = 499 AND error_phase = 'client' AND count_in_sla = FALSE",
            )
            .bind(uid_499)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
            if c >= 1 {
                saw_499 = true;
                break;
            }
            // POLL-LOOP: wait for WS 3s disconnect drain to record 499
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert!(saw_499, "WS client Close mid-turn must record 499 client non-SLA error");
        assert!(t_close.elapsed() < std::time::Duration::from_secs(6));
        let u499: i64 =
            sqlx::query_scalar("SELECT COUNT(*)::bigint FROM usage_logs WHERE user_id = $1")
                .bind(uid_499)
                .fetch_one(&env.state.db)
                .await
                .unwrap();
        assert_eq!(u499, 0, "WS 499 incomplete disconnect must NOT write success usage_logs");
        hold_499.notify_one();
    }

    // 5. WS handshake JSON 403 `cyber_policy` -> 403 ContentPolicy client non-SLA (not 503), zero cooldown/EWMA
    up1_mock
        .push_handshake(MockWsHandshake::RejectHttp {
            status: 403,
            headers: vec![("content-type".into(), "application/json".into())],
            body: r#"{"error":{"code":"cyber_policy","message":"blocked by policy"}}"#.into(),
        })
        .await;
    {
        let mut ws = ws_client()
            .websocket(&env.ws_url)
            .header("User-Agent", "codex_cli_rs/0.180.0")
            .header("Authorization", format!("Bearer {k_p403}"))
            .send()
            .await
            .unwrap()
            .into_websocket()
            .await
            .unwrap();
        ws.send(WreqWsMsg::text(
            json!({"type": "response.create", "model": "gpt-5.4", "input": "policy403"}).to_string(),
        ))
        .await
        .unwrap();
        let _ = recv_ws_json_until_terminal(&mut ws).await;
        let _ = ws.close(CloseCode::NORMAL, "").await;
    }

    env.state.batcher.flush_now().await.unwrap();
    assert_eq!(env.state.ewma.get(aid_misc).stream_timeout_10m, 0);
    assert_eq!(env.state.ewma.get(aid_misc).error_rate, 0.0);
    assert_eq!(env.state.ewma.get(aid_p403).error_rate, 0.0);
    let p403_row: (i32, String, String, bool) = sqlx::query_as(
        "SELECT status_code, error_phase, error_category, count_in_sla FROM ops_error_logs WHERE account_id = $1",
    )
    .bind(aid_p403)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(
        p403_row,
        (403, "client".to_string(), "content_policy".to_string(), false)
    );
    let unstrip_row: (i32, String, bool) = sqlx::query_as(
        "SELECT status_code, error_phase, count_in_sla FROM ops_error_logs WHERE account_id = $1 AND status_code = 400",
    )
    .bind(aid_misc)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(unstrip_row, (400, "client".to_string(), false));

    env.assert_ws_leases_zero(uid, &[kid_ewma, kid_misc, kid_p403], &[aid_e1, aid_e2, aid_misc, aid_p403])
        .await;
    env.assert_ws_leases_zero(uid_499, &[kid_499], &[aid_misc])
        .await;
    env.shutdown().await;
}

// =============================================================================
// Wave 2B WS E2E:
// - Stale residual `response.completed` matching `last_completed_response_id`
//   is ignored on next turn when `turn_resp_id` is still None.
// - `response.metadata` `/headers/x-codex-turn-state` populates `turn_state_provenance`.
// =============================================================================
#[tokio::test]
async fn test_wave2b_ws_stale_terminal_dedup_and_metadata_turn_state_e2e() {
    let _lock = WS_TEST_MUTEX.lock().await;
    let env = WsTestEnv::setup().await;
    let (up_url, up_mock) = spawn_mock_ws_upstream(MockWsTurn::Normal {
        resp_id: "resp_unused".into(),
        delta: "unused".into(),
        input_tokens: 1,
        output_tokens: 1,
        delay_before_complete_ms: 0,
        send_ping: false,
        close_after_ms: None,
    })
    .await;

    let gid = env
        .create_group("wave2b-ws-dedup", ModelAllowlist::default(), false, false)
        .await;
    let tid = env
        .create_team("Wave2BWsTeam", "wave2b-ws-team", &[gid])
        .await;
    let uid = env.create_user("wave2bws@corp.test", tid, 10).await;
    let raw_key = "sk-wave2b-ws-33333333333333333";
    let kid = env.create_api_key(uid, gid, raw_key).await;
    let aid = env
        .create_account(
            "wave2b-ws-acc",
            "apikey",
            json!({"api_key": "sk-w2b-ws", "base_url": up_url}),
            json!({}),
            1,
            5,
            &[gid],
        )
        .await;
    env.state.reload_scheduler_snapshot().await;

    // Turn 1: emits response.metadata with /headers/x-codex-turn-state, completes with resp_turn_1
    up_mock
        .push_turn(MockWsTurn::SendFramesThenWait {
            frames: vec![
                json!({
                    "type": "response.metadata",
                    "headers": { "x-codex-turn-state": "ts-meta-1" }
                }),
                json!({"type": "response.output_text.delta", "delta": "turn1-ok"}),
                json!({
                    "type": "response.completed",
                    "response": { "id": "resp_turn_1", "model": "gpt-5.4", "usage": {"input_tokens": 5, "output_tokens": 2} }
                }),
            ],
            delay_ms: 0,
            tail_frames: vec![],
            hold_until: None,
        })
        .await;
    // Turn 2: stale residual response.completed + response.cancelled(resp_turn_1) arrive BEFORE turn 2's response.created(resp_turn_2)!
    up_mock
        .push_turn(MockWsTurn::SendFramesThenWait {
            frames: vec![
                json!({
                    "type": "response.completed",
                    "response": { "id": "resp_turn_1", "model": "gpt-5.4", "usage": {"input_tokens": 5, "output_tokens": 2} }
                }),
                json!({
                    "type": "response.cancelled",
                    "response": { "id": "resp_turn_1", "model": "gpt-5.4" }
                }),
                json!({
                    "type": "response.created",
                    "response": { "id": "resp_turn_2", "model": "gpt-5.4" }
                }),
                json!({"type": "response.output_text.delta", "delta": "turn2-real"}),
                json!({
                    "type": "response.completed",
                    "response": { "id": "resp_turn_2", "model": "gpt-5.4", "usage": {"input_tokens": 7, "output_tokens": 3} }
                }),
            ],
            delay_ms: 0,
            tail_frames: vec![],
            hold_until: None,
        })
        .await;

    let mut ws = ws_client()
        .websocket(&env.ws_url)
        .header("User-Agent", "codex_cli_rs/0.180.0")
        .header("Authorization", format!("Bearer {raw_key}"))
        .header("session_id", "ws-meta-sess-1")
        .send()
        .await
        .unwrap()
        .into_websocket()
        .await
        .unwrap();

    ws.send(WreqWsMsg::text(
        json!({"type": "response.create", "model": "gpt-5.4", "input": "turn1"}).to_string(),
    ))
    .await
    .unwrap();
    let f1 = recv_ws_json_until_terminal(&mut ws).await;
    assert!(
        f1.iter().any(|f| f["response"]["id"] == "resp_turn_1"),
        "turn 1 must complete with resp_turn_1: {f1:?}"
    );
    assert!(
        env.state
            .caches
            .turn_state_provenance
            .iter()
            .any(|(k, v)| k.0 == kid && v == aid),
        "response.metadata /headers/x-codex-turn-state must populate turn_state_provenance"
    );

    ws.send(WreqWsMsg::text(
        json!({"type": "response.create", "model": "gpt-5.4", "input": "turn2"}).to_string(),
    ))
    .await
    .unwrap();
    let f2 = recv_ws_json_until_terminal(&mut ws).await;
    let f2_str = serde_json::to_string(&f2).unwrap();
    assert!(
        f2.iter().any(|f| f["response"]["id"] == "resp_turn_2") && f2_str.contains("turn2-real"),
        "stale residual resp_turn_1 frame must be ignored so turn 2 completes with resp_turn_2: {f2:?}"
    );
    let _ = ws.close(CloseCode::NORMAL, "").await;

    env.assert_ws_leases_zero(uid, &[kid], &[aid]).await;
    env.shutdown().await;
}

#[tokio::test]
async fn test_anti_ban_ws_convergence_double_layer_and_http_to_ws_infra_cookie_isolation() {
    let _lock = WS_TEST_MUTEX.lock().await;
    let (mock_url, mock_ws) = spawn_mock_ws_upstream(MockWsTurn::Normal {
        resp_id: "resp_ws_ab_1".into(),
        delta: "ok".into(),
        input_tokens: 10,
        output_tokens: 5,
        delay_before_complete_ms: 0,
        send_ping: false,
        close_after_ms: None,
    })
    .await;

    let ws_target = format!("{}/v1/responses", mock_url.replacen("http://", "ws://", 1));
    let env = WsTestEnv::setup_with_overrides(TestUpstreamOverrides {
        codex_ws_url: Some(ws_target.clone()),
        ..Default::default()
    })
    .await;
    {
        let mut s = (**env.state.settings.load()).clone();
        s.scheduler.weighted_enabled = false;
        env.state.settings.store(Arc::new(s));
    }

    let g1 = env.create_group("ws-ab-g1", ModelAllowlist::default(), false, false).await;
    let g2 = env.create_group("ws-ab-g2", ModelAllowlist::default(), false, false).await;
    let tid = env.create_team("WsAbTeam", "ws-ab-team", &[g1, g2]).await;
    let uid = env.create_user("wsab@corp.test", tid, 10).await;
    let k1 = "sk-ws-ab-11111111111111111111111";
    let k2 = "sk-ws-ab-22222222222222222222222";
    let kid1 = env.create_api_key(uid, g1, k1).await;
    let kid2 = env.create_api_key(uid, g2, k2).await;

    let a1 = env
        .create_account(
            "ws-ab-oauth-1",
            "oauth",
            json!({
                "access_token": "tok-ws-ab-1",
                "chatgpt_account_id": "acct_ws_ab_1",
                "plan_type": "pro"
            }),
            json!({
                "codex_fingerprint_mode": "session",
                "codex_fingerprint_seed": "11111111-2222-4333-8444-555555555555"
            }),
            1,
            5,
            &[g1],
        )
        .await;
    let a2 = env
        .create_account(
            "ws-ab-oauth-2",
            "oauth",
            json!({
                "access_token": "tok-ws-ab-2",
                "chatgpt_account_id": "acct_ws_ab_2",
                "plan_type": "pro"
            }),
            json!({
                "codex_fingerprint_mode": "session",
                "codex_fingerprint_seed": "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee"
            }),
            1,
            5,
            &[g2],
        )
        .await;

    // Seed infra cookies for account 1 from an HTTP response (including a disallowed `session` cookie).
    let mut set_cookie_hdrs = http::HeaderMap::new();
    set_cookie_hdrs.append(http::header::SET_COOKIE, HeaderValue::from_static("__cf_bm=cf_val_1; Path=/; Max-Age=600"));
    set_cookie_hdrs.append(http::header::SET_COOKIE, HeaderValue::from_static("__oailb=lb_val_1; Path=/; Max-Age=600"));
    set_cookie_hdrs.append(http::header::SET_COOKIE, HeaderValue::from_static("session=must_never_store; Path=/"));
    env.state.http_pool.record_infra_cookies_from_response(
        a1,
        None,
        "http://127.0.0.1:8080/backend-api/codex/responses",
        &set_cookie_hdrs,
    );
    assert!(
        env.state.http_pool.infra_cookie_header_for_request(a1, None, &ws_target).is_some(),
        "infra cookies recorded via HTTP must be readable for WS target of same account"
    );

    // 1. Account 1 WS handshake receives infra cookies (NO session cookie) & strips attestation/traceparent/tracestate/timing/parent-thread.
    let turn_meta = json!({
        "installation_id": "raw-inst",
        "workspaces": {"/tmp/secret": {"name": "hidden"}}
    })
    .to_string();
    let mut ws1 = ws_client()
        .websocket(&env.ws_url)
        .header("User-Agent", CODEX_UA)
        .header("Authorization", format!("Bearer {k1}"))
        .header("x-oai-attestation", "ws-secret-att")
        .header("traceparent", "00-11111111111111111111111111111111-2222222222222222-01")
        .header("tracestate", "vendor=secret")
        .header("x-responsesapi-include-timing-metrics", "true")
        .header("x-codex-parent-thread-id", "parent-123")
        .header("x-codex-turn-metadata", &turn_meta)
        .send()
        .await
        .unwrap()
        .into_websocket()
        .await
        .unwrap();

    // Send double-layer response.create containing client_metadata & prompt_cache_key at BOTH top-level and nested `response`.
    ws1.send(WreqWsMsg::text(
        json!({
            "type": "response.create",
            "model": "gpt-5.4",
            "prompt_cache_key": "raw-top-cache-key",
            "client_metadata": {
                "x-codex-installation-id": "raw-top-inst",
                "x-codex-turn-metadata": turn_meta
            },
            "response": {
                "model": "gpt-5.4",
                "input": "double layer",
                "prompt_cache_key": "raw-nested-cache-key",
                "client_metadata": {
                    "x-codex-installation-id": "raw-nested-inst",
                    "x-codex-turn-metadata": turn_meta
                }
            }
        })
        .to_string(),
    ))
    .await
    .unwrap();
    let f1 = recv_ws_json_until_terminal(&mut ws1).await;
    assert_eq!(f1.last().unwrap()["response"]["id"], "resp_ws_ab_1");
    let _ = ws1.close(CloseCode::NORMAL, "").await;

    let hs1 = mock_ws.recorded_handshakes().await.into_iter().next().unwrap();
    assert!(find_header(&hs1, "x-oai-attestation").is_none());
    assert!(find_header(&hs1, "traceparent").is_none());
    assert!(find_header(&hs1, "tracestate").is_none());
    assert!(find_header(&hs1, "x-responsesapi-include-timing-metrics").is_none());
    assert!(find_header(&hs1, "x-codex-parent-thread-id").is_none());
    let hs1_cookie = find_header(&hs1, "cookie").unwrap_or("");
    assert!(
        hs1_cookie.contains("__cf_bm=cf_val_1") && hs1_cookie.contains("__oailb=lb_val_1"),
        "account 1 WS handshake must replay HTTP-learned infra cookies: {hs1_cookie}"
    );
    assert!(
        !hs1_cookie.contains("must_never_store") && !hs1_cookie.contains("session="),
        "disallowed session cookie must NEVER be stored or replayed: {hs1_cookie}"
    );

    let sent_turns = mock_ws.received().await;
    let t1 = &sent_turns[0];
    let top_inst = t1["client_metadata"]["x-codex-installation-id"].as_str().unwrap_or("");
    let nested_inst = t1["response"]["client_metadata"]["x-codex-installation-id"].as_str().unwrap_or("");
    assert_ne!(top_inst, "raw-top-inst", "top-level client_metadata must be converged");
    assert_eq!(top_inst, nested_inst, "top-level and nested response installation_id must match");
    assert_eq!(
        t1["prompt_cache_key"].as_str(),
        t1["response"]["prompt_cache_key"].as_str(),
        "top-level and nested response prompt_cache_key must both be converged identically"
    );
    assert!(
        !t1["response"]["client_metadata"]["x-codex-turn-metadata"]
            .as_str()
            .unwrap_or("")
            .contains("workspaces"),
        "workspaces must be stripped from nested WS turn metadata"
    );

    // 2. Account 2 WS handshake MUST NOT receive Account 1's infra cookies.
    mock_ws.push_turn(MockWsTurn::Normal {
        resp_id: "resp_ws_ab_2".into(),
        delta: "ok2".into(),
        input_tokens: 10,
        output_tokens: 5,
        delay_before_complete_ms: 0,
        send_ping: false,
        close_after_ms: None,
    })
    .await;
    let mut ws2 = ws_client()
        .websocket(&env.ws_url)
        .header("User-Agent", CODEX_UA)
        .header("Authorization", format!("Bearer {k2}"))
        .send()
        .await
        .unwrap()
        .into_websocket()
        .await
        .unwrap();
    ws2.send(WreqWsMsg::text(
        json!({"type": "response.create", "model": "gpt-5.4", "input": "acc2"}).to_string(),
    ))
    .await
    .unwrap();
    let _ = recv_ws_json_until_terminal(&mut ws2).await;
    let _ = ws2.close(CloseCode::NORMAL, "").await;

    let all_hs = mock_ws.recorded_handshakes().await;
    let hs2 = all_hs.last().unwrap();
    let hs2_cookie = find_header(hs2, "cookie").unwrap_or("");
    assert!(
        !hs2_cookie.contains("cf_val_1") && !hs2_cookie.contains("lb_val_1"),
        "account 1 infra cookies MUST NOT leak to account 2: {hs2_cookie}"
    );

    env.assert_ws_leases_zero(uid, &[kid1, kid2], &[a1, a2]).await;
    env.shutdown().await;
}

#[tokio::test]
async fn test_sync24_ws_max_message_bytes_pre_send_reject_reuses_conn_and_zero_penalty() {
    let _serial = WS_TEST_MUTEX.lock().await;

    let handshakes = Arc::new(AtomicUsize::new(0));
    let upstream_msgs: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let hs_srv = handshakes.clone();
    let msgs_srv = upstream_msgs.clone();

    let mock_router = Router::new().route(
        "/backend-api/codex/responses",
        any(move |ws: WebSocketUpgrade| {
            let hs = hs_srv.clone();
            let msgs = msgs_srv.clone();
            async move {
                hs.fetch_add(1, Ordering::SeqCst);
                let mut resp = ws.on_upgrade(move |mut sock: AxumWebSocket| async move {
                    while let Some(Ok(frame)) = sock.recv().await {
                        if let AxumWsMsg::Text(t) = frame {
                            let v: Value = serde_json::from_str(&t).unwrap_or(Value::Null);
                            msgs.lock().await.push(v);
                            let completed = json!({
                                "type": "response.completed",
                                "response": {
                                    "id": "resp_ws_small_ok",
                                    "model": "gpt-5.4",
                                    "status": "completed",
                                    "usage": {"input_tokens": 8, "output_tokens": 4}
                                }
                            });
                            if sock
                                .send(AxumWsMsg::Text(completed.to_string().into()))
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                    }
                });
                resp.headers_mut().insert(
                    header::HeaderName::from_static("x-codex-websocket-max-message-bytes"),
                    HeaderValue::from_static("4096"),
                );
                resp
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let _mock_srv = tokio::spawn(async move {
        let _ = axum::serve(listener, mock_router).await;
    });

    let env = WsTestEnv::setup_with_overrides(TestUpstreamOverrides {
        codex_ws_url: Some(format!("ws://{addr}/backend-api/codex/responses")),
        ..Default::default()
    })
    .await;
    let gid = env
        .create_group("ws-maxmsg-g", ModelAllowlist::default(), false, true)
        .await;
    let tid = env.create_team("WsMaxMsgTeam", "ws-maxmsg-team", &[gid]).await;
    let uid = env.create_user("wsmax@corp.test", tid, 5).await;
    let raw_key = "sk-wsmax-11111111111111111111111";
    let kid = env.create_api_key(uid, gid, raw_key).await;
    let aid = env
        .create_account(
            "ws-maxmsg-oauth",
            "oauth",
            json!({
                "access_token": "tok-ws-maxmsg",
                "chatgpt_account_id": "acct_ws_maxmsg",
                "plan_type": "pro"
            }),
            json!({}),
            1,
            5,
            &[gid],
        )
        .await;

    let mut ws = ws_client()
        .websocket(&env.ws_url)
        .header("User-Agent", CODEX_UA)
        .header("Authorization", format!("Bearer {raw_key}"))
        .send()
        .await
        .unwrap()
        .into_websocket()
        .await
        .unwrap();

    // 1. Oversized turn (> 4096 bytes) must be rejected before forwarding to upstream.
    let big_input = "x".repeat(5000);
    ws.send(WreqWsMsg::text(
        json!({"type": "response.create", "model": "gpt-5.4", "input": big_input}).to_string(),
    ))
    .await
    .unwrap();
    let err_frames = recv_ws_json_until_terminal(&mut ws).await;
    let err_frame = err_frames.last().expect("expected terminal error frame");
    assert_eq!(err_frame["type"], "error");
    assert_eq!(err_frame["error"]["code"], "message_too_large");
    assert_eq!(err_frame["error"]["type"], "invalid_request_error");
    assert_eq!(
        upstream_msgs.lock().await.len(),
        0,
        "oversized WS frame must NEVER be forwarded to upstream"
    );

    // Zero account penalty & non-SLA 413 recorded in ops_error_logs
    let acc_status: String = sqlx::query_scalar("SELECT status FROM accounts WHERE id = $1")
        .bind(aid)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    assert_eq!(acc_status, "active");

    let mut saw_413 = false;
    for _ in 0..100 {
        let row = sqlx::query(
            "SELECT status_code, count_in_sla FROM ops_error_logs WHERE status_code = 413 LIMIT 1",
        )
        .fetch_optional(&env.state.db)
        .await
        .unwrap();
        if let Some(r) = row {
            assert_eq!(r.get::<i32, _>("status_code"), 413);
            assert!(!r.get::<bool, _>("count_in_sla"));
            saw_413 = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(saw_413, "message_too_large must record non-SLA 413 in ops_error_logs");

    // 2. Follow-up small turn on the SAME client WS connection succeeds & reuses upstream WS conn.
    ws.send(WreqWsMsg::text(
        json!({"type": "response.create", "model": "gpt-5.4", "input": "small ok"}).to_string(),
    ))
    .await
    .unwrap();
    let ok_frames = recv_ws_json_until_terminal(&mut ws).await;
    let ok_frame = ok_frames.last().expect("expected response.completed frame");
    assert_eq!(ok_frame["type"], "response.completed");
    assert_eq!(ok_frame["response"]["id"], "resp_ws_small_ok");
    assert_eq!(
        handshakes.load(Ordering::SeqCst),
        1,
        "healthy upstream WS connection must be checked back into pool and reused"
    );
    assert_eq!(upstream_msgs.lock().await.len(), 1);

    let _ = ws.close(CloseCode::NORMAL, "").await;
    env.assert_ws_leases_zero(uid, &[kid], &[aid]).await;
    env.shutdown().await;
}

#[tokio::test]
async fn test_ws_speculative_predial_sticky_reuse_escape_and_eviction_invariants() {
    let _lock = WS_TEST_MUTEX.lock().await;
    let env = WsTestEnv::setup().await;
    {
        let mut s = (**env.state.settings.load()).clone();
        s.scheduler.weighted_enabled = false;
        env.state.settings.store(Arc::new(s));
    }

    let (up1_url, up1) = spawn_mock_ws_upstream(MockWsTurn::Normal {
        resp_id: "resp_pd_up1".into(),
        delta: "From UP1".into(),
        input_tokens: 100,
        output_tokens: 20,
        delay_before_complete_ms: 0,
        send_ping: false,
        close_after_ms: None,
    })
    .await;
    let (up2_url, up2) = spawn_mock_ws_upstream(MockWsTurn::Normal {
        resp_id: "resp_pd_up2".into(),
        delta: "From UP2".into(),
        input_tokens: 100,
        output_tokens: 20,
        delay_before_complete_ms: 0,
        send_ping: false,
        close_after_ms: None,
    })
    .await;
    let gid = env
        .create_group("pd-group", ModelAllowlist::default(), false, false)
        .await;
    let tid = env.create_team("PdTeam", "pd-team", &[gid]).await;
    let uid = env.create_user("pd@test.local", tid, 10).await;
    let aid1 = env
        .create_account(
            "pd-acc-1",
            "apikey",
            json!({"api_key": "sk-pd-1", "base_url": up1_url}),
            json!({}),
            1,
            5,
            &[gid],
        )
        .await;
    let aid2 = env
        .create_account(
            "pd-acc-2",
            "apikey",
            json!({"api_key": "sk-pd-2", "base_url": up2_url}),
            json!({}),
            2,
            5,
            &[gid],
        )
        .await;
    let key1 = "sk-pd-k1-1111111111111111111111";
    let key2 = "sk-pd-k2-2222222222222222222222";
    let key3 = "sk-pd-k3-3333333333333333333333";
    let key_zero = "sk-pd-z0-0000000000000000000000";
    let kid1 = env.create_api_key(uid, gid, key1).await;
    let kid2 = env.create_api_key(uid, gid, key2).await;
    let kid3 = env.create_api_key(uid, gid, key3).await;
    let kid_zero = env.create_api_key(uid, gid, key_zero).await;
    sqlx::query("UPDATE api_keys SET quota_limit = 0 WHERE id = $1")
        .bind(kid_zero)
        .execute(&env.state.db)
        .await
        .unwrap();
    env.state.caches.auth_l1.invalidate_all();

    let pin_sticky = |state: AppState, sid: &str, aid: i64| {
        let sid = sid.to_string();
        async move {
            let mut h = axum::http::HeaderMap::new();
            h.insert("session-id", HeaderValue::from_str(&sid).unwrap());
            let sh = apicloud_openai::transform::derive_session_hash(&h, None).unwrap();
            let mut conn = state.redis.manager();
            let _: () = redis::cmd("SET")
                .arg(apicloud_redis::lua::sticky_session_key(gid, &sh))
                .arg(aid.to_string())
                .arg("EX")
                .arg(300)
                .query_async(&mut conn)
                .await
                .unwrap();
        }
    };

    // 0a. Cold account (`samples == 0, success_samples == 0`) MUST NOT trigger speculative pre-dial
    //     on WS upgrade. Hold the cold WS open while a concurrent control WS pinned to healthy `aid2`
    //     completes its full Redis-sticky + pre-dial path (zero-sleep deterministic barrier).
    let key_cold0 = "sk-pd-c0-5555555555555555555555";
    let key_cold_err = "sk-pd-ce-6666666666666666666666";
    let key_ctrl0 = "sk-pd-b0-7777777777777777777777";
    let key_ctrl1 = "sk-pd-b1-8888888888888888888888";
    let kid_cold0 = env.create_api_key(uid, gid, key_cold0).await;
    let kid_cold_err = env.create_api_key(uid, gid, key_cold_err).await;
    let kid_ctrl0 = env.create_api_key(uid, gid, key_ctrl0).await;
    let kid_ctrl1 = env.create_api_key(uid, gid, key_ctrl1).await;
    env.state.ewma.record_success(aid2, 150.0);
    pin_sticky(env.state.clone(), "pd-cold-zero", aid1).await;
    pin_sticky(env.state.clone(), "pd-ctrl-0", aid2).await;
    {
        let ws_cold = ws_client()
            .websocket(&env.ws_url)
            .header("User-Agent", CODEX_UA)
            .header("Authorization", format!("Bearer {key_cold0}"))
            .header("session-id", "pd-cold-zero")
            .send()
            .await
            .unwrap()
            .into_websocket()
            .await
            .unwrap();
        let ws_ctrl = ws_client()
            .websocket(&env.ws_url)
            .header("User-Agent", CODEX_UA)
            .header("Authorization", format!("Bearer {key_ctrl0}"))
            .header("session-id", "pd-ctrl-0")
            .send()
            .await
            .unwrap()
            .into_websocket()
            .await
            .unwrap();
        let mut ctrl_done = false;
        for _ in 0..100 {
            if !up2.recorded_handshakes().await.is_empty() {
                ctrl_done = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(ctrl_done, "control pre-dial to healthy aid2 must complete as deterministic barrier");
        assert_eq!(
            up1.recorded_handshakes().await.len(),
            0,
            "cold account with zero verified successes must NOT trigger speculative pre-dial"
        );
        let _ = ws_cold.close(CloseCode::NORMAL, "").await;
        let _ = ws_ctrl.close(CloseCode::NORMAL, "").await;
    }
    env.assert_ws_leases_zero(uid, &[kid_cold0, kid_ctrl0], &[aid1, aid2])
        .await;

    // 0b. Error-only cold account (`samples == 1, success_samples == 0`) MUST ALSO be blocked from
    //     speculative pre-dial (even though `samples > 0`), verified under the same control barrier.
    env.state.ws_pool.evict_all();
    let up2_before_0b = up2.recorded_handshakes().await.len();
    env.state.ewma.record_error(aid1);
    assert_eq!(env.state.ewma.get(aid1).samples, 1);
    assert_eq!(env.state.ewma.get(aid1).success_samples, 0);
    pin_sticky(env.state.clone(), "pd-cold-err", aid1).await;
    pin_sticky(env.state.clone(), "pd-ctrl-1", aid2).await;
    {
        let ws_cold = ws_client()
            .websocket(&env.ws_url)
            .header("User-Agent", CODEX_UA)
            .header("Authorization", format!("Bearer {key_cold_err}"))
            .header("session-id", "pd-cold-err")
            .send()
            .await
            .unwrap()
            .into_websocket()
            .await
            .unwrap();
        let ws_ctrl = ws_client()
            .websocket(&env.ws_url)
            .header("User-Agent", CODEX_UA)
            .header("Authorization", format!("Bearer {key_ctrl1}"))
            .header("session-id", "pd-ctrl-1")
            .send()
            .await
            .unwrap()
            .into_websocket()
            .await
            .unwrap();
        let mut ctrl_done = false;
        for _ in 0..100 {
            if up2.recorded_handshakes().await.len() > up2_before_0b {
                ctrl_done = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(ctrl_done, "control pre-dial to healthy aid2 must complete for 0b barrier");
        assert_eq!(
            up1.recorded_handshakes().await.len(),
            0,
            "error-only account (`success_samples == 0`) must NOT trigger speculative pre-dial"
        );
        let _ = ws_cold.close(CloseCode::NORMAL, "").await;
        let _ = ws_ctrl.close(CloseCode::NORMAL, "").await;
    }
    env.assert_ws_leases_zero(uid, &[kid_cold_err, kid_ctrl1], &[aid1, aid2])
        .await;
    env.state.ewma.reset_account(aid1);
    env.state.ws_pool.evict_all();

    // 1. Sticky hit on a verified healthy account (`success_samples >= 1`) pre-dials upstream BEFORE
    //    client sends first `response.create`, and first turn claims the warm socket with total
    //    upstream handshakes == 1 (zero duplicate dial).
    env.state.ewma.record_success(aid1, 150.0);
    pin_sticky(env.state.clone(), "pd-sticky-1", aid1).await;
    {
        let mut ws = ws_client()
            .websocket(&env.ws_url)
            .header("User-Agent", CODEX_UA)
            .header("Authorization", format!("Bearer {key1}"))
            .header("session-id", "pd-sticky-1")
            .send()
            .await
            .unwrap()
            .into_websocket()
            .await
            .unwrap();

        let mut warmed = false;
        for _ in 0..100 {
            if up1.recorded_handshakes().await.len() == 1 {
                warmed = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(warmed, "speculative pre-dial must warm upstream WS after upgrade before first turn");

        ws.send(WreqWsMsg::text(
            json!({"type": "response.create", "model": "gpt-5.4", "input": "claim warm"}).to_string(),
        ))
        .await
        .unwrap();
        let frames = recv_ws_json_until_terminal(&mut ws).await;
        assert_eq!(frames.last().unwrap()["response"]["id"], "resp_pd_up1");
        assert_eq!(
            up1.recorded_handshakes().await.len(),
            1,
            "first turn must reuse pre-dialed connection with zero duplicate upstream handshake"
        );
        let _ = ws.close(CloseCode::NORMAL, "").await;
    }

    // 1b. Speculative pre-dial handshake error MUST be discarded (never handed off to penalize a
    //     healthy account or bypass apply_h2_cooldowns = true); real turn dials fresh and succeeds.
    let key_err_drop = "sk-pd-ed-4444444444444444444444";
    let kid_err_drop = env.create_api_key(uid, gid, key_err_drop).await;
    env.state.ws_pool.evict_all();
    let up1_before_err = up1.recorded_handshakes().await.len();
    up1.push_handshake(MockWsHandshake::RejectHttp {
        status: 503,
        headers: vec![],
        body: "transient predial 503".into(),
    })
    .await;
    pin_sticky(env.state.clone(), "pd-err-discard", aid1).await;
    {
        let mut ws = ws_client()
            .websocket(&env.ws_url)
            .header("User-Agent", CODEX_UA)
            .header("Authorization", format!("Bearer {key_err_drop}"))
            .header("session-id", "pd-err-discard")
            .send()
            .await
            .unwrap()
            .into_websocket()
            .await
            .unwrap();

        let mut saw_predial_reject = false;
        for _ in 0..100 {
            if up1.recorded_handshakes().await.len() == up1_before_err + 1 {
                saw_predial_reject = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(saw_predial_reject, "expected speculative pre-dial attempt to hit mock 503");

        ws.send(WreqWsMsg::text(
            json!({"type": "response.create", "model": "gpt-5.4", "input": "real turn after predial err"})
                .to_string(),
        ))
        .await
        .unwrap();
        let frames = recv_ws_json_until_terminal(&mut ws).await;
        assert_eq!(
            frames.last().unwrap()["response"]["id"],
            "resp_pd_up1",
            "discarded speculative pre-dial error must let real turn dial aid1 fresh and succeed"
        );
        assert_eq!(
            up1.recorded_handshakes().await.len(),
            up1_before_err + 2,
            "real turn must perform its own fresh dial after speculative pre-dial error is discarded"
        );
        let ov_after: Option<chrono::DateTime<Utc>> =
            sqlx::query_scalar("SELECT overload_until FROM accounts WHERE id = $1")
                .bind(aid1)
                .fetch_one(&env.state.db)
                .await
                .unwrap();
        assert!(
            ov_after.is_none(),
            "discarded speculative pre-dial error must NEVER put healthy account into overload cooldown"
        );
        let ewma_after = env.state.ewma.get(aid1);
        assert_eq!(
            ewma_after.overload_count, 0,
            "discarded speculative pre-dial error must NOT pollute in-memory EWMA overload_count"
        );
        assert_eq!(
            ewma_after.overload_streak, 0,
            "discarded speculative pre-dial error must NOT pollute in-memory EWMA overload_streak"
        );
        let _ = ws.close(CloseCode::NORMAL, "").await;
    }

    // 2. Zero-quota blocked key MUST NOT trigger speculative pre-dial upstream handshakes.
    env.state.ws_pool.evict_all();
    let up2_before_zero = up2.recorded_handshakes().await.len();
    pin_sticky(env.state.clone(), "pd-zero-q", aid2).await;
    {
        let mut ws = ws_client()
            .websocket(&env.ws_url)
            .header("User-Agent", CODEX_UA)
            .header("Authorization", format!("Bearer {key_zero}"))
            .header("session-id", "pd-zero-q")
            .send()
            .await
            .unwrap()
            .into_websocket()
            .await
            .unwrap();
        ws.send(WreqWsMsg::text(
            json!({"type": "response.create", "model": "gpt-5.4", "input": "blocked"}).to_string(),
        ))
        .await
        .unwrap();
        let frames = recv_ws_json_until_terminal(&mut ws).await;
        assert_eq!(frames.last().unwrap()["error"]["code"], "ADMISSION_REJECTED");
        assert_eq!(
            up2.recorded_handshakes().await.len(),
            up2_before_zero,
            "zero-quota key must never trigger upstream speculative WS pre-dial"
        );
        let _ = ws.close(CloseCode::NORMAL, "").await;
    }

    // 3. `overload_streak >= 2` sticky hard-escape MUST skip pre-dialing the overloaded account
    //    and let the turn escape cleanly to aid2.
    env.state.ws_pool.evict_all();
    let up1_before_escape = up1.recorded_handshakes().await.len();
    env.state.ewma.record_overload(aid1);
    env.state.ewma.record_overload(aid1);
    pin_sticky(env.state.clone(), "pd-escape", aid1).await;
    {
        let mut ws = ws_client()
            .websocket(&env.ws_url)
            .header("User-Agent", CODEX_UA)
            .header("Authorization", format!("Bearer {key2}"))
            .header("session-id", "pd-escape")
            .send()
            .await
            .unwrap()
            .into_websocket()
            .await
            .unwrap();
        ws.send(WreqWsMsg::text(
            json!({"type": "response.create", "model": "gpt-5.4", "input": "escape"}).to_string(),
        ))
        .await
        .unwrap();
        let frames = recv_ws_json_until_terminal(&mut ws).await;
        assert_eq!(frames.last().unwrap()["response"]["id"], "resp_pd_up2");
        assert_eq!(
            up1.recorded_handshakes().await.len(),
            up1_before_escape,
            "overloaded sticky account (overload_streak >= 2) must not be speculatively pre-dialed"
        );
        let _ = ws.close(CloseCode::NORMAL, "").await;
    }

    // 4. Pool eviction (`eviction_epoch` bump) invalidates an already pre-dialed socket so the
    //    first turn redials fresh rather than reusing a pre-eviction connection.
    env.state.ws_pool.evict_all();
    let up2_before_evict = up2.recorded_handshakes().await.len();
    pin_sticky(env.state.clone(), "pd-evict", aid2).await;
    {
        let mut ws = ws_client()
            .websocket(&env.ws_url)
            .header("User-Agent", CODEX_UA)
            .header("Authorization", format!("Bearer {key3}"))
            .header("session-id", "pd-evict")
            .send()
            .await
            .unwrap()
            .into_websocket()
            .await
            .unwrap();

        let mut warmed = false;
        for _ in 0..100 {
            if up2.recorded_handshakes().await.len() == up2_before_evict + 1 {
                warmed = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(warmed, "expected pre-dial handshake to UP2 before eviction");

        // Trigger eviction_epoch bump (simulates ProxyEvict / EwmaReset / Settings reload)
        env.state.ws_pool.evict_all();

        ws.send(WreqWsMsg::text(
            json!({"type": "response.create", "model": "gpt-5.4", "input": "after evict"}).to_string(),
        ))
        .await
        .unwrap();
        let frames = recv_ws_json_until_terminal(&mut ws).await;
        assert_eq!(frames.last().unwrap()["response"]["id"], "resp_pd_up2");
        assert_eq!(
            up2.recorded_handshakes().await.len(),
            up2_before_evict + 2,
            "eviction_epoch bump must discard pre-eviction pre-dialed socket and redial fresh"
        );
        let _ = ws.close(CloseCode::NORMAL, "").await;
    }

    env.assert_ws_leases_zero(
        uid,
        &[
            kid1,
            kid2,
            kid3,
            kid_zero,
            kid_err_drop,
            kid_cold0,
            kid_cold_err,
            kid_ctrl0,
            kid_ctrl1,
        ],
        &[aid1, aid2],
    )
    .await;
    env.shutdown().await;
}

#[tokio::test]
async fn test_ws_ingress_multiplier_codex_metadata_and_rate_limits_e2e() {
    use sqlx::Row;
    let _lock = WS_TEST_MUTEX.lock().await;

    // Mock upstream WS emits `codex.response.metadata` (mixed-case headers), `codex.rate_limits`
    // (singular reset_at + sub-family), and `responsesapi.websocket_timing` before completing.
    let up_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let up_addr = up_listener.local_addr().unwrap();
    let up_router = Router::new().route(
        "/backend-api/codex/responses",
        get(move |ws: WebSocketUpgrade| async move {
            ws.on_upgrade(move |mut sock: AxumWebSocket| async move {
                while let Some(Ok(msg)) = sock.recv().await {
                    if let AxumWsMsg::Text(_) = msg {
                        let frames = vec![
                            json!({
                                "type": "codex.response.metadata",
                                "headers": {
                                    "X-Codex-Turn-State": "ts_codex_meta_1",
                                    "X-Models-Etag": "\"up-raw-ws-v1\"",
                                    "X-Model-Etag": "\"up-singular-ws-v1\""
                                }
                            }),
                            json!({
                                "type": "codex.response.metadata",
                                "headers": {
                                    "X-Model-Etag": "\"only-ws-per-model-v1\""
                                }
                            }),
                            json!({
                                "type": "responsesapi.websocket_timing",
                                "timing_metrics": {"connect_ms": 12}
                            }),
                            json!({
                                "type": "codex.rate_limits",
                                "plan_type": "Pro",
                                "rate_limits": {
                                    "primary": {"used_percent": 33.0, "window_minutes": 300, "reset_at": (Utc::now() + chrono::Duration::hours(5)).timestamp()},
                                    "secondary": {"used_percent": 44.0, "window_minutes": 10080, "reset_at": (Utc::now() + chrono::Duration::days(7)).timestamp()}
                                }
                            }),
                            json!({
                                "type": "codex.rate_limits",
                                "metered_limit_name": "codex-bengalfox",
                                "rate_limits": {
                                    "primary": {"used_percent": 55.0, "window_minutes": 300, "reset_at": (Utc::now() + chrono::Duration::hours(5)).timestamp()}
                                }
                            }),
                            json!({
                                "type": "response.created",
                                "response": {"id": "resp_codex_meta_1", "model": "gpt-5.4"}
                            }),
                            json!({
                                "type": "response.output_text.delta",
                                "delta": "ok"
                            }),
                            json!({
                                "type": "response.completed",
                                "response": {
                                    "id": "resp_codex_meta_1",
                                    "model": "gpt-5.4",
                                    "status": "completed",
                                    "usage": {"input_tokens": 12, "output_tokens": 4}
                                }
                            }),
                        ];
                        for f in frames {
                            if sock.send(AxumWsMsg::Text(f.to_string().into())).await.is_err() {
                                return;
                            }
                        }
                    }
                }
            })
        }),
    );
    let _up_srv = tokio::spawn(async move {
        let _ = axum::serve(up_listener, up_router).await;
    });

    let env = WsTestEnv::setup_with_overrides(TestUpstreamOverrides {
        codex_ws_url: Some(format!("ws://{up_addr}/backend-api/codex/responses")),
        ..Default::default()
    })
    .await;

    let gid = env
        .create_group("ws-mult-meta-pool", ModelAllowlist::default(), false, false)
        .await;
    let tid = env
        .create_team("WsMultMetaTeam", "ws-mult-meta-team", &[gid])
        .await;
    // concurrency_limit = 1 with default ws_ingress_max_conns_multiplier = 4 -> allows 4 idle WS sockets, 5th gets 429 + non-SLA audit
    let uid = env.create_user("wsmult@corp.test", tid, 1).await;
    let raw_key = "sk-wsmult-111111111111111111111111";
    let kid = env.create_api_key(uid, gid, raw_key).await;
    let aid = env
        .create_account(
            "ws-mult-oauth",
            "oauth",
            json!({
                "access_token": "tok-ws-mult",
                "refresh_token": "rt-ws-mult",
                "expires_at": (Utc::now() + chrono::Duration::hours(2)).to_rfc3339(),
                "chatgpt_account_id": "acct_ws_mult"
            }),
            json!({
                "codex_extra_limits": {
                    "codex_existing": {"primary_used_percent": 9.0}
                }
            }),
            1,
            10,
            &[gid],
        )
        .await;

    // 1. Default multiplier = 4 allows 4 idle WS connections even though concurrency_limit = 1
    let mut conns = Vec::new();
    for _ in 0..4 {
        let resp = ws_client()
            .websocket(&env.ws_url)
            .header("User-Agent", CODEX_UA)
            .header("Authorization", format!("Bearer {raw_key}"))
            .header("session-id", "sess-ws-meta-1")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::SWITCHING_PROTOCOLS);
        conns.push(resp.into_websocket().await.unwrap());
    }
    // 5th connection exceeds 1 * 4 = 4 -> 429 WS_INGRESS_LIMIT + debounced non-SLA ops_error_logs row
    let rej5 = ws_client()
        .websocket(&env.ws_url)
        .header("User-Agent", CODEX_UA)
        .header("Authorization", format!("Bearer {raw_key}"))
        .send()
        .await
        .unwrap();
    assert_eq!(rej5.status(), StatusCode::TOO_MANY_REQUESTS);

    let mut found_429_log = false;
    for _ in 0..100 {
        let row = sqlx::query(
            "SELECT status_code, count_in_sla FROM ops_error_logs WHERE api_key_id = $1 AND status_code = 429 ORDER BY created_at DESC LIMIT 1",
        )
        .bind(kid)
        .fetch_optional(&env.state.db)
        .await
        .unwrap();
        if let Some(r) = row {
            assert_eq!(r.get::<i32, _>("status_code"), 429);
            assert!(!r.get::<bool, _>("count_in_sla"), "WS_INGRESS_LIMIT 429 must be non-SLA");
            found_429_log = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(found_429_log, "WS_INGRESS_LIMIT 429 must be recorded in ops_error_logs");

    // 2. Seed `last_served_models_etag` + `models_l1` for this key, run a turn on conn[0], and verify:
    //    - `codex.response.metadata` rewrites `x-models-etag` to `"\"local-sha-gzip\""` and strips `X-Model-Etag`
    //    - `X-Codex-Turn-State` populates `turn_state_provenance`
    //    - `codex.rate_limits` persists primary 5h/7d + deep-merges `codex_bengalfox` while preserving `codex_existing`
    let key_hash = apicloud_core::crypto::hash_api_key(raw_key);
    let grp = env
        .state
        .caches
        .auth_l1
        .get(&key_hash)
        .map(|s| s.group.clone())
        .expect("auth_l1 must contain group snapshot after WS handshakes");
    let ckey = apicloud_openai::catalog::codex_manifest_cache_key(&grp, "0.180.0", "codex");
    let raw_etag = "\"local-sha\"".to_string();
    let rep_etag = "\"local-sha-gzip\"".to_string();
    env.state
        .models_l1
        .insert(ckey.clone(), (raw_etag.clone(), "{}".to_string()));
    env.state.last_served_models_etag.insert(
        (kid, apicloud_openai::catalog::group_policy_cache_hash(&grp)),
        apicloud_server::state::LastServedModelsEtag {
            cache_key: ckey,
            raw_etag,
            served_rep_etag: rep_etag.clone(),
        },
    );

    conns[0]
        .send(WreqWsMsg::text(
            json!({"type": "response.create", "model": "gpt-5.4", "input": "hello codex meta"})
                .to_string(),
        ))
        .await
        .unwrap();
    let frames = recv_ws_json_until_terminal(&mut conns[0]).await;
    assert_eq!(frames.last().unwrap()["type"], "response.completed");

    let meta_frames: Vec<&Value> = frames
        .iter()
        .filter(|f| f["type"] == "codex.response.metadata")
        .collect();
    assert_eq!(meta_frames.len(), 2, "both codex.response.metadata frames must be forwarded");
    assert_eq!(meta_frames[0]["headers"]["x-models-etag"], json!("\"local-sha-gzip\""));
    assert!(meta_frames[0]["headers"].get("X-Model-Etag").is_none());
    assert!(meta_frames[0]["headers"].get("x-model-etag").is_none());
    assert_eq!(
        meta_frames[1]["headers"]["X-Model-Etag"],
        json!("\"only-ws-per-model-v1\""),
        "WS metadata frame with standalone per-model X-Model-Etag must pass through untouched"
    );
    assert!(
        meta_frames[1]["headers"].get("x-models-etag").is_none(),
        "WS metadata frame with only X-Model-Etag must not have catalog x-models-etag injected"
    );

    // Wait for async `codex.rate_limits` persistence (primary + deep-merged sub-family)
    let mut persisted_rl = false;
    for _ in 0..100 {
        let extra: Value = sqlx::query_scalar("SELECT extra FROM accounts WHERE id = $1")
            .bind(aid)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
        if extra.get("codex_5h_used_percent").and_then(Value::as_f64) == Some(33.0)
            && extra.get("codex_7d_used_percent").and_then(Value::as_f64) == Some(44.0)
            && extra.get("codex_7d_window_minutes").and_then(Value::as_i64) == Some(10080)
            && extra.get("plan_type").and_then(Value::as_str) == Some("pro")
            && extra
                .pointer("/codex_extra_limits/codex_existing/primary_used_percent")
                .and_then(Value::as_f64)
                == Some(9.0)
            && extra
                .pointer("/codex_extra_limits/codex-bengalfox/primary_used_percent")
                .and_then(Value::as_f64)
                == Some(55.0)
            && extra
                .pointer("/codex_extra_limits/codex-bengalfox/primary_reset_at")
                .and_then(Value::as_i64)
                .is_some()
        {
            persisted_rl = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(
        persisted_rl,
        "WS codex.rate_limits must persist primary quota, plan_type, and deep-merged codex_extra_limits"
    );

    for ws in conns {
        let _ = ws.close(CloseCode::NORMAL, "").await;
    }
    env.assert_ws_leases_zero(uid, &[kid], &[aid]).await;
    env.shutdown().await;
}
