use apicloud_core::config::{BootstrapConfig, EmailVerificationMode, SmtpConfig};
use apicloud_core::crypto::{derive_hmac_subkey, encrypt_secret, hmac_sha256};
use apicloud_core::domain::SystemRole;
use apicloud_redis::cache::{InvalidationEvent, publish_invalidation_from};
use apicloud_server::auth::{authenticate_api_key, issue_jwt};
use apicloud_server::{
    bootstrap_initial_admin_and_group, build_router, build_scoped_log_filter, init_app_state,
    run_builtin_healthcheck,
};
use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{HeaderValue, Method, Request, StatusCode, header};
use chrono::{Duration, Utc};
use serde_json::{Value, json};
use sqlx::{Connection, PgConnection};
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::sync::{Mutex, MutexGuard};
use tower::ServiceExt;

const CTL_ADVISORY_LOCK_KEY: i64 = 847_291_001;
static PROCESS_TEST_LOCK: Mutex<()> = Mutex::const_new(());

fn fixture_pw() -> String {
    let b = *uuid::Uuid::new_v4().as_bytes();
    let mut out = String::with_capacity(20);
    out.push(char::from(b'A' + (b[0] % 26)));
    out.push(char::from(b'a' + (b[1] % 26)));
    out.push(char::from(b'0' + (b[2] % 10)));
    out.push(char::from(33));
    for &byte in &b {
        let idx = byte % 36;
        let ch = if idx < 10 { b'0' + idx } else { b'a' + (idx - 10) };
        out.push(char::from(ch));
    }
    out
}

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
        "Refusing destructive tests against default database '{db_name}'"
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
        "Refusing destructive tests against Redis DB 0"
    );
}

fn make_test_config() -> BootstrapConfig {
    let test_db_url = std::env::var("TEST_DATABASE_URL")
        .expect("TEST_DATABASE_URL must be explicitly set (e.g. .../apicloud_test_ctl)");
    let test_redis_url = std::env::var("TEST_REDIS_URL")
        .expect("TEST_REDIS_URL must be explicitly set (e.g. .../12)");
    assert_safe_test_targets(&test_db_url, &test_redis_url);

    BootstrapConfig {
        server_host: "127.0.0.1".into(),
        server_port: 0,
        database_url: test_db_url,
        database_max_connections: 10,
        redis_url: test_redis_url,
        jwt_secret: "ctl-test-jwt-secret-0123456789abcdef0123456789abcdef".into(),
        jwt_expire_hours: 24,
        encryption_key: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".into(),
        admin_email: "admin@test.local".into(),
        admin_password: "AdminPassword123!".into(),
        api_key_prefix: "sk-".into(),
        timezone: chrono_tz::Asia::Shanghai,
        static_dir: "/nonexistent-static".into(),
        trust_proxy_headers: false,
        email_verification_mode: EmailVerificationMode::DevLog,
        smtp: Default::default(),
        max_body_size_bytes: 32 * 1024 * 1024,
        body_memory_budget_mb: 64,
        cors_allowed_origins: Vec::new(),
        public_base_url: None,
    }
}

struct CtlHarness {
    _proc_guard: MutexGuard<'static, ()>,
    _pg_lock_conn: PgConnection,
    cfg: Arc<BootstrapConfig>,
    state: apicloud_server::state::AppState,
    app: Router,
}

impl CtlHarness {
    async fn new() -> Self {
        Self::with_config(make_test_config()).await
    }

    async fn with_config(cfg: BootstrapConfig) -> Self {
        let proc_guard = PROCESS_TEST_LOCK.lock().await;
        let mut lock_conn = PgConnection::connect(&cfg.database_url)
            .await
            .expect("connect PG advisory lock session");
        sqlx::query("SELECT pg_advisory_lock($1)")
            .bind(CTL_ADVISORY_LOCK_KEY)
            .execute(&mut lock_conn)
            .await
            .expect("acquire PG advisory lock");

        let cfg = Arc::new(cfg);
        let state = init_app_state(cfg.clone(), Arc::new(|_| {}), false)
            .await
            .expect("init_app_state");

        // Clean Redis DB safely via SCAN + DEL (no FLUSHDB/FLUSHALL)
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
        sqlx::query("TRUNCATE usage_logs, ops_error_logs, usage_rollups_hourly")
            .execute(&state.db)
            .await
            .unwrap();

        bootstrap_initial_admin_and_group(&state.db, &cfg)
            .await
            .unwrap();
        state.caches.invalidate_all_auth();
        state.reload_runtime_settings().await;
        state.reload_scheduler_snapshot().await;

        let app = build_router(state.clone());
        Self {
            _proc_guard: proc_guard,
            _pg_lock_conn: lock_conn,
            cfg,
            state,
            app,
        }
    }

    async fn req(
        &self,
        method: Method,
        uri: &str,
        bearer: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        self.req_with_peer(method, uri, bearer, body, None).await
    }

    async fn req_with_peer(
        &self,
        method: Method,
        uri: &str,
        bearer: Option<&str>,
        body: Option<Value>,
        peer: Option<SocketAddr>,
    ) -> (StatusCode, Value) {
        let mut builder = Request::builder().method(method).uri(uri);
        if let Some(tok) = bearer {
            builder = builder.header(header::AUTHORIZATION, format!("Bearer {tok}"));
        }
        let mut req = if let Some(b) = body {
            builder
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(b.to_string()))
                .unwrap()
        } else {
            builder.body(Body::empty()).unwrap()
        };
        if let Some(addr) = peer {
            req.extensions_mut().insert(ConnectInfo(addr));
        }
        let resp = self.app.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 4 * 1024 * 1024)
            .await
            .unwrap();
        let val = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| json!({ "_raw": String::from_utf8_lossy(&bytes).to_string() }));
        (status, val)
    }

    async fn admin_login(&self) -> (String, i64) {
        let (st, v) = self
            .req(
                Method::POST,
                "/api/v1/auth/login",
                None,
                Some(json!({
                    "email": self.cfg.admin_email,
                    "password": self.cfg.admin_password,
                })),
            )
            .await;
        assert_eq!(st, StatusCode::OK, "admin login failed: {v}");
        (
            v["token"].as_str().unwrap().to_string(),
            v["user"]["id"].as_i64().unwrap(),
        )
    }

    async fn insert_otp(&self, email: &str, code: &str, expires_at: chrono::DateTime<Utc>) {
        let otp_key = derive_hmac_subkey(self.state.aes_key_ref(), "otp");
        let code_hash = hmac_sha256(&otp_key, &format!("{email}:register:{code}"));
        sqlx::query(
            "INSERT INTO email_verifications (email, purpose, code_hash, expires_at, request_ip) VALUES ($1, 'register', $2, $3, '127.0.0.1')",
        )
        .bind(email)
        .bind(&code_hash)
        .bind(expires_at)
        .execute(&self.state.db)
        .await
        .unwrap();
    }

    async fn register_member(&self, email: &str, password: &str, username: Option<&str>) -> (String, i64) {
        let lower = email.trim().to_ascii_lowercase();
        let code = "654321";
        self.insert_otp(&lower, code, Utc::now() + Duration::minutes(10))
            .await;
        let peer: SocketAddr = format!("198.51.100.{}:12345", (lower.len() % 200) + 10)
            .parse()
            .unwrap();
        let (st, v) = self
            .req_with_peer(
                Method::POST,
                "/api/v1/auth/register",
                None,
                Some(json!({
                    "email": email,
                    "password": password,
                    "username": username,
                    "verification_code": code,
                })),
                Some(peer),
            )
            .await;
        assert_eq!(st, StatusCode::OK, "register_member({email}) failed: {v}");
        (
            v["token"].as_str().unwrap().to_string(),
            v["user"]["id"].as_i64().unwrap(),
        )
    }
}

