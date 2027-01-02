use apicloud_core::config::BootstrapConfig;
use apicloud_core::crypto::{encrypt_secret, hash_api_key};
use apicloud_core::domain::ModelAllowlist;
use apicloud_redis::lua::{
    account_concurrency_key, api_key_quota_key, user_concurrency_key, user_quota_key,
};
use apicloud_redis::state::{
    acquire_oauth_refresh_lock, release_oauth_refresh_lock, set_models_manifest_cache,
};
use apicloud_server::state::{AppState, OAuthRefreshOutcome, TestUpstreamOverrides};
use apicloud_server::{bootstrap_initial_admin_and_group, build_router, init_app_state};
use axum::Router;
use axum::body::Body;
use axum::extract::{ConnectInfo, State as AxumState};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, Request, StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::any;
use bytes::Bytes;
use chrono::{Duration, Utc};
use rust_decimal::Decimal;
use serde_json::{Value, json};
use sqlx::Row;
use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, Notify};
use tower::ServiceExt;

/// Process-local mutex serializing tests against the dedicated PG/Redis test databases so
/// parallel Tokio test threads never trample each other's truncated tables or Redis keys.
static TEST_MUTEX: Mutex<()> = Mutex::const_new(());
static INIT_DEBUG_TRACING: std::sync::Once = std::sync::Once::new();

fn ensure_debug_tracing() {
    INIT_DEBUG_TRACING.call_once(|| {
        let _ = tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::new("apicloud_server=debug"))
            .with_writer(std::io::sink)
            .try_init();
    });
}

const CODEX_UA: &str = "codex_cli_rs/0.177.3 (macOS; arm64) (codex-tui; 0.177.3)";
const OPENAI_PY_UA: &str = "OpenAI/Python 1.66.0";
const OPENAI_JS_UA: &str = "OpenAI/JS 4.86.1";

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
        .expect("TEST_DATABASE_URL must be explicitly set for gw_datapath_fault_tests");
    let test_redis_url = std::env::var("TEST_REDIS_URL")
        .expect("TEST_REDIS_URL must be explicitly set for gw_datapath_fault_tests");
    assert_safe_test_targets(&test_db_url, &test_redis_url);

    BootstrapConfig {
        server_host: "127.0.0.1".into(),
        server_port: 0,
        database_url: test_db_url,
        database_max_connections: 12,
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
        max_body_size_bytes: 2 * 1024 * 1024, // 2 MiB to exercise PAYLOAD_TOO_LARGE cleanly
        body_memory_budget_mb: 32,
        cors_allowed_origins: Vec::new(),
        public_base_url: None,
    }
}

struct TestEnv {
    state: AppState,
    app: Router,
    server_addr: SocketAddr,
    _server_handle: tokio::task::JoinHandle<()>,
}

impl TestEnv {
    async fn setup() -> Self {
        Self::setup_with_overrides(TestUpstreamOverrides::default()).await
    }

    async fn setup_with_overrides(overrides: TestUpstreamOverrides) -> Self {
        ensure_debug_tracing();
        let cfg = Arc::new(test_bootstrap_config());
        let state = init_app_state(cfg.clone(), Arc::new(|_| {}), false)
            .await
            .expect("init_app_state failed")
            .with_test_upstream_overrides(overrides);

        // Clean Redis cleanly via SCAN + DEL (never FLUSHDB/FLUSHALL)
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
        let server_addr = listener.local_addr().unwrap();
        let app_for_srv = app.clone();
        let handle = tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                app_for_srv.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await;
        });

        Self {
            state,
            app,
            server_addr,
            _server_handle: handle,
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
        self._server_handle.abort();
    }

    async fn create_group(&self, name: &str, opts: GroupOpts) -> i64 {
        let allowlist_json = serde_json::to_value(&opts.model_allowlist).unwrap();
        let gid: i64 = sqlx::query_scalar(
            r#"
            INSERT INTO groups (
                name, status, rate_multiplier, peak_rate_enabled, peak_start, peak_end,
                peak_rate_multiplier, rpm_limit, long_context_pricing_enabled, model_allowlist,
                codex_models_manifest_config, model_pricing_overrides,
                allow_image_generation, image_price_1k, image_price_2k, image_price_4k,
                allow_alpha_search, web_search_price_per_call,
                force_openai_fast, force_openai_ultrafast, free_openai_fast, require_oauth_only
            ) VALUES (
                $1, 'active', $2, $3, $4, $5,
                $6, $7, $8, $9,
                $10, $11,
                $12, $13, $14, $15,
                $16, $17,
                $18, $19, $20, $21
            ) RETURNING id
            "#,
        )
        .bind(name)
        .bind(opts.rate_multiplier)
        .bind(opts.peak_rate_enabled)
        .bind(opts.peak_start)
        .bind(opts.peak_end)
        .bind(opts.peak_rate_multiplier)
        .bind(opts.rpm_limit)
        .bind(opts.long_context_pricing_enabled)
        .bind(allowlist_json)
        .bind(opts.codex_models_manifest_config)
        .bind(opts.model_pricing_overrides)
        .bind(opts.allow_image_generation)
        .bind(opts.image_price_1k)
        .bind(opts.image_price_2k)
        .bind(opts.image_price_4k)
        .bind(opts.allow_alpha_search)
        .bind(opts.web_search_price_per_call)
        .bind(opts.force_openai_fast)
        .bind(opts.force_openai_ultrafast)
        .bind(opts.free_openai_fast)
        .bind(opts.require_oauth_only)
        .fetch_one(&self.state.db)
        .await
        .unwrap();
        gid
    }

    async fn create_team(&self, name: &str, slug: &str, group_ids: &[i64]) -> i64 {
        let default_gid = group_ids.first().copied();
        let tid: i64 = sqlx::query_scalar(
            r#"
            INSERT INTO teams (name, slug, status, join_policy, default_quota_7d, default_concurrency, default_group_id)
            VALUES ($1, $2, 'active', 'open', 100.0, 10, $3)
            RETURNING id
            "#,
        )
        .bind(name)
        .bind(slug)
        .bind(default_gid)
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

    #[allow(clippy::too_many_arguments)]
    async fn create_user(
        &self,
        email: &str,
        team_id: i64,
        status: &str,
        quota_1d: Option<Decimal>,
        quota_7d: Option<Decimal>,
        quota_total: Option<Decimal>,
        concurrency: i32,
        rpm_limit: Option<i32>,
    ) -> i64 {
        let uid: i64 = sqlx::query_scalar(
            r#"
            INSERT INTO users (
                email, username, password_hash, role, status,
                quota_limit_1d, quota_limit_7d, quota_limit_total,
                concurrency_limit, rpm_limit
            ) VALUES ($1, $2, 'dummy_hash', 'member', $3, $4, $5, $6, $7, $8)
            RETURNING id
            "#,
        )
        .bind(email)
        .bind(email.split('@').next().unwrap_or("user"))
        .bind(status)
        .bind(quota_1d)
        .bind(quota_7d)
        .bind(quota_total)
        .bind(concurrency)
        .bind(rpm_limit)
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

    #[allow(clippy::too_many_arguments)]
    async fn create_api_key(
        &self,
        user_id: i64,
        group_id: i64,
        raw_key: &str,
        status: &str,
        expires_at: Option<chrono::DateTime<Utc>>,
        rate_limit_1d: Option<Decimal>,
        ip_whitelist: Value,
        ip_blacklist: Value,
    ) -> i64 {
        let key_hash = hash_api_key(raw_key);
        let prefix = raw_key.chars().take(10).collect::<String>();
        let last4 = raw_key
            .chars()
            .rev()
            .take(4)
            .collect::<String>()
            .chars()
            .rev()
            .collect::<String>();
        let kid: i64 = sqlx::query_scalar(
            r#"
            INSERT INTO api_keys (
                user_id, group_id, name, key_hash, key_prefix, key_last4,
                status, expires_at, rate_limit_1d, ip_whitelist, ip_blacklist
            ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)
            RETURNING id
            "#,
        )
        .bind(user_id)
        .bind(group_id)
        .bind(format!("key-{last4}"))
        .bind(&key_hash[..])
        .bind(prefix)
        .bind(last4)
        .bind(status)
        .bind(expires_at)
        .bind(rate_limit_1d)
        .bind(ip_whitelist)
        .bind(ip_blacklist)
        .fetch_one(&self.state.db)
        .await
        .unwrap();
        kid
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
        proxy_id: Option<i64>,
        group_ids: &[i64],
    ) -> i64 {
        let enc = encrypt_secret(self.state.aes_key_ref(), &creds.to_string()).unwrap();
        let aid: i64 = sqlx::query_scalar(
            r#"
            INSERT INTO accounts (
                name, auth_type, status, credentials_encrypted, extra,
                proxy_id, priority, concurrency, schedulable
            ) VALUES ($1, $2, 'active', $3, $4, $5, $6, $7, TRUE)
            RETURNING id
            "#,
        )
        .bind(name)
        .bind(auth_type)
        .bind(enc)
        .bind(extra)
        .bind(proxy_id)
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

    async fn create_proxy(
        &self,
        name: &str,
        host: &str,
        port: i32,
        status: &str,
        fallback_mode: &str,
        backup_proxy_id: Option<i64>,
    ) -> i64 {
        let pid: i64 = sqlx::query_scalar(
            r#"
            INSERT INTO proxies (name, protocol, host, port, status, fallback_mode, backup_proxy_id)
            VALUES ($1, 'http', $2, $3, $4, $5, $6)
            RETURNING id
            "#,
        )
        .bind(name)
        .bind(host)
        .bind(port)
        .bind(status)
        .bind(fallback_mode)
        .bind(backup_proxy_id)
        .fetch_one(&self.state.db)
        .await
        .unwrap();
        self.state.reload_scheduler_snapshot().await;
        pid
    }

    async fn assert_zero_slots(&self, user_id: i64, api_key_id: i64, account_ids: &[i64]) {
        // Give any detached settle_now task a brief window to finish
        for _ in 0..30 {
            let mut conn = self.state.redis.manager();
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
            let k_inf: i64 = redis::cmd("ZCARD")
                .arg(format!("inflight:key:{api_key_id}"))
                .query_async(&mut conn)
                .await
                .unwrap();
            let mut acc_sum = 0i64;
            for &aid in account_ids {
                let c: i64 = redis::cmd("ZCARD")
                    .arg(account_concurrency_key(aid))
                    .query_async(&mut conn)
                    .await
                    .unwrap();
                acc_sum += c;
            }
            if u_conc == 0 && u_inf == 0 && k_inf == 0 && acc_sum == 0 {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        let mut conn = self.state.redis.manager();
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
        let k_inf: i64 = redis::cmd("ZCARD")
            .arg(format!("inflight:key:{api_key_id}"))
            .query_async(&mut conn)
            .await
            .unwrap();
        let mut acc_counts = Vec::new();
        for &aid in account_ids {
            let c: i64 = redis::cmd("ZCARD")
                .arg(account_concurrency_key(aid))
                .query_async(&mut conn)
                .await
                .unwrap();
            acc_counts.push((aid, c));
        }
        panic!(
            "Redis concurrency/inflight slot leak detected! user_conc={u_conc} user_inf={u_inf} key_inf={k_inf} accounts={acc_counts:?}"
        );
    }
}

struct GroupOpts {
    rate_multiplier: Decimal,
    peak_rate_enabled: bool,
    peak_start: Option<String>,
    peak_end: Option<String>,
    peak_rate_multiplier: Decimal,
    rpm_limit: Option<i32>,
    long_context_pricing_enabled: bool,
    model_allowlist: ModelAllowlist,
    codex_models_manifest_config: Value,
    model_pricing_overrides: Value,
    allow_image_generation: bool,
    image_price_1k: Decimal,
    image_price_2k: Decimal,
    image_price_4k: Decimal,
    allow_alpha_search: bool,
    web_search_price_per_call: Decimal,
    force_openai_fast: bool,
    force_openai_ultrafast: bool,
    free_openai_fast: bool,
    require_oauth_only: bool,
}

impl Default for GroupOpts {
    fn default() -> Self {
        Self {
            rate_multiplier: Decimal::ONE,
            peak_rate_enabled: false,
            peak_start: None,
            peak_end: None,
            peak_rate_multiplier: Decimal::ONE,
            rpm_limit: None,
            long_context_pricing_enabled: true,
            model_allowlist: ModelAllowlist::default(),
            codex_models_manifest_config: json!({"enabled":false,"account_ids":[],"fallback_to_scheduler":true}),
            model_pricing_overrides: json!({}),
            allow_image_generation: false,
            image_price_1k: Decimal::new(4, 2),
            image_price_2k: Decimal::new(8, 2),
            image_price_4k: Decimal::new(16, 2),
            allow_alpha_search: false,
            web_search_price_per_call: Decimal::new(1, 2),
            force_openai_fast: false,
            force_openai_ultrafast: false,
            free_openai_fast: false,
            require_oauth_only: false,
        }
    }
}

// =============================================================================
// Programmable Mock OpenAI HTTP/SSE Fault-Injection Upstream
// =============================================================================

#[derive(Debug, Clone)]
struct RecordedReq {
    path: String,
    headers: Vec<(String, String)>,
    body: Bytes,
}

impl RecordedReq {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }

    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

#[derive(Clone)]
enum MockAction {
    JsonOk {
        body: Value,
        headers: Vec<(String, String)>,
        delay_ms: u64,
    },
    Raw {
        status: u16,
        headers: Vec<(String, String)>,
        body: Bytes,
        delay_ms: u64,
    },
    Sse {
        headers: Vec<(String, String)>,
        /// (delay_ms_before_chunk, chunk_bytes)
        chunks: Vec<(u64, Bytes)>,
        /// If true, emit an io::Error mid-stream after sending `chunks`
        abort_after_chunks: bool,
    },
    /// Send HTTP 200 SSE headers immediately, then immediately emit an io::Error on the first chunk
    /// (exercises staging read error -> overload failover at L1503-1505).
    SseImmediateReadErr,
    /// Deterministic Notify-gated SSE stream for testing post-disconnect shutdown cancellation.
    SseControlled {
        first_chunk: Bytes,
        second_chunk: Bytes,
        send_second: Arc<Notify>,
        second_sent: Arc<Notify>,
        release_end: Arc<Notify>,
    },
    /// Send HTTP 200 JSON headers immediately, then stream the JSON body after `delay_ms`
    /// so the gateway enters the detached non-stream `bg_tasks` reader before client TCP drop (R2-186).
    DelayedBodyJson {
        body: Value,
        delay_ms: u64,
    },
    /// Send HTTP 200 JSON headers immediately, then abort the response body mid-transfer.
    AbortBodyAfterHeaders,
}

#[derive(Clone)]
struct MockState {
    queue: Arc<Mutex<VecDeque<MockAction>>>,
    default_action: Arc<Mutex<MockAction>>,
    recorded: Arc<Mutex<Vec<RecordedReq>>>,
    hits: Arc<AtomicUsize>,
}

impl MockState {
    fn new(default_action: MockAction) -> Self {
        Self {
            queue: Arc::new(Mutex::new(VecDeque::new())),
            default_action: Arc::new(Mutex::new(default_action)),
            recorded: Arc::new(Mutex::new(Vec::new())),
            hits: Arc::new(AtomicUsize::new(0)),
        }
    }

    async fn push(&self, action: MockAction) {
        self.queue.lock().await.push_back(action);
    }

    async fn clear_queue(&self) {
        self.queue.lock().await.clear();
    }

    async fn recorded_requests(&self) -> Vec<RecordedReq> {
        self.recorded.lock().await.clone()
    }

    fn hit_count(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }
}

async fn mock_handler(
    AxumState(ms): AxumState<MockState>,
    req: Request<Body>,
) -> axum::response::Response {
    let path = req.uri().path().to_string();
    let headers: Vec<(String, String)> = req
        .headers()
        .iter()
        .filter_map(|(k, v)| v.to_str().ok().map(|s| (k.as_str().to_string(), s.to_string())))
        .collect();
    let body = axum::body::to_bytes(req.into_body(), 16 * 1024 * 1024)
        .await
        .unwrap_or_default();

    ms.hits.fetch_add(1, Ordering::SeqCst);
    ms.recorded.lock().await.push(RecordedReq {
        path,
        headers,
        body,
    });

    let action = {
        let mut q = ms.queue.lock().await;
        if let Some(a) = q.pop_front() {
            a
        } else {
            ms.default_action.lock().await.clone()
        }
    };

    match action {
        MockAction::JsonOk {
            body,
            headers,
            delay_ms,
        } => {
            if delay_ms > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
            }
            let mut resp = (StatusCode::OK, axum::Json(body)).into_response();
            for (k, v) in headers {
                if let (Ok(hn), Ok(hv)) = (
                    HeaderName::from_bytes(k.as_bytes()),
                    HeaderValue::from_str(&v),
                ) {
                    resp.headers_mut().insert(hn, hv);
                }
            }
            resp
        }
        MockAction::Raw {
            status,
            headers,
            body,
            delay_ms,
        } => {
            if delay_ms > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
            }
            let mut builder = axum::response::Response::builder()
                .status(StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR));
            for (k, v) in headers {
                builder = builder.header(k, v);
            }
            builder.body(Body::from(body)).unwrap()
        }
        MockAction::Sse {
            headers,
            chunks,
            abort_after_chunks,
        } => {
            let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(32);
            tokio::spawn(async move {
                for (delay_ms, chunk) in chunks {
                    if delay_ms > 0 {
                        tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                    }
                    if tx.send(Ok(chunk)).await.is_err() {
                        return;
                    }
                }
                if abort_after_chunks {
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    let _ = tx
                        .send(Err(std::io::Error::new(
                            std::io::ErrorKind::ConnectionReset,
                            "simulated upstream mid-stream TCP reset",
                        )))
                        .await;
                }
            });
            let mut builder = axum::response::Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "text/event-stream");
            for (k, v) in headers {
                builder = builder.header(k, v);
            }
            builder
                .body(Body::from_stream(tokio_stream::wrappers::ReceiverStream::new(
                    rx,
                )))
                .unwrap()
        }
        MockAction::SseImmediateReadErr => {
            let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(4);
            tokio::spawn(async move {
                let _ = tx
                    .send(Err(std::io::Error::new(
                        std::io::ErrorKind::ConnectionReset,
                        "simulated immediate SSE staging reset",
                    )))
                    .await;
            });
            axum::response::Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "text/event-stream")
                .body(Body::from_stream(tokio_stream::wrappers::ReceiverStream::new(
                    rx,
                )))
                .unwrap()
        }
        MockAction::SseControlled {
            first_chunk,
            second_chunk,
            send_second,
            second_sent,
            release_end,
        } => {
            let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(8);
            tokio::spawn(async move {
                if tx.send(Ok(first_chunk)).await.is_err() {
                    return;
                }
                send_second.notified().await;
                // Send several chunks spaced slightly apart so Hyper observes the broken client TCP
                // pipe, drops the downstream receiver, and flips gateway `client_alive = false`.
                for _ in 0..4 {
                    if tx.send(Ok(second_chunk.clone())).await.is_err() {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
                second_sent.notify_one();
                release_end.notified().await;
            });
            axum::response::Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "text/event-stream")
                .body(Body::from_stream(tokio_stream::wrappers::ReceiverStream::new(
                    rx,
                )))
                .unwrap()
        }
        MockAction::DelayedBodyJson { body, delay_ms } => {
            let payload = Bytes::from(body.to_string());
            let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(4);
            tokio::spawn(async move {
                if delay_ms > 0 {
                    tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                }
                let _ = tx.send(Ok(payload)).await;
            });
            axum::response::Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from_stream(tokio_stream::wrappers::ReceiverStream::new(
                    rx,
                )))
                .unwrap()
        }
        MockAction::AbortBodyAfterHeaders => {
            let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(4);
            tokio::spawn(async move {
                let _ = tx.send(Ok(Bytes::from_static(b"{\"partial\":"))).await;
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                let _ = tx
                    .send(Err(std::io::Error::new(
                        std::io::ErrorKind::ConnectionReset,
                        "simulated upstream body abort",
                    )))
                    .await;
            });
            axum::response::Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from_stream(tokio_stream::wrappers::ReceiverStream::new(
                    rx,
                )))
                .unwrap()
        }
    }
}

async fn spawn_mock_upstream(default_action: MockAction) -> (String, MockState) {
    let ms = MockState::new(default_action);
    let router = Router::new()
        .fallback(any(mock_handler))
        .with_state(ms.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    (format!("http://{addr}"), ms)
}

/// Raw TCP fault injector that accepts connections and immediately resets/drops them without
/// writing any HTTP response headers (simulating hard TCP crash/network partition).
async fn spawn_tcp_reset_upstream() -> (String, Arc<AtomicUsize>) {
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_c = hits.clone();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            hits_c.fetch_add(1, Ordering::SeqCst);
            let mut buf = [0u8; 512];
            let _ = tokio::time::timeout(
                std::time::Duration::from_millis(200),
                stream.read(&mut buf),
            )
            .await;
            drop(stream);
        }
    });
    (format!("http://{addr}"), hits)
}

fn ok_response_json(id: &str, model: &str, input: i64, output: i64, cached: i64) -> Value {
    json!({
        "id": id,
        "object": "response",
        "status": "completed",
        "model": model,
        "output": [{
            "type": "message",
            "role": "assistant",
            "content": [{"type": "output_text", "text": "hello"}]
        }],
        "usage": {
            "input_tokens": input,
            "output_tokens": output,
            "input_tokens_details": { "cached_tokens": cached }
        }
    })
}

fn ok_sse_chunks(id: &str, text: &str, input: i64, output: i64, cached: i64) -> Vec<(u64, Bytes)> {
    vec![
        (
            0,
            Bytes::from(format!(
                "event: response.created\ndata: {{\"type\":\"response.created\",\"response\":{{\"id\":\"{id}\"}}}}\n\n"
            )),
        ),
        (
            10,
            Bytes::from(format!(
                "event: response.output_text.delta\ndata: {{\"type\":\"response.output_text.delta\",\"delta\":\"{text}\"}}\n\n"
            )),
        ),
        (
            10,
            Bytes::from(format!(
                "event: response.completed\ndata: {{\"type\":\"response.completed\",\"response\":{{\"id\":\"{id}\",\"status\":\"completed\",\"usage\":{{\"input_tokens\":{input},\"output_tokens\":{output},\"input_tokens_details\":{{\"cached_tokens\":{cached}}}}}}}}}\n\n"
            )),
        ),
        (0, Bytes::from_static(b"data: [DONE]\n\n")),
    ]
}

async fn send_req(
    app: &Router,
    method: Method,
    uri: &str,
    headers: &[(&str, &str)],
    body: Bytes,
) -> (StatusCode, HeaderMap, Bytes) {
    let mut builder = Request::builder().method(method).uri(uri);
    for &(k, v) in headers {
        builder = builder.header(k, v);
    }
    let mut req = builder.body(Body::from(body)).unwrap();
    req.extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 12345))));
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let resp_headers = resp.headers().clone();
    let bytes = axum::body::to_bytes(resp.into_body(), 16 * 1024 * 1024)
        .await
        .unwrap();
    (status, resp_headers, bytes)
}

async fn send_json(
    app: &Router,
    method: Method,
    uri: &str,
    headers: &[(&str, &str)],
    body: Option<Value>,
) -> (StatusCode, HeaderMap, Value) {
    let mut hdrs = headers.to_vec();
    let raw = if let Some(b) = body {
        hdrs.push(("content-type", "application/json"));
        Bytes::from(b.to_string())
    } else {
        Bytes::new()
    };
    let (st, rh, bytes) = send_req(app, method, uri, &hdrs, raw).await;
    let val = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| json!({"_raw": String::from_utf8_lossy(&bytes).to_string()}));
    (st, rh, val)
}

// =============================================================================
// Test 1: Client Gate, Endpoint Blocks, Key Auth Boundaries, Pre-Auth Middleware & Introspection
// =============================================================================

#[tokio::test]
async fn test_client_and_endpoint_gate_and_auth_boundaries() {
    let _lock = TEST_MUTEX.lock().await;
    let env = TestEnv::setup().await;

    let gid1 = env.create_group("pool-1", GroupOpts::default()).await;
    let gid2 = env.create_group("pool-2", GroupOpts::default()).await;
    let tid1 = env.create_team("Team1", "team-1", &[gid1]).await;
    let _tid2 = env.create_team("Team2", "team-2", &[gid2]).await;

    let uid = env
        .create_user(
            "alice@corp.test",
            tid1,
            "active",
            Some(Decimal::from(50)),
            Some(Decimal::from(100)),
            None,
            5,
            None,
        )
        .await;

    let active_key = "sk-test-active-key-1111111111111111";
    let disabled_key = "sk-test-disabled-key-22222222222222";
    let expired_key = "sk-test-expired-key-333333333333333";
    let cross_pool_key = "sk-test-cross-pool-key-444444444444";
    let ip_acl_key = "sk-test-ip-acl-key-5555555555555555";

    let _k_active = env
        .create_api_key(uid, gid1, active_key, "active", None, None, json!([]), json!([]))
        .await;
    let _k_dis = env
        .create_api_key(uid, gid1, disabled_key, "disabled", None, None, json!([]), json!([]))
        .await;
    let _k_exp = env
        .create_api_key(
            uid,
            gid1,
            expired_key,
            "active",
            Some(Utc::now() - Duration::hours(1)),
            None,
            json!([]),
            json!([]),
        )
        .await;
    // Key points to gid2 which Team1 does NOT have access to!
    let _k_cross = env
        .create_api_key(uid, gid2, cross_pool_key, "active", None, None, json!([]), json!([]))
        .await;
    let _k_acl = env
        .create_api_key(
            uid,
            gid1,
            ip_acl_key,
            "active",
            None,
            None,
            json!(["198.51.100.0/24"]),
            json!(["198.51.100.99"]),
        )
        .await;

    // 1. Blocked Anthropic endpoints (exempt from pre-auth middleware, return 403 CLIENT_NOT_ALLOWED)
    for ep in [
        "/v1/messages",
        "/messages",
        "/v1/messages/count_tokens",
        "/messages/count_tokens",
    ] {
        let (st, _, v) = send_json(
            &env.app,
            Method::POST,
            ep,
            &[("user-agent", "claude-code/1.0")],
            Some(json!({"model":"claude-3-7-sonnet","messages":[]})),
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN, "{ep}: {v}");
        assert_eq!(v["error"]["code"], "CLIENT_NOT_ALLOWED");
    }

    // Silent Codex telemetry endpoint returns 204
    let (st, _, _) = send_req(
        &env.app,
        Method::POST,
        "/v1/analytics/codex/turn-costs",
        &[],
        Bytes::from_static(b"{}"),
    )
    .await;
    assert_eq!(st, StatusCode::NO_CONTENT);

    // 2. Client gate rejections: curl, browser, unknown, empty UA, F-036 spoofed empty UA + originator, R2-233 spoofed trailer
    let blocked_clients: Vec<Vec<(&str, &str)>> = vec![
        vec![("user-agent", "curl/8.7.1")],
        vec![("user-agent", "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) Chrome/130.0.0.0")],
        vec![("user-agent", "python-requests/2.32.0")],
        vec![],
        vec![("originator", "codex_cli_rs")], // F-036
        vec![("user-agent", "mybot/1.0 (codex-tui; 0.1.0)")], // R2-233
    ];
    for extra in blocked_clients {
        let mut hdrs = extra.clone();
        let auth_val = format!("Bearer {active_key}");
        hdrs.push(("authorization", &auth_val));
        let (st, _, v) = send_json(&env.app, Method::GET, "/v1/models", &hdrs, None).await;
        assert_eq!(st, StatusCode::FORBIDDEN, "expected 403 for {extra:?}, got {v}");
        assert_eq!(v["error"]["code"], "CLIENT_NOT_ALLOWED");
    }

    // 3. Allowed clients: Codex CLI, Electron Codex VSCode, OpenAI Python SDK, OpenAI Stainless TS SDK
    let auth_active = format!("Bearer {active_key}");
    let allowed_clients: Vec<Vec<(&str, &str)>> = vec![
        vec![("user-agent", CODEX_UA), ("authorization", &auth_active)],
        vec![
            ("user-agent", "codex_vscode/0.1.0 (Macintosh; Chrome/130.0 Electron/33.0)"),
            ("originator", "codex_vscode"),
            ("authorization", &auth_active),
        ],
        vec![("user-agent", OPENAI_PY_UA), ("authorization", &auth_active)],
        vec![
            ("user-agent", "openai-custom/2.0.0"),
            ("x-stainless-lang", "typescript"),
            ("x-api-key", active_key),
        ],
    ];
    for hdrs in allowed_clients {
        let (st, _, v) = send_json(&env.app, Method::GET, "/v1/models", &hdrs, None).await;
        assert_eq!(st, StatusCode::OK, "expected 200 for {hdrs:?}, got {v}");
    }

    // 4. Auth failure cases: missing key, invalid key, disabled key, expired key, cross-pool key
    let (st, _, v) = send_json(
        &env.app,
        Method::GET,
        "/v1/models",
        &[("user-agent", CODEX_UA)],
        None,
    )
    .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED, "{v}");
    assert_eq!(v["error"]["code"], "API_KEY_REQUIRED");

    for (label, key, expected_status) in [
        ("bogus", "sk-nonexistent-key-0000000000000000", StatusCode::UNAUTHORIZED),
        ("disabled", disabled_key, StatusCode::FORBIDDEN),
        ("expired", expired_key, StatusCode::FORBIDDEN),
        ("cross_pool", cross_pool_key, StatusCode::FORBIDDEN),
    ] {
        let auth = format!("Bearer {key}");
        let (st, _, v) = send_json(
            &env.app,
            Method::GET,
            "/v1/models",
            &[("user-agent", CODEX_UA), ("authorization", &auth)],
            None,
        )
        .await;
        assert_eq!(st, expected_status, "{label} expected {expected_status}, got {st}: {v}");
    }

    // IP whitelist / blacklist enforcement
    let auth_acl = format!("Bearer {ip_acl_key}");
    let (st, _, _) = send_json(
        &env.app,
        Method::GET,
        "/v1/models",
        &[
            ("user-agent", CODEX_UA),
            ("authorization", &auth_acl),
            ("x-real-ip", "203.0.113.5"),
        ],
        None,
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN, "non-whitelisted IP must be blocked");

    let (st, _, _) = send_json(
        &env.app,
        Method::GET,
        "/v1/models",
        &[
            ("user-agent", CODEX_UA),
            ("authorization", &auth_acl),
            ("x-real-ip", "198.51.100.99"),
        ],
        None,
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN, "blacklisted IP must be blocked");

    let (st, _, _) = send_json(
        &env.app,
        Method::GET,
        "/v1/models",
        &[
            ("user-agent", CODEX_UA),
            ("authorization", &auth_acl),
            ("x-real-ip", "198.51.100.42"),
        ],
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "whitelisted non-blacklisted IP must pass");

    // 5. Pre-auth middleware rejects Content-Length > max_body_size_bytes BEFORE body buffering (R2-004)
    let (st, _, v) = send_json(
        &env.app,
        Method::POST,
        "/v1/responses",
        &[
            ("user-agent", CODEX_UA),
            ("authorization", &auth_active),
            ("content-length", "99999999"),
        ],
        None,
    )
    .await;
    assert_eq!(st, StatusCode::PAYLOAD_TOO_LARGE, "{v}");
    assert_eq!(v["error"]["code"], "PAYLOAD_TOO_LARGE");

    // 6. POST /v1/responses/input_tokens: valid, non-object rejected, duplicate key rejected (R2-120)
    let (st, _, v) = send_json(
        &env.app,
        Method::POST,
        "/v1/responses/input_tokens",
        &[("user-agent", CODEX_UA), ("authorization", &auth_active)],
        Some(json!({"model": "gpt-5.4", "input": "hello world from apicloud"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert!(v["input_tokens"].as_i64().unwrap_or(0) > 0);

    let (st, _, _) = send_req(
        &env.app,
        Method::POST,
        "/v1/responses/input_tokens",
        &[
            ("user-agent", CODEX_UA),
            ("authorization", &auth_active),
            ("content-type", "application/json"),
        ],
        Bytes::from_static(b"123"),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "R2-120: non-object input_tokens must be 400");

    let (st, _, _) = send_req(
        &env.app,
        Method::POST,
        "/v1/responses/input_tokens",
        &[
            ("user-agent", CODEX_UA),
            ("authorization", &auth_active),
            ("content-type", "application/json"),
        ],
        Bytes::from_static(br#"{"input":"a","input":"b"}"#),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "R2-120: duplicate key in input_tokens must be 400");

    // 7. Key self-introspection endpoints (/v1/usage, /v1/usage/errors, /v1/sub2api/billing) (R2-012, F-037)
    let (st, _, usage_v) = send_json(
        &env.app,
        Method::GET,
        "/v1/usage?days=7",
        &[("user-agent", CODEX_UA), ("authorization", &auth_active)],
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{usage_v}");
    assert!(
        usage_v.get("user_quota").is_none(),
        "R2-012: /v1/usage must strip cross-key user_quota"
    );

    let (st, _, _) = send_json(
        &env.app,
        Method::GET,
        "/v1/usage?days=0",
        &[("user-agent", CODEX_UA), ("authorization", &auth_active)],
        None,
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    let (st, _, _) = send_json(
        &env.app,
        Method::GET,
        "/v1/usage?days=91",
        &[("user-agent", CODEX_UA), ("authorization", &auth_active)],
        None,
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    // Disabled key blocked on /v1/usage and /v1/sub2api/billing (R2-012)
    let auth_dis = format!("Bearer {disabled_key}");
    for ep in ["/v1/usage", "/v1/usage/errors", "/v1/sub2api/billing"] {
        let (st, _, _) = send_json(
            &env.app,
            Method::GET,
            ep,
            &[("user-agent", CODEX_UA), ("authorization", &auth_dis)],
            None,
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN, "R2-012: disabled key must be blocked on {ep}");
    }

    // F-037: huge page overflow on /v1/usage/errors must not panic
    for range in ["24h", "7d", "30d"] {
        let (st, _, err_v) = send_json(
            &env.app,
            Method::GET,
            &format!("/v1/usage/errors?range={range}&page=9223372036854775807&page_size=50"),
            &[("user-agent", CODEX_UA), ("authorization", &auth_active)],
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{err_v}");
        assert!(err_v["items"].is_array());
    }

    let (st, _, bill_v) = send_json(
        &env.app,
        Method::GET,
        "/v1/sub2api/billing",
        &[("user-agent", CODEX_UA), ("authorization", &auth_active)],
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{bill_v}");
    assert_eq!(bill_v["object"], "apicloud.key_billing");
    assert_eq!(bill_v["timezone"], "Asia/Shanghai");

    env.shutdown().await;
}

// =============================================================================
// Test 2: /v1/models Cache (ETag 304, L1/L2, Group Allowlist, Codex Manifest & Single Model)
// =============================================================================

#[tokio::test]
async fn test_models_cache_allowlist_and_single_model() {
    let _lock = TEST_MUTEX.lock().await;
    let env = TestEnv::setup().await;

    let gid = env
        .create_group(
            "filtered-models-pool",
            GroupOpts {
                model_allowlist: ModelAllowlist {
                    enabled: true,
                    models: vec!["gpt-5.4*".into(), "gpt-4o".into()],
                },
                ..Default::default()
            },
        )
        .await;
    let tid = env.create_team("ModelsTeam", "models-team", &[gid]).await;
    let uid = env
        .create_user(
            "models@corp.test",
            tid,
            "active",
            None,
            Some(Decimal::from(50)),
            None,
            5,
            None,
        )
        .await;
    let key = "sk-models-test-key-111111111111111";
    let _kid = env
        .create_api_key(uid, gid, key, "active", None, None, json!([]), json!([]))
        .await;
    let auth = format!("Bearer {key}");

    // 1. Standard /v1/models filtered by allowlist + ETag + 304 Not Modified (R2-130)
    let (st, hdrs, body) = send_json(
        &env.app,
        Method::GET,
        "/v1/models",
        &[("user-agent", OPENAI_PY_UA), ("authorization", &auth)],
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(body["object"], "list");
    let data = body["data"].as_array().unwrap();
    assert!(!data.is_empty());
    assert!(data.iter().all(|m| {
        let id = m["id"].as_str().unwrap_or("");
        id.starts_with("gpt-5.4") || id == "gpt-4o"
    }));
    let etag = hdrs.get(header::ETAG).unwrap().to_str().unwrap().to_string();
    assert_eq!(
        hdrs.get(header::CACHE_CONTROL).and_then(|v| v.to_str().ok()),
        Some("private, no-store")
    );
    assert_eq!(
        hdrs.get(header::VARY).and_then(|v| v.to_str().ok()),
        Some("Authorization, x-api-key, Accept-Encoding")
    );

    // Weak ETag conditional GET -> 304 Not Modified
    let weak_etag = format!("W/{etag}");
    let (st304, _, raw304) = send_req(
        &env.app,
        Method::GET,
        "/v1/models",
        &[
            ("user-agent", OPENAI_PY_UA),
            ("authorization", &auth),
            ("if-none-match", &weak_etag),
        ],
        Bytes::new(),
    )
    .await;
    assert_eq!(st304, StatusCode::NOT_MODIFIED);
    assert!(raw304.is_empty());

    // 2. Single model endpoint: allowed vs disallowed vs missing
    let (st, _, single_ok) = send_json(
        &env.app,
        Method::GET,
        "/v1/models/gpt-4o",
        &[("user-agent", CODEX_UA), ("authorization", &auth)],
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{single_ok}");
    assert_eq!(single_ok["id"], "gpt-4o");

    let (st, _, _) = send_json(
        &env.app,
        Method::GET,
        "/v1/models/o3",
        &[("user-agent", CODEX_UA), ("authorization", &auth)],
        None,
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND, "Model outside allowlist must 404");

    // 3. Codex manifest path: L2 cache HIT-L2 -> populates L1 -> HIT-L1; malformed L2 falls back cleanly
    let snap = apicloud_server::auth::authenticate_api_key(&env.state, key, "127.0.0.1", true)
        .await
        .unwrap();
    let cache_key_codex =
        apicloud_openai::catalog::codex_manifest_cache_key(&snap.group, "0.180.0", "codex");
    let cached_manifest = json!({
        "models": [
            { "slug": "gpt-5.4", "display_name": "GPT-5.4" },
            { "slug": "gpt-4o", "display_name": "GPT-4o" }
        ]
    })
    .to_string();
    set_models_manifest_cache(&env.state.redis, &cache_key_codex, &cached_manifest, 600)
        .await
        .unwrap();

    // First fetch hits L2
    let (st, h_l2, b_l2) = send_json(
        &env.app,
        Method::GET,
        "/v1/models?client_version=0.180.0",
        &[("user-agent", CODEX_UA), ("authorization", &auth)],
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{b_l2}");
    assert_eq!(
        h_l2.get("x-cache-status").and_then(|v| v.to_str().ok()),
        Some("HIT-L2")
    );
    assert_eq!(b_l2["models"].as_array().unwrap().len(), 2);

    // Second fetch hits L1
    let (st, h_l1, _) = send_json(
        &env.app,
        Method::GET,
        "/backend-api/codex/models?client_version=0.180.0",
        &[("user-agent", CODEX_UA), ("authorization", &auth)],
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        h_l1.get("x-cache-status").and_then(|v| v.to_str().ok()),
        Some("HIT-L1")
    );

    // Large manifest HIT-L2 refill MUST trigger background prewarm of br/zstd/gzip in `models_encoded_l1`
    // even when the inbound L2-hit request did not send `Accept-Encoding`.
    let big_manifest = json!({
        "models": (0..40).map(|i| json!({
            "slug": format!("gpt-5.{i}"),
            "display_name": format!("GPT-5.{i}"),
            "description": "Large prewarmable model catalog entry for L2 refill verification"
        })).collect::<Vec<_>>()
    })
    .to_string();
    let big_etag = apicloud_openai::catalog::compute_etag(big_manifest.as_bytes());
    env.state.models_l1.invalidate_all();
    env.state.models_encoded_l1.invalidate_all();
    set_models_manifest_cache(&env.state.redis, &cache_key_codex, &big_manifest, 600)
        .await
        .unwrap();
    let (st_big_l2, h_big_l2, _) = send_json(
        &env.app,
        Method::GET,
        "/v1/models?client_version=0.180.0",
        &[("user-agent", CODEX_UA), ("authorization", &auth)],
        None,
    )
    .await;
    assert_eq!(st_big_l2, StatusCode::OK);
    assert_eq!(
        h_big_l2.get("x-cache-status").and_then(|v| v.to_str().ok()),
        Some("HIT-L2")
    );
    let mut prewarmed_all = false;
    for _ in 0..100 {
        let has_br = env
            .state
            .models_encoded_l1
            .get(&(big_etag.clone(), "br"))
            .await
            .flatten()
            .is_some();
        let has_zstd = env
            .state
            .models_encoded_l1
            .get(&(big_etag.clone(), "zstd"))
            .await
            .flatten()
            .is_some();
        let has_gzip = env
            .state
            .models_encoded_l1
            .get(&(big_etag.clone(), "gzip"))
            .await
            .flatten()
            .is_some();
        if has_br && has_zstd && has_gzip {
            prewarmed_all = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(
        prewarmed_all,
        "HIT-L2 refill must prewarm br/zstd/gzip in models_encoded_l1"
    );

    // R2-035: `?client_version=0.180.0&format=standard` MUST return standard OpenAI list (`data[]`), not `models[]`!
    let (st, h_std, b_std) = send_json(
        &env.app,
        Method::GET,
        "/v1/models?client_version=0.180.0&format=standard",
        &[("user-agent", CODEX_UA), ("authorization", &auth)],
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{b_std}");
    assert_eq!(b_std["object"], "list");
    assert!(b_std["data"].is_array());
    assert_eq!(
        h_std.get("x-cache-status").and_then(|v| v.to_str().ok()),
        Some("FALLBACK")
    );

    // R2-035: High-cardinality invalid client_version is normalized to canonical default (0.180.0 -> hits L1 without cache explosion!)
    let (st, h_norm, b_norm) = send_json(
        &env.app,
        Method::GET,
        "/v1/models?client_version=../../../evil-version-9999999999",
        &[("user-agent", CODEX_UA), ("authorization", &auth)],
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{b_norm}");
    assert_eq!(
        h_norm.get("x-cache-status").and_then(|v| v.to_str().ok()),
        Some("HIT-L1"),
        "R2-035: malformed client_version must collapse onto canonical default version cache key"
    );

    // R2-130: Corrupted L2 JSON is ignored and safely falls back
    let cache_key_bad =
        apicloud_openai::catalog::codex_manifest_cache_key(&snap.group, "0.181.0", "codex");
    set_models_manifest_cache(&env.state.redis, &cache_key_bad, r#"{"models":[{"slug":""}]}"#, 600)
        .await
        .unwrap();
    let (st, h_fb, b_fb) = send_json(
        &env.app,
        Method::GET,
        "/v1/models?client_version=0.181.0",
        &[("user-agent", CODEX_UA), ("authorization", &auth)],
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{b_fb}");
    assert_eq!(
        h_fb.get("x-cache-status").and_then(|v| v.to_str().ok()),
        Some("FALLBACK")
    );

    env.shutdown().await;
}

// =============================================================================
// Test 3: Group Capability Gates (Images, Embeddings, Alpha Search, OAuth-Only, Long Context, Tiers)
// =============================================================================

#[tokio::test]
async fn test_group_capability_gates_and_pricing_branches() {
    let _lock = TEST_MUTEX.lock().await;
    let env = TestEnv::setup().await;
    {
        let mut s = (**env.state.settings.load()).clone();
        s.scheduler.weighted_enabled = false;
        env.state.settings.store(Arc::new(s));
    }

    let (mock_url, mock) = spawn_mock_upstream(MockAction::JsonOk {
        body: ok_response_json("resp_cap_1", "gpt-5.4", 1000, 500, 0),
        headers: vec![],
        delay_ms: 0,
    })
    .await;

    // Group A: all capabilities OFF, model allowlist restricted, long_context OFF
    let g_off = env
        .create_group(
            "cap-off",
            GroupOpts {
                allow_image_generation: false,
                allow_alpha_search: false,
                require_oauth_only: false,
                long_context_pricing_enabled: false,
                model_allowlist: ModelAllowlist {
                    enabled: true,
                    models: vec!["gpt-5.4".into(), "text-embedding-3-small".into()],
                },
                ..Default::default()
            },
        )
        .await;

    // Group B: images ON, alpha_search ON, long_context ON, force_openai_fast ON, custom image prices
    let g_on = env
        .create_group(
            "cap-on",
            GroupOpts {
                allow_image_generation: true,
                image_price_1k: Decimal::new(5, 2),  // $0.05
                image_price_2k: Decimal::new(10, 2), // $0.10
                image_price_4k: Decimal::new(20, 2), // $0.20
                allow_alpha_search: true,
                web_search_price_per_call: Decimal::new(2, 2),
                long_context_pricing_enabled: true,
                force_openai_fast: true,
                model_allowlist: ModelAllowlist {
                    enabled: true,
                    models: vec![
                        "gpt-5.4".into(),
                        "gpt-image-1".into(),
                        "text-embedding-3-small".into(),
                    ],
                },
                ..Default::default()
            },
        )
        .await;

    // Group C: require_oauth_only = true (with only an apikey account attached)
    let g_oauth_only = env
        .create_group(
            "oauth-only",
            GroupOpts {
                require_oauth_only: true,
                ..Default::default()
            },
        )
        .await;

    // Group D: codex_cli_only OAuth account test
    let g_codex_only = env
        .create_group("codex-only", GroupOpts::default())
        .await;

    let tid = env
        .create_team("CapTeam", "cap-team", &[g_off, g_on, g_oauth_only, g_codex_only])
        .await;
    let uid = env
        .create_user(
            "cap@corp.test",
            tid,
            "active",
            Some(Decimal::from(100)),
            Some(Decimal::from(500)),
            None,
            10,
            None,
        )
        .await;

    let key_off = "sk-cap-off-key-111111111111111111";
    let key_on = "sk-cap-on-key-2222222222222222222";
    let key_oauth = "sk-cap-oauth-key-3333333333333333";
    let key_codex = "sk-cap-codex-key-4444444444444444";

    let kid_off = env
        .create_api_key(uid, g_off, key_off, "active", None, None, json!([]), json!([]))
        .await;
    let kid_on = env
        .create_api_key(uid, g_on, key_on, "active", None, None, json!([]), json!([]))
        .await;
    let kid_oauth = env
        .create_api_key(uid, g_oauth_only, key_oauth, "active", None, None, json!([]), json!([]))
        .await;
    let kid_codex = env
        .create_api_key(uid, g_codex_only, key_codex, "active", None, None, json!([]), json!([]))
        .await;

    let aid_apikey = env
        .create_account(
            "mock-apikey-cap",
            "apikey",
            json!({
                "api_key": "sk-up-cap",
                "base_url": mock_url,
                "model_mapping": { "text-embedding-3-small": "text-embedding-3-small-v2" }
            }),
            json!({"openai_long_context_billing_enabled": true}),
            1,
            10,
            None,
            &[g_off, g_on, g_oauth_only],
        )
        .await;

    let aid_codex_oauth = env
        .create_account(
            "mock-oauth-codex-only",
            "oauth",
            json!({ "access_token": "tok-dummy" }),
            json!({ "codex_cli_only": true }),
            1,
            10,
            None,
            &[g_codex_only],
        )
        .await;

    let auth_off = format!("Bearer {key_off}");
    let auth_on = format!("Bearer {key_on}");
    let auth_oauth = format!("Bearer {key_oauth}");
    let auth_codex = format!("Bearer {key_codex}");

    // 1. allow_image_generation = false -> 403
    for ep in ["/v1/images/generations", "/v1/images/edits"] {
        let (st, _, v) = send_json(
            &env.app,
            Method::POST,
            ep,
            &[("user-agent", CODEX_UA), ("authorization", &auth_off)],
            Some(json!({"model": "gpt-image-1", "prompt": "a cat"})),
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN, "{ep}: {v}");
        assert_eq!(v["error"]["code"], "IMAGE_GENERATION_DISABLED");
    }

    // 2. allow_alpha_search = false -> 403
    let (st, _, v) = send_json(
        &env.app,
        Method::POST,
        "/v1/alpha/search",
        &[("user-agent", CODEX_UA), ("authorization", &auth_off)],
        Some(json!({"query": "rust"})),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN, "{v}");
    assert_eq!(v["error"]["code"], "ALPHA_SEARCH_DISABLED");

    // allow_alpha_search = true but pool has only apikey account -> require_oauth_only rejects 503 + zero slots (R2-240)
    let (st, _, v) = send_json(
        &env.app,
        Method::POST,
        "/v1/alpha/search",
        &[("user-agent", CODEX_UA), ("authorization", &auth_on)],
        Some(json!({"query": "rust"})),
    )
    .await;
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "{v}");
    assert_eq!(v["error"]["code"], "NO_AVAILABLE_ACCOUNTS");
    env.assert_zero_slots(uid, kid_on, &[aid_apikey]).await;

    // 3. require_oauth_only = true rejects apikey-only pool with 503 NO_AVAILABLE_ACCOUNTS
    let (st, _, v) = send_json(
        &env.app,
        Method::POST,
        "/v1/responses",
        &[("user-agent", CODEX_UA), ("authorization", &auth_oauth)],
        Some(json!({"model": "gpt-5.4", "input": "hi"})),
    )
    .await;
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "{v}");
    assert_eq!(v["error"]["code"], "NO_AVAILABLE_ACCOUNTS");
    env.assert_zero_slots(uid, kid_oauth, &[aid_apikey]).await;

    // 4. codex_cli_only OAuth account rejects OpenAI SDK with 403 CODEX_CLI_ONLY (R2-199/R2-235)
    let (st, _, v) = send_json(
        &env.app,
        Method::POST,
        "/v1/responses",
        &[("user-agent", OPENAI_PY_UA), ("authorization", &auth_codex)],
        Some(json!({"model": "gpt-5.4", "input": "hi"})),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN, "{v}");
    assert_eq!(v["error"]["code"], "CODEX_CLI_ONLY");
    env.assert_zero_slots(uid, kid_codex, &[aid_codex_oauth]).await;

    // 5. Model allowlist gate on /v1/responses, /v1/embeddings, /v1/images/generations
    let (st, _, v) = send_json(
        &env.app,
        Method::POST,
        "/v1/responses",
        &[("user-agent", CODEX_UA), ("authorization", &auth_off)],
        Some(json!({"model": "o3", "input": "hi"})),
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND, "{v}");
    assert_eq!(v["error"]["code"], "MODEL_NOT_ALLOWED");

    // 6. allow_image_generation = true: JSON 4K x 2 images billed strictly by `data.len()` ($0.20 * 2 = $0.40) (R2-227)
    mock.push(MockAction::JsonOk {
        body: json!({
            "created": 1700000000,
            "data": [{"b64_json": "AAA"}, {"b64_json": "BBB"}]
        }),
        headers: vec![],
        delay_ms: 0,
    })
    .await;
    let (st, _, img_v) = send_json(
        &env.app,
        Method::POST,
        "/v1/images/generations",
        &[("user-agent", OPENAI_PY_UA), ("authorization", &auth_on)],
        Some(json!({"model": "gpt-image-1", "prompt": "sunset", "size": "4096x4096", "n": 2})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{img_v}");
    assert_eq!(img_v["data"].as_array().unwrap().len(), 2);

    // Multipart /v1/images/edits with UPPERCASE BOUNDARY= & uppercase field name `"MODEL"` attempting disallowed dall-e-3 -> 404 MODEL_NOT_ALLOWED (R2-031)
    let bad_mp = "--MYBOUND\r\nContent-Disposition: form-data; name=\"MODEL\"\r\n\r\ndall-e-3\r\n--MYBOUND\r\nContent-Disposition: form-data; name=\"SIZE\"\r\n\r\n4096x4096\r\n--MYBOUND--\r\n";
    let (st, _, v) = send_req(
        &env.app,
        Method::POST,
        "/v1/images/edits",
        &[
            ("user-agent", OPENAI_PY_UA),
            ("authorization", &auth_on),
            ("content-type", "multipart/form-data; BOUNDARY=MYBOUND"),
        ],
        Bytes::from(bad_mp),
    )
    .await;
    assert_eq!(
        st,
        StatusCode::NOT_FOUND,
        "R2-031: uppercase BOUNDARY and field name MODEL must enforce allowlist: {}",
        String::from_utf8_lossy(&v)
    );

    // Valid multipart /v1/images/edits with `size="auto"` + binary image field -> 200 OK
    mock.push(MockAction::JsonOk {
        body: json!({
            "created": 1700000001,
            "data": [{"b64_json": "IMG1"}]
        }),
        headers: vec![],
        delay_ms: 0,
    })
    .await;
    let ok_mp = "--MYBOUND\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\ngpt-image-1\r\n--MYBOUND\r\nContent-Disposition: form-data; name=\"size\"\r\n\r\nauto\r\n--MYBOUND\r\nContent-Disposition: form-data; name=\"n\"\r\n\r\n1\r\n--MYBOUND\r\nContent-Disposition: form-data; name=\"image\"; filename=\"a.png\"\r\n\r\nPNGDATA\r\n--MYBOUND--\r\n";
    let (st, _, ok_mp_bytes) = send_req(
        &env.app,
        Method::POST,
        "/v1/images/edits",
        &[
            ("user-agent", OPENAI_PY_UA),
            ("authorization", &auth_on),
            ("content-type", "multipart/form-data; BOUNDARY=MYBOUND"),
        ],
        Bytes::from(ok_mp),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&ok_mp_bytes));

    // Malformed multipart fails closed with 400 (R2-031)
    let (st, _, _) = send_req(
        &env.app,
        Method::POST,
        "/v1/images/edits",
        &[
            ("user-agent", OPENAI_PY_UA),
            ("authorization", &auth_on),
            ("content-type", "multipart/form-data"),
        ],
        Bytes::from_static(b"garbage"),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    // Image upstream returning corrupt empty/non-JSON body returns 502 and bills $0 (R2-122)
    mock.push(MockAction::Raw {
        status: 200,
        headers: vec![("content-type".into(), "application/json".into())],
        body: Bytes::from_static(b"not-valid-json"),
        delay_ms: 0,
    })
    .await;
    let (st, _, v) = send_json(
        &env.app,
        Method::POST,
        "/v1/images/generations",
        &[("user-agent", OPENAI_PY_UA), ("authorization", &auth_on)],
        Some(json!({"model": "gpt-image-1", "prompt": "broken", "size": "1024x1024"})),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_GATEWAY, "R2-122: corrupt image body must 502: {v}");

    // 7. Embeddings endpoint: model_mapping rewrite + billing + duplicate key rejection (R2-031/R2-227)
    mock.push(MockAction::JsonOk {
        body: json!({
            "object": "list",
            "data": [{"object": "embedding", "index": 0, "embedding": [0.1, 0.2]}],
            "model": "text-embedding-3-small-v2",
            "usage": {"prompt_tokens": 1000, "total_tokens": 1000}
        }),
        headers: vec![],
        delay_ms: 0,
    })
    .await;
    let (st, _, emb_v) = send_json(
        &env.app,
        Method::POST,
        "/v1/embeddings",
        &[("user-agent", OPENAI_PY_UA), ("authorization", &auth_on)],
        Some(json!({"model": "text-embedding-3-small", "input": "hello"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{emb_v}");
    let last_emb_req = mock.recorded_requests().await.pop().unwrap();
    assert_eq!(last_emb_req.path, "/v1/embeddings");
    assert_eq!(last_emb_req.json()["model"], "text-embedding-3-small-v2");

    // Duplicate top-level key in /v1/embeddings -> 400
    let (st, _, _) = send_req(
        &env.app,
        Method::POST,
        "/v1/embeddings",
        &[
            ("user-agent", OPENAI_PY_UA),
            ("authorization", &auth_on),
            ("content-type", "application/json"),
        ],
        Bytes::from_static(br#"{"model":"text-embedding-3-small","model":"o3","input":"x"}"#),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    // 8. long_context_pricing_enabled OFF (g_off) vs ON (g_on) + force_openai_fast (R2-029)
    // Send 300,000 input tokens (>272k threshold for gpt-5.4)
    mock.push(MockAction::JsonOk {
        body: ok_response_json("resp_lc_off", "gpt-5.4", 300_000, 10_000, 0),
        headers: vec![],
        delay_ms: 0,
    })
    .await;
    let (st, _, _) = send_json(
        &env.app,
        Method::POST,
        "/v1/responses",
        &[("user-agent", CODEX_UA), ("authorization", &auth_off)],
        Some(json!({"model": "gpt-5.4", "input": "long prompt off"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    mock.push(MockAction::JsonOk {
        body: ok_response_json("resp_lc_on", "gpt-5.4", 300_000, 10_000, 0),
        headers: vec![],
        delay_ms: 0,
    })
    .await;
    let (st, _, _) = send_json(
        &env.app,
        Method::POST,
        "/v1/responses",
        &[("user-agent", CODEX_UA), ("authorization", &auth_on)],
        Some(json!({"model": "gpt-5.4", "input": "long prompt on"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    // Verify force_openai_fast injected `service_tier: "priority"` upstream!
    let last_lc_req = mock.recorded_requests().await.pop().unwrap();
    assert_eq!(last_lc_req.json()["service_tier"], "priority");

    env.state.batcher.flush_now().await.unwrap();

    // Check usage_logs in PG for exact billing differentiation
    let rows = sqlx::query(
        "SELECT group_id, inbound_endpoint, actual_cost, long_context_applied, service_tier, first_token_ms FROM usage_logs ORDER BY created_at ASC",
    )
    .fetch_all(&env.state.db)
    .await
    .unwrap();

    let img_row = rows
        .iter()
        .find(|r| r.get::<String, _>("inbound_endpoint") == "/v1/images/generations")
        .expect("image usage row must exist");
    assert_eq!(
        img_row.get::<Decimal, _>("actual_cost"),
        Decimal::new(40, 2),
        "2 x 4K images at $0.20 each must bill exactly $0.40"
    );
    assert!(img_row.get::<Option<i32>, _>("first_token_ms").is_none());

    let lc_off_row = rows
        .iter()
        .find(|r| {
            r.get::<i64, _>("group_id") == g_off
                && r.get::<String, _>("inbound_endpoint") == "/v1/responses"
        })
        .expect("lc_off row");
    let lc_on_row = rows
        .iter()
        .find(|r| {
            r.get::<i64, _>("group_id") == g_on
                && r.get::<String, _>("inbound_endpoint") == "/v1/responses"
        })
        .expect("lc_on row");
    assert!(!lc_off_row.get::<bool, _>("long_context_applied"));
    assert!(lc_on_row.get::<bool, _>("long_context_applied"));
    assert_eq!(
        lc_on_row.get::<Option<String>, _>("service_tier").as_deref(),
        Some("priority"),
        "R2-029: force_openai_fast must persist effective service_tier='priority'"
    );
    assert!(
        lc_on_row.get::<Decimal, _>("actual_cost") > lc_off_row.get::<Decimal, _>("actual_cost"),
        "long_context + priority tier must cost strictly more than base"
    );

    env.assert_zero_slots(uid, kid_off, &[aid_apikey]).await;
    env.assert_zero_slots(uid, kid_on, &[aid_apikey]).await;
    env.shutdown().await;
}

// =============================================================================
// Test 4: Non-Stream, SSE Stream, Chat Passthrough, Compact Fallback, Encrypted Strip & Batcher
// =============================================================================

#[tokio::test]
async fn test_non_stream_and_sse_billing_chat_passthrough_and_batcher() {
    let _lock = TEST_MUTEX.lock().await;
    let env = TestEnv::setup().await;

    let (mock_url, mock) = spawn_mock_upstream(MockAction::JsonOk {
        body: ok_response_json("resp_default", "gpt-5.4", 1000, 200, 100),
        headers: vec![],
        delay_ms: 0,
    })
    .await;

    let gid = env
        .create_group(
            "stream-pool",
            GroupOpts {
                model_allowlist: ModelAllowlist {
                    enabled: true,
                    models: vec!["gpt-5.4".into(), "gpt-5.4-mini".into(), "gpt-4o".into()],
                },
                ..Default::default()
            },
        )
        .await;
    let tid = env.create_team("StreamTeam", "stream-team", &[gid]).await;
    let uid = env
        .create_user(
            "stream@corp.test",
            tid,
            "active",
            None,
            Some(Decimal::from(100)),
            None,
            10,
            None,
        )
        .await;
    let key = "sk-stream-test-key-111111111111111";
    let kid = env
        .create_api_key(uid, gid, key, "active", None, None, json!([]), json!([]))
        .await;
    let aid = env
        .create_account(
            "mock-stream-1",
            "apikey",
            json!({"api_key": "sk-up-stream", "base_url": mock_url}),
            json!({}),
            1,
            10,
            None,
            &[gid],
        )
        .await;
    let auth = format!("Bearer {key}");

    // 1. Non-stream /v1/responses with cached tokens + reasoning_effort + Codex ratelimit headers (R2-033)
    mock.push(MockAction::JsonOk {
        body: ok_response_json("resp_sync_1", "gpt-5.4", 5000, 1000, 2000),
        headers: vec![
            ("x-codex-turn-state".into(), "ts_sync_abc".into()),
            ("x-codex-primary-used-percent".into(), "18.5".into()),
            ("x-codex-primary-window-minutes".into(), "300".into()),
            ("x-codex-secondary-used-percent".into(), "42.0".into()),
            ("x-codex-secondary-window-minutes".into(), "10080".into()),
        ],
        delay_ms: 0,
    })
    .await;
    let (st, rh, v) = send_json(
        &env.app,
        Method::POST,
        "/v1/responses",
        &[("user-agent", CODEX_UA), ("authorization", &auth)],
        Some(json!({
            "model": "gpt-5.4",
            "stream": false,
            "reasoning": {"effort": "high"},
            "input": "explain rust"
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(
        rh.get("x-codex-turn-state").and_then(|x| x.to_str().ok()),
        Some("ts_sync_abc")
    );

    // 2. SSE /v1/responses: verify TTFT populated, cached tokens billed, x-codex-turn-state forwarded
    mock.push(MockAction::Sse {
        headers: vec![("x-codex-turn-state".into(), "ts_sse_xyz".into())],
        chunks: ok_sse_chunks("resp_sse_1", "Streaming chunk", 4000, 800, 1500),
        abort_after_chunks: false,
    })
    .await;
    let (st, rh, raw) = send_req(
        &env.app,
        Method::POST,
        "/v1/responses",
        &[
            ("user-agent", CODEX_UA),
            ("authorization", &auth),
            ("content-type", "application/json"),
        ],
        Bytes::from(
            json!({
                "model": "gpt-5.4",
                "stream": true,
                "prompt_cache_key": "sess_sse_billing",
                "input": "stream me"
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        rh.get("x-codex-turn-state").and_then(|x| x.to_str().ok()),
        Some("ts_sse_xyz")
    );
    let sse_body = String::from_utf8_lossy(&raw);
    assert!(sse_body.contains("Streaming chunk"), "{sse_body}");

    // 3. Native /v1/chat/completions passthrough for API Key (R2-059)
    mock.push(MockAction::JsonOk {
        body: json!({
            "id": "chatcmpl_native_1",
            "object": "chat.completion",
            "model": "gpt-4o",
            "choices": [{"index": 0, "message": {"role": "assistant", "content": "Native Chat"}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 200, "completion_tokens": 50, "total_tokens": 250}
        }),
        headers: vec![],
        delay_ms: 0,
    })
    .await;
    let (st, _, chat_v) = send_json(
        &env.app,
        Method::POST,
        "/v1/chat/completions",
        &[("user-agent", OPENAI_JS_UA), ("authorization", &auth)],
        Some(json!({
            "model": "gpt-4o",
            "messages": [{"role": "user", "content": "ping"}]
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{chat_v}");
    assert_eq!(chat_v["choices"][0]["message"]["content"], "Native Chat");
    let chat_rec = mock.recorded_requests().await.pop().unwrap();
    assert_eq!(chat_rec.path, "/v1/chat/completions");

    // Duplicate top-level JSON key in /v1/chat/completions rejected 400 (R2-004)
    let (st, _, _) = send_req(
        &env.app,
        Method::POST,
        "/v1/chat/completions",
        &[
            ("user-agent", OPENAI_JS_UA),
            ("authorization", &auth),
            ("content-type", "application/json"),
        ],
        Bytes::from_static(br#"{"model":"gpt-4o","model":"o3","messages":[]}"#),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    // 4. /v1/responses/compact fallback: 404 unsupported model -> rewrites to compact_fallback_model (gpt-5.4) (R2-049)
    mock.push(MockAction::Raw {
        status: 404,
        headers: vec![("content-type".into(), "application/json".into())],
        body: Bytes::from_static(
            br#"{"error":{"code":"model_not_found","message":"compact unsupported for this model"}}"#,
        ),
        delay_ms: 0,
    })
    .await;
    mock.push(MockAction::JsonOk {
        body: ok_response_json("resp_compact_fb", "gpt-5.4", 1000, 100, 0),
        headers: vec![],
        delay_ms: 0,
    })
    .await;
    let (st, _, cmp_v) = send_json(
        &env.app,
        Method::POST,
        "/v1/responses/compact",
        &[("user-agent", CODEX_UA), ("authorization", &auth)],
        Some(json!({"model": "gpt-5.4-mini", "input": "summarize"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{cmp_v}");
    let cmp_req = mock.recorded_requests().await.pop().unwrap();
    assert_eq!(cmp_req.path, "/v1/responses/compact");
    assert_eq!(cmp_req.json()["model"], "gpt-5.4");

    // R2-119: When compact_fallback_model (`gpt-5.4`) is NOT in allowlist, MUST NOT bypass allowlist!
    let g_mini_only = env
        .create_group(
            "mini-only",
            GroupOpts {
                model_allowlist: ModelAllowlist {
                    enabled: true,
                    models: vec!["gpt-5.4-mini".into()],
                },
                ..Default::default()
            },
        )
        .await;
    sqlx::query("INSERT INTO team_groups (team_id, group_id) VALUES ($1, $2)")
        .bind(tid)
        .bind(g_mini_only)
        .execute(&env.state.db)
        .await
        .unwrap();
    sqlx::query("INSERT INTO account_groups (account_id, group_id) VALUES ($1, $2)")
        .bind(aid)
        .bind(g_mini_only)
        .execute(&env.state.db)
        .await
        .unwrap();
    env.state.reload_scheduler_snapshot().await;
    let key_mini = "sk-mini-only-key-22222222222222222";
    let _kid_mini = env
        .create_api_key(uid, g_mini_only, key_mini, "active", None, None, json!([]), json!([]))
        .await;
    let auth_mini = format!("Bearer {key_mini}");
    let hits_before = mock.hit_count();
    mock.push(MockAction::Raw {
        status: 404,
        headers: vec![("content-type".into(), "application/json".into())],
        body: Bytes::from_static(
            br#"{"error":{"code":"model_not_found","message":"compact unsupported for this model"}}"#,
        ),
        delay_ms: 0,
    })
    .await;
    let (st, _, _) = send_json(
        &env.app,
        Method::POST,
        "/v1/responses/compact",
        &[("user-agent", CODEX_UA), ("authorization", &auth_mini)],
        Some(json!({"model": "gpt-5.4-mini", "input": "summarize"})),
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND, "R2-119: must NOT fallback to disallowed gpt-5.4");
    assert_eq!(mock.hit_count(), hits_before + 1, "Must not send unauthorized fallback request");

    // 5. Invalid encrypted_content self-heal retry (HTTP 400 -> strips encrypted_content -> retries 200) (R2-206)
    mock.push(MockAction::Raw {
        status: 400,
        headers: vec![("content-type".into(), "application/json".into())],
        body: Bytes::from_static(
            br#"{"error":{"code":"invalid_encrypted_content","message":"encrypted content could not be verified"}}"#,
        ),
        delay_ms: 0,
    })
    .await;
    mock.push(MockAction::JsonOk {
        body: ok_response_json("resp_healed", "gpt-5.4", 500, 100, 0),
        headers: vec![],
        delay_ms: 0,
    })
    .await;
    let (st, _, heal_v) = send_json(
        &env.app,
        Method::POST,
        "/v1/responses",
        &[("user-agent", CODEX_UA), ("authorization", &auth)],
        Some(json!({
            "model": "gpt-5.4",
            "input": [
                {"type": "reasoning", "encrypted_content": "deadbeef", "summary": []},
                {"type": "message", "role": "user", "content": "hi"}
            ]
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{heal_v}");
    let healed_req = mock.recorded_requests().await.pop().unwrap().json();
    let healed_input = healed_req["input"]
        .as_array()
        .expect("Retried body must retain input array");
    assert_eq!(
        healed_input.len(),
        1,
        "Hollow reasoning item must be removed, leaving only the user message: {healed_input:?}"
    );
    assert_eq!(healed_input[0]["type"], "message");
    assert!(
        healed_input
            .iter()
            .all(|item| item.get("encrypted_content").is_none())
            && !serde_json::to_string(&healed_req["input"])
                .unwrap()
                .contains("deadbeef"),
        "Retried body must have encrypted_content stripped across all input items: {healed_input:?}"
    );

    // Wait briefly for async SSE settlement & codex ratelimit header persistence, then flush batcher
    env.assert_zero_slots(uid, kid, &[aid]).await;
    env.state.batcher.flush_now().await.unwrap();

    // Verify usage_logs rows & fields
    let usage_rows = sqlx::query(
        "SELECT inbound_endpoint, stream, input_tokens, output_tokens, cache_read_tokens, actual_cost, first_token_ms, reasoning_effort FROM usage_logs ORDER BY created_at ASC",
    )
    .fetch_all(&env.state.db)
    .await
    .unwrap();
    assert!(usage_rows.len() >= 5, "expected >=5 usage_logs, got {}", usage_rows.len());

    let sync_row = usage_rows
        .iter()
        .find(|r| {
            r.get::<String, _>("inbound_endpoint") == "/v1/responses"
                && !r.get::<bool, _>("stream")
                && r.get::<i64, _>("input_tokens") == 3000
                && r.get::<i64, _>("cache_read_tokens") == 2000
        })
        .expect("sync usage row (5000 total - 2000 cached = 3000 non-cached input)");
    assert_eq!(sync_row.get::<i64, _>("cache_read_tokens"), 2000);
    assert_eq!(sync_row.get::<Option<String>, _>("reasoning_effort").as_deref(), Some("high"));
    assert!(sync_row.get::<Option<i32>, _>("first_token_ms").is_none(), "R2-261: non-stream has NULL first_token_ms");
    assert!(sync_row.get::<Decimal, _>("actual_cost") > Decimal::ZERO);

    let sse_row = usage_rows
        .iter()
        .find(|r| r.get::<bool, _>("stream"))
        .expect("sse usage row");
    assert_eq!(sse_row.get::<i64, _>("input_tokens"), 2500);
    assert_eq!(sse_row.get::<i64, _>("output_tokens"), 800);
    assert_eq!(sse_row.get::<i64, _>("cache_read_tokens"), 1500);
    assert!(sse_row.get::<Option<i32>, _>("first_token_ms").is_some(), "SSE must record TTFT");

    // Verify async Codex 5h/7d rate-limit headers persisted into accounts.extra (R2-033) via deterministic polling
    let mut extra = Value::Null;
    for _ in 0..80 {
        extra = sqlx::query_scalar("SELECT extra FROM accounts WHERE id = $1")
            .bind(aid)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
        if extra["codex_5h_used_percent"].as_f64() == Some(18.5)
            && extra["codex_7d_used_percent"].as_f64() == Some(42.0)
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert_eq!(extra["codex_5h_used_percent"].as_f64(), Some(18.5));
    assert_eq!(extra["codex_7d_used_percent"].as_f64(), Some(42.0));

    env.shutdown().await;
}

// =============================================================================
// Test 5: SQLite-Style Upstream Fault Injection (401, OAuth Refresh States, 429, 5xx, CF 524,
//         TCP Reset, 403 Variants, 400 Non-Penalty, Proxy Failover, Failover Exhaustion)
// =============================================================================

#[tokio::test]
async fn test_upstream_fault_injection_401_429_5xx_tcp_reset_and_oauth_refresh() {
    let _lock = TEST_MUTEX.lock().await;
    let env = TestEnv::setup().await;
    {
        let mut s = (**env.state.settings.load()).clone();
        s.scheduler.weighted_enabled = false;
        env.state.settings.store(Arc::new(s));
    }

    let (mock1_url, mock1) = spawn_mock_upstream(MockAction::JsonOk {
        body: ok_response_json("resp_from_1", "gpt-5.4", 100, 20, 0),
        headers: vec![],
        delay_ms: 0,
    })
    .await;
    let (mock2_url, mock2) = spawn_mock_upstream(MockAction::JsonOk {
        body: ok_response_json("resp_from_2", "gpt-5.4", 100, 20, 0),
        headers: vec![],
        delay_ms: 0,
    })
    .await;
    let (reset_url, reset_hits) = spawn_tcp_reset_upstream().await;

    let gid = env.create_group("fault-pool", GroupOpts::default()).await;
    let tid = env.create_team("FaultTeam", "fault-team", &[gid]).await;
    let uid = env
        .create_user(
            "fault@corp.test",
            tid,
            "active",
            None,
            Some(Decimal::from(100)),
            None,
            10,
            None,
        )
        .await;
    let key = "sk-fault-test-key-1111111111111111";
    let kid = env
        .create_api_key(uid, gid, key, "active", None, None, json!([]), json!([]))
        .await;
    let auth = format!("Bearer {key}");

    // Account 1 (priority 1, higher preference) + Account 2 (priority 10, backup)
    let aid1 = env
        .create_account(
            "fault-acc-1",
            "apikey",
            json!({"api_key": "sk-up-1", "base_url": mock1_url}),
            json!({}),
            1,
            5,
            None,
            &[gid],
        )
        .await;
    let aid2 = env
        .create_account(
            "fault-acc-2",
            "apikey",
            json!({"api_key": "sk-up-2", "base_url": mock2_url}),
            json!({}),
            10,
            5,
            None,
            &[gid],
        )
        .await;

    // Helper to force deterministic primary=aid1 by resetting aid1 & giving it higher priority
    let reset_acc = |db: sqlx::PgPool, state: AppState, aid: i64| async move {
        sqlx::query(
            "UPDATE accounts SET status = 'active', schedulable = TRUE, error_message = NULL, rate_limit_reset_at = NULL, overload_until = NULL, temp_unschedulable_until = NULL, temp_unschedulable_reason = NULL WHERE id = $1",
        )
        .bind(aid)
        .execute(&db)
        .await
        .unwrap();
        state.ewma.reset_account(aid);
        state.reload_scheduler_snapshot().await;
    };

    // Pin sticky session to aid1 so each fault scenario deterministically hits aid1 first, then fails over to aid2!
    let pin_sticky = |state: AppState, sess_key: &str| {
        let sess_key = sess_key.to_string();
        async move {
            let mut h = HeaderMap::new();
            h.insert("session-id", HeaderValue::from_str(&sess_key).unwrap());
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

    // --- 5a. Upstream 401 on API Key -> marks aid1 status='error' and fails over to aid2 ---
    pin_sticky(env.state.clone(), "fault-401").await;
    mock1
        .push(MockAction::Raw {
            status: 401,
            headers: vec![("content-type".into(), "application/json".into())],
            body: Bytes::from_static(br#"{"error":{"code":"invalid_api_key","message":"Incorrect API key"}}"#),
            delay_ms: 0,
        })
        .await;
    let (st, _, v) = send_json(
        &env.app,
        Method::POST,
        "/v1/responses",
        &[
            ("user-agent", CODEX_UA),
            ("authorization", &auth),
            ("session-id", "fault-401"),
        ],
        Some(json!({"model": "gpt-5.4", "input": "401 test"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "401 must failover to aid2: {v}");
    assert_eq!(v["id"], "resp_from_2");
    let st_db: String = sqlx::query_scalar("SELECT status FROM accounts WHERE id = $1")
        .bind(aid1)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    assert_eq!(st_db, "error", "401 must mark apikey account status='error'");
    reset_acc(env.state.db.clone(), env.state.clone(), aid1).await;

    // --- 5b. Upstream 429 with Retry-After: 45 -> sets rate_limit_reset_at and fails over to aid2 ---
    pin_sticky(env.state.clone(), "fault-429").await;
    mock1
        .push(MockAction::Raw {
            status: 429,
            headers: vec![
                ("content-type".into(), "application/json".into()),
                ("retry-after".into(), "45".into()),
            ],
            body: Bytes::from_static(br#"{"error":{"code":"rate_limit_exceeded","message":"Slow down"}}"#),
            delay_ms: 0,
        })
        .await;
    let (st, _, v) = send_json(
        &env.app,
        Method::POST,
        "/v1/responses",
        &[
            ("user-agent", CODEX_UA),
            ("authorization", &auth),
            ("session-id", "fault-429"),
        ],
        Some(json!({"model": "gpt-5.4", "input": "429 test"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "429 must failover to aid2: {v}");
    assert_eq!(v["id"], "resp_from_2");
    let rl_at: Option<chrono::DateTime<Utc>> =
        sqlx::query_scalar("SELECT rate_limit_reset_at FROM accounts WHERE id = $1")
            .bind(aid1)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert!(rl_at.is_some_and(|t| t > Utc::now() + Duration::seconds(20)));
    reset_acc(env.state.db.clone(), env.state.clone(), aid1).await;

    // --- 5c. Upstream 500 / 502 / 503 / Cloudflare 524 -> sets overload_until and fails over to aid2 (R2-039) ---
    for code in [500u16, 502, 503, 524] {
        let sid = format!("fault-{code}");
        pin_sticky(env.state.clone(), &sid).await;
        mock1
            .push(MockAction::Raw {
                status: code,
                headers: vec![("content-type".into(), "text/plain".into())],
                body: Bytes::from(format!("upstream error {code}")),
                delay_ms: 0,
            })
            .await;
        let (st, _, v) = send_json(
            &env.app,
            Method::POST,
            "/v1/responses",
            &[
                ("user-agent", CODEX_UA),
                ("authorization", &auth),
                ("session-id", &sid),
            ],
            Some(json!({"model": "gpt-5.4", "input": "5xx test"})),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "HTTP {code} must failover to aid2: {v}");
        assert_eq!(v["id"], "resp_from_2");
        let ov_at: Option<chrono::DateTime<Utc>> =
            sqlx::query_scalar("SELECT overload_until FROM accounts WHERE id = $1")
                .bind(aid1)
                .fetch_one(&env.state.db)
                .await
                .unwrap();
        assert!(ov_at.is_some(), "HTTP {code} must set overload_until");
        reset_acc(env.state.db.clone(), env.state.clone(), aid1).await;
    }

    // --- 5d. Upstream 403 variants: Cloudflare HTML 403, IP not authorized, JSON 403, Account Deactivated ---
    // Cloudflare HTML 403 -> temp_unschedulable (NEVER permanent error) + failover
    pin_sticky(env.state.clone(), "fault-cf403").await;
    mock1
        .push(MockAction::Raw {
            status: 403,
            headers: vec![("content-type".into(), "text/html".into())],
            body: Bytes::from_static(b"<!DOCTYPE html><html>Just a moment... account_deactivated</html>"),
            delay_ms: 0,
        })
        .await;
    let (st, _, v) = send_json(
        &env.app,
        Method::POST,
        "/v1/responses",
        &[("user-agent", CODEX_UA), ("authorization", &auth), ("session-id", "fault-cf403")],
        Some(json!({"model": "gpt-5.4", "input": "cf403"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let (st_cf, reason_cf): (String, Option<String>) =
        sqlx::query_as("SELECT status, temp_unschedulable_reason FROM accounts WHERE id = $1")
            .bind(aid1)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(st_cf, "active", "Cloudflare HTML 403 must NOT permanently error account");
    assert_eq!(reason_cf.as_deref(), Some("cloudflare_html_403"));
    reset_acc(env.state.db.clone(), env.state.clone(), aid1).await;

    // IP not authorized -> temp_unschedulable + failover
    pin_sticky(env.state.clone(), "fault-ip403").await;
    mock1
        .push(MockAction::Raw {
            status: 403,
            headers: vec![("content-type".into(), "application/json".into())],
            body: Bytes::from_static(br#"{"error":{"code":"unsupported_country_region_territory","message":"Your IP is not authorized"}}"#),
            delay_ms: 0,
        })
        .await;
    let (st, _, v) = send_json(
        &env.app,
        Method::POST,
        "/v1/responses",
        &[("user-agent", CODEX_UA), ("authorization", &auth), ("session-id", "fault-ip403")],
        Some(json!({"model": "gpt-5.4", "input": "ip403"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let reason_ip: Option<String> =
        sqlx::query_scalar("SELECT temp_unschedulable_reason FROM accounts WHERE id = $1")
            .bind(aid1)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert!(reason_ip.as_deref().unwrap_or("").starts_with("proxy_ip_rejected:"));
    reset_acc(env.state.db.clone(), env.state.clone(), aid1).await;

    // Non-HTML JSON 403 -> ForbiddenAccount cooldown + failover
    pin_sticky(env.state.clone(), "fault-json403").await;
    mock1
        .push(MockAction::Raw {
            status: 403,
            headers: vec![("content-type".into(), "application/json".into())],
            body: Bytes::from_static(br#"{"error":{"code":"org_forbidden","message":"Not allowed for this org"}}"#),
            delay_ms: 0,
        })
        .await;
    let (st, _, v) = send_json(
        &env.app,
        Method::POST,
        "/v1/responses",
        &[("user-agent", CODEX_UA), ("authorization", &auth), ("session-id", "fault-json403")],
        Some(json!({"model": "gpt-5.4", "input": "json403"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let reason_f403: Option<String> =
        sqlx::query_scalar("SELECT temp_unschedulable_reason FROM accounts WHERE id = $1")
            .bind(aid1)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert!(reason_f403.as_deref().unwrap_or("").starts_with("forbidden_403:"));
    reset_acc(env.state.db.clone(), env.state.clone(), aid1).await;

    // Account Deactivated -> status='error' + failover
    pin_sticky(env.state.clone(), "fault-deact").await;
    mock1
        .push(MockAction::Raw {
            status: 403,
            headers: vec![("content-type".into(), "application/json".into())],
            body: Bytes::from_static(br#"{"error":{"code":"account_deactivated","message":"Your account has been deactivated"}}"#),
            delay_ms: 0,
        })
        .await;
    let (st, _, v) = send_json(
        &env.app,
        Method::POST,
        "/v1/responses",
        &[("user-agent", CODEX_UA), ("authorization", &auth), ("session-id", "fault-deact")],
        Some(json!({"model": "gpt-5.4", "input": "deact"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let st_deact: String = sqlx::query_scalar("SELECT status FROM accounts WHERE id = $1")
        .bind(aid1)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    assert_eq!(st_deact, "error");
    reset_acc(env.state.db.clone(), env.state.clone(), aid1).await;

    // --- 5e. HTTP 400 context_length_exceeded & echoed overload string -> ZERO penalty, actionable message (R2-039, R2-220) ---
    pin_sticky(env.state.clone(), "fault-400-ctx").await;
    mock1
        .push(MockAction::Raw {
            status: 400,
            headers: vec![("content-type".into(), "application/json".into())],
            body: Bytes::from_static(
                br#"{"error":{"type":"invalid_request_error","code":"context_length_exceeded","message":"Your input exceeds the context window of this model"}}"#,
            ),
            delay_ms: 0,
        })
        .await;
    let (st, _, v) = send_json(
        &env.app,
        Method::POST,
        "/v1/responses",
        &[("user-agent", CODEX_UA), ("authorization", &auth), ("session-id", "fault-400-ctx")],
        Some(json!({"model": "gpt-5.4", "input": "too long"})),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{v}");
    assert!(
        v["error"]["message"]
            .as_str()
            .unwrap_or("")
            .contains("context window"),
        "R2-220: context_length_exceeded must preserve actionable message: {v}"
    );
    let (ov_400, rl_400, st_400): (Option<chrono::DateTime<Utc>>, Option<chrono::DateTime<Utc>>, String) =
        sqlx::query_as("SELECT overload_until, rate_limit_reset_at, status FROM accounts WHERE id = $1")
            .bind(aid1)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert!(ov_400.is_none() && rl_400.is_none() && st_400 == "active");

    // R2-039: 400 echoing "server_is_overloaded" must NOT cool down healthy account
    pin_sticky(env.state.clone(), "fault-400-echo").await;
    mock1
        .push(MockAction::Raw {
            status: 400,
            headers: vec![("content-type".into(), "application/json".into())],
            body: Bytes::from_static(
                br#"{"error":{"type":"invalid_request_error","message":"Unknown parameter: 'server_is_overloaded'"}}"#,
            ),
            delay_ms: 0,
        })
        .await;
    let (st, _, _) = send_json(
        &env.app,
        Method::POST,
        "/v1/responses",
        &[("user-agent", CODEX_UA), ("authorization", &auth), ("session-id", "fault-400-echo")],
        Some(json!({"model": "gpt-5.4", "input": "echo"})),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    let ov_echo: Option<chrono::DateTime<Utc>> =
        sqlx::query_scalar("SELECT overload_until FROM accounts WHERE id = $1")
            .bind(aid1)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert!(ov_echo.is_none(), "R2-039: 400 echoing overload substring must not penalize account");

    // --- 5f. Hard TCP reset upstream -> transport temp_unschedulable + failover to healthy aid2 ---
    let aid_tcp = env
        .create_account(
            "fault-tcp-reset",
            "apikey",
            json!({"api_key": "sk-up-rst", "base_url": reset_url}),
            json!({}),
            1,
            5,
            None,
            &[gid],
        )
        .await;
    // Pin sticky session specifically to aid_tcp
    {
        let mut h = HeaderMap::new();
        h.insert("session-id", HeaderValue::from_static("fault-tcp-rst"));
        let sh = apicloud_openai::transform::derive_session_hash(&h, None).unwrap();
        let mut conn = env.state.redis.manager();
        let _: () = redis::cmd("SET")
            .arg(apicloud_redis::lua::sticky_session_key(gid, &sh))
            .arg(aid_tcp.to_string())
            .arg("EX")
            .arg(300)
            .query_async(&mut conn)
            .await
            .unwrap();
    }
    let (st, _, v) = send_json(
        &env.app,
        Method::POST,
        "/v1/responses",
        &[("user-agent", CODEX_UA), ("authorization", &auth), ("session-id", "fault-tcp-rst")],
        Some(json!({"model": "gpt-5.4", "input": "tcp reset"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "TCP reset must failover to healthy account: {v}");
    assert!(reset_hits.load(Ordering::SeqCst) >= 1);
    let rst_reason: Option<String> =
        sqlx::query_scalar("SELECT temp_unschedulable_reason FROM accounts WHERE id = $1")
            .bind(aid_tcp)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert!(rst_reason.as_deref().unwrap_or("").starts_with("transport:"));
    sqlx::query("UPDATE accounts SET status = 'disabled' WHERE id = $1")
        .bind(aid_tcp)
        .execute(&env.state.db)
        .await
        .unwrap();
    env.state.reload_scheduler_snapshot().await;

    // --- 5g. Broken primary proxy with fallback_mode='direct' succeeds via direct failover (R2-063) ---
    // Bind and immediately drop a TCP listener to obtain a guaranteed refused local port
    let dead_port = {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        l.local_addr().unwrap().port() as i32
    };
    let dead_proxy_id = env
        .create_proxy("dead-direct-fb", "127.0.0.1", dead_port, "active", "direct", None)
        .await;
    let aid_px_fb = env
        .create_account(
            "px-direct-fb-acc",
            "apikey",
            json!({"api_key": "sk-up-px", "base_url": mock2_url}),
            json!({}),
            1,
            5,
            Some(dead_proxy_id),
            &[gid],
        )
        .await;
    {
        let mut h = HeaderMap::new();
        h.insert("session-id", HeaderValue::from_static("fault-px-fb"));
        let sh = apicloud_openai::transform::derive_session_hash(&h, None).unwrap();
        let mut conn = env.state.redis.manager();
        let _: () = redis::cmd("SET")
            .arg(apicloud_redis::lua::sticky_session_key(gid, &sh))
            .arg(aid_px_fb.to_string())
            .arg("EX")
            .arg(300)
            .query_async(&mut conn)
            .await
            .unwrap();
    }
    let (st, _, v) = send_json(
        &env.app,
        Method::POST,
        "/v1/responses",
        &[("user-agent", CODEX_UA), ("authorization", &auth), ("session-id", "fault-px-fb")],
        Some(json!({"model": "gpt-5.4", "input": "proxy fallback"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "R2-063: dead primary proxy with fallback_mode=direct must succeed: {v}");
    assert_eq!(v["id"], "resp_from_2");
    sqlx::query("UPDATE accounts SET status = 'disabled' WHERE id = $1")
        .bind(aid_px_fb)
        .execute(&env.state.db)
        .await
        .unwrap();
    env.state.reload_scheduler_snapshot().await;

    // --- 5h. OAuth refresh state machine (Refreshed via concurrent lock rotation, PermanentlyRejected, InProgressOrTransient) ---
    // (1) Missing refresh_token -> PermanentlyRejected
    let aid_oauth_no_rt = env
        .create_account(
            "oauth-no-rt",
            "oauth",
            json!({"access_token": "old-tok-1"}),
            json!({}),
            20,
            5,
            None,
            &[],
        )
        .await;
    match env.state.refresh_and_persist_oauth_token(aid_oauth_no_rt).await {
        OAuthRefreshOutcome::PermanentlyRejected(msg) => {
            assert!(
                msg.contains("no refresh_token"),
                "missing refresh_token rejection reason mismatch"
            );
        }
        OAuthRefreshOutcome::Refreshed(_) => {
            panic!("Expected PermanentlyRejected for missing refresh_token, got Refreshed")
        }
        OAuthRefreshOutcome::InProgressOrTransient(_) => {
            panic!("Expected PermanentlyRejected for missing refresh_token, got InProgressOrTransient")
        }
    }

    // (2) Disabled proxy -> InProgressOrTransient (fail-closed, NEVER direct IP, NEVER marks account error!) (R2-194/R2-222)
    let dis_px = env
        .create_proxy("dis-px-oauth", "127.0.0.1", dead_port, "disabled", "none", None)
        .await;
    let aid_oauth_dis_px = env
        .create_account(
            "oauth-dis-px",
            "oauth",
            json!({"access_token": "old-tok-2", "refresh_token": "rt-2"}),
            json!({}),
            20,
            5,
            Some(dis_px),
            &[],
        )
        .await;
    match env.state.refresh_and_persist_oauth_token(aid_oauth_dis_px).await {
        OAuthRefreshOutcome::InProgressOrTransient(msg) => {
            assert!(
                msg.contains("proxy") || msg.contains("Proxy") || msg.contains("PROXY"),
                "disabled proxy transient rejection reason mismatch"
            );
        }
        OAuthRefreshOutcome::Refreshed(_) => {
            panic!("Expected InProgressOrTransient for disabled proxy, got Refreshed")
        }
        OAuthRefreshOutcome::PermanentlyRejected(_) => {
            panic!("Expected InProgressOrTransient for disabled proxy, got PermanentlyRejected")
        }
    }

    // (3) Concurrent peer refresh rotation under distributed lock -> detects DB update and returns Refreshed(new_tok)! (R2-013)
    let aid_oauth_peer = env
        .create_account(
            "oauth-peer-rot",
            "oauth",
            json!({"access_token": "old-tok-peer", "refresh_token": "rt-peer"}),
            json!({}),
            20,
            5,
            None,
            &[],
        )
        .await;
    let lock_tok = "peer-worker-lock-token";
    assert!(
        acquire_oauth_refresh_lock(&env.state.redis, aid_oauth_peer, lock_tok)
            .await
            .unwrap()
    );
    let db_rot = env.state.db.clone();
    let aes_rot = *env.state.aes_key_ref();
    let redis_rot = env.state.redis.clone();
    let rot_task = tokio::spawn(async move {
        // MOCK-LATENCY: let caller enter refresh_and_persist_oauth_token and observe held peer lock before rotating
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        let enc_new = encrypt_secret(
            &aes_rot,
            &json!({"access_token": "fresh-rotated-tok-999", "refresh_token": "rt-peer-2"}).to_string(),
        )
        .unwrap();
        sqlx::query("UPDATE accounts SET credentials_encrypted = $2, updated_at = now() + interval '1 second' WHERE id = $1")
            .bind(aid_oauth_peer)
            .bind(enc_new)
            .execute(&db_rot)
            .await
            .unwrap();
        let _ = release_oauth_refresh_lock(&redis_rot, aid_oauth_peer, lock_tok).await;
    });
    match env.state.refresh_and_persist_oauth_token(aid_oauth_peer).await {
        OAuthRefreshOutcome::Refreshed(new_tok) => {
            assert_eq!(new_tok, "fresh-rotated-tok-999");
        }
        OAuthRefreshOutcome::InProgressOrTransient(_) => {
            panic!("Expected Refreshed from concurrent peer rotation, got InProgressOrTransient")
        }
        OAuthRefreshOutcome::PermanentlyRejected(_) => {
            panic!("Expected Refreshed from concurrent peer rotation, got PermanentlyRejected")
        }
    }
    rot_task.await.unwrap();

    // (4) OAuth account with empty access_token in pool is cleanly skipped and fails over to healthy apikey account (R2-149)
    let aid_empty_tok = env
        .create_account(
            "oauth-empty-tok",
            "oauth",
            json!({"access_token": ""}),
            json!({}),
            1,
            5,
            None,
            &[gid],
        )
        .await;
    {
        let mut h = HeaderMap::new();
        h.insert("session-id", HeaderValue::from_static("fault-empty-tok"));
        let sh = apicloud_openai::transform::derive_session_hash(&h, None).unwrap();
        let mut conn = env.state.redis.manager();
        let _: () = redis::cmd("SET")
            .arg(apicloud_redis::lua::sticky_session_key(gid, &sh))
            .arg(aid_empty_tok.to_string())
            .arg("EX")
            .arg(300)
            .query_async(&mut conn)
            .await
            .unwrap();
    }
    let (st, _, _) = send_json(
        &env.app,
        Method::POST,
        "/v1/responses",
        &[("user-agent", CODEX_UA), ("authorization", &auth), ("session-id", "fault-empty-tok")],
        Some(json!({"model": "gpt-5.4", "input": "skip empty token"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "R2-149: missing OAuth token must failover to healthy account");
    sqlx::query("UPDATE accounts SET status = 'disabled' WHERE id = $1")
        .bind(aid_empty_tok)
        .execute(&env.state.db)
        .await
        .unwrap();
    env.state.reload_scheduler_snapshot().await;

    // --- 5i. Both accounts fail with 503 -> failover exhausted returns 503 + Retry-After + ops_error_logs ---
    mock1
        .push(MockAction::Raw {
            status: 503,
            headers: vec![("retry-after".into(), "30".into())],
            body: Bytes::from_static(b"busy 1"),
            delay_ms: 0,
        })
        .await;
    mock2
        .push(MockAction::Raw {
            status: 503,
            headers: vec![("retry-after".into(), "30".into())],
            body: Bytes::from_static(b"busy 2"),
            delay_ms: 0,
        })
        .await;
    let (st, rh, v) = send_json(
        &env.app,
        Method::POST,
        "/v1/responses",
        &[("user-agent", CODEX_UA), ("authorization", &auth)],
        Some(json!({"model": "gpt-5.4", "input": "all fail"})),
    )
    .await;
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "{v}");
    assert!(rh.contains_key(header::RETRY_AFTER));

    env.assert_zero_slots(uid, kid, &[aid1, aid2, aid_tcp, aid_px_fb, aid_empty_tok])
        .await;
    env.state.batcher.flush_now().await.unwrap();
    let err_cnt: i64 = sqlx::query_scalar("SELECT COUNT(*)::bigint FROM ops_error_logs")
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    assert!(err_cnt >= 2, "Expected ops_error_logs recorded, got {err_cnt}");

    env.shutdown().await;
}

// =============================================================================
// Test 6: Core Regression — Non-Stream Retries MUST NOT Double-Deduct RPM or Leak Concurrency Slots
// =============================================================================

#[tokio::test]
async fn test_non_stream_retry_invariants_no_double_rpm_no_slot_leak() {
    let _lock = TEST_MUTEX.lock().await;
    let env = TestEnv::setup().await;
    {
        let mut s = (**env.state.settings.load()).clone();
        s.scheduler.weighted_enabled = false;
        env.state.settings.store(Arc::new(s));
    }

    let (mock1_url, mock1) = spawn_mock_upstream(MockAction::JsonOk {
        body: ok_response_json("resp_m1", "gpt-5.4", 100, 20, 0),
        headers: vec![],
        delay_ms: 0,
    })
    .await;
    let (mock2_url, mock2) = spawn_mock_upstream(MockAction::JsonOk {
        body: ok_response_json("resp_m2", "gpt-5.4", 100, 20, 0),
        headers: vec![],
        delay_ms: 0,
    })
    .await;

    // Strict RPM = 2 on both user and group, strict concurrency = 1 on user and each account!
    let gid = env
        .create_group(
            "rpm-strict-pool",
            GroupOpts {
                rpm_limit: Some(2),
                ..Default::default()
            },
        )
        .await;
    let tid = env.create_team("RpmTeam", "rpm-team", &[gid]).await;
    let uid = env
        .create_user(
            "rpm@corp.test",
            tid,
            "active",
            None,
            Some(Decimal::from(100)),
            None,
            1, // user_concurrency_limit = 1
            Some(2), // user_rpm_limit = 2
        )
        .await;
    let key = "sk-rpm-strict-key-1111111111111111";
    let kid = env
        .create_api_key(uid, gid, key, "active", None, None, json!([]), json!([]))
        .await;
    let auth = format!("Bearer {key}");

    // Case A: Zero accounts -> scheduling fails pre-dispatch -> RPM MUST roll back to 0 (R2-239)!
    let (st, _, _) = send_json(
        &env.app,
        Method::POST,
        "/v1/responses",
        &[("user-agent", CODEX_UA), ("authorization", &auth)],
        Some(json!({"model": "gpt-5.4", "stream": false, "input": "no accs yet"})),
    )
    .await;
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
    env.assert_zero_slots(uid, kid, &[]).await;

    let min_bucket = Utc::now().timestamp() / 60;
    let mut conn = env.state.redis.manager();
    let u_rpm_after_rollback: i64 = redis::cmd("GET")
        .arg(format!("rpm:user:{uid}:{min_bucket}"))
        .query_async::<Option<i64>>(&mut conn)
        .await
        .unwrap()
        .unwrap_or(0);
    let g_rpm_after_rollback: i64 = redis::cmd("GET")
        .arg(format!("rpm:group:{gid}:{min_bucket}"))
        .query_async::<Option<i64>>(&mut conn)
        .await
        .unwrap()
        .unwrap_or(0);
    assert_eq!(u_rpm_after_rollback, 0, "R2-239: pre-dispatch 503 must roll back user RPM");
    assert_eq!(g_rpm_after_rollback, 0, "R2-239: pre-dispatch 503 must roll back group RPM");

    // Seed 2 accounts each with concurrency = 1
    let aid1 = env
        .create_account(
            "rpm-acc-1",
            "apikey",
            json!({"api_key": "sk-up-r1", "base_url": mock1_url}),
            json!({}),
            1,
            1,
            None,
            &[gid],
        )
        .await;
    let aid2 = env
        .create_account(
            "rpm-acc-2",
            "apikey",
            json!({"api_key": "sk-up-r2", "base_url": mock2_url}),
            json!({}),
            10,
            1,
            None,
            &[gid],
        )
        .await;

    // Case B: Non-stream HTTP 503 on aid1 -> failover to aid2 (200 OK).
    // MUST consume exactly 1 RPM (not 2!) and release all slots cleanly!
    {
        let mut h = HeaderMap::new();
        h.insert("session-id", HeaderValue::from_static("rpm-retry-1"));
        let sh = apicloud_openai::transform::derive_session_hash(&h, None).unwrap();
        let _: () = redis::cmd("SET")
            .arg(apicloud_redis::lua::sticky_session_key(gid, &sh))
            .arg(aid1.to_string())
            .arg("EX")
            .arg(300)
            .query_async(&mut conn)
            .await
            .unwrap();
    }
    mock1
        .push(MockAction::Raw {
            status: 503,
            headers: vec![],
            body: Bytes::from_static(b"overloaded"),
            delay_ms: 0,
        })
        .await;
    let (st, _, v) = send_json(
        &env.app,
        Method::POST,
        "/v1/responses",
        &[
            ("user-agent", CODEX_UA),
            ("authorization", &auth),
            ("session-id", "rpm-retry-1"),
        ],
        Some(json!({"model": "gpt-5.4", "stream": false, "input": "retry test 1"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["id"], "resp_m2");
    env.assert_zero_slots(uid, kid, &[aid1, aid2]).await;

    let min_bucket_now = Utc::now().timestamp() / 60;
    let u_rpm_1: i64 = redis::cmd("GET")
        .arg(format!("rpm:user:{uid}:{min_bucket_now}"))
        .query_async::<Option<i64>>(&mut conn)
        .await
        .unwrap()
        .unwrap_or(0);
    let g_rpm_1: i64 = redis::cmd("GET")
        .arg(format!("rpm:group:{gid}:{min_bucket_now}"))
        .query_async::<Option<i64>>(&mut conn)
        .await
        .unwrap()
        .unwrap_or(0);
    assert_eq!(u_rpm_1, 1, "Non-stream failover must NOT double-deduct user RPM!");
    assert_eq!(g_rpm_1, 1, "Non-stream failover must NOT double-deduct group RPM!");

    // Reset aid1 for Case C
    sqlx::query("UPDATE accounts SET overload_until = NULL WHERE id = $1")
        .bind(aid1)
        .execute(&env.state.db)
        .await
        .unwrap();
    env.state.ewma.reset_account(aid1);
    env.state.reload_scheduler_snapshot().await;

    // Case C: Non-stream SSE-aggregated `NonStreamResult::RetryOverload` + `RetryStripEncrypted`
    // Upstream returns Content-Type: text/event-stream even for `stream: false`, returning
    // in-stream overload on aid1 -> returns AdmissionGuard and retries aid2 (SSE completed -> JSON)!
    {
        let mut h = HeaderMap::new();
        h.insert("session-id", HeaderValue::from_static("rpm-retry-2"));
        let sh = apicloud_openai::transform::derive_session_hash(&h, None).unwrap();
        let _: () = redis::cmd("SET")
            .arg(apicloud_redis::lua::sticky_session_key(gid, &sh))
            .arg(aid1.to_string())
            .arg("EX")
            .arg(300)
            .query_async(&mut conn)
            .await
            .unwrap();
    }
    mock1
        .push(MockAction::Sse {
            headers: vec![],
            chunks: vec![(
                0,
                Bytes::from_static(
                    b"event: error\ndata: {\"type\":\"error\",\"error\":{\"code\":\"server_is_overloaded\",\"message\":\"try backup\"}}\n\n",
                ),
            )],
            abort_after_chunks: false,
        })
        .await;
    mock2
        .push(MockAction::Sse {
            headers: vec![],
            chunks: ok_sse_chunks("resp_sse_agg_ok", "Aggregated", 200, 40, 0),
            abort_after_chunks: false,
        })
        .await;

    let (st, _, v) = send_json(
        &env.app,
        Method::POST,
        "/v1/responses",
        &[
            ("user-agent", CODEX_UA),
            ("authorization", &auth),
            ("session-id", "rpm-retry-2"),
        ],
        Some(json!({"model": "gpt-5.4", "stream": false, "input": "retry sse agg"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "Non-stream SSE overload retry must succeed: {v}");
    assert_eq!(v["id"], "resp_sse_agg_ok");
    env.assert_zero_slots(uid, kid, &[aid1, aid2]).await;

    // RPM count MUST now be 2 (exact 1 per logical user request), so 3rd request hits 429 RPM limit!
    let (st_rpm, _, v_rpm) = send_json(
        &env.app,
        Method::POST,
        "/v1/responses",
        &[("user-agent", CODEX_UA), ("authorization", &auth)],
        Some(json!({"model": "gpt-5.4", "stream": false, "input": "third req hits rpm"})),
    )
    .await;
    assert_eq!(st_rpm, StatusCode::TOO_MANY_REQUESTS, "{v_rpm}");
    env.assert_zero_slots(uid, kid, &[aid1, aid2]).await;

    // Case C used `server_is_overloaded` (CapacityShed), so aid1 must remain uncooled for Case D.
    let ov_after_cs: Option<chrono::DateTime<Utc>> =
        sqlx::query_scalar("SELECT overload_until FROM accounts WHERE id = $1")
            .bind(aid1)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert!(ov_after_cs.is_none(), "CapacityShed must not set overload_until on aid1");

    // Case D: Non-stream upstream returns malformed non-JSON body or SSE `response.failed` -> 502 + zero slots (R2-036/R2-234)
    // Pin both requests deterministically to aid1 so weighted Top-K cannot randomly hit mock2's default 200 OK.
    let _: i64 = redis::cmd("DEL")
        .arg(format!("rpm:user:{uid}:{min_bucket_now}"))
        .arg(format!("rpm:group:{gid}:{min_bucket_now}"))
        .query_async(&mut conn)
        .await
        .unwrap();
    for sid in ["rpm-case-d-1", "rpm-case-d-2"] {
        let mut h = HeaderMap::new();
        h.insert("session-id", HeaderValue::from_static(sid));
        let sh = apicloud_openai::transform::derive_session_hash(&h, None).unwrap();
        let _: () = redis::cmd("SET")
            .arg(apicloud_redis::lua::sticky_session_key(gid, &sh))
            .arg(aid1.to_string())
            .arg("EX")
            .arg(300)
            .query_async(&mut conn)
            .await
            .unwrap();
    }
    mock1
        .push(MockAction::Raw {
            status: 200,
            headers: vec![("content-type".into(), "application/json".into())],
            body: Bytes::from_static(b"<html>not json</html>"),
            delay_ms: 0,
        })
        .await;
    let (st, _, v) = send_json(
        &env.app,
        Method::POST,
        "/v1/responses",
        &[
            ("user-agent", CODEX_UA),
            ("authorization", &auth),
            ("session-id", "rpm-case-d-1"),
        ],
        Some(json!({"model": "gpt-5.4", "stream": false, "input": "malformed json"})),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_GATEWAY, "R2-036: malformed JSON must 502: {v}");
    env.assert_zero_slots(uid, kid, &[aid1, aid2]).await;

    // Non-stream SSE `response.failed` must NOT return 200 completed (F-013/R2-036)
    mock1
        .push(MockAction::Sse {
            headers: vec![],
            chunks: vec![(
                0,
                Bytes::from_static(
                    b"event: response.failed\ndata: {\"type\":\"response.failed\",\"response\":{\"status\":\"failed\",\"error\":{\"message\":\"internal model failure\"}}}\n\n",
                ),
            )],
            abort_after_chunks: false,
        })
        .await;
    let (st, _, v) = send_json(
        &env.app,
        Method::POST,
        "/v1/responses",
        &[
            ("user-agent", CODEX_UA),
            ("authorization", &auth),
            ("session-id", "rpm-case-d-2"),
        ],
        Some(json!({"model": "gpt-5.4", "stream": false, "input": "failed sse agg"})),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_GATEWAY, "F-013: non-stream SSE response.failed must 502: {v}");
    env.assert_zero_slots(uid, kid, &[aid1, aid2]).await;

    env.shutdown().await;
}

// =============================================================================
// Test 7: Mid-Stream Faults, Pre-Output Edge Cases, Client Drop (SSE Drain & Non-Stream Billing)
// =============================================================================

#[tokio::test]
async fn test_midstream_abort_client_disconnect_and_nonstream_disconnect_billing() {
    let _lock = TEST_MUTEX.lock().await;
    let env = TestEnv::setup().await;
    {
        let mut s = (**env.state.settings.load()).clone();
        s.scheduler.weighted_enabled = false;
        env.state.settings.store(Arc::new(s));
    }

    let (mock1_url, mock1) = spawn_mock_upstream(MockAction::Sse {
        headers: vec![],
        chunks: ok_sse_chunks("resp_sse_m1", "From M1", 500, 100, 0),
        abort_after_chunks: false,
    })
    .await;
    let (mock2_url, _mock2) = spawn_mock_upstream(MockAction::Sse {
        headers: vec![],
        chunks: ok_sse_chunks("resp_sse_m2", "From Backup M2", 500, 100, 0),
        abort_after_chunks: false,
    })
    .await;

    let gid = env.create_group("midstream-pool", GroupOpts::default()).await;
    let tid = env.create_team("MidTeam", "mid-team", &[gid]).await;
    let uid = env
        .create_user(
            "mid@corp.test",
            tid,
            "active",
            None,
            Some(Decimal::from(100)),
            None,
            10,
            None,
        )
        .await;
    let key = "sk-midstream-key-11111111111111111";
    let kid = env
        .create_api_key(uid, gid, key, "active", None, None, json!([]), json!([]))
        .await;
    let auth = format!("Bearer {key}");

    let aid1 = env
        .create_account(
            "mid-acc-1",
            "apikey",
            json!({"api_key": "sk-up-mid1", "base_url": mock1_url}),
            json!({}),
            1,
            5,
            None,
            &[gid],
        )
        .await;
    let aid2 = env
        .create_account(
            "mid-acc-2",
            "apikey",
            json!({"api_key": "sk-up-mid2", "base_url": mock2_url}),
            json!({}),
            10,
            5,
            None,
            &[gid],
        )
        .await;

    let pin_aid1 = |state: AppState, sid: &str| {
        let sid = sid.to_string();
        async move {
            sqlx::query("UPDATE accounts SET status='active', overload_until=NULL, rate_limit_reset_at=NULL, temp_unschedulable_until=NULL WHERE id=$1")
                .bind(aid1)
                .execute(&state.db)
                .await
                .unwrap();
            state.ewma.reset_account(aid1);
            state.reload_scheduler_snapshot().await;
            let mut h = HeaderMap::new();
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

    // 7a. R2-037: `response.created` echoing literal `"output_text.delta"` followed by overload MUST still failover!
    pin_aid1(env.state.clone(), "sse-r2-037").await;
    mock1
        .push(MockAction::Sse {
            headers: vec![],
            chunks: vec![
                (
                    0,
                    Bytes::from_static(
                        b"event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_lit\",\"instructions\":\"mention output_text.delta here\"}}\n\n",
                    ),
                ),
                (
                    5,
                    Bytes::from_static(
                        b"event: response.failed\ndata: {\"type\":\"response.failed\",\"response\":{\"error\":{\"code\":\"server_is_overloaded\",\"message\":\"overloaded\"}}}\n\n",
                    ),
                ),
            ],
            abort_after_chunks: false,
        })
        .await;
    let (st, _, raw) = send_req(
        &env.app,
        Method::POST,
        "/v1/responses",
        &[
            ("user-agent", CODEX_UA),
            ("authorization", &auth),
            ("session-id", "sse-r2-037"),
            ("content-type", "application/json"),
        ],
        Bytes::from(json!({"model": "gpt-5.4", "stream": true, "input": "test r2-037"}).to_string()),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(
        String::from_utf8_lossy(&raw).contains("From Backup M2"),
        "R2-037: must failover to backup M2: {}",
        String::from_utf8_lossy(&raw)
    );
    env.assert_zero_slots(uid, kid, &[aid1, aid2]).await;

    // 7b. R2-123: Unterminated EOF overload frame (no trailing `\n`) MUST still trigger pre-output failover!
    pin_aid1(env.state.clone(), "sse-r2-123").await;
    mock1
        .push(MockAction::Sse {
            headers: vec![],
            chunks: vec![(
                0,
                Bytes::from_static(
                    b"data: {\"type\":\"error\",\"error\":{\"code\":\"server_is_overloaded\",\"message\":\"eof no newline\"}}",
                ),
            )],
            abort_after_chunks: false,
        })
        .await;
    let (st, _, raw) = send_req(
        &env.app,
        Method::POST,
        "/v1/responses",
        &[
            ("user-agent", CODEX_UA),
            ("authorization", &auth),
            ("session-id", "sse-r2-123"),
            ("content-type", "application/json"),
        ],
        Bytes::from(json!({"model": "gpt-5.4", "stream": true, "input": "test r2-123"}).to_string()),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(
        String::from_utf8_lossy(&raw).contains("From Backup M2"),
        "R2-123: unterminated EOF overload frame must failover"
    );
    env.assert_zero_slots(uid, kid, &[aid1, aid2]).await;

    // 7c. R2-040: Empty SSE stream early EOF MUST failover (not return empty 200 OK!)
    pin_aid1(env.state.clone(), "sse-empty-eof").await;
    mock1
        .push(MockAction::Sse {
            headers: vec![],
            chunks: vec![],
            abort_after_chunks: false,
        })
        .await;
    let (st, _, raw) = send_req(
        &env.app,
        Method::POST,
        "/v1/responses",
        &[
            ("user-agent", CODEX_UA),
            ("authorization", &auth),
            ("session-id", "sse-empty-eof"),
            ("content-type", "application/json"),
        ],
        Bytes::from(json!({"model": "gpt-5.4", "stream": true, "input": "empty eof"}).to_string()),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(String::from_utf8_lossy(&raw).contains("From Backup M2"));
    env.assert_zero_slots(uid, kid, &[aid1, aid2]).await;

    // 7d. Pre-output rate limit (`usage_limit_reached`) -> rate-limits aid1 and fails over to aid2
    pin_aid1(env.state.clone(), "sse-pre-rl").await;
    mock1
        .push(MockAction::Sse {
            headers: vec![],
            chunks: vec![(
                0,
                Bytes::from_static(
                    b"event: error\ndata: {\"type\":\"error\",\"error\":{\"code\":\"usage_limit_reached\",\"retry_after\":90}}\n\n",
                ),
            )],
            abort_after_chunks: false,
        })
        .await;
    let (st, _, raw) = send_req(
        &env.app,
        Method::POST,
        "/v1/responses",
        &[
            ("user-agent", CODEX_UA),
            ("authorization", &auth),
            ("session-id", "sse-pre-rl"),
            ("content-type", "application/json"),
        ],
        Bytes::from(json!({"model": "gpt-5.4", "stream": true, "input": "pre rl"}).to_string()),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(String::from_utf8_lossy(&raw).contains("From Backup M2"));
    env.assert_zero_slots(uid, kid, &[aid1, aid2]).await;

    // 7d-2. SSE pre-output `invalid_encrypted_content` -> strips encrypted_content & retries cleanly!
    pin_aid1(env.state.clone(), "sse-pre-strip-enc").await;
    mock1
        .push(MockAction::Sse {
            headers: vec![],
            chunks: vec![(
                0,
                Bytes::from_static(
                    b"event: error\ndata: {\"type\":\"error\",\"error\":{\"code\":\"invalid_encrypted_content\",\"message\":\"cannot verify\"}}\n\n",
                ),
            )],
            abort_after_chunks: false,
        })
        .await;
    mock1
        .push(MockAction::Sse {
            headers: vec![],
            chunks: ok_sse_chunks("resp_sse_strip_ok", "SSE Stripped OK", 200, 40, 0),
            abort_after_chunks: false,
        })
        .await;
    let (st, _, raw) = send_req(
        &env.app,
        Method::POST,
        "/v1/responses",
        &[
            ("user-agent", CODEX_UA),
            ("authorization", &auth),
            ("session-id", "sse-pre-strip-enc"),
            ("content-type", "application/json"),
        ],
        Bytes::from(
            json!({
                "model": "gpt-5.4",
                "stream": true,
                "input": [
                    {"type": "reasoning", "encrypted_content": "opaque", "summary": []},
                    {"type": "message", "role": "user", "content": "hi"}
                ]
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(String::from_utf8_lossy(&raw).contains("SSE Stripped OK"));
    env.assert_zero_slots(uid, kid, &[aid1, aid2]).await;

    // 7e. Post-commit upstream mid-stream hard TCP reset -> records ops_error_logs, bills fallback input+output, zero slots!
    pin_aid1(env.state.clone(), "sse-mid-abort").await;
    mock1
        .push(MockAction::Sse {
            headers: vec![],
            chunks: vec![
                (
                    0,
                    Bytes::from_static(
                        b"event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_aborted_1\"}}\n\n",
                    ),
                ),
                (
                    5,
                    Bytes::from_static(
                        b"event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"Partial answer before crash\"}\n\n",
                    ),
                ),
            ],
            abort_after_chunks: true,
        })
        .await;
    let (st, _, raw) = send_req(
        &env.app,
        Method::POST,
        "/v1/responses",
        &[
            ("user-agent", CODEX_UA),
            ("authorization", &auth),
            ("session-id", "sse-mid-abort"),
            ("content-type", "application/json"),
        ],
        Bytes::from(
            json!({"model": "gpt-5.4", "stream": true, "input": "a sufficiently long prompt to trigger fallback input token billing"}).to_string(),
        ),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(String::from_utf8_lossy(&raw).contains("Partial answer before crash"));
    env.assert_zero_slots(uid, kid, &[aid1, aid2]).await;
    env.state.batcher.flush_now().await.unwrap();

    let abort_err_cnt: i64 = sqlx::query_scalar(
        "SELECT COUNT(*)::bigint FROM ops_error_logs WHERE user_id = $1 AND status_code = 502",
    )
    .bind(uid)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert!(abort_err_cnt >= 1, "R2-234: post-commit SSE abort must write ops_error_logs");

    // 7f. Post-commit in-stream rate limit & overload -> cools down account & clears sticky
    for (sid, err_code) in [
        ("sse-post-rl", "usage_limit_reached"),
        ("sse-post-ov", "server_is_overloaded"),
    ] {
        pin_aid1(env.state.clone(), sid).await;
        mock1
            .push(MockAction::Sse {
                headers: vec![],
                chunks: vec![
                    (
                        0,
                        Bytes::from_static(
                            b"event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"Start\"}\n\n",
                        ),
                    ),
                    (
                        10,
                        Bytes::from(format!(
                            "event: error\ndata: {{\"type\":\"error\",\"error\":{{\"code\":\"{err_code}\",\"message\":\"midstream fail\"}}}}\n\n"
                        )),
                    ),
                ],
                abort_after_chunks: false,
            })
            .await;
        let (st, _, _) = send_req(
            &env.app,
            Method::POST,
            "/v1/responses",
            &[
                ("user-agent", CODEX_UA),
                ("authorization", &auth),
                ("session-id", sid),
                ("content-type", "application/json"),
            ],
            Bytes::from(json!({"model": "gpt-5.4", "stream": true, "input": "post err"}).to_string()),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        env.assert_zero_slots(uid, kid, &[aid1, aid2]).await;
    }

    // 7g. Real TCP Client Drop Mid-SSE: client drops TCP socket after first delta;
    // gateway background drain MUST finish consuming upstream, bill actual usage, and release all slots!
    pin_aid1(env.state.clone(), "sse-client-drop").await;
    mock1
        .push(MockAction::Sse {
            headers: vec![],
            chunks: vec![
                (
                    0,
                    Bytes::from_static(
                        b"event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"Chunk1\"}\n\n",
                    ),
                ),
                (
                    200,
                    Bytes::from_static(
                        b"event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_drained_ok\",\"usage\":{\"input_tokens\":7777,\"output_tokens\":333}}}\n\n",
                    ),
                ),
                (0, Bytes::from_static(b"data: [DONE]\n\n")),
            ],
            abort_after_chunks: false,
        })
        .await;
    {
        let mut stream = TcpStream::connect(env.server_addr).await.unwrap();
        let body = json!({"model": "gpt-5.4", "stream": true, "input": "drop mid sse"}).to_string();
        let http_req = format!(
            "POST /v1/responses HTTP/1.1\r\nHost: 127.0.0.1\r\nUser-Agent: {CODEX_UA}\r\nAuthorization: {auth}\r\nSession-Id: sse-client-drop\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(http_req.as_bytes()).await.unwrap();
        let mut buf = vec![0u8; 4096];
        let n = stream.read(&mut buf).await.unwrap();
        assert!(n > 0, "Should receive HTTP headers / first chunk before dropping");
        // Drop client TCP connection immediately before chunk 2 arrives!
        drop(stream);
    }
    // Wait deterministically for background SSE drain to settle and flush usage (7777/333)
    env.assert_zero_slots(uid, kid, &[aid1, aid2]).await;
    let mut drained_cnt = 0i64;
    for _ in 0..80 {
        env.state.batcher.flush_now().await.unwrap();
        drained_cnt = sqlx::query_scalar(
            "SELECT COUNT(*)::bigint FROM usage_logs WHERE input_tokens = 7777 AND output_tokens = 333",
        )
        .fetch_one(&env.state.db)
        .await
        .unwrap();
        if drained_cnt == 1 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert_eq!(
        drained_cnt, 1,
        "Background SSE drain must capture terminal usage (7777/333) after client drop!"
    );

    // 7h. R2-186: Real TCP Client Drop During Non-Stream Body Read MUST NOT Bypass Billing ($0)!
    pin_aid1(env.state.clone(), "ns-client-drop").await;
    mock1
        .push(MockAction::DelayedBodyJson {
            body: ok_response_json("resp_ns_detached", "gpt-5.4", 8888, 444, 0),
            delay_ms: 350,
        })
        .await;
    {
        let mut stream = TcpStream::connect(env.server_addr).await.unwrap();
        let body = json!({"model": "gpt-5.4", "stream": false, "input": "drop nonstream"}).to_string();
        let http_req = format!(
            "POST /v1/responses HTTP/1.1\r\nHost: 127.0.0.1\r\nUser-Agent: {CODEX_UA}\r\nAuthorization: {auth}\r\nSession-Id: ns-client-drop\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(http_req.as_bytes()).await.unwrap();
        // Wait deterministically until user concurrency slot is acquired (upstream 200 headers arrived -> bg_tasks running),
        // then drop TCP before the 350ms body arrives!
        let mut slot_seen = false;
        for _ in 0..40 {
            let mut c = env.state.redis.manager();
            let n: i64 = redis::cmd("ZCARD")
                .arg(user_concurrency_key(uid))
                .query_async(&mut c)
                .await
                .unwrap();
            if n >= 1 {
                slot_seen = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(slot_seen, "Expected non-stream request to acquire concurrency slot");
        // MOCK-LATENCY: allow handler to enter response body read before client drops TCP mid-body (mock delays 350ms)
        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
        drop(stream);
    }
    env.assert_zero_slots(uid, kid, &[aid1, aid2]).await;
    let mut detached_cost: Option<Decimal> = None;
    for _ in 0..80 {
        env.state.batcher.flush_now().await.unwrap();
        detached_cost = sqlx::query_scalar(
            "SELECT actual_cost FROM usage_logs WHERE input_tokens = 8888 AND output_tokens = 444",
        )
        .fetch_optional(&env.state.db)
        .await
        .unwrap();
        if detached_cost.is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert!(
        detached_cost.is_some_and(|c| c > Decimal::ZERO),
        "R2-186: client disconnect during non-stream must still complete detached billing! got {detached_cost:?}"
    );

    env.shutdown().await;
}

// =============================================================================
// Test 8: Quota Exhaustion (1d/7d/Key), Concurrency Cap, Unhealthy Pool & Sticky Escape
// =============================================================================

#[tokio::test]
async fn test_quota_exhaustion_concurrency_cap_and_sticky_escape() {
    let _lock = TEST_MUTEX.lock().await;
    let env = TestEnv::setup().await;
    {
        let mut s = (**env.state.settings.load()).clone();
        s.scheduler.weighted_enabled = false;
        env.state.settings.store(Arc::new(s));
    }

    let (mock1_url, mock1) = spawn_mock_upstream(MockAction::JsonOk {
        body: ok_response_json("resp_sticky_1", "gpt-5.4", 1000, 200, 0),
        headers: vec![],
        delay_ms: 0,
    })
    .await;
    let (mock2_url, mock2) = spawn_mock_upstream(MockAction::JsonOk {
        body: ok_response_json("resp_sticky_2", "gpt-5.4", 1000, 200, 0),
        headers: vec![],
        delay_ms: 0,
    })
    .await;

    let gid = env.create_group("quota-sticky-pool", GroupOpts::default()).await;
    let tid = env.create_team("QuotaTeam", "quota-team", &[gid]).await;

    let aid1 = env
        .create_account(
            "sticky-acc-1",
            "apikey",
            json!({"api_key": "sk-up-s1", "base_url": mock1_url}),
            json!({}),
            1,
            5,
            None,
            &[gid],
        )
        .await;
    let aid2 = env
        .create_account(
            "sticky-acc-2",
            "apikey",
            json!({"api_key": "sk-up-s2", "base_url": mock2_url}),
            json!({}),
            5,
            5,
            None,
            &[gid],
        )
        .await;

    // --- 8a. 7d = $0 fail-closed quota exhaustion -> 429 ---
    let uid_zero7d = env
        .create_user(
            "zero7d@corp.test",
            tid,
            "active",
            None,
            Some(Decimal::ZERO),
            None,
            5,
            None,
        )
        .await;
    let key_z7 = "sk-zero7d-key-11111111111111111111";
    let kid_z7 = env
        .create_api_key(uid_zero7d, gid, key_z7, "active", None, None, json!([]), json!([]))
        .await;
    let (st, _, v) = send_json(
        &env.app,
        Method::POST,
        "/v1/responses",
        &[("user-agent", CODEX_UA), ("authorization", &format!("Bearer {key_z7}"))],
        Some(json!({"model": "gpt-5.4", "input": "blocked 7d"})),
    )
    .await;
    assert_eq!(st, StatusCode::TOO_MANY_REQUESTS, "{v}");
    assert!(v["error"]["code"].as_str().unwrap_or("").contains("QUOTA"), "{v}");
    env.assert_zero_slots(uid_zero7d, kid_z7, &[aid1, aid2]).await;

    // --- 8b. 1d quota exhausted after 1 billable request ---
    let uid_1d = env
        .create_user(
            "cap1d@corp.test",
            tid,
            "active",
            Some(Decimal::new(2, 2)), // $0.02 daily limit
            Some(Decimal::from(50)),
            None,
            5,
            None,
        )
        .await;
    let key_1d = "sk-cap1d-key-222222222222222222222";
    let kid_1d = env
        .create_api_key(uid_1d, gid, key_1d, "active", None, None, json!([]), json!([]))
        .await;
    // First request incurs >$0.02 (10,000 in / 2,000 out on gpt-5.4)
    mock1
        .push(MockAction::JsonOk {
            body: ok_response_json("resp_spend_1d", "gpt-5.4", 10_000, 2_000, 0),
            headers: vec![],
            delay_ms: 0,
        })
        .await;
    mock2
        .push(MockAction::JsonOk {
            body: ok_response_json("resp_spend_1d", "gpt-5.4", 10_000, 2_000, 0),
            headers: vec![],
            delay_ms: 0,
        })
        .await;
    let (st, _, _) = send_json(
        &env.app,
        Method::POST,
        "/v1/responses",
        &[("user-agent", CODEX_UA), ("authorization", &format!("Bearer {key_1d}"))],
        Some(json!({"model": "gpt-5.4", "input": "spend 1d"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    env.assert_zero_slots(uid_1d, kid_1d, &[aid1, aid2]).await;

    let (st, _, v) = send_json(
        &env.app,
        Method::POST,
        "/v1/responses",
        &[("user-agent", CODEX_UA), ("authorization", &format!("Bearer {key_1d}"))],
        Some(json!({"model": "gpt-5.4", "input": "over 1d"})),
    )
    .await;
    assert_eq!(st, StatusCode::TOO_MANY_REQUESTS, "{v}");
    assert!(v["error"]["code"].as_str().unwrap_or("").contains("1D"), "{v}");
    // Verify Redis user quota hash has usage_1d > 0
    let mut conn = env.state.redis.manager();
    let u1d_micros: i64 = redis::cmd("HGET")
        .arg(user_quota_key(uid_1d))
        .arg("usage_1d")
        .query_async(&mut conn)
        .await
        .unwrap();
    assert!(u1d_micros > 2_000_000, "usage_1d should exceed $0.02, got {u1d_micros}");

    // --- 8c. API Key sub-quota (rate_limit_1d = $0.01) exhausted while user has plenty ---
    let uid_kcap = env
        .create_user(
            "kcap@corp.test",
            tid,
            "active",
            Some(Decimal::from(100)),
            Some(Decimal::from(100)),
            None,
            5,
            None,
        )
        .await;
    let key_kcap = "sk-keycap-key-33333333333333333333";
    let kid_kcap = env
        .create_api_key(
            uid_kcap,
            gid,
            key_kcap,
            "active",
            None,
            Some(Decimal::new(1, 2)), // $0.01 key limit
            json!([]),
            json!([]),
        )
        .await;
    mock1
        .push(MockAction::JsonOk {
            body: ok_response_json("resp_kcap", "gpt-5.4", 10_000, 2_000, 0),
            headers: vec![],
            delay_ms: 0,
        })
        .await;
    mock2
        .push(MockAction::JsonOk {
            body: ok_response_json("resp_kcap", "gpt-5.4", 10_000, 2_000, 0),
            headers: vec![],
            delay_ms: 0,
        })
        .await;
    let (st, _, _) = send_json(
        &env.app,
        Method::POST,
        "/v1/responses",
        &[("user-agent", CODEX_UA), ("authorization", &format!("Bearer {key_kcap}"))],
        Some(json!({"model": "gpt-5.4", "input": "spend key"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _, v) = send_json(
        &env.app,
        Method::POST,
        "/v1/responses",
        &[("user-agent", CODEX_UA), ("authorization", &format!("Bearer {key_kcap}"))],
        Some(json!({"model": "gpt-5.4", "input": "over key"})),
    )
    .await;
    assert_eq!(st, StatusCode::TOO_MANY_REQUESTS, "{v}");
    assert!(v["error"]["code"].as_str().unwrap_or("").contains("KEY_QUOTA"), "{v}");
    let k1d_micros: i64 = redis::cmd("HGET")
        .arg(api_key_quota_key(kid_kcap))
        .arg("usage_1d")
        .query_async(&mut conn)
        .await
        .unwrap();
    assert!(k1d_micros > 1_000_000);
    env.assert_zero_slots(uid_kcap, kid_kcap, &[aid1, aid2]).await;

    // --- 8d. User concurrency cap = 1: slow in-flight request blocks concurrent 2nd request with 429 ---
    mock1.clear_queue().await;
    mock2.clear_queue().await;
    let uid_conc = env
        .create_user(
            "conc@corp.test",
            tid,
            "active",
            None,
            Some(Decimal::from(100)),
            None,
            1, // max 1 concurrent
            None,
        )
        .await;
    let key_conc = "sk-conc-key-4444444444444444444444";
    let kid_conc = env
        .create_api_key(uid_conc, gid, key_conc, "active", None, None, json!([]), json!([]))
        .await;
    let auth_conc = format!("Bearer {key_conc}");
    mock1
        .push(MockAction::JsonOk {
            body: ok_response_json("resp_slow_conc", "gpt-5.4", 100, 20, 0),
            headers: vec![],
            delay_ms: 400,
        })
        .await;
    mock2
        .push(MockAction::JsonOk {
            body: ok_response_json("resp_slow_conc", "gpt-5.4", 100, 20, 0),
            headers: vec![],
            delay_ms: 400,
        })
        .await;
    let app_slow = env.app.clone();
    let auth_slow = auth_conc.clone();
    let slow_task = tokio::spawn(async move {
        send_json(
            &app_slow,
            Method::POST,
            "/v1/responses",
            &[("user-agent", CODEX_UA), ("authorization", &auth_slow)],
            Some(json!({"model": "gpt-5.4", "input": "hold slot"})),
        )
        .await
    });
    // Deterministically poll Redis until slow_task holds the user concurrency slot (zero flaky sleep!)
    let mut held = false;
    for _ in 0..80 {
        let cur: i64 = redis::cmd("ZCARD")
            .arg(user_concurrency_key(uid_conc))
            .query_async(&mut conn)
            .await
            .unwrap();
        if cur == 1 {
            held = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(held, "slow_task must acquire user concurrency slot");
    let (st_conc2, _, v_conc2) = send_json(
        &env.app,
        Method::POST,
        "/v1/responses",
        &[("user-agent", CODEX_UA), ("authorization", &auth_conc)],
        Some(json!({"model": "gpt-5.4", "input": "concurrent blocked"})),
    )
    .await;
    assert_eq!(st_conc2, StatusCode::TOO_MANY_REQUESTS, "{v_conc2}");
    assert!(
        v_conc2["error"]["code"].as_str().unwrap_or("").contains("CONCURRENCY"),
        "{v_conc2}"
    );
    let (st_slow, _, _) = slow_task.await.unwrap();
    assert_eq!(st_slow, StatusCode::OK);
    env.assert_zero_slots(uid_conc, kid_conc, &[aid1, aid2]).await;

    // --- 8e. Sticky Hit, Layer-1 `previous_response_id` Hit, & High-Latency / High-Error Sticky Escape (R2-190) ---
    mock1.clear_queue().await;
    mock2.clear_queue().await;
    let uid_st = env
        .create_user(
            "sticky@corp.test",
            tid,
            "active",
            None,
            Some(Decimal::from(100)),
            None,
            5,
            None,
        )
        .await;
    let key_st = "sk-sticky-key-55555555555555555555";
    let kid_st = env
        .create_api_key(uid_st, gid, key_st, "active", None, None, json!([]), json!([]))
        .await;
    let auth_st = format!("Bearer {key_st}");

    // First call establishes sticky session -> determine which account won (aid1 or aid2)
    let (st, _, v1) = send_json(
        &env.app,
        Method::POST,
        "/v1/responses",
        &[("user-agent", CODEX_UA), ("authorization", &auth_st)],
        Some(json!({
            "model": "gpt-5.4",
            "prompt_cache_key": "sticky-escape-session-01",
            "input": "turn 1"
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{v1}");
    let first_resp_id = v1["id"].as_str().unwrap().to_string();
    let pinned_aid = if first_resp_id == "resp_sticky_1" {
        aid1
    } else {
        aid2
    };
    let other_resp_id = if pinned_aid == aid1 {
        "resp_sticky_2"
    } else {
        "resp_sticky_1"
    };

    // Next 3 calls with same prompt_cache_key MUST consistently hit the SAME pinned account
    for i in 2..=4 {
        let (st, _, vi) = send_json(
            &env.app,
            Method::POST,
            "/v1/responses",
            &[("user-agent", CODEX_UA), ("authorization", &auth_st)],
            Some(json!({
                "model": "gpt-5.4",
                "prompt_cache_key": "sticky-escape-session-01",
                "input": format!("turn {i}")
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(
            vi["id"].as_str().unwrap(),
            first_resp_id,
            "Sticky session must consistently hit pinned account"
        );
    }

    // Layer-1 `previous_response_id` routing even without prompt_cache_key hits pinned account
    let (st, _, v_prev) = send_json(
        &env.app,
        Method::POST,
        "/v1/responses",
        &[("user-agent", CODEX_UA), ("authorization", &auth_st)],
        Some(json!({
            "model": "gpt-5.4",
            "previous_response_id": first_resp_id,
            "input": "follow-up via previous_response_id"
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(v_prev["id"].as_str().unwrap(), first_resp_id);

    // Inject high EWMA error rate on pinned account (samples >= 3 && error_rate > sticky_escape_error_rate)
    for _ in 0..10 {
        env.state.ewma.record_error(pinned_aid);
    }
    let (st, _, v_esc_err) = send_json(
        &env.app,
        Method::POST,
        "/v1/responses",
        &[("user-agent", CODEX_UA), ("authorization", &auth_st)],
        Some(json!({
            "model": "gpt-5.4",
            "prompt_cache_key": "sticky-escape-session-01",
            "input": "escape high error rate"
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        v_esc_err["id"].as_str().unwrap(),
        other_resp_id,
        "R2-190: High error rate on pinned account MUST trigger Sticky Escape to healthy account!"
    );

    // Inject high EWMA TTFT on the newly pinned account -> MUST escape back when peer has healthy samples (BE-02)!
    let other_aid = if pinned_aid == aid1 { aid2 } else { aid1 };
    env.state.ewma.reset_account(pinned_aid);
    for _ in 0..3 {
        env.state.ewma.record_success(pinned_aid, 500.0);
    }
    for _ in 0..10 {
        env.state.ewma.record_success(other_aid, 50_000.0); // 50s TTFT >> sticky_escape_ttft_ms
    }
    let (st, _, v_esc_ttft) = send_json(
        &env.app,
        Method::POST,
        "/v1/responses",
        &[("user-agent", CODEX_UA), ("authorization", &auth_st)],
        Some(json!({
            "model": "gpt-5.4",
            "prompt_cache_key": "sticky-escape-session-01",
            "input": "escape high latency"
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        v_esc_ttft["id"].as_str().unwrap(),
        first_resp_id,
        "R2-190: High TTFT on pinned account MUST trigger Sticky Escape!"
    );

    env.assert_zero_slots(uid_st, kid_st, &[aid1, aid2]).await;
    env.shutdown().await;
}

// =============================================================================
// Test 9: Embeddings & Images Full Upstream Fault-Injection Matrix (`proxy_apikey_json_endpoint`)
// =============================================================================

#[tokio::test]
async fn test_embeddings_and_images_upstream_fault_injection_matrix() {
    let _lock = TEST_MUTEX.lock().await;
    let env = TestEnv::setup().await;

    let ok_emb = json!({
        "object": "list",
        "data": [{"object": "embedding", "index": 0, "embedding": [0.5]}],
        "model": "text-embedding-3-small",
        "usage": {"prompt_tokens": 50, "total_tokens": 50}
    });
    let (mock1_url, mock1) = spawn_mock_upstream(MockAction::JsonOk {
        body: ok_emb.clone(),
        headers: vec![],
        delay_ms: 0,
    })
    .await;
    let (mock2_url, mock2) = spawn_mock_upstream(MockAction::JsonOk {
        body: json!({
            "object": "list",
            "data": [{"object": "embedding", "index": 0, "embedding": [0.9]}],
            "model": "text-embedding-3-small",
            "usage": {"prompt_tokens": 60, "total_tokens": 60}
        }),
        headers: vec![],
        delay_ms: 0,
    })
    .await;
    let (reset_url, _rst_hits) = spawn_tcp_reset_upstream().await;

    let gid = env
        .create_group(
            "emb-fault-pool",
            GroupOpts {
                allow_image_generation: true,
                rpm_limit: Some(50),
                ..Default::default()
            },
        )
        .await;
    let tid = env.create_team("EmbTeam", "emb-team", &[gid]).await;
    let uid = env
        .create_user(
            "emb@corp.test",
            tid,
            "active",
            None,
            Some(Decimal::from(100)),
            None,
            10,
            Some(50),
        )
        .await;
    let key = "sk-emb-fault-key-11111111111111111";
    let kid = env
        .create_api_key(uid, gid, key, "active", None, None, json!([]), json!([]))
        .await;
    let auth = format!("Bearer {key}");

    // 1. Missing model -> 400 MODEL_REQUIRED
    let (st, _, v) = send_json(
        &env.app,
        Method::POST,
        "/v1/embeddings",
        &[("user-agent", OPENAI_PY_UA), ("authorization", &auth)],
        Some(json!({"input": "no model"})),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{v}");
    assert_eq!(v["error"]["code"], "MODEL_REQUIRED");

    // 2. Zero accounts -> 503 NO_AVAILABLE_ACCOUNTS + RPM rollback (R2-239)
    let (st, _, v) = send_json(
        &env.app,
        Method::POST,
        "/v1/embeddings",
        &[("user-agent", OPENAI_PY_UA), ("authorization", &auth)],
        Some(json!({"model": "text-embedding-3-small", "input": "empty pool"})),
    )
    .await;
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "{v}");
    env.assert_zero_slots(uid, kid, &[]).await;

    // 3. Seed acc1 (priority 1) and acc2 (priority 10)
    let aid1 = env
        .create_account(
            "emb-acc-1",
            "apikey",
            json!({"api_key": "sk-emb-1", "base_url": mock1_url}),
            json!({}),
            1,
            5,
            None,
            &[gid],
        )
        .await;
    let aid2 = env
        .create_account(
            "emb-acc-2",
            "apikey",
            json!({"api_key": "sk-emb-2", "base_url": mock2_url}),
            json!({}),
            10,
            5,
            None,
            &[gid],
        )
        .await;

    let reset_aid1 = |state: AppState| async move {
        sqlx::query(
            "UPDATE accounts SET status='active', schedulable=TRUE, error_message=NULL, rate_limit_reset_at=NULL, overload_until=NULL, temp_unschedulable_until=NULL, temp_unschedulable_reason=NULL WHERE id=$1",
        )
        .bind(aid1)
        .execute(&state.db)
        .await
        .unwrap();
        state.ewma.reset_account(aid1);
        state.reload_scheduler_snapshot().await;
    };

    // Disable weighted randomness so `priority = 1` strictly precedes `priority = 10` (100% deterministic!)
    {
        let mut s = (**env.state.settings.load()).clone();
        s.scheduler.weighted_enabled = false;
        env.state.settings.store(Arc::new(s));
    }

    type EmbFaultCase<'a> = (&'a str, u16, Vec<(String, String)>, &'a [u8]);
    let fault_cases: Vec<EmbFaultCase<'_>> = vec![
        (
            "deactivated",
            403,
            vec![("content-type".into(), "application/json".into())],
            br#"{"error":{"code":"account_deactivated","message":"Account deactivated"}}"#,
        ),
        (
            "ip_rejected",
            403,
            vec![("content-type".into(), "application/json".into())],
            br#"{"error":{"code":"unsupported_country_region_territory","message":"Your IP is not authorized"}}"#,
        ),
        (
            "cf_html_403",
            403,
            vec![("content-type".into(), "text/html".into())],
            b"<!DOCTYPE html><html>Just a moment</html>",
        ),
        (
            "json_403",
            403,
            vec![("content-type".into(), "application/json".into())],
            br#"{"error":{"code":"org_forbidden","message":"Forbidden"}}"#,
        ),
        (
            "rate_limit_429",
            429,
            vec![("retry-after".into(), "40".into())],
            br#"{"error":{"code":"rate_limit_exceeded","message":"Slow down"}}"#,
        ),
        (
            "overload_503",
            503,
            vec![("retry-after".into(), "20".into())],
            b"overloaded",
        ),
        (
            "auth_401",
            401,
            vec![("content-type".into(), "application/json".into())],
            br#"{"error":{"code":"invalid_api_key","message":"Bad key"}}"#,
        ),
    ];

    for (label, status, hdrs, body) in fault_cases {
        reset_aid1(env.state.clone()).await;
        mock1.clear_queue().await;
        let hits1_before = mock1.hit_count();
        mock1
            .push(MockAction::Raw {
                status,
                headers: hdrs,
                body: Bytes::copy_from_slice(body),
                delay_ms: 0,
            })
            .await;
        let (st, _, v) = send_json(
            &env.app,
            Method::POST,
            "/v1/embeddings",
            &[("user-agent", OPENAI_PY_UA), ("authorization", &auth)],
            Some(json!({"model": "text-embedding-3-small", "input": label})),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "embeddings {label} must failover to acc2: {v}");
        assert_eq!(
            mock1.hit_count(),
            hits1_before + 1,
            "embeddings {label} must have hit primary mock1 before failing over"
        );
        match label {
            "deactivated" | "auth_401" => {
                let s: String = sqlx::query_scalar("SELECT status FROM accounts WHERE id = $1")
                    .bind(aid1)
                    .fetch_one(&env.state.db)
                    .await
                    .unwrap();
                assert_eq!(s, "error", "embeddings {label} must mark aid1 status='error'");
            }
            "ip_rejected" | "cf_html_403" | "json_403" => {
                let r: Option<String> =
                    sqlx::query_scalar("SELECT temp_unschedulable_reason FROM accounts WHERE id = $1")
                        .bind(aid1)
                        .fetch_one(&env.state.db)
                        .await
                        .unwrap();
                assert!(r.is_some(), "embeddings {label} must set temp_unschedulable_reason");
            }
            "rate_limit_429" => {
                let rl: Option<chrono::DateTime<Utc>> =
                    sqlx::query_scalar("SELECT rate_limit_reset_at FROM accounts WHERE id = $1")
                        .bind(aid1)
                        .fetch_one(&env.state.db)
                        .await
                        .unwrap();
                assert!(rl.is_some(), "embeddings 429 must set rate_limit_reset_at");
            }
            "overload_503" => {
                let ov: Option<chrono::DateTime<Utc>> =
                    sqlx::query_scalar("SELECT overload_until FROM accounts WHERE id = $1")
                        .bind(aid1)
                        .fetch_one(&env.state.db)
                        .await
                        .unwrap();
                assert!(ov.is_some(), "embeddings 503 must set overload_until");
            }
            _ => unreachable!(),
        }
        env.assert_zero_slots(uid, kid, &[aid1, aid2]).await;
    }

    // 4. ClientOrPolicyError (400) -> returns 400 directly without penalizing account
    reset_aid1(env.state.clone()).await;
    mock1.clear_queue().await;
    mock2.clear_queue().await;
    mock1
        .push(MockAction::Raw {
            status: 400,
            headers: vec![("content-type".into(), "application/json".into())],
            body: Bytes::from_static(
                br#"{"error":{"type":"invalid_request_error","message":"Input array cannot be empty"}}"#,
            ),
            delay_ms: 0,
        })
        .await;
    mock2
        .push(MockAction::Raw {
            status: 400,
            headers: vec![("content-type".into(), "application/json".into())],
            body: Bytes::from_static(
                br#"{"error":{"type":"invalid_request_error","message":"Input array cannot be empty"}}"#,
            ),
            delay_ms: 0,
        })
        .await;
    let (st, _, v) = send_json(
        &env.app,
        Method::POST,
        "/v1/embeddings",
        &[("user-agent", OPENAI_PY_UA), ("authorization", &auth)],
        Some(json!({"model": "text-embedding-3-small", "input": ""})),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{v}");
    assert!(v["error"]["message"].as_str().unwrap_or("").contains("empty"));
    env.assert_zero_slots(uid, kid, &[aid1, aid2]).await;

    // 5. Upstream 200 headers followed by mid-body TCP abort -> 502 + zero slots (R2-122)
    reset_aid1(env.state.clone()).await;
    mock1.clear_queue().await;
    mock2.clear_queue().await;
    mock1.push(MockAction::AbortBodyAfterHeaders).await;
    mock2.push(MockAction::AbortBodyAfterHeaders).await;
    let (st, _, v) = send_json(
        &env.app,
        Method::POST,
        "/v1/embeddings",
        &[("user-agent", OPENAI_PY_UA), ("authorization", &auth)],
        Some(json!({"model": "text-embedding-3-small", "input": "abort body"})),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_GATEWAY, "R2-122: body abort must 502: {v}");
    env.assert_zero_slots(uid, kid, &[aid1, aid2]).await;

    // 6. Both accounts fail with 503 -> exhausts 2 attempts -> 503 UPSTREAM_FAILOVER_EXHAUSTED
    reset_aid1(env.state.clone()).await;
    mock1.clear_queue().await;
    mock2.clear_queue().await;
    mock1
        .push(MockAction::Raw {
            status: 503,
            headers: vec![("retry-after".into(), "15".into())],
            body: Bytes::from_static(b"busy 1"),
            delay_ms: 0,
        })
        .await;
    mock2
        .push(MockAction::Raw {
            status: 503,
            headers: vec![("retry-after".into(), "15".into())],
            body: Bytes::from_static(b"busy 2"),
            delay_ms: 0,
        })
        .await;
    let (st, rh, v) = send_json(
        &env.app,
        Method::POST,
        "/v1/embeddings",
        &[("user-agent", OPENAI_PY_UA), ("authorization", &auth)],
        Some(json!({"model": "text-embedding-3-small", "input": "exhaust"})),
    )
    .await;
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "{v}");
    assert_eq!(v["error"]["code"], "UPSTREAM_FAILOVER_EXHAUSTED");
    assert!(rh.contains_key(header::RETRY_AFTER));
    env.assert_zero_slots(uid, kid, &[aid1, aid2]).await;

    // 7. Transport TCP reset, invalid proxy config (R2-187), and missing api_key each failover cleanly to aid2!
    sqlx::query("UPDATE accounts SET status = 'disabled' WHERE id = $1")
        .bind(aid1)
        .execute(&env.state.db)
        .await
        .unwrap();
    sqlx::query("UPDATE accounts SET overload_until = NULL WHERE id = $1")
        .bind(aid2)
        .execute(&env.state.db)
        .await
        .unwrap();
    env.state.ewma.reset_account(aid2);
    mock2.clear_queue().await;

    // 7a. TCP reset primary (priority 1) -> sets temp_unschedulable + fails over to aid2 (200 OK)
    let aid_rst = env
        .create_account(
            "emb-rst",
            "apikey",
            json!({"api_key": "sk-rst", "base_url": reset_url}),
            json!({}),
            1,
            5,
            None,
            &[gid],
        )
        .await;
    let (st, _, v) = send_json(
        &env.app,
        Method::POST,
        "/v1/embeddings",
        &[("user-agent", OPENAI_PY_UA), ("authorization", &auth)],
        Some(json!({"model": "text-embedding-3-small", "input": "tcp-reset"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "embeddings TCP reset must failover to aid2: {v}");
    let rst_reason: Option<String> =
        sqlx::query_scalar("SELECT temp_unschedulable_reason FROM accounts WHERE id = $1")
            .bind(aid_rst)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert!(
        rst_reason.as_deref().unwrap_or("").starts_with("transport:"),
        "expected transport temp_unschedulable_reason, got {rst_reason:?}"
    );
    sqlx::query("UPDATE accounts SET status = 'disabled' WHERE id = $1")
        .bind(aid_rst)
        .execute(&env.state.db)
        .await
        .unwrap();

    // 7b. Missing api_key primary (priority 1) -> skipped cleanly and fails over to aid2 (200 OK)
    let aid_nokey = env
        .create_account(
            "emb-nokey",
            "apikey",
            json!({"api_key": "", "base_url": mock2_url}),
            json!({}),
            1,
            5,
            None,
            &[gid],
        )
        .await;
    let (st, _, v) = send_json(
        &env.app,
        Method::POST,
        "/v1/embeddings",
        &[("user-agent", OPENAI_PY_UA), ("authorization", &auth)],
        Some(json!({"model": "text-embedding-3-small", "input": "missing-key"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "embeddings missing api_key must skip and failover: {v}");
    sqlx::query("UPDATE accounts SET status = 'disabled' WHERE id = $1")
        .bind(aid_nokey)
        .execute(&env.state.db)
        .await
        .unwrap();

    // 7c. Malformed proxy URL on primary (R2-187) -> acquire_apikey_client Err logged & fails over to aid2 (200 OK)
    let bad_px = env
        .create_proxy("emb-bad-px", "bad host with spaces", 8080, "active", "none", None)
        .await;
    let aid_badpx = env
        .create_account(
            "emb-badpx",
            "apikey",
            json!({"api_key": "sk-badpx", "base_url": mock2_url}),
            json!({}),
            1,
            5,
            Some(bad_px),
            &[gid],
        )
        .await;
    let (st, _, v) = send_json(
        &env.app,
        Method::POST,
        "/v1/embeddings",
        &[("user-agent", OPENAI_PY_UA), ("authorization", &auth)],
        Some(json!({"model": "text-embedding-3-small", "input": "bad-proxy"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "R2-187: invalid proxy must failover cleanly to aid2: {v}");

    env.assert_zero_slots(uid, kid, &[aid1, aid2, aid_rst, aid_nokey, aid_badpx])
        .await;
    env.shutdown().await;
}

// =============================================================================
// Test 10: 4-Attempt Exhaustion, Non-Stream SSE Retries (Encrypted/RateLimit), Body Abort,
//          PricingCatalog Single-Model Fallback, Codex Manifest Config, Alpha Search OAuth
//          Dead-Proxy Failover, Usage Errors Items & Debug Tracing Path Verification
// =============================================================================

#[tokio::test]
async fn test_http_sse_advanced_failover_exhaustion_nonstream_sse_retries_and_usage_errors() {
    let _lock = TEST_MUTEX.lock().await;
    let env = TestEnv::setup().await;
    {
        let mut s = (**env.state.settings.load()).clone();
        s.scheduler.weighted_enabled = false;
        env.state.settings.store(Arc::new(s));
    }

    let (mock1_url, mock1) = spawn_mock_upstream(MockAction::JsonOk {
        body: ok_response_json("resp_adv_1", "gpt-5.4", 200, 50, 0),
        headers: vec![],
        delay_ms: 0,
    })
    .await;
    let (mock2_url, mock2) = spawn_mock_upstream(MockAction::JsonOk {
        body: ok_response_json("resp_adv_2", "gpt-5.4", 200, 50, 0),
        headers: vec![],
        delay_ms: 0,
    })
    .await;

    let gid = env
        .create_group(
            "adv-pool",
            GroupOpts {
                allow_alpha_search: true,
                ..Default::default()
            },
        )
        .await;
    let tid = env.create_team("AdvTeam", "adv-team", &[gid]).await;
    let uid = env
        .create_user(
            "adv@corp.test",
            tid,
            "active",
            None,
            Some(Decimal::from(100)),
            None,
            10,
            None,
        )
        .await;
    let key = "sk-adv-test-key-111111111111111111";
    let kid = env
        .create_api_key(uid, gid, key, "active", None, None, json!([]), json!([]))
        .await;
    let auth = format!("Bearer {key}");

    // Seed 4 accounts pointing to mock1 so 4x 503 exhausts the entire `for attempt in 0..4` loop!
    let mut four_aids = Vec::new();
    for i in 1..=4 {
        let aid = env
            .create_account(
                &format!("adv-503-acc-{i}"),
                "apikey",
                json!({"api_key": format!("sk-503-{i}"), "base_url": mock1_url}),
                json!({}),
                i,
                5,
                None,
                &[gid],
            )
            .await;
        four_aids.push(aid);
    }

    // 1. Exhaust all 4 failover attempts -> hits `UPSTREAM_FAILOVER_EXHAUSTED` (L2240-L2263)
    for _ in 0..4 {
        mock1
            .push(MockAction::Raw {
                status: 503,
                headers: vec![("retry-after".into(), "25".into())],
                body: Bytes::from_static(b"busy"),
                delay_ms: 0,
            })
            .await;
    }
    let (st, rh, v) = send_json(
        &env.app,
        Method::POST,
        "/v1/responses",
        &[("user-agent", CODEX_UA), ("authorization", &auth)],
        Some(json!({"model": "gpt-5.4", "stream": false, "input": "exhaust 4"})),
    )
    .await;
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "{v}");
    assert_eq!(v["error"]["code"], "UPSTREAM_FAILOVER_EXHAUSTED");
    assert!(rh.contains_key(header::RETRY_AFTER));
    env.assert_zero_slots(uid, kid, &four_aids).await;

    // Flush ops_error_logs and verify `GET /v1/usage/errors?range=7d` returns populated items (L5728-L5740)
    env.state.batcher.flush_now().await.unwrap();
    let (st_ue, _, ue_v) = send_json(
        &env.app,
        Method::GET,
        "/v1/usage/errors?range=7d&page=1&page_size=10",
        &[("user-agent", CODEX_UA), ("authorization", &auth)],
        None,
    )
    .await;
    assert_eq!(st_ue, StatusCode::OK, "{ue_v}");
    let err_items = ue_v["items"].as_array().unwrap();
    assert!(!err_items.is_empty(), "Expected recorded error items in /v1/usage/errors");
    assert_eq!(err_items[0]["endpoint"], "/v1/responses");
    assert_eq!(err_items[0]["status_code"], 503);

    // Disable accounts 2..4, keep acc1 active + add acc_backup on mock2
    for &aid in &four_aids[1..] {
        sqlx::query("UPDATE accounts SET status = 'disabled' WHERE id = $1")
            .bind(aid)
            .execute(&env.state.db)
            .await
            .unwrap();
    }
    let aid1 = four_aids[0];
    sqlx::query("UPDATE accounts SET overload_until = NULL WHERE id = $1")
        .bind(aid1)
        .execute(&env.state.db)
        .await
        .unwrap();
    env.state.ewma.reset_account(aid1);
    let aid2 = env
        .create_account(
            "adv-backup-2",
            "apikey",
            json!({"api_key": "sk-adv-2", "base_url": mock2_url}),
            json!({}),
            20,
            5,
            None,
            &[gid],
        )
        .await;

    // 2. Non-stream SSE `RetryStripEncrypted` (L2177-L2207) & `RetryRateLimit`
    {
        let mut h = HeaderMap::new();
        h.insert("session-id", HeaderValue::from_static("ns-sse-strip"));
        let sh = apicloud_openai::transform::derive_session_hash(&h, None).unwrap();
        let mut conn = env.state.redis.manager();
        let _: () = redis::cmd("SET")
            .arg(apicloud_redis::lua::sticky_session_key(gid, &sh))
            .arg(aid1.to_string())
            .arg("EX")
            .arg(300)
            .query_async(&mut conn)
            .await
            .unwrap();
    }
    mock1
        .push(MockAction::Sse {
            headers: vec![],
            chunks: vec![(
                0,
                Bytes::from_static(
                    b"event: error\ndata: {\"type\":\"error\",\"error\":{\"code\":\"invalid_encrypted_content\",\"message\":\"cannot verify\"}}\n\n",
                ),
            )],
            abort_after_chunks: false,
        })
        .await;
    mock1
        .push(MockAction::Sse {
            headers: vec![],
            chunks: ok_sse_chunks("resp_ns_sse_healed", "Healed SSE", 120, 30, 0),
            abort_after_chunks: false,
        })
        .await;
    let (st, _, v) = send_json(
        &env.app,
        Method::POST,
        "/v1/responses",
        &[("user-agent", CODEX_UA), ("authorization", &auth), ("session-id", "ns-sse-strip")],
        Some(json!({
            "model": "gpt-5.4",
            "stream": false,
            "input": [
                {"type": "reasoning", "encrypted_content": "abc", "summary": []},
                {"type": "message", "role": "user", "content": "hi"}
            ]
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "Non-stream SSE RetryStripEncrypted must succeed: {v}");
    assert_eq!(v["id"], "resp_ns_sse_healed");

    // Non-stream SSE `RetryRateLimit` -> rate limits aid1 & fails over to aid2
    mock1
        .push(MockAction::Sse {
            headers: vec![],
            chunks: vec![(
                0,
                Bytes::from_static(
                    b"event: error\ndata: {\"type\":\"error\",\"error\":{\"code\":\"usage_limit_reached\",\"retry_after\":60}}\n\n",
                ),
            )],
            abort_after_chunks: false,
        })
        .await;
    let (st, _, v) = send_json(
        &env.app,
        Method::POST,
        "/v1/responses",
        &[("user-agent", CODEX_UA), ("authorization", &auth), ("session-id", "ns-sse-strip")],
        Some(json!({"model": "gpt-5.4", "stream": false, "input": "ns sse rl"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "Non-stream SSE RetryRateLimit must failover: {v}");
    assert_eq!(v["id"], "resp_adv_2");
    // Synchronize the in-memory scheduler snapshot so the async reload triggered by RetryRateLimit
    // is deterministically visible before the next request (prevents dual-core CI runner races).
    env.state.reload_scheduler_snapshot().await;

    // Non-stream SSE `invalid_encrypted_content` when input has NO encrypted_content (removed == 0)
    // -> 400 INVALID_REQUEST_ERROR (client non-SLA, unified across HTTP/SSE/NonStream-SSE/WS)
    mock2
        .push(MockAction::Sse {
            headers: vec![],
            chunks: vec![(
                0,
                Bytes::from_static(
                    b"event: error\ndata: {\"type\":\"error\",\"error\":{\"code\":\"invalid_encrypted_content\",\"message\":\"cannot verify\"}}\n\n",
                ),
            )],
            abort_after_chunks: false,
        })
        .await;
    let (st_enc0, _, v_enc0) = send_json(
        &env.app,
        Method::POST,
        "/v1/responses",
        &[("user-agent", CODEX_UA), ("authorization", &auth)],
        Some(json!({"model": "gpt-5.4", "stream": false, "input": "no encrypted field"})),
    )
    .await;
    assert_eq!(st_enc0, StatusCode::BAD_REQUEST, "{v_enc0}");
    assert_eq!(v_enc0["error"]["code"], "INVALID_REQUEST_ERROR");

    // Non-stream SSE `response.failed` WITH sticky session -> exercises `clear_sticky_session` + 502
    mock2
        .push(MockAction::Sse {
            headers: vec![],
            chunks: vec![(
                0,
                Bytes::from_static(
                    b"event: response.failed\ndata: {\"type\":\"response.failed\",\"response\":{\"status\":\"failed\",\"error\":{\"message\":\"boom\"}}}\n\n",
                ),
            )],
            abort_after_chunks: false,
        })
        .await;
    let (st_sf, _, v_sf) = send_json(
        &env.app,
        Method::POST,
        "/v1/responses",
        &[("user-agent", CODEX_UA), ("authorization", &auth), ("session-id", "clear-sticky-ns")],
        Some(json!({"model": "gpt-5.4", "stream": false, "input": "fail with sticky"})),
    )
    .await;
    assert_eq!(st_sf, StatusCode::BAD_GATEWAY, "{v_sf}");

    // 3. Non-stream upstream 200 headers followed by mid-body TCP abort -> 502 (L1950-L1965)
    mock2.push(MockAction::AbortBodyAfterHeaders).await;
    let (st, _, v) = send_json(
        &env.app,
        Method::POST,
        "/v1/responses",
        &[("user-agent", CODEX_UA), ("authorization", &auth)],
        Some(json!({"model": "gpt-5.4", "stream": false, "input": "abort ns body"})),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_GATEWAY, "Non-stream body abort must 502: {v}");
    env.assert_zero_slots(uid, kid, &[aid1, aid2]).await;

    // 4. `GET /v1/models/{model}` hitting PricingCatalog fallback (not in built-in codex_defaults list) (L4325-L4338)
    let (st_pm, _, pm_v) = send_json(
        &env.app,
        Method::GET,
        "/v1/models/gpt-astra-latest",
        &[("user-agent", CODEX_UA), ("authorization", &auth)],
        None,
    )
    .await;
    assert_eq!(st_pm, StatusCode::OK, "PricingCatalog model lookup must succeed: {pm_v}");
    assert_eq!(pm_v["id"], "gpt-astra-latest");

    // 5. OAuth account with dead local proxy (zero external network!): exercises
    //    (a) `codex_models_manifest_config` probe & graceful FALLBACK (L4149-L4235), and
    //    (b) `alpha_search` OAuth dispatch, transport cooldown & ALPHA_SEARCH_UNAVAILABLE (L4523-L4600, L4891-L4914)!
    let dead_port = {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        l.local_addr().unwrap().port() as i32
    };
    let dead_px = env
        .create_proxy("dead-oauth-px", "127.0.0.1", dead_port, "active", "none", None)
        .await;
    let aid_oauth = env
        .create_account(
            "oauth-local-dead-px",
            "oauth",
            json!({"access_token": "tok-local-test", "chatgpt_account_id": "acct_local"}),
            json!({
                "codex_fingerprint_mode": "converged",
                "codex_fingerprint_seed": "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee"
            }),
            1,
            5,
            Some(dead_px),
            &[gid],
        )
        .await;
    let aid_oauth_free = env
        .create_account(
            "oauth-free-plan",
            "oauth",
            json!({"access_token": "tok-free", "plan_type": "free"}),
            json!({}),
            2,
            5,
            Some(dead_px),
            &[gid],
        )
        .await;

    // Enable `codex_models_manifest_config` targeting both accounts + fallback_to_scheduler
    sqlx::query(
        "UPDATE groups SET codex_models_manifest_config = $2, policy_rev = policy_rev + 1 WHERE id = $1",
    )
    .bind(gid)
    .bind(json!({"enabled": true, "account_ids": [aid_oauth_free, aid_oauth], "fallback_to_scheduler": true}))
    .execute(&env.state.db)
    .await
    .unwrap();
    env.state.caches.invalidate_all_auth();
    env.state.models_l1.invalidate_all();

    let (st_mf, h_mf, b_mf) = send_json(
        &env.app,
        Method::GET,
        "/v1/models?client_version=0.199.1",
        &[("user-agent", CODEX_UA), ("authorization", &auth)],
        None,
    )
    .await;
    assert_eq!(st_mf, StatusCode::OK, "{b_mf}");
    assert_eq!(
        h_mf.get("x-cache-status").and_then(|v| v.to_str().ok()),
        Some("FALLBACK")
    );

    // Alpha search with dead-proxy OAuth accounts -> exercises header prep, proxy fail, cooldown & 503 ALPHA_SEARCH_UNAVAILABLE!
    let (st_as, _, v_as) = send_json(
        &env.app,
        Method::POST,
        "/v1/alpha/search",
        &[("user-agent", CODEX_UA), ("authorization", &auth)],
        Some(json!({"query": "apicloud fault injection"})),
    )
    .await;
    assert_eq!(st_as, StatusCode::SERVICE_UNAVAILABLE, "{v_as}");
    assert_eq!(v_as["error"]["code"], "ALPHA_SEARCH_UNAVAILABLE");
    env.assert_zero_slots(uid, kid, &[aid1, aid2, aid_oauth, aid_oauth_free])
        .await;

    env.shutdown().await;
}

// =============================================================================
// Test 11: Upstream First-Output Timeout (HTTP Headers & SSE Staging) Failover & Zero-Leak
// =============================================================================

#[tokio::test]
async fn test_upstream_first_output_timeout_and_sse_staging_timeout() {
    let _lock = TEST_MUTEX.lock().await;
    let env = TestEnv::setup().await;

    // Lower runtime first_output_timeout_seconds and disable weighted LB for deterministic failover
    {
        let mut s = (**env.state.settings.load()).clone();
        s.scheduler.weighted_enabled = false;
        s.codex_client.first_output_timeout_seconds = 10;
        env.state.settings.store(Arc::new(s));
    }

    // Upstream 1 hangs for 15s (exceeds 10s first_output_timeout_seconds)
    let (hang_http_url, hang_http) = spawn_mock_upstream(MockAction::JsonOk {
        body: ok_response_json("resp_too_late", "gpt-5.4", 10, 10, 0),
        headers: vec![],
        delay_ms: 15_000,
    })
    .await;
    // Upstream 2 sends SSE 200 headers immediately, then hangs 15s before sending first semantic delta!
    let (hang_sse_url, _hang_sse) = spawn_mock_upstream(MockAction::Sse {
        headers: vec![],
        chunks: vec![
            (
                0,
                Bytes::from_static(
                    b"event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_hang_sse\"}}\n\n",
                ),
            ),
            (
                15_000,
                Bytes::from_static(
                    b"event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"too late\"}\n\n",
                ),
            ),
        ],
        abort_after_chunks: false,
    })
    .await;
    let (fast_url, fast_mock) = spawn_mock_upstream(MockAction::JsonOk {
        body: ok_response_json("resp_fast_backup", "gpt-5.4", 100, 20, 0),
        headers: vec![],
        delay_ms: 0,
    })
    .await;
    let (fast_sse_url, _fast_sse) = spawn_mock_upstream(MockAction::Sse {
        headers: vec![],
        chunks: ok_sse_chunks("resp_fast_sse", "Fast SSE Backup", 100, 20, 0),
        abort_after_chunks: false,
    })
    .await;

    let g_http = env.create_group("to-http-pool", GroupOpts::default()).await;
    let g_sse = env.create_group("to-sse-pool", GroupOpts::default()).await;
    let tid = env
        .create_team("TimeoutTeam", "timeout-team", &[g_http, g_sse])
        .await;
    let uid = env
        .create_user(
            "timeout@corp.test",
            tid,
            "active",
            None,
            Some(Decimal::from(100)),
            None,
            10,
            None,
        )
        .await;
    let key_h = "sk-timeout-http-11111111111111111";
    let key_s = "sk-timeout-sse-222222222222222222";
    let kid_h = env
        .create_api_key(uid, g_http, key_h, "active", None, None, json!([]), json!([]))
        .await;
    let kid_s = env
        .create_api_key(uid, g_sse, key_s, "active", None, None, json!([]), json!([]))
        .await;

    let aid_h1 = env
        .create_account(
            "hang-http-1",
            "apikey",
            json!({"api_key": "sk-hh1", "base_url": hang_http_url}),
            json!({}),
            1,
            5,
            None,
            &[g_http],
        )
        .await;
    let aid_h2 = env
        .create_account(
            "fast-http-2",
            "apikey",
            json!({"api_key": "sk-fh2", "base_url": fast_url}),
            json!({}),
            10,
            5,
            None,
            &[g_http],
        )
        .await;

    let aid_s1 = env
        .create_account(
            "hang-sse-1",
            "apikey",
            json!({"api_key": "sk-hs1", "base_url": hang_sse_url}),
            json!({}),
            1,
            5,
            None,
            &[g_sse],
        )
        .await;
    let aid_s2 = env
        .create_account(
            "fast-sse-2",
            "apikey",
            json!({"api_key": "sk-fs2", "base_url": fast_sse_url}),
            json!({}),
            10,
            5,
            None,
            &[g_sse],
        )
        .await;

    // Pin sticky sessions so each request hits its respective hanging primary first
    {
        let mut conn = env.state.redis.manager();
        for (gid_i, sid, aid) in [
            (g_http, "to-http-sess", aid_h1),
            (g_sse, "to-sse-sess", aid_s1),
        ] {
            let mut h = HeaderMap::new();
            h.insert("session-id", HeaderValue::from_static(sid));
            let sh = apicloud_openai::transform::derive_session_hash(&h, None).unwrap();
            let _: () = redis::cmd("SET")
                .arg(apicloud_redis::lua::sticky_session_key(gid_i, &sh))
                .arg(aid.to_string())
                .arg("EX")
                .arg(300)
                .query_async(&mut conn)
                .await
                .unwrap();
        }
    }

    // Run both 10s timeout failover tests concurrently so total wall time is ~10.2s!
    let auth_h = format!("Bearer {key_h}");
    let auth_s = format!("Bearer {key_s}");
    let app1 = env.app.clone();
    let app2 = env.app.clone();
    let hdrs_h = [
        ("user-agent", CODEX_UA),
        ("authorization", auth_h.as_str()),
        ("session-id", "to-http-sess"),
    ];
    let hdrs_s = [
        ("user-agent", CODEX_UA),
        ("authorization", auth_s.as_str()),
        ("session-id", "to-sse-sess"),
        ("content-type", "application/json"),
    ];
    let (res_h, res_s) = tokio::join!(
        send_json(
            &app1,
            Method::POST,
            "/v1/responses",
            &hdrs_h,
            Some(json!({"model": "gpt-5.4", "stream": false, "input": "hang http headers"})),
        ),
        send_req(
            &app2,
            Method::POST,
            "/v1/responses",
            &hdrs_s,
            Bytes::from(
                json!({"model": "gpt-5.4", "stream": true, "input": "hang sse staging"}).to_string()
            ),
        )
    );

    assert_eq!(res_h.0, StatusCode::OK, "HTTP headers timeout must failover: {:?}", res_h.2);
    assert_eq!(res_h.2["id"], "resp_fast_backup");
    assert_eq!(res_s.0, StatusCode::OK);
    assert!(
        String::from_utf8_lossy(&res_s.2).contains("Fast SSE Backup"),
        "SSE staging timeout must failover: {}",
        String::from_utf8_lossy(&res_s.2)
    );
    assert!(hang_http.hit_count() >= 1);
    assert!(fast_mock.hit_count() >= 1);

    // Single timeout must NOT set overload_until or temp_unschedulable_until (3x/10m threshold)
    for (idx, aid) in [aid_h1, aid_s1].into_iter().enumerate() {
        let (ov, tu): (Option<chrono::DateTime<Utc>>, Option<chrono::DateTime<Utc>>) =
            sqlx::query_as(
                "SELECT overload_until, temp_unschedulable_until FROM accounts WHERE id = $1",
            )
            .bind(aid)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
        assert!(
            ov.is_none(),
            "Single timed-out primary #{idx} must NOT set overload_until"
        );
        assert!(
            tu.is_none(),
            "Single timed-out primary #{idx} must NOT set temp_unschedulable_until"
        );
    }
    // Simulate 2 more stream timeouts on aid_h1 within 10m to verify 3x threshold semantics
    assert_eq!(env.state.ewma.record_stream_timeout(aid_h1), 2);
    assert_eq!(env.state.ewma.record_stream_timeout(aid_h1), 3);

    env.assert_zero_slots(uid, kid_h, &[aid_h1, aid_h2]).await;
    env.assert_zero_slots(uid, kid_s, &[aid_s1, aid_s2]).await;
    env.shutdown().await;
}

fn ok_oauth_sse_chunks(
    id: &str,
    model: &str,
    text: &str,
    service_tier: Option<&str>,
    input: i64,
    output: i64,
    cached: i64,
) -> Vec<(u64, Bytes)> {
    let completed_obj = json!({
        "type": "response.completed",
        "response": {
            "id": id,
            "object": "response",
            "status": "completed",
            "model": model,
            "service_tier": service_tier,
            "output": [{
                "type": "message",
                "role": "assistant",
                "content": [{"type": "output_text", "text": text}]
            }],
            "usage": {
                "input_tokens": input,
                "output_tokens": output,
                "input_tokens_details": { "cached_tokens": cached }
            }
        }
    });
    vec![
        (
            0,
            Bytes::from(format!(
                "event: response.created\ndata: {{\"type\":\"response.created\",\"response\":{{\"id\":\"{id}\",\"model\":\"{model}\"}}}}\n\n"
            )),
        ),
        (
            5,
            Bytes::from(format!(
                "event: response.output_text.delta\ndata: {{\"type\":\"response.output_text.delta\",\"delta\":\"{text}\"}}\n\n"
            )),
        ),
        (
            5,
            Bytes::from(format!(
                "event: response.completed\ndata: {}\n\n",
                completed_obj
            )),
        ),
        (0, Bytes::from_static(b"data: [DONE]\n\n")),
    ]
}

// =============================================================================
// Test 12 (Round 2): Full OAuth /v1/responses + /compact + /v1/chat/completions Bridge,
//                    zstd Compression, Ultrafast Tier, and End-to-End 401 OAuth Refresh Matrix
// =============================================================================

#[tokio::test]
async fn test_oauth_responses_chat_bridge_zstd_ultrafast_and_401_refresh_matrix() {
    let _lock = TEST_MUTEX.lock().await;

    let (codex_base, mock_codex) = spawn_mock_upstream(MockAction::Sse {
        headers: vec![],
        chunks: ok_oauth_sse_chunks("resp_oauth_def", "gpt-5.4", "default-oauth", None, 1000, 200, 100),
        abort_after_chunks: false,
    })
    .await;
    let (tok_base, mock_tok) = spawn_mock_upstream(MockAction::JsonOk {
        body: json!({
            "access_token": "tok-refreshed-default",
            "refresh_token": "rt-rotated-default",
            "expires_in": 3600
        }),
        headers: vec![],
        delay_ms: 0,
    })
    .await;

    let env = TestEnv::setup_with_overrides(TestUpstreamOverrides {
        codex_responses_url: Some(format!("{codex_base}/backend-api/codex/responses")),
        codex_compact_url: Some(format!("{codex_base}/backend-api/codex/responses/compact")),
        oauth_token_url: Some(format!("{tok_base}/oauth/token")),
        ..Default::default()
    })
    .await;

    // Deterministic priority-based scheduling
    {
        let mut s = (**env.state.settings.load()).clone();
        s.scheduler.weighted_enabled = false;
        s.codex_client.compact_fallback_model = "gpt-5.4".into();
        env.state.settings.store(Arc::new(s));
    }

    let g_ultra = env
        .create_group(
            "oauth-ultrafast-pool",
            GroupOpts {
                force_openai_ultrafast: true,
                require_oauth_only: true,
                ..Default::default()
            },
        )
        .await;
    let tid = env.create_team("OAuthTeam", "oauth-team", &[g_ultra]).await;
    let uid = env
        .create_user(
            "oauth-dev@corp.test",
            tid,
            "active",
            None,
            Some(Decimal::from(500)),
            None,
            10,
            None,
        )
        .await;
    let raw_key = "sk-oauth-r2-111111111111111111111";
    let kid = env
        .create_api_key(uid, g_ultra, raw_key, "active", None, None, json!([]), json!([]))
        .await;
    let auth = format!("Bearer {raw_key}");

    let aid1 = env
        .create_account(
            "oauth-primary-zstd",
            "oauth",
            json!({
                "access_token": "tok-old-1",
                "refresh_token": "rt-old-1",
                "chatgpt_account_id": "org-oauth-primary"
            }),
            json!({
                "codex_request_compression": true,
                "codex_fingerprint_mode": "full",
                "codex_fingerprint_seed": "11111111-2222-4333-8444-555555555555"
            }),
            1,
            10,
            None,
            &[g_ultra],
        )
        .await;
    let aid2 = env
        .create_account(
            "oauth-backup",
            "oauth",
            json!({
                "access_token": "tok-backup-2",
                "refresh_token": "rt-backup-2",
                "chatgpt_account_id": "org-oauth-backup"
            }),
            json!({}),
            10,
            10,
            None,
            &[g_ultra],
        )
        .await;

    let reset_o1 = |db: sqlx::PgPool, st: AppState, token: &'static str| async move {
        let enc = encrypt_secret(
            st.aes_key_ref(),
            &json!({
                "access_token": token,
                "refresh_token": "rt-reset-1",
                "chatgpt_account_id": "org-oauth-primary"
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
        st.reload_scheduler_snapshot().await;
    };

    // 12a. OAuth /v1/responses SSE + zstd compression (>= 64 KiB payload to also exercise spawn_blocking)
    //      + force_openai_ultrafast + converged fingerprint headers
    {
        mock_codex
            .push(MockAction::Sse {
                headers: vec![("x-codex-turn-state".into(), "ts-oauth-sse-1".into())],
                chunks: ok_oauth_sse_chunks(
                    "resp_oauth_zstd",
                    "gpt-5.4",
                    "zstd-ultrafast-ok",
                    Some("ultrafast"),
                    2000,
                    300,
                    500,
                ),
                abort_after_chunks: false,
            })
            .await;
        let big_prompt = "z".repeat(70 * 1024);
        let (st, rh, body) = send_req(
            &env.app,
            Method::POST,
            "/v1/responses",
            &[
                ("user-agent", CODEX_UA),
                ("authorization", auth.as_str()),
                ("content-type", "application/json"),
                ("session-id", "oauth-zstd-sess"),
            ],
            Bytes::from(
                json!({"model": "gpt-5.4", "stream": true, "input": big_prompt}).to_string(),
            ),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "OAuth zstd SSE failed: {}", String::from_utf8_lossy(&body));
        assert_eq!(
            rh.get("x-codex-turn-state").and_then(|v| v.to_str().ok()),
            Some("ts-oauth-sse-1")
        );
        assert!(String::from_utf8_lossy(&body).contains("zstd-ultrafast-ok"));

        let reqs = mock_codex.recorded_requests().await;
        let last = reqs.last().unwrap();
        assert_eq!(last.path, "/backend-api/codex/responses");
        assert_eq!(last.header("content-encoding"), Some("zstd"));
        assert_eq!(last.header("authorization"), Some("Bearer tok-old-1"));
        assert_eq!(last.header("chatgpt-account-id"), Some("org-oauth-primary"));
        assert!(
            last.body.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]),
            "Compressed OAuth payload must carry zstd frame magic"
        );
    }

    // 12b. OAuth /v1/responses/compact + non-stream x-codex-turn-state provenance (L2101-2104)
    //      + 400 "unsupported" and 404 "not found" trigger compact_fallback_model retry (L1228-1230)
    {
        mock_codex
            .push(MockAction::Raw {
                status: 400,
                headers: vec![("content-type".into(), "application/json".into())],
                body: Bytes::from_static(
                    br#"{"error":{"message":"compact endpoint unsupported for gpt-5.3-codex"}}"#,
                ),
                delay_ms: 0,
            })
            .await;
        mock_codex
            .push(MockAction::JsonOk {
                body: ok_response_json("resp_compact_oauth", "gpt-5.4", 800, 120, 0),
                headers: vec![("x-codex-turn-state".into(), "ts-compact-ns".into())],
                delay_ms: 0,
            })
            .await;

        let (st, rh, v) = send_json(
            &env.app,
            Method::POST,
            "/v1/responses/compact",
            &[
                ("user-agent", CODEX_UA),
                ("authorization", auth.as_str()),
                ("session-id", "oauth-compact-sess"),
            ],
            Some(json!({"model": "gpt-5.3-codex", "input": "compact me"})),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "compact fallback must succeed: {v:?}");
        assert_eq!(v["id"], "resp_compact_oauth");
        assert_eq!(
            rh.get("x-codex-turn-state").and_then(|v| v.to_str().ok()),
            Some("ts-compact-ns")
        );
        // Also exercise 404 "not found" compact fallback branch (L1229-1230)
        mock_codex
            .push(MockAction::Raw {
                status: 404,
                headers: vec![("content-type".into(), "application/json".into())],
                body: Bytes::from_static(br#"{"error":{"message":"route not found"}}"#),
                delay_ms: 0,
            })
            .await;
        mock_codex
            .push(MockAction::JsonOk {
                body: ok_response_json("resp_compact_404_fb", "gpt-5.4", 500, 80, 0),
                headers: vec![],
                delay_ms: 0,
            })
            .await;
        let (st_404fb, _, v_404fb) = send_json(
            &env.app,
            Method::POST,
            "/v1/responses/compact",
            &[("user-agent", CODEX_UA), ("authorization", auth.as_str())],
            Some(json!({"model": "gpt-5.3-codex", "input": "compact 404 fallback"})),
        )
        .await;
        assert_eq!(st_404fb, StatusCode::OK, "compact 404 fallback must succeed: {v_404fb:?}");
        assert_eq!(v_404fb["id"], "resp_compact_404_fb");
        // Verify non-stream turn_state_provenance cache populated (R2-201, L2101-2104)
        let mut h = HeaderMap::new();
        h.insert("session-id", HeaderValue::from_static("oauth-compact-sess"));
        let sh = apicloud_openai::transform::derive_session_hash(&h, None).unwrap();
        assert_eq!(
            env.state.caches.turn_state_provenance.get(&(kid, sh)),
            Some(aid1)
        );
    }

    // 12c. OAuth /v1/chat/completions SSE translation (`ResponsesToChatSseTranslator` normal + post-commit abort)
    //      Covers L1635-1638, L1692-1698, L1729-1737!
    {
        // Normal multi-chunk SSE translation
        mock_codex
            .push(MockAction::Sse {
                headers: vec![],
                chunks: vec![
                    (
                        0,
                        Bytes::from_static(
                            b"event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_chat_tr1\",\"model\":\"gpt-5.4\"}}\n\n",
                        ),
                    ),
                    (
                        5,
                        Bytes::from_static(
                            b"event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"Hello \"}\n\n",
                        ),
                    ),
                    (
                        15,
                        Bytes::from_static(
                            b"event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"ChatBridge\"}\n\n",
                        ),
                    ),
                    (
                        10,
                        Bytes::from(format!(
                            "event: response.completed\ndata: {}\n\n",
                            json!({
                                "type": "response.completed",
                                "response": {
                                    "id": "resp_chat_tr1",
                                    "status": "completed",
                                    "model": "gpt-5.4",
                                    "usage": {"input_tokens": 600, "output_tokens": 80, "input_tokens_details": {"cached_tokens": 100}}
                                }
                            })
                        )),
                    ),
                ],
                abort_after_chunks: false,
            })
            .await;

        let (st, _, raw) = send_req(
            &env.app,
            Method::POST,
            "/v1/chat/completions",
            &[
                ("user-agent", CODEX_UA),
                ("authorization", auth.as_str()),
                ("content-type", "application/json"),
            ],
            Bytes::from(
                json!({
                    "model": "gpt-5.4",
                    "stream": true,
                    "messages": [{"role": "user", "content": "hi bridge"}]
                })
                .to_string(),
            ),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let text = String::from_utf8_lossy(&raw);
        assert!(text.contains("chat.completion.chunk"), "Expected translated chat SSE: {text}");
        assert!(text.contains("Hello "), "Missing first translated delta: {text}");
        assert!(text.contains("ChatBridge"), "Missing second translated delta: {text}");
        assert!(text.contains("[DONE]"), "Missing [DONE] terminator: {text}");

        // Post-commit abort on translated chat SSE -> exercises `tr.finish_aborted()` (L1729-1737)
        mock_codex
            .push(MockAction::Sse {
                headers: vec![],
                chunks: vec![
                    (
                        0,
                        Bytes::from_static(
                            b"event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_chat_abort\",\"model\":\"gpt-5.4\"}}\n\n",
                        ),
                    ),
                    (
                        5,
                        Bytes::from_static(
                            b"event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"PartialBridge\"}\n\n",
                        ),
                    ),
                ],
                abort_after_chunks: true,
            })
            .await;

        let (st_ab, _, raw_ab) = send_req(
            &env.app,
            Method::POST,
            "/v1/chat/completions",
            &[
                ("user-agent", CODEX_UA),
                ("authorization", auth.as_str()),
                ("content-type", "application/json"),
            ],
            Bytes::from(
                json!({
                    "model": "gpt-5.4",
                    "stream": true,
                    "messages": [{"role": "user", "content": "abort mid bridge"}]
                })
                .to_string(),
            ),
        )
        .await;
        assert_eq!(st_ab, StatusCode::OK);
        let ab_txt = String::from_utf8_lossy(&raw_ab);
        assert!(ab_txt.contains("PartialBridge"), "Expected partial delta: {ab_txt}");
        assert!(ab_txt.contains("[DONE]"), "finish_aborted must cleanly close SSE stream: {ab_txt}");

        // Client TCP drop mid-stream on translated chat SSE -> exercises L1694-1697 (`client_alive = false` inside chat_translator)
        let chat_send2 = Arc::new(Notify::new());
        let chat_sent2 = Arc::new(Notify::new());
        let chat_rel = Arc::new(Notify::new());
        let chat_pad = "c".repeat(16 * 1024);
        mock_codex
            .push(MockAction::SseControlled {
                first_chunk: Bytes::from_static(
                    b"event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_chat_drop\",\"model\":\"gpt-5.4\"}}\n\nevent: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"first_chat\"}\n\n",
                ),
                second_chunk: Bytes::from(format!(
                    "event: response.output_text.delta\ndata: {{\"type\":\"response.output_text.delta\",\"delta\":\"{chat_pad}\"}}\n\n"
                )),
                send_second: chat_send2.clone(),
                second_sent: chat_sent2.clone(),
                release_end: chat_rel.clone(),
            })
            .await;

        let mut tcp = TcpStream::connect(env.server_addr).await.unwrap();
        let req_body = json!({
            "model": "gpt-5.4",
            "stream": true,
            "messages": [{"role": "user", "content": "drop mid translated chat"}]
        })
        .to_string();
        let raw_http = format!(
            "POST /v1/chat/completions HTTP/1.1\r\nHost: 127.0.0.1\r\nUser-Agent: {CODEX_UA}\r\nAuthorization: {auth}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{req_body}",
            req_body.len()
        );
        tcp.write_all(raw_http.as_bytes()).await.unwrap();
        let mut rbuf = Vec::new();
        let mut tmp = [0u8; 1024];
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let n = tcp.read(&mut tmp).await.unwrap();
                assert!(n > 0);
                rbuf.extend_from_slice(&tmp[..n]);
                if String::from_utf8_lossy(&rbuf).contains("first_chat") {
                    break;
                }
            }
        })
        .await
        .unwrap();
        drop(tcp);
        chat_send2.notify_one();
        tokio::time::timeout(std::time::Duration::from_secs(5), chat_sent2.notified())
            .await
            .unwrap();
        chat_rel.notify_one();
        env.assert_zero_slots(uid, kid, &[aid1, aid2]).await;
    }

    // 12d. OAuth /v1/chat/completions non-stream SSE aggregation -> `responses_json_to_chat_completion` (L2161)
    //      + non-stream SSE ending without completed payload -> 502 UPSTREAM_STREAM_FAILED (L2002-2003)
    {
        mock_codex
            .push(MockAction::Sse {
                headers: vec![],
                chunks: ok_oauth_sse_chunks(
                    "resp_chat_ns_1",
                    "gpt-5.4",
                    "NonStreamChatOk",
                    Some("ultrafast"),
                    900,
                    150,
                    0,
                ),
                abort_after_chunks: false,
            })
            .await;
        let (st, _, v) = send_json(
            &env.app,
            Method::POST,
            "/v1/chat/completions",
            &[
                ("user-agent", CODEX_UA),
                ("authorization", auth.as_str()),
            ],
            Some(json!({
                "model": "gpt-5.4",
                "stream": false,
                "messages": [{"role": "user", "content": "non-stream chat oauth"}]
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "OAuth non-stream chat bridge failed: {v:?}");
        assert_eq!(v["object"], "chat.completion");
        assert_eq!(v["choices"][0]["message"]["content"], "NonStreamChatOk");

        // Incomplete SSE without response.completed -> default error message at L2002-2003
        mock_codex
            .push(MockAction::Sse {
                headers: vec![],
                chunks: vec![
                    (
                        0,
                        Bytes::from_static(
                            b"event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_incomplete_ns\"}}\n\n",
                        ),
                    ),
                    (
                        5,
                        Bytes::from_static(
                            b"event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"no completion\"}\n\n",
                        ),
                    ),
                ],
                abort_after_chunks: false,
            })
            .await;
        let (st_inc, _, v_inc) = send_json(
            &env.app,
            Method::POST,
            "/v1/responses",
            &[
                ("user-agent", CODEX_UA),
                ("authorization", auth.as_str()),
            ],
            Some(json!({"model": "gpt-5.4", "stream": false, "input": "incomplete sse"})),
        )
        .await;
        assert_eq!(st_inc, StatusCode::BAD_GATEWAY);
        assert_eq!(v_inc["error"]["code"], "UPSTREAM_STREAM_FAILED");
    }

    // 12e. End-to-end 401 OAuth token refresh matrix (L1330-1360)
    // 12e-1: 401 -> Refreshed -> same account retries with new bearer and succeeds 200
    {
        reset_o1(env.state.db.clone(), env.state.clone(), "tok-expired-1").await;
        mock_codex.clear_queue().await;
        mock_tok.clear_queue().await;

        mock_codex
            .push(MockAction::Raw {
                status: 401,
                headers: vec![("content-type".into(), "application/json".into())],
                body: Bytes::from_static(br#"{"error":{"message":"invalid_token expired"}}"#),
                delay_ms: 0,
            })
            .await;
        mock_codex
            .push(MockAction::Sse {
                headers: vec![],
                chunks: ok_oauth_sse_chunks("resp_after_refresh", "gpt-5.4", "refreshed-ok", None, 400, 50, 0),
                abort_after_chunks: false,
            })
            .await;
        mock_tok
            .push(MockAction::JsonOk {
                body: json!({
                    "access_token": "tok-fresh-401-ok",
                    "refresh_token": "rt-fresh-401-ok",
                    "expires_in": 7200
                }),
                headers: vec![],
                delay_ms: 0,
            })
            .await;

        let (st, _, v) = send_json(
            &env.app,
            Method::POST,
            "/v1/responses",
            &[("user-agent", CODEX_UA), ("authorization", auth.as_str())],
            Some(json!({"model": "gpt-5.4", "stream": false, "input": "refresh 401"})),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "401 OAuth refresh retry must succeed: {v:?}");
        assert_eq!(v["id"], "resp_after_refresh");
        let reqs = mock_codex.recorded_requests().await;
        assert_eq!(
            reqs.last().unwrap().header("authorization"),
            Some("Bearer tok-fresh-401-ok"),
            "Second attempt must use freshly refreshed OAuth access_token"
        );
    }

    // 12e-2: 401 -> Transient 503 from token endpoint -> temp_unschedulable (NOT error!) + failover to aid2
    {
        reset_o1(env.state.db.clone(), env.state.clone(), "tok-transient-1").await;
        mock_codex.clear_queue().await;
        mock_tok.clear_queue().await;

        mock_codex
            .push(MockAction::Raw {
                status: 401,
                headers: vec![("content-type".into(), "application/json".into())],
                body: Bytes::from_static(br#"{"error":{"message":"token expired"}}"#),
                delay_ms: 0,
            })
            .await;
        mock_codex
            .push(MockAction::Sse {
                headers: vec![],
                chunks: ok_oauth_sse_chunks("resp_failover_trans", "gpt-5.4", "backup-ok", None, 300, 40, 0),
                abort_after_chunks: false,
            })
            .await;
        mock_tok
            .push(MockAction::Raw {
                status: 503,
                headers: vec![("content-type".into(), "text/plain".into())],
                body: Bytes::from_static(b"auth server temporarily unavailable"),
                delay_ms: 0,
            })
            .await;

        let (st, _, v) = send_json(
            &env.app,
            Method::POST,
            "/v1/responses",
            &[("user-agent", CODEX_UA), ("authorization", auth.as_str())],
            Some(json!({"model": "gpt-5.4", "stream": false, "input": "transient refresh"})),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "Transient refresh must failover to backup: {v:?}");
        assert_eq!(v["id"], "resp_failover_trans");

        let (acc_status, temp_until): (String, Option<chrono::DateTime<Utc>>) = sqlx::query_as(
            "SELECT status, temp_unschedulable_until FROM accounts WHERE id = $1",
        )
        .bind(aid1)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
        assert_eq!(acc_status, "active", "Transient OAuth refresh must NOT disable account");
        assert!(temp_until.is_some(), "Transient OAuth refresh must set temp_unschedulable_until");
    }

    // 12e-3: 401 -> PermanentlyRejected (400 invalid_grant) -> status='error' + failover to aid2
    {
        reset_o1(env.state.db.clone(), env.state.clone(), "tok-perm-1").await;
        mock_codex.clear_queue().await;
        mock_tok.clear_queue().await;

        mock_codex
            .push(MockAction::Raw {
                status: 401,
                headers: vec![("content-type".into(), "application/json".into())],
                body: Bytes::from_static(br#"{"error":{"message":"invalid token"}}"#),
                delay_ms: 0,
            })
            .await;
        mock_codex
            .push(MockAction::Sse {
                headers: vec![],
                chunks: ok_oauth_sse_chunks("resp_failover_perm", "gpt-5.4", "backup-perm-ok", None, 300, 40, 0),
                abort_after_chunks: false,
            })
            .await;
        mock_tok
            .push(MockAction::Raw {
                status: 400,
                headers: vec![("content-type".into(), "application/json".into())],
                body: Bytes::from_static(
                    br#"{"error":"invalid_grant","error_description":"refresh token revoked"}"#,
                ),
                delay_ms: 0,
            })
            .await;

        let (st, _, v) = send_json(
            &env.app,
            Method::POST,
            "/v1/responses",
            &[("user-agent", CODEX_UA), ("authorization", auth.as_str())],
            Some(json!({"model": "gpt-5.4", "stream": false, "input": "perm reject refresh"})),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "Permanent reject must failover to backup: {v:?}");
        assert_eq!(v["id"], "resp_failover_perm");

        let (acc_status, sched): (String, bool) =
            sqlx::query_as("SELECT status, schedulable FROM accounts WHERE id = $1")
                .bind(aid1)
                .fetch_one(&env.state.db)
                .await
                .unwrap();
        assert_eq!(acc_status, "error");
        assert!(!sched);
    }

    // 12e-4: 401 missing_scope -> skips refresh immediately, marks error, fails over to aid2
    //        + global enforce_codex_cli_only gate rejects OpenAI SDK at L956-958
    {
        reset_o1(env.state.db.clone(), env.state.clone(), "tok-scope-1").await;
        mock_codex.clear_queue().await;
        let tok_hits_before = mock_tok.hit_count();

        mock_codex
            .push(MockAction::Raw {
                status: 401,
                headers: vec![("content-type".into(), "application/json".into())],
                body: Bytes::from_static(
                    br#"{"error":{"message":"You have insufficient permissions: missing scope api.responses.write"}}"#,
                ),
                delay_ms: 0,
            })
            .await;
        mock_codex
            .push(MockAction::Sse {
                headers: vec![],
                chunks: ok_oauth_sse_chunks("resp_failover_scope", "gpt-5.4", "scope-backup", None, 200, 30, 0),
                abort_after_chunks: false,
            })
            .await;

        let (st, _, v) = send_json(
            &env.app,
            Method::POST,
            "/v1/responses",
            &[("user-agent", CODEX_UA), ("authorization", auth.as_str())],
            Some(json!({"model": "gpt-5.4", "stream": false, "input": "missing scope"})),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(v["id"], "resp_failover_scope");
        assert_eq!(mock_tok.hit_count(), tok_hits_before, "missing_scope must not call OAuth token endpoint");

        // Enforce global codex_cli_only policy -> OpenAI SDK cannot schedule OAuth accounts
        {
            let mut s = (**env.state.settings.load()).clone();
            s.codex_client.enforce_codex_cli_only = true;
            env.state.settings.store(Arc::new(s));
        }
        let (st_gate, _, v_gate) = send_json(
            &env.app,
            Method::POST,
            "/v1/responses",
            &[("user-agent", OPENAI_PY_UA), ("authorization", auth.as_str())],
            Some(json!({"model": "gpt-5.4", "stream": false, "input": "sdk blocked by codex_cli_only"})),
        )
        .await;
        assert_eq!(st_gate, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(v_gate["error"]["code"], "NO_AVAILABLE_ACCOUNTS");
    }

    env.assert_zero_slots(uid, kid, &[aid1, aid2]).await;
    env.shutdown().await;
}

// =============================================================================
// Test 13 (Round 2): /v1/alpha/search Full OAuth Lifecycle, Billing, Body Faults & Error Classification Matrix
// =============================================================================

#[tokio::test]
async fn test_alpha_search_oauth_full_lifecycle_and_fault_matrix() {
    let _lock = TEST_MUTEX.lock().await;

    let (search_base, mock_search) = spawn_mock_upstream(MockAction::JsonOk {
        body: json!({"results": [{"title": "APICloud Docs", "url": "https://example.test"}]}),
        headers: vec![],
        delay_ms: 0,
    })
    .await;
    let (tok_base, mock_tok) = spawn_mock_upstream(MockAction::JsonOk {
        body: json!({
            "access_token": "tok-search-refreshed",
            "refresh_token": "rt-search-new",
            "expires_in": 3600
        }),
        headers: vec![],
        delay_ms: 0,
    })
    .await;

    let env = TestEnv::setup_with_overrides(TestUpstreamOverrides {
        codex_alpha_search_url: Some(format!("{search_base}/backend-api/codex/alpha/search")),
        oauth_token_url: Some(format!("{tok_base}/oauth/token")),
        ..Default::default()
    })
    .await;

    {
        let mut s = (**env.state.settings.load()).clone();
        s.scheduler.weighted_enabled = false;
        env.state.settings.store(Arc::new(s));
    }

    let gid = env
        .create_group(
            "alpha-search-pool",
            GroupOpts {
                allow_alpha_search: true,
                rate_multiplier: Decimal::new(15, 1),          // 1.5x
                web_search_price_per_call: Decimal::new(2, 2), // $0.02 -> actual $0.03
                ..Default::default()
            },
        )
        .await;
    let tid = env.create_team("SearchTeam", "search-team", &[gid]).await;
    let uid = env
        .create_user(
            "searcher@corp.test",
            tid,
            "active",
            None,
            Some(Decimal::from(100)),
            None,
            10,
            None,
        )
        .await;
    let raw_key = "sk-alpha-r2-22222222222222222222";
    let kid = env
        .create_api_key(uid, gid, raw_key, "active", None, None, json!([]), json!([]))
        .await;
    let auth = format!("Bearer {raw_key}");

    // Empty-token OAuth account (highest priority) -> skipped cleanly at L4538-4539
    let aid_empty = env
        .create_account(
            "search-empty-tok",
            "oauth",
            json!({"access_token": "   "}),
            json!({}),
            1,
            5,
            None,
            &[gid],
        )
        .await;
    let aid1 = env
        .create_account(
            "search-primary",
            "oauth",
            json!({
                "access_token": "tok-search-1",
                "refresh_token": "rt-search-1",
                "chatgpt_account_id": "org-search-1"
            }),
            json!({
                "codex_fingerprint_mode": "full",
                "codex_fingerprint_seed": "22222222-3333-4444-8555-666666666666"
            }),
            2,
            5,
            None,
            &[gid],
        )
        .await;
    let aid2 = env
        .create_account(
            "search-backup",
            "oauth",
            json!({
                "access_token": "tok-search-2",
                "refresh_token": "rt-search-2",
                "chatgpt_account_id": "org-search-2"
            }),
            json!({}),
            10,
            5,
            None,
            &[gid],
        )
        .await;

    let reset_s1 = |db: sqlx::PgPool, st: AppState, tok: &'static str| async move {
        let enc = encrypt_secret(
            st.aes_key_ref(),
            &json!({
                "access_token": tok,
                "refresh_token": "rt-search-1",
                "chatgpt_account_id": "org-search-1"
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
        st.reload_scheduler_snapshot().await;
    };

    // 13a. Happy path + exact billing verification in usage_logs (empty-token account skipped)
    {
        let (st, _, v) = send_json(
            &env.app,
            Method::POST,
            "/v1/alpha/search",
            &[("user-agent", CODEX_UA), ("authorization", auth.as_str())],
            Some(json!({"query": "rust axum sqlx"})),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "alpha_search happy path failed: {v:?}");
        assert_eq!(v["results"][0]["title"], "APICloud Docs");

        let reqs = mock_search.recorded_requests().await;
        let last = reqs.last().unwrap();
        assert_eq!(last.header("authorization"), Some("Bearer tok-search-1"));
        assert_eq!(last.header("chatgpt-account-id"), Some("org-search-1"));

        env.state.batcher.flush_now().await.unwrap();
        let (actual_cost, first_tok): (Decimal, Option<i32>) = sqlx::query_as(
            "SELECT actual_cost, first_token_ms FROM usage_logs WHERE inbound_endpoint = '/v1/alpha/search' ORDER BY created_at DESC LIMIT 1",
        )
        .fetch_one(&env.state.db)
        .await
        .unwrap();
        assert_eq!(actual_cost, Decimal::new(3, 2)); // $0.02 * 1.5 = $0.03
        assert!(first_tok.is_none(), "Non-stream alpha_search must leave first_token_ms NULL");
    }

    // Disable aid_empty so remaining sub-tests hit aid1 directly first
    sqlx::query("UPDATE accounts SET schedulable = FALSE WHERE id = $1")
        .bind(aid_empty)
        .execute(&env.state.db)
        .await
        .unwrap();
    env.state.reload_scheduler_snapshot().await;

    // 13b. Invalid/empty JSON body (L4775-4795) and mid-body transfer abort (L4798-4814) -> 502
    {
        mock_search
            .push(MockAction::Raw {
                status: 200,
                headers: vec![("content-type".into(), "application/json".into())],
                body: Bytes::from_static(b"not-valid-json"),
                delay_ms: 0,
            })
            .await;
        let (st1, _, v1) = send_json(
            &env.app,
            Method::POST,
            "/v1/alpha/search",
            &[("user-agent", CODEX_UA), ("authorization", auth.as_str())],
            Some(json!({"query": "corrupt json"})),
        )
        .await;
        assert_eq!(st1, StatusCode::BAD_GATEWAY);
        assert_eq!(v1["error"]["code"], "UPSTREAM_INVALID_JSON");

        mock_search.push(MockAction::AbortBodyAfterHeaders).await;
        let (st2, _, _) = send_json(
            &env.app,
            Method::POST,
            "/v1/alpha/search",
            &[("user-agent", CODEX_UA), ("authorization", auth.as_str())],
            Some(json!({"query": "abort body"})),
        )
        .await;
        assert_eq!(st2, StatusCode::BAD_GATEWAY);
    }

    // 13c. Complete UpstreamErrorAction classification & failover matrix (L4604-4756)
    // 13c-1: 401 -> Refreshed -> same account succeeds
    {
        reset_s1(env.state.db.clone(), env.state.clone(), "tok-search-exp").await;
        mock_search
            .push(MockAction::Raw {
                status: 401,
                headers: vec![("content-type".into(), "application/json".into())],
                body: Bytes::from_static(br#"{"error":{"message":"expired token"}}"#),
                delay_ms: 0,
            })
            .await;
        mock_search
            .push(MockAction::JsonOk {
                body: json!({"results": [{"title": "RefreshedSearch"}]}),
                headers: vec![],
                delay_ms: 0,
            })
            .await;
        mock_tok
            .push(MockAction::JsonOk {
                body: json!({
                    "access_token": "tok-search-new-1",
                    "refresh_token": "rt-search-new-1",
                    "expires_in": 3600
                }),
                headers: vec![],
                delay_ms: 0,
            })
            .await;
        let (st, _, v) = send_json(
            &env.app,
            Method::POST,
            "/v1/alpha/search",
            &[("user-agent", CODEX_UA), ("authorization", auth.as_str())],
            Some(json!({"query": "refresh ok"})),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(v["results"][0]["title"], "RefreshedSearch");
        assert_eq!(
            mock_search.recorded_requests().await.last().unwrap().header("authorization"),
            Some("Bearer tok-search-new-1")
        );
    }

    // 13c-2: 401 -> Transient 503 -> temp_unschedulable + failover to aid2
    {
        reset_s1(env.state.db.clone(), env.state.clone(), "tok-s-trans").await;
        mock_search
            .push(MockAction::Raw {
                status: 401,
                headers: vec![("content-type".into(), "application/json".into())],
                body: Bytes::from_static(br#"{"error":{"message":"expired"}}"#),
                delay_ms: 0,
            })
            .await;
        mock_tok
            .push(MockAction::Raw {
                status: 503,
                headers: vec![],
                body: Bytes::from_static(b"oauth down"),
                delay_ms: 0,
            })
            .await;
        let (st, _, _) = send_json(
            &env.app,
            Method::POST,
            "/v1/alpha/search",
            &[("user-agent", CODEX_UA), ("authorization", auth.as_str())],
            Some(json!({"query": "401 transient"})),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let (status_s, temp_u): (String, Option<chrono::DateTime<Utc>>) =
            sqlx::query_as("SELECT status, temp_unschedulable_until FROM accounts WHERE id = $1")
                .bind(aid1)
                .fetch_one(&env.state.db)
                .await
                .unwrap();
        assert_eq!(status_s, "active");
        assert!(temp_u.is_some());
    }

    // 13c-3: 401 -> PermanentlyRejected (invalid_grant) -> status='error' + failover
    {
        reset_s1(env.state.db.clone(), env.state.clone(), "tok-s-perm").await;
        mock_search
            .push(MockAction::Raw {
                status: 401,
                headers: vec![("content-type".into(), "application/json".into())],
                body: Bytes::from_static(br#"{"error":{"message":"expired"}}"#),
                delay_ms: 0,
            })
            .await;
        mock_tok
            .push(MockAction::Raw {
                status: 400,
                headers: vec![("content-type".into(), "application/json".into())],
                body: Bytes::from_static(br#"{"error":"invalid_grant"}"#),
                delay_ms: 0,
            })
            .await;
        let (st, _, _) = send_json(
            &env.app,
            Method::POST,
            "/v1/alpha/search",
            &[("user-agent", CODEX_UA), ("authorization", auth.as_str())],
            Some(json!({"query": "401 perm"})),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let status_s: String = sqlx::query_scalar("SELECT status FROM accounts WHERE id = $1")
            .bind(aid1)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
        assert_eq!(status_s, "error");
    }

    // 13c-4..8: 403 Deactivated / 403 IpNotAuthorized / 403 CloudflareHtml / 429 Quota / 503 Overloaded
    type SearchFaultCase = (u16, Vec<(String, String)>, &'static [u8], &'static str);
    let fault_matrix: Vec<SearchFaultCase> = vec![
        (
            403,
            vec![("content-type".into(), "application/json".into())],
            br#"{"error":{"code":"account_deactivated","message":"Account deactivated"}}"#,
            "deactivated",
        ),
        (
            403,
            vec![("content-type".into(), "application/json".into())],
            br#"{"error":{"code":"unsupported_country_region_territory","message":"IP not authorized"}}"#,
            "ip_not_auth",
        ),
        (
            403,
            vec![("content-type".into(), "text/html".into())],
            b"<html><head><title>Just a moment...</title></head><body>Cloudflare challenge</body></html>",
            "cf_html",
        ),
        (
            429,
            vec![
                ("content-type".into(), "application/json".into()),
                ("retry-after".into(), "45".into()),
            ],
            br#"{"error":{"code":"rate_limit_exceeded","message":"usage limit reached"}}"#,
            "rate_limit",
        ),
        (
            503,
            vec![("content-type".into(), "application/json".into())],
            br#"{"error":{"message":"server overloaded"}}"#,
            "overload",
        ),
    ];

    for (code, hdrs, body_bytes, label) in fault_matrix {
        reset_s1(env.state.db.clone(), env.state.clone(), "tok-s-mat").await;
        mock_search
            .push(MockAction::Raw {
                status: code,
                headers: hdrs,
                body: Bytes::from_static(body_bytes),
                delay_ms: 0,
            })
            .await;
        let (st, _, _) = send_json(
            &env.app,
            Method::POST,
            "/v1/alpha/search",
            &[("user-agent", CODEX_UA), ("authorization", auth.as_str())],
            Some(json!({"query": format!("fault-{label}")})),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "alpha_search fault '{label}' must failover to backup");

        match label {
            "deactivated" => {
                let s: String = sqlx::query_scalar("SELECT status FROM accounts WHERE id = $1")
                    .bind(aid1)
                    .fetch_one(&env.state.db)
                    .await
                    .unwrap();
                assert_eq!(s, "error");
            }
            "ip_not_auth" | "cf_html" => {
                let tu: Option<chrono::DateTime<Utc>> = sqlx::query_scalar(
                    "SELECT temp_unschedulable_until FROM accounts WHERE id = $1",
                )
                .bind(aid1)
                .fetch_one(&env.state.db)
                .await
                .unwrap();
                assert!(tu.is_some(), "fault '{label}' must set temp_unschedulable_until");
            }
            "rate_limit" => {
                let rl: Option<chrono::DateTime<Utc>> = sqlx::query_scalar(
                    "SELECT rate_limit_reset_at FROM accounts WHERE id = $1",
                )
                .bind(aid1)
                .fetch_one(&env.state.db)
                .await
                .unwrap();
                assert!(rl.is_some(), "429 must set rate_limit_reset_at");
            }
            "overload" => {
                let ov: Option<chrono::DateTime<Utc>> =
                    sqlx::query_scalar("SELECT overload_until FROM accounts WHERE id = $1")
                        .bind(aid1)
                        .fetch_one(&env.state.db)
                        .await
                        .unwrap();
                assert!(ov.is_some(), "503 must set overload_until");
            }
            _ => unreachable!(),
        }
    }

    // 13c-9: 400 ClientOrPolicyError -> zero account penalty, passthrough 400
    {
        reset_s1(env.state.db.clone(), env.state.clone(), "tok-s-400").await;
        mock_search
            .push(MockAction::Raw {
                status: 400,
                headers: vec![("content-type".into(), "application/json".into())],
                body: Bytes::from_static(br#"{"error":{"message":"invalid search query parameter"}}"#),
                delay_ms: 0,
            })
            .await;
        let (st, _, v) = send_json(
            &env.app,
            Method::POST,
            "/v1/alpha/search",
            &[("user-agent", CODEX_UA), ("authorization", auth.as_str())],
            Some(json!({"query": "bad param"})),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        assert_eq!(v["error"]["code"], "UPSTREAM_ERROR");
        let (status_s, sched): (String, bool) =
            sqlx::query_as("SELECT status, schedulable FROM accounts WHERE id = $1")
                .bind(aid1)
                .fetch_one(&env.state.db)
                .await
                .unwrap();
        assert_eq!(status_s, "active");
        assert!(sched);
    }

    // 13d. Global enforce_codex_cli_only gate skips OAuth accounts for OpenAI SDK -> L4526-4528 -> 403
    {
        let mut s = (**env.state.settings.load()).clone();
        s.codex_client.enforce_codex_cli_only = true;
        env.state.settings.store(Arc::new(s));
        let (st, _, v) = send_json(
            &env.app,
            Method::POST,
            "/v1/alpha/search",
            &[("user-agent", OPENAI_PY_UA), ("authorization", auth.as_str())],
            Some(json!({"query": "sdk blocked"})),
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN);
        assert_eq!(v["error"]["code"], "CODEX_CLI_ONLY");
    }

    env.assert_zero_slots(uid, kid, &[aid_empty, aid1, aid2]).await;
    env.shutdown().await;
}

// =============================================================================
// Test 14 (Round 2): OAuth /v1/models Manifest Fetch, Health Check, L2 Standard Cache,
//                    All Endpoint 429 Rate Limits, Default Pagination & Multipart Errors
// =============================================================================

#[tokio::test]
async fn test_models_oauth_manifest_fetch_health_validation_and_rate_limits() {
    let _lock = TEST_MUTEX.lock().await;

    let healthy_manifest = json!({
        "models": [
            {"slug": "gpt-5.4", "display_name": "GPT-5.4", "visibility": "list"},
            {"slug": "gpt-5.3-codex", "display_name": "GPT-5.3 Codex", "visibility": "list"},
            {"slug": "gpt-5.2-codex", "display_name": "GPT-5.2 Codex", "visibility": "list"},
            {"slug": "gpt-5.2", "display_name": "GPT-5.2", "visibility": "list"},
            {"slug": "gpt-5.1-codex-mini", "display_name": "GPT-5.1 Mini", "visibility": "list"},
            {"slug": "gpt-5.1-codex-max", "display_name": "GPT-5.1 Max", "visibility": "list"},
            {"slug": "gpt-5.1", "display_name": "GPT-5.1", "visibility": "list"},
            {"slug": "gpt-5", "display_name": "GPT-5", "visibility": "list"}
        ]
    });

    let (models_base, mock_models) = spawn_mock_upstream(MockAction::JsonOk {
        body: healthy_manifest.clone(),
        headers: vec![],
        delay_ms: 0,
    })
    .await;

    let env = TestEnv::setup_with_overrides(TestUpstreamOverrides {
        codex_models_url: Some(format!("{models_base}/backend-api/codex/models")),
        ..Default::default()
    })
    .await;

    let gid = env
        .create_group(
            "manifest-pool",
            GroupOpts {
                allow_image_generation: true,
                model_allowlist: ModelAllowlist {
                    enabled: true,
                    models: vec!["gpt-5.4".into(), "gpt-5.3-codex".into()],
                },
                ..Default::default()
            },
        )
        .await;
    let tid = env.create_team("ModelsTeam", "models-team", &[gid]).await;
    let uid = env
        .create_user(
            "models@corp.test",
            tid,
            "active",
            None,
            Some(Decimal::from(100)),
            None,
            10,
            None,
        )
        .await;
    let raw_key = "sk-models-r2-3333333333333333333";
    let kid = env
        .create_api_key(uid, gid, raw_key, "active", None, None, json!([]), json!([]))
        .await;
    let auth = format!("Bearer {raw_key}");

    let _aid_oauth = env
        .create_account(
            "manifest-oauth",
            "oauth",
            json!({
                "access_token": "tok-manifest-1",
                "chatgpt_account_id": "org-manifest-1"
            }),
            json!({
                "codex_fingerprint_mode": "full",
                "codex_fingerprint_seed": "33333333-4444-4555-8666-777777777777"
            }),
            1,
            5,
            None,
            &[gid],
        )
        .await;

    // 14a. Live OAuth manifest fetch -> health validated -> allowlist filtered -> MISS -> L1 & L2 populated
    {
        let (st, rh, v) = send_json(
            &env.app,
            Method::GET,
            "/v1/models?client_version=0.177.3",
            &[("user-agent", CODEX_UA), ("authorization", auth.as_str())],
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(
            rh.get("x-cache-status").and_then(|x| x.to_str().ok()),
            Some("MISS")
        );
        let slugs: Vec<&str> = v["models"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|m| m["slug"].as_str())
            .collect();
        assert_eq!(slugs, vec!["gpt-5.4", "gpt-5.3-codex"]);
        let reqs = mock_models.recorded_requests().await;
        assert_eq!(reqs.last().unwrap().header("chatgpt-account-id"), Some("org-manifest-1"));

        // Clear L1 -> next request must hit L2 Redis cache
        env.state.models_l1.invalidate_all();
        let (st2, rh2, _) = send_json(
            &env.app,
            Method::GET,
            "/v1/models?client_version=0.177.3",
            &[("user-agent", CODEX_UA), ("authorization", auth.as_str())],
            None,
        )
        .await;
        assert_eq!(st2, StatusCode::OK);
        assert_eq!(
            rh2.get("x-cache-status").and_then(|x| x.to_str().ok()),
            Some("HIT-L2")
        );

        // `?format=standard` fetches OAuth manifest and converts via `codex_manifest_to_standard_list` (L4256-4262)
        let (st3, rh3, v3) = send_json(
            &env.app,
            Method::GET,
            "/v1/models?client_version=0.177.3&format=standard",
            &[("user-agent", CODEX_UA), ("authorization", auth.as_str())],
            None,
        )
        .await;
        assert_eq!(st3, StatusCode::OK);
        assert_eq!(
            rh3.get("x-cache-status").and_then(|x| x.to_str().ok()),
            Some("MISS")
        );
        assert_eq!(v3["object"], "list");
        assert_eq!(v3["data"].as_array().unwrap().len(), 2);

        // Clear L1 -> `?format=standard` validates standard JSON shape on L2 (L4112-4115) -> HIT-L2
        env.state.models_l1.invalidate_all();
        let (st4, rh4, _) = send_json(
            &env.app,
            Method::GET,
            "/v1/models?client_version=0.177.3&format=standard",
            &[("user-agent", CODEX_UA), ("authorization", auth.as_str())],
            None,
        )
        .await;
        assert_eq!(st4, StatusCode::OK);
        assert_eq!(
            rh4.get("x-cache-status").and_then(|x| x.to_str().ok()),
            Some("HIT-L2")
        );
    }

    // 14b. Shrunk manifest rejected -> warn! (L4273) -> FALLBACK
    {
        // Clear shared raw manifest cache (`models:codex:raw:*`) from 14a so 14b actually probes upstream.
        env.state.models_l1.invalidate_all();
        apicloud_redis::state::invalidate_models_manifest_l2(&env.state.redis)
            .await
            .unwrap();
        mock_models
            .push(MockAction::JsonOk {
                body: json!({"models": [{"slug": "gpt-5.4", "visibility": "list"}]}),
                headers: vec![],
                delay_ms: 0,
            })
            .await;
        let (st, rh, v) = send_json(
            &env.app,
            Method::GET,
            "/v1/models?client_version=0.178.0",
            &[("user-agent", CODEX_UA), ("authorization", auth.as_str())],
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(
            rh.get("x-cache-status").and_then(|x| x.to_str().ok()),
            Some("FALLBACK")
        );
        assert!(v["models"].is_array());
    }

    // 14c. Single model 404 (not in standard list or PricingCatalog, L4336-4338)
    //      + missing model in /v1/responses -> 400 MODEL_REQUIRED (L841)
    //      + malformed multipart in /v1/images/edits -> 400 INVALID_MULTIPART (L4981-4982)
    {
        let g_open = env
            .create_group(
                "open-models-pool",
                GroupOpts {
                    allow_image_generation: true,
                    ..Default::default()
                },
            )
            .await;
        sqlx::query("INSERT INTO team_groups (team_id, group_id) VALUES ($1, $2)")
            .bind(tid)
            .bind(g_open)
            .execute(&env.state.db)
            .await
            .unwrap();
        let open_key = "sk-open-r2-444444444444444444444";
        let _open_kid = env
            .create_api_key(uid, g_open, open_key, "active", None, None, json!([]), json!([]))
            .await;
        let open_auth = format!("Bearer {open_key}");

        let (st_nf, _, v_nf) = send_json(
            &env.app,
            Method::GET,
            "/v1/models/totally-unknown-model-999",
            &[("user-agent", CODEX_UA), ("authorization", open_auth.as_str())],
            None,
        )
        .await;
        assert_eq!(st_nf, StatusCode::NOT_FOUND);
        assert_eq!(v_nf["error"]["code"], "MODEL_NOT_FOUND");

        let (st_mr, _, v_mr) = send_json(
            &env.app,
            Method::POST,
            "/v1/responses",
            &[("user-agent", CODEX_UA), ("authorization", open_auth.as_str())],
            Some(json!({"input": "missing model field"})),
        )
        .await;
        assert_eq!(st_mr, StatusCode::BAD_REQUEST);
        assert_eq!(v_mr["error"]["code"], "MODEL_REQUIRED");

        // Malformed multipart payload (broken header inside part triggers multer next_field Err -> L4981-4982)
        let (st_mp, _, raw_mp) = send_req(
            &env.app,
            Method::POST,
            "/v1/images/edits",
            &[
                ("user-agent", CODEX_UA),
                ("authorization", open_auth.as_str()),
                ("content-type", "multipart/form-data; boundary=BOUND"),
            ],
            Bytes::from_static(b"--BOUND\r\nMalformedHeaderWithoutColon\r\n\r\nbody\r\n--BOUND--\r\n"),
        )
        .await;
        assert_eq!(st_mp, StatusCode::BAD_REQUEST);
        let v_mp: Value = serde_json::from_slice(&raw_mp).unwrap();
        assert_eq!(v_mp["error"]["code"], "INVALID_MULTIPART");
    }

    // 14d. Default pagination on /v1/usage/errors (L5676-5681) + all 5 endpoint 429 rate limits
    {
        let client_ip = "203.0.113.77";
        let (st_err_def, _, v_err_def) = send_json(
            &env.app,
            Method::GET,
            "/v1/usage/errors",
            &[
                ("user-agent", CODEX_UA),
                ("authorization", auth.as_str()),
                ("x-real-ip", client_ip),
            ],
            None,
        )
        .await;
        assert_eq!(st_err_def, StatusCode::OK);
        assert_eq!(v_err_def["page"], 1);
        assert_eq!(v_err_def["page_size"], 10);

        // Pre-seed Redis rate-limit counters to their exact thresholds so the next request returns 429
        let mut conn = env.state.redis.manager();
        for (key, val) in [
            (format!("ratelimit:v1_input_tokens:{kid}"), 120i64),
            (format!("ratelimit:v1_models:{kid}"), 60i64),
            (format!("ratelimit:v1_usage:{client_ip}"), 30i64),
            (format!("ratelimit:v1_usage_err:{client_ip}"), 30i64),
            (format!("ratelimit:v1_billing:{client_ip}"), 30i64),
        ] {
            let _: () = redis::cmd("SET")
                .arg(&key)
                .arg(val)
                .arg("EX")
                .arg(60)
                .query_async(&mut conn)
                .await
                .unwrap();
        }

        let (st_it, _, v_it) = send_json(
            &env.app,
            Method::POST,
            "/v1/responses/input_tokens",
            &[("user-agent", CODEX_UA), ("authorization", auth.as_str())],
            Some(json!({"model": "gpt-5.4", "input": "hello"})),
        )
        .await;
        assert_eq!(st_it, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(v_it["error"]["code"], "INPUT_TOKENS_RATE_LIMITED");

        let (st_m, _, v_m) = send_json(
            &env.app,
            Method::GET,
            "/v1/models",
            &[("user-agent", CODEX_UA), ("authorization", auth.as_str())],
            None,
        )
        .await;
        assert_eq!(st_m, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(v_m["error"]["code"], "MODELS_RATE_LIMITED");

        let (st_u, _, v_u) = send_json(
            &env.app,
            Method::GET,
            "/v1/usage",
            &[
                ("user-agent", CODEX_UA),
                ("authorization", auth.as_str()),
                ("x-real-ip", client_ip),
            ],
            None,
        )
        .await;
        assert_eq!(st_u, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(v_u["error"]["code"], "USAGE_RATE_LIMITED");

        let (st_ue, _, v_ue) = send_json(
            &env.app,
            Method::GET,
            "/v1/usage/errors",
            &[
                ("user-agent", CODEX_UA),
                ("authorization", auth.as_str()),
                ("x-real-ip", client_ip),
            ],
            None,
        )
        .await;
        assert_eq!(st_ue, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(v_ue["error"]["code"], "USAGE_RATE_LIMITED");

        let (st_b, _, v_b) = send_json(
            &env.app,
            Method::GET,
            "/v1/sub2api/billing",
            &[
                ("user-agent", CODEX_UA),
                ("authorization", auth.as_str()),
                ("x-real-ip", client_ip),
            ],
            None,
        )
        .await;
        assert_eq!(st_b, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(v_b["error"]["code"], "BILLING_RATE_LIMITED");
    }

    env.shutdown().await;
}

// =============================================================================
// Test 15 (Round 2): SSE Staging Read Error, Early-EOF Rate-Limit Failover,
//                    Embeddings Transport Failover, Proxy Reset Error, and
//                    Disconnected SSE Shutdown Cancellation
// =============================================================================

#[tokio::test]
async fn test_sse_staging_read_error_disconnect_shutdown_embeddings_transport_and_proxy_reset() {
    let _lock = TEST_MUTEX.lock().await;

    let (up1_url, up1_mock) = spawn_mock_upstream(MockAction::SseImmediateReadErr).await;
    let (up2_url, _up2_mock) = spawn_mock_upstream(MockAction::Sse {
        headers: vec![],
        chunks: ok_sse_chunks("resp_sse_bkp", "BackupOk", 300, 50, 0),
        abort_after_chunks: false,
    })
    .await;
    let (reset_url, _reset_hits) = spawn_tcp_reset_upstream().await;
    let (emb_ok_url, _emb_mock) = spawn_mock_upstream(MockAction::JsonOk {
        body: json!({
            "object": "list",
            "model": "text-embedding-3-small",
            "data": [{"object": "embedding", "index": 0, "embedding": [0.1, 0.2]}],
            "usage": {"prompt_tokens": 50, "total_tokens": 50}
        }),
        headers: vec![],
        delay_ms: 0,
    })
    .await;

    let env = TestEnv::setup().await;
    {
        let mut s = (**env.state.settings.load()).clone();
        s.scheduler.weighted_enabled = false;
        env.state.settings.store(Arc::new(s));
    }

    let g_sse = env.create_group("sse-fault-r2", GroupOpts::default()).await;
    let g_emb = env.create_group("emb-fault-r2", GroupOpts::default()).await;
    let g_px = env.create_group("px-fault-r2", GroupOpts::default()).await;
    let tid = env
        .create_team("FaultR2Team", "fault-r2-team", &[g_sse, g_emb, g_px])
        .await;
    let uid = env
        .create_user(
            "faultr2@corp.test",
            tid,
            "active",
            None,
            Some(Decimal::from(100)),
            None,
            10,
            None,
        )
        .await;
    let k_sse = "sk-r2-sse-5555555555555555555555";
    let k_emb = "sk-r2-emb-6666666666666666666666";
    let k_px = "sk-r2-px-77777777777777777777777";
    let kid_sse = env
        .create_api_key(uid, g_sse, k_sse, "active", None, None, json!([]), json!([]))
        .await;
    let kid_emb = env
        .create_api_key(uid, g_emb, k_emb, "active", None, None, json!([]), json!([]))
        .await;
    let kid_px = env
        .create_api_key(uid, g_px, k_px, "active", None, None, json!([]), json!([]))
        .await;

    let aid_s1 = env
        .create_account(
            "sse-bad-1",
            "apikey",
            json!({"api_key": "sk-s1", "base_url": up1_url}),
            json!({}),
            1,
            5,
            None,
            &[g_sse],
        )
        .await;
    let aid_s2 = env
        .create_account(
            "sse-ok-2",
            "apikey",
            json!({"api_key": "sk-s2", "base_url": up2_url}),
            json!({}),
            10,
            5,
            None,
            &[g_sse],
        )
        .await;

    // 15a. Immediate SSE staging read Err -> warn! (L1503-1505) -> overload failover to aid_s2
    {
        let (st, _, raw) = send_req(
            &env.app,
            Method::POST,
            "/v1/responses",
            &[
                ("user-agent", CODEX_UA),
                ("authorization", format!("Bearer {k_sse}").as_str()),
                ("content-type", "application/json"),
            ],
            Bytes::from(json!({"model": "gpt-5.4", "stream": true, "input": "stage err"}).to_string()),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert!(String::from_utf8_lossy(&raw).contains("BackupOk"));
    }

    // 15b. Unterminated trailing SSE rate-limit event on early EOF -> stage_eof inspector.finish()
    //      hits L1526-1527 (`need_ratelimit_failover = true`) -> failover to aid_s2
    {
        sqlx::query(
            "UPDATE accounts SET status = 'active', schedulable = TRUE, overload_until = NULL, rate_limit_reset_at = NULL, temp_unschedulable_until = NULL WHERE id = $1",
        )
        .bind(aid_s1)
        .execute(&env.state.db)
        .await
        .unwrap();
        env.state.reload_scheduler_snapshot().await;

        up1_mock
            .push(MockAction::Sse {
                headers: vec![],
                chunks: vec![(
                    0,
                    // Intentionally omit trailing `\n\n` so frame only flushes inside `if stage_eof { inspector.finish(); }`
                    Bytes::from_static(
                        b"event: error\ndata: {\"type\":\"error\",\"error\":{\"code\":\"rate_limit_exceeded\",\"message\":\"quota hit\"}}",
                    ),
                )],
                abort_after_chunks: false,
            })
            .await;

        let (st, _, raw) = send_req(
            &env.app,
            Method::POST,
            "/v1/responses",
            &[
                ("user-agent", CODEX_UA),
                ("authorization", format!("Bearer {k_sse}").as_str()),
                ("content-type", "application/json"),
            ],
            Bytes::from(
                json!({"model": "gpt-5.4", "stream": true, "input": "unterminated rl eof"})
                    .to_string(),
            ),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert!(String::from_utf8_lossy(&raw).contains("BackupOk"));
        let rl: Option<chrono::DateTime<Utc>> =
            sqlx::query_scalar("SELECT rate_limit_reset_at FROM accounts WHERE id = $1")
                .bind(aid_s1)
                .fetch_one(&env.state.db)
                .await
                .unwrap();
        assert!(rl.is_some(), "Early-EOF rate_limit_exceeded must set rate_limit_reset_at");
    }

    // 15c. /v1/embeddings upstream transport failure (L5269-5273) -> failover to healthy embedding account
    let aid_e1 = env
        .create_account(
            "emb-reset-1",
            "apikey",
            json!({"api_key": "sk-e1", "base_url": reset_url}),
            json!({}),
            1,
            5,
            None,
            &[g_emb],
        )
        .await;
    let aid_e2 = env
        .create_account(
            "emb-ok-2",
            "apikey",
            json!({"api_key": "sk-e2", "base_url": emb_ok_url}),
            json!({}),
            10,
            5,
            None,
            &[g_emb],
        )
        .await;
    {
        let (st, _, v) = send_json(
            &env.app,
            Method::POST,
            "/v1/embeddings",
            &[
                ("user-agent", CODEX_UA),
                ("authorization", format!("Bearer {k_emb}").as_str()),
            ],
            Some(json!({"model": "text-embedding-3-small", "input": "hello embed"})),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "Embeddings transport error must failover: {v:?}");
        assert_eq!(v["data"][0]["index"], 0);
        let tu: Option<chrono::DateTime<Utc>> =
            sqlx::query_scalar("SELECT temp_unschedulable_until FROM accounts WHERE id = $1")
                .bind(aid_e1)
                .fetch_one(&env.state.db)
                .await
                .unwrap();
        assert!(tu.is_some());
    }

    // 15d. Proxy unread-buffer TCP RST triggers `record_proxy_h2_error` (L1132-1138) + failover
    let rst_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let rst_port = rst_listener.local_addr().unwrap().port() as i32;
    tokio::spawn(async move {
        while let Ok((stream, _)) = rst_listener.accept().await {
            // Leave client request bytes unread in kernel recv buffer before dropping socket so OS emits TCP RST ("Connection reset by peer")
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            drop(stream);
        }
    });
    let bad_px_id = env
        .create_proxy("reset-proxy", "127.0.0.1", rst_port, "active", "none", None)
        .await;
    let aid_p1 = env
        .create_account(
            "px-reset-1",
            "apikey",
            json!({"api_key": "sk-p1", "base_url": up2_url}),
            json!({}),
            1,
            5,
            Some(bad_px_id),
            &[g_px],
        )
        .await;
    let aid_p2 = env
        .create_account(
            "px-ok-2",
            "apikey",
            json!({"api_key": "sk-p2", "base_url": up2_url}),
            json!({}),
            10,
            5,
            None,
            &[g_px],
        )
        .await;
    {
        let (st, _, raw) = send_req(
            &env.app,
            Method::POST,
            "/v1/responses",
            &[
                ("user-agent", CODEX_UA),
                ("authorization", format!("Bearer {k_px}").as_str()),
                ("content-type", "application/json"),
            ],
            Bytes::from(json!({"model": "gpt-5.4", "stream": true, "input": "proxy reset"}).to_string()),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert!(String::from_utf8_lossy(&raw).contains("BackupOk"));
    }

    env.assert_zero_slots(uid, kid_sse, &[aid_s1, aid_s2]).await;
    env.assert_zero_slots(uid, kid_emb, &[aid_e1, aid_e2]).await;
    env.assert_zero_slots(uid, kid_px, &[aid_p1, aid_p2]).await;
    env.shutdown().await;

    // 15e. Disconnected SSE client background drain stops cleanly on `shutdown_token.cancelled()` (L1673-1676)
    let send_second = Arc::new(Notify::new());
    let second_sent = Arc::new(Notify::new());
    let release_end = Arc::new(Notify::new());
    let pad = "p".repeat(16 * 1024);
    let (ctrl_url, _ctrl_mock) = spawn_mock_upstream(MockAction::SseControlled {
        first_chunk: Bytes::from_static(
            b"event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_sd_sse\"}}\n\nevent: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"first\"}\n\n",
        ),
        second_chunk: Bytes::from(format!(
            "event: response.output_text.delta\ndata: {{\"type\":\"response.output_text.delta\",\"delta\":\"{pad}\"}}\n\n"
        )),
        send_second: send_second.clone(),
        second_sent: second_sent.clone(),
        release_end: release_end.clone(),
    })
    .await;

    let env_sd = TestEnv::setup().await;
    let g_sd = env_sd.create_group("sd-sse-pool", GroupOpts::default()).await;
    let tid_sd = env_sd.create_team("SdTeam", "sd-team", &[g_sd]).await;
    let uid_sd = env_sd
        .create_user(
            "sd@corp.test",
            tid_sd,
            "active",
            None,
            Some(Decimal::from(100)),
            None,
            10,
            None,
        )
        .await;
    let k_sd = "sk-r2-sd-88888888888888888888888";
    let kid_sd = env_sd
        .create_api_key(uid_sd, g_sd, k_sd, "active", None, None, json!([]), json!([]))
        .await;
    let aid_sd = env_sd
        .create_account(
            "sd-sse-acc",
            "apikey",
            json!({"api_key": "sk-sd", "base_url": ctrl_url}),
            json!({}),
            1,
            5,
            None,
            &[g_sd],
        )
        .await;

    let mut tcp = TcpStream::connect(env_sd.server_addr).await.unwrap();
    let body_str = json!({"model": "gpt-5.4", "stream": true, "input": "shutdown drain"}).to_string();
    let raw_http = format!(
        "POST /v1/responses HTTP/1.1\r\nHost: 127.0.0.1\r\nUser-Agent: {CODEX_UA}\r\nAuthorization: Bearer {k_sd}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body_str}",
        body_str.len()
    );
    tcp.write_all(raw_http.as_bytes()).await.unwrap();

    // Read until first semantic delta is received by client, then drop client TCP socket
    let mut recv_buf = Vec::new();
    let mut tmp = [0u8; 1024];
    let got_first = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let n = tcp.read(&mut tmp).await.unwrap();
            assert!(n > 0, "unexpected EOF before first SSE delta");
            recv_buf.extend_from_slice(&tmp[..n]);
            if String::from_utf8_lossy(&recv_buf).contains("\"delta\":\"first\"") {
                return true;
            }
        }
    })
    .await
    .unwrap();
    assert!(got_first);
    drop(tcp);

    // Wait deterministically for second chunk to push through axum -> tx.send() detects closed receiver -> client_alive = false
    send_second.notify_one();
    tokio::time::timeout(std::time::Duration::from_secs(5), second_sent.notified())
        .await
        .expect("mock must send second chunk");

    // MOCK-LATENCY: yield briefly for gateway loop to process chunk 2 and enter select! waiting for chunk 3, then cancel shutdown_token
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    env_sd.state.shutdown_token.cancel();
    env_sd.state.bg_tasks.close();
    tokio::time::timeout(std::time::Duration::from_secs(3), env_sd.state.bg_tasks.wait())
        .await
        .expect("Disconnected SSE drain task must stop promptly on shutdown_token cancel");

    release_end.notify_one();
    env_sd.assert_zero_slots(uid_sd, kid_sd, &[aid_sd]).await;
    env_sd.shutdown().await;
}

// =============================================================================
// Test 16 (Wave 2B): BE-02, BE-03, BE-05, BE-11, BE-15, BE-16 Regressions
// =============================================================================

#[tokio::test]
async fn test_wave2b_be02_be03_be05_be11_be15_be16_regressions() {
    use axum::extract::ws::{Message as AxumWsMsg, WebSocketUpgrade};
    use futures_util::StreamExt;
    use wreq::ws::message::Message as WreqWsMsg;

    let _lock = TEST_MUTEX.lock().await;

    // -------------------------------------------------------------------------
    // Part A: BE-03 (SWR STALE + background refresh, gzip compression, skip 3 ineligible accounts -> probe 4th)
    // -------------------------------------------------------------------------
    let large_models_v2: Vec<Value> = (0..40)
        .map(|i| {
            json!({
                "slug": format!("gpt-5.4-v2-{i}"),
                "display_name": format!("GPT 5.4 V2 Model {i} with compressible description text repeated repeated repeated"),
                "visibility": "list"
            })
        })
        .collect();
    let v2_manifest_json = json!({ "models": large_models_v2 });
    let (models_mock_url, models_mock) = spawn_mock_upstream(MockAction::JsonOk {
        body: v2_manifest_json.clone(),
        headers: vec![],
        delay_ms: 0,
    })
    .await;

    let env_m = TestEnv::setup_with_overrides(TestUpstreamOverrides {
        codex_models_url: Some(format!("{models_mock_url}/backend-api/codex/models")),
        ..Default::default()
    })
    .await;
    let gid_m = env_m.create_group("models-swr-pool", GroupOpts::default()).await;
    let tid_m = env_m.create_team("ModelsTeam", "models-team", &[gid_m]).await;
    let uid_m = env_m
        .create_user(
            "models@corp.test",
            tid_m,
            "active",
            None,
            Some(Decimal::from(100)),
            None,
            10,
            None,
        )
        .await;
    let key_m = "sk-w2b-models-1111111111111111111";
    let _kid_m = env_m
        .create_api_key(uid_m, gid_m, key_m, "active", None, None, json!([]), json!([]))
        .await;
    let auth_m = format!("Bearer {key_m}");

    // Seed 3 ineligible accounts (priority 1..3) + 1 healthy paid OAuth account (priority 4):
    // #1: apikey (not OAuth), #2: free-plan OAuth, #3: OAuth bound to disabled proxy, #4: valid paid OAuth.
    let disabled_px = env_m
        .create_proxy("disabled-px-m", "127.0.0.1", 19999, "disabled", "none", None)
        .await;
    let _acc_m1 = env_m
        .create_account(
            "m-apikey",
            "apikey",
            json!({"api_key": "sk-not-oauth", "base_url": models_mock_url}),
            json!({}),
            1,
            5,
            None,
            &[gid_m],
        )
        .await;
    let _acc_m2 = env_m
        .create_account(
            "m-free",
            "oauth",
            json!({"access_token": "tok-free", "plan_type": "free"}),
            json!({"plan_type": "free"}),
            2,
            5,
            None,
            &[gid_m],
        )
        .await;
    let _acc_m3 = env_m
        .create_account(
            "m-deadpx",
            "oauth",
            json!({"access_token": "tok-deadpx", "plan_type": "plus"}),
            json!({"plan_type": "plus"}),
            3,
            5,
            Some(disabled_px),
            &[gid_m],
        )
        .await;
    let _acc_m4 = env_m
        .create_account(
            "m-valid-4th",
            "oauth",
            json!({"access_token": "tok-valid-4", "plan_type": "plus", "chatgpt_account_id": "org_4"}),
            json!({"plan_type": "plus"}),
            4,
            5,
            None,
            &[gid_m],
        )
        .await;

    // A1. First 3 ineligible accounts are filtered out BEFORE counting `probed < 3` -> probes 4th account and returns MISS + gzip!
    let (st_gz, hdr_gz, raw_gz) = send_req(
        &env_m.app,
        Method::GET,
        "/v1/models?client_version=0.181.0",
        &[
            ("user-agent", CODEX_UA),
            ("authorization", &auth_m),
            ("accept-encoding", "gzip"),
        ],
        Bytes::new(),
    )
    .await;
    assert_eq!(st_gz, StatusCode::OK);
    assert_eq!(
        hdr_gz.get("x-cache-status").and_then(|v| v.to_str().ok()),
        Some("MISS")
    );
    assert_eq!(
        hdr_gz.get(header::CONTENT_ENCODING).and_then(|v| v.to_str().ok()),
        Some("gzip"),
        "BE-03: /v1/models must be gzip-compressed when client accepts gzip"
    );
    assert!(
        raw_gz.starts_with(&[0x1f, 0x8b]),
        "BE-03: /v1/models gzip response must have gzip magic header"
    );
    assert_eq!(models_mock.hit_count(), 1);

    // A2. SWR STALE immediate return + singleflight background refresh
    let snap_m = apicloud_server::auth::authenticate_api_key(&env_m.state, key_m, "127.0.0.1", true)
        .await
        .unwrap();
    let swr_key =
        apicloud_openai::catalog::codex_manifest_cache_key(&snap_m.group, "0.182.0", "codex");
    let v1_stale_body = json!({
        "models": [
            { "slug": "gpt-5.4-stale-v1", "display_name": "Stale V1", "visibility": "list" }
        ]
    })
    .to_string();
    let v1_etag = apicloud_openai::catalog::compute_etag(v1_stale_body.as_bytes());
    let now_ep = Utc::now().timestamp();
    let stale_envelope = format!(
        "__APICLOUD_MODELS_ENV_V1__:{}:{}:1:{v1_etag}\n{v1_stale_body}",
        now_ep - 10,
        now_ep + 300
    );
    // Clear shared raw manifest cache (`models:codex:raw:*`) from A1 so background SWR refresh hits upstream.
    apicloud_redis::state::invalidate_models_manifest_l2(&env_m.state.redis)
        .await
        .unwrap();
    set_models_manifest_cache(&env_m.state.redis, &swr_key, &stale_envelope, 300)
        .await
        .unwrap();
    env_m.state.models_l1.invalidate_all();

    let hits_before_swr = models_mock.hit_count();
    let (st_stale, hdr_stale, body_stale) = send_json(
        &env_m.app,
        Method::GET,
        "/v1/models?client_version=0.182.0",
        &[("user-agent", CODEX_UA), ("authorization", &auth_m)],
        None,
    )
    .await;
    assert_eq!(st_stale, StatusCode::OK, "{body_stale}");
    assert_eq!(
        hdr_stale.get("x-cache-status").and_then(|v| v.to_str().ok()),
        Some("STALE"),
        "BE-03: stale window must immediately return X-Cache-Status: STALE"
    );
    assert_eq!(body_stale["models"][0]["slug"], "gpt-5.4-stale-v1");

    // Deterministically wait for background SWR refresh to hit upstream and update L1
    let swr_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        if models_mock.hit_count() > hits_before_swr {
            let (st_fresh, hdr_fresh, body_fresh) = send_json(
                &env_m.app,
                Method::GET,
                "/v1/models?client_version=0.182.0",
                &[("user-agent", CODEX_UA), ("authorization", &auth_m)],
                None,
            )
            .await;
            assert_eq!(st_fresh, StatusCode::OK);
            if hdr_fresh.get("x-cache-status").and_then(|v| v.to_str().ok()) == Some("HIT-L1")
                && body_fresh["models"][0]["slug"] == "gpt-5.4-v2-0"
            {
                break;
            }
        }
        assert!(
            tokio::time::Instant::now() < swr_deadline,
            "BE-03: background SWR refresh did not populate fresh L1 within 5s"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }

    // A3. BE-11: Spoofed Codex UA with anthropic-version / anthropic-beta headers -> 403 CLIENT_NOT_ALLOWED
    for (hname, hval) in [
        ("anthropic-version", "2023-06-01"),
        ("anthropic-beta", "prompt-caching-2024-07-31"),
    ] {
        let (st_blk, _, v_blk) = send_json(
            &env_m.app,
            Method::GET,
            "/v1/models",
            &[
                ("user-agent", CODEX_UA),
                ("authorization", &auth_m),
                (hname, hval),
            ],
            None,
        )
        .await;
        assert_eq!(st_blk, StatusCode::FORBIDDEN, "{v_blk}");
        assert_eq!(v_blk["error"]["code"], "CLIENT_NOT_ALLOWED");
    }

    env_m.shutdown().await;

    // -------------------------------------------------------------------------
    // Part B: BE-02 (High-reasoning EWMA decoupling & 4 MiB staging first_token_ms),
    //         BE-05 (SSE post-commit no double-write), BE-15 (429/502 failover non-SLA ops_error_logs)
    // -------------------------------------------------------------------------
    let (up_b1_url, up_b1) = spawn_mock_upstream(MockAction::JsonOk {
        body: ok_response_json("resp_b1", "gpt-5.4", 200, 50, 0),
        headers: vec![],
        delay_ms: 0,
    })
    .await;
    let (up_b2_url, _up_b2) = spawn_mock_upstream(MockAction::JsonOk {
        body: ok_response_json("resp_b2", "gpt-5.4", 200, 50, 0),
        headers: vec![],
        delay_ms: 0,
    })
    .await;

    let env_b = TestEnv::setup().await;
    {
        let mut s = (**env_b.state.settings.load()).clone();
        s.scheduler.weighted_enabled = false;
        env_b.state.settings.store(Arc::new(s));
    }
    let gid_b = env_b.create_group("w2b-http-pool", GroupOpts::default()).await;
    let tid_b = env_b.create_team("W2BHttpTeam", "w2b-http-team", &[gid_b]).await;
    let uid_b = env_b
        .create_user(
            "w2bhttp@corp.test",
            tid_b,
            "active",
            None,
            Some(Decimal::from(100)),
            None,
            10,
            None,
        )
        .await;
    let key_b = "sk-w2b-http-222222222222222222222";
    let kid_b = env_b
        .create_api_key(uid_b, gid_b, key_b, "active", None, None, json!([]), json!([]))
        .await;
    let auth_b = format!("Bearer {key_b}");

    let aid_b1 = env_b
        .create_account(
            "b-acc-1",
            "apikey",
            json!({"api_key": "sk-b1", "base_url": up_b1_url}),
            json!({}),
            1,
            5,
            None,
            &[gid_b],
        )
        .await;
    let aid_b2 = env_b
        .create_account(
            "b-acc-2",
            "apikey",
            json!({"api_key": "sk-b2", "base_url": up_b2_url}),
            json!({}),
            10,
            5,
            None,
            &[gid_b],
        )
        .await;

    // B1. BE-02: High-reasoning SSE decouples EWMA latency (uses header_latency_ms) from true semantic first_token_ms,
    //     and SSE /v1/responses is NOT gzip-compressed even with Accept-Encoding: gzip!
    up_b1
        .push(MockAction::Sse {
            headers: vec![],
            chunks: vec![
                (
                    0,
                    Bytes::from_static(
                        b"event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_hr_1\",\"model\":\"gpt-5.4\"}}\n\n",
                    ),
                ),
                (
                    180,
                    Bytes::from_static(
                        b"event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"Thought done\"}\n\n",
                    ),
                ),
                (
                    0,
                    Bytes::from_static(
                        b"event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_hr_1\",\"model\":\"gpt-5.4\",\"usage\":{\"input_tokens\":100,\"output_tokens\":20}}}\n\n",
                    ),
                ),
            ],
            abort_after_chunks: false,
        })
        .await;
    let (st_hr, hdr_hr, raw_hr) = send_req(
        &env_b.app,
        Method::POST,
        "/v1/responses",
        &[
            ("user-agent", CODEX_UA),
            ("authorization", &auth_b),
            ("content-type", "application/json"),
            ("accept-encoding", "gzip"),
        ],
        Bytes::from(
            json!({
                "model": "gpt-5.4",
                "stream": true,
                "reasoning": { "effort": "high" },
                "input": "deep think"
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(st_hr, StatusCode::OK);
    assert!(
        hdr_hr.get(header::CONTENT_ENCODING).is_none(),
        "BE-03: SSE /v1/responses must NEVER be wrapped by CompressionLayer"
    );
    assert!(String::from_utf8_lossy(&raw_hr).contains("Thought done"));
    env_b.state.batcher.flush_now().await.unwrap();

    let logged_ft: Option<i32> = sqlx::query_scalar(
        "SELECT first_token_ms FROM usage_logs WHERE user_id = $1 ORDER BY created_at DESC LIMIT 1",
    )
    .bind(uid_b)
    .fetch_one(&env_b.state.db)
    .await
    .unwrap();
    assert!(
        logged_ft.unwrap_or(0) >= 140,
        "BE-02: usage_logs.first_token_ms must reflect true semantic TTFT (~180ms), got {logged_ft:?}"
    );
    let ewma_b1 = env_b.state.ewma.get(aid_b1);
    assert!(
        ewma_b1.samples >= 1 && ewma_b1.ttft_ms < 120.0,
        "BE-02: high-reasoning EWMA must use fast header_latency_ms (<120ms), got {:?}",
        ewma_b1
    );

    // B2. BE-02: Staging 4 MiB cap exit still captures first_token_ms when semantic delta arrives post-staging
    sqlx::query("TRUNCATE usage_logs, ops_error_logs, usage_rollups_hourly, usage_billing_dedup")
        .execute(&env_b.state.db)
        .await
        .unwrap();
    let big_pad = "x".repeat(4 * 1024 * 1024 + 1024);
    let big_in_progress = format!(
        "event: response.in_progress\ndata: {{\"type\":\"response.in_progress\",\"pad\":\"{big_pad}\"}}\n\n"
    );
    up_b1
        .push(MockAction::Sse {
            headers: vec![],
            chunks: vec![
                (0, Bytes::from(big_in_progress)),
                (
                    10,
                    Bytes::from_static(
                        b"event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"PostCap\"}\n\n",
                    ),
                ),
                (
                    0,
                    Bytes::from_static(
                        b"event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_cap_1\",\"model\":\"gpt-5.4\",\"usage\":{\"input_tokens\":50,\"output_tokens\":10}}}\n\n",
                    ),
                ),
            ],
            abort_after_chunks: false,
        })
        .await;
    let (st_cap, _, raw_cap) = send_req(
        &env_b.app,
        Method::POST,
        "/v1/responses",
        &[
            ("user-agent", CODEX_UA),
            ("authorization", &auth_b),
            ("content-type", "application/json"),
        ],
        Bytes::from(json!({"model": "gpt-5.4", "stream": true, "input": "stage cap"}).to_string()),
    )
    .await;
    assert_eq!(st_cap, StatusCode::OK);
    assert!(String::from_utf8_lossy(&raw_cap).contains("PostCap"));
    env_b.state.batcher.flush_now().await.unwrap();
    let cap_ft: Option<i32> = sqlx::query_scalar("SELECT first_token_ms FROM usage_logs LIMIT 1")
        .fetch_one(&env_b.state.db)
        .await
        .unwrap();
    assert!(
        cap_ft.is_some(),
        "BE-02: first_token_ms must be recorded after 4 MiB staging cap exit"
    );

    // B3. BE-05: SSE post-commit failure writes ops_error_logs=1, usage_logs=0, rollup request_count=1 && error_count=1,
    //     and settles partial cost into users.usage_total & api_keys.quota_used!
    sqlx::query("TRUNCATE usage_logs, ops_error_logs, usage_rollups_hourly, usage_billing_dedup")
        .execute(&env_b.state.db)
        .await
        .unwrap();
    sqlx::query("UPDATE users SET usage_total = 0 WHERE id = $1")
        .bind(uid_b)
        .execute(&env_b.state.db)
        .await
        .unwrap();
    sqlx::query("UPDATE api_keys SET quota_used = 0 WHERE id = $1")
        .bind(kid_b)
        .execute(&env_b.state.db)
        .await
        .unwrap();
    up_b1
        .push(MockAction::Sse {
            headers: vec![],
            chunks: vec![
                (
                    0,
                    Bytes::from_static(
                        b"event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_be05_sse\"}}\n\n",
                    ),
                ),
                (
                    5,
                    Bytes::from_static(
                        b"event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"Partial content before post-commit abort\"}\n\n",
                    ),
                ),
            ],
            abort_after_chunks: true,
        })
        .await;
    let (st_be05, _, raw_be05) = send_req(
        &env_b.app,
        Method::POST,
        "/v1/responses",
        &[
            ("user-agent", CODEX_UA),
            ("authorization", &auth_b),
            ("content-type", "application/json"),
        ],
        Bytes::from(
            json!({"model": "gpt-5.4", "stream": true, "input": "prompt long enough for non-zero partial fallback cost"}).to_string(),
        ),
    )
    .await;
    assert_eq!(st_be05, StatusCode::OK);
    assert!(String::from_utf8_lossy(&raw_be05).contains("Partial content"));
    env_b.assert_zero_slots(uid_b, kid_b, &[aid_b1, aid_b2]).await;
    env_b.state.batcher.flush_now().await.unwrap();

    let sse_err_cnt: i64 = sqlx::query_scalar("SELECT COUNT(*)::bigint FROM ops_error_logs")
        .fetch_one(&env_b.state.db)
        .await
        .unwrap();
    let sse_usage_cnt: i64 = sqlx::query_scalar("SELECT COUNT(*)::bigint FROM usage_logs")
        .fetch_one(&env_b.state.db)
        .await
        .unwrap();
    let (sse_rc, sse_ec): (i64, i64) = sqlx::query_as(
        "SELECT COALESCE(SUM(request_count), 0)::bigint, COALESCE(SUM(error_count), 0)::bigint FROM usage_rollups_hourly",
    )
    .fetch_one(&env_b.state.db)
    .await
    .unwrap();
    let user_tot_after: Decimal = sqlx::query_scalar("SELECT usage_total FROM users WHERE id = $1")
        .bind(uid_b)
        .fetch_one(&env_b.state.db)
        .await
        .unwrap();
    let key_used_after: Decimal =
        sqlx::query_scalar("SELECT quota_used FROM api_keys WHERE id = $1")
            .bind(kid_b)
            .fetch_one(&env_b.state.db)
            .await
            .unwrap();
    assert_eq!(sse_err_cnt, 1, "BE-05 SSE: ops_error_logs must == 1");
    assert_eq!(sse_usage_cnt, 0, "BE-05 SSE: usage_logs must == 0");
    assert_eq!(
        (sse_rc, sse_ec),
        (1, 1),
        "BE-05 SSE: usage_rollups_hourly must have request_count==1 && error_count==1"
    );
    assert!(
        user_tot_after > Decimal::ZERO && key_used_after > Decimal::ZERO,
        "BE-05 SSE: partial failed-stream cost must update PG user/key totals ({user_tot_after}/{key_used_after})"
    );

    // B4. BE-15: First attempt 429 or 502 fails over to aid_b2 and succeeds ->
    //     ops_error_logs == 1, usage_logs == 1, usage_rollups_hourly.error_count == 0 && request_count == 1
    for (fault_status, fault_body) in [
        (429u16, br#"{"error":{"code":"rate_limit_exceeded","message":"too fast"}}"#.as_slice()),
        (502u16, b"bad gateway".as_slice()),
    ] {
        sqlx::query("TRUNCATE usage_logs, ops_error_logs, usage_rollups_hourly, usage_billing_dedup")
            .execute(&env_b.state.db)
            .await
            .unwrap();
        sqlx::query("UPDATE accounts SET status='active', schedulable=TRUE, rate_limit_reset_at=NULL, overload_until=NULL, temp_unschedulable_until=NULL WHERE id = $1")
            .bind(aid_b1)
            .execute(&env_b.state.db)
            .await
            .unwrap();
        env_b.state.ewma.reset_account(aid_b1);
        env_b.state.reload_scheduler_snapshot().await;
        up_b1.clear_queue().await;
        up_b1
            .push(MockAction::Raw {
                status: fault_status,
                headers: vec![("retry-after".into(), "30".into())],
                body: Bytes::copy_from_slice(fault_body),
                delay_ms: 0,
            })
            .await;

        let (st_ok, _, v_ok) = send_json(
            &env_b.app,
            Method::POST,
            "/v1/responses",
            &[("user-agent", CODEX_UA), ("authorization", &auth_b)],
            Some(json!({"model": "gpt-5.4", "stream": false, "input": format!("be15-{fault_status}")})),
        )
        .await;
        assert_eq!(st_ok, StatusCode::OK, "BE-15 {fault_status} must failover to acc2: {v_ok}");
        env_b.assert_zero_slots(uid_b, kid_b, &[aid_b1, aid_b2]).await;
        env_b.state.batcher.flush_now().await.unwrap();

        let err_cnt: i64 = sqlx::query_scalar("SELECT COUNT(*)::bigint FROM ops_error_logs")
            .fetch_one(&env_b.state.db)
            .await
            .unwrap();
        let non_sla_cnt: i64 = sqlx::query_scalar(
            "SELECT COUNT(*)::bigint FROM ops_error_logs WHERE count_in_sla = FALSE",
        )
        .fetch_one(&env_b.state.db)
        .await
        .unwrap();
        let use_cnt: i64 = sqlx::query_scalar("SELECT COUNT(*)::bigint FROM usage_logs")
            .fetch_one(&env_b.state.db)
            .await
            .unwrap();
        let (rc, ec): (i64, i64) = sqlx::query_as(
            "SELECT COALESCE(SUM(request_count), 0)::bigint, COALESCE(SUM(error_count), 0)::bigint FROM usage_rollups_hourly",
        )
        .fetch_one(&env_b.state.db)
        .await
        .unwrap();
        assert_eq!(err_cnt, 1, "BE-15 ({fault_status}): ops_error_logs must == 1");
        assert_eq!(
            non_sla_cnt, 1,
            "BE-15 ({fault_status}): persisted ops_error_logs row must have count_in_sla = FALSE"
        );
        assert_eq!(use_cnt, 1, "BE-15 ({fault_status}): usage_logs must == 1");
        assert_eq!(
            (rc, ec),
            (1, 0),
            "BE-15 ({fault_status}): usage_rollups_hourly must have request_count==1 && error_count==0"
        );

        // CR Major-1: Verify channel-monitor?range=3h, /v1/usage/errors, and rebuild_hourly_rollups
        // are completely unpolluted by non-SLA failover retry rows!
        {
            let mut s = (**env_b.state.settings.load()).clone();
            s.public_status_enabled = true;
            s.curated_monitor_models = vec!["gpt-5.4".to_string()];
            env_b.state.settings.store(Arc::new(s));
            env_b.state.channel_monitor_l1.invalidate_all();

            let (st_cm, _, v_cm) = send_json(
                &env_b.app,
                Method::GET,
                "/api/v1/public/channel-monitor?range=3h",
                &[],
                None,
            )
            .await;
            assert_eq!(st_cm, StatusCode::OK, "{v_cm}");
            assert_eq!(
                v_cm["kpis"]["error_count"], 0,
                "BE-15 Major-1 ({fault_status}): channel-monitor must exclude count_in_sla=FALSE rows: {v_cm}"
            );
            assert_eq!(v_cm["kpis"]["success_count"], 1);
            assert_eq!(v_cm["errors"].as_array().unwrap().len(), 0);

            let (st_ue, _, v_ue) = send_json(
                &env_b.app,
                Method::GET,
                "/v1/usage/errors?range=24h",
                &[("user-agent", CODEX_UA), ("authorization", &auth_b)],
                None,
            )
            .await;
            assert_eq!(st_ue, StatusCode::OK, "{v_ue}");
            assert_eq!(
                v_ue["items"].as_array().unwrap().len(),
                0,
                "BE-15 Major-1 ({fault_status}): /v1/usage/errors must exclude count_in_sla=FALSE rows: {v_ue}"
            );

            apicloud_db::repos::rebuild_hourly_rollups(
                &env_b.state.db,
                Utc::now() - Duration::hours(2),
                Utc::now() + Duration::hours(1),
            )
            .await
            .unwrap();
            let (rc_rb, ec_rb): (i64, i64) = sqlx::query_as(
                "SELECT COALESCE(SUM(request_count), 0)::bigint, COALESCE(SUM(error_count), 0)::bigint FROM usage_rollups_hourly",
            )
            .fetch_one(&env_b.state.db)
            .await
            .unwrap();
            assert_eq!(
                (rc_rb, ec_rb),
                (1, 0),
                "BE-15 Major-1 ({fault_status}): rebuild_hourly_rollups must exclude count_in_sla=FALSE rows"
            );
        }
    }

    env_b.shutdown().await;

    // -------------------------------------------------------------------------
    // Part C: BE-05 (WS post-commit failure) & BE-16 (WS preflight disabled proxy 426,
    //         WS backup/direct fallback, images_edits fallback + timeout cooldown + multipart model mapping)
    // -------------------------------------------------------------------------
    let ws_mode = Arc::new(Mutex::new(VecDeque::<&'static str>::new()));
    let ws_mode_srv = ws_mode.clone();
    let ws_reject_400 = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let ws_reject_400_srv = ws_reject_400.clone();
    let ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws_up_addr = ws_listener.local_addr().unwrap();
    let ws_up_base = format!("http://{ws_up_addr}");
    let ws_app = Router::new().route(
        "/v1/responses",
        axum::routing::get(move |ws: WebSocketUpgrade| {
            let mode_q = ws_mode_srv.clone();
            let rej_400 = ws_reject_400_srv.clone();
            async move {
                if rej_400.swap(false, Ordering::SeqCst) {
                    return (
                        StatusCode::BAD_REQUEST,
                        [(header::CONTENT_TYPE, "application/json")],
                        r#"{"error":{"message":"invalid ws request param"}}"#,
                    )
                        .into_response();
                }
                ws.on_upgrade(move |mut socket| async move {
                    while let Some(Ok(AxumWsMsg::Text(_))) = socket.recv().await {
                        let mode = mode_q.lock().await.pop_front().unwrap_or("ok");
                        if mode == "post_commit_fail" {
                            let _ = socket
                                .send(AxumWsMsg::Text(
                                    json!({
                                        "type": "response.output_text.delta",
                                        "delta": "Partial WS text"
                                    })
                                    .to_string()
                                    .into(),
                                ))
                                .await;
                            let _ = socket
                                .send(AxumWsMsg::Text(
                                    json!({
                                        "type": "response.failed",
                                        "response": {
                                            "error": {
                                                "code": "server_is_overloaded",
                                                "message": "ws post commit fail"
                                            },
                                            "usage": {
                                                "input_tokens": 200,
                                                "output_tokens": 40
                                            }
                                        }
                                    })
                                    .to_string()
                                    .into(),
                                ))
                                .await;
                            break;
                        } else {
                            let _ = socket
                                .send(AxumWsMsg::Text(
                                    json!({
                                        "type": "response.output_text.delta",
                                        "delta": "WS Fallback OK"
                                    })
                                    .to_string()
                                    .into(),
                                ))
                                .await;
                            let _ = socket
                                .send(AxumWsMsg::Text(
                                    json!({
                                        "type": "response.completed",
                                        "response": {
                                            "id": "resp_ws_fb_ok",
                                            "model": "gpt-5.4",
                                            "usage": {
                                                "input_tokens": 100,
                                                "output_tokens": 25
                                            }
                                        }
                                    })
                                    .to_string()
                                    .into(),
                                ))
                                .await;
                        }
                    }
                })
            }
        }),
    );
    let ws_srv_handle = tokio::spawn(async move {
        let _ = axum::serve(ws_listener, ws_app).await;
    });

    // Spawn mock HTTP upstream for images/edits (supports slow timeout + normal OK)
    let (img_ok_url, img_ok_mock) = spawn_mock_upstream(MockAction::JsonOk {
        body: json!({
            "created": 1735689600,
            "data": [{"b64_json": "AAAA"}]
        }),
        headers: vec![],
        delay_ms: 0,
    })
    .await;
    let (img_slow_url, _img_slow_mock) = spawn_mock_upstream(MockAction::JsonOk {
        body: json!({"created": 1735689600, "data": [{"b64_json": "SLOW"}]}),
        headers: vec![],
        delay_ms: 500,
    })
    .await;

    // Allocate a closed loopback port for dead primary proxy testing (`fallback_mode = 'direct'`)
    let dead_port = {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        l.local_addr().unwrap().port() as i32
    };

    let env_c = TestEnv::setup_with_overrides(TestUpstreamOverrides {
        apikey_endpoint_timeout_ms: Some(120),
        ..Default::default()
    })
    .await;
    {
        let mut s = (**env_c.state.settings.load()).clone();
        s.scheduler.weighted_enabled = false;
        env_c.state.settings.store(Arc::new(s));
    }

    let g_ws_dis = env_c.create_group("ws-dis-px", GroupOpts::default()).await;
    let g_ws_fb = env_c.create_group("ws-fb-px", GroupOpts::default()).await;
    let g_img = env_c
        .create_group(
            "img-edits-pool",
            GroupOpts {
                allow_image_generation: true,
                ..Default::default()
            },
        )
        .await;
    let tid_c = env_c
        .create_team("W2BCTeam", "w2bc-team", &[g_ws_dis, g_ws_fb, g_img])
        .await;
    let uid_c = env_c
        .create_user(
            "w2bc@corp.test",
            tid_c,
            "active",
            None,
            Some(Decimal::from(100)),
            None,
            10,
            None,
        )
        .await;
    let k_ws_dis = "sk-w2b-wsdis-33333333333333333333";
    let k_ws_fb = "sk-w2b-wsfb-444444444444444444444";
    let k_img = "sk-w2b-img-5555555555555555555555";
    let _kid_ws_dis = env_c
        .create_api_key(uid_c, g_ws_dis, k_ws_dis, "active", None, None, json!([]), json!([]))
        .await;
    let kid_ws_fb = env_c
        .create_api_key(uid_c, g_ws_fb, k_ws_fb, "active", None, None, json!([]), json!([]))
        .await;
    let kid_img = env_c
        .create_api_key(uid_c, g_img, k_img, "active", None, None, json!([]), json!([]))
        .await;

    // C1. BE-16: WS handshake preflight rejects disabled proxy pool with 426 UPGRADE_REQUIRED
    let px_disabled_c = env_c
        .create_proxy("ws-px-disabled", "127.0.0.1", dead_port, "disabled", "none", None)
        .await;
    let _aid_ws_dis = env_c
        .create_account(
            "ws-dis-acc",
            "apikey",
            json!({"api_key": "sk-ws-dis", "base_url": ws_up_base}),
            json!({}),
            1,
            5,
            Some(px_disabled_c),
            &[g_ws_dis],
        )
        .await;
    let ws_client = wreq::Client::builder().no_proxy().build().unwrap();
    let gw_ws_url = format!("ws://{}/v1/responses", env_c.server_addr);
    let dis_upgrade = ws_client
        .websocket(&gw_ws_url)
        .header("User-Agent", CODEX_UA)
        .header("Authorization", format!("Bearer {k_ws_dis}"))
        .send()
        .await
        .unwrap();
    assert_eq!(
        dis_upgrade.status(),
        wreq::StatusCode::UPGRADE_REQUIRED,
        "BE-16: WS preflight must return 426 when only account's proxy is disabled"
    );

    // C2. BE-16 (WS backup/direct proxy fallback) + BE-05 (WS post-commit failure no double-write)
    let px_dead_direct = env_c
        .create_proxy("ws-px-dead-direct", "127.0.0.1", dead_port, "active", "direct", None)
        .await;
    let aid_ws_fb = env_c
        .create_account(
            "ws-fb-acc",
            "apikey",
            json!({"api_key": "sk-ws-fb", "base_url": ws_up_base}),
            json!({}),
            1,
            5,
            Some(px_dead_direct),
            &[g_ws_fb],
        )
        .await;

    // C2a: WS falls back from dead primary proxy to direct upstream and succeeds
    ws_mode.lock().await.push_back("ok");
    {
        let mut ws = ws_client
            .websocket(&gw_ws_url)
            .header("User-Agent", CODEX_UA)
            .header("Authorization", format!("Bearer {k_ws_fb}"))
            .send()
            .await
            .unwrap()
            .into_websocket()
            .await
            .unwrap();
        ws.send(WreqWsMsg::text(
            json!({"type": "response.create", "model": "gpt-5.4", "input": "ws fallback test"})
                .to_string(),
        ))
        .await
        .unwrap();
        let mut saw_completed = false;
        while let Some(Ok(WreqWsMsg::Text(txt))) = ws.next().await {
            let v: Value = serde_json::from_str(txt.as_str()).unwrap();
            if v["type"] == "response.completed" {
                saw_completed = true;
                break;
            }
        }
        assert!(saw_completed, "BE-16: WS must fall back from dead proxy to direct upstream");
    }
    // Deterministically drain C2a's background WS settlement & micro-batch before TRUNCATE for C2b!
    env_c.assert_zero_slots(uid_c, kid_ws_fb, &[aid_ws_fb]).await;
    let c2a_drain_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        env_c.state.batcher.flush_now().await.unwrap();
        let c2a_logged: i64 = sqlx::query_scalar("SELECT COUNT(*)::bigint FROM usage_logs")
            .fetch_one(&env_c.state.db)
            .await
            .unwrap();
        if c2a_logged >= 1 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < c2a_drain_deadline,
            "BE-16 C2a WS turn usage was not flushed within 5s"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }

    // C2b: BE-05 WS post-commit failure -> ops_error_logs==1, usage_logs==0, rollup (1,1), PG user/key totals > 0
    sqlx::query("TRUNCATE usage_logs, ops_error_logs, usage_rollups_hourly, usage_billing_dedup")
        .execute(&env_c.state.db)
        .await
        .unwrap();
    sqlx::query("UPDATE users SET usage_total = 0 WHERE id = $1")
        .bind(uid_c)
        .execute(&env_c.state.db)
        .await
        .unwrap();
    sqlx::query("UPDATE api_keys SET quota_used = 0 WHERE id = $1")
        .bind(kid_ws_fb)
        .execute(&env_c.state.db)
        .await
        .unwrap();
    ws_mode.lock().await.push_back("post_commit_fail");
    {
        let mut ws = ws_client
            .websocket(&gw_ws_url)
            .header("User-Agent", CODEX_UA)
            .header("Authorization", format!("Bearer {k_ws_fb}"))
            .send()
            .await
            .unwrap()
            .into_websocket()
            .await
            .unwrap();
        ws.send(WreqWsMsg::text(
            json!({"type": "response.create", "model": "gpt-5.4", "input": "ws post fail"})
                .to_string(),
        ))
        .await
        .unwrap();
        let mut saw_failed = false;
        while let Some(Ok(WreqWsMsg::Text(txt))) = ws.next().await {
            let v: Value = serde_json::from_str(txt.as_str()).unwrap();
            if v["type"] == "response.failed" {
                saw_failed = true;
                break;
            }
        }
        assert!(saw_failed);
    }
    // Wait deterministically for WS turn task settlement (zero slots + ops_error_logs + partial PG total update)
    env_c.assert_zero_slots(uid_c, kid_ws_fb, &[aid_ws_fb]).await;
    let ws_settle_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        env_c.state.batcher.flush_now().await.unwrap();
        let ec: i64 = sqlx::query_scalar("SELECT COUNT(*)::bigint FROM ops_error_logs")
            .fetch_one(&env_c.state.db)
            .await
            .unwrap();
        let u_tot: Decimal = sqlx::query_scalar("SELECT usage_total FROM users WHERE id = $1")
            .bind(uid_c)
            .fetch_one(&env_c.state.db)
            .await
            .unwrap();
        let k_used: Decimal = sqlx::query_scalar("SELECT quota_used FROM api_keys WHERE id = $1")
            .bind(kid_ws_fb)
            .fetch_one(&env_c.state.db)
            .await
            .unwrap();
        if ec >= 1 && u_tot > Decimal::ZERO && k_used > Decimal::ZERO {
            break;
        }
        assert!(
            tokio::time::Instant::now() < ws_settle_deadline,
            "BE-05 WS: settlement did not complete within 5s (ec={ec}, u_tot={u_tot}, k_used={k_used})"
        );
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    let ws_err_cnt: i64 = sqlx::query_scalar("SELECT COUNT(*)::bigint FROM ops_error_logs")
        .fetch_one(&env_c.state.db)
        .await
        .unwrap();
    let ws_usage_cnt: i64 = sqlx::query_scalar("SELECT COUNT(*)::bigint FROM usage_logs")
        .fetch_one(&env_c.state.db)
        .await
        .unwrap();
    let (ws_rc, ws_ec): (i64, i64) = sqlx::query_as(
        "SELECT COALESCE(SUM(request_count), 0)::bigint, COALESCE(SUM(error_count), 0)::bigint FROM usage_rollups_hourly",
    )
    .fetch_one(&env_c.state.db)
    .await
    .unwrap();
    let ws_user_tot: Decimal = sqlx::query_scalar("SELECT usage_total FROM users WHERE id = $1")
        .bind(uid_c)
        .fetch_one(&env_c.state.db)
        .await
        .unwrap();
    let ws_key_used: Decimal = sqlx::query_scalar("SELECT quota_used FROM api_keys WHERE id = $1")
        .bind(kid_ws_fb)
        .fetch_one(&env_c.state.db)
        .await
        .unwrap();
    assert_eq!(ws_err_cnt, 1, "BE-05 WS: ops_error_logs must == 1");
    assert_eq!(ws_usage_cnt, 0, "BE-05 WS: usage_logs must == 0");
    assert_eq!(
        (ws_rc, ws_ec),
        (1, 1),
        "BE-05 WS: usage_rollups_hourly must have request_count==1 && error_count==1"
    );
    assert!(
        ws_user_tot > Decimal::ZERO && ws_key_used > Decimal::ZERO,
        "BE-05 WS: partial failed turn cost must update PG user/key totals ({ws_user_tot}/{ws_key_used})"
    );

    // C2c. CR Minor-2: WS handshake HTTP 400 (ClientOrPolicyError) must write ops_error_logs EXACTLY ONCE (not twice!)
    sqlx::query("TRUNCATE usage_logs, ops_error_logs, usage_rollups_hourly, usage_billing_dedup")
        .execute(&env_c.state.db)
        .await
        .unwrap();
    sqlx::query("UPDATE accounts SET status='active', schedulable=TRUE, overload_until=NULL, rate_limit_reset_at=NULL WHERE id = $1")
        .bind(aid_ws_fb)
        .execute(&env_c.state.db)
        .await
        .unwrap();
    env_c.state.ws_pool.evict_account(aid_ws_fb);
    env_c.state.ewma.reset_account(aid_ws_fb);
    env_c.state.reload_scheduler_snapshot().await;
    ws_reject_400.store(true, Ordering::SeqCst);
    {
        let mut ws = ws_client
            .websocket(&gw_ws_url)
            .header("User-Agent", CODEX_UA)
            .header("Authorization", format!("Bearer {k_ws_fb}"))
            .send()
            .await
            .unwrap()
            .into_websocket()
            .await
            .unwrap();
        ws.send(WreqWsMsg::text(
            json!({"type": "response.create", "model": "gpt-5.4", "input": "ws hs 400 single log"})
                .to_string(),
        ))
        .await
        .unwrap();
        let mut saw_err = false;
        while let Some(Ok(WreqWsMsg::Text(txt))) = ws.next().await {
            let v: Value = serde_json::from_str(txt.as_str()).unwrap();
            if v["type"] == "error" && v["error"]["code"] == "UPSTREAM_WS_ERROR" {
                saw_err = true;
                break;
            }
        }
        assert!(saw_err);
    }
    env_c.assert_zero_slots(uid_c, kid_ws_fb, &[aid_ws_fb]).await;
    let ws_400_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        env_c.state.batcher.flush_now().await.unwrap();
        let ec: i64 = sqlx::query_scalar("SELECT COUNT(*)::bigint FROM ops_error_logs")
            .fetch_one(&env_c.state.db)
            .await
            .unwrap();
        if ec >= 1 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < ws_400_deadline,
            "CR Minor-2: WS 400 error was not flushed within 5s"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let ws_400_err_cnt: i64 = sqlx::query_scalar("SELECT COUNT(*)::bigint FROM ops_error_logs")
        .fetch_one(&env_c.state.db)
        .await
        .unwrap();
    let (ws_400_rc, ws_400_ec): (i64, i64) = sqlx::query_as(
        "SELECT COALESCE(SUM(request_count), 0)::bigint, COALESCE(SUM(error_count), 0)::bigint FROM usage_rollups_hourly",
    )
    .fetch_one(&env_c.state.db)
    .await
    .unwrap();
    assert_eq!(
        ws_400_err_cnt, 1,
        "CR Minor-2: WS 400 ClientOrPolicyError must record ops_error_logs exactly once"
    );
    let ws_400_row: (i32, String, bool) = sqlx::query_as(
        "SELECT status_code, error_phase, count_in_sla FROM ops_error_logs LIMIT 1",
    )
    .fetch_one(&env_c.state.db)
    .await
    .unwrap();
    assert_eq!(
        ws_400_row,
        (400, "client".to_string(), false),
        "WS 400 ClientOrPolicyError must be recorded as client non-SLA"
    );
    assert_eq!(
        (ws_400_rc, ws_400_ec),
        (0, 0),
        "WS 400 ClientOrPolicyError must NOT pollute usage_rollups_hourly SLA error_count"
    );

    // C3. BE-16: images_edits timeout sets temp_unschedulable on acc1, fails over to acc2 (which uses
    //     dead primary proxy + direct fallback AND maps multipart `model` field via extra.model_mapping!)
    let aid_img_slow = env_c
        .create_account(
            "img-slow-1",
            "apikey",
            json!({"api_key": "sk-img-slow", "base_url": img_slow_url}),
            json!({}),
            1,
            5,
            None,
            &[g_img],
        )
        .await;
    let aid_img_ok = env_c
        .create_account(
            "img-ok-2",
            "apikey",
            json!({"api_key": "sk-img-ok", "base_url": img_ok_url}),
            json!({"model_mapping": {"gpt-image-1": "gpt-image-1-upstream-mapped"}}),
            10,
            5,
            Some(px_dead_direct),
            &[g_img],
        )
        .await;

    let mp_boundary = "test-img-edits-boundary";
    let mp_body = format!(
        "--{mp_boundary}\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\ngpt-image-1\r\n--{mp_boundary}\r\nContent-Disposition: form-data; name=\"prompt\"\r\n\r\nenhance photo\r\n--{mp_boundary}\r\nContent-Disposition: form-data; name=\"image\"; filename=\"a.png\"\r\nContent-Type: image/png\r\n\r\nPNGDATA\r\n--{mp_boundary}--\r\n"
    );
    let (st_img, _, raw_img) = send_req(
        &env_c.app,
        Method::POST,
        "/v1/images/edits",
        &[
            ("user-agent", OPENAI_PY_UA),
            ("authorization", format!("Bearer {k_img}").as_str()),
            ("content-type", format!("multipart/form-data; boundary={mp_boundary}").as_str()),
        ],
        Bytes::from(mp_body),
    )
    .await;
    assert_eq!(
        st_img,
        StatusCode::OK,
        "BE-16: images_edits must cool down slow acc1 and succeed via acc2 fallback: {}",
        String::from_utf8_lossy(&raw_img)
    );
    let slow_reason: Option<String> =
        sqlx::query_scalar("SELECT temp_unschedulable_reason FROM accounts WHERE id = $1")
            .bind(aid_img_slow)
            .fetch_one(&env_c.state.db)
            .await
            .unwrap();
    assert_eq!(
        slow_reason.as_deref(),
        Some("upstream_timeout"),
        "BE-16: images_edits timeout must call set_account_temp_unschedulable"
    );
    let img_reqs = img_ok_mock.recorded_requests().await;
    assert_eq!(img_reqs.len(), 1);
    let rec_body = String::from_utf8_lossy(&img_reqs[0].body);
    assert!(
        rec_body.contains("gpt-image-1-upstream-mapped"),
        "BE-16: images_edits multipart must map model field via acc.map_model, got: {rec_body}"
    );
    assert!(
        rec_body.contains("PNGDATA"),
        "BE-16: images_edits multipart must preserve binary image bytes"
    );

    ws_srv_handle.abort();
    env_c.assert_zero_slots(uid_c, kid_img, &[aid_ws_fb, aid_img_slow, aid_img_ok]).await;
    env_c.shutdown().await;
}

#[tokio::test]
async fn test_phase2_gateway_hardening_slow_reasoning_capacity_shed_headers_and_redaction() {
    let _lock = TEST_MUTEX.lock().await;

    let (oauth_url, oauth_mock) = spawn_mock_upstream(MockAction::JsonOk {
        body: ok_response_json("resp_oauth_hdrs", "gpt-5.4", 20, 10, 0),
        headers: vec![],
        delay_ms: 0,
    })
    .await;
    let env = TestEnv::setup_with_overrides(TestUpstreamOverrides {
        codex_responses_url: Some(format!("{oauth_url}/backend-api/codex/responses")),
        ..Default::default()
    })
    .await;
    {
        let mut s = (**env.state.settings.load()).clone();
        s.scheduler.weighted_enabled = false;
        env.state.settings.store(Arc::new(s));
    }

    // Scenario A: High-reasoning SSE (17s delayed first delta) commits at 15s with `: keepalive\n\n`
    let (slow_url, slow_mock) = spawn_mock_upstream(MockAction::Sse {
        headers: vec![],
        chunks: vec![
            (
                17_000,
                Bytes::from_static(
                    b"event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"deep thought done\"}\n\n",
                ),
            ),
            (
                17_020,
                Bytes::from_static(
                    b"event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_slow_hr\",\"model\":\"gpt-5.4\",\"usage\":{\"input_tokens\":50,\"output_tokens\":20}}}\n\n",
                ),
            ),
        ],
        abort_after_chunks: false,
    })
    .await;
    let (shed_url, _shed_mock) = spawn_mock_upstream(MockAction::Sse {
        headers: vec![],
        chunks: vec![(
            0,
            Bytes::from_static(
                b"event: error\ndata: {\"type\":\"error\",\"error\":{\"code\":\"slow_down\",\"message\":\"shedding\",\"retry_after\":99}}\n\n",
            ),
        )],
        abort_after_chunks: false,
    })
    .await;
    let (backup_url, _backup_mock) = spawn_mock_upstream(MockAction::Sse {
        headers: vec![],
        chunks: ok_sse_chunks("resp_backup_cs", "Backup OK", 10, 10, 0),
        abort_after_chunks: false,
    })
    .await;

    // Grab an unused local port for transport error redaction test
    let dead_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead_port = dead_listener.local_addr().unwrap().port();
    drop(dead_listener);
    let dead_url = format!("http://127.0.0.1:{dead_port}");

    let g_slow = env.create_group("p2-slow-pool", GroupOpts::default()).await;
    let g_shed = env.create_group("p2-shed-pool", GroupOpts::default()).await;
    let g_oauth = env
        .create_group(
            "p2-oauth-pool",
            GroupOpts {
                require_oauth_only: true,
                ..Default::default()
            },
        )
        .await;
    let g_dead = env.create_group("p2-dead-pool", GroupOpts::default()).await;
    let tid = env
        .create_team("P2Team", "p2-team", &[g_slow, g_shed, g_oauth, g_dead])
        .await;
    let uid = env
        .create_user(
            "p2@corp.test",
            tid,
            "active",
            None,
            Some(Decimal::from(100)),
            None,
            10,
            None,
        )
        .await;
    let k_slow = "sk-p2-slow-111111111111111111111";
    let k_shed = "sk-p2-shed-222222222222222222222";
    let k_oauth = "sk-p2-oauth-33333333333333333333";
    let k_dead = "sk-p2-dead-444444444444444444444";
    let kid_slow = env.create_api_key(uid, g_slow, k_slow, "active", None, None, json!([]), json!([])).await;
    let kid_shed = env.create_api_key(uid, g_shed, k_shed, "active", None, None, json!([]), json!([])).await;
    let kid_oauth = env.create_api_key(uid, g_oauth, k_oauth, "active", None, None, json!([]), json!([])).await;
    let kid_dead = env.create_api_key(uid, g_dead, k_dead, "active", None, None, json!([]), json!([])).await;

    let aid_slow = env
        .create_account(
            "p2-slow-acc",
            "apikey",
            json!({"api_key": "sk-s", "base_url": slow_url}),
            json!({}),
            1,
            5,
            None,
            &[g_slow],
        )
        .await;
    let aid_shed1 = env
        .create_account(
            "p2-shed-1",
            "apikey",
            json!({"api_key": "sk-cs1", "base_url": shed_url}),
            json!({}),
            1,
            5,
            None,
            &[g_shed],
        )
        .await;
    let aid_shed2 = env
        .create_account(
            "p2-shed-2",
            "apikey",
            json!({"api_key": "sk-cs2", "base_url": backup_url}),
            json!({}),
            10,
            5,
            None,
            &[g_shed],
        )
        .await;
    let aid_oauth = env
        .create_account(
            "p2-oauth-1",
            "oauth",
            json!({
                "access_token": "tok-p2-hdr",
                "refresh_token": "rt-p2-hdr",
                "chatgpt_account_id": "org-p2-hdr"
            }),
            json!({}),
            1,
            5,
            None,
            &[g_oauth],
        )
        .await;
    let aid_dead = env
        .create_account(
            "p2-dead-1",
            "apikey",
            json!({"api_key": "sk-d", "base_url": dead_url}),
            json!({}),
            1,
            5,
            None,
            &[g_dead],
        )
        .await;

    // Pin sticky for shed test
    {
        let mut conn = env.state.redis.manager();
        let mut h = HeaderMap::new();
        h.insert("session-id", HeaderValue::from_static("p2-shed-sess"));
        let sh = apicloud_openai::transform::derive_session_hash(&h, None).unwrap();
        let _: () = redis::cmd("SET")
            .arg(apicloud_redis::lua::sticky_session_key(g_shed, &sh))
            .arg(aid_shed1.to_string())
            .arg("EX")
            .arg(300)
            .query_async(&mut conn)
            .await
            .unwrap();
    }

    // Run Scenario A (17s) concurrently with Scenarios B/C/D so total wall time is ~17s
    let app_a = env.app.clone();
    let app_b = env.app.clone();
    let app_c = env.app.clone();
    let app_d = env.app.clone();
    let auth_slow = format!("Bearer {k_slow}");
    let auth_shed = format!("Bearer {k_shed}");
    let auth_oauth = format!("Bearer {k_oauth}");
    let auth_dead = format!("Bearer {k_dead}");

    // Post-commit capacity shed mock: same chunk mixes semantic delta + server_is_overloaded
    // (exercises staged_chunks rewriting through SseCapacityShedRewriter!)
    let (post_shed_url, _post_shed_mock) = spawn_mock_upstream(MockAction::Sse {
        headers: vec![],
        chunks: vec![(
            0,
            Bytes::from_static(
                b"event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"Hi\"}\n\nevent: error\ndata: {\"type\":\"error\",\"error\":{\"code\":\"server_is_overloaded\",\"type\":\"overloaded_error\",\"message\":\"busy\",\"retry_after\":77}}\n\n",
            ),
        )],
        abort_after_chunks: false,
    })
    .await;
    // Half-frame slow high-reasoning mock: sends incomplete event at 0ms, completes it at 17s
    // (verifies `: keepalive\n\n` is NOT injected mid-frame!)
    let (half_slow_url, _half_slow_mock) = spawn_mock_upstream(MockAction::Sse {
        headers: vec![],
        chunks: vec![
            (
                0,
                Bytes::from_static(
                    b"event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",",
                ),
            ),
            (
                17_000,
                Bytes::from_static(b"\"delta\":\"half ok\"}\n\n"),
            ),
            (
                17_020,
                Bytes::from_static(
                    b"event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_half_hr\",\"model\":\"gpt-5.4\",\"usage\":{\"input_tokens\":20,\"output_tokens\":10}}}\n\n",
                ),
            ),
        ],
        abort_after_chunks: false,
    })
    .await;
    let g_pshed = env.create_group("p2-pshed-pool", GroupOpts::default()).await;
    let g_hslow = env.create_group("p2-hslow-pool", GroupOpts::default()).await;
    sqlx::query("INSERT INTO team_groups (team_id, group_id) VALUES ($1, $2), ($1, $3)")
        .bind(tid)
        .bind(g_pshed)
        .bind(g_hslow)
        .execute(&env.state.db)
        .await
        .unwrap();
    let k_pshed = "sk-p2-pshed-55555555555555555555";
    let k_hslow = "sk-p2-hslow-66666666666666666666";
    let kid_pshed = env.create_api_key(uid, g_pshed, k_pshed, "active", None, None, json!([]), json!([])).await;
    let kid_hslow = env.create_api_key(uid, g_hslow, k_hslow, "active", None, None, json!([]), json!([])).await;
    let aid_pshed = env
        .create_account(
            "p2-pshed-1",
            "apikey",
            json!({"api_key": "sk-ps", "base_url": post_shed_url}),
            json!({}),
            1,
            5,
            None,
            &[g_pshed],
        )
        .await;
    let aid_hslow = env
        .create_account(
            "p2-hslow-1",
            "apikey",
            json!({"api_key": "sk-hs", "base_url": half_slow_url}),
            json!({}),
            1,
            5,
            None,
            &[g_hslow],
        )
        .await;
    let auth_pshed = format!("Bearer {k_pshed}");
    let auth_hslow = format!("Bearer {k_hslow}");
    let app_b2 = env.app.clone();
    let app_a2 = env.app.clone();

    let hdrs_a = [
        ("user-agent", CODEX_UA),
        ("authorization", auth_slow.as_str()),
        ("content-type", "application/json"),
    ];
    let hdrs_a2 = [
        ("user-agent", CODEX_UA),
        ("authorization", auth_hslow.as_str()),
        ("content-type", "application/json"),
    ];
    let hdrs_b = [
        ("user-agent", CODEX_UA),
        ("authorization", auth_shed.as_str()),
        ("session-id", "p2-shed-sess"),
        ("content-type", "application/json"),
    ];
    let hdrs_b2 = [
        ("user-agent", CODEX_UA),
        ("authorization", auth_pshed.as_str()),
        ("content-type", "application/json"),
    ];
    let hdrs_c = [
        ("user-agent", CODEX_UA),
        ("authorization", auth_oauth.as_str()),
        ("x-codex-routing-hint", "hint-1"),
        ("x-codex-exclude", "exc-1"),
        ("x-codex-exclude-stream-fields", "field-1"),
        ("x-codex-parent-thread-id", "parent-1"),
        ("x-openai-subagent", "sub-1"),
        ("x-openai-memgen-request", "1"),
        ("x-oai-attestation", "att-1"),
    ];
    let hdrs_d = [
        ("user-agent", CODEX_UA),
        ("authorization", auth_dead.as_str()),
    ];

    let (res_a, res_a2, res_b, res_b2, res_c, res_d) = tokio::join!(
        send_req(
            &app_a,
            Method::POST,
            "/v1/responses",
            &hdrs_a,
            Bytes::from(
                json!({
                    "model": "gpt-5.4",
                    "stream": true,
                    "reasoning": {"effort": "ultra"},
                    "input": "think slowly"
                })
                .to_string(),
            ),
        ),
        send_req(
            &app_a2,
            Method::POST,
            "/v1/responses",
            &hdrs_a2,
            Bytes::from(
                json!({
                    "model": "gpt-5.4",
                    "stream": true,
                    "reasoning": {"effort": "ultra"},
                    "input": "half frame slowly"
                })
                .to_string(),
            ),
        ),
        send_req(
            &app_b,
            Method::POST,
            "/v1/responses",
            &hdrs_b,
            Bytes::from(
                json!({"model": "gpt-5.4", "stream": true, "input": "pre shed"}).to_string(),
            ),
        ),
        send_req(
            &app_b2,
            Method::POST,
            "/v1/responses",
            &hdrs_b2,
            Bytes::from(
                json!({"model": "gpt-5.4", "stream": true, "input": "post shed"}).to_string(),
            ),
        ),
        send_json(
            &app_c,
            Method::POST,
            "/v1/responses",
            &hdrs_c,
            Some(json!({"model": "gpt-5.4", "stream": false, "input": "hdr check"})),
        ),
        send_json(
            &app_d,
            Method::POST,
            "/v1/responses",
            &hdrs_d,
            Some(json!({"model": "gpt-5.4", "stream": false, "input": "dead port"})),
        ),
    );

    // Assert Scenario A: progressive commit + keepalive + 200 OK + zero failover + zero cooldown
    assert_eq!(res_a.0, StatusCode::OK);
    let body_a = String::from_utf8_lossy(&res_a.2);
    assert!(
        body_a.contains(": keepalive\n\n"),
        "Slow high-reasoning SSE must emit keepalive frame: {body_a:?}"
    );
    assert!(
        body_a.contains("deep thought done"),
        "Slow high-reasoning SSE must deliver delayed output: {body_a:?}"
    );
    assert_eq!(slow_mock.hit_count(), 1);
    let ov_slow: Option<chrono::DateTime<Utc>> =
        sqlx::query_scalar("SELECT overload_until FROM accounts WHERE id = $1")
            .bind(aid_slow)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert!(ov_slow.is_none());

    // Assert Scenario A2 (CODE P0-3): half-frame SlowReasoningCommit emits `: keepalive\n\n`
    // BEFORE the buffered partial frame (closing the 0-byte silent window) without tearing the frame!
    assert_eq!(res_a2.0, StatusCode::OK);
    let body_a2 = String::from_utf8_lossy(&res_a2.2);
    assert!(
        body_a2.starts_with(": keepalive\n\n"),
        "Half-frame SlowReasoningCommit must emit leading `: keepalive\\n\\n` before unflushed partial frame: {body_a2:?}"
    );
    assert!(
        body_a2.contains(
            "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"half ok\"}\n\n"
        ),
        "Split frame must be emitted intact after keepalive without mid-frame corruption: {body_a2:?}"
    );

    // Assert Scenario B1: pre-output CapacityShed fails over with zero cooldown
    assert_eq!(res_b.0, StatusCode::OK);
    assert!(String::from_utf8_lossy(&res_b.2).contains("Backup OK"));
    let (ov_s1, tu_s1): (Option<chrono::DateTime<Utc>>, Option<chrono::DateTime<Utc>>) =
        sqlx::query_as("SELECT overload_until, temp_unschedulable_until FROM accounts WHERE id = $1")
            .bind(aid_shed1)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert!(ov_s1.is_none() && tu_s1.is_none(), "CapacityShed must not cool down account");

    // Assert Scenario B2: post-commit CapacityShed rewrites frame to server_error & strips retry_after
    assert_eq!(res_b2.0, StatusCode::OK);
    let body_b2 = String::from_utf8_lossy(&res_b2.2);
    assert!(
        body_b2.contains("\"server_error\"")
            && !body_b2.contains("server_is_overloaded")
            && !body_b2.contains("retry_after"),
        "Post-commit CapacityShed SSE must rewrite error and strip retry_after: {body_b2}"
    );
    let ov_ps: Option<chrono::DateTime<Utc>> =
        sqlx::query_scalar("SELECT overload_until FROM accounts WHERE id = $1")
            .bind(aid_pshed)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert!(ov_ps.is_none(), "Post-commit CapacityShed must not set overload_until");

    // Assert Scenario C: HTTP OAuth drops OpenAI-Beta: responses=experimental, sends version + new headers
    assert_eq!(res_c.0, StatusCode::OK, "{:?}", res_c.2);
    let oauth_reqs = oauth_mock.recorded_requests().await;
    assert_eq!(oauth_reqs.len(), 1);
    let hdrs = &oauth_reqs[0].headers;
    let find_hdr = |name: &str| {
        hdrs.iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    };
    assert!(
        find_hdr("openai-beta").is_none(),
        "HTTP OAuth must NOT send OpenAI-Beta: responses=experimental"
    );
    assert_eq!(find_hdr("version"), Some("0.180.0"));
    for (k, expected) in [
        ("x-codex-routing-hint", "hint-1"),
        ("x-codex-exclude", "exc-1"),
        ("x-codex-exclude-stream-fields", "field-1"),
        ("x-codex-parent-thread-id", "parent-1"),
        ("x-openai-subagent", "sub-1"),
        ("x-openai-memgen-request", "1"),
        ("x-oai-attestation", "att-1"),
    ] {
        assert_eq!(
            find_hdr(k),
            Some(expected),
            "HTTP OAuth must forward header {k}"
        );
    }

    // Assert Scenario D: UPSTREAM_TRANSPORT_ERROR redacts raw transport error string
    assert_eq!(res_d.0, StatusCode::SERVICE_UNAVAILABLE);
    env.state.batcher.flush_now().await.unwrap();
    let err_msgs: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT user_safe_message, internal_message, error_category FROM ops_error_logs WHERE account_id = $1 AND status_code = 503 AND count_in_sla = FALSE",
    )
    .bind(aid_dead)
    .fetch_all(&env.state.db)
    .await
    .unwrap();
    assert!(!err_msgs.is_empty(), "Expected UPSTREAM_TRANSPORT_ERROR hop log");
    for (safe_msg, internal_msg, error_category) in err_msgs {
        assert_eq!(
            error_category, "transport_or_stream",
            "UPSTREAM_TRANSPORT_ERROR must classify as transport_or_stream, got {error_category}"
        );
        assert!(
            !safe_msg.contains(&dead_port.to_string())
                && !internal_msg.contains(&dead_port.to_string()),
            "UPSTREAM_TRANSPORT_ERROR must not leak port/raw error: safe={safe_msg:?}, internal={internal_msg:?}"
        );
        assert_eq!(
            internal_msg, "Upstream transport connection failed",
            "UPSTREAM_TRANSPORT_ERROR internal_message must be redacted constant"
        );
    }

    env.assert_zero_slots(uid, kid_slow, &[aid_slow]).await;
    env.assert_zero_slots(uid, kid_hslow, &[aid_hslow]).await;
    env.assert_zero_slots(uid, kid_shed, &[aid_shed1, aid_shed2]).await;
    env.assert_zero_slots(uid, kid_pshed, &[aid_pshed]).await;
    env.assert_zero_slots(uid, kid_oauth, &[aid_oauth]).await;
    env.assert_zero_slots(uid, kid_dead, &[aid_dead]).await;
    env.shutdown().await;
}

#[tokio::test]
async fn test_wave2b_compaction_keepalive_abort_4xx_quota_throttle_and_capacity_shed() {
    let _lock = TEST_MUTEX.lock().await;

    // Mock OAuth endpoints for /v1/models and /v1/alpha/search `version` header verification
    let mut model_entries = Vec::new();
    for i in 1..=6 {
        model_entries.push(json!({
            "slug": format!("gpt-5.{i}"),
            "display_name": format!("GPT 5.{i}"),
            "visibility": "list",
            "supported_in_api": true
        }));
    }
    let (models_up_url, models_up_mock) = spawn_mock_upstream(MockAction::JsonOk {
        body: json!({ "models": model_entries }),
        headers: vec![],
        delay_ms: 0,
    })
    .await;
    let (alpha_up_url, alpha_up_mock) = spawn_mock_upstream(MockAction::JsonOk {
        body: json!({ "results": [{ "title": "wave2b" }] }),
        headers: vec![],
        delay_ms: 0,
    })
    .await;

    let env = TestEnv::setup_with_overrides(TestUpstreamOverrides {
        codex_models_url: Some(format!("{models_up_url}/backend-api/codex/models")),
        codex_alpha_search_url: Some(format!("{alpha_up_url}/backend-api/codex/alpha/search")),
        ..Default::default()
    })
    .await;

    // Configure deterministic tight timeouts:
    // - first_output_timeout_seconds = 10s (non-high-reasoning compaction takes 12s > 10s!)
    // - high_reasoning_first_output_timeout_seconds = 20s (commits at 15s, post-commit timeout at 20s!)
    {
        let mut s = (**env.state.settings.load()).clone();
        s.scheduler.weighted_enabled = false;
        s.codex_client.first_output_timeout_seconds = 10;
        s.codex_client.high_reasoning_first_output_timeout_seconds = 20;
        s.quota_auto_pause.default_threshold_5h = 90.0;
        s.quota_auto_pause.default_threshold_7d = 85.0;
        env.state.settings.store(Arc::new(s));
    }

    // 1. LIVE P0-1: Non-high-reasoning compaction event arrives early, then waits 12s (> 10s first_output_timeout)
    let (compact_url, compact_mock) = spawn_mock_upstream(MockAction::Sse {
        headers: vec![],
        chunks: vec![
            (
                0,
                Bytes::from_static(
                    b"event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_compact_ok\",\"model\":\"gpt-5.4\"}}\n\nevent: response.in_progress\ndata: {\"type\":\"response.in_progress\",\"response\":{\"id\":\"resp_compact_ok\"}}\n\nevent: response.compaction.compacting\ndata: {\"type\":\"response.compaction.compacting\",\"item_id\":\"cmp_1\"}\n\n",
                ),
            ),
            (
                12_000,
                Bytes::from_static(
                    b"event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"compacted ok\"}\n\nevent: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_compact_ok\",\"model\":\"gpt-5.4\",\"usage\":{\"input_tokens\":500,\"output_tokens\":20}}}\n\n",
                ),
            ),
        ],
        abort_after_chunks: false,
    })
    .await;

    // 2. CODE P0-3: Single-line comment `: ping\n` buffered during SlowReasoningCommit must NOT lock keepalive
    let (comment_slow_url, _comment_slow_mock) = spawn_mock_upstream(MockAction::Sse {
        headers: vec![],
        chunks: vec![
            (0, Bytes::from_static(b": ping\n")),
            (
                17_000,
                Bytes::from_static(
                    b"\nevent: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"comment ok\"}\n\nevent: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_comment_ok\",\"model\":\"gpt-5.4\",\"usage\":{\"input_tokens\":40,\"output_tokens\":10}}}\n\n",
                ),
            ),
        ],
        abort_after_chunks: false,
    })
    .await;

    // 3. CODE P0-4: Post-commit SlowReasoningCommit first-output timeout (commits at 15s, times out at 20s)
    let (post_to_url, _post_to_mock) = spawn_mock_upstream(MockAction::Sse {
        headers: vec![],
        chunks: vec![
            (
                0,
                Bytes::from_static(
                    b"event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_post_to\"}}\n\n",
                ),
            ),
            (
                25_000,
                Bytes::from_static(
                    b"event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_post_to\",\"usage\":{\"input_tokens\":10,\"output_tokens\":5}}}\n\n",
                ),
            ),
        ],
        abort_after_chunks: false,
    })
    .await;

    // 4. LIVE P1-2: Post-commit `context_length_exceeded` inside SSE `response.failed` -> 400 non-SLA, zero EWMA, preserve sticky
    let (ctx400_url, _ctx400_mock) = spawn_mock_upstream(MockAction::Sse {
        headers: vec![],
        chunks: vec![
            (
                0,
                Bytes::from_static(
                    b"event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_ctx400\"}}\n\n",
                ),
            ),
            (
                10,
                Bytes::from_static(
                    b"event: response.failed\ndata: {\"type\":\"response.failed\",\"response\":{\"id\":\"resp_ctx400\",\"error\":{\"code\":\"context_length_exceeded\",\"type\":\"invalid_request_error\",\"message\":\"Your input exceeds the context window of this model. Please adjust your input and try again.\"}}}\n\n",
                ),
            ),
        ],
        abort_after_chunks: false,
    })
    .await;

    // 5. CODE P1-4: Small pool where all 2 accounts return CapacityShed -> 503 UPSTREAM_CAPACITY_SHED (no Retry-After)
    let (all_shed_url, _all_shed_mock) = spawn_mock_upstream(MockAction::Raw {
        status: 503,
        headers: vec![
            ("content-type".into(), "application/json".into()),
            ("retry-after".into(), "60".into()),
        ],
        body: Bytes::from_static(
            br#"{"error":{"code":"server_is_overloaded","type":"overloaded_error","message":"busy"}}"#,
        ),
        delay_ms: 0,
    })
    .await;

    // 6. CODE P1-4: Post-commit SSE CapacityShed preserves sticky session
    let (post_shed_sticky_url, _post_shed_sticky_mock) = spawn_mock_upstream(MockAction::Sse {
        headers: vec![],
        chunks: vec![
            (
                0,
                Bytes::from_static(
                    b"event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"partial\"}\n\n",
                ),
            ),
            (
                10,
                Bytes::from_static(
                    b"event: error\ndata: {\"type\":\"error\",\"error\":{\"code\":\"slow_down\",\"message\":\"shed\",\"retry_after\":45}}\n\n",
                ),
            ),
        ],
        abort_after_chunks: false,
    })
    .await;

    // 7. LIVE P1-1: Quota header throttle mock
    let (quota_url, quota_mock) = spawn_mock_upstream(MockAction::JsonOk {
        body: ok_response_json("resp_quota_1", "gpt-5.4", 20, 10, 0),
        headers: vec![
            ("x-codex-primary-used-percent".into(), "12.0".into()),
            ("x-codex-secondary-used-percent".into(), "20.0".into()),
            ("x-codex-primary-reset-after-seconds".into(), "18000".into()),
        ],
        delay_ms: 0,
    })
    .await;

    // 8. CODE P0-4: Real TCP client disconnect exceeding 8 MiB drain cap -> 499 non-SLA, zero EWMA, preserve sticky, settle partial cost
    let big_pad = "x".repeat(256 * 1024);
    let mut big_chunks = vec![(
        0u64,
        Bytes::from_static(
            b"event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_disc499\"}}\n\nevent: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"start-499\"}\n\n",
        ),
    )];
    for i in 0..38 {
        big_chunks.push((
            if i == 0 { 150 } else { 2 },
            Bytes::from(format!(
                "event: response.output_text.delta\ndata: {{\"type\":\"response.output_text.delta\",\"delta\":\"{big_pad}\"}}\n\n"
            )),
        ));
    }
    let (disc_url, _disc_mock) = spawn_mock_upstream(MockAction::Sse {
        headers: vec![],
        chunks: big_chunks,
        abort_after_chunks: false,
    })
    .await;

    let g_cmp = env.create_group("w2b-cmp", GroupOpts::default()).await;
    let g_cmt = env.create_group("w2b-cmt", GroupOpts::default()).await;
    let g_pto = env.create_group("w2b-pto", GroupOpts::default()).await;
    let g_ctx = env.create_group("w2b-ctx", GroupOpts::default()).await;
    let g_shed = env.create_group("w2b-shed", GroupOpts::default()).await;
    let g_pshed = env.create_group("w2b-pshed", GroupOpts::default()).await;
    let g_quota = env.create_group("w2b-quota", GroupOpts::default()).await;
    let g_disc = env.create_group("w2b-disc", GroupOpts::default()).await;
    let g_oauth = env
        .create_group(
            "w2b-oauth",
            GroupOpts {
                require_oauth_only: true,
                allow_alpha_search: true,
                ..Default::default()
            },
        )
        .await;

    let tid = env
        .create_team(
            "Wave2BTeam",
            "wave2b-team",
            &[g_cmp, g_cmt, g_pto, g_ctx, g_shed, g_pshed, g_quota, g_disc, g_oauth],
        )
        .await;
    let uid = env
        .create_user(
            "wave2b@corp.test",
            tid,
            "active",
            None,
            Some(Decimal::from(500)),
            None,
            20,
            None,
        )
        .await;

    let k_cmp = "sk-w2b-cmp-111111111111111111111";
    let k_cmt = "sk-w2b-cmt-222222222222222222222";
    let k_pto = "sk-w2b-pto-333333333333333333333";
    let k_ctx = "sk-w2b-ctx-444444444444444444444";
    let k_shed = "sk-w2b-shed-55555555555555555555";
    let k_pshed = "sk-w2b-pshed-6666666666666666666";
    let k_quota = "sk-w2b-quota-7777777777777777777";
    let k_disc = "sk-w2b-disc-88888888888888888888";
    let k_oauth = "sk-w2b-oauth-9999999999999999999";

    let kid_cmp = env.create_api_key(uid, g_cmp, k_cmp, "active", None, None, json!([]), json!([])).await;
    let kid_cmt = env.create_api_key(uid, g_cmt, k_cmt, "active", None, None, json!([]), json!([])).await;
    let kid_pto = env.create_api_key(uid, g_pto, k_pto, "active", None, None, json!([]), json!([])).await;
    let kid_ctx = env.create_api_key(uid, g_ctx, k_ctx, "active", None, None, json!([]), json!([])).await;
    let kid_shed = env.create_api_key(uid, g_shed, k_shed, "active", None, None, json!([]), json!([])).await;
    let kid_pshed = env.create_api_key(uid, g_pshed, k_pshed, "active", None, None, json!([]), json!([])).await;
    let kid_quota = env.create_api_key(uid, g_quota, k_quota, "active", None, None, json!([]), json!([])).await;
    let kid_disc = env.create_api_key(uid, g_disc, k_disc, "active", None, None, json!([]), json!([])).await;
    let kid_oauth = env.create_api_key(uid, g_oauth, k_oauth, "active", None, None, json!([]), json!([])).await;

    let aid_cmp = env.create_account("w2b-cmp-a", "apikey", json!({"api_key": "sk-1", "base_url": compact_url}), json!({}), 1, 5, None, &[g_cmp]).await;
    let aid_cmt = env.create_account("w2b-cmt-a", "apikey", json!({"api_key": "sk-2", "base_url": comment_slow_url}), json!({}), 1, 5, None, &[g_cmt]).await;
    let aid_pto = env.create_account("w2b-pto-a", "apikey", json!({"api_key": "sk-3", "base_url": post_to_url}), json!({}), 1, 5, None, &[g_pto]).await;
    let aid_ctx = env.create_account("w2b-ctx-a", "apikey", json!({"api_key": "sk-4", "base_url": ctx400_url}), json!({}), 1, 5, None, &[g_ctx]).await;
    let aid_shed1 = env.create_account("w2b-shed-1", "apikey", json!({"api_key": "sk-5a", "base_url": all_shed_url}), json!({}), 1, 5, None, &[g_shed]).await;
    let aid_shed2 = env.create_account("w2b-shed-2", "apikey", json!({"api_key": "sk-5b", "base_url": all_shed_url}), json!({}), 2, 5, None, &[g_shed]).await;
    let aid_pshed = env.create_account("w2b-pshed-a", "apikey", json!({"api_key": "sk-6", "base_url": post_shed_sticky_url}), json!({}), 1, 5, None, &[g_pshed]).await;
    let aid_quota = env.create_account("w2b-quota-a", "apikey", json!({"api_key": "sk-7", "base_url": quota_url}), json!({}), 1, 5, None, &[g_quota]).await;
    let aid_disc = env.create_account("w2b-disc-a", "apikey", json!({"api_key": "sk-8", "base_url": disc_url}), json!({}), 1, 5, None, &[g_disc]).await;
    let aid_oauth = env
        .create_account(
            "w2b-oauth-a",
            "oauth",
            json!({
                "access_token": "tok-w2b-oauth",
                "refresh_token": "rt-w2b-oauth",
                "chatgpt_account_id": "org-w2b-oauth"
            }),
            json!({}),
            1,
            5,
            None,
            &[g_oauth],
        )
        .await;

    // Pre-pin sticky sessions for ctx400, post-shed, and disc499
    let pin_sticky = |state: AppState, gid: i64, sid: &'static str, aid: i64| async move {
        let mut h = HeaderMap::new();
        h.insert("session-id", HeaderValue::from_static(sid));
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
        apicloud_redis::lua::sticky_session_key(gid, &sh)
    };
    let sk_ctx = pin_sticky(env.state.clone(), g_ctx, "w2b-ctx-sess", aid_ctx).await;
    let sk_pshed = pin_sticky(env.state.clone(), g_pshed, "w2b-pshed-sess", aid_pshed).await;
    let sk_disc = pin_sticky(env.state.clone(), g_disc, "w2b-disc-sess", aid_disc).await;

    // Run slow concurrent SSE scenarios (12s compaction, 17s comment keepalive, 20s post-commit timeout)
    // alongside fast fault scenarios in parallel (~20s total wall clock!).
    let auth_cmp = format!("Bearer {k_cmp}");
    let auth_cmt = format!("Bearer {k_cmt}");
    let auth_pto = format!("Bearer {k_pto}");
    let auth_ctx = format!("Bearer {k_ctx}");
    let auth_shed = format!("Bearer {k_shed}");
    let auth_pshed = format!("Bearer {k_pshed}");
    let auth_oauth = format!("Bearer {k_oauth}");

    let hdrs_cmp = [
        ("user-agent", CODEX_UA),
        ("authorization", auth_cmp.as_str()),
        ("content-type", "application/json"),
    ];
    let hdrs_cmt = [
        ("user-agent", CODEX_UA),
        ("authorization", auth_cmt.as_str()),
        ("content-type", "application/json"),
    ];
    let hdrs_pto = [
        ("user-agent", CODEX_UA),
        ("authorization", auth_pto.as_str()),
        ("content-type", "application/json"),
    ];
    let hdrs_ctx = [
        ("user-agent", CODEX_UA),
        ("authorization", auth_ctx.as_str()),
        ("session-id", "w2b-ctx-sess"),
        ("content-type", "application/json"),
    ];
    let hdrs_shed = [
        ("user-agent", CODEX_UA),
        ("authorization", auth_shed.as_str()),
    ];
    let hdrs_pshed = [
        ("user-agent", CODEX_UA),
        ("authorization", auth_pshed.as_str()),
        ("session-id", "w2b-pshed-sess"),
        ("content-type", "application/json"),
    ];
    let hdrs_oauth = [
        ("user-agent", CODEX_UA),
        ("authorization", auth_oauth.as_str()),
    ];

    let (res_cmp, res_cmt, res_pto, res_ctx, res_shed, res_pshed, res_models, res_alpha) = tokio::join!(
        send_req(
            &env.app,
            Method::POST,
            "/v1/responses",
            &hdrs_cmp,
            Bytes::from(
                json!({
                    "model": "gpt-5.4",
                    "stream": true,
                    "reasoning": {"effort": "disabled"},
                    "input": "large compaction"
                })
                .to_string(),
            ),
        ),
        send_req(
            &env.app,
            Method::POST,
            "/v1/responses",
            &hdrs_cmt,
            Bytes::from(
                json!({
                    "model": "gpt-5.4",
                    "stream": true,
                    "reasoning": {"effort": "ultra"},
                    "input": "comment slow"
                })
                .to_string(),
            ),
        ),
        send_req(
            &env.app,
            Method::POST,
            "/v1/responses",
            &hdrs_pto,
            Bytes::from(
                json!({
                    "model": "gpt-5.4",
                    "stream": true,
                    "reasoning": {"effort": "high"},
                    "input": "post commit timeout"
                })
                .to_string(),
            ),
        ),
        send_req(
            &env.app,
            Method::POST,
            "/v1/responses",
            &hdrs_ctx,
            Bytes::from(json!({"model": "gpt-5.4", "stream": true, "input": "too long"}).to_string()),
        ),
        send_json(
            &env.app,
            Method::POST,
            "/v1/responses",
            &hdrs_shed,
            Some(json!({"model": "gpt-5.4", "stream": false, "input": "all shed"})),
        ),
        send_req(
            &env.app,
            Method::POST,
            "/v1/responses",
            &hdrs_pshed,
            Bytes::from(json!({"model": "gpt-5.4", "stream": true, "input": "post shed sticky"}).to_string()),
        ),
        send_req(
            &env.app,
            Method::GET,
            "/v1/models?client_version=0.180.0",
            &hdrs_oauth,
            Bytes::new(),
        ),
        send_json(
            &env.app,
            Method::POST,
            "/v1/alpha/search",
            &hdrs_oauth,
            Some(json!({"query": "codex version header"})),
        ),
    );

    // Verify 1: compaction.compacting 12s (> 10s first_output_timeout) succeeds without timeout/failover
    assert_eq!(res_cmp.0, StatusCode::OK);
    assert!(String::from_utf8_lossy(&res_cmp.2).contains("compacted ok"));
    assert_eq!(compact_mock.hit_count(), 1);
    assert_eq!(env.state.ewma.get(aid_cmp).stream_timeout_10m, 0);

    // Verify 2: single-line comment `: ping\n` buffered in cs_rewriter does NOT lock `: keepalive\n\n`
    assert_eq!(res_cmt.0, StatusCode::OK);
    let body_cmt = String::from_utf8_lossy(&res_cmt.2);
    assert!(
        body_cmt.starts_with(": keepalive\n\n"),
        "Single-line comment in staged_chunks must not block initial keepalive: {body_cmt:?}"
    );
    assert!(body_cmt.contains("comment ok"));

    // Verify 3: post-commit SlowReasoningCommit first-output timeout emits canonical `event: error` + 504 + stream_timeout window
    assert_eq!(res_pto.0, StatusCode::OK);
    let body_pto = String::from_utf8_lossy(&res_pto.2);
    assert!(
        body_pto.contains("event: error\ndata:")
            && body_pto.contains("UPSTREAM_SSE_FIRST_OUTPUT_TIMEOUT"),
        "Post-commit SSE timeout must emit canonical error event frame: {body_pto:?}"
    );
    assert_eq!(env.state.ewma.get(aid_pto).stream_timeout_10m, 1);
    assert_eq!(
        env.state.ewma.get(aid_pto).samples,
        0,
        "Post-commit SSE timeout must use record_stream_timeout, not ewma.record_error"
    );

    // Verify 4: post-commit `context_length_exceeded` -> 400 client non-SLA, zero EWMA, sticky preserved
    assert_eq!(res_ctx.0, StatusCode::OK);
    assert_eq!(env.state.ewma.get(aid_ctx).samples, 0);
    {
        let mut conn = env.state.redis.manager();
        let sticky_val: Option<String> = redis::cmd("GET")
            .arg(&sk_ctx)
            .query_async(&mut conn)
            .await
            .unwrap();
        assert_eq!(
            sticky_val.as_deref(),
            Some(aid_ctx.to_string().as_str()),
            "Post-commit context_length_exceeded must preserve sticky session"
        );
    }

    // Verify 5: all-CapacityShed small pool returns 503 UPSTREAM_CAPACITY_SHED with NO Retry-After header
    assert_eq!(res_shed.0, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(res_shed.2["error"]["code"], "UPSTREAM_CAPACITY_SHED");
    assert!(
        res_shed.1.get(header::RETRY_AFTER).is_none(),
        "UPSTREAM_CAPACITY_SHED must NOT emit Retry-After: {:?}",
        res_shed.1
    );
    assert_eq!(env.state.ewma.get(aid_shed1).samples, 0);
    assert_eq!(env.state.ewma.get(aid_shed2).samples, 0);

    // Verify 6: post-commit CapacityShed preserves sticky session
    assert_eq!(res_pshed.0, StatusCode::OK);
    {
        let mut conn = env.state.redis.manager();
        let sticky_val: Option<String> = redis::cmd("GET")
            .arg(&sk_pshed)
            .query_async(&mut conn)
            .await
            .unwrap();
        assert_eq!(
            sticky_val.as_deref(),
            Some(aid_pshed.to_string().as_str()),
            "Post-commit CapacityShed must preserve sticky session"
        );
    }

    // Verify 8 (part A): `/v1/models` and `/v1/alpha/search` send canonical `version` header
    assert_eq!(res_models.0, StatusCode::OK);
    assert_eq!(res_alpha.0, StatusCode::OK);
    let m_reqs = models_up_mock.recorded_requests().await;
    assert!(!m_reqs.is_empty());
    assert!(
        m_reqs[0]
            .headers
            .iter()
            .any(|(k, v)| k.eq_ignore_ascii_case("version") && v == "0.180.0"),
        "/v1/models OAuth probe must include `version` header: {:?}",
        m_reqs[0].headers
    );
    let a_reqs = alpha_up_mock.recorded_requests().await;
    assert_eq!(a_reqs.len(), 1);
    assert!(
        a_reqs[0]
            .headers
            .iter()
            .any(|(k, v)| k.eq_ignore_ascii_case("version") && v == "0.180.0"),
        "/v1/alpha/search OAuth request must include `version` header: {:?}",
        a_reqs[0].headers
    );

    // Verify 7 (LIVE P1-1): Quota header throttling (first sample writes, duplicate skips, threshold crossing bypasses 5s debounce)
    let auth_quota = format!("Bearer {k_quota}");
    let (st_q1, _, _) = send_json(
        &env.app,
        Method::POST,
        "/v1/responses",
        &[("user-agent", CODEX_UA), ("authorization", auth_quota.as_str())],
        Some(json!({"model": "gpt-5.4", "stream": false, "input": "q1"})),
    )
    .await;
    assert_eq!(st_q1, StatusCode::OK);
    let mut ts1: Option<String> = None;
    for _ in 0..80 {
        let extra: Value = sqlx::query_scalar("SELECT extra FROM accounts WHERE id = $1")
            .bind(aid_quota)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
        if extra["codex_5h_used_percent"].as_f64() == Some(12.0) {
            ts1 = extra["codex_usage_updated_at"].as_str().map(ToString::to_string);
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    let ts1 = ts1.expect("first quota sample must persist");
    env.state.reload_scheduler_snapshot().await;

    // Duplicate sample -> throttled (no DB write)
    let (st_q2, _, _) = send_json(
        &env.app,
        Method::POST,
        "/v1/responses",
        &[("user-agent", CODEX_UA), ("authorization", auth_quota.as_str())],
        Some(json!({"model": "gpt-5.4", "stream": false, "input": "q2"})),
    )
    .await;
    assert_eq!(st_q2, StatusCode::OK);
    // MOCK-LATENCY: allow any accidental spawned quota write task to settle before asserting unchanged updated_at
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    let extra_after_dup: Value = sqlx::query_scalar("SELECT extra FROM accounts WHERE id = $1")
        .bind(aid_quota)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    assert_eq!(
        extra_after_dup["codex_usage_updated_at"].as_str(),
        Some(ts1.as_str()),
        "Unchanged quota header must be throttled and skip DB write"
    );

    // Threshold crossing (12% -> 92% >= 90%) within 5s bypasses debounce immediately!
    quota_mock
        .push(MockAction::JsonOk {
            body: ok_response_json("resp_quota_3", "gpt-5.4", 20, 10, 0),
            headers: vec![
                ("x-codex-primary-used-percent".into(), "92.0".into()),
                ("x-codex-secondary-used-percent".into(), "20.0".into()),
            ],
            delay_ms: 0,
        })
        .await;
    let (st_q3, _, _) = send_json(
        &env.app,
        Method::POST,
        "/v1/responses",
        &[("user-agent", CODEX_UA), ("authorization", auth_quota.as_str())],
        Some(json!({"model": "gpt-5.4", "stream": false, "input": "q3"})),
    )
    .await;
    assert_eq!(st_q3, StatusCode::OK);
    let mut crossed_persisted = false;
    for _ in 0..80 {
        let extra: Value = sqlx::query_scalar("SELECT extra FROM accounts WHERE id = $1")
            .bind(aid_quota)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
        if extra["codex_5h_used_percent"].as_f64() == Some(92.0) {
            crossed_persisted = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert!(
        crossed_persisted,
        "Threshold-crossing quota update must bypass 5s debounce and persist immediately"
    );

    // Verify 8 (part B, CODE P0-4): Client disconnect exceeding 8 MiB drain cap -> 499 non-SLA, zero EWMA, sticky preserved, partial cost settled
    sqlx::query("UPDATE api_keys SET quota_used = 0 WHERE id = $1")
        .bind(kid_disc)
        .execute(&env.state.db)
        .await
        .unwrap();
    {
        let mut tcp = TcpStream::connect(env.server_addr).await.unwrap();
        let body_str = json!({
            "model": "gpt-5.4",
            "stream": true,
            "input": "client disconnect 8mib drain test prompt"
        })
        .to_string();
        let raw_http = format!(
            "POST /v1/responses HTTP/1.1\r\nHost: 127.0.0.1\r\nUser-Agent: {CODEX_UA}\r\nAuthorization: Bearer {k_disc}\r\nSession-Id: w2b-disc-sess\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body_str}",
            body_str.len()
        );
        tcp.write_all(raw_http.as_bytes()).await.unwrap();
        let mut recv_buf = Vec::new();
        let mut tmp = [0u8; 1024];
        let got_first = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let n = tcp.read(&mut tmp).await.unwrap();
                assert!(n > 0);
                recv_buf.extend_from_slice(&tmp[..n]);
                if String::from_utf8_lossy(&recv_buf).contains("start-499") {
                    return true;
                }
            }
        })
        .await
        .unwrap();
        assert!(got_first);
        drop(tcp);
    }
    env.assert_zero_slots(uid, kid_disc, &[aid_disc]).await;
    env.state.batcher.flush_now().await.unwrap();

    assert_eq!(
        env.state.ewma.get(aid_disc).samples,
        0,
        "Client disconnect 499 must NOT penalize account EWMA"
    );
    {
        let mut conn = env.state.redis.manager();
        let sticky_val: Option<String> = redis::cmd("GET")
            .arg(&sk_disc)
            .query_async(&mut conn)
            .await
            .unwrap();
        assert_eq!(
            sticky_val.as_deref(),
            Some(aid_disc.to_string().as_str()),
            "Client disconnect 499 must NOT clear sticky session"
        );
    }
    let disc_key_used: Decimal =
        sqlx::query_scalar("SELECT quota_used FROM api_keys WHERE id = $1")
            .bind(kid_disc)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert!(
        disc_key_used > Decimal::ZERO,
        "Client disconnect 499 must still settle consumed partial cost: {disc_key_used}"
    );

    // Check ops_error_logs rows for pto (504), ctx400 (400 non-SLA), disc499 (499 non-SLA), and all-shed (503 capacity_shed)
    let pto_row: (i32, Option<i32>, String, bool) = sqlx::query_as(
        "SELECT status_code, upstream_status_code, error_category, count_in_sla FROM ops_error_logs WHERE account_id = $1",
    )
    .bind(aid_pto)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(pto_row, (504, Some(200), "timeout".to_string(), true));

    let ctx_row: (i32, Option<i32>, String, String, bool) = sqlx::query_as(
        "SELECT status_code, upstream_status_code, error_phase, error_category, count_in_sla FROM ops_error_logs WHERE account_id = $1",
    )
    .bind(aid_ctx)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(
        ctx_row,
        (
            400,
            Some(200),
            "client".to_string(),
            "context_limit".to_string(),
            false
        )
    );

    let disc_row: (i32, Option<i32>, String, String, bool) = sqlx::query_as(
        "SELECT status_code, upstream_status_code, error_phase, error_category, count_in_sla FROM ops_error_logs WHERE account_id = $1",
    )
    .bind(aid_disc)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(
        disc_row,
        (
            499,
            Some(200),
            "client".to_string(),
            "client_cancelled".to_string(),
            false
        )
    );

    let shed_term_cat: String = sqlx::query_scalar(
        "SELECT error_category FROM ops_error_logs WHERE group_id = $1 AND count_in_sla = TRUE",
    )
    .bind(g_shed)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(shed_term_cat, "capacity_shed");

    env.assert_zero_slots(uid, kid_cmp, &[aid_cmp]).await;
    env.assert_zero_slots(uid, kid_cmt, &[aid_cmt]).await;
    env.assert_zero_slots(uid, kid_pto, &[aid_pto]).await;
    env.assert_zero_slots(uid, kid_ctx, &[aid_ctx]).await;
    env.assert_zero_slots(uid, kid_shed, &[aid_shed1, aid_shed2]).await;
    env.assert_zero_slots(uid, kid_pshed, &[aid_pshed]).await;
    env.assert_zero_slots(uid, kid_quota, &[aid_quota]).await;
    env.assert_zero_slots(uid, kid_oauth, &[aid_oauth]).await;
    env.shutdown().await;
}

#[tokio::test]
async fn test_wave2b_active_sse_sigterm_no_busy_spin_and_pubsub_proxy_evict() {
    let _lock = TEST_MUTEX.lock().await;
    ensure_debug_tracing();

    // Initialize AppState with `spawn_background_tasks = true` to verify real Redis Pub/Sub
    // consumption of `InvalidationEvent::ProxyEvict` and `InvalidationEvent::Scheduler` (`lib.rs`).
    let cfg = Arc::new(test_bootstrap_config());
    let state = init_app_state(cfg.clone(), Arc::new(|_| {}), true)
        .await
        .expect("init_app_state(bg=true) failed");
    {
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

    // --- Part A: Verify Pub/Sub `ProxyEvict` evicts H2 fallback and `Scheduler` invalidates `account_usage_l1` ---
    let cd = apicloud_core::config::TransportCooldownSettings {
        h2_fallback_error_threshold: 1,
        h2_fallback_ttl_seconds: 300,
        ..Default::default()
    };
    state.http_pool.record_proxy_h2_error(99, &cd);
    assert!(
        state.http_pool.proxy_h1_fallback_remaining_secs(99).is_some(),
        "Precondition: proxy 99 must be in H1 fallback"
    );
    state
        .account_usage_l1
        .insert((), Arc::new(std::collections::HashMap::new()));
    assert!(state.account_usage_l1.get(&()).is_some());

    // Publish from a different node_id so local subscriber does not skip self-echo (retry briefly until subscribed)
    let mut proxy_evicted = false;
    let mut usage_invalidated = false;
    for _ in 0..40 {
        if !proxy_evicted {
            let _ = apicloud_redis::cache::publish_invalidation_from(
                &state.redis,
                &apicloud_redis::cache::InvalidationEvent::ProxyEvict { proxy_id: 99 },
                Some("peer-node-wave2b"),
            )
            .await;
        }
        if !usage_invalidated {
            let _ = apicloud_redis::cache::publish_invalidation_from(
                &state.redis,
                &apicloud_redis::cache::InvalidationEvent::Scheduler,
                Some("peer-node-wave2b"),
            )
            .await;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        if state.http_pool.proxy_h1_fallback_remaining_secs(99).is_none() {
            proxy_evicted = true;
        }
        if state.account_usage_l1.get(&()).is_none() {
            usage_invalidated = true;
        }
        if proxy_evicted && usage_invalidated {
            break;
        }
    }
    assert!(
        proxy_evicted,
        "Pub/Sub InvalidationEvent::ProxyEvict must evict http_pool H2 fallback state"
    );
    assert!(
        usage_invalidated,
        "Pub/Sub InvalidationEvent::Scheduler must invalidate account_usage_l1"
    );

    // --- Part B (CODE P0-2): Active SSE (`client_alive == true`) during `shutdown_token.cancel()`
    // must NOT busy-spin or tear down the active stream; it drains cleanly to `response.completed`! ---
    let send_second = Arc::new(Notify::new());
    let second_sent = Arc::new(Notify::new());
    let release_end = Arc::new(Notify::new());
    let (ctrl_url, _ctrl_mock) = spawn_mock_upstream(MockAction::SseControlled {
        first_chunk: Bytes::from_static(
            b"event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_sigterm_ok\"}}\n\nevent: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"before-sigterm\"}\n\n",
        ),
        second_chunk: Bytes::from_static(
            b"event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"after-sigterm\"}\n\nevent: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_sigterm_ok\",\"usage\":{\"input_tokens\":100,\"output_tokens\":25}}}\n\n",
        ),
        send_second: send_second.clone(),
        second_sent: second_sent.clone(),
        release_end: release_end.clone(),
    })
    .await;

    let app = build_router(state.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app_srv = app.clone();
    let srv_handle = tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            app_srv.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await;
    });

    let gid: i64 = sqlx::query_scalar("SELECT id FROM groups LIMIT 1")
        .fetch_one(&state.db)
        .await
        .unwrap();
    let tid: i64 = sqlx::query_scalar(
        "INSERT INTO teams (name, slug, status, join_policy, default_quota_7d, default_concurrency, default_group_id) VALUES ('SigTeam', 'sig-team', 'active', 'open', 100.0, 10, $1) RETURNING id",
    )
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
        "INSERT INTO users (email, username, password_hash, role, status, quota_limit_7d, concurrency_limit) VALUES ('sig@corp.test', 'sig', 'h', 'member', 'active', 100.0, 10) RETURNING id",
    )
    .fetch_one(&state.db)
    .await
    .unwrap();
    sqlx::query("INSERT INTO team_members (team_id, user_id, team_role, join_status) VALUES ($1, $2, 'member', 'active')")
        .bind(tid)
        .bind(uid)
        .execute(&state.db)
        .await
        .unwrap();
    let raw_key = "sk-w2b-sigterm-11111111111111111";
    let kh = hash_api_key(raw_key);
    let _kid: i64 = sqlx::query_scalar(
        "INSERT INTO api_keys (user_id, group_id, name, key_hash, key_prefix, key_last4, status) VALUES ($1, $2, 'sig-k', $3, 'sk-w2b-sig', '1111', 'active') RETURNING id",
    )
    .bind(uid)
    .bind(gid)
    .bind(&kh[..])
    .fetch_one(&state.db)
    .await
    .unwrap();
    let enc = encrypt_secret(
        state.aes_key_ref(),
        &json!({"api_key": "sk-sig", "base_url": ctrl_url}).to_string(),
    )
    .unwrap();
    let aid: i64 = sqlx::query_scalar(
        "INSERT INTO accounts (name, auth_type, status, credentials_encrypted, extra, priority, concurrency, schedulable) VALUES ('sig-acc', 'apikey', 'active', $1, '{}', 1, 5, TRUE) RETURNING id",
    )
    .bind(enc)
    .fetch_one(&state.db)
    .await
    .unwrap();
    sqlx::query("INSERT INTO account_groups (account_id, group_id) VALUES ($1, $2)")
        .bind(aid)
        .bind(gid)
        .execute(&state.db)
        .await
        .unwrap();
    state.reload_scheduler_snapshot().await;

    let mut tcp = TcpStream::connect(addr).await.unwrap();
    let body_str = json!({"model": "gpt-5.4", "stream": true, "input": "active sigterm"}).to_string();
    let raw_http = format!(
        "POST /v1/responses HTTP/1.1\r\nHost: 127.0.0.1\r\nUser-Agent: {CODEX_UA}\r\nAuthorization: Bearer {raw_key}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body_str}",
        body_str.len()
    );
    tcp.write_all(raw_http.as_bytes()).await.unwrap();

    let mut recv_buf = Vec::new();
    let mut tmp = [0u8; 2048];
    let got_first = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let n = tcp.read(&mut tmp).await.unwrap();
            assert!(n > 0);
            recv_buf.extend_from_slice(&tmp[..n]);
            if String::from_utf8_lossy(&recv_buf).contains("before-sigterm") {
                return true;
            }
        }
    })
    .await
    .unwrap();
    assert!(got_first);

    // Cancel shutdown_token while client_alive == true, hold briefly to verify no busy-spin crash/abort, then finish stream
    state.shutdown_token.cancel();
    // MOCK-LATENCY: hold active SSE open after shutdown_token cancel to verify non-busy-spin drain
    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    send_second.notify_one();
    tokio::time::timeout(std::time::Duration::from_secs(5), second_sent.notified())
        .await
        .unwrap();
    release_end.notify_one();

    let got_done = tokio::time::timeout(std::time::Duration::from_secs(5), async {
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
        got_done.contains("after-sigterm") && got_done.contains("resp_sigterm_ok"),
        "Active SSE stream must complete cleanly during graceful shutdown: {got_done:?}"
    );

    state.bg_tasks.close();
    tokio::time::timeout(std::time::Duration::from_secs(5), state.bg_tasks.wait())
        .await
        .unwrap();
    state.batcher.flush_now().await.unwrap();
    let usage_cnt: i64 = sqlx::query_scalar("SELECT COUNT(*)::bigint FROM usage_logs WHERE user_id = $1")
        .bind(uid)
        .fetch_one(&state.db)
        .await
        .unwrap();
    let err_cnt: i64 = sqlx::query_scalar("SELECT COUNT(*)::bigint FROM ops_error_logs WHERE user_id = $1")
        .bind(uid)
        .fetch_one(&state.db)
        .await
        .unwrap();
    assert_eq!(usage_cnt, 1);
    assert_eq!(err_cnt, 0);

    state.batcher.shutdown().await;
    srv_handle.abort();
}

#[tokio::test]
async fn test_wave2_single_hop_ewma_ttft_isolation() {
    let _guard = TEST_MUTEX.lock().await;
    let (up1_base, up1_mock) = spawn_mock_upstream(MockAction::Raw {
        status: 500,
        headers: vec![("content-type".into(), "application/json".into())],
        body: Bytes::from_static(br#"{"error":{"message":"hop1 boom"}}"#),
        delay_ms: 450,
    })
    .await;
    let (up2_base, up2_mock) = spawn_mock_upstream(MockAction::Sse {
        headers: vec![],
        chunks: vec![(
            0,
            Bytes::from_static(
                b"event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_hop2\"}}\n\n\
event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}\n\n\
event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_hop2\",\"model\":\"gpt-5.4\",\"usage\":{\"input_tokens\":5,\"output_tokens\":2}}}\n\n",
            ),
        )],
        abort_after_chunks: false,
    })
    .await;

    let env = TestEnv::setup().await;
    {
        let mut s = (**env.state.settings.load()).clone();
        s.scheduler.weighted_enabled = false;
        env.state.settings.store(Arc::new(s));
    }

    let gid = env.create_group("w2-ttft-pool", GroupOpts::default()).await;
    let tid = env.create_team("W2TtftTeam", "w2-ttft-team", &[gid]).await;
    let uid = env
        .create_user(
            "w2-ttft@corp.test",
            tid,
            "active",
            None,
            Some(Decimal::from(100)),
            None,
            10,
            None,
        )
        .await;
    let raw_key = "sk-w2-ttft-111111111111111111111";
    env.create_api_key(uid, gid, raw_key, "active", None, None, json!([]), json!([]))
        .await;
    let _aid1 = env
        .create_account(
            "w2-ttft-hop1",
            "apikey",
            json!({"api_key": "sk-1", "base_url": up1_base}),
            json!({}),
            1,
            5,
            None,
            &[gid],
        )
        .await;
    let aid2 = env
        .create_account(
            "w2-ttft-hop2",
            "apikey",
            json!({"api_key": "sk-2", "base_url": up2_base}),
            json!({}),
            2,
            5,
            None,
            &[gid],
        )
        .await;
    env.state.reload_scheduler_snapshot().await;

    let req_body = json!({"model": "gpt-5.4", "stream": true, "input": "hi"}).to_string();
    let req = Request::builder()
        .method(Method::POST)
        .uri("/v1/responses")
        .header(header::USER_AGENT, CODEX_UA)
        .header(header::AUTHORIZATION, format!("Bearer {raw_key}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(req_body))
        .unwrap();
    let resp = env.app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let _ = axum::body::to_bytes(resp.into_body(), 64 * 1024).await.unwrap();

    env.state.bg_tasks.close();
    tokio::time::timeout(std::time::Duration::from_secs(5), env.state.bg_tasks.wait())
        .await
        .unwrap();
    env.state.batcher.flush_now().await.unwrap();

    assert_eq!(up1_mock.hits.load(Ordering::SeqCst), 1);
    assert_eq!(up2_mock.hits.load(Ordering::SeqCst), 1);
    let hop2_ewma = env.state.ewma.get(aid2);
    assert!(
        hop2_ewma.ttft_ms > 0.0 && hop2_ewma.ttft_ms < 250.0,
        "Expected Hop 2 EWMA TTFT to reflect single-hop latency (<250ms), not Hop 1's 450ms stall: {}",
        hop2_ewma.ttft_ms
    );

    env.state.batcher.shutdown().await;
}

#[tokio::test]
async fn test_wave2_auto_zstd_415_fallback_safe_headers_and_account_bound_skip() {
    let _guard = TEST_MUTEX.lock().await;
    let (codex_base, codex_mock) = spawn_mock_upstream(MockAction::Raw {
        status: 500,
        headers: vec![],
        body: Bytes::from_static(b"unexpected"),
        delay_ms: 0,
    })
    .await;

    // 1st req: auto-zstd compressed >= 256 KiB -> upstream returns 415
    codex_mock
        .push(MockAction::Raw {
            status: 415,
            headers: vec![("content-type".into(), "application/json".into())],
            body: Bytes::from_static(br#"{"error":{"message":"unsupported media type"}}"#),
            delay_ms: 0,
        })
        .await;
    // 2nd req: uncompressed retry on same account -> 200 with safe + forbidden headers
    codex_mock
        .push(MockAction::JsonOk {
            body: json!({
                "id": "resp_zstd_fb",
                "model": "gpt-5.4",
                "output": [],
                "usage": {"input_tokens": 10, "output_tokens": 2}
            }),
            headers: vec![
                ("x-codex-turn-state".into(), "ts-ok".into()),
                ("x-models-etag".into(), "m-etag".into()),
                ("x-model-etag".into(), "one-etag".into()),
                ("x-reasoning-included".into(), "true".into()),
                ("openai-model".into(), "gpt-5.4".into()),
                ("set-cookie".into(), "session=secret".into()),
                ("x-codex-primary-used-percent".into(), "77".into()),
            ],
            delay_ms: 0,
        })
        .await;
    // 3rd req: account-bound history with unstrippable file_id -> must NOT retry
    codex_mock
        .push(MockAction::Raw {
            status: 400,
            headers: vec![("content-type".into(), "application/json".into())],
            body: Bytes::from_static(
                br#"{"error":{"code":"invalid_encrypted_content","message":"cannot verify account-bound history"}}"#,
            ),
            delay_ms: 0,
        })
        .await;

    let env = TestEnv::setup_with_overrides(TestUpstreamOverrides {
        codex_responses_url: Some(format!("{codex_base}/backend-api/codex/responses")),
        ..Default::default()
    })
    .await;
    {
        let mut s = (**env.state.settings.load()).clone();
        s.scheduler.weighted_enabled = false;
        env.state.settings.store(Arc::new(s));
    }

    let gid = env
        .create_group(
            "w2-zstd-pool",
            GroupOpts {
                require_oauth_only: true,
                ..Default::default()
            },
        )
        .await;
    let tid = env.create_team("W2ZstdTeam", "w2-zstd-team", &[gid]).await;
    let uid = env
        .create_user(
            "w2-zstd@corp.test",
            tid,
            "active",
            None,
            Some(Decimal::from(100)),
            None,
            10,
            None,
        )
        .await;
    let raw_key = "sk-w2-zstd-111111111111111111111";
    env.create_api_key(uid, gid, raw_key, "active", None, None, json!([]), json!([]))
        .await;
    // No codex_request_compression key in extra -> exercises auto-zstd >= 256 KiB
    env.create_account(
        "w2-zstd-oauth",
        "oauth",
        json!({
            "access_token": "tok-zstd-1",
            "refresh_token": "rt-zstd-1",
            "chatgpt_account_id": "org-zstd"
        }),
        json!({}),
        1,
        5,
        None,
        &[gid],
    )
    .await;
    env.state.reload_scheduler_snapshot().await;

    let big_input = "a".repeat(270 * 1024);
    let req_body = json!({"model": "gpt-5.4", "stream": false, "input": big_input}).to_string();
    let req = Request::builder()
        .method(Method::POST)
        .uri("/v1/responses")
        .header(header::USER_AGENT, CODEX_UA)
        .header(header::AUTHORIZATION, format!("Bearer {raw_key}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(req_body))
        .unwrap();
    let resp = env.app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let rh = resp.headers();
    assert_eq!(rh.get("x-codex-turn-state").and_then(|v| v.to_str().ok()), Some("ts-ok"));
    assert_eq!(rh.get("x-models-etag").and_then(|v| v.to_str().ok()), Some("m-etag"));
    assert_eq!(rh.get("x-model-etag").and_then(|v| v.to_str().ok()), Some("one-etag"));
    assert_eq!(rh.get("x-reasoning-included").and_then(|v| v.to_str().ok()), Some("true"));
    assert_eq!(rh.get("openai-model").and_then(|v| v.to_str().ok()), Some("gpt-5.4"));
    assert!(rh.get("set-cookie").is_none());
    assert!(rh.get("x-codex-primary-used-percent").is_none());

    {
        let rec = codex_mock.recorded.lock().await;
        assert_eq!(rec.len(), 2, "Expected 1 zstd attempt + 1 uncompressed fallback");
        assert_eq!(rec[0].header("content-encoding"), Some("zstd"));
        assert_eq!(rec[1].header("content-encoding"), None);
    }

    // Account-bound history with unstrippable file_id must NOT retry
    let ab_body = json!({
        "model": "gpt-5.4",
        "stream": false,
        "input": [
            {"type": "reasoning", "id": "rs_1", "encrypted_content": "enc"},
            {"type": "input_file", "file_id": "file_123"}
        ]
    })
    .to_string();
    let req2 = Request::builder()
        .method(Method::POST)
        .uri("/v1/responses")
        .header(header::USER_AGENT, CODEX_UA)
        .header(header::AUTHORIZATION, format!("Bearer {raw_key}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(ab_body))
        .unwrap();
    let resp2 = env.app.clone().oneshot(req2).await.unwrap();
    assert_eq!(resp2.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        codex_mock.hits.load(Ordering::SeqCst),
        3,
        "Unstrippable account-bound history must not trigger retry"
    );

    env.state.batcher.shutdown().await;
}

#[tokio::test]
async fn test_wave2_post_complete_tail_drain_and_3s_client_disconnect_drain() {
    let _guard = TEST_MUTEX.lock().await;
    let send_second_a = Arc::new(Notify::new());
    let second_sent_a = Arc::new(Notify::new());
    let release_end_a = Arc::new(Notify::new());
    let (up_a_base, _up_a_mock) = spawn_mock_upstream(MockAction::SseControlled {
        first_chunk: Bytes::from_static(
            b"event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_tail_ok\",\"model\":\"gpt-5.4\",\"usage\":{\"input_tokens\":4,\"output_tokens\":2}}}\n\n",
        ),
        second_chunk: Bytes::from_static(b"data: [DONE]\n\n"),
        send_second: send_second_a.clone(),
        second_sent: second_sent_a.clone(),
        release_end: release_end_a.clone(),
    })
    .await;

    let client_dropped = Arc::new(Notify::new());
    let client_dropped_srv = client_dropped.clone();
    let release_end_b = Arc::new(Notify::new());
    let release_end_b_srv = release_end_b.clone();
    let b_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let b_addr = b_listener.local_addr().unwrap();
    let up_b_base = format!("http://{b_addr}");
    let b_app = Router::new().route(
        "/v1/responses",
        any(move || {
            let dropped = client_dropped_srv.clone();
            let release = release_end_b_srv.clone();
            async move {
                let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(8);
                tokio::spawn(async move {
                    let _ = tx
                        .send(Ok(Bytes::from_static(
                            b"event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}\n\n",
                        )))
                        .await;
                    dropped.notified().await;
                    // First post-drop chunk makes Axum hit EPIPE/Reset and drop `rx`.
                    let _ = tx
                        .send(Ok(Bytes::from_static(
                            b"event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"!\"}\n\n",
                        )))
                        .await;
                    // MOCK-LATENCY: brief gap so Axum drops `rx` before next send detects disconnect.
                    tokio::time::sleep(std::time::Duration::from_millis(80)).await;
                    // Second post-drop chunk causes `tx.send().is_err()`, arming 3s drain deadline.
                    let _ = tx
                        .send(Ok(Bytes::from_static(
                            b"event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"?\"}\n\n",
                        )))
                        .await;
                    // Upstream stays silently open until test finishes verifying 3s drain timeout.
                    release.notified().await;
                });
                (
                    [(header::CONTENT_TYPE, "text/event-stream")],
                    Body::from_stream(tokio_stream::wrappers::ReceiverStream::new(rx)),
                )
                    .into_response()
            }
        }),
    );
    let b_srv_handle = tokio::spawn(async move {
        let _ = axum::serve(b_listener, b_app).await;
    });

    let env = TestEnv::setup().await;
    {
        let mut s = (**env.state.settings.load()).clone();
        s.scheduler.weighted_enabled = false;
        env.state.settings.store(Arc::new(s));
    }

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app_for_srv = env.app.clone();
    let srv_handle = tokio::spawn(async move {
        let make_svc = app_for_srv.into_make_service_with_connect_info::<SocketAddr>();
        let _ = axum::serve(listener, make_svc).await;
    });

    let gid_a = env.create_group("w2-drain-a", GroupOpts::default()).await;
    let gid_b = env.create_group("w2-drain-b", GroupOpts::default()).await;
    let tid = env
        .create_team("W2DrainTeam", "w2-drain-team", &[gid_a, gid_b])
        .await;
    let uid = env
        .create_user(
            "w2-drain@corp.test",
            tid,
            "active",
            None,
            Some(Decimal::from(100)),
            None,
            10,
            None,
        )
        .await;
    let key_a = "sk-w2-draina-1111111111111111111";
    let key_b = "sk-w2-drainb-1111111111111111111";
    env.create_api_key(uid, gid_a, key_a, "active", None, None, json!([]), json!([]))
        .await;
    env.create_api_key(uid, gid_b, key_b, "active", None, None, json!([]), json!([]))
        .await;
    env.create_account(
        "w2-drain-acc-a",
        "apikey",
        json!({"api_key": "sk-a", "base_url": up_a_base}),
        json!({}),
        1,
        5,
        None,
        &[gid_a],
    )
    .await;
    env.create_account(
        "w2-drain-acc-b",
        "apikey",
        json!({"api_key": "sk-b", "base_url": up_b_base}),
        json!({}),
        1,
        5,
        None,
        &[gid_b],
    )
    .await;
    env.state.reload_scheduler_snapshot().await;

    // Part A: post-complete 100ms tail drain finishes well before upstream closes
    let t_a = std::time::Instant::now();
    let req_a = Request::builder()
        .method(Method::POST)
        .uri("/v1/responses")
        .header(header::USER_AGENT, CODEX_UA)
        .header(header::AUTHORIZATION, format!("Bearer {key_a}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({"model": "gpt-5.4", "stream": true, "input": "tail"}).to_string(),
        ))
        .unwrap();
    let resp_a = env.app.clone().oneshot(req_a).await.unwrap();
    assert_eq!(resp_a.status(), StatusCode::OK);
    let body_a = axum::body::to_bytes(resp_a.into_body(), 64 * 1024).await.unwrap();
    assert!(String::from_utf8_lossy(&body_a).contains("resp_tail_ok"));
    assert!(
        t_a.elapsed() < std::time::Duration::from_millis(1200),
        "Expected post-complete tail drain to finish promptly (~100ms), took {:?}",
        t_a.elapsed()
    );
    send_second_a.notify_one();
    release_end_a.notify_one();

    // Part B: 499 client disconnect stops draining after 3s (not 15s)
    let mut tcp = TcpStream::connect(addr).await.unwrap();
    let body_b = json!({"model": "gpt-5.4", "stream": true, "input": "disconnect"}).to_string();
    let raw_http = format!(
        "POST /v1/responses HTTP/1.1\r\nHost: 127.0.0.1\r\nUser-Agent: {CODEX_UA}\r\nAuthorization: Bearer {key_b}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body_b}",
        body_b.len()
    );
    tcp.write_all(raw_http.as_bytes()).await.unwrap();
    let mut recv_buf = Vec::new();
    let mut tmp = [0u8; 1024];
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let n = tcp.read(&mut tmp).await.unwrap();
            assert!(n > 0);
            recv_buf.extend_from_slice(&tmp[..n]);
            if String::from_utf8_lossy(&recv_buf).contains("\"delta\":\"hi\"") {
                break;
            }
        }
    })
    .await
    .unwrap();
    let t_b = std::time::Instant::now();
    drop(tcp);
    // Notify immediately; background drain reads until client-side BrokenPipe/EOF or 3s deadline.
    client_dropped.notify_one();

    env.state.bg_tasks.close();
    tokio::time::timeout(std::time::Duration::from_secs(6), env.state.bg_tasks.wait())
        .await
        .expect("499 disconnect drain must stop after 3s timeout, not 15s");
    let drain_elapsed = t_b.elapsed();
    assert!(
        drain_elapsed < std::time::Duration::from_millis(5000),
        "Expected ~3s disconnect drain, took {drain_elapsed:?}"
    );
    release_end_b.notify_one();

    env.state.batcher.shutdown().await;
    srv_handle.abort();
    b_srv_handle.abort();
}

#[tokio::test]
async fn test_wave2_hop2_slow_reasoning_commit_continues_after_timeout() {
    let _guard = TEST_MUTEX.lock().await;
    // Hop 1 stalls 6s before headers so default 5s first_output_timeout trips failover (`first_output_timeout_switches = 1`).
    let (up1_base, up1_mock) = spawn_mock_upstream(MockAction::Raw {
        status: 500,
        headers: vec![("content-type".into(), "application/json".into())],
        body: Bytes::from_static(br#"{"error":{"message":"hop1 slow"}}"#),
        delay_ms: 6000,
    })
    .await;
    // Hop 2 returns 200 SSE + `response.created` immediately, then holds 6s (> 5s stage_budget!)
    // before emitting semantic delta + `response.completed`.
    // Without the post-commit 120s budget for `is_slow_reasoning_commit`, Hop 2 would immediately
    // abort with `FirstOutputTimeout` upon entering the post-commit loop.
    let (up2_base, up2_mock) = spawn_mock_upstream(MockAction::Sse {
        headers: vec![],
        chunks: vec![
            (
                0,
                Bytes::from_static(
                    b"event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_hop2_keepalive\"}}\n\n",
                ),
            ),
            (
                6000,
                Bytes::from_static(
                    b"event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"survived\"}\n\n\
event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_hop2_keepalive\",\"model\":\"gpt-5.4\",\"usage\":{\"input_tokens\":6,\"output_tokens\":2}}}\n\n",
                ),
            ),
        ],
        abort_after_chunks: false,
    })
    .await;

    let env = TestEnv::setup().await;
    {
        let mut s = (**env.state.settings.load()).clone();
        s.scheduler.weighted_enabled = false;
        s.codex_client.first_output_timeout_seconds = 5;
        env.state.settings.store(Arc::new(s));
    }

    let gid = env.create_group("w2-hop2-kc-pool", GroupOpts::default()).await;
    let tid = env.create_team("W2Hop2KcTeam", "w2-hop2-kc-team", &[gid]).await;
    let uid = env
        .create_user(
            "w2-hop2-kc@corp.test",
            tid,
            "active",
            None,
            Some(Decimal::from(100)),
            None,
            10,
            None,
        )
        .await;
    let raw_key = "sk-w2-hop2kc-1111111111111111111";
    env.create_api_key(uid, gid, raw_key, "active", None, None, json!([]), json!([]))
        .await;
    let _aid1 = env
        .create_account(
            "w2-hop2-kc-acc1",
            "apikey",
            json!({"api_key": "sk-1", "base_url": up1_base}),
            json!({}),
            1,
            5,
            None,
            &[gid],
        )
        .await;
    let aid2 = env
        .create_account(
            "w2-hop2-kc-acc2",
            "apikey",
            json!({"api_key": "sk-2", "base_url": up2_base}),
            json!({}),
            2,
            5,
            None,
            &[gid],
        )
        .await;
    env.state.reload_scheduler_snapshot().await;

    let req = Request::builder()
        .method(Method::POST)
        .uri("/v1/responses")
        .header(header::USER_AGENT, CODEX_UA)
        .header(header::AUTHORIZATION, format!("Bearer {raw_key}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({"model": "gpt-5.4", "stream": true, "input": "hop2 keepalive"}).to_string(),
        ))
        .unwrap();
    let resp = env.app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = axum::body::to_bytes(resp.into_body(), 64 * 1024).await.unwrap();
    let body_str = String::from_utf8_lossy(&body);
    assert!(
        body_str.contains("\"delta\":\"survived\"") && body_str.contains("response.completed"),
        "Expected Hop 2 SlowReasoningCommit to survive past 5s and complete cleanly: {body_str:?}"
    );
    assert!(
        !body_str.contains("UPSTREAM_SSE_FIRST_OUTPUT_TIMEOUT"),
        "Must NOT abort with FirstOutputTimeout after Hop 2 commit: {body_str:?}"
    );

    env.state.bg_tasks.close();
    tokio::time::timeout(std::time::Duration::from_secs(5), env.state.bg_tasks.wait())
        .await
        .unwrap();
    env.state.batcher.flush_now().await.unwrap();

    assert_eq!(up1_mock.hits.load(Ordering::SeqCst), 1);
    assert_eq!(up2_mock.hits.load(Ordering::SeqCst), 1);
    assert_eq!(
        env.state.ewma.get(aid2).stream_timeout_10m,
        0,
        "Hop 2 must NOT be penalized with stream timeout after SlowReasoningCommit success"
    );
    let usage_cnt: i64 =
        sqlx::query_scalar("SELECT COUNT(*)::bigint FROM usage_logs WHERE user_id = $1")
            .bind(uid)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(usage_cnt, 1);

    env.state.batcher.shutdown().await;
}

// =============================================================================
// Shift-Left v3 E2E Regression Suite:
// - Real `account-bound history` prefix across HTTP 400 / SSE / NonStream-SSE
//   (strippable compaction retry + unstrippable file_id -> 400 non-SLA, zero EWMA)
// - JSON 403 policy rejections (cyber_policy / content_policy_violation / model_not_found)
//   -> zero failover, zero cooldown, zero EWMA, non-SLA, exact ContentPolicy/ModelUnsupported
// - Auto-Zstd 400 "failed to decompress" fallback & compact skip
// - `codex-computer-use` & `codex_sdk_py` full HTTP ingress allowlist
// - SSE `safety_buffering` metadata event commits 200 + keepalive past 5s timeout
// - PostCompleteDrain trailing RST/error after `response.completed` stays 200 + usage_logs
// - PostCompleteDrain split single-`\n` frame gets padded `\n\n` on finish()
// =============================================================================
#[tokio::test]
async fn test_v3_account_bound_history_three_channels_and_json_403_policy_e2e() {
    let _lock = TEST_MUTEX.lock().await;
    let (codex_base, codex_mock) = spawn_mock_upstream(MockAction::Raw {
        status: 500,
        headers: vec![],
        body: Bytes::from_static(b"unexpected"),
        delay_ms: 0,
    })
    .await;
    let (models_base, models_mock) = spawn_mock_upstream(MockAction::Raw {
        status: 200,
        headers: vec![("content-type".into(), "application/json".into())],
        body: Bytes::from_static(
            br#"{"models":[{"slug":"gpt-5.4","display_name":"GPT-5.4","visibility":"list","description":"ok","context_window":128000,"input_modalities":["text"],"output_modalities":["text"],"supported_reasoning_levels":[{"effort":"medium","description":"m"}],"default_reasoning_level":"medium"}]}"#,
        ),
        delay_ms: 0,
    })
    .await;
    let _ = models_mock;

    let env = TestEnv::setup_with_overrides(TestUpstreamOverrides {
        codex_responses_url: Some(format!("{codex_base}/backend-api/codex/responses")),
        codex_models_url: Some(format!("{models_base}/backend-api/codex/models")),
        ..Default::default()
    })
    .await;
    {
        let mut s = (**env.state.settings.load()).clone();
        s.scheduler.weighted_enabled = false;
        env.state.settings.store(Arc::new(s));
    }

    let gid = env
        .create_group(
            "v3-e2e-pool",
            GroupOpts {
                require_oauth_only: true,
                ..Default::default()
            },
        )
        .await;
    let tid = env.create_team("V3E2ETeam", "v3-e2e-team", &[gid]).await;
    let uid = env
        .create_user(
            "v3-e2e@corp.test",
            tid,
            "active",
            None,
            Some(Decimal::from(100)),
            None,
            20,
            None,
        )
        .await;
    let raw_key = "sk-v3-e2e-1111111111111111111111";
    env.create_api_key(uid, gid, raw_key, "active", None, None, json!([]), json!([]))
        .await;
    let aid1 = env
        .create_account(
            "v3-acc-1",
            "oauth",
            json!({"access_token": "tok-v3-1", "refresh_token": "rt-v3-1", "chatgpt_account_id": "org-v3"}),
            json!({}),
            1,
            10,
            None,
            &[gid],
        )
        .await;
    let aid2 = env
        .create_account(
            "v3-acc-2",
            "oauth",
            json!({"access_token": "tok-v3-2", "refresh_token": "rt-v3-2", "chatgpt_account_id": "org-v3"}),
            json!({}),
            2,
            10,
            None,
            &[gid],
        )
        .await;
    env.state.reload_scheduler_snapshot().await;

    let real_acct_bound_msg =
        "This request contains account-bound history or file references from another account.";

    // 1. SSE real `account-bound history` with unstrippable file_id -> 400 non-SLA, zero EWMA, no failover
    codex_mock
        .push(MockAction::Raw {
            status: 200,
            headers: vec![("content-type".into(), "text/event-stream".into())],
            body: Bytes::from(format!(
                "event: response.failed\ndata: {{\"type\":\"response.failed\",\"response\":{{\"error\":{{\"code\":\"invalid_request_error\",\"message\":\"{real_acct_bound_msg}\"}}}}}}\n\n"
            )),
            delay_ms: 0,
        })
        .await;
    let sse_unstrip_req = Request::builder()
        .method(Method::POST)
        .uri("/v1/responses")
        .header(header::USER_AGENT, "codex-computer-use/0.180.0")
        .header("originator", "codex-computer-use")
        .header(header::AUTHORIZATION, format!("Bearer {raw_key}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({
                "model": "gpt-5.4",
                "stream": true,
                "input": [{
                    "type": "message",
                    "role": "user",
                    "content": [{"type": "input_file", "file_id": "file_abc123"}]
                }]
            })
            .to_string(),
        ))
        .unwrap();
    let sse_resp = env.app.clone().oneshot(sse_unstrip_req).await.unwrap();
    assert_eq!(sse_resp.status(), StatusCode::OK);
    let sse_body = axum::body::to_bytes(sse_resp.into_body(), 64 * 1024).await.unwrap();
    assert!(String::from_utf8_lossy(&sse_body).contains("account-bound history"));

    // 2. NonStream-SSE real `account-bound history` with unstrippable file_id -> 400 INVALID_REQUEST_ERROR (not 502)
    codex_mock
        .push(MockAction::Raw {
            status: 200,
            headers: vec![("content-type".into(), "text/event-stream".into())],
            body: Bytes::from(format!(
                "event: response.failed\ndata: {{\"type\":\"response.failed\",\"response\":{{\"error\":{{\"code\":\"invalid_request_error\",\"message\":\"{real_acct_bound_msg}\"}}}}}}\n\n"
            )),
            delay_ms: 0,
        })
        .await;
    let ns_unstrip_req = Request::builder()
        .method(Method::POST)
        .uri("/v1/responses")
        .header(header::USER_AGENT, "codex_sdk_py/0.1.0")
        .header("originator", "codex_sdk_py")
        .header(header::AUTHORIZATION, format!("Bearer {raw_key}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({
                "model": "gpt-5.4",
                "stream": false,
                "input": [{
                    "type": "message",
                    "role": "user",
                    "content": [{"type": "input_file", "file_id": "file_ns_1"}]
                }]
            })
            .to_string(),
        ))
        .unwrap();
    let ns_resp = env.app.clone().oneshot(ns_unstrip_req).await.unwrap();
    assert_eq!(ns_resp.status(), StatusCode::BAD_REQUEST);
    let ns_json: Value =
        serde_json::from_slice(&axum::body::to_bytes(ns_resp.into_body(), 64 * 1024).await.unwrap())
            .unwrap();
    assert_eq!(ns_json["error"]["code"], "INVALID_REQUEST_ERROR");

    // 3. HTTP 403 `cyber_policy` -> 403 ContentPolicy, non-SLA, zero cooldown, zero failover to aid2
    let hits_before_403 = codex_mock.hits.load(Ordering::SeqCst);
    codex_mock
        .push(MockAction::Raw {
            status: 403,
            headers: vec![("content-type".into(), "application/json".into())],
            body: Bytes::from_static(
                br#"{"error":{"code":"cyber_policy","message":"blocked by cyber safety policy"}}"#,
            ),
            delay_ms: 0,
        })
        .await;
    let p403_req = Request::builder()
        .method(Method::POST)
        .uri("/v1/responses")
        .header(header::USER_AGENT, CODEX_UA)
        .header(header::AUTHORIZATION, format!("Bearer {raw_key}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({"model": "gpt-5.4", "stream": false, "input": "policy test"}).to_string(),
        ))
        .unwrap();
    let p403_resp = env.app.clone().oneshot(p403_req).await.unwrap();
    assert_eq!(p403_resp.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        codex_mock.hits.load(Ordering::SeqCst) - hits_before_403,
        1,
        "HTTP 403 cyber_policy must NOT fail over to aid2"
    );

    // 4. Auto-Zstd HTTP 400 "failed to decompress" fallback retries uncompressed & succeeds
    codex_mock
        .push(MockAction::Raw {
            status: 400,
            headers: vec![("content-type".into(), "application/json".into())],
            body: Bytes::from_static(br#"{"error":{"message":"failed to decompress zstd body"}}"#),
            delay_ms: 0,
        })
        .await;
    codex_mock
        .push(MockAction::Raw {
            status: 200,
            headers: vec![("content-type".into(), "application/json".into())],
            body: Bytes::from_static(
                br#"{"id":"resp_zstd_400_ok","model":"gpt-5.4","usage":{"input_tokens":10,"output_tokens":5}}"#,
            ),
            delay_ms: 0,
        })
        .await;
    let big_input = "z".repeat(270 * 1024);
    let zstd_req = Request::builder()
        .method(Method::POST)
        .uri("/v1/responses")
        .header(header::USER_AGENT, CODEX_UA)
        .header(header::AUTHORIZATION, format!("Bearer {raw_key}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({"model": "gpt-5.4", "stream": false, "input": big_input}).to_string(),
        ))
        .unwrap();
    let zstd_resp = env.app.clone().oneshot(zstd_req).await.unwrap();
    assert_eq!(zstd_resp.status(), StatusCode::OK);

    // 5. /v1/models emits `x-models-etag` matching `etag`
    let models_req = Request::builder()
        .method(Method::GET)
        .uri("/v1/models")
        .header(header::USER_AGENT, CODEX_UA)
        .header(header::AUTHORIZATION, format!("Bearer {raw_key}"))
        .body(Body::empty())
        .unwrap();
    let models_resp = env.app.clone().oneshot(models_req).await.unwrap();
    assert_eq!(models_resp.status(), StatusCode::OK);
    let etag_hdr = models_resp.headers().get(header::ETAG).cloned();
    let models_etag_hdr = models_resp.headers().get("x-models-etag").cloned();
    assert!(etag_hdr.is_some());
    assert_eq!(etag_hdr, models_etag_hdr, "/v1/models must emit matching x-models-etag");

    // 6. Strippable real `account-bound history` compaction item retries & succeeds on HTTP 400
    let before_http_strip = codex_mock.recorded_requests().await.len();
    codex_mock
        .push(MockAction::Raw {
            status: 400,
            headers: vec![("content-type".into(), "application/json".into())],
            body: Bytes::from(format!(
                r#"{{"error":{{"code":"invalid_request_error","message":"{real_acct_bound_msg}"}}}}"#
            )),
            delay_ms: 0,
        })
        .await;
    codex_mock
        .push(MockAction::Raw {
            status: 200,
            headers: vec![("content-type".into(), "application/json".into())],
            body: Bytes::from_static(
                br#"{"id":"resp_strip_http_ok","model":"gpt-5.4","usage":{"input_tokens":8,"output_tokens":3}}"#,
            ),
            delay_ms: 0,
        })
        .await;
    let http_strip_resp = env
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/responses")
                .header(header::USER_AGENT, CODEX_UA)
                .header(header::AUTHORIZATION, format!("Bearer {raw_key}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gpt-5.4",
                        "stream": false,
                        "input": [
                            {"type": "compaction", "id": "cmp_1", "encrypted_content": "enc_blob"},
                            {"type": "message", "role": "user", "content": "continue"}
                        ]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(http_strip_resp.status(), StatusCode::OK);
    {
        let reqs = codex_mock.recorded_requests().await;
        let retry_body = String::from_utf8_lossy(&reqs[before_http_strip + 1].body);
        assert!(
            !retry_body.contains("enc_blob") && !retry_body.contains("resp_prev_old"),
            "HTTP retry body must strip compaction encrypted_content and previous_response_id: {retry_body}"
        );
    }

    // 7. Strippable real `account-bound history` compaction item retries & succeeds on SSE staging
    codex_mock
        .push(MockAction::Raw {
            status: 200,
            headers: vec![("content-type".into(), "text/event-stream".into())],
            body: Bytes::from(format!(
                "event: response.failed\ndata: {{\"type\":\"response.failed\",\"response\":{{\"error\":{{\"code\":\"invalid_request_error\",\"message\":\"{real_acct_bound_msg}\"}}}}}}\n\n"
            )),
            delay_ms: 0,
        })
        .await;
    codex_mock
        .push(MockAction::Raw {
            status: 200,
            headers: vec![("content-type".into(), "text/event-stream".into())],
            body: Bytes::from_static(
                b"event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"sse-healed\"}\n\nevent: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_strip_sse_ok\",\"model\":\"gpt-5.4\",\"usage\":{\"input_tokens\":8,\"output_tokens\":3}}}\n\n",
            ),
            delay_ms: 0,
        })
        .await;
    let sse_strip_resp = env
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/responses")
                .header(header::USER_AGENT, CODEX_UA)
                .header(header::AUTHORIZATION, format!("Bearer {raw_key}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gpt-5.4",
                        "stream": true,
                        "input": [
                            {"type": "context_compaction", "id": "cmp_2", "encrypted_content": "enc_sse"},
                            {"type": "message", "role": "user", "content": "continue"}
                        ]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sse_strip_resp.status(), StatusCode::OK);
    let sse_strip_body = axum::body::to_bytes(sse_strip_resp.into_body(), 64 * 1024).await.unwrap();
    assert!(String::from_utf8_lossy(&sse_strip_body).contains("sse-healed"));

    // 8. NonStream-SSE strippable retry that STILL fails with invalid_encrypted_content -> 400 non-SLA (not 502)
    codex_mock
        .push(MockAction::Raw {
            status: 200,
            headers: vec![("content-type".into(), "text/event-stream".into())],
            body: Bytes::from(format!(
                "event: response.failed\ndata: {{\"type\":\"response.failed\",\"response\":{{\"error\":{{\"code\":\"invalid_request_error\",\"message\":\"{real_acct_bound_msg}\"}}}}}}\n\n"
            )),
            delay_ms: 0,
        })
        .await;
    codex_mock
        .push(MockAction::Raw {
            status: 200,
            headers: vec![("content-type".into(), "text/event-stream".into())],
            body: Bytes::from(format!(
                "event: response.failed\ndata: {{\"type\":\"response.failed\",\"response\":{{\"error\":{{\"code\":\"invalid_encrypted_content\",\"message\":\"{real_acct_bound_msg}\"}}}}}}\n\n"
            )),
            delay_ms: 0,
        })
        .await;
    let ns_twice_resp = env
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/responses")
                .header(header::USER_AGENT, CODEX_UA)
                .header(header::AUTHORIZATION, format!("Bearer {raw_key}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gpt-5.4",
                        "stream": false,
                        "input": [
                            {"type": "compaction", "id": "cmp_ns2", "encrypted_content": "enc_ns2"},
                            {"type": "message", "role": "user", "content": "continue"}
                        ]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ns_twice_resp.status(), StatusCode::BAD_REQUEST);

    env.state.bg_tasks.close();
    tokio::time::timeout(std::time::Duration::from_secs(5), env.state.bg_tasks.wait())
        .await
        .unwrap();
    env.state.batcher.flush_now().await.unwrap();

    // Verify zero EWMA error penalty and zero cooldown on aid1, and zero SLA errors in rollup
    assert_eq!(env.state.ewma.get(aid1).error_rate, 0.0, "aid1 must have 0.0 EWMA error_rate");
    let _ = aid2;
    let err_rows: Vec<(i32, String, String, bool)> = sqlx::query_as(
        "SELECT status_code, error_phase, error_category, count_in_sla FROM ops_error_logs WHERE user_id = $1 ORDER BY created_at ASC",
    )
    .bind(uid)
    .fetch_all(&env.state.db)
    .await
    .unwrap();
    assert_eq!(
        err_rows.len(),
        4,
        "Expected exactly 4 client non-SLA rows (SSE 400 + NS 400 + HTTP 403 + NS-retry 400): {err_rows:?}"
    );
    assert!(
        err_rows.iter().all(|(_, phase, _, sla)| phase == "client" && !*sla),
        "All unstrippable encrypted & 403 policy errors must be non-SLA client phase: {err_rows:?}"
    );
    assert!(
        err_rows.iter().any(|(st, _, cat, _)| *st == 403 && cat == "content_policy"),
        "HTTP 403 cyber_policy must be recorded as content_policy: {err_rows:?}"
    );
    let rollup_err: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(error_count), 0)::bigint FROM usage_rollups_hourly WHERE team_id = $1",
    )
    .bind(tid)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(rollup_err, 0, "Non-SLA client/policy errors must NOT pollute usage_rollups_hourly.error_count");

    env.state.batcher.shutdown().await;
}

#[tokio::test]
async fn test_v3_sse_safety_buffering_and_post_complete_trailing_error_and_split_newline() {
    let _lock = TEST_MUTEX.lock().await;
    use tokio::io::AsyncWriteExt;
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        // Conn 1: safety_buffering metadata -> silence 6s (> 5s first_output_timeout) -> delta + completed
        let (mut sock1, _) = listener.accept().await.unwrap();
        let mut buf = [0u8; 4096];
        let _ = tokio::io::AsyncReadExt::read(&mut sock1, &mut buf).await;
        sock1
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();
        let meta = "event: response.metadata\ndata: {\"type\":\"response.metadata\",\"metadata\":{\"type\":\"safety_buffering\"}}\n\n";
        sock1
            .write_all(format!("{:x}\r\n{meta}\r\n", meta.len()).as_bytes())
            .await
            .unwrap();
        // MOCK-LATENCY: simulate upstream safety buffering longer than 5s first_output_timeout
        tokio::time::sleep(std::time::Duration::from_millis(6_000)).await;
        let done = "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"safe-ok\"}\n\nevent: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_sb_1\",\"model\":\"gpt-5.4\",\"usage\":{\"input_tokens\":5,\"output_tokens\":2}}}\n\n";
        sock1
            .write_all(format!("{:x}\r\n{done}\r\n0\r\n\r\n", done.len()).as_bytes())
            .await
            .unwrap();

        // Conn 2: response.completed with split single `\n` (missing second `\n`), then abrupt close/RST after 30ms
        let (mut sock2, _) = listener.accept().await.unwrap();
        let _ = tokio::io::AsyncReadExt::read(&mut sock2, &mut buf).await;
        sock2
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n",
            )
            .await
            .unwrap();
        let split_done = "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"tail-ok\"}\n\nevent: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_tail_1\",\"model\":\"gpt-5.4\",\"usage\":{\"input_tokens\":5,\"output_tokens\":2}}}\n";
        sock2
            .write_all(format!("{:x}\r\n{split_done}\r\n", split_done.len()).as_bytes())
            .await
            .unwrap();
        // Truncate chunked stream abruptly without `0\r\n\r\n` so hyper surfaces UpstreamReadError during PostCompleteDrain
        drop(sock2);
    });

    let env = TestEnv::setup_with_overrides(TestUpstreamOverrides {
        codex_responses_url: Some(format!("http://{addr}/backend-api/codex/responses")),
        ..Default::default()
    })
    .await;
    {
        let mut s = (**env.state.settings.load()).clone();
        s.scheduler.weighted_enabled = false;
        s.codex_client.first_output_timeout_seconds = 5;
        env.state.settings.store(Arc::new(s));
    }

    let gid = env
        .create_group(
            "v3-sb-pool",
            GroupOpts {
                require_oauth_only: true,
                ..Default::default()
            },
        )
        .await;
    let tid = env.create_team("V3SBTeam", "v3-sb-team", &[gid]).await;
    let uid = env
        .create_user(
            "v3-sb@corp.test",
            tid,
            "active",
            None,
            Some(Decimal::from(100)),
            None,
            10,
            None,
        )
        .await;
    let raw_key = "sk-v3-sb-2222222222222222222222";
    env.create_api_key(uid, gid, raw_key, "active", None, None, json!([]), json!([]))
        .await;
    let aid = env
        .create_account(
            "v3-sb-acc",
            "oauth",
            json!({"access_token": "tok-sb", "refresh_token": "rt-sb", "chatgpt_account_id": "org-sb"}),
            json!({}),
            1,
            5,
            None,
            &[gid],
        )
        .await;
    env.state.reload_scheduler_snapshot().await;

    // 1. safety_buffering survives past 5s timeout with 200 OK
    let r1 = env
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/responses")
                .header(header::USER_AGENT, CODEX_UA)
                .header(header::AUTHORIZATION, format!("Bearer {raw_key}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({"model": "gpt-5.4", "stream": true, "input": "sb"}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r1.status(), StatusCode::OK);
    let b1 = axum::body::to_bytes(r1.into_body(), 64 * 1024).await.unwrap();
    let s1 = String::from_utf8_lossy(&b1);
    assert!(s1.contains("safe-ok") && s1.contains("response.completed"), "unexpected sb body: {s1}");

    // 2. PostCompleteDrain trailing abrupt EOF + split single `\n` stays 200 completed with padded `\n\n`
    let r2 = env
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/responses")
                .header(header::USER_AGENT, CODEX_UA)
                .header(header::AUTHORIZATION, format!("Bearer {raw_key}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({"model": "gpt-5.4", "stream": true, "input": "tail"}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r2.status(), StatusCode::OK);
    let b2 = axum::body::to_bytes(r2.into_body(), 64 * 1024).await.unwrap();
    let s2 = String::from_utf8_lossy(&b2);
    assert!(
        s2.contains("tail-ok") && s2.contains("response.completed") && s2.ends_with("\n\n"),
        "Split single-\\n response.completed must finish padded with \\n\\n: {s2:?}"
    );
    assert!(!s2.contains("UPSTREAM_STREAM_INTERRUPTED"));

    env.state.bg_tasks.close();
    tokio::time::timeout(std::time::Duration::from_secs(5), env.state.bg_tasks.wait())
        .await
        .unwrap();
    env.state.batcher.flush_now().await.unwrap();
    assert_eq!(env.state.ewma.get(aid).stream_timeout_10m, 0);
    assert_eq!(env.state.ewma.get(aid).error_rate, 0.0);
    let usage_cnt: i64 =
        sqlx::query_scalar("SELECT COUNT(*)::bigint FROM usage_logs WHERE user_id = $1")
            .bind(uid)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
    assert_eq!(usage_cnt, 2, "both safety_buffering and post-complete-truncated streams must write usage_logs");

    env.state.batcher.shutdown().await;
    srv.abort();
}

// =============================================================================
// Wave 2B E2E:
// - Pre-commit HTTP 200 pure empty SSE & non-SSE plain text failover -> 502 UPSTREAM_EMPTY_STREAM
// - Local RPM 429 admission rejection -> debounced non-SLA row in ops_error_logs (NULL account/proxy/upstream_status)
// - Domain B (account_id, model) transient failure circuit wiring (trip on 5xx/empty, clear on success)
// =============================================================================
#[tokio::test]
async fn test_wave2b_empty_stream_local_429_and_model_circuit_e2e() {
    let _lock = TEST_MUTEX.lock().await;
    let (codex_base, codex_mock) = spawn_mock_upstream(MockAction::Raw {
        status: 500,
        headers: vec![],
        body: Bytes::from_static(b"unexpected"),
        delay_ms: 0,
    })
    .await;

    let env = TestEnv::setup_with_overrides(TestUpstreamOverrides {
        codex_responses_url: Some(format!("{codex_base}/backend-api/codex/responses")),
        ..Default::default()
    })
    .await;
    {
        let mut s = (**env.state.settings.load()).clone();
        s.scheduler.weighted_enabled = false;
        env.state.settings.store(Arc::new(s));
    }

    let gid = env
        .create_group(
            "wave2b-empty-pool",
            GroupOpts {
                require_oauth_only: true,
                ..Default::default()
            },
        )
        .await;
    let tid = env.create_team("Wave2BTeam", "wave2b-team", &[gid]).await;
    // User for empty-stream & circuit-breaker checks
    let uid = env
        .create_user(
            "wave2b@corp.test",
            tid,
            "active",
            None,
            Some(Decimal::from(100)),
            None,
            10,
            None,
        )
        .await;
    let raw_key = "sk-wave2b-empty-1111111111111111";
    env.create_api_key(uid, gid, raw_key, "active", None, None, json!([]), json!([]))
        .await;
    // Separate user with rpm_limit = 1 for deterministic local 429 observability check
    let uid_rpm = env
        .create_user(
            "wave2b-rpm@corp.test",
            tid,
            "active",
            None,
            Some(Decimal::from(100)),
            None,
            10,
            Some(1),
        )
        .await;
    let raw_key_rpm = "sk-wave2b-rpm-22222222222222222";
    let kid_rpm = env
        .create_api_key(
            uid_rpm,
            gid,
            raw_key_rpm,
            "active",
            None,
            None,
            json!([]),
            json!([]),
        )
        .await;

    let aid1 = env
        .create_account(
            "wave2b-acc-1",
            "oauth",
            json!({"access_token": "tok-w2b-1", "refresh_token": "rt-w2b-1", "chatgpt_account_id": "org-w2b-1"}),
            json!({}),
            1,
            5,
            None,
            &[gid],
        )
        .await;
    let aid2 = env
        .create_account(
            "wave2b-acc-2",
            "oauth",
            json!({"access_token": "tok-w2b-2", "refresh_token": "rt-w2b-2", "chatgpt_account_id": "org-w2b-2"}),
            json!({}),
            2,
            5,
            None,
            &[gid],
        )
        .await;
    env.state.reload_scheduler_snapshot().await;

    // 1. Both accounts return HTTP 200 pure empty stream / non-SSE text -> 502 UPSTREAM_EMPTY_STREAM
    codex_mock
        .push(MockAction::Raw {
            status: 200,
            headers: vec![("content-type".into(), "text/event-stream".into())],
            body: Bytes::new(),
            delay_ms: 0,
        })
        .await;
    codex_mock
        .push(MockAction::Raw {
            status: 200,
            headers: vec![("content-type".into(), "text/event-stream".into())],
            body: Bytes::from_static(b"plain non-sse socks5h://u:topsecret@10.0.0.1:1080 error"),
            delay_ms: 0,
        })
        .await;
    let empty_resp = env
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/responses")
                .header(header::USER_AGENT, CODEX_UA)
                .header(header::AUTHORIZATION, format!("Bearer {raw_key}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({"model": "gpt-5.4", "stream": true, "input": "empty"}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(empty_resp.status(), StatusCode::BAD_GATEWAY);
    let empty_json: Value = serde_json::from_slice(
        &axum::body::to_bytes(empty_resp.into_body(), 64 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(empty_json["error"]["code"], "UPSTREAM_EMPTY_STREAM");

    // 2. Clear temp cooldown on aid1/aid2, verify Domain B (account, model) trips on 2nd transient failure
    //    and clears cleanly on success.
    sqlx::query("UPDATE accounts SET temp_unschedulable_until = NULL WHERE id = ANY($1)")
        .bind(vec![aid1, aid2])
        .execute(&env.state.db)
        .await
        .unwrap();
    env.state.reload_scheduler_snapshot().await;
    assert!(!env.state.ewma.is_model_temporarily_tripped(aid1, "gpt-5.4"));
    // Second transient failure on aid1 / gpt-5.4 (first came from empty stream above) trips circuit
    // and fails over cleanly to aid2 which returns 200 OK (clearing aid2's streak).
    codex_mock
        .push(MockAction::Raw {
            status: 500,
            headers: vec![("content-type".into(), "application/json".into())],
            body: Bytes::from_static(br#"{"error":{"message":"upstream boom"}}"#),
            delay_ms: 0,
        })
        .await;
    codex_mock
        .push(MockAction::Raw {
            status: 200,
            headers: vec![("content-type".into(), "application/json".into())],
            body: Bytes::from_static(
                br#"{"id":"resp_failover_ok","model":"gpt-5.4","usage":{"input_tokens":5,"output_tokens":2}}"#,
            ),
            delay_ms: 0,
        })
        .await;
    let err_500 = env
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/responses")
                .header(header::USER_AGENT, CODEX_UA)
                .header(header::AUTHORIZATION, format!("Bearer {raw_key}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({"model": "gpt-5.4", "stream": false, "input": "boom"}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(err_500.status(), StatusCode::OK);
    assert!(
        env.state.ewma.is_model_temporarily_tripped(aid1, "gpt-5.4"),
        "2nd transient failure on (aid1, gpt-5.4) must trip model-scoped circuit"
    );
    assert!(
        !env.state.ewma.is_model_temporarily_tripped(aid1, "gpt-5.3-codex"),
        "unrelated model on aid1 must stay un-tripped"
    );
    assert!(
        !env.state.ewma.is_model_temporarily_tripped(aid2, "gpt-5.4"),
        "clean 200 OK on aid2 must clear aid2's transient failure streak"
    );

    // 3. Deterministic local RPM 429 logs exactly 1 debounced non-SLA row with NULL account/proxy/upstream_status
    codex_mock
        .push(MockAction::Raw {
            status: 200,
            headers: vec![("content-type".into(), "application/json".into())],
            body: Bytes::from_static(
                br#"{"id":"resp_rpm_ok","model":"gpt-5.4","usage":{"input_tokens":5,"output_tokens":2}}"#,
            ),
            delay_ms: 0,
        })
        .await;
    let rpm_ok = env
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/responses")
                .header(header::USER_AGENT, CODEX_UA)
                .header(header::AUTHORIZATION, format!("Bearer {raw_key_rpm}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({"model": "gpt-5.4", "stream": false, "input": "first"}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(rpm_ok.status(), StatusCode::OK);
    // Clean success on aid2/gpt-5.4 clears any prior empty-stream transient streak on aid2
    assert!(!env.state.ewma.is_model_temporarily_tripped(aid2, "gpt-5.4"));

    for _ in 0..2 {
        let rpm_429 = env
            .app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/v1/responses")
                    .header(header::USER_AGENT, CODEX_UA)
                    .header(header::AUTHORIZATION, format!("Bearer {raw_key_rpm}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({"model": "gpt-5.4", "stream": false, "input": "second"}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(rpm_429.status(), StatusCode::TOO_MANY_REQUESTS);
    }

    env.state.bg_tasks.close();
    tokio::time::timeout(std::time::Duration::from_secs(5), env.state.bg_tasks.wait())
        .await
        .unwrap();
    env.state.batcher.flush_now().await.unwrap();

    type RpmRow = (i32, Option<i64>, Option<i64>, Option<i32>, bool);
    let rpm_rows: Vec<RpmRow> = sqlx::query_as(
        "SELECT status_code, account_id, proxy_id, upstream_status_code, count_in_sla FROM ops_error_logs WHERE api_key_id = $1 AND status_code = 429",
    )
    .bind(kid_rpm)
    .fetch_all(&env.state.db)
    .await
    .unwrap();
    assert_eq!(
        rpm_rows,
        vec![(429, None, None, None, false)],
        "local 429 bursts within 10s must emit exactly 1 debounced non-SLA ops_error_logs row"
    );

    let empty_sla_rows: i64 = sqlx::query_scalar(
        "SELECT COUNT(*)::bigint FROM ops_error_logs WHERE user_id = $1 AND status_code = 502 AND count_in_sla = TRUE",
    )
    .bind(uid)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    assert_eq!(empty_sla_rows, 1, "all-empty-stream must record terminal 502 SLA fault");

    env.shutdown().await;
}

#[tokio::test]
async fn test_anti_ban_http_stripping_oauth_no_direct_models_cache_403_window_alpha_and_proactive_refresh() {
    let _lock = TEST_MUTEX.lock().await;

    let (mock_url, mock_state) = spawn_mock_upstream(MockAction::JsonOk {
        body: json!({
            "id": "resp_ab_ok",
            "model": "gpt-5.4",
            "usage": {"input_tokens": 5, "output_tokens": 3}
        }),
        headers: vec![],
        delay_ms: 0,
    })
    .await;
    let (alpha_url, alpha_state) = spawn_mock_upstream(MockAction::Raw {
        status: 401,
        headers: vec![("content-type".into(), "application/json".into())],
        body: Bytes::from_static(br#"{"error":{"code":"missing_scope","message":"Missing scopes: model.request"}}"#),
        delay_ms: 0,
    })
    .await;

    // Dedicated mock for /v1/models capturing full URI (including ?client_version=) and `version` header.
    type ModelsSeen = Arc<Mutex<Vec<(String, Option<String>)>>>;
    let models_seen: ModelsSeen = Arc::new(Mutex::new(Vec::new()));
    let models_seen_srv = models_seen.clone();
    let models_router = Router::new().route(
        "/backend-api/codex/models",
        any(move |req: Request<Body>| {
            let seen = models_seen_srv.clone();
            async move {
                let uri = req.uri().to_string();
                let ver = req
                    .headers()
                    .get("version")
                    .and_then(|v| v.to_str().ok())
                    .map(ToString::to_string);
                seen.lock().await.push((uri, ver));
                let body = json!({
                    "models": [
                        {"slug": "gpt-5.4", "display_name": "GPT 5.4", "visibility": "list", "priority": 1},
                        {"slug": "gpt-5.3-codex", "display_name": "GPT 5.3 Codex", "visibility": "list", "priority": 2},
                        {"slug": "gpt-5.2-codex", "display_name": "GPT 5.2 Codex", "visibility": "list", "priority": 3},
                        {"slug": "gpt-5.1-codex", "display_name": "GPT 5.1 Codex", "visibility": "list", "priority": 4},
                        {"slug": "gpt-5-codex", "display_name": "GPT 5 Codex", "visibility": "list", "priority": 5}
                    ]
                });
                (
                    StatusCode::OK,
                    [(header::CONTENT_TYPE, "application/json")],
                    body.to_string(),
                )
            }
        }),
    );
    let models_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let models_addr = models_listener.local_addr().unwrap();
    let _models_srv = tokio::spawn(async move {
        let _ = axum::serve(models_listener, models_router).await;
    });
    let models_url = format!("http://{models_addr}/backend-api/codex/models");

    // Dedicated mock for OAuth token refresh verifying `refresh_reason` & returning invalid_grant.
    let oauth_seen: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let oauth_seen_srv = oauth_seen.clone();
    let oauth_router = Router::new().route(
        "/oauth/token",
        any(move |req: Request<Body>| {
            let seen = oauth_seen_srv.clone();
            async move {
                let bytes = axum::body::to_bytes(req.into_body(), 64 * 1024)
                    .await
                    .unwrap_or_default();
                let v: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
                seen.lock().await.push(v);
                (
                    StatusCode::BAD_REQUEST,
                    [(header::CONTENT_TYPE, "application/json")],
                    json!({"error": "invalid_grant", "error_description": "refresh token revoked"})
                        .to_string(),
                )
            }
        }),
    );
    let oauth_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let oauth_addr = oauth_listener.local_addr().unwrap();
    let _oauth_srv = tokio::spawn(async move {
        let _ = axum::serve(oauth_listener, oauth_router).await;
    });
    let oauth_url = format!("http://{oauth_addr}/oauth/token");

    let env = TestEnv::setup_with_overrides(TestUpstreamOverrides {
        codex_responses_url: Some(format!("{mock_url}/backend-api/codex/responses")),
        codex_models_url: Some(models_url),
        codex_alpha_search_url: Some(format!("{alpha_url}/backend-api/codex/alpha/search")),
        oauth_token_url: Some(oauth_url),
        ..Default::default()
    })
    .await;
    {
        let mut s = (**env.state.settings.load()).clone();
        s.scheduler.weighted_enabled = false;
        s.models_cache.min_codex_models = 1;
        s.models_cache.min_visible_codex_models = 1;
        env.state.settings.store(Arc::new(s));
    }

    let gid = env
        .create_group(
            "ab-http-pool",
            GroupOpts {
                allow_alpha_search: true,
                ..Default::default()
            },
        )
        .await;
    let tid = env.create_team("AbHttpTeam", "ab-http-team", &[gid]).await;
    let uid = env
        .create_user("abhttp@corp.test", tid, "active", None, Some(Decimal::from(100)), None, 10, None)
        .await;
    let raw_key = "sk-ab-http-11111111111111111111111";
    let auth = format!("Bearer {raw_key}");
    let _kid = env
        .create_api_key(uid, gid, raw_key, "active", None, None, json!([]), json!([]))
        .await;

    // 1. Device / Session mode strips attestation, traceparent, tracestate, workspaces.
    let aid_sess = env
        .create_account(
            "ab-oauth-session",
            "oauth",
            json!({
                "access_token": "tok-ab-sess",
                "refresh_token": "rt-ab-sess",
                "chatgpt_account_id": "acct_ab_sess",
                "plan_type": "pro"
            }),
            json!({
                "codex_fingerprint_mode": "session",
                "codex_fingerprint_seed": "11111111-2222-4333-8444-555555555555",
                "codex_os_profile": "(Ubuntu 24.04; x86_64) xterm-256color"
            }),
            1,
            5,
            None,
            &[gid],
        )
        .await;
    let turn_meta = json!({
        "installation_id": "client-inst",
        "workspaces": {"/Users/dev/secret": {"repo": "priv"}},
        "request_kind": "turn"
    })
    .to_string();
    let (st, _, _) = send_json(
        &env.app,
        Method::POST,
        "/v1/responses",
        &[
            ("user-agent", CODEX_UA),
            ("authorization", &auth),
            ("x-oai-attestation", "secret-att"),
            ("traceparent", "00-11111111111111111111111111111111-2222222222222222-01"),
            ("tracestate", "v=1"),
            ("x-codex-turn-metadata", &turn_meta),
        ],
        Some(json!({"model": "gpt-5.4", "stream": false, "input": "strip test"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let rec = mock_state.recorded_requests().await.pop().unwrap();
    assert!(rec.header("x-oai-attestation").is_none());
    assert!(rec.header("traceparent").is_none());
    assert!(rec.header("tracestate").is_none());
    let ua = rec.header("user-agent").unwrap_or("");
    assert!(
        ua.contains("(Ubuntu 24.04; x86_64) xterm-256color"),
        "expected persisted codex_os_profile in outbound UA, got: {ua}"
    );
    let fwd_tm = rec.header("x-codex-turn-metadata").unwrap_or("");
    assert!(!fwd_tm.contains("workspaces"), "workspaces must be stripped from x-codex-turn-metadata: {fwd_tm}");

    // 2. /v1/models canonical client_version matches `version` header & shares raw fetch across minor versions.
    let canonical_ver = env.state.settings.load().codex_client.canonical_client_version.clone();
    let (st1, _, _) = send_json(
        &env.app,
        Method::GET,
        "/v1/models?client_version=0.180.1&format=codex",
        &[("user-agent", CODEX_UA), ("authorization", &auth)],
        None,
    )
    .await;
    assert_eq!(st1, StatusCode::OK);
    let (st2, _, _) = send_json(
        &env.app,
        Method::GET,
        "/v1/models?client_version=0.180.2&format=codex",
        &[("user-agent", CODEX_UA), ("authorization", &auth)],
        None,
    )
    .await;
    assert_eq!(st2, StatusCode::OK);
    let seen_m = models_seen.lock().await.clone();
    assert_eq!(
        seen_m.len(),
        1,
        "multiple inbound minor versions must share a single raw upstream /models fetch: {seen_m:?}"
    );
    assert!(
        seen_m[0].0.contains(&format!("client_version={canonical_ver}")),
        "upstream ?client_version= must match canonical_client_version={canonical_ver}: {:?}",
        seen_m[0].0
    );
    assert_eq!(seen_m[0].1.as_deref(), Some(canonical_ver.as_str()));

    // 3. 2x403 -> 1x200 -> 3rd 403 must still flip account status to `error` (403 window NOT cleared by 200).
    mock_state.push(MockAction::Raw {
        status: 403,
        headers: vec![("content-type".into(), "application/json".into())],
        body: Bytes::from_static(br#"{"error":{"code":"forbidden","message":"blocked 1"}}"#),
        delay_ms: 0,
    }).await;
    let _ = send_json(
        &env.app,
        Method::POST,
        "/v1/responses",
        &[("user-agent", CODEX_UA), ("authorization", &auth)],
        Some(json!({"model": "gpt-5.4", "stream": false, "input": "f1"})),
    )
    .await;
    sqlx::query("UPDATE accounts SET temp_unschedulable_until = NULL WHERE id = $1")
        .bind(aid_sess)
        .execute(&env.state.db)
        .await
        .unwrap();
    env.state.reload_scheduler_snapshot().await;

    mock_state.push(MockAction::Raw {
        status: 403,
        headers: vec![("content-type".into(), "application/json".into())],
        body: Bytes::from_static(br#"{"error":{"code":"forbidden","message":"blocked 2"}}"#),
        delay_ms: 0,
    }).await;
    let _ = send_json(
        &env.app,
        Method::POST,
        "/v1/responses",
        &[("user-agent", CODEX_UA), ("authorization", &auth)],
        Some(json!({"model": "gpt-5.4", "stream": false, "input": "f2"})),
    )
    .await;
    sqlx::query("UPDATE accounts SET temp_unschedulable_until = NULL WHERE id = $1")
        .bind(aid_sess)
        .execute(&env.state.db)
        .await
        .unwrap();
    env.state.reload_scheduler_snapshot().await;

    // Intervening 200 OK
    let (st_mid, _, _) = send_json(
        &env.app,
        Method::POST,
        "/v1/responses",
        &[("user-agent", CODEX_UA), ("authorization", &auth)],
        Some(json!({"model": "gpt-5.4", "stream": false, "input": "ok mid"})),
    )
    .await;
    assert_eq!(st_mid, StatusCode::OK);

    // 3rd 403 -> must transition account to status = 'error'
    mock_state.push(MockAction::Raw {
        status: 403,
        headers: vec![("content-type".into(), "application/json".into())],
        body: Bytes::from_static(br#"{"error":{"code":"forbidden","message":"blocked 3"}}"#),
        delay_ms: 0,
    }).await;
    let _ = send_json(
        &env.app,
        Method::POST,
        "/v1/responses",
        &[("user-agent", CODEX_UA), ("authorization", &auth)],
        Some(json!({"model": "gpt-5.4", "stream": false, "input": "f3"})),
    )
    .await;
    let st_after_3x403: String = sqlx::query_scalar("SELECT status FROM accounts WHERE id = $1")
        .bind(aid_sess)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    assert_eq!(
        st_after_3x403, "error",
        "2x403 -> 1x200 -> 3rd 403 must still disable account with status='error'"
    );

    // 4. alpha_search 401 missing_scope flips account status to `error`.
    sqlx::query("UPDATE accounts SET status = 'active', schedulable = TRUE, temp_unschedulable_until = NULL, error_message = NULL WHERE id = $1")
        .bind(aid_sess)
        .execute(&env.state.db)
        .await
        .unwrap();
    env.state.reload_scheduler_snapshot().await;
    let (st_alpha, _, v_alpha) = send_json(
        &env.app,
        Method::POST,
        "/v1/alpha/search",
        &[("user-agent", CODEX_UA), ("authorization", &auth)],
        Some(json!({"query": "rust tokio"})),
    )
    .await;
    assert!(
        alpha_state.hit_count() >= 1,
        "alpha_search did not hit upstream mock: status={st_alpha} body={v_alpha}"
    );
    let st_after_alpha: String = sqlx::query_scalar("SELECT status FROM accounts WHERE id = $1")
        .bind(aid_sess)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    assert_eq!(
        st_after_alpha, "error",
        "alpha_search 401 missing_scope must mark account status='error'"
    );

    // 5. refresh_and_persist_oauth_token_with_reason(ProactiveExpiry) sends `refresh_reason: "proactive_expiry"`
    //    and classifies invalid_grant as PermanentlyRejected (lib.rs proactive loop wiring to set_account_error +
    //    trigger_scheduler_reload_and_broadcast is locked by architecture guard G27).
    sqlx::query("UPDATE accounts SET status = 'active', schedulable = TRUE, temp_unschedulable_until = NULL, error_message = NULL WHERE id = $1")
        .bind(aid_sess)
        .execute(&env.state.db)
        .await
        .unwrap();
    let outcome = env
        .state
        .refresh_and_persist_oauth_token_with_reason(
            aid_sess,
            apicloud_openai::oauth::OAuthRefreshReason::ProactiveExpiry,
        )
        .await;
    assert!(
        matches!(outcome, OAuthRefreshOutcome::PermanentlyRejected(_)),
        "expected PermanentlyRejected"
    );
    let oauth_bodies = oauth_seen.lock().await.clone();
    assert_eq!(oauth_bodies.len(), 1);
    assert_eq!(oauth_bodies[0]["refresh_reason"], "proactive_expiry");

    // 6. OAuth account bound to dead primary proxy with fallback_mode='direct' MUST NOT fall back to direct upstream!
    let dead_port = {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        l.local_addr().unwrap().port() as i32
    };
    let dead_direct_px = env
        .create_proxy("oauth-dead-direct", "127.0.0.1", dead_port, "active", "direct", None)
        .await;
    let gid_no_dir = env.create_group("ab-no-direct", GroupOpts::default()).await;
    let _ = sqlx::query("INSERT INTO team_groups (team_id, group_id) VALUES ($1, $2)")
        .bind(tid)
        .bind(gid_no_dir)
        .execute(&env.state.db)
        .await
        .unwrap();
    let raw_key_nd = "sk-ab-nodir-2222222222222222222222";
    let _ = env
        .create_api_key(uid, gid_no_dir, raw_key_nd, "active", None, None, json!([]), json!([]))
        .await;
    let _aid_nd = env
        .create_account(
            "ab-oauth-nodir",
            "oauth",
            json!({"access_token": "tok-nodir", "plan_type": "pro"}),
            json!({}),
            1,
            5,
            Some(dead_direct_px),
            &[gid_no_dir],
        )
        .await;
    let hits_before = mock_state.hit_count();
    let (st_nd, _, _) = send_json(
        &env.app,
        Method::POST,
        "/v1/responses",
        &[("user-agent", CODEX_UA), ("authorization", &format!("Bearer {raw_key_nd}"))],
        Some(json!({"model": "gpt-5.4", "stream": false, "input": "must not hit direct"})),
    )
    .await;
    assert!(
        matches!(st_nd, StatusCode::BAD_GATEWAY | StatusCode::SERVICE_UNAVAILABLE),
        "OAuth with dead direct-fallback proxy must fail closed (502/503), got {st_nd}"
    );
    assert_eq!(
        mock_state.hit_count(),
        hits_before,
        "OAuth account MUST NOT connect directly to upstream origin when primary proxy fails"
    );

    // 7. Same-proxy WAF/IP 403 via a real HTTP 403 HTML mock proxy triggers gateway_routes.rs proxy-level cooldown,
    //    fails over past sibling account `a2` on the same proxy to healthy `b1`, and skips cooled siblings on subsequent scheduling.
    let cf403_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let cf403_proxy_port = cf403_listener.local_addr().unwrap().port() as i32;
    let cf403_hits = Arc::new(AtomicUsize::new(0));
    let cf403_hits_bg = cf403_hits.clone();
    let cf403_task = tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        loop {
            let Ok((mut sock, _)) = cf403_listener.accept().await else {
                break;
            };
            let hits = cf403_hits_bg.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf).await;
                hits.fetch_add(1, Ordering::SeqCst);
                let resp = b"HTTP/1.1 403 Forbidden\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: 39\r\nConnection: close\r\n\r\n<html><body>Just a moment</body></html>";
                let _ = sock.write_all(resp).await;
                let _ = sock.shutdown().await;
            });
        }
    });

    let gid_waf = env.create_group("ab-waf-pool", GroupOpts::default()).await;
    sqlx::query("INSERT INTO team_groups (team_id, group_id) VALUES ($1, $2)")
        .bind(tid)
        .bind(gid_waf)
        .execute(&env.state.db)
        .await
        .unwrap();
    let raw_key_waf = "sk-ab-waf-333333333333333333333333";
    let _ = env
        .create_api_key(uid, gid_waf, raw_key_waf, "active", None, None, json!([]), json!([]))
        .await;
    let px_a = env
        .create_proxy("waf-px-a", "127.0.0.1", cf403_proxy_port, "active", "none", None)
        .await;
    let px_b = env.create_proxy("waf-px-b", "127.0.0.1", dead_port, "active", "none", None).await;
    let a1 = env
        .create_account(
            "waf-a1",
            "apikey",
            json!({"api_key": "sk-1", "base_url": mock_url}),
            json!({}),
            1,
            5,
            Some(px_a),
            &[gid_waf],
        )
        .await;
    let a2 = env
        .create_account(
            "waf-a2",
            "apikey",
            json!({"api_key": "sk-2", "base_url": mock_url}),
            json!({}),
            2,
            5,
            Some(px_a),
            &[gid_waf],
        )
        .await;
    let b1 = env
        .create_account(
            "waf-b1",
            "apikey",
            json!({"api_key": "sk-3", "base_url": mock_url}),
            json!({}),
            3,
            5,
            None,
            &[gid_waf],
        )
        .await;
    let (st_waf, _, _) = send_json(
        &env.app,
        Method::POST,
        "/v1/responses",
        &[("user-agent", CODEX_UA), ("authorization", &format!("Bearer {raw_key_waf}"))],
        Some(json!({"model": "gpt-5.4", "stream": false, "input": "trigger cf403 proxy cooldown"})),
    )
    .await;
    assert_eq!(st_waf, StatusCode::OK, "gateway must fail over from CF 403 proxy to healthy b1");
    assert_eq!(
        cf403_hits.load(Ordering::SeqCst),
        1,
        "after a1 hit CF 403 on px_a, sibling a2 on px_a must be skipped during failover"
    );
    assert!(
        env.state.ewma.is_proxy_waf_cooled_down(px_a),
        "gateway_routes.rs CloudflareHtml403 must record proxy-level WAF cooldown on px_a"
    );
    assert!(!env.state.ewma.is_proxy_waf_cooled_down(px_b));
    let sched_req = apicloud_scheduler::scheduler::ScheduleRequest {
        req_id: "waf-test-1".to_string(),
        group_id: gid_waf,
        model: "gpt-5.4".to_string(),
        require_oauth_only: false,
        require_apikey_only: false,
        exclude_free_plan: false,
        exclude_codex_cli_only_oauth: false,
        sticky_account_id: None,
        response_account_id: None,
        excluded_accounts: std::collections::HashSet::new(),
    };
    let settings_waf = env.state.settings.load();
    let chosen = env
        .state
        .scheduler
        .select_and_acquire(&sched_req, &settings_waf.scheduler, &settings_waf.quota_auto_pause)
        .await
        .unwrap();
    assert_ne!(chosen.account.id, a1);
    assert_ne!(chosen.account.id, a2);
    assert_eq!(
        chosen.account.id, b1,
        "scheduler must skip cooled proxy siblings and pick healthy account"
    );
    drop(chosen);
    // All-cooled fail-open (move b1 onto px_b and cool both px_a and px_b)
    sqlx::query("UPDATE accounts SET proxy_id = $1 WHERE id = $2")
        .bind(px_b)
        .bind(b1)
        .execute(&env.state.db)
        .await
        .unwrap();
    env.state.reload_scheduler_snapshot().await;
    env.state.ewma.record_proxy_waf_cooldown(px_b, 120);
    let chosen_open = env
        .state
        .scheduler
        .select_and_acquire(&sched_req, &settings_waf.scheduler, &settings_waf.quota_auto_pause)
        .await;
    assert!(chosen_open.is_ok(), "all proxies WAF-cooled must fail open instead of starving");
    drop(chosen_open);
    cf403_task.abort();

    env.shutdown().await;
}

#[tokio::test]
async fn test_sync24_pre_header_499_models_etag_refresh_and_extra_quota_headers() {
    let _serial = TEST_MUTEX.lock().await;

    let upstream_entered = Arc::new(Notify::new());
    let release_slow = Arc::new(Notify::new());
    let models_fetches = Arc::new(AtomicUsize::new(0));
    let mode = Arc::new(AtomicUsize::new(0)); // 0=hold, 1=v1, 2=v2, 3=v3

    let entered_srv = upstream_entered.clone();
    let release_srv = release_slow.clone();
    let mode_srv = mode.clone();
    let resp_router = Router::new().route(
        "/backend-api/codex/responses",
        any(move || {
            let entered = entered_srv.clone();
            let release = release_srv.clone();
            let m = mode_srv.clone();
            async move {
                let cur = m.load(Ordering::SeqCst);
                if cur == 0 {
                    entered.notify_waiters();
                    release.notified().await;
                }
                let etag = match cur {
                    1 => "\"v1\"",
                    2 => "\"v2\"",
                    _ => "\"v3\"",
                };
                let mut hdrs = HeaderMap::new();
                hdrs.insert(
                    header::CONTENT_TYPE,
                    HeaderValue::from_static("text/event-stream"),
                );
                hdrs.insert(
                    HeaderName::from_static("x-models-etag"),
                    HeaderValue::from_str(etag).unwrap(),
                );
                if cur == 1 {
                    hdrs.insert(
                        HeaderName::from_static("x-codex-rate-limit-reached-type"),
                        HeaderValue::from_static("primary_window"),
                    );
                    hdrs.insert(
                        HeaderName::from_static("x-codex-active-limit"),
                        HeaderValue::from_static("bengalfox"),
                    );
                    hdrs.insert(
                        HeaderName::from_static("x-codex-bengalfox-primary-used-percent"),
                        HeaderValue::from_static("42"),
                    );
                }
                let body = concat!(
                    "event: response.completed\n",
                    "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_sync24_ok\",\"model\":\"gpt-5.4\",\"status\":\"completed\",\"usage\":{\"input_tokens\":10,\"output_tokens\":5}}}\n\n"
                );
                (StatusCode::OK, hdrs, body)
            }
        }),
    );
    let resp_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let resp_addr = resp_listener.local_addr().unwrap();
    let _resp_srv = tokio::spawn(async move {
        let _ = axum::serve(resp_listener, resp_router).await;
    });

    let mf_srv = models_fetches.clone();
    let models_router = Router::new().route(
        "/backend-api/codex/models",
        any(move || {
            let cnt = mf_srv.clone();
            async move {
                let n = cnt.fetch_add(1, Ordering::SeqCst) + 1;
                let body = json!({
                    "models": [
                        {
                            "slug": "gpt-5.4",
                            "display_name": format!("GPT-5.4 v{n}"),
                            "visibility": "list",
                            "supported_in_api": true
                        }
                    ]
                });
                (
                    StatusCode::OK,
                    [(header::CONTENT_TYPE, "application/json")],
                    body.to_string(),
                )
            }
        }),
    );
    let models_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let models_addr = models_listener.local_addr().unwrap();
    let _models_srv = tokio::spawn(async move {
        let _ = axum::serve(models_listener, models_router).await;
    });

    let env = TestEnv::setup_with_overrides(TestUpstreamOverrides {
        codex_responses_url: Some(format!("http://{resp_addr}/backend-api/codex/responses")),
        codex_models_url: Some(format!("http://{models_addr}/backend-api/codex/models")),
        ..Default::default()
    })
    .await;
    {
        let mut s = (**env.state.settings.load()).clone();
        s.scheduler.weighted_enabled = false;
        s.models_cache.min_codex_models = 1;
        s.models_cache.min_visible_codex_models = 1;
        env.state.settings.store(Arc::new(s));
    }

    let gid = env.create_group("sync24-pool", GroupOpts::default()).await;
    let tid = env.create_team("Sync24Team", "sync24-team", &[gid]).await;
    let uid = env
        .create_user(
            "sync24@corp.test",
            tid,
            "active",
            None,
            Some(Decimal::from(100)),
            None,
            10,
            None,
        )
        .await;
    let raw_key = "sk-sync24-111111111111111111111111";
    let auth = format!("Bearer {raw_key}");
    let _kid = env
        .create_api_key(uid, gid, raw_key, "active", None, None, json!([]), json!([]))
        .await;
    let aid = env
        .create_account(
            "sync24-oauth-1",
            "oauth",
            json!({
                "access_token": "tok-sync24-1",
                "chatgpt_account_id": "acct_sync24_1",
                "plan_type": "pro"
            }),
            json!({}),
            1,
            5,
            None,
            &[gid],
        )
        .await;

    // 1. Pre-response client disconnect (HTTP 499, non-SLA, zero account penalty, Redis slot -> 0).
    let req_payload = json!({
        "model": "gpt-5.4",
        "stream": false,
        "input": "drop before response headers"
    })
    .to_string();
    let mut tcp = TcpStream::connect(env.server_addr).await.unwrap();
    let raw_http = format!(
        "POST /v1/responses HTTP/1.1\r\nHost: 127.0.0.1\r\nUser-Agent: {CODEX_UA}\r\nAuthorization: {auth}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        req_payload.len(),
        req_payload
    );
    tcp.write_all(raw_http.as_bytes()).await.unwrap();
    tcp.flush().await.unwrap();
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        upstream_entered.notified(),
    )
    .await
    .expect("upstream should receive request before client drop");
    drop(tcp);

    let mut found_499 = false;
    for _ in 0..200 {
        let row = sqlx::query(
            "SELECT status_code, error_category, count_in_sla, account_id FROM ops_error_logs WHERE status_code = 499 ORDER BY created_at DESC LIMIT 1",
        )
        .fetch_optional(&env.state.db)
        .await
        .unwrap();
        if let Some(r) = row {
            let status: i32 = r.get("status_code");
            let cat: String = r.get("error_category");
            let sla: bool = r.get("count_in_sla");
            let logged_aid: Option<i64> = r.get("account_id");
            assert_eq!(status, 499);
            assert_eq!(cat, "client_cancelled");
            assert!(!sla, "pre-header 499 must never count in SLA");
            assert_eq!(logged_aid, Some(aid));
            found_499 = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert!(
        found_499,
        "pre-header client disconnect must record 499 client_cancelled in ops_error_logs"
    );
    release_slow.notify_waiters();

    // Account zero penalty
    let acc_row = sqlx::query("SELECT status, error_message, temp_unschedulable_until FROM accounts WHERE id = $1")
        .bind(aid)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
    let acc_status: String = acc_row.get("status");
    let acc_err: Option<String> = acc_row.get("error_message");
    let acc_temp: Option<chrono::DateTime<Utc>> = acc_row.get("temp_unschedulable_until");
    assert_eq!(acc_status, "active");
    assert!(acc_err.is_none());
    assert!(acc_temp.is_none());

    // Redis concurrency slots return to 0
    let mut rconn = env.state.redis.manager();
    let mut slots_zero = false;
    for _ in 0..100 {
        let u_cnt: i64 = redis::cmd("ZCARD")
            .arg(user_concurrency_key(uid))
            .query_async(&mut rconn)
            .await
            .unwrap_or(0);
        let a_cnt: i64 = redis::cmd("ZCARD")
            .arg(account_concurrency_key(aid))
            .query_async(&mut rconn)
            .await
            .unwrap_or(0);
        if u_cnt == 0 && a_cnt == 0 {
            slots_zero = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(slots_zero, "Redis user/account concurrency slots must return to 0 after pre-header 499");

    // 2. Passive x-models-etag refresh: seed rendered group L1+L2 with v1 first -> v1 baseline
    //    (no extra fetch) -> v2 (+1 fetch, evicts stale rendered L2 envelope before storing raw v2)
    //    -> v3 within 60s (debounced), AND
    //    3. Extended quota headers parsed into accounts.extra while stripped from downstream response.
    mode.store(1, Ordering::SeqCst);
    let (mst1, _, mbody1) = send_json(
        &env.app,
        Method::GET,
        "/v1/models?format=codex",
        &[("user-agent", CODEX_UA), ("authorization", &auth)],
        None,
    )
    .await;
    assert_eq!(mst1, StatusCode::OK, "{mbody1}");
    assert_eq!(
        mbody1["models"][0]["display_name"].as_str(),
        Some("GPT-5.4 v1")
    );
    assert_eq!(
        models_fetches.load(Ordering::SeqCst),
        1,
        "initial /v1/models?format=codex warm should fetch v1 once"
    );

    let (st1, hdrs1, _) = send_json(
        &env.app,
        Method::POST,
        "/v1/responses",
        &[("user-agent", CODEX_UA), ("authorization", &auth)],
        Some(json!({"model": "gpt-5.4", "stream": false, "input": "etag v1"})),
    )
    .await;
    assert_eq!(st1, StatusCode::OK);
    // Downstream MUST NOT receive upstream quota headers (G20)
    assert!(hdrs1.get("x-codex-rate-limit-reached-type").is_none());
    assert!(hdrs1.get("x-codex-active-limit").is_none());
    assert!(hdrs1.get("x-codex-bengalfox-primary-used-percent").is_none());
    assert_eq!(
        models_fetches.load(Ordering::SeqCst),
        1,
        "first x-models-etag baseline must not trigger background /models fetch"
    );

    // Wait for async extra quota persistence
    let mut extra_persisted = false;
    for _ in 0..100 {
        let extra: Value = sqlx::query_scalar("SELECT extra FROM accounts WHERE id = $1")
            .bind(aid)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
        if extra.get("codex_rate_limit_reached_type").and_then(Value::as_str) == Some("primary_window")
            && extra.get("codex_active_limit").and_then(Value::as_str) == Some("bengalfox")
            && extra
                .pointer("/codex_extra_limits/codex-bengalfox/primary_used_percent")
                .and_then(Value::as_f64)
                == Some(42.0)
        {
            extra_persisted = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(
        extra_persisted,
        "extended codex quota headers must persist into accounts.extra"
    );

    // v2 triggers exactly one background /models fetch and invalidates stale rendered L2 cache
    mode.store(2, Ordering::SeqCst);
    let (st2, _, _) = send_json(
        &env.app,
        Method::POST,
        "/v1/responses",
        &[("user-agent", CODEX_UA), ("authorization", &auth)],
        Some(json!({"model": "gpt-5.4", "stream": false, "input": "etag v2"})),
    )
    .await;
    assert_eq!(st2, StatusCode::OK);
    let mut refreshed_once = false;
    for _ in 0..150 {
        if models_fetches.load(Ordering::SeqCst) == 2 && env.state.bg_tasks.is_empty() {
            refreshed_once = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(
        refreshed_once,
        "changing x-models-etag from v1 to v2 must trigger background /models refresh (+1)"
    );

    // Evict local rendered L1 keys to force fallback to Redis L2/raw: MUST return v2 (never stale
    // v1 HIT-L2) without issuing a third upstream /models fetch.
    let l1_rendered_keys: Vec<String> = env
        .state
        .models_l1
        .iter()
        .map(|(k, _)| k.as_ref().to_string())
        .filter(|k| !k.starts_with("models:codex:raw:"))
        .collect();
    for k in l1_rendered_keys {
        env.state.models_l1.invalidate(&k);
    }
    let (mst2, _, mbody2) = send_json(
        &env.app,
        Method::GET,
        "/v1/models?format=codex",
        &[("user-agent", CODEX_UA), ("authorization", &auth)],
        None,
    )
    .await;
    assert_eq!(mst2, StatusCode::OK, "{mbody2}");
    assert_eq!(
        mbody2["models"][0]["display_name"].as_str(),
        Some("GPT-5.4 v2"),
        "passive x-models-etag refresh must invalidate stale rendered L2 manifest cache"
    );
    assert_eq!(
        models_fetches.load(Ordering::SeqCst),
        2,
        "newly stored raw v2 manifest must survive L2 invalidation without refetching upstream"
    );

    // v3 within 60s cooldown must be debounced (no extra fetch)
    mode.store(3, Ordering::SeqCst);
    let (st3, _, _) = send_json(
        &env.app,
        Method::POST,
        "/v1/responses",
        &[("user-agent", CODEX_UA), ("authorization", &auth)],
        Some(json!({"model": "gpt-5.4", "stream": false, "input": "etag v3"})),
    )
    .await;
    assert_eq!(st3, StatusCode::OK);
    let _ = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        async {
            while !env.state.bg_tasks.is_empty() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        },
    )
    .await;
    assert_eq!(
        models_fetches.load(Ordering::SeqCst),
        2,
        "x-models-etag change inside 60s cooldown must be debounced"
    );

    env.shutdown().await;
}

#[tokio::test]
async fn test_progressive_sse_commit_16kb_zstd_and_precompressed_models_end_to_end() {
    let _lock = TEST_MUTEX.lock().await;

    // 1. Upstream emitting created + in_progress + reasoning output_item.added immediately,
    //    then thinking for 3.5s before sending text delta + completed.
    let (prog_url, _prog_mock) = spawn_mock_upstream(MockAction::Sse {
        headers: vec![],
        chunks: vec![
            (
                0,
                Bytes::from_static(
                    b"event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_prog_1\",\"model\":\"gpt-5.4\"}}\n\n\
event: response.in_progress\ndata: {\"type\":\"response.in_progress\",\"response\":{\"id\":\"resp_prog_1\",\"status\":\"in_progress\"}}\n\n\
event: response.output_item.added\ndata: {\"type\":\"response.output_item.added\",\"item\":{\"id\":\"rs_1\",\"type\":\"reasoning\",\"summary\":[]}}\n\n",
                ),
            ),
            (
                3500,
                Bytes::from_static(
                    b"event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"fast commit ok\"}\n\n\
event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_prog_1\",\"model\":\"gpt-5.4\",\"usage\":{\"input_tokens\":20,\"output_tokens\":8}}}\n\n",
                ),
            ),
        ],
        abort_after_chunks: false,
    })
    .await;

    // 2. Upstream failing with capacity shed 50ms after reasoning placeholder -> must STILL failover inside 1.2s grace!
    let (fail_fast_url, _fail_fast_mock) = spawn_mock_upstream(MockAction::Sse {
        headers: vec![],
        chunks: vec![
            (
                0,
                Bytes::from_static(
                    b"event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_ff_1\"}}\n\n\
event: response.in_progress\ndata: {\"type\":\"response.in_progress\",\"response\":{\"id\":\"resp_ff_1\"}}\n\n\
event: response.output_item.added\ndata: {\"type\":\"response.output_item.added\",\"item\":{\"id\":\"rs_ff\",\"type\":\"reasoning\",\"summary\":[]}}\n\n",
                ),
            ),
            (
                50,
                Bytes::from_static(
                    b"event: error\ndata: {\"type\":\"error\",\"error\":{\"code\":\"server_is_overloaded\",\"message\":\"busy\"}}\n\n",
                ),
            ),
        ],
        abort_after_chunks: false,
    })
    .await;
    let (backup_url, _backup_mock) = spawn_mock_upstream(MockAction::Sse {
        headers: vec![],
        chunks: ok_sse_chunks("resp_ff_backup", "failover ok", 10, 5, 0),
        abort_after_chunks: false,
    })
    .await;

    // 3. OAuth mock for 24 KiB auto-zstd (>= 16 KiB) + large >2KB models manifest for precompressed br/gzip test
    let (oauth_url, oauth_mock) = spawn_mock_upstream(MockAction::JsonOk {
        body: ok_response_json("resp_zstd_16k", "gpt-5.4", 20, 5, 0),
        headers: vec![],
        delay_ms: 0,
    })
    .await;
    let big_manifest = json!({
        "models": (0..40).map(|i| json!({
            "slug": format!("gpt-5.{i}"),
            "display_name": format!("GPT-5.{i} High Speed"),
            "description": "Precompressed zero-copy manifest entry verifying single-pass br/gzip without double encoding",
            "visibility": "list",
            "supported_in_api": true,
            "priority": i
        })).collect::<Vec<_>>()
    });
    let (models_url, _models_mock) = spawn_mock_upstream(MockAction::JsonOk {
        body: big_manifest,
        headers: vec![],
        delay_ms: 0,
    })
    .await;

    let env = TestEnv::setup_with_overrides(TestUpstreamOverrides {
        codex_responses_url: Some(format!("{oauth_url}/backend-api/codex/responses")),
        codex_models_url: Some(format!("{models_url}/backend-api/codex/models")),
        ..Default::default()
    })
    .await;
    {
        let mut s = (**env.state.settings.load()).clone();
        s.scheduler.weighted_enabled = false;
        s.codex_client.first_output_timeout_seconds = 5;
        s.models_cache.min_codex_models = 1;
        s.models_cache.min_visible_codex_models = 1;
        env.state.settings.store(Arc::new(s));
    }

    // 4. Non-high-reasoning SSE upstream that emits created + in_progress and then hangs forever:
    //    must progressively commit at ~1.2s and abort at configured first_output_timeout (5s), NOT 120s!
    let (sse_hang_url, _sse_hang_mock) = spawn_mock_upstream(MockAction::Sse {
        headers: vec![],
        chunks: vec![
            (
                0,
                Bytes::from_static(
                    b"event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_sse_hang\"}}\n\n\
event: response.in_progress\ndata: {\"type\":\"response.in_progress\",\"response\":{\"id\":\"resp_sse_hang\"}}\n\n",
                ),
            ),
            (
                20_000,
                Bytes::from_static(
                    b"event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"too late\"}\n\n",
                ),
            ),
        ],
        abort_after_chunks: false,
    })
    .await;

    // 5. Real WS mock upstreams for progressive commit, 50ms failover, and 5s post-commit first-output timeout
    use axum::extract::ws::{Message as AxumWsMsg, WebSocketUpgrade};
    use futures_util::StreamExt as _;
    use wreq::ws::message::Message as WreqWsMsg;

    let spawn_ws_mock = |mode: &'static str| async move {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new().route(
            "/v1/responses",
            axum::routing::get(move |ws: WebSocketUpgrade| async move {
                ws.on_upgrade(move |mut socket| async move {
                    while let Some(Ok(AxumWsMsg::Text(_))) = socket.recv().await {
                        match mode {
                            "progressive_ok" => {
                                let _ = socket
                                    .send(AxumWsMsg::Text(
                                        json!({"type":"response.created","response":{"id":"resp_ws_prog","model":"gpt-5.4"}})
                                            .to_string()
                                            .into(),
                                    ))
                                    .await;
                                let _ = socket
                                    .send(AxumWsMsg::Text(
                                        json!({"type":"response.in_progress","response":{"id":"resp_ws_prog"}})
                                            .to_string()
                                            .into(),
                                    ))
                                    .await;
                                let _ = socket
                                    .send(AxumWsMsg::Text(
                                        json!({"type":"response.output_item.added","item":{"id":"rs_ws","type":"reasoning","summary":[]}})
                                            .to_string()
                                            .into(),
                                    ))
                                    .await;
                                // MOCK-LATENCY: hold 3.2s before first semantic delta
                                tokio::time::sleep(std::time::Duration::from_millis(3200)).await;
                                let _ = socket
                                    .send(AxumWsMsg::Text(
                                        json!({"type":"response.output_text.delta","delta":"ws progressive ok"})
                                            .to_string()
                                            .into(),
                                    ))
                                    .await;
                                let _ = socket
                                    .send(AxumWsMsg::Text(
                                        json!({"type":"response.completed","response":{"id":"resp_ws_prog","model":"gpt-5.4","usage":{"input_tokens":12,"output_tokens":6}}})
                                            .to_string()
                                            .into(),
                                    ))
                                    .await;
                            }
                            "fail_fast_50ms" => {
                                let _ = socket
                                    .send(AxumWsMsg::Text(
                                        json!({"type":"response.created","response":{"id":"resp_ws_ff"}})
                                            .to_string()
                                            .into(),
                                    ))
                                    .await;
                                let _ = socket
                                    .send(AxumWsMsg::Text(
                                        json!({"type":"response.in_progress","response":{"id":"resp_ws_ff"}})
                                            .to_string()
                                            .into(),
                                    ))
                                    .await;
                                // MOCK-LATENCY: emit capacity shed 50ms later inside 1.2s grace
                                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                                let _ = socket
                                    .send(AxumWsMsg::Text(
                                        json!({"type":"error","error":{"code":"server_is_overloaded","message":"busy"}})
                                            .to_string()
                                            .into(),
                                    ))
                                    .await;
                                break;
                            }
                            "backup_ok" => {
                                let _ = socket
                                    .send(AxumWsMsg::Text(
                                        json!({"type":"response.output_text.delta","delta":"ws failover ok"})
                                            .to_string()
                                            .into(),
                                    ))
                                    .await;
                                let _ = socket
                                    .send(AxumWsMsg::Text(
                                        json!({"type":"response.completed","response":{"id":"resp_ws_bk","model":"gpt-5.4","usage":{"input_tokens":10,"output_tokens":4}}})
                                            .to_string()
                                            .into(),
                                    ))
                                    .await;
                            }
                            "progressive_hang" => {
                                let _ = socket
                                    .send(AxumWsMsg::Text(
                                        json!({"type":"response.created","response":{"id":"resp_ws_hang"}})
                                            .to_string()
                                            .into(),
                                    ))
                                    .await;
                                let _ = socket
                                    .send(AxumWsMsg::Text(
                                        json!({"type":"response.in_progress","response":{"id":"resp_ws_hang"}})
                                            .to_string()
                                            .into(),
                                    ))
                                    .await;
                                // MOCK-LATENCY: hang well past configured 5s first_output_timeout
                                tokio::time::sleep(std::time::Duration::from_secs(20)).await;
                                break;
                            }
                            _ => break,
                        }
                    }
                })
            }),
        );
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{addr}"), handle)
    };

    let (ws_prog_base, h_ws_prog) = spawn_ws_mock("progressive_ok").await;
    let (ws_ff_base, h_ws_ff) = spawn_ws_mock("fail_fast_50ms").await;
    let (ws_bk_base, h_ws_bk) = spawn_ws_mock("backup_ok").await;
    let (ws_hang_base, h_ws_hang) = spawn_ws_mock("progressive_hang").await;

    let g_prog = env.create_group("prog-sse-pool", GroupOpts::default()).await;
    let g_ff = env.create_group("prog-ff-pool", GroupOpts::default()).await;
    let g_sse_hang = env.create_group("prog-sse-hang-pool", GroupOpts::default()).await;
    let g_ws_prog = env.create_group("prog-ws-pool", GroupOpts::default()).await;
    let g_ws_ff = env.create_group("prog-ws-ff-pool", GroupOpts::default()).await;
    let g_ws_hang = env.create_group("prog-ws-hang-pool", GroupOpts::default()).await;
    let g_oauth = env
        .create_group(
            "prog-oauth-pool",
            GroupOpts {
                require_oauth_only: true,
                ..Default::default()
            },
        )
        .await;
    let tid = env
        .create_team(
            "ProgTeam",
            "prog-team",
            &[g_prog, g_ff, g_sse_hang, g_ws_prog, g_ws_ff, g_ws_hang, g_oauth],
        )
        .await;
    let uid = env
        .create_user(
            "prog@corp.test",
            tid,
            "active",
            None,
            Some(Decimal::from(100)),
            None,
            20,
            None,
        )
        .await;
    let k_prog = "sk-prog-sse-11111111111111111111";
    let k_ff = "sk-prog-ff-222222222222222222222";
    let k_oauth = "sk-prog-oa-333333333333333333333";
    let k_sse_hang = "sk-prog-sh-444444444444444444444";
    let k_ws_prog = "sk-prog-wp-555555555555555555555";
    let k_ws_ff = "sk-prog-wf-666666666666666666666";
    let k_ws_hang = "sk-prog-wh-777777777777777777777";
    for (g, k) in [
        (g_prog, k_prog),
        (g_ff, k_ff),
        (g_oauth, k_oauth),
        (g_sse_hang, k_sse_hang),
        (g_ws_prog, k_ws_prog),
        (g_ws_ff, k_ws_ff),
        (g_ws_hang, k_ws_hang),
    ] {
        env.create_api_key(uid, g, k, "active", None, None, json!([]), json!([]))
            .await;
    }

    env.create_account(
        "prog-acc",
        "apikey",
        json!({"api_key": "sk-p", "base_url": prog_url}),
        json!({}),
        1,
        5,
        None,
        &[g_prog],
    )
    .await;
    env.create_account(
        "ff-acc-1",
        "apikey",
        json!({"api_key": "sk-f1", "base_url": fail_fast_url}),
        json!({}),
        1,
        5,
        None,
        &[g_ff],
    )
    .await;
    env.create_account(
        "ff-acc-2",
        "apikey",
        json!({"api_key": "sk-f2", "base_url": backup_url}),
        json!({}),
        10,
        5,
        None,
        &[g_ff],
    )
    .await;
    env.create_account(
        "sse-hang-acc",
        "apikey",
        json!({"api_key": "sk-sh", "base_url": sse_hang_url}),
        json!({}),
        1,
        5,
        None,
        &[g_sse_hang],
    )
    .await;
    env.create_account(
        "ws-prog-acc",
        "apikey",
        json!({"api_key": "sk-wp", "base_url": ws_prog_base}),
        json!({}),
        1,
        5,
        None,
        &[g_ws_prog],
    )
    .await;
    env.create_account(
        "ws-ff-acc-1",
        "apikey",
        json!({"api_key": "sk-wf1", "base_url": ws_ff_base}),
        json!({}),
        1,
        5,
        None,
        &[g_ws_ff],
    )
    .await;
    env.create_account(
        "ws-ff-acc-2",
        "apikey",
        json!({"api_key": "sk-wf2", "base_url": ws_bk_base}),
        json!({}),
        10,
        5,
        None,
        &[g_ws_ff],
    )
    .await;
    env.create_account(
        "ws-hang-acc",
        "apikey",
        json!({"api_key": "sk-wh", "base_url": ws_hang_base}),
        json!({}),
        1,
        5,
        None,
        &[g_ws_hang],
    )
    .await;
    env.create_account(
        "oauth-16k-acc",
        "oauth",
        json!({
            "access_token": "tok-16k",
            "refresh_token": "rt-16k",
            "chatgpt_account_id": "org-16k"
        }),
        json!({}),
        1,
        5,
        None,
        &[g_oauth],
    )
    .await;
    env.state.reload_scheduler_snapshot().await;

    let ws_client = wreq::Client::builder().no_proxy().build().unwrap();
    let gw_ws_url = format!("ws://{}/v1/responses", env.server_addr);

    // Run timed SSE & WS scenarios concurrently so total test wall time stays ~6s!
    let app_prog = env.app.clone();
    let app_hang = env.app.clone();
    let ws_c1 = ws_client.clone();
    let ws_c2 = ws_client.clone();
    let ws_c3 = ws_client.clone();
    let gw_ws1 = gw_ws_url.clone();
    let gw_ws2 = gw_ws_url.clone();
    let gw_ws3 = gw_ws_url.clone();

    let (
        (header_elapsed, body_prog_str),
        (sse_hang_elapsed, sse_hang_body),
        (ws_first_frame_elapsed, ws_prog_frames),
        ws_ff_frames,
        (ws_hang_first_elapsed, ws_hang_total_elapsed, ws_hang_frames),
    ) = tokio::join!(
        async move {
            let t = std::time::Instant::now();
            let req = Request::builder()
                .method(Method::POST)
                .uri("/v1/responses")
                .header(header::USER_AGENT, CODEX_UA)
                .header(header::AUTHORIZATION, format!("Bearer {k_prog}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gpt-5.4",
                        "stream": true,
                        "reasoning": {"effort": "high"},
                        "input": "reason deeply"
                    })
                    .to_string(),
                ))
                .unwrap();
            let resp = app_prog.oneshot(req).await.unwrap();
            let elapsed = t.elapsed();
            assert_eq!(resp.status(), StatusCode::OK);
            let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
                .await
                .unwrap();
            (elapsed, String::from_utf8_lossy(&bytes).into_owned())
        },
        async move {
            // Non-high-reasoning SSE progressive commit must still obey 5s first_output_timeout (NOT 120s)
            let t = std::time::Instant::now();
            let req = Request::builder()
                .method(Method::POST)
                .uri("/v1/responses")
                .header(header::USER_AGENT, CODEX_UA)
                .header(header::AUTHORIZATION, format!("Bearer {k_sse_hang}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gpt-5.4",
                        "stream": true,
                        "input": "normal effort hang"
                    })
                    .to_string(),
                ))
                .unwrap();
            let resp = app_hang.oneshot(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
                .await
                .unwrap();
            (t.elapsed(), String::from_utf8_lossy(&bytes).into_owned())
        },
        async move {
            let mut ws = ws_c1
                .websocket(&gw_ws1)
                .header("User-Agent", CODEX_UA)
                .header("Authorization", format!("Bearer {k_ws_prog}"))
                .send()
                .await
                .unwrap()
                .into_websocket()
                .await
                .unwrap();
            let t = std::time::Instant::now();
            ws.send(WreqWsMsg::text(
                json!({"type": "response.create", "model": "gpt-5.4", "input": "ws prog"})
                    .to_string(),
            ))
            .await
            .unwrap();
            let mut first_elapsed = None;
            let mut frames = Vec::new();
            while let Some(Ok(WreqWsMsg::Text(txt))) = ws.next().await {
                if first_elapsed.is_none() {
                    first_elapsed = Some(t.elapsed());
                }
                let s = txt.to_string();
                let done = s.contains("response.completed");
                frames.push(s);
                if done {
                    break;
                }
            }
            (first_elapsed.expect("ws progressive frames"), frames)
        },
        async move {
            let mut ws = ws_c2
                .websocket(&gw_ws2)
                .header("User-Agent", CODEX_UA)
                .header("Authorization", format!("Bearer {k_ws_ff}"))
                .send()
                .await
                .unwrap()
                .into_websocket()
                .await
                .unwrap();
            ws.send(WreqWsMsg::text(
                json!({"type": "response.create", "model": "gpt-5.4", "input": "ws ff"})
                    .to_string(),
            ))
            .await
            .unwrap();
            let mut frames = Vec::new();
            while let Some(Ok(WreqWsMsg::Text(txt))) = ws.next().await {
                let s = txt.to_string();
                let done = s.contains("response.completed") || s.contains("\"type\":\"error\"");
                frames.push(s);
                if done {
                    break;
                }
            }
            frames
        },
        async move {
            let mut ws = ws_c3
                .websocket(&gw_ws3)
                .header("User-Agent", CODEX_UA)
                .header("Authorization", format!("Bearer {k_ws_hang}"))
                .send()
                .await
                .unwrap()
                .into_websocket()
                .await
                .unwrap();
            let t = std::time::Instant::now();
            ws.send(WreqWsMsg::text(
                json!({"type": "response.create", "model": "gpt-5.4", "input": "ws hang"})
                    .to_string(),
            ))
            .await
            .unwrap();
            let mut first_elapsed = None;
            let mut frames = Vec::new();
            while let Some(Ok(WreqWsMsg::Text(txt))) = ws.next().await {
                if first_elapsed.is_none() {
                    first_elapsed = Some(t.elapsed());
                }
                let s = txt.to_string();
                let is_err = s.contains("\"type\":\"error\"");
                frames.push(s);
                if is_err {
                    break;
                }
            }
            (first_elapsed.expect("ws hang progress frame"), t.elapsed(), frames)
        },
    );

    // Assert Test 1: Progressive SSE commit returns HTTP 200 headers well before 3.5s delta
    assert!(
        header_elapsed < std::time::Duration::from_millis(2600),
        "progressive SSE commit must return HTTP 200 headers within ~1.2s grace instead of waiting 3.5s+; took {:?}",
        header_elapsed
    );
    assert!(body_prog_str.contains("response.output_item.added"));
    assert!(body_prog_str.contains("fast commit ok"));

    // Assert Test 1b: Non-high-reasoning SSE progressive commit respects 5s first_output_timeout (NOT 120s)
    assert!(
        sse_hang_elapsed < std::time::Duration::from_secs(9),
        "non-high-reasoning SSE progressive commit must time out at ~5s, NOT 120s; took {:?}",
        sse_hang_elapsed
    );
    assert!(sse_hang_body.contains("response.in_progress"));
    assert!(
        sse_hang_body.contains("UPSTREAM_SSE_FIRST_OUTPUT_TIMEOUT"),
        "expected UPSTREAM_SSE_FIRST_OUTPUT_TIMEOUT in SSE hang body: {sse_hang_body}"
    );

    // Assert Test 1c: WS progressive commit flushes progress frames within ~1.2s and finishes cleanly
    assert!(
        ws_first_frame_elapsed < std::time::Duration::from_millis(2600),
        "WS progressive commit must flush before 3.2s delta; took {:?}",
        ws_first_frame_elapsed
    );
    let ws_prog_joined = ws_prog_frames.join("\n");
    assert!(ws_prog_joined.contains("response.output_item.added"));
    assert!(ws_prog_joined.contains("ws progressive ok"));

    // Assert Test 1d: WS 50ms in-stream error fails over cleanly inside 1.2s grace
    let ws_ff_joined = ws_ff_frames.join("\n");
    assert!(
        ws_ff_joined.contains("ws failover ok"),
        "expected WS transparent failover to backup account: {ws_ff_joined}"
    );

    // Assert Test 1e: WS progressive commit followed by hang aborts at 5s with UPSTREAM_WS_FIRST_OUTPUT_TIMEOUT (NOT 300s idle)
    assert!(
        ws_hang_first_elapsed < std::time::Duration::from_millis(2600),
        "WS hang should still flush progress frames at ~1.2s; took {:?}",
        ws_hang_first_elapsed
    );
    assert!(
        ws_hang_total_elapsed < std::time::Duration::from_secs(9),
        "WS progressive commit hang must abort at ~5s first_output_timeout, NOT 300s idle; took {:?}",
        ws_hang_total_elapsed
    );
    let ws_hang_joined = ws_hang_frames.join("\n");
    assert!(ws_hang_joined.contains("response.in_progress"));
    assert!(
        ws_hang_joined.contains("UPSTREAM_WS_FIRST_OUTPUT_TIMEOUT"),
        "expected UPSTREAM_WS_FIRST_OUTPUT_TIMEOUT frame, got: {ws_hang_joined}"
    );
    assert!(!ws_hang_joined.contains("UPSTREAM_WS_IDLE_TIMEOUT"));

    // Test 2: Instant SSE error 50ms after reasoning placeholder still fails over transparently
    let (st_ff, _, body_ff) = send_req(
        &env.app,
        Method::POST,
        "/v1/responses",
        &[
            ("user-agent", CODEX_UA),
            ("authorization", &format!("Bearer {k_ff}")),
            ("content-type", "application/json"),
        ],
        Bytes::from(
            json!({
                "model": "gpt-5.4",
                "stream": true,
                "reasoning": {"effort": "high"},
                "input": "fail fast"
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(st_ff, StatusCode::OK);
    assert!(
        String::from_utf8_lossy(&body_ff).contains("failover ok"),
        "expected transparent failover to backup account inside 1.2s grace"
    );

    // Test 3: 24 KiB OAuth request (>= 16 KiB AUTO_ZSTD_MIN_BYTES) auto-compresses with zstd
    let pad_24k = "z".repeat(24 * 1024);
    let (st_z, _, _) = send_req(
        &env.app,
        Method::POST,
        "/v1/responses",
        &[
            ("user-agent", CODEX_UA),
            ("authorization", &format!("Bearer {k_oauth}")),
            ("content-type", "application/json"),
        ],
        Bytes::from(json!({"model": "gpt-5.4", "stream": false, "input": pad_24k}).to_string()),
    )
    .await;
    assert_eq!(st_z, StatusCode::OK);
    {
        let rec = oauth_mock.recorded.lock().await;
        assert_eq!(rec.len(), 1);
        assert_eq!(
            rec[0].header("content-encoding"),
            Some("zstd"),
            "24 KiB OAuth body must auto-compress via zstd"
        );
    }

    // Test 4: /backend-api/codex/models serves single-pass precompressed br, gzip, and zstd
    // (including `zstd, identity;q=0` without CompressionLayer 406 interference!)
    for (accept_hdr, expected_enc) in [
        ("br", "br"),
        ("gzip", "gzip"),
        ("zstd", "zstd"),
        ("zstd, identity;q=0", "zstd"),
    ] {
        let req_m = Request::builder()
            .method(Method::GET)
            .uri("/backend-api/codex/models")
            .header(header::USER_AGENT, CODEX_UA)
            .header(header::AUTHORIZATION, format!("Bearer {k_oauth}"))
            .header(header::ACCEPT_ENCODING, accept_hdr)
            .body(Body::empty())
            .unwrap();
        let resp_m = env.app.clone().oneshot(req_m).await.unwrap();
        assert_eq!(
            resp_m.status(),
            StatusCode::OK,
            "Accept-Encoding: {accept_hdr} must return 200 OK"
        );
        assert_eq!(
            resp_m
                .headers()
                .get(header::CONTENT_ENCODING)
                .and_then(|v| v.to_str().ok()),
            Some(expected_enc)
        );
        assert_eq!(
            resp_m
                .headers()
                .get(header::VARY)
                .and_then(|v| v.to_str().ok()),
            Some("Authorization, x-api-key, Accept-Encoding")
        );
        let compressed = axum::body::to_bytes(resp_m.into_body(), 2 * 1024 * 1024)
            .await
            .unwrap();
        let decoded = match expected_enc {
            "br" => {
                let mut out = Vec::new();
                let mut dec = brotli::Decompressor::new(compressed.as_ref(), 4096);
                std::io::Read::read_to_end(&mut dec, &mut out).unwrap();
                out
            }
            "gzip" => {
                let mut out = Vec::new();
                let mut dec = flate2::read::GzDecoder::new(compressed.as_ref());
                std::io::Read::read_to_end(&mut dec, &mut out).unwrap();
                out
            }
            "zstd" => zstd::stream::decode_all(compressed.as_ref()).unwrap(),
            _ => unreachable!(),
        };
        let parsed: Value = serde_json::from_slice(&decoded)
            .unwrap_or_else(|e| panic!("single-pass {expected_enc} decode failed: {e}"));
        assert_eq!(parsed["models"].as_array().map(|a| a.len()), Some(40));
    }

    // Verify ops_error_logs recorded exact WS first-output timeout (504 + first semantic output internal_message, NOT idle timeout)
    env.state.batcher.flush_now().await.unwrap();
    let ws_err_msgs: Vec<(i32, String)> = sqlx::query_as(
        "SELECT status_code, internal_message FROM ops_error_logs WHERE group_id = $1 AND status_code = 504",
    )
    .bind(g_ws_hang)
    .fetch_all(&env.state.db)
    .await
    .unwrap();
    assert!(
        ws_err_msgs
            .iter()
            .any(|(st, msg)| *st == 504 && msg.contains("first semantic output")),
        "ops_error_logs must record 504 WS first-output timeout after progressive commit, got: {ws_err_msgs:?}"
    );
    assert!(
        ws_err_msgs
            .iter()
            .all(|(_, msg)| !msg.contains("waiting for next event")),
        "ops_error_logs must NOT misclassify progressive-commit WS timeout as idle timeout: {ws_err_msgs:?}"
    );

    h_ws_prog.abort();
    h_ws_ff.abort();
    h_ws_bk.abort();
    h_ws_hang.abort();
    env.shutdown().await;
}

#[tokio::test]
async fn test_inbound_zstd_gzip_decompression_and_zip_bomb_guard() {
    use std::io::Write;

    let _lock = TEST_MUTEX.lock().await;
    let env = TestEnv::setup().await;

    let (up_base, up_state) = spawn_mock_upstream(MockAction::Sse {
        headers: vec![],
        chunks: ok_sse_chunks("resp_zstd_ok", "decompressed-ok", 12, 4, 0),
        abort_after_chunks: false,
    })
    .await;

    let gid = env.create_group("zstd-ingress-grp", GroupOpts::default()).await;
    let tid = env.create_team("ZstdTeam", "zstd-team", &[gid]).await;
    let uid = env
        .create_user(
            "zstd-ingress@apicloud.test",
            tid,
            "active",
            Some(Decimal::from(50)),
            Some(Decimal::from(100)),
            None,
            5,
            None,
        )
        .await;
    let _aid = env
        .create_account(
            "zstd-ingress-acc",
            "apikey",
            json!({ "api_key": "sk-up-zstd-test", "base_url": up_base }),
            json!({}),
            1,
            10,
            None,
            &[gid],
        )
        .await;
    let raw_key = "sk-test-zstd-ingress-11111111111111";
    let _kid = env
        .create_api_key(uid, gid, raw_key, "active", None, None, json!([]), json!([]))
        .await;
    let auth = format!("Bearer {raw_key}");

    // 1. Zstd-compressed POST /v1/responses/input_tokens succeeds
    let tok_json = serde_json::to_vec(&json!({
        "model": "gpt-5.4",
        "input": "hello zstd compressed input tokens payload"
    }))
    .unwrap();
    let tok_zstd = Bytes::from(zstd::stream::encode_all(&tok_json[..], 1).unwrap());
    let (st, _, raw) = send_req(
        &env.app,
        Method::POST,
        "/v1/responses/input_tokens",
        &[
            ("user-agent", CODEX_UA),
            ("authorization", &auth),
            ("content-type", "application/json"),
            ("content-encoding", "zstd"),
        ],
        tok_zstd,
    )
    .await;
    let raw_str = String::from_utf8_lossy(&raw);
    assert_eq!(st, StatusCode::OK, "zstd input_tokens failed: {raw_str}");
    let v: Value = serde_json::from_slice(&raw).unwrap();
    assert!(v["input_tokens"].as_i64().unwrap_or(0) > 0);

    // 2. Zstd-compressed POST /v1/responses reaches upstream decompressed & streams response cleanly
    let resp_json = serde_json::to_vec(&json!({
        "model": "gpt-5.4",
        "stream": true,
        "instructions": "test",
        "input": [{"role": "user", "content": [{"type": "input_text", "text": "hi via zstd"}]}]
    }))
    .unwrap();
    let resp_zstd = Bytes::from(zstd::stream::encode_all(&resp_json[..], 1).unwrap());
    let (st, _, sse_body) = send_req(
        &env.app,
        Method::POST,
        "/v1/responses",
        &[
            ("user-agent", CODEX_UA),
            ("authorization", &auth),
            ("content-type", "application/json"),
            ("content-encoding", "identity, zstd"),
        ],
        resp_zstd,
    )
    .await;
    let sse_str = String::from_utf8_lossy(&sse_body);
    assert_eq!(st, StatusCode::OK, "zstd /v1/responses failed: {sse_str}");
    assert!(sse_str.contains("decompressed-ok"), "{sse_str}");

    let rec = up_state.recorded_requests().await;
    assert_eq!(rec.len(), 1);
    assert!(
        !rec[0]
            .headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("content-encoding")),
        "upstream apikey request must NOT forward raw inbound Content-Encoding: {:?}",
        rec[0].headers
    );
    let up_body: Value = serde_json::from_slice(&rec[0].body).unwrap();
    assert_eq!(up_body["model"], "gpt-5.4");

    // 3. Gzip (x-gzip alias) POST /v1/chat/completions succeeds
    let chat_json = serde_json::to_vec(&json!({
        "model": "gpt-5.4",
        "stream": true,
        "messages": [{"role": "user", "content": "hi via x-gzip"}]
    }))
    .unwrap();
    let mut chat_gz = Vec::new();
    {
        let mut enc = flate2::write::GzEncoder::new(&mut chat_gz, flate2::Compression::fast());
        enc.write_all(&chat_json).unwrap();
        enc.finish().unwrap();
    }
    let (st, _, chat_sse) = send_req(
        &env.app,
        Method::POST,
        "/v1/chat/completions",
        &[
            ("user-agent", CODEX_UA),
            ("authorization", &auth),
            ("content-type", "application/json"),
            ("content-encoding", "x-gzip"),
        ],
        Bytes::from(chat_gz),
    )
    .await;
    let chat_str = String::from_utf8_lossy(&chat_sse);
    assert_eq!(st, StatusCode::OK, "x-gzip chat/completions failed: {chat_str}");
    assert!(chat_str.contains("decompressed-ok"), "{chat_str}");

    // 4. Zip bomb (3 MiB zeroes compressed to <1 KiB vs TestEnv max_body_size_bytes = 2 MiB) -> 413 PAYLOAD_TOO_LARGE
    let bomb_raw = vec![0u8; 3 * 1024 * 1024];
    let zstd_bomb = Bytes::from(zstd::stream::encode_all(&bomb_raw[..], 3).unwrap());
    assert!(zstd_bomb.len() < 4096);
    let (st, _, raw) = send_req(
        &env.app,
        Method::POST,
        "/v1/responses",
        &[
            ("user-agent", CODEX_UA),
            ("authorization", &auth),
            ("content-type", "application/json"),
            ("content-encoding", "zstd"),
        ],
        zstd_bomb,
    )
    .await;
    let raw_str = String::from_utf8_lossy(&raw);
    assert_eq!(st, StatusCode::PAYLOAD_TOO_LARGE, "{raw_str}");
    let v: Value = serde_json::from_slice(&raw).unwrap();
    assert_eq!(v["error"]["code"], "PAYLOAD_TOO_LARGE");

    // 5. Unsupported / stacked Content-Encoding -> 415 UNSUPPORTED_CONTENT_ENCODING
    for bad_ce in ["br", "zstd, gzip"] {
        let (st, _, raw) = send_req(
            &env.app,
            Method::POST,
            "/v1/responses",
            &[
                ("user-agent", CODEX_UA),
                ("authorization", &auth),
                ("content-type", "application/json"),
                ("content-encoding", bad_ce),
            ],
            Bytes::from_static(b"{}"),
        )
        .await;
        let raw_str = String::from_utf8_lossy(&raw);
        assert_eq!(st, StatusCode::UNSUPPORTED_MEDIA_TYPE, "ce={bad_ce}: {raw_str}");
        let v: Value = serde_json::from_slice(&raw).unwrap();
        assert_eq!(v["error"]["code"], "UNSUPPORTED_CONTENT_ENCODING");
    }

    // 6. Corrupted zstd payload -> 400 INVALID_CONTENT_ENCODING; unauthenticated stays 401 before decompression
    let (st, _, raw) = send_req(
        &env.app,
        Method::POST,
        "/v1/responses",
        &[
            ("user-agent", CODEX_UA),
            ("authorization", &auth),
            ("content-type", "application/json"),
            ("content-encoding", "zstd"),
        ],
        Bytes::from_static(b"not-a-valid-zstd-stream"),
    )
    .await;
    let raw_str = String::from_utf8_lossy(&raw);
    assert_eq!(st, StatusCode::BAD_REQUEST, "{raw_str}");
    let v: Value = serde_json::from_slice(&raw).unwrap();
    assert_eq!(v["error"]["code"], "INVALID_CONTENT_ENCODING");

    let (st_unauth, _, _) = send_req(
        &env.app,
        Method::POST,
        "/v1/responses",
        &[
            ("user-agent", CODEX_UA),
            ("content-type", "application/json"),
            ("content-encoding", "zstd"),
        ],
        Bytes::from_static(b"not-a-valid-zstd-stream"),
    )
    .await;
    assert_eq!(st_unauth, StatusCode::UNAUTHORIZED);

    // 7. Oversized streamed body without Content-Length hits GatewayBytes -> JSON 413 PAYLOAD_TOO_LARGE (never text/plain)
    let big_chunks = futures_util::stream::iter(vec![
        Ok::<Bytes, std::io::Error>(Bytes::from(vec![b'a'; 1024 * 1024 + 512])),
        Ok::<Bytes, std::io::Error>(Bytes::from(vec![b'b'; 1024 * 1024 + 512])),
    ]);
    let streamed_req = Request::builder()
        .method(Method::POST)
        .uri("/v1/responses")
        .header("user-agent", CODEX_UA)
        .header("authorization", &auth)
        .header("content-type", "application/json")
        .body(Body::from_stream(big_chunks))
        .unwrap();
    let streamed_resp = env.app.clone().oneshot(streamed_req).await.unwrap();
    assert_eq!(streamed_resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert!(
        streamed_resp
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|ct| ct.contains("application/json")),
        "streamed 413 without Content-Length must return JSON envelope"
    );
    let streamed_bytes = axum::body::to_bytes(streamed_resp.into_body(), 64 * 1024)
        .await
        .unwrap();
    let streamed_json: Value = serde_json::from_slice(&streamed_bytes).unwrap();
    assert_eq!(streamed_json["error"]["code"], "PAYLOAD_TOO_LARGE");

    env.shutdown().await;
}

#[tokio::test]
async fn test_models_etag_aligned_with_responses_and_v1_usage_me_contract() {
    use axum::routing::any;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let models_ver = Arc::new(AtomicUsize::new(1));
    let mv_resp = models_ver.clone();
    let resp_router = Router::new().route(
        "/backend-api/codex/responses",
        any(move || {
            let v = mv_resp.load(Ordering::SeqCst);
            async move {
                let body = json!({
                    "id": format!("resp_etag_{v}"),
                    "model": "gpt-5.4",
                    "status": "completed",
                    "output": [],
                    "usage": {"input_tokens": 10, "output_tokens": 5}
                });
                let mut hdrs = axum::http::HeaderMap::new();
                hdrs.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
                if v == 10 {
                    // Per-model singular `x-model-etag` ONLY (no catalog `x-models-etag`):
                    // must be preserved untouched and must never trigger catalog refresh.
                    hdrs.insert(
                        header::HeaderName::from_static("x-model-etag"),
                        HeaderValue::from_static("\"only-per-model-etag-v10\""),
                    );
                } else {
                    hdrs.insert(
                        header::HeaderName::from_static("x-models-etag"),
                        HeaderValue::from_str(&format!("\"upstream-chatgpt-etag-v{v}\"")).unwrap(),
                    );
                    hdrs.insert(
                        header::HeaderName::from_static("x-model-etag"),
                        HeaderValue::from_str(&format!("\"upstream-singular-v{v}\"")).unwrap(),
                    );
                }
                (StatusCode::OK, hdrs, body.to_string())
            }
        }),
    );
    let resp_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let resp_addr = resp_listener.local_addr().unwrap();
    let _resp_srv = tokio::spawn(async move {
        let _ = axum::serve(resp_listener, resp_router).await;
    });

    let models_fetches = Arc::new(AtomicUsize::new(0));
    let models_body_rev = Arc::new(AtomicUsize::new(1));
    let mf_srv = models_fetches.clone();
    let mbr_srv = models_body_rev.clone();
    let models_router = Router::new().route(
        "/backend-api/codex/models",
        any(move || {
            let cnt = mf_srv.clone();
            let rev = mbr_srv.load(Ordering::SeqCst);
            async move {
                let _ = cnt.fetch_add(1, Ordering::SeqCst);
                let mut models = Vec::new();
                for i in 0..8 {
                    models.push(json!({
                        "slug": format!("gpt-5.4-v{rev}-{i}"),
                        "display_name": format!("GPT-5.4 v{rev} #{i} {}", "x".repeat(160)),
                        "visibility": "list",
                        "supported_in_api": true
                    }));
                }
                (
                    StatusCode::OK,
                    [(header::CONTENT_TYPE, "application/json")],
                    json!({"models": models}).to_string(),
                )
            }
        }),
    );
    let models_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let models_addr = models_listener.local_addr().unwrap();
    let _models_srv = tokio::spawn(async move {
        let _ = axum::serve(models_listener, models_router).await;
    });

    let env = TestEnv::setup_with_overrides(TestUpstreamOverrides {
        codex_responses_url: Some(format!("http://{resp_addr}/backend-api/codex/responses")),
        codex_models_url: Some(format!("http://{models_addr}/backend-api/codex/models")),
        ..Default::default()
    })
    .await;
    {
        let mut s = (**env.state.settings.load()).clone();
        s.scheduler.weighted_enabled = false;
        s.models_cache.min_codex_models = 1;
        s.models_cache.min_visible_codex_models = 1;
        // Isolate shared Redis raw manifest key (`models:codex:raw:*`) from parallel tests using default `0.180.0`.
        s.codex_client.canonical_client_version = "0.180.99".into();
        env.state.settings.store(Arc::new(s));
    }
    {
        let mut rconn = env.state.redis.manager();
        let _: Result<i64, _> = redis::cmd("DEL")
            .arg("models:codex:raw:0.180.99")
            .query_async(&mut rconn)
            .await;
    }

    let gid = env.create_group("etag-me-pool", GroupOpts::default()).await;
    let tid = env.create_team("EtagMeTeam", "etag-me-team", &[gid]).await;
    let uid = env
        .create_user(
            "etagme@corp.test",
            tid,
            "active",
            None,
            Some(Decimal::from(500)),
            None,
            10,
            None,
        )
        .await;
    let key1 = "sk-etagme-k1-111111111111111111111";
    let key2 = "sk-etagme-k2-222222222222222222222";
    let auth1 = format!("Bearer {key1}");
    let kid1 = env
        .create_api_key(uid, gid, key1, "active", None, None, json!([]), json!([]))
        .await;
    let _kid2 = env
        .create_api_key(uid, gid, key2, "active", None, None, json!([]), json!([]))
        .await;
    let _aid = env
        .create_account(
            "etag-oauth-1",
            "oauth",
            json!({
                "access_token": "tok-etag-1",
                "refresh_token": "rt-etag-1",
                "expires_at": (Utc::now() + chrono::Duration::hours(2)).to_rfc3339(),
                "chatgpt_account_id": "acct_etag_1"
            }),
            json!({}),
            1,
            10,
            None,
            &[gid],
        )
        .await;

    // 1. Client fetches Codex models with non-canonical client_version & Accept-Encoding: gzip (200 OK -> rep_etag)
    let (m_st, m_hdrs, _) = send_req(
        &env.app,
        Method::GET,
        "/backend-api/codex/models?client_version=0.179.0",
        &[
            ("user-agent", CODEX_UA),
            ("authorization", &auth1),
            ("accept-encoding", "gzip"),
        ],
        Bytes::new(),
    )
    .await;
    assert_eq!(m_st, StatusCode::OK);
    let served_gzip_etag = m_hdrs
        .get(header::ETAG)
        .and_then(|v| v.to_str().ok())
        .expect("GET /models must return ETag")
        .to_string();
    assert!(
        served_gzip_etag.contains("-gzip"),
        "expected gzip representation ETag, got {served_gzip_etag}"
    );

    // 2. Standard SDK GET /v1/models must NOT clobber Codex ETag record for key1
    let (std_st, _, _) = send_req(
        &env.app,
        Method::GET,
        "/v1/models",
        &[("user-agent", CODEX_UA), ("authorization", &auth1)],
        Bytes::new(),
    )
    .await;
    assert_eq!(std_st, StatusCode::OK);

    // 3. POST /v1/responses returns downstream `x-models-etag == served_gzip_etag` (exact byte-for-byte match)
    //    and removes singular `x-model-etag` even when POST carries no Accept-Encoding!
    let (r_st, r_hdrs, _) = send_json(
        &env.app,
        Method::POST,
        "/v1/responses",
        &[("user-agent", CODEX_UA), ("authorization", &auth1)],
        Some(json!({"model": "gpt-5.4", "stream": false, "input": "align check"})),
    )
    .await;
    assert_eq!(r_st, StatusCode::OK);
    assert_eq!(
        r_hdrs.get("x-models-etag").and_then(|v| v.to_str().ok()),
        Some(served_gzip_etag.as_str()),
        "downstream x-models-etag must exactly match client's last served /models ETag"
    );
    assert!(
        r_hdrs.get("x-model-etag").is_none(),
        "singular x-model-etag must be stripped to prevent fallback mismatch"
    );

    // 4. 304 Not Modified path also refreshes last_served_models_etag after cache clear
    env.state.last_served_models_etag.invalidate_all();
    let (m304_st, _, _) = send_req(
        &env.app,
        Method::GET,
        "/backend-api/codex/models?client_version=0.179.0",
        &[
            ("user-agent", CODEX_UA),
            ("authorization", &auth1),
            ("accept-encoding", "gzip"),
            ("if-none-match", &served_gzip_etag),
        ],
        Bytes::new(),
    )
    .await;
    assert_eq!(m304_st, StatusCode::NOT_MODIFIED);
    let (r_st_after_304, r_hdrs_after_304, _) = send_json(
        &env.app,
        Method::POST,
        "/v1/responses",
        &[("user-agent", CODEX_UA), ("authorization", &auth1)],
        Some(json!({"model": "gpt-5.4", "stream": false, "input": "after 304"})),
    )
    .await;
    assert_eq!(r_st_after_304, StatusCode::OK);
    assert_eq!(
        r_hdrs_after_304
            .get("x-models-etag")
            .and_then(|v| v.to_str().ok()),
        Some(served_gzip_etag.as_str()),
        "304 Not Modified must also populate last_served_models_etag"
    );

    // 4b. Prerelease CLI fallback (`0.179.0-alpha.34` -> whole `0.179.0`) resolves exact representation ETag
    //     when `last_served_models_etag` is absent and `Accept-Encoding: gzip` is sent.
    env.state.last_served_models_etag.invalidate_all();
    let (r_pre_st, r_pre_hdrs, _) = send_json(
        &env.app,
        Method::POST,
        "/v1/responses",
        &[
            ("user-agent", "codex_cli_rs/0.179.0-alpha.34 (Mac OS 15.0; arm64)"),
            ("authorization", &auth1),
            ("accept-encoding", "gzip"),
        ],
        Some(json!({"model": "gpt-5.4", "stream": false, "input": "prerelease fallback"})),
    )
    .await;
    assert_eq!(r_pre_st, StatusCode::OK);
    assert_eq!(
        r_pre_hdrs.get("x-models-etag").and_then(|v| v.to_str().ok()),
        Some(served_gzip_etag.as_str()),
        "prerelease CLI version must fall back to stripped whole-version models_l1 key"
    );

    // Restore last_served_models_etag via 304 before testing standalone x-model-etag & unchanged-body churn
    let (m304_st2, _, _) = send_req(
        &env.app,
        Method::GET,
        "/backend-api/codex/models?client_version=0.179.0",
        &[
            ("user-agent", CODEX_UA),
            ("authorization", &auth1),
            ("accept-encoding", "gzip"),
            ("if-none-match", &served_gzip_etag),
        ],
        Bytes::new(),
    )
    .await;
    assert_eq!(m304_st2, StatusCode::NOT_MODIFIED);

    // 4c. Standalone per-model `x-model-etag` (no plural `x-models-etag`) must pass through untouched
    //     without injecting catalog `x-models-etag` and without triggering background `/models` refresh.
    models_ver.store(10, Ordering::SeqCst);
    let fetches_before_singular = models_fetches.load(Ordering::SeqCst);
    let (r_sing_st, r_sing_hdrs, _) = send_json(
        &env.app,
        Method::POST,
        "/v1/responses",
        &[("user-agent", CODEX_UA), ("authorization", &auth1)],
        Some(json!({"model": "gpt-5.4", "stream": false, "input": "singular only"})),
    )
    .await;
    assert_eq!(r_sing_st, StatusCode::OK);
    assert_eq!(
        r_sing_hdrs.get("x-model-etag").and_then(|v| v.to_str().ok()),
        Some("\"only-per-model-etag-v10\""),
        "standalone x-model-etag must be preserved untouched"
    );
    assert!(
        r_sing_hdrs.get("x-models-etag").is_none(),
        "gateway must not inject catalog x-models-etag when upstream sent only per-model x-model-etag"
    );
    assert_eq!(
        models_fetches.load(Ordering::SeqCst),
        fetches_before_singular,
        "standalone x-model-etag must not trigger passive catalog refresh"
    );

    // 4d. Upstream A/B header churn with UNCHANGED manifest bytes must preserve `last_served_models_etag`
    //     and group L1/L2 caches instead of forcing a full-fleet refetch storm.
    models_ver.store(11, Ordering::SeqCst);
    // keep `models_body_rev == 1` (same bytes as initial fetch)
    let (r_ab_st, _, _) = send_json(
        &env.app,
        Method::POST,
        "/v1/responses",
        &[("user-agent", CODEX_UA), ("authorization", &auth1)],
        Some(json!({"model": "gpt-5.4", "stream": false, "input": "ab churn unchanged"})),
    )
    .await;
    assert_eq!(r_ab_st, StatusCode::OK);
    let mut ab_checked = false;
    for _ in 0..150 {
        if models_fetches.load(Ordering::SeqCst) == fetches_before_singular + 1
            && env.state.bg_tasks.is_empty()
        {
            ab_checked = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(ab_checked, "passive probe for changed upstream header must complete");
    let (r_after_ab_st, r_after_ab_hdrs, _) = send_json(
        &env.app,
        Method::POST,
        "/v1/responses",
        &[("user-agent", CODEX_UA), ("authorization", &auth1)],
        Some(json!({"model": "gpt-5.4", "stream": false, "input": "post ab churn"})),
    )
    .await;
    assert_eq!(r_after_ab_st, StatusCode::OK);
    assert_eq!(
        r_after_ab_hdrs.get("x-models-etag").and_then(|v| v.to_str().ok()),
        Some(served_gzip_etag.as_str()),
        "unchanged manifest bytes during passive refresh must NOT wipe last_served_models_etag"
    );

    // 5. Real manifest content change (switch canonical version to bypass 60s hint cooldown cleanly):
    //    first warm `models:codex:raw:0.180.98` with rev=1 so `existing_raw_etag` is `Some(v1_etag)`,
    //    seed baseline `v2` for `0.180.98`, then observe changed `v3` with rev=2 body bytes
    //    -> background passive refresh detects `Some(v1_etag) != Some(v2_etag)` and invalidates L1 + last_served_models_etag
    //    -> subsequent /v1/responses passes raw upstream v3 tag so client refetches new manifest once!
    {
        let mut s = (**env.state.settings.load()).clone();
        s.codex_client.canonical_client_version = "0.180.98".into();
        env.state.settings.store(Arc::new(s));
    }
    {
        let mut rconn = env.state.redis.manager();
        let _: Result<i64, _> = redis::cmd("DEL")
            .arg("models:codex:raw:0.180.98")
            .query_async(&mut rconn)
            .await;
    }
    let (m_warm_st, m_warm_hdrs, _) = send_req(
        &env.app,
        Method::GET,
        "/backend-api/codex/models?client_version=0.180.98",
        &[
            ("user-agent", CODEX_UA),
            ("authorization", &auth1),
            ("accept-encoding", "gzip"),
        ],
        Bytes::new(),
    )
    .await;
    assert_eq!(m_warm_st, StatusCode::OK);
    let served_v98_etag = m_warm_hdrs
        .get(header::ETAG)
        .and_then(|v| v.to_str().ok())
        .expect("warm 0.180.98 GET /models must return ETag")
        .to_string();
    assert!(
        env.state.models_l1.get("models:codex:raw:0.180.98").is_some(),
        "raw 0.180.98 manifest must be present in L1 so passive refresh compares Some(old) != Some(new)"
    );

    models_ver.store(2, Ordering::SeqCst);
    let (r_base_st, _, _) = send_json(
        &env.app,
        Method::POST,
        "/v1/responses",
        &[("user-agent", CODEX_UA), ("authorization", &auth1)],
        Some(json!({"model": "gpt-5.4", "stream": false, "input": "seed baseline 0.180.98"})),
    )
    .await;
    assert_eq!(r_base_st, StatusCode::OK);

    models_body_rev.store(2, Ordering::SeqCst);
    models_ver.store(3, Ordering::SeqCst);
    let fetches_before_v2 = models_fetches.load(Ordering::SeqCst);
    let (r_st_v2_trig, _, _) = send_json(
        &env.app,
        Method::POST,
        "/v1/responses",
        &[("user-agent", CODEX_UA), ("authorization", &auth1)],
        Some(json!({"model": "gpt-5.4", "stream": false, "input": "trigger v3 content change"})),
    )
    .await;
    assert_eq!(r_st_v2_trig, StatusCode::OK);
    let mut refreshed = false;
    for _ in 0..150 {
        if models_fetches.load(Ordering::SeqCst) == fetches_before_v2 + 1
            && env.state.bg_tasks.is_empty()
        {
            refreshed = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(refreshed, "passive x-models-etag refresh must complete on content change");
    let (r_st_after_refresh, r_hdrs_after_refresh, _) = send_json(
        &env.app,
        Method::POST,
        "/v1/responses",
        &[("user-agent", CODEX_UA), ("authorization", &auth1)],
        Some(json!({"model": "gpt-5.4", "stream": false, "input": "post refresh"})),
    )
    .await;
    assert_eq!(r_st_after_refresh, StatusCode::OK);
    assert_ne!(
        r_hdrs_after_refresh
            .get("x-models-etag")
            .and_then(|v| v.to_str().ok()),
        Some(served_v98_etag.as_str()),
        "after passive refresh detects real content change, gateway must stop emitting stale v1 ETag"
    );

    // 6. GET /v1/usage/me contract: R2-012 zero cross-key spend leakage, exact Codex UsageResponse schema, no-store header
    let now_ts = Utc::now();
    sqlx::query(
        "UPDATE users SET usage_7d = 460.0, window_7d_start = $2 WHERE id = $1",
    )
    .bind(uid)
    .bind(now_ts)
    .execute(&env.state.db)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE api_keys SET usage_7d = 10.0, window_7d_start = $2 WHERE id = $1",
    )
    .bind(kid1)
    .bind(now_ts)
    .execute(&env.state.db)
    .await
    .unwrap();

    let (u_st, u_hdrs, u_body) = send_json(
        &env.app,
        Method::GET,
        "/v1/usage/me",
        &[("user-agent", CODEX_UA), ("authorization", &auth1)],
        None,
    )
    .await;
    assert_eq!(u_st, StatusCode::OK, "{u_body}");
    assert!(
        u_hdrs
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.contains("no-store")),
        "GET /v1/usage/me must include private, no-store"
    );
    assert_eq!(u_body["reached"], json!(false));
    let periods = u_body["usage_periods"].as_array().expect("usage_periods array");
    assert_eq!(periods.len(), 1);
    assert_eq!(periods[0]["period"], json!("month"));
    assert!(periods[0]["period_end"].as_i64().unwrap() > periods[0]["period_start"].as_i64().unwrap());
    // Key1 spent $10, sibling key spent $450 out of $500 user 7d cap -> current = $10, effective limit = $50
    assert_eq!(periods[0]["current_usage_amount"]["amount"], json!("10.000000"));
    assert_eq!(periods[0]["current_usage_amount"]["unit"], json!("usd"));
    assert_eq!(periods[0]["effective_usage_limit"]["amount"], json!("50.000000"));
    assert_eq!(periods[0]["effective_usage_limit"]["unit"], json!("usd"));

    // Disabled key is rejected on GET /v1/usage/me
    sqlx::query("UPDATE api_keys SET status = 'disabled' WHERE id = $1")
        .bind(kid1)
        .execute(&env.state.db)
        .await
        .unwrap();
    env.state.caches.auth_l1.invalidate_all();
    let (u_dis_st, _, _) = send_json(
        &env.app,
        Method::GET,
        "/v1/usage/me",
        &[("user-agent", CODEX_UA), ("authorization", &auth1)],
        None,
    )
    .await;
    assert_eq!(u_dis_st, StatusCode::FORBIDDEN);

    {
        let mut rconn = env.state.redis.manager();
        let _: Result<i64, _> = redis::cmd("DEL")
            .arg("models:codex:raw:0.180.99")
            .arg("models:codex:raw:0.180.98")
            .query_async(&mut rconn)
            .await;
    }
    env.shutdown().await;
}