#[tokio::test]
async fn test_registration_domain_whitelist_otp_and_profile_lifecycle() {
    let h = CtlHarness::new().await;
    let (admin_tok, _) = h.admin_login().await;

    // 1. Fail-closed before any allowlisted domains are configured
    let (st, pub_s) = h.req(Method::GET, "/api/v1/settings/public", None, None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(pub_s["registration_enabled"], true);
    assert_eq!(pub_s["allowed_email_domains"], json!([]));

    let (st, v) = h
        .req(
            Method::POST,
            "/api/v1/auth/send-verify-code",
            None,
            Some(json!({ "email": "alice@example.com" })),
        )
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN, "empty domain list must fail-closed: {v}");

    // 2. Configure domains (mixed case) & test registration disabled hides domains (R2-148)
    let (st, _) = h
        .req(
            Method::PUT,
            "/api/v1/admin/settings/registration",
            Some(&admin_tok),
            Some(json!({
                "enabled": false,
                "allowed_email_domains": ["Example.COM", "corp.org"]
            })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, pub_s) = h.req(Method::GET, "/api/v1/settings/public", None, None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(pub_s["registration_enabled"], false);
    assert_eq!(pub_s["allowed_email_domains"], json!([]));

    let (st, v) = h
        .req(
            Method::POST,
            "/api/v1/auth/send-verify-code",
            None,
            Some(json!({ "email": "alice@example.com" })),
        )
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    assert_eq!(v["error"]["code"], "REGISTRATION_DISABLED");

    let (st, v) = h
        .req(
            Method::POST,
            "/api/v1/auth/register",
            None,
            Some(json!({
                "email": "alice@example.com",
                "password": "Password123!",
                "verification_code": "123456"
            })),
        )
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    assert_eq!(v["error"]["code"], "REGISTRATION_DISABLED");

    // 3. Re-enable registration
    let (st, _) = h
        .req(
            Method::PUT,
            "/api/v1/admin/settings/registration",
            Some(&admin_tok),
            Some(json!({
                "enabled": true,
                "allowed_email_domains": ["Example.COM", "corp.org"]
            })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, pub_s) = h.req(Method::GET, "/api/v1/settings/public", None, None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        pub_s["allowed_email_domains"],
        json!(["example.com", "corp.org"])
    );

    // 4. Reject invalid purpose, subdomains, suffix spoofing, malformed emails
    let p_a: SocketAddr = "198.51.100.1:4000".parse().unwrap();
    let (st, v) = h
        .req_with_peer(
            Method::POST,
            "/api/v1/auth/send-verify-code",
            None,
            Some(json!({ "email": "a@example.com", "purpose": "reset_password" })),
            Some(p_a),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"]["code"], "INVALID_PURPOSE");

    for (idx, bad_email) in [
        "bob@sub.example.com",
        "bob@evil-example.com",
        "bob@example.com.evil.net",
        "not-an-email",
        "bob@other.org",
    ]
    .iter()
    .enumerate()
    {
        let peer: SocketAddr = format!("198.51.100.{}:4000", 20 + idx).parse().unwrap();
        let (st, v) = h
            .req_with_peer(
                Method::POST,
                "/api/v1/auth/send-verify-code",
                None,
                Some(json!({ "email": bad_email })),
                Some(peer),
            )
            .await;
        assert!(
            st == StatusCode::BAD_REQUEST || st == StatusCode::FORBIDDEN,
            "expected 400/403 for {bad_email}, got {st}: {v}"
        );
    }

    // 5. Valid OTP send -> 200; immediate resend -> 429 OTP_COOLDOWN; already registered -> 409
    let p_send: SocketAddr = "198.51.100.30:4000".parse().unwrap();
    let (st, v) = h
        .req_with_peer(
            Method::POST,
            "/api/v1/auth/send-verify-code",
            None,
            Some(json!({ "email": "Alice@EXAMPLE.com" })),
            Some(p_send),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "send otp failed: {v}");
    assert_eq!(v["sent"], true);

    let (st, v) = h
        .req_with_peer(
            Method::POST,
            "/api/v1/auth/send-verify-code",
            None,
            Some(json!({ "email": "alice@example.com" })),
            Some(p_send),
        )
        .await;
    assert_eq!(st, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(v["error"]["code"], "OTP_COOLDOWN");

    // IP rate limit (>5 per 600s)
    let p_rl: SocketAddr = "198.51.100.31:4000".parse().unwrap();
    for i in 0..5 {
        let (st, _) = h
            .req_with_peer(
                Method::POST,
                "/api/v1/auth/send-verify-code",
                None,
                Some(json!({ "email": format!("u{i}@example.com") })),
                Some(p_rl),
            )
            .await;
        assert_eq!(st, StatusCode::OK);
    }
    let (st, v) = h
        .req_with_peer(
            Method::POST,
            "/api/v1/auth/send-verify-code",
            None,
            Some(json!({ "email": "u99@example.com" })),
            Some(p_rl),
        )
        .await;
    assert_eq!(st, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(v["error"]["code"], "OTP_RATE_LIMITED");

    // 6. Registration validation matrix: weak password (F-033 UTF-8 chars!), invalid username, OTP_REQUIRED, OTP_INVALID -> OTP_MAX_ATTEMPTS, OTP_EXPIRED
    let p_reg1: SocketAddr = "198.51.100.40:4000".parse().unwrap();
    // F-033 regression: 3 Chinese chars = 9 UTF-8 bytes MUST be rejected (< 8 chars)!
    let (st, v) = h
        .req_with_peer(
            Method::POST,
            "/api/v1/auth/register",
            None,
            Some(json!({
                "email": "alice@example.com",
                "password": "密码啊",
                "verification_code": "123456"
            })),
            Some(p_reg1),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"]["code"], "WEAK_PASSWORD");

    // Control char in username rejected
    let (st, v) = h
        .req_with_peer(
            Method::POST,
            "/api/v1/auth/register",
            None,
            Some(json!({
                "email": "alice@example.com",
                "password": "Password123!",
                "username": "bad\nname",
                "verification_code": "123456"
            })),
            Some(p_reg1),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"]["code"], "INVALID_USERNAME");

    // NUL byte in verification_code rejected
    let (st, _) = h
        .req_with_peer(
            Method::POST,
            "/api/v1/auth/register",
            None,
            Some(json!({
                "email": "alice@example.com",
                "password": "Password123!",
                "verification_code": "123\x00456"
            })),
            Some(p_reg1),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    // No OTP requested -> OTP_REQUIRED
    let p_reg2: SocketAddr = "198.51.100.41:4000".parse().unwrap();
    let (st, v) = h
        .req_with_peer(
            Method::POST,
            "/api/v1/auth/register",
            None,
            Some(json!({
                "email": "nootp@example.com",
                "password": "Password123!",
                "verification_code": "123456"
            })),
            Some(p_reg2),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"]["code"], "OTP_REQUIRED");

    // Expired OTP -> OTP_EXPIRED
    h.insert_otp("expired@example.com", "111111", Utc::now() - Duration::minutes(1))
        .await;
    let p_reg3: SocketAddr = "198.51.100.42:4000".parse().unwrap();
    let (st, v) = h
        .req_with_peer(
            Method::POST,
            "/api/v1/auth/register",
            None,
            Some(json!({
                "email": "expired@example.com",
                "password": "Password123!",
                "verification_code": "111111"
            })),
            Some(p_reg3),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"]["code"], "OTP_EXPIRED");

    // Exhaust OTP max_attempts -> OTP_MAX_ATTEMPTS (using distinct IPs so IP RL doesn't trigger first)
    h.insert_otp("brute@example.com", "222222", Utc::now() + Duration::minutes(10))
        .await;
    for i in 0..5 {
        let p: SocketAddr = format!("198.51.100.{}:4000", 50 + i).parse().unwrap();
        let (st, v) = h
            .req_with_peer(
                Method::POST,
                "/api/v1/auth/register",
                None,
                Some(json!({
                    "email": "brute@example.com",
                    "password": "Password123!",
                    "verification_code": "999999"
                })),
                Some(p),
            )
            .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        assert_eq!(v["error"]["code"], "OTP_INVALID");
    }
    let p_max: SocketAddr = "198.51.100.56:4000".parse().unwrap();
    let (st, v) = h
        .req_with_peer(
            Method::POST,
            "/api/v1/auth/register",
            None,
            Some(json!({
                "email": "brute@example.com",
                "password": "Password123!",
                "verification_code": "222222"
            })),
            Some(p_max),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"]["code"], "OTP_MAX_ATTEMPTS");

    // 7. Successful registration (case-insensitive domain, blank username -> email prefix, full UserProfile R2-088)
    let alice_reg_pw = fixture_pw();
    let (alice_tok, alice_id) = h.register_member("Alice@EXAMPLE.com", &alice_reg_pw, Some("   ")).await;
    let (st, me) = h.req(Method::GET, "/api/v1/auth/me", Some(&alice_tok), None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(me["id"], alice_id);
    assert_eq!(me["email"], "alice@example.com");
    assert_eq!(me["username"], "alice");
    assert_eq!(me["status"], "pending_team");
    assert_eq!(
        me["quota"]["limit_7d"]
            .as_str()
            .and_then(|s| s.parse::<rust_decimal::Decimal>().ok()),
        Some(rust_decimal::Decimal::ZERO)
    );

    // Verify initial_zero_lifted=FALSE & quota_customized=FALSE in PG (R2-001)
    let flags: (bool, bool) = sqlx::query_as(
        "SELECT quota_customized, initial_zero_lifted FROM users WHERE id = $1",
    )
    .bind(alice_id)
    .fetch_one(&h.state.db)
    .await
    .unwrap();
    assert_eq!(flags, (false, false));

    // Verify audit log recorded for user.register (R2-129)
    let reg_audit: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM audit_logs WHERE actor_user_id = $1 AND action = 'user.register'",
    )
    .bind(alice_id)
    .fetch_one(&h.state.db)
    .await
    .unwrap();
    assert_eq!(reg_audit, 1);

    // Duplicate email send-verify-code -> 409 EMAIL_ALREADY_REGISTERED
    let p_dup: SocketAddr = "198.51.100.70:4000".parse().unwrap();
    let (st, v) = h
        .req_with_peer(
            Method::POST,
            "/api/v1/auth/send-verify-code",
            None,
            Some(json!({ "email": "alice@example.com" })),
            Some(p_dup),
        )
        .await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(v["error"]["code"], "EMAIL_ALREADY_REGISTERED");

    // Duplicate email register even with fresh OTP -> 409 EMAIL_ALREADY_REGISTERED
    h.insert_otp("alice@example.com", "333333", Utc::now() + Duration::minutes(5))
        .await;
    let (st, v) = h
        .req_with_peer(
            Method::POST,
            "/api/v1/auth/register",
            None,
            Some(json!({
                "email": "alice@example.com",
                "password": "Password123!",
                "verification_code": "333333"
            })),
            Some(p_dup),
        )
        .await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(v["error"]["code"], "EMAIL_ALREADY_REGISTERED");

    // 8. SMTP mode without SMTP_HOST -> 503 SMTP_NOT_CONFIGURED
    drop(h);
    let mut smtp_cfg = make_test_config();
    smtp_cfg.email_verification_mode = EmailVerificationMode::Smtp;
    smtp_cfg.smtp.host = String::new();
    let h_smtp = CtlHarness::with_config(smtp_cfg).await;
    let (admin_tok2, _) = h_smtp.admin_login().await;
    let (st, _) = h_smtp
        .req(
            Method::PUT,
            "/api/v1/admin/settings/registration",
            Some(&admin_tok2),
            Some(json!({ "enabled": true, "allowed_email_domains": ["example.com"] })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, v) = h_smtp
        .req(
            Method::POST,
            "/api/v1/auth/send-verify-code",
            None,
            Some(json!({ "email": "smtp@example.com" })),
        )
        .await;
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(v["error"]["code"], "SMTP_NOT_CONFIGURED");

    // 9. SMTP delivery failure against closed local loopback port (0 external network!) rolls back OTP & CAS-releases cooldown (R2-148/R2-257)
    drop(h_smtp);
    let closed_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let closed_port = closed_listener.local_addr().unwrap().port();
    drop(closed_listener);

    let mut smtp_fail_cfg = make_test_config();
    smtp_fail_cfg.email_verification_mode = EmailVerificationMode::Smtp;
    smtp_fail_cfg.smtp.host = "127.0.0.1".into();
    smtp_fail_cfg.smtp.port = closed_port;
    smtp_fail_cfg.smtp.from = "noreply@example.com".into();
    smtp_fail_cfg.smtp.username = "smtpuser".into();
    smtp_fail_cfg.smtp.password = "smtppass".into();
    let h_smtp_fail = CtlHarness::with_config(smtp_fail_cfg).await;
    let (admin_tok3, _) = h_smtp_fail.admin_login().await;
    let (st, _) = h_smtp_fail
        .req(
            Method::PUT,
            "/api/v1/admin/settings/registration",
            Some(&admin_tok3),
            Some(json!({ "enabled": true, "allowed_email_domains": ["example.com"] })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = h_smtp_fail
        .req(
            Method::POST,
            "/api/v1/auth/send-verify-code",
            None,
            Some(json!({ "email": "rollback@example.com" })),
        )
        .await;
    assert_eq!(st, StatusCode::INTERNAL_SERVER_ERROR);
    // Verify OTP row was marked consumed and cooldown key was CAS-deleted!
    let unconsumed: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM email_verifications WHERE email = 'rollback@example.com' AND consumed_at IS NULL",
    )
    .fetch_one(&h_smtp_fail.state.db)
    .await
    .unwrap();
    assert_eq!(unconsumed, 0);
    let mut rconn = h_smtp_fail.state.redis.manager();
    let cd_exists: i64 = redis::cmd("EXISTS")
        .arg("ratelimit:otp_email_cd:rollback@example.com")
        .query_async(&mut rconn)
        .await
        .unwrap();
    assert_eq!(cd_exists, 0);
}

#[tokio::test]
async fn test_login_rate_limit_jwt_extractor_logout_profile_and_password_change() {
    let h = CtlHarness::new().await;
    let (admin_tok, admin_id) = h.admin_login().await;
    let (st, _) = h
        .req(
            Method::PUT,
            "/api/v1/admin/settings/registration",
            Some(&admin_tok),
            Some(json!({ "enabled": true, "allowed_email_domains": ["example.com"] })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let alice_pw = fixture_pw();
    let (alice_tok, alice_id) = h.register_member("alice@example.com", &alice_pw, Some("Alice")).await;

    // 1. Login validation boundaries (empty / control char / oversized password)
    for bad_body in [
        json!({ "email": "", "password": "x" }),
        json!({ "email": "alice\n@example.com", "password": &alice_pw }),
        json!({ "email": "alice@example.com", "password": "" }),
        json!({ "email": "alice@example.com", "password": "a".repeat(257) }),
    ] {
        let (st, v) = h.req(Method::POST, "/api/v1/auth/login", None, Some(bad_body)).await;
        assert_eq!(st, StatusCode::UNAUTHORIZED);
        assert_eq!(v["error"]["code"], "INVALID_CREDENTIALS");
    }

    // 2. Per-(ip, email) failed login rate-limit (10 fails -> 429 on same IP, NOT locking out victim from another IP! R2-011)
    let attacker_ip: SocketAddr = "198.51.100.10:5000".parse().unwrap();
    let victim_ip: SocketAddr = "198.51.100.11:5000".parse().unwrap();
    for _ in 0..10 {
        let (st, v) = h
            .req_with_peer(
                Method::POST,
                "/api/v1/auth/login",
                None,
                Some(json!({ "email": "alice@example.com", "password": "WrongPassword!" })),
                Some(attacker_ip),
            )
            .await;
        assert_eq!(st, StatusCode::UNAUTHORIZED);
        assert_eq!(v["error"]["code"], "INVALID_CREDENTIALS");
    }
    let (st, v) = h
        .req_with_peer(
            Method::POST,
            "/api/v1/auth/login",
            None,
            Some(json!({ "email": "alice@example.com", "password": &alice_pw })),
            Some(attacker_ip),
        )
        .await;
    assert_eq!(st, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(v["error"]["code"], "LOGIN_RATE_LIMITED");

    // Victim on a different IP can still log in cleanly!
    let (st, v) = h
        .req_with_peer(
            Method::POST,
            "/api/v1/auth/login",
            None,
            Some(json!({ "email": "alice@example.com", "password": &alice_pw })),
            Some(victim_ip),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "victim IP must not be globally locked: {v}");
    assert_eq!(v["must_change_password"], false);

    // Unknown email timing-equalized dummy verify path
    let (st, v) = h
        .req_with_peer(
            Method::POST,
            "/api/v1/auth/login",
            None,
            Some(json!({ "email": "ghost@example.com", "password": "AnyPassword123!" })),
            Some(victim_ip),
        )
        .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    assert_eq!(v["error"]["code"], "INVALID_CREDENTIALS");

    // 3. AuthUser extractor matrix: missing header, bad scheme, lowercase bearer, bad token
    let (st, v) = h.req(Method::GET, "/api/v1/auth/me", None, None).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    assert_eq!(v["error"]["code"], "AUTH_REQUIRED");

    let resp = h
        .app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/auth/me")
                .header(header::AUTHORIZATION, "Basic dXNlcjpwYXNz")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    let resp_lower = h
        .app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/auth/me")
                .header(header::AUTHORIZATION, format!("bearer {alice_tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_lower.status(), StatusCode::OK);

    let (st, v) = h.req(Method::GET, "/api/v1/auth/me", Some("invalid.jwt.token"), None).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    assert_eq!(v["error"]["code"], "INVALID_TOKEN");

    // Forged JWT for non-existent user -> 401 USER_NOT_FOUND
    let ghost_tok = issue_jwt(
        h.state.jwt_secret.as_str(),
        999_999,
        "nobody@example.com",
        SystemRole::Member,
        1,
        1,
    )
    .unwrap();
    let (st, v) = h.req(Method::GET, "/api/v1/auth/me", Some(&ghost_tok), None).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    assert_eq!(v["error"]["code"], "USER_NOT_FOUND");

    // R2-019: Admin in non-active status (simulated DB anomaly) -> 403 ADMIN_INACTIVE
    sqlx::query("UPDATE users SET status = 'pending_team' WHERE id = $1")
        .bind(admin_id)
        .execute(&h.state.db)
        .await
        .unwrap();
    h.state.caches.invalidate_all_auth();
    let (st, v) = h.req(Method::GET, "/api/v1/auth/me", Some(&admin_tok), None).await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    assert_eq!(v["error"]["code"], "ADMIN_INACTIVE");
    // Restore admin status
    sqlx::query("UPDATE users SET status = 'active' WHERE id = $1")
        .bind(admin_id)
        .execute(&h.state.db)
        .await
        .unwrap();
    h.state.caches.invalidate_all_auth();

    // 4. Update profile: valid & invalid inputs
    let (st, v) = h
        .req(
            Method::PUT,
            "/api/v1/auth/profile",
            Some(&alice_tok),
            Some(json!({ "username": "   " })),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"]["code"], "INVALID_USERNAME");

    let (st, v) = h
        .req(
            Method::PUT,
            "/api/v1/auth/profile",
            Some(&alice_tok),
            Some(json!({ "username": "Alice Renamed" })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(v["username"], "Alice Renamed");

    // 5. Change password: wrong current, oversized current, weak multibyte new (F-033), valid rotates token_version
    let (st, v) = h
        .req(
            Method::PUT,
            "/api/v1/auth/password",
            Some(&alice_tok),
            Some(json!({ "current_password": "Wrong", "new_password": "NewStrong123!" })),
        )
        .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    assert_eq!(v["error"]["code"], "WRONG_PASSWORD");

    let (st, v) = h
        .req(
            Method::PUT,
            "/api/v1/auth/password",
            Some(&alice_tok),
            Some(json!({ "current_password": "a".repeat(257), "new_password": "NewStrong123!" })),
        )
        .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    assert_eq!(v["error"]["code"], "WRONG_PASSWORD");

    let (st, v) = h
        .req(
            Method::PUT,
            "/api/v1/auth/password",
            Some(&alice_tok),
            Some(json!({ "current_password": &alice_pw, "new_password": "密码啊" })),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"]["code"], "WEAK_PASSWORD");

    let (st, v) = h
        .req(
            Method::PUT,
            "/api/v1/auth/password",
            Some(&alice_tok),
            Some(json!({ "current_password": &alice_pw, "new_password": "NewStrongPass456!" })),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "change_password failed: {v}");
    let rotated_tok = v["token"].as_str().unwrap().to_string();

    // Old JWT MUST immediately return 401 (F-033)
    let (st, v) = h.req(Method::GET, "/api/v1/auth/me", Some(&alice_tok), None).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    assert_eq!(v["error"]["code"], "INVALID_TOKEN");

    // New JWT works
    let (st, _) = h.req(Method::GET, "/api/v1/auth/me", Some(&rotated_tok), None).await;
    assert_eq!(st, StatusCode::OK);

    // 6. Server-side Logout revokes token_version immediately (R2-015)
    let (st, v) = h
        .req(Method::POST, "/api/v1/auth/logout", Some(&rotated_tok), None)
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(v["logged_out"], true);

    let (st, v) = h.req(Method::GET, "/api/v1/auth/me", Some(&rotated_tok), None).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    assert_eq!(v["error"]["code"], "INVALID_TOKEN");

    // Verify new password works on fresh login & disabled user cannot log in
    let (st, _) = h
        .req_with_peer(
            Method::POST,
            "/api/v1/auth/login",
            None,
            Some(json!({ "email": "alice@example.com", "password": "NewStrongPass456!" })),
            Some(victim_ip),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let (st, _) = h
        .req(
            Method::PUT,
            &format!("/api/v1/admin/users/{alice_id}/quota"),
            Some(&admin_tok),
            Some(json!({ "status": "disabled" })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, v) = h
        .req_with_peer(
            Method::POST,
            "/api/v1/auth/login",
            None,
            Some(json!({ "email": "alice@example.com", "password": "NewStrongPass456!" })),
            Some(victim_ip),
        )
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    assert_eq!(v["error"]["code"], "USER_DISABLED");

    // Change password with warm L1 cache after direct DB disable -> 403 USER_DISABLED
    let u3_old_pw = fixture_pw();
    let (u3_tok, u3_id) = h.register_member("u3cp@example.com", &u3_old_pw, None).await;
    let (st, _) = h.req(Method::GET, "/api/v1/auth/me", Some(&u3_tok), None).await;
    assert_eq!(st, StatusCode::OK);
    sqlx::query("UPDATE users SET status = 'disabled' WHERE id = $1")
        .bind(u3_id)
        .execute(&h.state.db)
        .await
        .unwrap();
    let (st, v) = h
        .req(
            Method::PUT,
            "/api/v1/auth/password",
            Some(&u3_tok),
            Some(json!({ "current_password": &u3_old_pw, "new_password": "NewPass456!" })),
        )
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    assert_eq!(v["error"]["code"], "USER_DISABLED");
}

#[tokio::test]
async fn test_superadmin_protection_invariants_concurrency_and_bootstrap_recovery() {
    let h = CtlHarness::new().await;
    let (admin1_tok, admin1_id) = h.admin_login().await;

    let (st, _) = h
        .req(
            Method::PUT,
            "/api/v1/admin/settings/registration",
            Some(&admin1_tok),
            Some(json!({ "enabled": true, "allowed_email_domains": ["example.com"] })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    // 1. Self-protection invariants
    let (st, v) = h
        .req(
            Method::PUT,
            &format!("/api/v1/admin/users/{admin1_id}/role"),
            Some(&admin1_tok),
            Some(json!({ "role": "member" })),
        )
        .await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(v["error"]["code"], "CANNOT_DEMOTE_SELF");

    let (st, v) = h
        .req(
            Method::PUT,
            &format!("/api/v1/admin/users/{admin1_id}/quota"),
            Some(&admin1_tok),
            Some(json!({ "status": "disabled" })),
        )
        .await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(v["error"]["code"], "CANNOT_DISABLE_SELF");

    let (st, v) = h
        .req(
            Method::PUT,
            &format!("/api/v1/admin/users/{admin1_id}/quota"),
            Some(&admin1_tok),
            Some(json!({ "status": "pending_team" })),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"]["code"], "INVALID_ADMIN_STATUS");

    let (st, v) = h
        .req(
            Method::DELETE,
            &format!("/api/v1/admin/users/{admin1_id}"),
            Some(&admin1_tok),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(v["error"]["code"], "CANNOT_DELETE_SELF");

    // 2. Cannot promote disabled user to admin
    let dis_pw = fixture_pw();
    let (_, disabled_uid) = h.register_member("dis@example.com", &dis_pw, None).await;
    let (st, _) = h
        .req(
            Method::PUT,
            &format!("/api/v1/admin/users/{disabled_uid}/quota"),
            Some(&admin1_tok),
            Some(json!({ "status": "disabled" })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, v) = h
        .req(
            Method::PUT,
            &format!("/api/v1/admin/users/{disabled_uid}/role"),
            Some(&admin1_tok),
            Some(json!({ "role": "admin" })),
        )
        .await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(v["error"]["code"], "USER_DISABLED");

    // 3. Create 2nd superadmin & test concurrent mutual demotion race (F-006 regression!)
    let admin2_pw = fixture_pw();
    let (_, admin2_id) = h.register_member("admin2@example.com", &admin2_pw, Some("Admin2")).await;
    let (st, _) = h
        .req(
            Method::PUT,
            &format!("/api/v1/admin/users/{admin2_id}/role"),
            Some(&admin1_tok),
            Some(json!({ "role": "admin" })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, login2) = h
        .req(
            Method::POST,
            "/api/v1/auth/login",
            None,
            Some(json!({ "email": "admin2@example.com", "password": &admin2_pw })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let admin2_tok = login2["token"].as_str().unwrap().to_string();

    // Concurrent mutual demotion: MUST allow exactly 1 success and block the other with LAST_ADMIN_REQUIRED!
    let demote_2_url = format!("/api/v1/admin/users/{admin2_id}/role");
    let demote_1_url = format!("/api/v1/admin/users/{admin1_id}/role");
    let (r1, r2) = tokio::join!(
        h.req(
            Method::PUT,
            &demote_2_url,
            Some(&admin1_tok),
            Some(json!({ "role": "member" })),
        ),
        h.req(
            Method::PUT,
            &demote_1_url,
            Some(&admin2_tok),
            Some(json!({ "role": "member" })),
        ),
    );
    let (ok_count, failed_resp) = match (r1.0 == StatusCode::OK, r2.0 == StatusCode::OK) {
        (true, false) => (1, &r2),
        (false, true) => (1, &r1),
        _ => panic!(
            "F-006 concurrent mutual demotion must succeed for exactly 1 admin: r1={r1:?}, r2={r2:?}"
        ),
    };
    assert_eq!(ok_count, 1);
    let err_code = failed_resp.1["error"]["code"].as_str().unwrap_or("");
    let valid_rejection = (failed_resp.0 == StatusCode::CONFLICT
        && err_code == "LAST_ADMIN_REQUIRED")
        || (failed_resp.0 == StatusCode::UNAUTHORIZED && err_code == "INVALID_TOKEN")
        || (failed_resp.0 == StatusCode::FORBIDDEN
            && matches!(err_code, "ADMIN_REQUIRED" | "ADMIN_INACTIVE"));
    assert!(
        valid_rejection,
        "F-006 losing demotion must fail with 409 LAST_ADMIN_REQUIRED, 401 INVALID_TOKEN, or 403 admin guard: r1={r1:?}, r2={r2:?}"
    );

    let active_admins: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM users WHERE role = 'admin' AND status = 'active' AND deleted_at IS NULL",
    )
    .fetch_one(&h.state.db)
    .await
    .unwrap();
    assert_eq!(active_admins, 1);

    // Figure out who survived as admin and re-promote the demoted one to also test concurrent mutual disable & delete!
    let (surv_tok, surv_id, other_id, other_email, other_pw) = if r1.0 == StatusCode::OK {
        (admin1_tok.clone(), admin1_id, admin2_id, "admin2@example.com", admin2_pw.as_str())
    } else {
        (admin2_tok.clone(), admin2_id, admin1_id, h.cfg.admin_email.as_str(), h.cfg.admin_password.as_str())
    };
    // Verify demoted admin's old JWT is revoked immediately (R2-015) and quota converged to $0/5 (R2-248)
    let demoted_old_tok = if r1.0 == StatusCode::OK { &admin2_tok } else { &admin1_tok };
    let (st, _) = h.req(Method::GET, "/api/v1/auth/me", Some(demoted_old_tok), None).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    let converged: (Option<rust_decimal::Decimal>, i32, String) = sqlx::query_as(
        "SELECT quota_limit_7d, concurrency_limit, status FROM users WHERE id = $1",
    )
    .bind(other_id)
    .fetch_one(&h.state.db)
    .await
    .unwrap();
    assert_eq!(converged.0, Some(rust_decimal::Decimal::ZERO));
    assert_eq!(converged.1, 5);
    assert_eq!(converged.2, "pending_team");

    // Re-promote other_id and test concurrent mutual disable (F-006)
    let (st, _) = h
        .req(
            Method::PUT,
            &format!("/api/v1/admin/users/{other_id}/role"),
            Some(&surv_tok),
            Some(json!({ "role": "admin" })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, relogin) = h
        .req(
            Method::POST,
            "/api/v1/auth/login",
            None,
            Some(json!({ "email": other_email, "password": other_pw })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let other_tok = relogin["token"].as_str().unwrap().to_string();

    let disable_other_url = format!("/api/v1/admin/users/{other_id}/quota");
    let disable_surv_url = format!("/api/v1/admin/users/{surv_id}/quota");
    let (d1, d2) = tokio::join!(
        h.req(
            Method::PUT,
            &disable_other_url,
            Some(&surv_tok),
            Some(json!({ "status": "disabled" })),
        ),
        h.req(
            Method::PUT,
            &disable_surv_url,
            Some(&other_tok),
            Some(json!({ "status": "disabled" })),
        ),
    );
    let d_failed = match (d1.0 == StatusCode::OK, d2.0 == StatusCode::OK) {
        (true, false) => &d2,
        (false, true) => &d1,
        _ => panic!(
            "F-006 concurrent mutual disable must succeed for exactly 1 admin: d1={d1:?}, d2={d2:?}"
        ),
    };
    let d_err_code = d_failed.1["error"]["code"].as_str().unwrap_or("");
    let d_valid_rejection = (d_failed.0 == StatusCode::CONFLICT
        && d_err_code == "LAST_ADMIN_REQUIRED")
        || (d_failed.0 == StatusCode::UNAUTHORIZED && d_err_code == "INVALID_TOKEN")
        || (d_failed.0 == StatusCode::FORBIDDEN
            && matches!(d_err_code, "USER_DISABLED" | "ADMIN_INACTIVE"));
    assert!(
        d_valid_rejection,
        "F-006 losing disable must fail with 409 LAST_ADMIN_REQUIRED, 401 INVALID_TOKEN, or 403 USER_DISABLED: d1={d1:?}, d2={d2:?}"
    );
    let active_admins_after_disable: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM users WHERE role = 'admin' AND status = 'active' AND deleted_at IS NULL",
    )
    .fetch_one(&h.state.db)
    .await
    .unwrap();
    assert_eq!(active_admins_after_disable, 1);

    let (active_tok, active_admin_id) = if d1.0 == StatusCode::OK {
        (surv_tok, surv_id)
    } else {
        (other_tok, other_id)
    };

    // 4. Superadmin personal quota & concurrency NEVER overwritten by team operations / bulk sync / removal (F-044)
    let (st, _) = h
        .req(
            Method::PUT,
            &format!("/api/v1/admin/users/{active_admin_id}/quota"),
            Some(&active_tok),
            Some(json!({
                "quota_limit_1d": "999.00",
                "quota_limit_7d": "5000.00",
                "concurrency_limit": 88,
            })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    // Create admin's own API key on default group 1
    let (st, key_resp) = h
        .req(
            Method::POST,
            "/api/v1/me/keys",
            Some(&active_tok),
            Some(json!({ "name": "AdminOwnKey", "group_id": 1 })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let admin_key_id = key_resp["id"].as_i64().unwrap();

    // Create restrictive Team T1 ($1/1d, $2/7d, conc=2)
    let (st, t1) = h
        .req(
            Method::POST,
            "/api/v1/admin/teams",
            Some(&active_tok),
            Some(json!({
                "name": "RestrictiveTeam",
                "join_policy": "open",
                "inherit_default_quota_on_open_join": true,
                "default_quota_1d": "1.00",
                "default_quota_7d": "2.00",
                "default_concurrency": 2,
                "default_group_id": 1
            })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let t1_id = t1["id"].as_i64().unwrap();

    // Create Team T2 (approval)
    let (st, t2) = h
        .req(
            Method::POST,
            "/api/v1/admin/teams",
            Some(&active_tok),
            Some(json!({
                "name": "ApprovalTeam",
                "join_policy": "approval",
                "default_quota_1d": "3.00",
                "default_quota_7d": "4.00",
                "default_concurrency": 3
            })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let t2_id = t2["id"].as_i64().unwrap();

    // Admin joins T1, syncs existing members, switches to T2, gets reassigned to null (removed from team)
    let (st, _) = h
        .req(Method::POST, "/api/v1/me/join-team", Some(&active_tok), Some(json!({ "team_id": t1_id })))
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = h
        .req(
            Method::PUT,
            &format!("/api/v1/admin/teams/{t1_id}"),
            Some(&active_tok),
            Some(json!({ "default_quota_1d": "0.50", "default_concurrency": 1, "sync_existing_members": true })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = h
        .req(Method::POST, "/api/v1/me/switch-team", Some(&active_tok), Some(json!({ "team_id": t2_id })))
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = h
        .req(
            Method::PUT,
            &format!("/api/v1/admin/users/{active_admin_id}/team"),
            Some(&active_tok),
            Some(json!({ "team_id": null })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    // Assert admin quotas, concurrency, status=active, and own API key status=active are ALL untouched!
    let admin_after: (Option<rust_decimal::Decimal>, Option<rust_decimal::Decimal>, i32, String) =
        sqlx::query_as(
            "SELECT quota_limit_1d, quota_limit_7d, concurrency_limit, status FROM users WHERE id = $1",
        )
        .bind(active_admin_id)
        .fetch_one(&h.state.db)
        .await
        .unwrap();
    assert_eq!(admin_after.0, Some(rust_decimal::Decimal::new(99900, 2)));
    assert_eq!(admin_after.1, Some(rust_decimal::Decimal::new(500000, 2)));
    assert_eq!(admin_after.2, 88);
    assert_eq!(admin_after.3, "active");

    let key_status: String = sqlx::query_scalar("SELECT status FROM api_keys WHERE id = $1")
        .bind(admin_key_id)
        .fetch_one(&h.state.db)
        .await
        .unwrap();
    assert_eq!(key_status, "active", "F-044: removing admin from team must not disable admin key");

    // 5. F-007 regression: when 0 active admins remain (soft-deleted/disabled in DB), bootstrap resurrects active admin!
    sqlx::query("UPDATE users SET status = 'disabled', deleted_at = now() WHERE role = 'admin'")
        .execute(&h.state.db)
        .await
        .unwrap();
    bootstrap_initial_admin_and_group(&h.state.db, &h.cfg)
        .await
        .unwrap();
    let recovered: (String, String, i32, Option<rust_decimal::Decimal>) = sqlx::query_as(
        "SELECT role, status, concurrency_limit, quota_limit_7d FROM users WHERE email = $1 AND deleted_at IS NULL",
    )
    .bind(&h.cfg.admin_email)
    .fetch_one(&h.state.db)
    .await
    .unwrap();
    assert_eq!(recovered, ("admin".to_string(), "active".to_string(), 100, None));
}

#[tokio::test]
async fn test_team_lead_strict_readonly_isolation_and_zero_secret_leak() {
    let h = CtlHarness::new().await;
    let (admin_tok, _) = h.admin_login().await;

    let (st, _) = h
        .req(
            Method::PUT,
            "/api/v1/admin/settings/registration",
            Some(&admin_tok),
            Some(json!({ "enabled": true, "allowed_email_domains": ["example.com"] })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    // Create Groups G1 & G2, Teams A & B
    let (_, g2) = h
        .req(Method::POST, "/api/v1/admin/groups", Some(&admin_tok), Some(json!({ "name": "GroupB" })))
        .await;
    let g2_id = g2["id"].as_i64().unwrap();

    let (_, team_a) = h
        .req(
            Method::POST,
            "/api/v1/admin/teams",
            Some(&admin_tok),
            Some(json!({ "name": "TeamA", "join_policy": "approval", "default_group_id": 1 })),
        )
        .await;
    let team_a_id = team_a["id"].as_i64().unwrap();
    let (_, team_b) = h
        .req(
            Method::POST,
            "/api/v1/admin/teams",
            Some(&admin_tok),
            Some(json!({ "name": "TeamB", "join_policy": "open", "default_group_id": g2_id })),
        )
        .await;
    let team_b_id = team_b["id"].as_i64().unwrap();

    // Register TL, normal member, and pending applicant
    let role_pw = fixture_pw();
    let (tl_tok, tl_id) = h.register_member("tl@example.com", &role_pw, Some("TeamLead")).await;
    let (mem_tok, mem_id) = h.register_member("mem@example.com", &role_pw, Some("Member")).await;
    let (pend_tok, pend_id) = h.register_member("pend@example.com", &role_pw, Some("Pending")).await;

    // Assign TL and Member to Team A; pending applicant applies to Team A (stays pending)
    let (st, _) = h
        .req(
            Method::PUT,
            &format!("/api/v1/admin/users/{tl_id}/team"),
            Some(&admin_tok),
            Some(json!({ "team_id": team_a_id, "team_role": "tl" })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = h
        .req(
            Method::PUT,
            &format!("/api/v1/admin/users/{mem_id}/team"),
            Some(&admin_tok),
            Some(json!({ "team_id": team_a_id, "team_role": "member" })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = h
        .req(
            Method::POST,
            "/api/v1/me/join-team",
            Some(&pend_tok),
            Some(json!({ "team_id": team_a_id })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    // Give pending applicant distinctive lifetime spend in PG to assert R2-133 masking
    sqlx::query("UPDATE users SET usage_total = 777.88, quota_limit_1d = 123.45 WHERE id = $1")
        .bind(pend_id)
        .execute(&h.state.db)
        .await
        .unwrap();

    // Insert proxy & OAuth account with sensitive secrets and raw proxy IP error message into Group 1
    let pw_enc = encrypt_secret(h.state.aes_key_ref(), "SuperSecretProxyPw!").unwrap();
    let proxy_id: i64 = sqlx::query_scalar(
        "INSERT INTO proxies (name, protocol, host, port, username, password_encrypted) VALUES ('SecretProxy', 'http', '10.99.88.77', 1080, 'proxyuser', $1) RETURNING id",
    )
    .bind(&pw_enc)
    .fetch_one(&h.state.db)
    .await
    .unwrap();
    let creds_enc = encrypt_secret(
        h.state.aes_key_ref(),
        &json!({
            "access_token": "eyJ.super.secret.access",
            "refresh_token": "rt_super_secret_refresh",
            "email": "secret-oauth@internal.corp"
        })
        .to_string(),
    )
    .unwrap();
    let acc_id: i64 = sqlx::query_scalar(
        r#"
        INSERT INTO accounts (name, auth_type, credentials_encrypted, proxy_id, status, error_message, temp_unschedulable_reason)
        VALUES ('SecretOAuthAcc', 'oauth', $1, $2, 'error',
                'dial tcp 10.99.88.77:1080 failed with SuperSecretProxyPw! for secret-oauth@internal.corp',
                'raw upstream 10.99.88.77:1080 eyJ.super.secret.access')
        RETURNING id
        "#,
    )
    .bind(&creds_enc)
    .bind(proxy_id)
    .fetch_one(&h.state.db)
    .await
    .unwrap();
    sqlx::query("INSERT INTO account_groups (account_id, group_id) VALUES ($1, 1)")
        .bind(acc_id)
        .execute(&h.state.db)
        .await
        .unwrap();
    h.state.reload_scheduler_snapshot().await;

    // 1. Exhaustive /api/v1/admin/* matrix: BOTH TL and Member MUST receive 403 ADMIN_REQUIRED on ALL endpoints!
    let admin_endpoints: Vec<(Method, String, Option<Value>)> = vec![
        (Method::GET, "/api/v1/admin/overview".into(), None),
        (Method::GET, "/api/v1/admin/teams".into(), None),
        (Method::POST, "/api/v1/admin/teams".into(), Some(json!({ "name": "X" }))),
        (Method::PUT, format!("/api/v1/admin/teams/{team_a_id}"), Some(json!({ "name": "Y" }))),
        (Method::DELETE, format!("/api/v1/admin/teams/{team_a_id}"), None),
        (Method::PUT, format!("/api/v1/admin/teams/{team_a_id}/members/{mem_id}/role"), Some(json!({ "team_role": "tl" }))),
        (Method::POST, format!("/api/v1/admin/teams/{team_a_id}/members/{pend_id}/approve"), None),
        (Method::GET, "/api/v1/admin/users".into(), None),
        (Method::DELETE, format!("/api/v1/admin/users/{mem_id}"), None),
        (Method::PUT, format!("/api/v1/admin/users/{mem_id}/role"), Some(json!({ "role": "admin" }))),
        (Method::PUT, format!("/api/v1/admin/users/{mem_id}/quota"), Some(json!({ "quota_limit_1d": "99" }))),
        (Method::POST, format!("/api/v1/admin/users/{mem_id}/reset-quota"), None),
        (Method::PUT, format!("/api/v1/admin/users/{mem_id}/team"), Some(json!({ "team_id": team_b_id }))),
        (Method::GET, "/api/v1/admin/keys".into(), None),
        (Method::DELETE, "/api/v1/admin/keys/1".into(), None),
        (Method::PUT, "/api/v1/admin/keys/1/status".into(), Some(json!({ "status": "disabled" }))),
        (Method::POST, "/api/v1/admin/keys/1/reset-quota".into(), None),
        (Method::GET, "/api/v1/admin/groups".into(), None),
        (Method::POST, "/api/v1/admin/groups".into(), Some(json!({ "name": "G" }))),
        (Method::PUT, "/api/v1/admin/groups/1".into(), Some(json!({ "name": "G" }))),
        (Method::DELETE, "/api/v1/admin/groups/1".into(), None),
        (Method::POST, "/api/v1/admin/scheduler/simulate".into(), Some(json!({ "group_id": 1 }))),
        (Method::GET, "/api/v1/admin/proxies".into(), None),
        (Method::POST, "/api/v1/admin/proxies".into(), Some(json!({ "name": "P", "host": "1.1.1.1", "port": 8080 }))),
        (Method::PUT, format!("/api/v1/admin/proxies/{proxy_id}"), Some(json!({ "name": "P2" }))),
        (Method::DELETE, format!("/api/v1/admin/proxies/{proxy_id}"), None),
        (Method::POST, format!("/api/v1/admin/proxies/{proxy_id}/probe"), None),
        (Method::GET, "/api/v1/admin/accounts".into(), None),
        (Method::POST, "/api/v1/admin/accounts".into(), Some(json!({ "name": "A", "credentials": {} }))),
        (Method::PUT, format!("/api/v1/admin/accounts/{acc_id}"), Some(json!({ "name": "A2" }))),
        (Method::DELETE, format!("/api/v1/admin/accounts/{acc_id}"), None),
        (Method::POST, format!("/api/v1/admin/accounts/{acc_id}/quota/refresh"), None),
        (Method::POST, format!("/api/v1/admin/accounts/{acc_id}/reset-status"), None),
        (Method::POST, "/api/v1/admin/openai/oauth/url".into(), None),
        (Method::POST, "/api/v1/admin/openai/oauth/exchange".into(), Some(json!({ "name": "O", "code": "1234", "state": "1234" }))),
        (Method::GET, "/api/v1/admin/settings".into(), None),
        (Method::PUT, "/api/v1/admin/settings".into(), Some(json!({ "log_level": "debug" }))),
        (Method::PUT, "/api/v1/admin/settings/registration".into(), Some(json!({ "enabled": true, "allowed_email_domains": ["example.com"] }))),
        (Method::GET, "/api/v1/admin/usage".into(), None),
        (Method::GET, "/api/v1/admin/errors".into(), None),
        (Method::GET, "/api/v1/admin/audit-logs".into(), None),
    ];

    for (method, path, body) in &admin_endpoints {
        let (st_tl, v_tl) = h.req(method.clone(), path, Some(&tl_tok), body.clone()).await;
        assert_eq!(st_tl, StatusCode::FORBIDDEN, "TL must be 403 on {method} {path}: {v_tl}");
        assert_eq!(v_tl["error"]["code"], "ADMIN_REQUIRED");

        let (st_m, v_m) = h.req(method.clone(), path, Some(&mem_tok), body.clone()).await;
        assert_eq!(st_m, StatusCode::FORBIDDEN, "Member must be 403 on {method} {path}: {v_m}");
        assert_eq!(v_m["error"]["code"], "ADMIN_REQUIRED");
    }

    // 2. Team cross-team, non-TL, non-existent team, and disabled team isolation
    for suffix in ["overview", "members", "keys", "usage", "errors", "pools"] {
        // TL accessing Team B -> 403 TEAM_ACCESS_DENIED
        let (st, v) = h
            .req(Method::GET, &format!("/api/v1/team/{team_b_id}/{suffix}"), Some(&tl_tok), None)
            .await;
        assert_eq!(st, StatusCode::FORBIDDEN, "cross-team {suffix}: {v}");
        assert_eq!(v["error"]["code"], "TEAM_ACCESS_DENIED");

        // Regular member accessing own Team A -> 403 TEAM_LEAD_REQUIRED
        let (st, v) = h
            .req(Method::GET, &format!("/api/v1/team/{team_a_id}/{suffix}"), Some(&mem_tok), None)
            .await;
        assert_eq!(st, StatusCode::FORBIDDEN, "member on team {suffix}: {v}");
        assert_eq!(v["error"]["code"], "TEAM_LEAD_REQUIRED");

        // Non-existent team -> 404 TEAM_NOT_FOUND (R2-198)
        let (st, v) = h
            .req(Method::GET, &format!("/api/v1/team/999999/{suffix}"), Some(&tl_tok), None)
            .await;
        assert_eq!(st, StatusCode::NOT_FOUND);
        assert_eq!(v["error"]["code"], "TEAM_NOT_FOUND");
    }

    // 3. Verify TL responses on own Team A are strictly anonymized (ZERO proxy IP/password/OAuth creds/raw errors, R2-006, R2-133)
    let (st, pools) = h
        .req(Method::GET, &format!("/api/v1/team/{team_a_id}/pools"), Some(&tl_tok), None)
        .await;
    assert_eq!(st, StatusCode::OK);
    let pools_raw = pools.to_string();
    for (idx, forbidden_secret) in [
        "10.99.88.77",
        "1080",
        "SuperSecretProxyPw!",
        "secret-oauth@internal.corp",
        "eyJ.super.secret",
        "rt_super_secret_refresh",
        "SecretOAuthAcc",
        "SecretProxy",
    ]
    .iter()
    .enumerate()
    {
        assert!(
            !pools_raw.contains(forbidden_secret),
            "R2-006 VIOLATION: TL pools response leaked forbidden fixture #{idx}"
        );
    }
    assert_eq!(pools["pools"][0]["nodes"][0]["alias"], "Node-1");
    assert_eq!(
        pools["pools"][0]["nodes"][0]["reason"],
        "Upstream credential or health error"
    );

    // Verify pending applicant's cross-team global quota/spend is masked (R2-133)
    let (st, members) = h
        .req(Method::GET, &format!("/api/v1/team/{team_a_id}/members"), Some(&tl_tok), None)
        .await;
    assert_eq!(st, StatusCode::OK);
    let pend_row = members["members"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["user_id"] == pend_id)
        .expect("pending applicant present");
    assert_eq!(pend_row["join_status"], "pending");
    assert!(pend_row["quota_limit_1d"].is_null());
    assert_eq!(pend_row["usage_total"], "0");

    // 4. Disabled team blocks TL immediately (SEC-07)
    let (st, _) = h
        .req(
            Method::PUT,
            &format!("/api/v1/admin/teams/{team_a_id}"),
            Some(&admin_tok),
            Some(json!({ "status": "disabled" })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, v) = h
        .req(Method::GET, &format!("/api/v1/team/{team_a_id}/overview"), Some(&tl_tok), None)
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    assert_eq!(v["error"]["code"], "TEAM_DISABLED");
}

#[tokio::test]
async fn test_disabled_user_never_accidentally_unblocked_matrix() {
    let h = CtlHarness::new().await;
    let (admin_tok, _) = h.admin_login().await;
    let (st, _) = h
        .req(
            Method::PUT,
            "/api/v1/admin/settings/registration",
            Some(&admin_tok),
            Some(json!({ "enabled": true, "allowed_email_domains": ["example.com"] })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let (_, team_open) = h
        .req(
            Method::POST,
            "/api/v1/admin/teams",
            Some(&admin_tok),
            Some(json!({ "name": "OpenT", "join_policy": "open", "default_group_id": 1 })),
        )
        .await;
    let open_tid = team_open["id"].as_i64().unwrap();
    let (_, team_appr) = h
        .req(
            Method::POST,
            "/api/v1/admin/teams",
            Some(&admin_tok),
            Some(json!({ "name": "ApprT", "join_policy": "approval", "default_group_id": 1 })),
        )
        .await;
    let appr_tid = team_appr["id"].as_i64().unwrap();

    // User 1: applies to approval team, then gets disabled -> approve_team_member MUST reject (F-009)
    let u1_pw = fixture_pw();
    let (u1_tok, u1_id) = h.register_member("u1@example.com", &u1_pw, None).await;
    let (st, _) = h
        .req(Method::POST, "/api/v1/me/join-team", Some(&u1_tok), Some(json!({ "team_id": appr_tid })))
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = h
        .req(
            Method::PUT,
            &format!("/api/v1/admin/users/{u1_id}/quota"),
            Some(&admin_tok),
            Some(json!({ "status": "disabled" })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let (st, v) = h
        .req(
            Method::POST,
            &format!("/api/v1/admin/teams/{appr_tid}/members/{u1_id}/approve"),
            Some(&admin_tok),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(v["error"]["code"], "USER_DISABLED");

    // Reassigning disabled user into a team -> 409 USER_DISABLED
    let (st, v) = h
        .req(
            Method::PUT,
            &format!("/api/v1/admin/users/{u1_id}/team"),
            Some(&admin_tok),
            Some(json!({ "team_id": open_tid })),
        )
        .await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(v["error"]["code"], "USER_DISABLED");

    // Removing disabled user from team (team_id: null) MUST keep status='disabled'!
    let (st, _) = h
        .req(
            Method::PUT,
            &format!("/api/v1/admin/users/{u1_id}/team"),
            Some(&admin_tok),
            Some(json!({ "team_id": null })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let u1_st: String = sqlx::query_scalar("SELECT status FROM users WHERE id = $1")
        .bind(u1_id)
        .fetch_one(&h.state.db)
        .await
        .unwrap();
    assert_eq!(u1_st, "disabled");

    // User 2: active in open_tid with an API key, then gets disabled ->
    // (a) F-002 warm-L1 self-unblock via join_team / switch_team MUST fail with 403 USER_DISABLED!
    // (b) admin_update_key_status(active) MUST fail with 409 USER_NOT_ACTIVE!
    // (c) delete_team(open_tid) MUST keep User 2 strictly 'disabled'!
    let u2_pw = fixture_pw();
    let (u2_tok, u2_id) = h.register_member("u2@example.com", &u2_pw, None).await;
    let (st, _) = h
        .req(Method::POST, "/api/v1/me/join-team", Some(&u2_tok), Some(json!({ "team_id": open_tid })))
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, k2) = h
        .req(Method::POST, "/api/v1/me/keys", Some(&u2_tok), Some(json!({ "name": "U2Key" })))
        .await;
    assert_eq!(st, StatusCode::OK);
    let k2_id = k2["id"].as_i64().unwrap();

    // Warm L1 cache with ("active", "member", 1) then disable directly in PG to simulate F-002 stale-L1 window
    let (st, _) = h.req(Method::GET, "/api/v1/auth/me", Some(&u2_tok), None).await;
    assert_eq!(st, StatusCode::OK);
    sqlx::query("UPDATE users SET status = 'disabled' WHERE id = $1")
        .bind(u2_id)
        .execute(&h.state.db)
        .await
        .unwrap();

    let (st, v) = h
        .req(Method::POST, "/api/v1/me/switch-team", Some(&u2_tok), Some(json!({ "team_id": appr_tid })))
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN, "F-002: disabled user must not self-unblock via switch_team: {v}");
    assert_eq!(v["error"]["code"], "USER_DISABLED");

    let (st, v) = h
        .req(Method::POST, "/api/v1/me/join-team", Some(&u2_tok), Some(json!({ "team_id": appr_tid })))
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN, "F-002: disabled user must not self-unblock via join_team: {v}");
    assert_eq!(v["error"]["code"], "USER_DISABLED");

    // Admin trying to re-enable disabled user's key -> 409 USER_NOT_ACTIVE
    let (st, v) = h
        .req(
            Method::PUT,
            &format!("/api/v1/admin/keys/{k2_id}/status"),
            Some(&admin_tok),
            Some(json!({ "status": "active" })),
        )
        .await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(v["error"]["code"], "USER_NOT_ACTIVE");

    // Deleting open_tid MUST preserve u2.status = 'disabled'
    let (st, _) = h
        .req(Method::DELETE, &format!("/api/v1/admin/teams/{open_tid}"), Some(&admin_tok), None)
        .await;
    assert_eq!(st, StatusCode::OK);
    let u2_st: String = sqlx::query_scalar("SELECT status FROM users WHERE id = $1")
        .bind(u2_id)
        .fetch_one(&h.state.db)
        .await
        .unwrap();
    assert_eq!(u2_st, "disabled");
}

#[tokio::test]
async fn test_cross_pool_prevention_and_api_key_auth_invalidation_matrix() {
    let h = CtlHarness::new().await;
    let (admin_tok, _) = h.admin_login().await;
    let (st, _) = h
        .req(
            Method::PUT,
            "/api/v1/admin/settings/registration",
            Some(&admin_tok),
            Some(json!({ "enabled": true, "allowed_email_domains": ["example.com"] })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    // Create Group G2 & Teams T1 (G1), T2 (G2), T3 (no default_group_id)
    let (_, g2) = h
        .req(Method::POST, "/api/v1/admin/groups", Some(&admin_tok), Some(json!({ "name": "Pool2" })))
        .await;
    let g2_id = g2["id"].as_i64().unwrap();

    let (_, t1) = h
        .req(
            Method::POST,
            "/api/v1/admin/teams",
            Some(&admin_tok),
            Some(json!({ "name": "T1", "join_policy": "open", "default_group_id": 1 })),
        )
        .await;
    let t1_id = t1["id"].as_i64().unwrap();
    let (_, t2) = h
        .req(
            Method::POST,
            "/api/v1/admin/teams",
            Some(&admin_tok),
            Some(json!({ "name": "T2", "join_policy": "open", "default_group_id": g2_id })),
        )
        .await;
    let t2_id = t2["id"].as_i64().unwrap();
    let (_, t3) = h
        .req(
            Method::POST,
            "/api/v1/admin/teams",
            Some(&admin_tok),
            Some(json!({ "name": "T3NoGroup", "join_policy": "open" })),
        )
        .await;
    let t3_id = t3["id"].as_i64().unwrap();

    // Register member Bob, join T1, create key K1 with IPv6 ACL to verify R2-242 + data-plane auth!
    let bob_pw = fixture_pw();
    let (bob_tok, bob_id) = h.register_member("bob@example.com", &bob_pw, Some("Bob")).await;
    let (st, _) = h
        .req(Method::POST, "/api/v1/me/join-team", Some(&bob_tok), Some(json!({ "team_id": t1_id })))
        .await;
    assert_eq!(st, StatusCode::OK);

    // Create key with IPv6 ::1/64 whitelist + explicit IPv4 198.51.100.5/32 whitelist and 198.51.100.9 blacklist
    let (st, k1) = h
        .req(
            Method::POST,
            "/api/v1/me/keys",
            Some(&bob_tok),
            Some(json!({
                "name": "BobKey1",
                "group_id": 1,
                "ip_whitelist": ["::1/64", "198.51.100.5"],
                "ip_blacklist": ["198.51.100.9"]
            })),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "create key failed: {k1}");
    let k1_plain = k1["key"].as_str().unwrap().to_string();

    // Invalid key hits negative cache
    let err = authenticate_api_key(&h.state, "sk-nonexistent-key", "198.51.100.5", true)
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 401);
    let err2 = authenticate_api_key(&h.state, "sk-nonexistent-key", "198.51.100.5", true)
        .await
        .unwrap_err();
    assert_eq!(err2.status_code(), 401);

    // R2-242 regression: IPv4 127.0.0.1 MUST NOT match IPv6 ::1/64 whitelist!
    let err = authenticate_api_key(&h.state, &k1_plain, "127.0.0.1", true)
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 403, "R2-242: IPv4 must not match IPv6 ::1/64 whitelist");

    // Blacklisted IP blocked
    let err = authenticate_api_key(&h.state, &k1_plain, "198.51.100.9", true)
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 403);

    // Allowed IPv4 & IPv6 succeed (populates L1 cache)
    assert!(authenticate_api_key(&h.state, &k1_plain, "198.51.100.5", true).await.is_ok());
    assert!(authenticate_api_key(&h.state, &k1_plain, "::1", true).await.is_ok());

    // 1. Self-service switch_team T1 -> T2 disables K1 (bound to G1) and invalidates L1 cache immediately!
    let (st, sw) = h
        .req(Method::POST, "/api/v1/me/switch-team", Some(&bob_tok), Some(json!({ "team_id": t2_id })))
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(sw["disabled_key_count"], 1);
    let err = authenticate_api_key(&h.state, &k1_plain, "198.51.100.5", true)
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 403, "K1 must be rejected immediately after switch_team");

    // 2. Create K2 in T2 (G2), then reassign with migrate_keys_to_default_group=true to T3 (no default_group_id) -> F-005!
    let (st, k2) = h
        .req(Method::POST, "/api/v1/me/keys", Some(&bob_tok), Some(json!({ "name": "BobKey2" })))
        .await;
    assert_eq!(st, StatusCode::OK);
    let k2_id = k2["id"].as_i64().unwrap();
    let k2_plain = k2["key"].as_str().unwrap().to_string();
    assert!(authenticate_api_key(&h.state, &k2_plain, "127.0.0.1", true).await.is_ok());

    let (st, ra) = h
        .req(
            Method::PUT,
            &format!("/api/v1/admin/users/{bob_id}/team"),
            Some(&admin_tok),
            Some(json!({ "team_id": t3_id, "migrate_keys_to_default_group": true })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(ra["keys_affected"], 1, "F-005: old-pool key must be disabled when target has no default group");
    let k2_st: String = sqlx::query_scalar("SELECT status FROM api_keys WHERE id = $1")
        .bind(k2_id)
        .fetch_one(&h.state.db)
        .await
        .unwrap();
    assert_eq!(k2_st, "disabled");
    assert!(authenticate_api_key(&h.state, &k2_plain, "127.0.0.1", true).await.is_err());

    // 3. Reassign Bob back to T2, create K3, then admin clears T2's group_ids=[] (F-043) -> K3 auto-disabled!
    let (st, _) = h
        .req(
            Method::PUT,
            &format!("/api/v1/admin/users/{bob_id}/team"),
            Some(&admin_tok),
            Some(json!({ "team_id": t2_id })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, k3) = h
        .req(Method::POST, "/api/v1/me/keys", Some(&bob_tok), Some(json!({ "name": "BobKey3" })))
        .await;
    assert_eq!(st, StatusCode::OK);
    let k3_plain = k3["key"].as_str().unwrap().to_string();
    assert!(authenticate_api_key(&h.state, &k3_plain, "127.0.0.1", true).await.is_ok());

    let (st, _) = h
        .req(
            Method::PUT,
            &format!("/api/v1/admin/teams/{t2_id}"),
            Some(&admin_tok),
            Some(json!({ "group_ids": [] })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let t2_dg: Option<i64> = sqlx::query_scalar("SELECT default_group_id FROM teams WHERE id = $1")
        .bind(t2_id)
        .fetch_one(&h.state.db)
        .await
        .unwrap();
    assert_eq!(t2_dg, None, "F-043: clearing group_ids must clear stale default_group_id");
    assert!(authenticate_api_key(&h.state, &k3_plain, "127.0.0.1", true).await.is_err());

    // 4. Re-bind G2 to T2, create K4, disable Team T2 -> authenticate_api_key enforces TEAM_INACTIVE (R2-142)!
    let (st, _) = h
        .req(
            Method::PUT,
            &format!("/api/v1/admin/teams/{t2_id}"),
            Some(&admin_tok),
            Some(json!({ "default_group_id": g2_id, "group_ids": [g2_id] })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, k4) = h
        .req(Method::POST, "/api/v1/me/keys", Some(&bob_tok), Some(json!({ "name": "BobKey4" })))
        .await;
    assert_eq!(st, StatusCode::OK);
    let k4_plain = k4["key"].as_str().unwrap().to_string();
    assert!(authenticate_api_key(&h.state, &k4_plain, "127.0.0.1", true).await.is_ok());

    let (st, _) = h
        .req(
            Method::PUT,
            &format!("/api/v1/admin/teams/{t2_id}"),
            Some(&admin_tok),
            Some(json!({ "status": "disabled" })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let err = authenticate_api_key(&h.state, &k4_plain, "127.0.0.1", true)
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 403, "R2-142: disabled team must reject inference");

    // Re-enable T2, then delete_team(T2) -> F-008 auto-disables K4 and moves Bob to pending_team
    let (st, _) = h
        .req(
            Method::PUT,
            &format!("/api/v1/admin/teams/{t2_id}"),
            Some(&admin_tok),
            Some(json!({ "status": "active" })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, del_t2) = h
        .req(Method::DELETE, &format!("/api/v1/admin/teams/{t2_id}"), Some(&admin_tok), None)
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(del_t2["disabled_keys"], 1, "F-008: delete_team must disable active member keys");
    assert!(authenticate_api_key(&h.state, &k4_plain, "127.0.0.1", true).await.is_err());

    // 5. R2-244: Setting teamless member directly to active MUST fail (409 NO_ACTIVE_TEAM);
    // setting active member to pending_team clears team_members, disables keys, bumps token_version,
    // blocks POST /me/keys, and allows re-joining cleanly!
    let (st, v) = h
        .req(
            Method::PUT,
            &format!("/api/v1/admin/users/{bob_id}/quota"),
            Some(&admin_tok),
            Some(json!({ "status": "active" })),
        )
        .await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(v["error"]["code"], "NO_ACTIVE_TEAM");

    // Re-login Bob (since delete_team bumped token_version), join T1, create K5
    let (st, bob_login) = h
        .req(
            Method::POST,
            "/api/v1/auth/login",
            None,
            Some(json!({ "email": "bob@example.com", "password": &bob_pw })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let bob_tok2 = bob_login["token"].as_str().unwrap().to_string();
    let (st, _) = h
        .req(Method::POST, "/api/v1/me/join-team", Some(&bob_tok2), Some(json!({ "team_id": t1_id })))
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, k5) = h
        .req(Method::POST, "/api/v1/me/keys", Some(&bob_tok2), Some(json!({ "name": "BobKey5" })))
        .await;
    assert_eq!(st, StatusCode::OK);
    let k5_plain = k5["key"].as_str().unwrap().to_string();

    // Place Bob into pending_team via admin update_user_quota
    let (st, _) = h
        .req(
            Method::PUT,
            &format!("/api/v1/admin/users/{bob_id}/quota"),
            Some(&admin_tok),
            Some(json!({ "status": "pending_team" })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    // K5 disabled & old JWT revoked
    assert!(authenticate_api_key(&h.state, &k5_plain, "127.0.0.1", true).await.is_err());
    let (st, _) = h.req(Method::GET, "/api/v1/auth/me", Some(&bob_tok2), None).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);

    // Fresh login in pending_team -> cannot create key (403 USER_INACTIVE), CAN join T1 without 409 ALREADY_IN_TEAM!
    let (st, bob_login3) = h
        .req(
            Method::POST,
            "/api/v1/auth/login",
            None,
            Some(json!({ "email": "bob@example.com", "password": &bob_pw })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let bob_tok3 = bob_login3["token"].as_str().unwrap().to_string();
    let (st, v) = h
        .req(Method::POST, "/api/v1/me/keys", Some(&bob_tok3), Some(json!({ "name": "ShouldFail" })))
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    assert_eq!(v["error"]["code"], "USER_INACTIVE");

    let (st, _) = h
        .req(Method::POST, "/api/v1/me/join-team", Some(&bob_tok3), Some(json!({ "team_id": t1_id })))
        .await;
    assert_eq!(st, StatusCode::OK, "R2-244: pending_team user must be able to rejoin without ALREADY_IN_TEAM deadlock");

    // 6. Expired key & disabled group checks in authenticate_api_key
    let (st, k6) = h
        .req(Method::POST, "/api/v1/me/keys", Some(&bob_tok3), Some(json!({ "name": "ExpKey" })))
        .await;
    assert_eq!(st, StatusCode::OK);
    let k6_id = k6["id"].as_i64().unwrap();
    let k6_plain = k6["key"].as_str().unwrap().to_string();
    sqlx::query("UPDATE api_keys SET expires_at = now() - interval '1 minute' WHERE id = $1")
        .bind(k6_id)
        .execute(&h.state.db)
        .await
        .unwrap();
    h.state.caches.invalidate_all_auth();
    let err = authenticate_api_key(&h.state, &k6_plain, "127.0.0.1", true)
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 403);
    // With enforce_active_for_inference=false (metadata lookup), expired key still authenticates
    assert!(authenticate_api_key(&h.state, &k6_plain, "127.0.0.1", false).await.is_ok());

    sqlx::query("UPDATE api_keys SET expires_at = NULL WHERE id = $1")
        .bind(k6_id)
        .execute(&h.state.db)
        .await
        .unwrap();
    let (st, _) = h
        .req(Method::PUT, "/api/v1/admin/groups/1", Some(&admin_tok), Some(json!({ "status": "disabled" })))
        .await;
    assert_eq!(st, StatusCode::OK);
    let err = authenticate_api_key(&h.state, &k6_plain, "127.0.0.1", true)
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 403);

    // 7. Direct active-key cross-pool guard (`!snap.group_permitted_for_team` -> 403 GROUP_NOT_PERMITTED, auth.rs:527)
    let (st, _) = h
        .req(Method::PUT, "/api/v1/admin/groups/1", Some(&admin_tok), Some(json!({ "status": "active" })))
        .await;
    assert_eq!(st, StatusCode::OK);
    // Point k6 directly to active g2_id (not permitted for Bob's current Team T1) while keeping k6 active
    sqlx::query("UPDATE api_keys SET group_id = $2, status = 'active' WHERE id = $1")
        .bind(k6_id)
        .bind(g2_id)
        .execute(&h.state.db)
        .await
        .unwrap();
    h.state.caches.invalidate_all_auth();
    let err = authenticate_api_key(&h.state, &k6_plain, "127.0.0.1", true)
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), 403);
    assert!(format!("{err}").contains("not permitted"));

    // 8. Bootstrap & init_app_state secret / log_filter guardrails (lib.rs coverage)
    assert!(build_scoped_log_filter("debug").to_string().contains("apicloud_server=debug"));
    assert!(build_scoped_log_filter("trace").to_string().contains("apicloud_server=trace"));
    assert_eq!(build_scoped_log_filter("info").to_string(), "info");
    assert_eq!(build_scoped_log_filter("").to_string(), "info");
    assert_eq!(
        build_scoped_log_filter("warn,apicloud_server=debug").to_string(),
        "apicloud_server=debug,warn"
    );
    assert_eq!(build_scoped_log_filter("invalid[[filter").to_string(), "info");

    let mut bad_jwt_cfg = make_test_config();
    bad_jwt_cfg.jwt_secret = "change_me_jwt_secret_1234567890".into();
    assert!(init_app_state(Arc::new(bad_jwt_cfg), Arc::new(|_| {}), false).await.is_err());

    let mut short_jwt_cfg = make_test_config();
    short_jwt_cfg.jwt_secret = "short".into();
    assert!(init_app_state(Arc::new(short_jwt_cfg), Arc::new(|_| {}), false).await.is_err());

    let mut bad_enc_cfg = make_test_config();
    bad_enc_cfg.encryption_key = "replace_with_key_1234567890".into();
    assert!(init_app_state(Arc::new(bad_enc_cfg), Arc::new(|_| {}), false).await.is_err());

    let mut short_enc_cfg = make_test_config();
    short_enc_cfg.encryption_key = "tiny".into();
    assert!(init_app_state(Arc::new(short_enc_cfg), Arc::new(|_| {}), false).await.is_err());

    // Invalid ADMIN_EMAIL & weak ADMIN_PASSWORD rejected on fresh bootstrap
    sqlx::query("UPDATE users SET deleted_at = now(), status = 'disabled' WHERE role = 'admin'")
        .execute(&h.state.db)
        .await
        .unwrap();
    let mut bad_email_cfg = make_test_config();
    bad_email_cfg.admin_email = "not-an-email".into();
    assert!(bootstrap_initial_admin_and_group(&h.state.db, &bad_email_cfg).await.is_err());
    let mut weak_pw_cfg = make_test_config();
    weak_pw_cfg.admin_password = "123".into();
    assert!(bootstrap_initial_admin_and_group(&h.state.db, &weak_pw_cfg).await.is_err());
    // Restore admin cleanly
    bootstrap_initial_admin_and_group(&h.state.db, &h.cfg).await.unwrap();
}

// WEIGHTED-SAFE: background expiry sweep, proactive OAuth filter, and PubSub test with no data-plane scheduling
#[tokio::test]
async fn test_round2_lib_background_tasks_pubsub_readyz_cors_smtp_and_auth_rate_limits() {
    // -------------------------------------------------------------------------
    // PART 1: `lib.rs` init_app_state(spawn_background_tasks = true) + empty secret fallback
    //         + default admin password warning + 5 PubSub invalidation handlers + expiry/proactive sweeps
    // -------------------------------------------------------------------------
    let h = CtlHarness::new().await;
    let (admin_tok, _) = h.admin_login().await;

    // Seed an expired active account (should be auto-paused on first 60s interval tick)
    // and OAuth accounts covering all proactive-refresh filter branches (disabled, expired, no refresh_token,
    // and near-expiry with disabled proxy -> fail-closed InProgressOrTransient without ANY network call).
    let disabled_proxy_id: i64 = sqlx::query_scalar(
        "INSERT INTO proxies (name, protocol, host, port, status, max_accounts) VALUES ('BgDisabledProxy', 'http', '203.0.113.77', 8080, 'disabled', 5) RETURNING id",
    )
    .fetch_one(&h.state.db)
    .await
    .unwrap();

    // Test default fallback password bootstrap warn + empty jwt_secret/encryption_key fallback in `security_secrets`
    sqlx::query("DELETE FROM security_secrets WHERE key IN ('jwt_secret', 'encryption_key')")
        .execute(&h.state.db)
        .await
        .unwrap();
    sqlx::query("UPDATE users SET deleted_at = now(), status = 'disabled' WHERE role = 'admin'")
        .execute(&h.state.db)
        .await
        .unwrap();

    let mut bg_cfg = make_test_config();
    bg_cfg.jwt_secret = String::new();
    bg_cfg.encryption_key = String::new();
    bg_cfg.admin_password = "Admin123456!".into();
    // Run `init_app_state` once with `false` to populate fallback keys, then seed accounts encrypted with that fallback key!
    let seed_state = init_app_state(Arc::new(bg_cfg.clone()), Arc::new(|_| {}), false)
        .await
        .expect("init_app_state with empty fallback secrets");
    let fb_aes = *seed_state.aes_key_ref();

    let expired_acc_id: i64 = sqlx::query_scalar(
        "INSERT INTO accounts (name, auth_type, credentials_encrypted, status, schedulable, expires_at, auto_pause_on_expired) VALUES ('BgExpiredAcc', 'oauth', $1, 'active', TRUE, $2, TRUE) RETURNING id",
    )
    .bind(encrypt_secret(&fb_aes, r#"{"access_token":"old","refresh_token":"rt"}"#).unwrap())
    .bind(Utc::now() - Duration::minutes(5))
    .fetch_one(&seed_state.db)
    .await
    .unwrap();
    let _no_rt_acc_id: i64 = sqlx::query_scalar(
        "INSERT INTO accounts (name, auth_type, credentials_encrypted, status, schedulable) VALUES ('BgNoRtAcc', 'oauth', $1, 'active', TRUE) RETURNING id",
    )
    .bind(encrypt_secret(&fb_aes, r#"{"access_token":""}"#).unwrap())
    .fetch_one(&seed_state.db)
    .await
    .unwrap();
    let _disabled_acc_id: i64 = sqlx::query_scalar(
        "INSERT INTO accounts (name, auth_type, credentials_encrypted, status, schedulable) VALUES ('BgDisabledAcc', 'oauth', $1, 'disabled', FALSE) RETURNING id",
    )
    .bind(encrypt_secret(&fb_aes, r#"{"access_token":"x","refresh_token":"rt"}"#).unwrap())
    .fetch_one(&seed_state.db)
    .await
    .unwrap();
    let near_exp_creds = json!({
        "access_token": "near-exp",
        "refresh_token": "rt-fail-closed-proxy",
        "token_expires_at": (Utc::now() + Duration::minutes(2)).to_rfc3339()
    });
    let _proactive_proxy_acc_id: i64 = sqlx::query_scalar(
        "INSERT INTO accounts (name, auth_type, credentials_encrypted, status, schedulable, proxy_id) VALUES ('BgProactiveFailClosed', 'oauth', $1, 'active', TRUE, $2) RETURNING id",
    )
    .bind(encrypt_secret(&fb_aes, &near_exp_creds.to_string()).unwrap())
    .bind(disabled_proxy_id)
    .fetch_one(&seed_state.db)
    .await
    .unwrap();
    seed_state.db.close().await;

    // Now launch with `spawn_background_tasks = true`!
    let bg_state = init_app_state(Arc::new(bg_cfg), Arc::new(|_| {}), true)
        .await
        .expect("init_app_state with background tasks");

    // 1a. Verify first tick of expiry sweep auto-pauses `BgExpiredAcc` (deterministic poll, <= 5s)
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let sched: bool = sqlx::query_scalar("SELECT schedulable FROM accounts WHERE id = $1")
            .bind(expired_acc_id)
            .fetch_one(&bg_state.db)
            .await
            .unwrap();
        if !sched {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "Background expiry sweep did not auto-pause expired account within 5s"
        );
        tokio::task::yield_now().await;
    }

    // 1b. Publish all 5 PubSub invalidation events from a peer node_id & deterministically assert side-effects!
    // Wait briefly for PubSub subscriber to register by retrying ModelsCache invalidation deterministically.
    bg_state
        .models_l1
        .insert("probe-key".into(), ("e1".into(), "{}".into()));
    let pub_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let _ = publish_invalidation_from(
            &bg_state.redis,
            &InvalidationEvent::ModelsCache,
            Some("peer-node-r2"),
        )
        .await;
        if bg_state.models_l1.get("probe-key").is_none() {
            break;
        }
        assert!(
            tokio::time::Instant::now() < pub_deadline,
            "PubSub ModelsCache invalidation was not observed within 5s"
        );
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }

    // EwmaReset
    bg_state.ewma.record_success(expired_acc_id, 120.0);
    assert!(bg_state.ewma.get(expired_acc_id).samples >= 1);
    publish_invalidation_from(
        &bg_state.redis,
        &InvalidationEvent::EwmaReset { account_id: expired_acc_id },
        Some("peer-node-r2"),
    )
    .await
    .unwrap();
    let ewma_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
    while bg_state.ewma.get(expired_acc_id).samples != 0 {
        assert!(tokio::time::Instant::now() < ewma_deadline, "EwmaReset PubSub not processed");
        tokio::task::yield_now().await;
    }

    // PricingOverrides
    let rev_before = bg_state.pricing_rev.load(std::sync::atomic::Ordering::SeqCst);
    publish_invalidation_from(
        &bg_state.redis,
        &InvalidationEvent::PricingOverrides,
        Some("peer-node-r2"),
    )
    .await
    .unwrap();
    let pr_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
    while bg_state.pricing_rev.load(std::sync::atomic::Ordering::SeqCst) == rev_before {
        assert!(tokio::time::Instant::now() < pr_deadline, "PricingOverrides PubSub not processed");
        tokio::task::yield_now().await;
    }

    // Settings
    sqlx::query(
        "INSERT INTO settings (key, value) VALUES ('runtime_settings', $1) ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
    )
    .bind(json!({ "site_name": "PubSubUpdatedSite" }))
    .execute(&bg_state.db)
    .await
    .unwrap();
    publish_invalidation_from(
        &bg_state.redis,
        &InvalidationEvent::Settings,
        Some("peer-node-r2"),
    )
    .await
    .unwrap();
    let set_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
    while bg_state.settings.load().site_name != "PubSubUpdatedSite" {
        assert!(tokio::time::Instant::now() < set_deadline, "Settings PubSub not processed");
        tokio::task::yield_now().await;
    }

    // Scheduler
    sqlx::query("UPDATE accounts SET name = 'BgRenamedByPeer' WHERE id = $1")
        .bind(expired_acc_id)
        .execute(&bg_state.db)
        .await
        .unwrap();
    publish_invalidation_from(
        &bg_state.redis,
        &InvalidationEvent::Scheduler,
        Some("peer-node-r2"),
    )
    .await
    .unwrap();
    let sch_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
    while bg_state
        .snapshots
        .load()
        .by_id
        .get(&expired_acc_id)
        .map(|a| a.name.as_str())
        != Some("BgRenamedByPeer")
    {
        assert!(tokio::time::Instant::now() < sch_deadline, "Scheduler PubSub not processed");
        tokio::task::yield_now().await;
    }

    // 1c. `readyz_handler` 503 branch: cancel background tasks, close `bg_state.db`, then GET /readyz -> 503!
    bg_state.shutdown_token.cancel();
    let bg_router = build_router(bg_state.clone());
    bg_state.db.close().await;
    let readyz_resp = bg_router
        .oneshot(Request::builder().uri("/readyz").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(readyz_resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    let readyz_bytes = axum::body::to_bytes(readyz_resp.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let readyz_json: Value = serde_json::from_slice(&readyz_bytes).unwrap();
    assert_eq!(readyz_json["status"], "not_ready");
    assert_eq!(readyz_json["postgres"], "error");
    assert_eq!(readyz_json["redis"], "ok");

    // 1d. `build_router` CORS negative branches: invalid UTF-8 Origin, unparseable URL, missing Host header, trust_proxy_headers=false ignores X-Forwarded-Host
    let cors_router = build_router(h.state.clone());
    for bad_origin in [
        HeaderValue::from_bytes(b"\xff\xfe").unwrap(),
        HeaderValue::from_static("not-a-valid-origin"),
        HeaderValue::from_static("https://evil.example.com"),
    ] {
        let resp = cors_router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::OPTIONS)
                    .uri("/api/v1/settings/public")
                    .header(header::ORIGIN, bad_origin)
                    .header("x-forwarded-host", "evil.example.com")
                    .header("x-forwarded-proto", "https")
                    .header(header::ACCESS_CONTROL_REQUEST_METHOD, "GET")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(resp.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN).is_none());
    }

    // 1e. `run_builtin_healthcheck` EOF & connection-refused branches
    let eof_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let eof_port = eof_listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        if let Ok((sock, _)) = eof_listener.accept().await {
            drop(sock);
        }
    });
    let rc_eof = tokio::task::spawn_blocking(move || {
        run_builtin_healthcheck("127.0.0.1", &eof_port.to_string())
    })
    .await
    .unwrap();
    assert_eq!(rc_eof, 1);

    // Closed port (bind then drop) -> connect refused -> returns 1
    let closed_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let closed_port = closed_listener.local_addr().unwrap().port();
    drop(closed_listener);
    let rc_refused = tokio::task::spawn_blocking(move || {
        run_builtin_healthcheck("127.0.0.1", &closed_port.to_string())
    })
    .await
    .unwrap();
    assert_eq!(rc_refused, 1);

    // Restore clean admin & settings on main harness `h` before Part 2
    sqlx::query("DELETE FROM settings WHERE key = 'runtime_settings'")
        .execute(&h.state.db)
        .await
        .unwrap();
    sqlx::query("UPDATE users SET deleted_at = now(), status = 'disabled' WHERE role = 'admin'")
        .execute(&h.state.db)
        .await
        .unwrap();
    bootstrap_initial_admin_and_group(&h.state.db, &h.cfg).await.unwrap();
    h.state.reload_runtime_settings().await;
    h.state.caches.invalidate_all_auth();
    drop(admin_tok);
    let (admin_tok, _) = h.admin_login().await;

    // -------------------------------------------------------------------------
    // PART 2: `auth_routes.rs` SMTP branches + OTP daily cap + register/login/change_password 429s + profile branches
    // -------------------------------------------------------------------------
    let (st, _) = h
        .req(
            Method::PUT,
            "/api/v1/admin/settings/registration",
            Some(&admin_tok),
            Some(json!({ "enabled": true, "allowed_email_domains": ["example.com"] })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    drop(h);

    // 2a. SMTP_NOT_CONFIGURED (mode=Smtp, host="")
    let mut smtp_cfg = make_test_config();
    smtp_cfg.email_verification_mode = EmailVerificationMode::Smtp;
    smtp_cfg.smtp = SmtpConfig {
        host: String::new(),
        port: 587,
        username: String::new(),
        password: String::new(),
        from: "noreply@example.com".into(),
    };
    let h_smtp = CtlHarness::with_config(smtp_cfg).await;
    let (adm_s, _) = h_smtp.admin_login().await;
    let (st, _) = h_smtp
        .req(
            Method::PUT,
            "/api/v1/admin/settings/registration",
            Some(&adm_s),
            Some(json!({ "enabled": true, "allowed_email_domains": ["example.com"] })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, v) = h_smtp
        .req(Method::POST, "/api/v1/auth/send-verify-code", None, Some(json!({ "email": "smtp1@example.com", "purpose": "register" })))
        .await;
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(v["error"]["code"], "SMTP_NOT_CONFIGURED");
    drop(h_smtp);

    // 2b. Invalid SMTP_FROM -> 500 + rollback OTP & CAS cooldown release
    let mut smtp_bad_from = make_test_config();
    smtp_bad_from.email_verification_mode = EmailVerificationMode::Smtp;
    smtp_bad_from.smtp = SmtpConfig {
        host: "127.0.0.1".into(),
        port: closed_port,
        username: String::new(),
        password: String::new(),
        from: "invalid-from-address".into(),
    };
    let h_bad_from = CtlHarness::with_config(smtp_bad_from).await;
    let (adm_bf, _) = h_bad_from.admin_login().await;
    let _ = h_bad_from
        .req(
            Method::PUT,
            "/api/v1/admin/settings/registration",
            Some(&adm_bf),
            Some(json!({ "enabled": true, "allowed_email_domains": ["example.com"] })),
        )
        .await;
    let (st, _) = h_bad_from
        .req(Method::POST, "/api/v1/auth/send-verify-code", None, Some(json!({ "email": "bf@example.com", "purpose": "register" })))
        .await;
    assert_eq!(st, StatusCode::INTERNAL_SERVER_ERROR);
    drop(h_bad_from);

    // 2c. SMTP port 465 (`relay()`) with credentials against closed loopback port -> 500 + rollback
    let mut smtp_465 = make_test_config();
    smtp_465.email_verification_mode = EmailVerificationMode::Smtp;
    smtp_465.smtp = SmtpConfig {
        host: "127.0.0.1".into(),
        port: 465,
        username: "smtp_user".into(),
        password: "smtp_password".into(),
        from: "noreply@example.com".into(),
    };
    let h_465 = CtlHarness::with_config(smtp_465).await;
    let (adm_465, _) = h_465.admin_login().await;
    let _ = h_465
        .req(
            Method::PUT,
            "/api/v1/admin/settings/registration",
            Some(&adm_465),
            Some(json!({ "enabled": true, "allowed_email_domains": ["example.com"] })),
        )
        .await;
    let (st, _) = h_465
        .req(Method::POST, "/api/v1/auth/send-verify-code", None, Some(json!({ "email": "s465@example.com", "purpose": "register" })))
        .await;
    assert_eq!(st, StatusCode::INTERNAL_SERVER_ERROR);
    drop(h_465);

    // 2d. SMTP port != 465 (`starttls_relay()`) against closed loopback port -> 500 + rollback
    let mut smtp_587 = make_test_config();
    smtp_587.email_verification_mode = EmailVerificationMode::Smtp;
    smtp_587.smtp = SmtpConfig {
        host: "127.0.0.1".into(),
        port: closed_port,
        username: String::new(),
        password: String::new(),
        from: "noreply@example.com".into(),
    };
    let h_587 = CtlHarness::with_config(smtp_587).await;
    let (adm_587, _) = h_587.admin_login().await;
    let _ = h_587
        .req(
            Method::PUT,
            "/api/v1/admin/settings/registration",
            Some(&adm_587),
            Some(json!({ "enabled": true, "allowed_email_domains": ["example.com"] })),
        )
        .await;
    let (st, _) = h_587
        .req(Method::POST, "/api/v1/auth/send-verify-code", None, Some(json!({ "email": "s587@example.com", "purpose": "register" })))
        .await;
    assert_eq!(st, StatusCode::INTERNAL_SERVER_ERROR);
    drop(h_587);

    // 2e. Rate limits on `send-code` (OTP_DAILY_LIMIT 10/day), `register` (IP 5/600s & email 8/600s),
    //     `login` (IP 30/300s), `change-password` (10/600s), plus `load_user_profile_json` pending/deleted branches!
    let mut rl_cfg = make_test_config();
    rl_cfg.trust_proxy_headers = true;
    let h_rl = CtlHarness::with_config(rl_cfg).await;
    let (adm_rl, _) = h_rl.admin_login().await;
    let (st, _) = h_rl
        .req(
            Method::PUT,
            "/api/v1/admin/settings/registration",
            Some(&adm_rl),
            Some(json!({ "enabled": true, "allowed_email_domains": ["example.com"] })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    // Helper function to send request from a specified forwarded client IP (loopback peer so XFF is trusted)
    async fn send_from_ip(
        app: Router,
        method: Method,
        uri: &str,
        ip: &str,
        token: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut b = Request::builder()
            .method(method)
            .uri(uri)
            .header("x-real-ip", ip);
        if let Some(t) = token {
            b = b.header(header::AUTHORIZATION, format!("Bearer {t}"));
        }
        let mut req = if let Some(v) = body {
            b.header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(v.to_string()))
                .unwrap()
        } else {
            b.body(Body::empty()).unwrap()
        };
        req.extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 45000))));
        let resp = app.oneshot(req).await.unwrap();
        let st = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 4 * 1024 * 1024)
            .await
            .unwrap();
        let json: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (st, json)
    }

    // OTP_DAILY_LIMIT (10/day per email across distinct IPs after clearing 60s cooldown)
    for i in 0..10 {
        let mut conn = h_rl.state.redis.manager();
        let _: i64 = redis::cmd("DEL")
            .arg("ratelimit:otp_email_cd:dailycap@example.com")
            .query_async(&mut conn)
            .await
            .unwrap();
        let ip = format!("198.51.100.{}", 10 + i);
        let (st, v) = send_from_ip(
            h_rl.app.clone(),
            Method::POST,
            "/api/v1/auth/send-verify-code",
            &ip,
            None,
            Some(json!({ "email": "dailycap@example.com", "purpose": "register" })),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "send-code #{i} failed: {v}");
    }
    let (st, v) = send_from_ip(
        h_rl.app.clone(),
        Method::POST,
        "/api/v1/auth/send-verify-code",
        "198.51.100.99",
        None,
        Some(json!({ "email": "dailycap@example.com", "purpose": "register" })),
    )
    .await;
    assert_eq!(st, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(v["error"]["code"], "OTP_DAILY_LIMIT");

    // `register` per-IP 5/600s limit
    for i in 0..5 {
        let (st, _) = send_from_ip(
            h_rl.app.clone(),
            Method::POST,
            "/api/v1/auth/register",
            "198.51.100.200",
            None,
            Some(json!({
                "email": format!("regip{i}@example.com"),
                "password": "Password123!",
                "verification_code": "000000"
            })),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
    }
    let (st, v) = send_from_ip(
        h_rl.app.clone(),
        Method::POST,
        "/api/v1/auth/register",
        "198.51.100.200",
        None,
        Some(json!({
            "email": "regip6@example.com",
            "password": "Password123!",
            "verification_code": "000000"
        })),
    )
    .await;
    assert_eq!(st, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(v["error"]["code"], "REGISTER_RATE_LIMITED");

    // `register` per-email 8/600s limit across distinct IPs
    for i in 0..8 {
        let ip = format!("203.0.113.{}", 10 + i);
        let (st, _) = send_from_ip(
            h_rl.app.clone(),
            Method::POST,
            "/api/v1/auth/register",
            &ip,
            None,
            Some(json!({
                "email": "regemail@example.com",
                "password": "Password123!",
                "verification_code": "000000"
            })),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
    }
    let (st, v) = send_from_ip(
        h_rl.app.clone(),
        Method::POST,
        "/api/v1/auth/register",
        "203.0.113.99",
        None,
        Some(json!({
            "email": "regemail@example.com",
            "password": "Password123!",
            "verification_code": "000000"
        })),
    )
    .await;
    assert_eq!(st, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(v["error"]["code"], "REGISTER_RATE_LIMITED");

    // `login` per-IP 30/300s limit (distinct nonexistent emails so per-email lockout doesn't trigger first)
    for i in 0..30 {
        let (st, _) = send_from_ip(
            h_rl.app.clone(),
            Method::POST,
            "/api/v1/auth/login",
            "203.0.113.200",
            None,
            Some(json!({
                "email": format!("nouser{i}@example.com"),
                "password": "WrongPassword123!"
            })),
        )
        .await;
        assert_eq!(st, StatusCode::UNAUTHORIZED);
    }
    let (st, v) = send_from_ip(
        h_rl.app.clone(),
        Method::POST,
        "/api/v1/auth/login",
        "203.0.113.200",
        None,
        Some(json!({ "email": "nouser31@example.com", "password": "WrongPassword123!" })),
    )
    .await;
    assert_eq!(st, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(v["error"]["code"], "LOGIN_RATE_LIMITED");

    // `change-password` 10/600s limit + `load_user_profile_json` pending_team & soft-deleted 401
    let (u_tok, u_id) = h_rl
        .register_member("pwrl@example.com", &fixture_pw(), Some("PwUser"))
        .await;
    // Member with no team -> `/api/v1/auth/me` returns team=null
    let (st, me0) = h_rl.req(Method::GET, "/api/v1/auth/me", Some(&u_tok), None).await;
    assert_eq!(st, StatusCode::OK);
    assert!(me0["team"].is_null());

    for _ in 0..10 {
        let (st, _) = h_rl
            .req(
                Method::PUT,
                "/api/v1/auth/password",
                Some(&u_tok),
                Some(json!({ "current_password": "WrongCurrent123!", "new_password": "NewPassword123!" })),
            )
            .await;
        assert_eq!(st, StatusCode::UNAUTHORIZED);
    }
    let (st, v) = h_rl
        .req(
            Method::PUT,
            "/api/v1/auth/password",
            Some(&u_tok),
            Some(json!({ "current_password": "WrongCurrent123!", "new_password": "NewPassword123!" })),
        )
        .await;
    assert_eq!(st, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(v["error"]["code"], "PASSWORD_CHANGE_RATE_LIMITED");

    // Soft-delete user -> `/api/v1/auth/me` returns 401
    sqlx::query("UPDATE users SET deleted_at = now() WHERE id = $1")
        .bind(u_id)
        .execute(&h_rl.state.db)
        .await
        .unwrap();
    let (st, _) = h_rl.req(Method::GET, "/api/v1/auth/me", Some(&u_tok), None).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn test_login_fail_orphan_ttl_self_heal_and_inactive_admin_rejected_be21() {
    let h = CtlHarness::new().await;

    // 1. Orphan login-fail Redis key with NO TTL (`TTL == -1`) must self-heal to <= 300s on next failure
    let peer = SocketAddr::from(([198, 51, 100, 77], 50_000));
    let fail_key = "ratelimit:login_fail:198.51.100.77:orphan@example.com";
    {
        let mut conn = h.state.redis.manager();
        let _: () = redis::cmd("SET")
            .arg(fail_key)
            .arg(2_i64)
            .query_async(&mut conn)
            .await
            .unwrap();
        let ttl_before: i64 = redis::cmd("TTL")
            .arg(fail_key)
            .query_async(&mut conn)
            .await
            .unwrap();
        assert_eq!(ttl_before, -1, "precondition: orphan key has no TTL");
    }

    let (st, v) = h
        .req_with_peer(
            Method::POST,
            "/api/v1/auth/login",
            None,
            Some(json!({
                "email": "orphan@example.com",
                "password": "WrongPassword123!"
            })),
            Some(peer),
        )
        .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    assert_eq!(v["error"]["code"], "INVALID_CREDENTIALS");

    {
        let mut conn = h.state.redis.manager();
        let count_after: i64 = redis::cmd("GET")
            .arg(fail_key)
            .query_async(&mut conn)
            .await
            .unwrap();
        let ttl_after: i64 = redis::cmd("TTL")
            .arg(fail_key)
            .query_async(&mut conn)
            .await
            .unwrap();
        assert_eq!(count_after, 3);
        assert!(
            (1..=300).contains(&ttl_after),
            "BE-21: orphan login_fail key must self-heal TTL into 1..=300s, got {ttl_after}"
        );
    }

    // 2. Non-active administrator (`status = 'pending_team'`) must be rejected at login with 403 ADMIN_INACTIVE
    let admin_pw = fixture_pw();
    let pw_hash = apicloud_server::auth::hash_password(&admin_pw).unwrap();
    let pending_admin_id: i64 = sqlx::query_scalar(
        "INSERT INTO users (email, username, password_hash, role, status) VALUES ('pending-admin@test.local', 'PendingAdmin', $1, 'admin', 'pending_team') RETURNING id",
    )
    .bind(&pw_hash)
    .fetch_one(&h.state.db)
    .await
    .unwrap();

    let (st, v) = h
        .req(
            Method::POST,
            "/api/v1/auth/login",
            None,
            Some(json!({
                "email": "pending-admin@test.local",
                "password": admin_pw
            })),
        )
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN, "BE-21 expected 403 ADMIN_INACTIVE: {v}");
    assert_eq!(v["error"]["code"], "ADMIN_INACTIVE");
    assert!(v.get("token").is_none());

    // Disabled administrator continues to receive 403 USER_DISABLED
    sqlx::query("UPDATE users SET status = 'disabled' WHERE id = $1")
        .bind(pending_admin_id)
        .execute(&h.state.db)
        .await
        .unwrap();
    let (st, v) = h
        .req(
            Method::POST,
            "/api/v1/auth/login",
            None,
            Some(json!({
                "email": "pending-admin@test.local",
                "password": admin_pw
            })),
        )
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    assert_eq!(v["error"]["code"], "USER_DISABLED");

    // Once activated, login succeeds normally
    sqlx::query("UPDATE users SET status = 'active' WHERE id = $1")
        .bind(pending_admin_id)
        .execute(&h.state.db)
        .await
        .unwrap();
    let (st, v) = h
        .req(
            Method::POST,
            "/api/v1/auth/login",
            None,
            Some(json!({
                "email": "pending-admin@test.local",
                "password": admin_pw
            })),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "activated admin login failed: {v}");
    assert!(v["token"].as_str().is_some_and(|t| !t.is_empty()));
}
