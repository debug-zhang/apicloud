use apicloud_core::config::{BootstrapConfig, EmailVerificationMode};
use apicloud_core::crypto::{decrypt_secret, derive_hmac_subkey, encrypt_secret, hmac_sha256};
use apicloud_redis::cache::INVALIDATE_CHANNEL;
use apicloud_server::state::TestUpstreamOverrides;
use apicloud_server::{
    bootstrap_initial_admin_and_group, build_router, init_app_state, run_builtin_healthcheck,
};
use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{HeaderValue, Method, Request, StatusCode, header};
use chrono::{Duration, Utc};
use futures_util::StreamExt;
use rust_decimal::Decimal;
use serde_json::{Value, json};
use sqlx::{Connection, PgConnection};
use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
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
        database_max_connections: 12,
        redis_url: test_redis_url,
        jwt_secret: "ctl-mtp-jwt-secret-0123456789abcdef0123456789abcdef".into(),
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

struct MtpHarness {
    _proc_guard: MutexGuard<'static, ()>,
    _pg_lock_conn: PgConnection,
    cfg: Arc<BootstrapConfig>,
    state: apicloud_server::state::AppState,
    app: Router,
}

impl MtpHarness {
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

    fn with_overrides(mut self, overrides: TestUpstreamOverrides) -> Self {
        self.state = self.state.with_test_upstream_overrides(overrides);
        self.app = build_router(self.state.clone());
        self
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

    async fn register_member(&self, email: &str, password: &str, peer_idx: u8) -> (String, i64) {
        let lower = email.to_ascii_lowercase();
        let code = "445566";
        let otp_key = derive_hmac_subkey(self.state.aes_key_ref(), "otp");
        let code_hash = hmac_sha256(&otp_key, &format!("{lower}:register:{code}"));
        sqlx::query(
            "INSERT INTO email_verifications (email, purpose, code_hash, expires_at, request_ip) VALUES ($1, 'register', $2, $3, '127.0.0.1')",
        )
        .bind(&lower)
        .bind(&code_hash)
        .bind(Utc::now() + Duration::minutes(10))
        .execute(&self.state.db)
        .await
        .unwrap();

        let peer: SocketAddr = format!("198.51.100.{}:5000", 10 + peer_idx).parse().unwrap();
        let (st, v) = self
            .req_with_peer(
                Method::POST,
                "/api/v1/auth/register",
                None,
                Some(json!({
                    "email": lower,
                    "password": password,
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
async fn test_member_team_onboarding_switch_and_p0_quota_protection_regressions() {
    let h = MtpHarness::new().await;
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

    // Create teams covering all 4 join policies: open(inherit=true), open(inherit=false), approval, join_code, closed
    let (_, t_open_inh) = h
        .req(
            Method::POST,
            "/api/v1/admin/teams",
            Some(&admin_tok),
            Some(json!({
                "name": "OpenInherit",
                "join_policy": "open",
                "inherit_default_quota_on_open_join": true,
                "default_quota_1d": "10.00",
                "default_quota_7d": "50.00",
                "default_concurrency": 8,
                "default_group_id": 1
            })),
        )
        .await;
    let t_open_inh_id = t_open_inh["id"].as_i64().unwrap();

    let (_, t_open_noinh) = h
        .req(
            Method::POST,
            "/api/v1/admin/teams",
            Some(&admin_tok),
            Some(json!({
                "name": "OpenNoInherit",
                "join_policy": "open",
                "inherit_default_quota_on_open_join": false,
                "default_quota_7d": null,
                "default_group_id": 1
            })),
        )
        .await;
    let t_open_noinh_id = t_open_noinh["id"].as_i64().unwrap();

    let (_, t_appr) = h
        .req(
            Method::POST,
            "/api/v1/admin/teams",
            Some(&admin_tok),
            Some(json!({ "name": "ApprTeam", "join_policy": "approval", "default_group_id": 1 })),
        )
        .await;
    let t_appr_id = t_appr["id"].as_i64().unwrap();

    let (_, t_code) = h
        .req(
            Method::POST,
            "/api/v1/admin/teams",
            Some(&admin_tok),
            Some(json!({
                "name": "CodeTeam",
                "join_policy": "join_code",
                "join_code": "JOIN2026",
                "default_quota_7d": "30.00",
                "default_group_id": 1
            })),
        )
        .await;
    let t_code_id = t_code["id"].as_i64().unwrap();

    let (_, t_closed) = h
        .req(
            Method::POST,
            "/api/v1/admin/teams",
            Some(&admin_tok),
            Some(json!({ "name": "ClosedTeam", "join_policy": "closed", "default_group_id": 1 })),
        )
        .await;
    let t_closed_id = t_closed["id"].as_i64().unwrap();

    let pw = fixture_pw();
    let (u_tok, u_id) = h.register_member("member1@example.com", &pw, 1).await;

    // 1. list_joinable_teams excludes closed teams
    let (st, joinable) = h.req(Method::GET, "/api/v1/teams/joinable", Some(&u_tok), None).await;
    assert_eq!(st, StatusCode::OK);
    let ids: Vec<i64> = joinable["teams"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["id"].as_i64().unwrap())
        .collect();
    assert!(!ids.contains(&t_closed_id));
    assert!(ids.contains(&t_open_inh_id));

    // 2. Join closed -> 403 TEAM_CLOSED; missing team -> 404; bad join_code -> 403 + audit log
    let (st, v) = h
        .req(Method::POST, "/api/v1/me/join-team", Some(&u_tok), Some(json!({ "team_id": t_closed_id })))
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    assert_eq!(v["error"]["code"], "TEAM_CLOSED");

    let (st, _) = h
        .req(Method::POST, "/api/v1/me/join-team", Some(&u_tok), Some(json!({ "team_id": 99999 })))
        .await;
    assert_eq!(st, StatusCode::NOT_FOUND);

    let (st, v) = h
        .req(
            Method::POST,
            "/api/v1/me/join-team",
            Some(&u_tok),
            Some(json!({ "team_id": t_code_id, "join_code": "WRONG" })),
        )
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    assert_eq!(v["error"]["code"], "INVALID_JOIN_CODE");
    let fail_audit: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM audit_logs WHERE actor_user_id = $1 AND action = 'team.join_code_failed'",
    )
    .bind(u_id)
    .fetch_one(&h.state.db)
    .await
    .unwrap();
    assert_eq!(fail_audit, 1);

    // 3. Apply to approval team -> pending; repeat -> idempotent; team switches approval->open -> promotes to active (R2-025)
    let (st, j1) = h
        .req(Method::POST, "/api/v1/me/join-team", Some(&u_tok), Some(json!({ "team_id": t_appr_id })))
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(j1["join_status"], "pending");

    let (st, j1_dup) = h
        .req(Method::POST, "/api/v1/me/join-team", Some(&u_tok), Some(json!({ "team_id": t_appr_id })))
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(j1_dup["join_status"], "pending");

    // 4. Join CodeTeam with right code -> active & inherits $30 7d quota
    let (st, jc) = h
        .req(
            Method::POST,
            "/api/v1/me/join-team",
            Some(&u_tok),
            Some(json!({ "team_id": t_code_id, "join_code": "JOIN2026" })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(jc["join_status"], "active");

    // Already active -> join_team returns 409 ALREADY_IN_TEAM BEFORE verifying join_code (R2-247 oracle guard!)
    let (st, v) = h
        .req(
            Method::POST,
            "/api/v1/me/join-team",
            Some(&u_tok),
            Some(json!({ "team_id": t_code_id, "join_code": "GUESSING" })),
        )
        .await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(v["error"]["code"], "ALREADY_IN_TEAM");

    // switch_team to same active team -> 409 SAME_TEAM BEFORE verifying join_code (R2-247)
    let (st, v) = h
        .req(
            Method::POST,
            "/api/v1/me/switch-team",
            Some(&u_tok),
            Some(json!({ "team_id": t_code_id, "join_code": "GUESSING" })),
        )
        .await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(v["error"]["code"], "SAME_TEAM");

    // -------------------------------------------------------------------------
    // 5. P0 R2-001 & F-001 REGRESSION: Two-step team switch MUST NEVER reset $0 7d quota to NULL!
    // -------------------------------------------------------------------------
    // Simulate a member restricted to $0 7d quota (even with quota_customized=FALSE & initial_zero_lifted=TRUE)
    sqlx::query("UPDATE users SET quota_limit_7d = 0, quota_customized = FALSE, initial_zero_lifted = TRUE WHERE id = $1")
        .bind(u_id)
        .execute(&h.state.db)
        .await
        .unwrap();

    // Step 1: switch_team -> approval team (becomes pending_team / pending)
    let (st, sw1) = h
        .req(Method::POST, "/api/v1/me/switch-team", Some(&u_tok), Some(json!({ "team_id": t_appr_id })))
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(sw1["join_status"], "pending");

    // Step 2a: join_team -> open(inherit=false, default_quota_7d=NULL) MUST keep quota_limit_7d = 0!
    let (st, sw2) = h
        .req(
            Method::POST,
            "/api/v1/me/join-team",
            Some(&u_tok),
            Some(json!({ "team_id": t_open_noinh_id })),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "join open_noinh failed: {sw2}");
    let q7_after_r2_001: Option<Decimal> = sqlx::query_scalar("SELECT quota_limit_7d FROM users WHERE id = $1")
        .bind(u_id)
        .fetch_one(&h.state.db)
        .await
        .unwrap();
    assert_eq!(
        q7_after_r2_001,
        Some(Decimal::ZERO),
        "P0 R2-001 REGRESSION: two-step switch(approval)->join(open,inherit=false) MUST NOT reset $0 quota to NULL!"
    );

    // Step 2b: Verify 11th join/switch attempt for u_id triggers TEAM_SWITCH_RATE_LIMITED (10/300s)!
    let (st, rl_v) = h
        .req(Method::POST, "/api/v1/me/switch-team", Some(&u_tok), Some(json!({ "team_id": t_appr_id })))
        .await;
    assert_eq!(st, StatusCode::TOO_MANY_REQUESTS, "11th attempt must hit user rate limit: {rl_v}");
    assert_eq!(rl_v["error"]["code"], "TEAM_SWITCH_RATE_LIMITED");

    // Use a fresh second member u2 to verify:
    // (a) R2-025: pending member auto-promotes when approval team switches to open
    // (b) P0 F-001: switch_team(approval) -> switch_team(open, inherit=false) keeps $0 7d quota
    // (c) Customized quota preserved across switch_team(open, inherit=true)
    let pw = fixture_pw();
    let (u2_tok, u2_id) = h.register_member("member2@example.com", &pw, 2).await;
    let (st, j_p) = h
        .req(Method::POST, "/api/v1/me/join-team", Some(&u2_tok), Some(json!({ "team_id": t_appr_id })))
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(j_p["join_status"], "pending");

    // Flip ApprTeam -> open temporarily to verify R2-025 promotion, then flip back to approval
    let (st, _) = h
        .req(
            Method::PUT,
            &format!("/api/v1/admin/teams/{t_appr_id}"),
            Some(&admin_tok),
            Some(json!({ "join_policy": "open" })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, j_prom) = h
        .req(Method::POST, "/api/v1/me/join-team", Some(&u2_tok), Some(json!({ "team_id": t_appr_id })))
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(j_prom["join_status"], "active", "R2-025: pending applicant must promote when team opens");
    let (st, _) = h
        .req(
            Method::PUT,
            &format!("/api/v1/admin/teams/{t_appr_id}"),
            Some(&admin_tok),
            Some(json!({ "join_policy": "approval" })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    // P0 F-001: switch_team(approval) -> switch_team(open, inherit=false) MUST NOT reset $0 quota to NULL!
    sqlx::query("UPDATE users SET quota_limit_7d = 0, quota_customized = FALSE, initial_zero_lifted = TRUE WHERE id = $1")
        .bind(u2_id)
        .execute(&h.state.db)
        .await
        .unwrap();
    let (st, _) = h
        .req(Method::POST, "/api/v1/me/switch-team", Some(&u2_tok), Some(json!({ "team_id": t_open_inh_id })))
        .await;
    assert_eq!(st, StatusCode::OK);
    sqlx::query("UPDATE users SET quota_limit_7d = 0, quota_customized = FALSE, initial_zero_lifted = TRUE WHERE id = $1")
        .bind(u2_id)
        .execute(&h.state.db)
        .await
        .unwrap();
    let (st, _) = h
        .req(Method::POST, "/api/v1/me/switch-team", Some(&u2_tok), Some(json!({ "team_id": t_appr_id })))
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = h
        .req(Method::POST, "/api/v1/me/switch-team", Some(&u2_tok), Some(json!({ "team_id": t_open_noinh_id })))
        .await;
    assert_eq!(st, StatusCode::OK);
    let q7_after_f001: Option<Decimal> = sqlx::query_scalar("SELECT quota_limit_7d FROM users WHERE id = $1")
        .bind(u2_id)
        .fetch_one(&h.state.db)
        .await
        .unwrap();
    assert_eq!(
        q7_after_f001,
        Some(Decimal::ZERO),
        "P0 F-001 REGRESSION: two-step switch_team MUST NOT reset $0 quota to NULL!"
    );

    // 6. Customized member quota MUST NOT be overwritten when switching into open(inherit=true) team!
    // Also cover switch_team -> closed (403) and join_code (wrong -> 403, right -> 200)
    let (st, v) = h
        .req(Method::POST, "/api/v1/me/switch-team", Some(&u2_tok), Some(json!({ "team_id": t_closed_id })))
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    assert_eq!(v["error"]["code"], "TEAM_CLOSED");

    let (st, v) = h
        .req(
            Method::POST,
            "/api/v1/me/switch-team",
            Some(&u2_tok),
            Some(json!({ "team_id": t_code_id, "join_code": "BADCODE" })),
        )
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    assert_eq!(v["error"]["code"], "INVALID_JOIN_CODE");

    let (st, _) = h
        .req(
            Method::POST,
            "/api/v1/me/switch-team",
            Some(&u2_tok),
            Some(json!({ "team_id": t_code_id, "join_code": "JOIN2026" })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let (st, _) = h
        .req(
            Method::PUT,
            &format!("/api/v1/admin/users/{u2_id}/quota"),
            Some(&admin_tok),
            Some(json!({
                "quota_limit_5h": "2.00",
                "quota_limit_1d": "5.00",
                "quota_limit_7d": "12.00",
                "quota_limit_total": "50.00",
                "concurrency_limit": 3,
                "rpm_limit": 15
            })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = h
        .req(Method::POST, "/api/v1/me/switch-team", Some(&u2_tok), Some(json!({ "team_id": t_open_inh_id })))
        .await;
    assert_eq!(st, StatusCode::OK);
    let custom_after: (Option<Decimal>, Option<Decimal>, Option<Decimal>, i32, Option<i32>) = sqlx::query_as(
        "SELECT quota_limit_5h, quota_limit_1d, quota_limit_7d, concurrency_limit, rpm_limit FROM users WHERE id = $1",
    )
    .bind(u2_id)
    .fetch_one(&h.state.db)
    .await
    .unwrap();
    assert_eq!(custom_after.0, Some(Decimal::new(200, 2)));
    assert_eq!(custom_after.1, Some(Decimal::new(500, 2)));
    assert_eq!(custom_after.2, Some(Decimal::new(1200, 2)));
    assert_eq!(custom_after.3, 3);
    assert_eq!(custom_after.4, Some(15));
}

#[tokio::test]
async fn test_member_dashboard_keys_crud_and_concurrent_team_switch_toctou_409() {
    let h = MtpHarness::new().await;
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

    let (_, g2) = h
        .req(Method::POST, "/api/v1/admin/groups", Some(&admin_tok), Some(json!({ "name": "PoolB" })))
        .await;
    let g2_id = g2["id"].as_i64().unwrap();

    let (_, ta) = h
        .req(
            Method::POST,
            "/api/v1/admin/teams",
            Some(&admin_tok),
            Some(json!({ "name": "TeamA", "join_policy": "open", "default_group_id": 1 })),
        )
        .await;
    let ta_id = ta["id"].as_i64().unwrap();
    let (_, tb) = h
        .req(
            Method::POST,
            "/api/v1/admin/teams",
            Some(&admin_tok),
            Some(json!({ "name": "TeamB", "join_policy": "open", "default_group_id": g2_id })),
        )
        .await;
    let tb_id = tb["id"].as_i64().unwrap();

    let pw = fixture_pw();
    let (m_tok, m_id) = h.register_member("dev@example.com", &pw, 1).await;
    let (other_tok, _) = h.register_member("other@example.com", &pw, 2).await;

    // Join Team A
    let (st, _) = h
        .req(Method::POST, "/api/v1/me/join-team", Some(&m_tok), Some(json!({ "team_id": ta_id })))
        .await;
    assert_eq!(st, StatusCode::OK);

    // 1. Member groups & dashboard
    let (st, grps) = h.req(Method::GET, "/api/v1/me/groups", Some(&m_tok), None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(grps["groups"].as_array().unwrap().len(), 1);
    assert_eq!(grps["groups"][0]["id"], 1);

    let (st, dash) = h.req(Method::GET, "/api/v1/me/dashboard", Some(&m_tok), None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(dash["total"]["window_days"], 90);
    assert!(dash["total"]["lifetime_cost"].is_string() || dash["total"]["lifetime_cost"].is_number());

    // 2. Create API key validation boundaries (name, past expires_at, IP ACL conflict incl. R2-242 ::ffff, cross-team group)
    let (st, v) = h
        .req(Method::POST, "/api/v1/me/keys", Some(&m_tok), Some(json!({ "name": "   " })))
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"]["code"], "INVALID_KEY_NAME");

    let past = (Utc::now() - Duration::minutes(5)).to_rfc3339();
    let (st, v) = h
        .req(
            Method::POST,
            "/api/v1/me/keys",
            Some(&m_tok),
            Some(json!({ "name": "Expired", "expires_at": past })),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"]["code"], "INVALID_EXPIRES_AT");

    // R2-242 IPv4-mapped IPv6 normalization catches whitelist/blacklist conflict!
    let (st, v) = h
        .req(
            Method::POST,
            "/api/v1/me/keys",
            Some(&m_tok),
            Some(json!({
                "name": "AclConflict",
                "ip_whitelist": ["127.0.0.1"],
                "ip_blacklist": ["::ffff:127.0.0.1"]
            })),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"]["code"], "IP_ACL_CONFLICT");

    let too_many_ips: Vec<String> = (1..=65).map(|i| format!("198.51.100.{i}")).collect();
    let (st, v) = h
        .req(
            Method::POST,
            "/api/v1/me/keys",
            Some(&m_tok),
            Some(json!({ "name": "TooManyAcl", "ip_whitelist": too_many_ips })),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"]["code"], "IP_ACL_TOO_LARGE");

    // Group not assigned to Team A -> 403 GROUP_NOT_ALLOWED
    let (st, v) = h
        .req(
            Method::POST,
            "/api/v1/me/keys",
            Some(&m_tok),
            Some(json!({ "name": "CrossPool", "group_id": g2_id })),
        )
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    assert_eq!(v["error"]["code"], "GROUP_NOT_ALLOWED");

    // Create valid key (encrypted plaintext stored), list own keys (returns plaintext + no-store),
    // verify non-owner & admin lists never leak plaintext, and verify legacy NULL / corrupt cipher graceful fallback
    let create_req = Request::builder()
        .method(Method::POST)
        .uri("/api/v1/me/keys")
        .header(header::AUTHORIZATION, format!("Bearer {m_tok}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({
                "name": "MyDevKey",
                "quota_limit": "50.00",
                "rate_limit_1d": "10.00",
                "expires_at": (Utc::now() + Duration::days(30)).to_rfc3339()
            })
            .to_string(),
        ))
        .unwrap();
    let create_resp = h.app.clone().oneshot(create_req).await.unwrap();
    assert_eq!(create_resp.status(), StatusCode::OK);
    assert_eq!(
        create_resp.headers().get(header::CACHE_CONTROL).and_then(|v| v.to_str().ok()),
        Some("private, no-store"),
    );
    let created_bytes = axum::body::to_bytes(create_resp.into_body(), 1024 * 1024).await.unwrap();
    let created: Value = serde_json::from_slice(&created_bytes).unwrap();
    let kid = created["id"].as_i64().unwrap();
    let plaintext = created["key"].as_str().unwrap().to_string();
    assert!(plaintext.starts_with("sk-"));

    // Verify stored ciphertext in DB is AES-256-GCM encrypted (never raw plaintext)
    let stored_enc: Option<String> =
        sqlx::query_scalar("SELECT key_encrypted FROM api_keys WHERE id = $1")
            .bind(kid)
            .fetch_one(&h.state.db)
            .await
            .unwrap();
    let stored_enc = stored_enc.expect("newly created key must persist key_encrypted");
    assert!(stored_enc.starts_with("v1:"));
    assert!(!stored_enc.contains(&plaintext));

    // Owner GET /api/v1/me/keys returns decrypted plaintext with Cache-Control: private, no-store
    let list_req = Request::builder()
        .method(Method::GET)
        .uri("/api/v1/me/keys")
        .header(header::AUTHORIZATION, format!("Bearer {m_tok}"))
        .body(Body::empty())
        .unwrap();
    let list_resp = h.app.clone().oneshot(list_req).await.unwrap();
    assert_eq!(list_resp.status(), StatusCode::OK);
    assert_eq!(
        list_resp.headers().get(header::CACHE_CONTROL).and_then(|v| v.to_str().ok()),
        Some("private, no-store"),
    );
    let list_bytes = axum::body::to_bytes(list_resp.into_body(), 1024 * 1024).await.unwrap();
    let list: Value = serde_json::from_slice(&list_bytes).unwrap();
    assert_eq!(list["keys"].as_array().unwrap().len(), 1);
    assert_eq!(list["keys"][0]["key"].as_str(), Some(plaintext.as_str()));
    assert!(
        list["quota"].is_object(),
        "GET /api/v1/me/keys must include same-snapshot personal quota"
    );
    assert!(
        list["concurrency_limit"].as_i64().is_some(),
        "GET /api/v1/me/keys must include concurrency_limit"
    );
    assert!(
        list.get("rpm_limit").is_some() && list["rpm_limit"].is_null(),
        "GET /api/v1/me/keys must include rpm_limit (null when unset)"
    );

    // Same-snapshot consistency: personal quota usage and per-key usage returned together
    sqlx::query(
        r#"
        UPDATE users
        SET usage_1d = 1.01, usage_7d = 1.01,
            window_1d_start = now(), window_7d_start = now(),
            concurrency_limit = 7, rpm_limit = 120
        WHERE id = $1
        "#,
    )
    .bind(m_id)
    .execute(&h.state.db)
    .await
    .unwrap();
    sqlx::query(
        r#"
        UPDATE api_keys
        SET usage_1d = 1.01, usage_7d = 1.01,
            window_1d_start = now(), window_7d_start = now()
        WHERE id = $1
        "#,
    )
    .bind(kid)
    .execute(&h.state.db)
    .await
    .unwrap();
    let (st, synced_list) = h.req(Method::GET, "/api/v1/me/keys", Some(&m_tok), None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(synced_list["quota"]["usage_1d"].as_str(), Some("1.01000000"));
    assert_eq!(synced_list["quota"]["usage_7d"].as_str(), Some("1.01000000"));
    assert_eq!(synced_list["keys"][0]["usage_1d"].as_str(), Some("1.01000000"));
    assert_eq!(synced_list["keys"][0]["usage_7d"].as_str(), Some("1.01000000"));
    assert_eq!(synced_list["concurrency_limit"].as_i64(), Some(7));
    assert_eq!(synced_list["rpm_limit"].as_i64(), Some(120));

    // Other user & admin key list MUST NOT expose plaintext
    let (st, other_list) = h.req(Method::GET, "/api/v1/me/keys", Some(&other_tok), None).await;
    assert_eq!(st, StatusCode::OK);
    assert!(!other_list.to_string().contains(&plaintext));
    let (st, admin_keys) = h.req(Method::GET, "/api/v1/admin/keys", Some(&admin_tok), None).await;
    assert_eq!(st, StatusCode::OK);
    assert!(!admin_keys.to_string().contains(&plaintext));
    for item in admin_keys["keys"].as_array().unwrap() {
        assert!(item.get("key").is_none(), "admin key list must never include `key` field");
        assert!(
            item.get("key_encrypted").is_none(),
            "admin key list must never include `key_encrypted` field"
        );
    }

    // Corrupt ciphertext and legacy NULL key_encrypted degrade gracefully to key: null without error
    sqlx::query("UPDATE api_keys SET key_encrypted = 'v1:corrupted!' WHERE id = $1")
        .bind(kid)
        .execute(&h.state.db)
        .await
        .unwrap();
    let (st, corrupt_list) = h.req(Method::GET, "/api/v1/me/keys", Some(&m_tok), None).await;
    assert_eq!(st, StatusCode::OK);
    assert!(corrupt_list["keys"][0]["key"].is_null());

    sqlx::query("UPDATE api_keys SET key_encrypted = NULL WHERE id = $1")
        .bind(kid)
        .execute(&h.state.db)
        .await
        .unwrap();
    let (st, legacy_list) = h.req(Method::GET, "/api/v1/me/keys", Some(&m_tok), None).await;
    assert_eq!(st, StatusCode::OK);
    assert!(legacy_list["keys"][0]["key"].is_null());

    // Restore encrypted plaintext for subsequent assertions
    sqlx::query("UPDATE api_keys SET key_encrypted = $2 WHERE id = $1")
        .bind(kid)
        .bind(&stored_enc)
        .execute(&h.state.db)
        .await
        .unwrap();

    let (st, _) = h
        .req(Method::DELETE, &format!("/api/v1/me/keys/{kid}"), Some(&other_tok), None)
        .await;
    assert_eq!(st, StatusCode::NOT_FOUND);

    // Soft-deleted user (with cached valid JWT) gets clean 401 USER_NOT_FOUND from list_member_keys
    sqlx::query("UPDATE users SET deleted_at = now() WHERE email = 'other@example.com'")
        .execute(&h.state.db)
        .await
        .unwrap();
    let (st, deleted_err) = h.req(Method::GET, "/api/v1/me/keys", Some(&other_tok), None).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    assert_eq!(deleted_err["error"]["code"].as_str(), Some("USER_NOT_FOUND"));

    // -------------------------------------------------------------------------
    // 3. DETERMINISTIC CONCURRENT TEAM SWITCH TOCTOU REGRESSION -> 409 TEAM_CHANGED_CONCURRENTLY!
    //    `create_member_key` locks `teams FOR SHARE` first (reads ta_id), then blocks on
    //    `users FOR UPDATE`. We hold `users FOR UPDATE` in `blocker_tx`, wait deterministically
    //    until `create_member_key` is blocked on that lock (via pg_locks), switch the user's
    //    `team_members` row to `tb_id` inside `blocker_tx`, commit, and assert HTTP 409!
    // -------------------------------------------------------------------------
    let mut blocker_tx = h.state.db.begin().await.unwrap();
    let _: i64 = sqlx::query_scalar("SELECT id FROM users WHERE id = $1 FOR UPDATE")
        .bind(m_id)
        .fetch_one(&mut *blocker_tx)
        .await
        .unwrap();

    let app_clone = h.app.clone();
    let tok_clone = m_tok.clone();
    let create_handle = tokio::spawn(async move {
        let req = Request::builder()
            .method(Method::POST)
            .uri("/api/v1/me/keys")
            .header(header::AUTHORIZATION, format!("Bearer {tok_clone}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(json!({ "name": "ToctouKey", "group_id": 1 }).to_string()))
            .unwrap();
        let resp = app_clone.oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
        let val: Value = serde_json::from_slice(&bytes).unwrap();
        (status, val)
    });

    // Wait deterministically until the spawned handler's transaction is blocked on `users FOR UPDATE` in pg_locks
    let mut saw_lock_wait = false;
    for _ in 0..300 {
        let waiting: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM pg_locks WHERE NOT granted AND locktype IN ('transactionid', 'tuple')",
        )
        .fetch_one(&h.state.db)
        .await
        .unwrap();
        if waiting > 0 {
            saw_lock_wait = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(
        saw_lock_wait,
        "spawned create_member_key never reached the users FOR UPDATE lock barrier"
    );

    // Move user from Team A -> Team B while `create_member_key` is paused right after reading `locked_team = Team A`!
    sqlx::query("UPDATE team_members SET team_id = $2 WHERE user_id = $1")
        .bind(m_id)
        .bind(tb_id)
        .execute(&mut *blocker_tx)
        .await
        .unwrap();
    blocker_tx.commit().await.unwrap();

    let (toctou_status, toctou_body) = create_handle.await.unwrap();
    assert_eq!(
        toctou_status,
        StatusCode::CONFLICT,
        "Concurrent team switch during create_member_key MUST return 409 TEAM_CHANGED_CONCURRENTLY: {toctou_body}"
    );
    assert_eq!(toctou_body["error"]["code"], "TEAM_CHANGED_CONCURRENTLY");

    // Verify ZERO cross-pool key was inserted for Group 1!
    let leaked_keys: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM api_keys WHERE user_id = $1 AND name = 'ToctouKey' AND deleted_at IS NULL",
    )
    .bind(m_id)
    .fetch_one(&h.state.db)
    .await
    .unwrap();
    assert_eq!(leaked_keys, 0);

    // 4. Delete own key (must wipe key_encrypted at rest) & test member usage / error logs with F-037 pagination + filters
    let (st, _) = h
        .req(Method::DELETE, &format!("/api/v1/me/keys/{kid}"), Some(&m_tok), None)
        .await;
    assert_eq!(st, StatusCode::OK);
    let wiped_enc: Option<String> =
        sqlx::query_scalar("SELECT key_encrypted FROM api_keys WHERE id = $1")
            .bind(kid)
            .fetch_one(&h.state.db)
            .await
            .unwrap();
    assert!(
        wiped_enc.is_none(),
        "deleting an API key must wipe stored key_encrypted ciphertext"
    );

    // Insert member usage & error log to verify list_member_usage & list_member_errors
    sqlx::query(
        r#"
        INSERT INTO usage_logs (
            request_id, user_id, team_id, api_key_id, account_id, group_id,
            model, requested_model, upstream_model, inbound_endpoint, upstream_endpoint,
            stream, input_tokens, output_tokens, total_cost, actual_cost, account_cost, duration_ms, first_token_ms
        ) VALUES ('m_req_1', $1, $2, $3, 1, 1, 'gpt-5.4', 'gpt-5.4', 'gpt-5.4', '/v1/responses', '/v1/responses', TRUE, 100, 20, 0.01, 0.01, 0.01, 200, 50)
        "#,
    )
    .bind(m_id)
    .bind(tb_id)
    .bind(kid)
    .execute(&h.state.db)
    .await
    .unwrap();
    sqlx::query(
        r#"
        INSERT INTO ops_error_logs (
            request_id, user_id, team_id, api_key_id, group_id,
            model, endpoint, status_code, error_phase, error_category,
            user_safe_category, user_safe_message, internal_message, duration_ms
        ) VALUES ('m_err_1', $1, $2, $3, 1, 'gpt-5.4', '/v1/responses', 429, 'client', 'rate_or_capacity', 'rate_limit', 'Too fast', 'SUPER_SECRET_INTERNAL_TRACE', 10)
        "#,
    )
    .bind(m_id)
    .bind(tb_id)
    .bind(kid)
    .execute(&h.state.db)
    .await
    .unwrap();

    let (st, mu) = h
        .req(
            Method::GET,
            "/api/v1/me/usage?range=all&api_key_name=MyDevKey&model=gpt-5.4&stream=true",
            Some(&m_tok),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(mu["total"], 1);
    assert!(mu["filter_options"]["models"].is_array());

    // Cover member dashboard populated daily_usage & model_stats + all member usage/error range/JOIN paths
    let (st, dash2) = h.req(Method::GET, "/api/v1/me/dashboard", Some(&m_tok), None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(dash2["today"]["requests"], 1);
    assert_eq!(dash2["daily_usage"].as_array().unwrap().len(), 1);
    assert_eq!(dash2["model_stats"].as_array().unwrap().len(), 1);

    for qs in [
        "range=24h",
        "range=7d&api_key_name=MyDevKey",
        "range=30d&page=2",
        "range=90d",
        "range=all",
    ] {
        let (st, _) = h.req(Method::GET, &format!("/api/v1/me/usage?{qs}"), Some(&m_tok), None).await;
        assert_eq!(st, StatusCode::OK);
    }
    let (st, me_err_7d) = h.req(Method::GET, "/api/v1/me/errors", Some(&m_tok), None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(me_err_7d["total"], 1);
    // Cover range_to_interval_days helper directly
    assert_eq!(apicloud_server::routes::member_routes::range_to_interval_days(Some("24h")), Some(1));
    assert_eq!(apicloud_server::routes::member_routes::range_to_interval_days(Some("7d")), Some(7));
    assert_eq!(apicloud_server::routes::member_routes::range_to_interval_days(Some("30d")), Some(30));
    assert_eq!(apicloud_server::routes::member_routes::range_to_interval_days(Some("90d")), Some(90));
    assert_eq!(apicloud_server::routes::member_routes::range_to_interval_days(Some("all")), None);

    let (st, me_err) = h
        .req(Method::GET, "/api/v1/me/errors?range=all&model=gpt-5.4", Some(&m_tok), None)
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(me_err["total"], 1);
    assert!(!me_err.to_string().contains("SUPER_SECRET_INTERNAL_TRACE"));

    // F-037 regression on member endpoints
    for ep in ["/api/v1/me/usage", "/api/v1/me/errors"] {
        let (st, _) = h
            .req(Method::GET, &format!("{ep}?page=9223372036854775807"), Some(&m_tok), None)
            .await;
        assert_eq!(st, StatusCode::OK);
        let (st, v) = h
            .req(Method::GET, &format!("{ep}?range=bogus"), Some(&m_tok), None)
            .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        assert_eq!(v["error"]["code"], "INVALID_RANGE");
    }

    // 5. MAX_KEYS_PER_USER=50 cap enforcement (R2-005 / R2-022)
    for i in 0..50 {
        let fake_hash = vec![i as u8; 32];
        sqlx::query(
            "INSERT INTO api_keys (user_id, group_id, name, key_hash, key_prefix, key_last4) VALUES ($1, $2, $3, $4, 'sk-cap', '0000')",
        )
        .bind(m_id)
        .bind(g2_id)
        .bind(format!("CapKey{i}"))
        .bind(&fake_hash)
        .execute(&h.state.db)
        .await
        .unwrap();
    }
    let (st, v) = h
        .req(
            Method::POST,
            "/api/v1/me/keys",
            Some(&m_tok),
            Some(json!({ "name": "Key51", "group_id": g2_id })),
        )
        .await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(v["error"]["code"], "KEY_LIMIT_REACHED");
}

#[tokio::test]
async fn test_tl_portal_all_6_readonly_endpoints_and_runtime_status_anonymization() {
    let h = MtpHarness::new().await;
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

    let (_, team) = h
        .req(
            Method::POST,
            "/api/v1/admin/teams",
            Some(&admin_tok),
            Some(json!({ "name": "AlphaTeam", "join_policy": "open", "default_group_id": 1 })),
        )
        .await;
    let tid = team["id"].as_i64().unwrap();

    let pw = fixture_pw();
    let (tl_tok, tl_id) = h.register_member("tl@example.com", &pw, 1).await;
    let (m_tok, m_id) = h.register_member("m@example.com", &pw, 2).await;

    let (st, _) = h
        .req(
            Method::PUT,
            &format!("/api/v1/admin/users/{tl_id}/team"),
            Some(&admin_tok),
            Some(json!({ "team_id": tid, "team_role": "tl" })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = h
        .req(
            Method::PUT,
            &format!("/api/v1/admin/users/{m_id}/team"),
            Some(&admin_tok),
            Some(json!({ "team_id": tid, "team_role": "member" })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let (st, mk) = h
        .req(Method::POST, "/api/v1/me/keys", Some(&m_tok), Some(json!({ "name": "AlphaMemberKey" })))
        .await;
    assert_eq!(st, StatusCode::OK);
    let mk_id = mk["id"].as_i64().unwrap();
    let mk_plain = mk["key"].as_str().unwrap().to_string();

    // Seed accounts across all AccountRuntimeStatus states to cover anonymized_tl_status_reason completely!
    let creds = encrypt_secret(h.state.aes_key_ref(), r#"{"api_key":"sk-up-secret"}"#).unwrap();
    let states_sql = [
        ("AccActive", "active", true, json!({}), None, None, None, None, None),
        ("AccQuotaPaused", "active", true, json!({ "codex_7d_used_percent": 95.0, "codex_usage_updated_at": Utc::now().to_rfc3339() }), None, None, None, None, None),
        ("AccRateLimited", "active", true, json!({}), Some(Utc::now() + Duration::minutes(5)), None, None, None, None),
        ("AccOverloaded", "active", true, json!({}), None, Some(Utc::now() + Duration::minutes(5)), None, None, None),
        ("AccTempUnsched", "active", true, json!({}), None, None, Some(Utc::now() + Duration::minutes(5)), Some("secret proxy 10.1.2.3:8080"), None),
        ("AccPaused", "active", false, json!({}), None, None, None, None, None),
        ("AccError", "error", true, json!({}), None, None, None, None, Some("raw secret 10.9.8.7:3128")),
        ("AccDisabled", "disabled", true, json!({}), None, None, None, None, None),
    ];
    for (name, status, sched, extra, rl_reset, ov_until, temp_until, temp_reason, err_msg) in states_sql {
        let aid: i64 = sqlx::query_scalar(
            r#"
            INSERT INTO accounts (
                name, auth_type, credentials_encrypted, status, schedulable, extra,
                rate_limit_reset_at, overload_until, temp_unschedulable_until,
                temp_unschedulable_reason, error_message
            ) VALUES ($1, 'oauth', $2, $3, $4, $5, $6, $7, $8, $9, $10)
            RETURNING id
            "#,
        )
        .bind(name)
        .bind(&creds)
        .bind(status)
        .bind(sched)
        .bind(extra)
        .bind(rl_reset)
        .bind(ov_until)
        .bind(temp_until)
        .bind(temp_reason)
        .bind(err_msg)
        .fetch_one(&h.state.db)
        .await
        .unwrap();
        sqlx::query("INSERT INTO account_groups (account_id, group_id) VALUES ($1, 1)")
            .bind(aid)
            .execute(&h.state.db)
            .await
            .unwrap();
    }
    h.state.reload_scheduler_snapshot().await;

    // Seed team usage & error logs
    sqlx::query(
        r#"
        INSERT INTO usage_logs (
            request_id, user_id, team_id, api_key_id, account_id, group_id,
            model, requested_model, upstream_model, inbound_endpoint, upstream_endpoint,
            stream, input_tokens, output_tokens, total_cost, actual_cost, account_cost, duration_ms, first_token_ms
        ) VALUES ('t_req_1', $1, $2, $3, 1, 1, 'gpt-5.4', 'gpt-5.4', 'gpt-5.4', '/v1/responses', '/v1/responses', TRUE, 200, 50, 0.02, 0.02, 0.02, 300, 100)
        "#,
    )
    .bind(m_id)
    .bind(tid)
    .bind(mk_id)
    .execute(&h.state.db)
    .await
    .unwrap();
    sqlx::query(
        r#"
        INSERT INTO ops_error_logs (
            request_id, user_id, team_id, api_key_id, group_id,
            model, endpoint, status_code, error_phase, error_category,
            user_safe_category, user_safe_message, internal_message, duration_ms
        ) VALUES ('t_err_1', $1, $2, $3, 1, 'gpt-5.4', '/v1/responses', 502, 'upstream', 'upstream_5xx', 'upstream', 'Upstream service error', 'SECRET_TL_INTERNAL_ERR', 40)
        "#,
    )
    .bind(m_id)
    .bind(tid)
    .bind(mk_id)
    .execute(&h.state.db)
    .await
    .unwrap();

    // 1. Overview (member_count == 2), then disable member -> F-038 member_count drops to 1!
    let (st, ov) = h.req(Method::GET, &format!("/api/v1/team/{tid}/overview"), Some(&tl_tok), None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(ov["readonly"], true);
    assert_eq!(ov["member_count"], 2);
    assert_eq!(ov["last_24h"]["requests"], 1);
    assert_eq!(ov["last_24h"]["errors"], 1);

    // 2. Members
    let (st, mems) = h.req(Method::GET, &format!("/api/v1/team/{tid}/members"), Some(&tl_tok), None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(mems["members"].as_array().unwrap().len(), 2);

    // 3. Keys (no plaintext key or sensitive key fields!)
    let (st, tkeys) = h.req(Method::GET, &format!("/api/v1/team/{tid}/keys"), Some(&tl_tok), None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(tkeys["keys"].as_array().unwrap().len(), 1);
    assert!(!tkeys.to_string().contains(&mk_plain));
    for item in tkeys["keys"].as_array().unwrap() {
        assert!(item.get("key").is_none(), "team key list must never include `key` field");
        assert!(
            item.get("key_encrypted").is_none(),
            "team key list must never include `key_encrypted` field"
        );
    }

    // 4. Usage logs (all 4 count_fut branches: 30d/all x join/no-join, page=2, page=i64::MAX F-037, invalid range)
    let (st, tu) = h
        .req(
            Method::GET,
            &format!("/api/v1/team/{tid}/usage?user_q=m@example&api_key_name=Alpha&model=gpt-5.4&stream=true"),
            Some(&tl_tok),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(tu["total"], 1);
    assert!(tu["filter_options"]["models"].is_array());

    for qs in [
        "range=30d",
        "range=all&user_q=m@example",
        "range=all&page=2",
        "range=all&page=9223372036854775807",
    ] {
        let (st, _) = h
            .req(Method::GET, &format!("/api/v1/team/{tid}/usage?{qs}"), Some(&tl_tok), None)
            .await;
        assert_eq!(st, StatusCode::OK);
    }
    let (st, v) = h
        .req(Method::GET, &format!("/api/v1/team/{tid}/usage?range=bad"), Some(&tl_tok), None)
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"]["code"], "INVALID_RANGE");

    // 5. Error logs (default 30d + range=all, sanitized: ZERO internal_message!)
    let (st, te30) = h
        .req(Method::GET, &format!("/api/v1/team/{tid}/errors?user_q=m@example"), Some(&tl_tok), None)
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(te30["total"], 1);
    let (st, te) = h
        .req(Method::GET, &format!("/api/v1/team/{tid}/errors?range=all&user_q=m@example"), Some(&tl_tok), None)
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(te["total"], 1);
    assert!(!te.to_string().contains("SECRET_TL_INTERNAL_ERR"));

    // 6. Pools (all 8 runtime statuses anonymized, ZERO secret proxy IP or raw errors!)
    let (st, tp) = h.req(Method::GET, &format!("/api/v1/team/{tid}/pools"), Some(&tl_tok), None).await;
    assert_eq!(st, StatusCode::OK);
    let nodes = tp["pools"][0]["nodes"].as_array().unwrap();
    assert_eq!(nodes.len(), 8);
    let raw = tp.to_string();
    assert!(!raw.contains("10.1.2.3"));
    assert!(!raw.contains("10.9.8.7"));
    assert!(!raw.contains("sk-up-secret"));
    assert!(!raw.contains("AccError"));

    // Admin can also read TL portal endpoints for any team
    let (st, _) = h.req(Method::GET, &format!("/api/v1/team/{tid}/overview"), Some(&admin_tok), None).await;
    assert_eq!(st, StatusCode::OK);

    // F-038 regression: disabling a member decrements team overview member_count
    let (st, _) = h
        .req(
            Method::PUT,
            &format!("/api/v1/admin/users/{m_id}/quota"),
            Some(&admin_tok),
            Some(json!({ "status": "disabled" })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, ov2) = h.req(Method::GET, &format!("/api/v1/team/{tid}/overview"), Some(&tl_tok), None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(ov2["member_count"], 1, "F-038: disabled member must not be counted in member_count");
}

// WEIGHTED-SAFE: startup fingerprint-seed backfill idempotency test with no data-plane scheduling
#[tokio::test]
async fn test_public_endpoints_setup_script_spa_security_headers_cors_and_healthcheck() {
    // 1. Setup static dir to test R2-118 SPA security headers & R2-126 static caching
    let tmp_static = std::env::temp_dir().join(format!("apicloud-ctl-spa-{}", uuid::Uuid::new_v4()));
    let assets_dir = tmp_static.join("assets");
    std::fs::create_dir_all(&assets_dir).unwrap();
    std::fs::write(tmp_static.join("index.html"), "<!doctype html><html><body>SPA</body></html>").unwrap();
    std::fs::write(tmp_static.join("index.html.gz"), b"fakegz").unwrap();
    std::fs::write(tmp_static.join("favicon.svg"), "<svg/>").unwrap();
    std::fs::write(assets_dir.join("bundle-abc.js"), "console.log('ok');").unwrap();

    let mut cfg = make_test_config();
    cfg.static_dir = tmp_static.to_string_lossy().to_string();
    cfg.public_base_url = Some("https://api.apicloud.test".into());
    cfg.cors_allowed_origins = vec!["https://console.apicloud.test".into()];

    let h = MtpHarness::with_config(cfg).await;
    let (admin_tok, admin_id) = h.admin_login().await;

    // 2. /health, /healthz, /readyz & /api/unknown 404 JSON
    for ep in ["/health", "/healthz"] {
        let (st, v) = h.req(Method::GET, ep, None, None).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(v["status"], "ok");
        assert_eq!(v["service"], "apicloud");
    }
    let (st, rz) = h.req(Method::GET, "/readyz", None, None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(rz["status"], "ready");
    assert_eq!(rz["postgres"], "ok");
    assert_eq!(rz["redis"], "ok");

    for missing in ["/api/does-not-exist", "/v1/does-not-exist", "/backend-api/nope"] {
        let (st, v) = h.req(Method::GET, missing, None, None).await;
        assert_eq!(st, StatusCode::NOT_FOUND);
        assert_eq!(v["error"]["code"], "NOT_FOUND");
    }

    // 3. SPA Security Headers (R2-118, R2-026, R2-126, BE-06, BE-10, BE-11):
    //    CSP (with object-src 'none') / Permissions-Policy / HSTS / XFO / nosniff / Referrer-Policy / X-Request-Id,
    //    and NO `Vary: origin` on static assets or SPA HTML!
    for spa_path in ["/", "/admin/users", "/assets/bundle-abc.js", "/favicon.svg"] {
        let resp = h
            .app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(spa_path)
                    .header("x-request-id", "req-trace-123")
                    .header(header::ORIGIN, "https://console.apicloud.test")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "SPA path {spa_path} failed");
        let hdrs = resp.headers();
        assert_eq!(hdrs.get(header::X_FRAME_OPTIONS).unwrap(), "DENY");
        assert_eq!(hdrs.get(header::X_CONTENT_TYPE_OPTIONS).unwrap(), "nosniff");
        assert_eq!(hdrs.get(header::REFERRER_POLICY).unwrap(), "strict-origin-when-cross-origin");
        assert_eq!(
            hdrs.get("permissions-policy").unwrap(),
            "camera=(), microphone=(), geolocation=()"
        );
        let csp = hdrs
            .get(header::CONTENT_SECURITY_POLICY)
            .unwrap()
            .to_str()
            .unwrap();
        assert!(csp.contains("frame-ancestors 'none'"));
        assert!(csp.contains("object-src 'none'"));
        // BE-11: PUBLIC_BASE_URL is https://api.apicloud.test -> HSTS emitted from app layer
        assert_eq!(
            hdrs.get(header::STRICT_TRANSPORT_SECURITY).unwrap(),
            "max-age=31536000; includeSubDomains"
        );
        assert_eq!(hdrs.get("x-request-id").unwrap(), "req-trace-123");
        let vary_tokens: Vec<String> = hdrs
            .get_all(header::VARY)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|s| s.split(','))
            .map(|v| v.trim().to_ascii_lowercase())
            .collect();
        assert!(
            vary_tokens.iter().any(|v| v == "accept-encoding"),
            "{spa_path} must emit Vary: Accept-Encoding, got {vary_tokens:?}"
        );
        assert!(
            !vary_tokens.iter().any(|v| v == "origin"),
            "BE-06: {spa_path} must NOT emit Vary: origin, got {vary_tokens:?}"
        );
    }
    // Precompressed .gz direct download blocked (R2-126) & BE-10 two-phase SPA 404 scanner defense
    for blocked_path in [
        "/index.html.gz",
        "/.git/config",
        "/.env",
        "//xmlrpc.php",
        "//wp-includes/wlwmanifest.xml",
        "/js/missing.js",
    ] {
        let resp_blocked = h
            .app
            .clone()
            .oneshot(Request::builder().uri(blocked_path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(
            resp_blocked.status(),
            StatusCode::NOT_FOUND,
            "BE-10: expected 404 for {blocked_path}"
        );
    }
    // `/.well-known/tdmrep.json` remains 200 OK
    let resp_tdm = h
        .app
        .clone()
        .oneshot(Request::builder().uri("/.well-known/tdmrep.json").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp_tdm.status(), StatusCode::OK);

    // BE-11: Non-gateway routes reject Anthropic protocol headers with 451
    for (hdr_name, hdr_val) in [
        ("anthropic-version", "2023-06-01"),
        ("anthropic-beta", "prompt-caching-2024-07-31"),
    ] {
        let resp_451 = h
            .app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/settings/public")
                    .header(header::USER_AGENT, "Mozilla/5.0 Chrome/126.0")
                    .header(hdr_name, hdr_val)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp_451.status(),
            StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS,
            "BE-11: {hdr_name} must return 451 on non-gateway routes"
        );
    }

    // 4. CORS allowlist enforcement (F-039)
    let cors_ok = h
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::OPTIONS)
                .uri("/api/v1/settings/public")
                .header(header::ORIGIN, "https://console.apicloud.test")
                .header(header::ACCESS_CONTROL_REQUEST_METHOD, "GET")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        cors_ok.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN),
        Some(&HeaderValue::from_static("https://console.apicloud.test"))
    );
    let cors_deny = h
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::OPTIONS)
                .uri("/api/v1/settings/public")
                .header(header::ORIGIN, "https://evil.attacker.invalid")
                .header(header::ACCESS_CONTROL_REQUEST_METHOD, "GET")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(cors_deny.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN).is_none());

    // 5. Public Channel Monitor (3h/12h/24h exact percentiles, 3d rollup avg with null p50/p90 F-031, L1 cache, disabled 403)
    let (st, _) = h
        .req(
            Method::PUT,
            "/api/v1/admin/settings",
            Some(&admin_tok),
            Some(json!({ "curated_monitor_models": ["gpt-5.4", "gpt-5.4-mini"] })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let (st, k) = h
        .req(Method::POST, "/api/v1/me/keys", Some(&admin_tok), Some(json!({ "name": "PubLookupKey" })))
        .await;
    assert_eq!(st, StatusCode::OK);
    let kid = k["id"].as_i64().unwrap();
    let k_plain = k["key"].as_str().unwrap().to_string();

    let now = Utc::now();
    sqlx::query(
        r#"
        INSERT INTO usage_logs (
            request_id, user_id, api_key_id, account_id, group_id,
            model, requested_model, upstream_model, inbound_endpoint, upstream_endpoint,
            stream, input_tokens, output_tokens, cache_read_tokens,
            total_cost, actual_cost, account_cost, duration_ms, first_token_ms, created_at
        ) VALUES
        ('cm_1', $1, $2, 1, 1, 'gpt-5.4', 'gpt-5.4', 'gpt-5.4', '/v1/responses', '/v1/responses', TRUE, 1000, 100, 200, 0.05, 0.05, 0.05, 300, 100, $3),
        ('cm_2', $1, $2, 1, 1, 'gpt-5.4', 'gpt-5.4', 'gpt-5.4', '/v1/responses', '/v1/responses', TRUE, 1000, 100, 200, 0.05, 0.05, 0.05, 500, 300, $3)
        "#,
    )
    .bind(admin_id)
    .bind(kid)
    .bind(now - Duration::minutes(2))
    .execute(&h.state.db)
    .await
    .unwrap();
    sqlx::query(
        r#"
        INSERT INTO ops_error_logs (
            request_id, user_id, api_key_id, group_id,
            model, endpoint, status_code, error_phase, error_category,
            user_safe_category, user_safe_message, internal_message, duration_ms, created_at
        ) VALUES ('cm_err', $1, $2, 1, 'gpt-5.4', '/v1/responses', 503, 'upstream', 'upstream_5xx', 'upstream', 'Upstream busy', 'secret_internal', 20, $3)
        "#,
    )
    .bind(admin_id)
    .bind(kid)
    .bind(now - Duration::minutes(2))
    .execute(&h.state.db)
    .await
    .unwrap();
    sqlx::query(
        r#"
        INSERT INTO usage_rollups_hourly (
            hour_bucket, team_id, group_id, model, request_count, error_count,
            input_tokens, output_tokens, cache_read_tokens, ttft_sum_ms, ttft_count
        ) VALUES (date_trunc('hour', now()) - interval '2 hours', 0, 1, 'gpt-5.4', 10, 2, 5000, 1000, 1000, 2000, 8)
        "#,
    )
    .execute(&h.state.db)
    .await
    .unwrap();

    for rng in ["3h", "12h", "24h"] {
        let resp = h
            .app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/api/v1/public/channel-monitor?range={rng}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get(header::CACHE_CONTROL).unwrap(),
            "public, max-age=15, stale-while-revalidate=30"
        );
        let bytes = axum::body::to_bytes(resp.into_body(), 4 * 1024 * 1024).await.unwrap();
        let v: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(v["ttft_metric_kind"], "percentile");
        assert_eq!(v["kpis"]["success_count"], 2);
        assert_eq!(v["kpis"]["error_count"], 1);
        assert!(!v.to_string().contains("secret_internal"));
        assert!(!v.to_string().contains(&h.cfg.admin_email));
    }
    // Hit L1 cache on repeat 3h request, and verify BE-06 selective L1 retention on unrelated settings reload
    let (st, cached_3h) = h.req(Method::GET, "/api/v1/public/channel-monitor?range=3h", None, None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(cached_3h["range"], "3h");
    let before_obs = cached_3h["observed_at"].as_str().unwrap().to_string();
    h.state.reload_runtime_settings().await;
    let (st, after_reload_3h) = h.req(Method::GET, "/api/v1/public/channel-monitor?range=3h", None, None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        after_reload_3h["observed_at"].as_str().unwrap(),
        before_obs,
        "BE-06: unrelated reload_runtime_settings must preserve channel_monitor_l1 cache"
    );

    // F-031 regression: range=3d uses hourly rollups with ttft_metric_kind="avg" & NULL p50/p90!
    let (st, cm3d) = h.req(Method::GET, "/api/v1/public/channel-monitor?range=3d", None, None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(cm3d["ttft_metric_kind"], "avg");
    assert!(cm3d["kpis"]["ttft_p50_ms"].is_null());
    assert!(cm3d["models"][0]["ttft_p50_ms"].is_null());
    assert!(cm3d["models"][0]["ttft_p90_ms"].is_null());
    assert_eq!(cm3d["kpis"]["success_count"], 8);
    assert_eq!(cm3d["kpis"]["error_count"], 2);

    // BE-06 (CR Minor-5 & R2 Minor-1): Verify PG19 EXPLAIN prunes `+2 months` future monthly partitions
    // (always created by `ensure_partitions(&db, 2)` and >=28 days past `now_utc + 60s`, eliminating month-end flakiness).
    {
        use chrono::Datelike;
        let now_utc = Utc::now();
        let total_m = now_utc.year() * 12 + (now_utc.month() as i32 - 1) + 2;
        let (future_y, future_m) = (total_m.div_euclid(12), (total_m.rem_euclid(12) + 1) as u32);
        let future_usage_part = format!("usage_logs_{future_y:04}_{future_m:02}");
        let future_err_part = format!("ops_error_logs_{future_y:04}_{future_m:02}");
        // Confirm ensure_partitions created the +2 month child partitions
        let future_parts_exist: i64 = sqlx::query_scalar(
            "SELECT COUNT(*)::bigint FROM pg_class WHERE relname IN ($1, $2)",
        )
        .bind(&future_usage_part)
        .bind(&future_err_part)
        .fetch_one(&h.state.db)
        .await
        .unwrap();
        assert_eq!(
            future_parts_exist, 2,
            "expected future monthly partitions {future_usage_part} & {future_err_part} to exist"
        );

        let since_ts = now_utc - Duration::hours(3);
        let upper_ts = now_utc + Duration::seconds(60);
        let curated_vec = vec!["gpt-5.4".to_string(), "gpt-5.4-mini".to_string()];

        let usage_plan_lines: Vec<String> = sqlx::query_scalar(
            "EXPLAIN (FORMAT TEXT) SELECT COUNT(*) FROM usage_logs WHERE created_at >= $1 AND created_at <= $2 AND model = ANY($3)",
        )
        .bind(since_ts)
        .bind(upper_ts)
        .bind(&curated_vec)
        .fetch_all(&h.state.db)
        .await
        .unwrap();
        let usage_plan = usage_plan_lines.join("\n");
        assert!(
            !usage_plan.contains(&future_usage_part),
            "BE-06: EXPLAIN must prune future partition {future_usage_part}:\n{usage_plan}"
        );

        let err_plan_lines: Vec<String> = sqlx::query_scalar(
            "EXPLAIN (FORMAT TEXT) SELECT COUNT(*) FROM ops_error_logs WHERE created_at >= $1 AND created_at <= $2 AND model = ANY($3) AND count_in_sla = TRUE",
        )
        .bind(since_ts)
        .bind(upper_ts)
        .bind(&curated_vec)
        .fetch_all(&h.state.db)
        .await
        .unwrap();
        let err_plan = err_plan_lines.join("\n");
        assert!(
            !err_plan.contains(&future_err_part),
            "BE-06: EXPLAIN must prune future partition {future_err_part}:\n{err_plan}"
        );
    }

    // BE-23 (CR Minor-6): Startup idempotent backfill of legacy deterministic codex_fingerprint_seed
    // without mutating existing device fingerprint or unrelated `extra` keys!
    {
        let legacy_creds = json!({
            "access_token": "tok-legacy-startup",
            "chatgpt_user_id": "user-legacy-startup-42",
            "chatgpt_account_id": "org-legacy-startup-42"
        });
        let enc_creds =
            apicloud_core::crypto::encrypt_secret(h.state.aes_key_ref(), &legacy_creds.to_string())
                .unwrap();
        let legacy_aid: i64 = sqlx::query_scalar(
            r#"
            INSERT INTO accounts (name, auth_type, status, credentials_encrypted, extra, priority, concurrency, schedulable)
            VALUES ('LegacyOAuthStartup', 'oauth', 'active', $1, '{"custom_flag": true}'::jsonb, 1, 5, TRUE)
            RETURNING id
            "#,
        )
        .bind(&enc_creds)
        .fetch_one(&h.state.db)
        .await
        .unwrap();

        // Compute pre-backfill device fingerprint (via legacy fallback derivation)
        let before_snap = apicloud_core::domain::AccountSnapshot {
            id: legacy_aid,
            name: "LegacyOAuthStartup".into(),
            auth_type: apicloud_core::domain::AccountAuthType::Oauth,
            status: "active".into(),
            error_message: None,
            credentials: legacy_creds.clone(),
            extra: json!({"custom_flag": true}),
            proxy_id: None,
            priority: 1,
            concurrency: 5,
            load_factor: Decimal::ONE,
            rate_multiplier: Decimal::ONE,
            schedulable: true,
            expires_at: None,
            auto_pause_on_expired: true,
            rate_limit_reset_at: None,
            overload_until: None,
            temp_unschedulable_until: None,
            temp_unschedulable_reason: None,
            parent_account_id: None,
            quota_dimension: "global".into(),
            group_ids: vec![1],
            credential_error: None,
        };
        let empty_hdrs = axum::http::HeaderMap::new();
        let before_fp =
            apicloud_openai::fingerprint::resolve_codex_fingerprint_ids(&before_snap, &empty_hdrs, "device")
                .expect("legacy fallback fingerprint before backfill");

        // Run startup initialization once -> must persist deterministic seed & refresh memory snapshot
        let st1 = init_app_state(h.cfg.clone(), Arc::new(|_| {}), false)
            .await
            .expect("init_app_state backfill run 1");
        let (extra_after_1, updated_at_1): (Value, chrono::DateTime<Utc>) = sqlx::query_as(
            "SELECT extra, updated_at FROM accounts WHERE id = $1",
        )
        .bind(legacy_aid)
        .fetch_one(&h.state.db)
        .await
        .unwrap();
        let seed_1 = extra_after_1
            .get("codex_fingerprint_seed")
            .and_then(|v| v.as_str())
            .expect("BE-23: startup must backfill codex_fingerprint_seed into DB")
            .to_string();
        assert_eq!(
            extra_after_1["custom_flag"], true,
            "BE-23: startup backfill must preserve unrelated extra keys"
        );
        let snap_after_1 = st1
            .snapshots
            .load()
            .by_id
            .get(&legacy_aid)
            .expect("account in startup snapshot")
            .clone();
        assert_eq!(
            snap_after_1.extra["codex_fingerprint_seed"], seed_1,
            "BE-23: startup snapshot must include backfilled seed"
        );
        let after_fp =
            apicloud_openai::fingerprint::resolve_codex_fingerprint_ids(&snap_after_1, &empty_hdrs, "device")
                .expect("fingerprint after backfill");
        assert_eq!(
            after_fp.installation_id, before_fp.installation_id,
            "BE-23: backfilled seed must produce 100% identical device installation_id"
        );
        st1.batcher.shutdown().await;

        // Second startup run must be strictly idempotent (no seed mutation, no unnecessary DB write)
        let st2 = init_app_state(h.cfg.clone(), Arc::new(|_| {}), false)
            .await
            .expect("init_app_state backfill run 2");
        let (extra_after_2, updated_at_2): (Value, chrono::DateTime<Utc>) = sqlx::query_as(
            "SELECT extra, updated_at FROM accounts WHERE id = $1",
        )
        .bind(legacy_aid)
        .fetch_one(&h.state.db)
        .await
        .unwrap();
        assert_eq!(extra_after_2["codex_fingerprint_seed"], seed_1);
        assert_eq!(
            updated_at_2, updated_at_1,
            "BE-23: second startup run must be a no-op for already-seeded accounts"
        );
        st2.batcher.shutdown().await;

        sqlx::query("DELETE FROM accounts WHERE id = $1")
            .bind(legacy_aid)
            .execute(&h.state.db)
            .await
            .unwrap();

        // CR R2 Nit-1: JSON `'null'::jsonb` extra must safely backfill into a JSON object (never an array),
        // and an account already holding a valid canonical UUID seed must never be overwritten!
        let null_extra_aid: i64 = sqlx::query_scalar(
            r#"
            INSERT INTO accounts (name, auth_type, status, credentials_encrypted, extra, priority, concurrency, schedulable)
            VALUES ('LegacyOAuthJsonNull', 'oauth', 'active', $1, 'null'::jsonb, 1, 5, TRUE)
            RETURNING id
            "#,
        )
        .bind(&enc_creds)
        .fetch_one(&h.state.db)
        .await
        .unwrap();
        let existing_seed = "11111111-2222-4333-8444-555555555555";
        let seeded_aid: i64 = sqlx::query_scalar(
            r#"
            INSERT INTO accounts (name, auth_type, status, credentials_encrypted, extra, priority, concurrency, schedulable)
            VALUES ('OAuthAlreadySeeded', 'oauth', 'active', $1, jsonb_build_object('codex_fingerprint_seed', $2::text), 1, 5, TRUE)
            RETURNING id
            "#,
        )
        .bind(&enc_creds)
        .bind(existing_seed)
        .fetch_one(&h.state.db)
        .await
        .unwrap();
        let seeded_updated_before: chrono::DateTime<Utc> =
            sqlx::query_scalar("SELECT updated_at FROM accounts WHERE id = $1")
                .bind(seeded_aid)
                .fetch_one(&h.state.db)
                .await
                .unwrap();

        let st3 = init_app_state(h.cfg.clone(), Arc::new(|_| {}), false)
            .await
            .expect("init_app_state jsonb null & existing seed test");
        let (null_extra_type, null_extra_val): (String, Value) = sqlx::query_as(
            "SELECT jsonb_typeof(extra), extra FROM accounts WHERE id = $1",
        )
        .bind(null_extra_aid)
        .fetch_one(&h.state.db)
        .await
        .unwrap();
        assert_eq!(
            null_extra_type, "object",
            "BE-23 Nit-1: JSON 'null'::jsonb must backfill into a JSON object, got {null_extra_val}"
        );
        assert_eq!(
            null_extra_val["codex_fingerprint_seed"], seed_1,
            "BE-23 Nit-1: JSON 'null'::jsonb account must receive deterministic legacy seed"
        );
        let (seeded_extra_after, seeded_updated_after): (Value, chrono::DateTime<Utc>) =
            sqlx::query_as("SELECT extra, updated_at FROM accounts WHERE id = $1")
                .bind(seeded_aid)
                .fetch_one(&h.state.db)
                .await
                .unwrap();
        assert_eq!(
            seeded_extra_after["codex_fingerprint_seed"], existing_seed,
            "BE-23 Nit-1: existing valid canonical UUID seed must never be overwritten"
        );
        assert_eq!(seeded_updated_after, seeded_updated_before);
        st3.batcher.shutdown().await;

        sqlx::query("DELETE FROM accounts WHERE id IN ($1, $2)")
            .bind(null_extra_aid)
            .bind(seeded_aid)
            .execute(&h.state.db)
            .await
            .unwrap();
    }

    // 6. Public Key Lookup (Cache-Control: private, no-store R2-265; NO user_quota SEC-20; rate limit)
    let lookup_resp = h
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/v1/public/key-lookup")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(json!({ "api_key": k_plain, "days": 7 }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(lookup_resp.status(), StatusCode::OK);
    assert_eq!(
        lookup_resp.headers().get(header::CACHE_CONTROL).unwrap(),
        "private, no-store"
    );
    let bytes = axum::body::to_bytes(lookup_resp.into_body(), 4 * 1024 * 1024).await.unwrap();
    let kl: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(kl["isValid"], true);
    assert!(kl.get("user_quota").is_none(), "SEC-20: public key-lookup MUST NOT leak user_quota");
    assert!(kl["key_quota"].is_object());
    assert_eq!(kl["usage"]["today"]["requests"], 2);

    // Invalid key -> 401; 30 requests/60s IP rate limit -> 31st returns 429 KEY_LOOKUP_RATE_LIMITED
    let rl_peer: SocketAddr = "198.51.100.201:4321".parse().unwrap();
    for _ in 0..30 {
        let (st, _) = h
            .req_with_peer(
                Method::POST,
                "/api/v1/public/key-lookup",
                None,
                Some(json!({ "api_key": "sk-bad", "days": 1 })),
                Some(rl_peer),
            )
            .await;
        assert_eq!(st, StatusCode::UNAUTHORIZED);
    }
    let (st, rl_resp) = h
        .req_with_peer(
            Method::POST,
            "/api/v1/public/key-lookup",
            None,
            Some(json!({ "api_key": "sk-bad", "days": 1 })),
            Some(rl_peer),
        )
        .await;
    assert_eq!(st, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(rl_resp["error"]["code"], "KEY_LOOKUP_RATE_LIMITED");

    // Disable public status -> both channel-monitor & key-lookup return 403 PUBLIC_STATUS_DISABLED!
    let (st, _) = h
        .req(
            Method::PUT,
            "/api/v1/admin/settings",
            Some(&admin_tok),
            Some(json!({ "public_status_enabled": false })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, v) = h.req(Method::GET, "/api/v1/public/channel-monitor", None, None).await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    assert_eq!(v["error"]["code"], "PUBLIC_STATUS_DISABLED");
    let (st, v) = h
        .req(Method::POST, "/api/v1/public/key-lookup", None, Some(json!({ "api_key": k_plain })))
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    assert_eq!(v["error"]["code"], "PUBLIC_STATUS_DISABLED");

    // 7. /codex-apicloud-setup.sh with PUBLIC_BASE_URL configured (ignores spoofed X-Forwarded-Host / Host!)
    let script_resp = h
        .app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/codex-apicloud-setup.sh")
                .header(header::HOST, "evil.host.invalid")
                .header("x-forwarded-host", "spoofed.invalid")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(script_resp.status(), StatusCode::OK);
    assert_eq!(
        script_resp.headers().get(header::CONTENT_TYPE).unwrap(),
        "text/x-shellscript; charset=utf-8"
    );
    assert_eq!(script_resp.headers().get(header::CACHE_CONTROL).unwrap(), "no-cache");
    let script_bytes = axum::body::to_bytes(script_resp.into_body(), 4 * 1024 * 1024).await.unwrap();
    let script_text = String::from_utf8(script_bytes.to_vec()).unwrap();
    assert!(script_text.contains("https://api.apicloud.test"));
    assert!(script_text.contains("https://api.apicloud.test/v1"));
    assert!(!script_text.contains("evil.host.invalid"));
    assert!(!script_text.contains("spoofed.invalid"));
    assert!(!script_text.contains("__APICLOUD_ORIGIN__"));
    assert!(!script_text.contains("__APICLOUD_BASE_URL__"));

    drop(h);
    let _ = std::fs::remove_dir_all(&tmp_static);

    // 7b. PUBLIC_BASE_URL with trailing `/v1/` or `/V1/v1/` (and optional subpath) must NOT double `/v1/v1`
    for (configured, expected_origin, expected_base) in [
        (
            "https://api.apicloud.test/v1/",
            "https://api.apicloud.test",
            "https://api.apicloud.test/v1",
        ),
        (
            "https://api.apicloud.test/V1/v1/",
            "https://api.apicloud.test",
            "https://api.apicloud.test/v1",
        ),
        (
            "https://api.apicloud.test/apicloud/v1/",
            "https://api.apicloud.test/apicloud",
            "https://api.apicloud.test/apicloud/v1",
        ),
        (
            "http://v1",
            "http://v1",
            "http://v1/v1",
        ),
        (
            "https://api.apicloud.test/v1-proxy",
            "https://api.apicloud.test/v1-proxy",
            "https://api.apicloud.test/v1-proxy/v1",
        ),
    ] {
        let mut cfg_v1 = make_test_config();
        cfg_v1.public_base_url = Some(configured.into());
        let h_v1 = MtpHarness::with_config(cfg_v1).await;
        let resp = h_v1
            .app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/codex-apicloud-setup.sh")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), 4 * 1024 * 1024)
            .await
            .unwrap();
        let text = String::from_utf8(bytes.to_vec()).unwrap();
        assert!(
            text.contains(&format!("APICLOUD_ORIGIN=\"{expected_origin}\"")),
            "PUBLIC_BASE_URL={configured} expected origin {expected_origin}"
        );
        assert!(
            text.contains(&format!("APICLOUD_BASE_URL=\"{expected_base}\"")),
            "PUBLIC_BASE_URL={configured} expected base {expected_base}"
        );
        assert!(
            !text.contains(&format!("{expected_base}/v1")),
            "PUBLIC_BASE_URL={configured} must not double /v1 suffix"
        );
        drop(h_v1);
    }

    // 8. /codex-apicloud-setup.sh with MALICIOUS PUBLIC_BASE_URL (injection rejected) & fallback Host validation (R2-127)
    let mut cfg_bad_pub = make_test_config();
    cfg_bad_pub.public_base_url = Some("https://evil.com';rm -rf /".into());
    cfg_bad_pub.trust_proxy_headers = true;
    let h2 = MtpHarness::with_config(cfg_bad_pub).await;

    // Malicious PUBLIC_BASE_URL ignored -> uses validated x-forwarded-host + x-forwarded-proto
    let mut fb_req = Request::builder()
        .uri("/codex-apicloud-setup.sh")
        .header("x-forwarded-host", "relay.corp.dev:8443")
        .header("x-forwarded-proto", "https")
        .body(Body::empty())
        .unwrap();
    fb_req
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 12345))));
    let resp_fb = h2.app.clone().oneshot(fb_req).await.unwrap();
    let txt_fb = String::from_utf8(
        axum::body::to_bytes(resp_fb.into_body(), 4 * 1024 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(txt_fb.contains("https://relay.corp.dev:8443"));
    assert!(!txt_fb.contains("evil.com"));
    assert!(!txt_fb.contains("rm -rf /"));

    // Invalid Host authority (with underscore / userinfo) falls back safely to http://localhost:8080 (R2-127)
    let mut bad_host_req = Request::builder()
        .uri("/codex-apicloud-setup.sh")
        .header("x-forwarded-host", "user@bad_host.invalid")
        .body(Body::empty())
        .unwrap();
    bad_host_req
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 12345))));
    let resp_bad_host = h2.app.clone().oneshot(bad_host_req).await.unwrap();
    let txt_bad = String::from_utf8(
        axum::body::to_bytes(resp_bad_host.into_body(), 4 * 1024 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(txt_bad.contains("http://localhost:8080"));

    // BE-08: Untrusted public TCP peer spoofing X-Forwarded-Host / X-Forwarded-Proto on /codex-apicloud-setup.sh MUST be ignored!
    let mut untrusted_script_req = Request::builder()
        .uri("/codex-apicloud-setup.sh")
        .header(header::HOST, "relay.corp.dev")
        .header("x-forwarded-host", "evil.spoof.invalid")
        .header("x-forwarded-proto", "http")
        .body(Body::empty())
        .unwrap();
    untrusted_script_req
        .extensions_mut()
        .insert(ConnectInfo("203.0.113.55:12345".parse::<SocketAddr>().unwrap()));
    let resp_untrusted = h2.app.clone().oneshot(untrusted_script_req).await.unwrap();
    let txt_untrusted = String::from_utf8(
        axum::body::to_bytes(resp_untrusted.into_body(), 4 * 1024 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(
        txt_untrusted.contains("https://relay.corp.dev"),
        "BE-08: untrusted peer must fall back to request Host header"
    );
    assert!(
        !txt_untrusted.contains("evil.spoof.invalid"),
        "BE-08: untrusted peer must NOT trust spoofed X-Forwarded-Host"
    );

    // Default (empty) cors_allowed_origins (BE-08):
    // - Allows localhost dev origin ONLY when target Host is loopback;
    // - Rejects localhost dev origin when target Host is a public domain or spoofed by untrusted peer;
    // - Allows exact same-origin host, rejects cross-site.
    let cors_local = h2
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::OPTIONS)
                .uri("/api/v1/settings/public")
                .header(header::HOST, "localhost:8080")
                .header(header::ORIGIN, "http://localhost:5173")
                .header(header::ACCESS_CONTROL_REQUEST_METHOD, "GET")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        cors_local.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN),
        Some(&HeaderValue::from_static("http://localhost:5173"))
    );
    let cors_local_on_public_host = h2
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::OPTIONS)
                .uri("/api/v1/settings/public")
                .header(header::HOST, "api.example.com")
                .header(header::ORIGIN, "http://localhost:3000")
                .header(header::ACCESS_CONTROL_REQUEST_METHOD, "GET")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(
        cors_local_on_public_host
            .headers()
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .is_none(),
        "BE-08: public Host must reject http://localhost:3000"
    );
    let mut cors_spoofed_peer = Request::builder()
        .method(Method::OPTIONS)
        .uri("/api/v1/settings/public")
        .header(header::HOST, "api.example.com")
        .header("x-forwarded-host", "localhost:8080")
        .header(header::ORIGIN, "http://localhost:3000")
        .header(header::ACCESS_CONTROL_REQUEST_METHOD, "GET")
        .body(Body::empty())
        .unwrap();
    cors_spoofed_peer
        .extensions_mut()
        .insert(ConnectInfo("203.0.113.55:44321".parse::<SocketAddr>().unwrap()));
    let cors_spoof_resp = h2.app.clone().oneshot(cors_spoofed_peer).await.unwrap();
    assert!(
        cors_spoof_resp
            .headers()
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .is_none(),
        "BE-08: untrusted public peer must not spoof X-Forwarded-Host for CORS"
    );
    let mut cors_same_req = Request::builder()
        .method(Method::OPTIONS)
        .uri("/api/v1/settings/public")
        .header("x-forwarded-host", "relay.corp.dev")
        .header("x-forwarded-proto", "https")
        .header(header::ORIGIN, "https://relay.corp.dev")
        .header(header::ACCESS_CONTROL_REQUEST_METHOD, "GET")
        .body(Body::empty())
        .unwrap();
    cors_same_req
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 12345))));
    let cors_same = h2.app.clone().oneshot(cors_same_req).await.unwrap();
    assert_eq!(
        cors_same.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN),
        Some(&HeaderValue::from_static("https://relay.corp.dev"))
    );
    let mut cors_cross_req = Request::builder()
        .method(Method::OPTIONS)
        .uri("/api/v1/settings/public")
        .header("x-forwarded-host", "relay.corp.dev")
        .header("x-forwarded-proto", "https")
        .header(header::ORIGIN, "https://evil.corp.dev")
        .header(header::ACCESS_CONTROL_REQUEST_METHOD, "GET")
        .body(Body::empty())
        .unwrap();
    cors_cross_req
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 12345))));
    let cors_cross = h2.app.clone().oneshot(cors_cross_req).await.unwrap();
    assert!(cors_cross.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN).is_none());
    drop(h2);

    // 9. run_builtin_healthcheck: invalid args, 200 OK, and 503 failure
    assert_eq!(run_builtin_healthcheck("127.0.0.1", "0"), 1);
    assert_eq!(run_builtin_healthcheck("127.0.0.1", "abc"), 1);
    assert_eq!(run_builtin_healthcheck("not-an-ip", "8080"), 1);

    let ok_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ok_port = ok_listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        if let Ok((mut s, _)) = ok_listener.accept().await {
            let mut buf = [0u8; 256];
            let _ = s.read(&mut buf).await;
            let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok").await;
        }
    });
    let rc_ok = tokio::task::spawn_blocking(move || {
        run_builtin_healthcheck("0.0.0.0", &ok_port.to_string())
    })
    .await
    .unwrap();
    assert_eq!(rc_ok, 0);

    let err_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let err_port = err_listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        if let Ok((mut s, _)) = err_listener.accept().await {
            let mut buf = [0u8; 256];
            let _ = s.read(&mut buf).await;
            let _ = s.write_all(b"HTTP/1.1 503 Service Unavailable\r\n\r\n").await;
        }
    });
    let rc_err = tokio::task::spawn_blocking(move || {
        run_builtin_healthcheck("127.0.0.1", &err_port.to_string())
    })
    .await
    .unwrap();
    assert_eq!(rc_err, 1);
}

#[tokio::test]
async fn test_round2_member_rate_limits_admin_keys_dashboard_and_edge_branches() {
    let h = MtpHarness::new().await;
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

    // Create groups G1 (default=1), G2 (isolated pool), teams: open w/ G1, no-pool open, approval, join_code, disabled
    let (st, g2) = h
        .req(Method::POST, "/api/v1/admin/groups", Some(&admin_tok), Some(json!({ "name": "OtherPool" })))
        .await;
    assert_eq!(st, StatusCode::OK);
    let g2_id = g2["id"].as_i64().unwrap();

    let (st, t_open) = h
        .req(
            Method::POST,
            "/api/v1/admin/teams",
            Some(&admin_tok),
            Some(json!({ "name": "MtpOpen", "join_policy": "open", "default_group_id": 1, "group_ids": [1] })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let t_open_id = t_open["id"].as_i64().unwrap();

    let (st, t_nopool) = h
        .req(
            Method::POST,
            "/api/v1/admin/teams",
            Some(&admin_tok),
            Some(json!({ "name": "MtpNoPool", "join_policy": "open" })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let t_nopool_id = t_nopool["id"].as_i64().unwrap();

    let (st, t_appr) = h
        .req(
            Method::POST,
            "/api/v1/admin/teams",
            Some(&admin_tok),
            Some(json!({ "name": "MtpApproval", "join_policy": "approval", "default_group_id": 1 })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let t_appr_id = t_appr["id"].as_i64().unwrap();

    let (st, t_code) = h
        .req(
            Method::POST,
            "/api/v1/admin/teams",
            Some(&admin_tok),
            Some(json!({ "name": "MtpCode", "join_policy": "join_code", "join_code": "JOIN-8888", "default_group_id": g2_id })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let t_code_id = t_code["id"].as_i64().unwrap();

    // 1. Register user u1 -> no team -> `list_member_groups` returns empty; join approval team -> pending_team (L345-346)
    let (u1_tok, u1_id) = h
        .register_member("m_edge1@example.com", &fixture_pw(), 11)
        .await;
    let (st, mg0) = h.req(Method::GET, "/api/v1/me/groups", Some(&u1_tok), None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(mg0["groups"].as_array().unwrap().len(), 0);

    let (st, j_pend) = h
        .req(Method::POST, "/api/v1/me/join-team", Some(&u1_tok), Some(json!({ "team_id": t_appr_id })))
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(j_pend["join_status"], "pending");
    assert_eq!(j_pend["user"]["status"], "pending_team");

    // 2. Join no-pool open team -> active user, `create_member_key` without group_id -> 400 GROUP_REQUIRED (L1241-1242)
    let (st, _) = h
        .req(Method::POST, "/api/v1/me/join-team", Some(&u1_tok), Some(json!({ "team_id": t_nopool_id })))
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, v) = h
        .req(Method::POST, "/api/v1/me/keys", Some(&u1_tok), Some(json!({ "name": "NoPoolKey" })))
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"]["code"], "GROUP_REQUIRED");

    // 3. `switch_team` error branches: nonexistent team 404 (L473), wrong join_code 403 (L513), switch to approval -> pending_team (L671-673)
    let (st, v) = h
        .req(Method::POST, "/api/v1/me/switch-team", Some(&u1_tok), Some(json!({ "team_id": 999999 })))
        .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    assert_eq!(v["error"]["code"], "TEAM_NOT_FOUND");
    let (st, v) = h
        .req(Method::POST, "/api/v1/me/switch-team", Some(&u1_tok), Some(json!({ "team_id": t_code_id, "join_code": "WRONG" })))
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    assert_eq!(v["error"]["code"], "INVALID_JOIN_CODE");

    // Switch into t_open, create a key on G1, attempt cross-pool key on G2 -> 403 GROUP_NOT_ALLOWED (L1217-1221)
    let (st, _) = h
        .req(Method::POST, "/api/v1/me/switch-team", Some(&u1_tok), Some(json!({ "team_id": t_open_id })))
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, v) = h
        .req(Method::POST, "/api/v1/me/keys", Some(&u1_tok), Some(json!({ "name": "CrossPoolKey", "group_id": g2_id })))
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    assert_eq!(v["error"]["code"], "GROUP_NOT_ALLOWED");
    let (st, k_ok) = h
        .req(Method::POST, "/api/v1/me/keys", Some(&u1_tok), Some(json!({ "name": "ValidKey1", "group_id": 1 })))
        .await;
    assert_eq!(st, StatusCode::OK);
    let k_ok_id = k_ok["id"].as_i64().unwrap();

    // Seed usage_logs for u1 so `get_member_dashboard` & `list_member_usage` (30d/all + filter_options_l1 hit) execute full paths!
    let (st, acc) = h
        .req(
            Method::POST,
            "/api/v1/admin/accounts",
            Some(&admin_tok),
            Some(json!({ "name": "MtpAcc", "auth_type": "apikey", "credentials": { "api_key": "sk-m" }, "group_ids": [1] })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let acc_id = acc["id"].as_i64().unwrap();
    sqlx::query(
        r#"
        INSERT INTO usage_logs (
            request_id, user_id, team_id, api_key_id, account_id, group_id,
            model, requested_model, upstream_model, inbound_endpoint, upstream_endpoint,
            stream, input_tokens, output_tokens, cache_read_tokens,
            total_cost, actual_cost, account_cost, duration_ms, first_token_ms, created_at
        ) VALUES
        ('m_req_now', $1, $2, $3, $4, 1, 'gpt-5.4', 'gpt-5.4', 'gpt-5.4', '/v1/responses', '/v1/responses', TRUE, 500, 100, 50, 0.03, 0.03, 0.03, 250, 80, $5),
        ('m_req_old', $1, $2, $3, $4, 1, 'gpt-4o', 'gpt-4o', 'gpt-4o', '/v1/chat/completions', '/v1/chat/completions', FALSE, 200, 50, 0, 0.01, 0.01, 0.01, 180, 60, $6)
        "#,
    )
    .bind(u1_id)
    .bind(t_open_id)
    .bind(k_ok_id)
    .bind(acc_id)
    .bind(Utc::now() - Duration::minutes(10))
    .bind(Utc::now() - Duration::days(45))
    .execute(&h.state.db)
    .await
    .unwrap();

    let (st, dash) = h.req(Method::GET, "/api/v1/me/dashboard", Some(&u1_tok), None).await;
    assert_eq!(st, StatusCode::OK, "dashboard failed: {dash}");
    assert_eq!(dash["total"]["requests"], 2);
    assert!(!dash["daily_usage"].as_array().unwrap().is_empty());
    assert!(!dash["model_stats"].as_array().unwrap().is_empty());

    // `list_member_usage` without api_key_name (default 30d, then L1 hit, then range=all + L1 hit)
    let (st, lu1) = h.req(Method::GET, "/api/v1/me/usage", Some(&u1_tok), None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(lu1["total"], 1);
    let (st, lu2) = h.req(Method::GET, "/api/v1/me/usage", Some(&u1_tok), None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(lu2["total"], 1);
    let (st, lu_all1) = h.req(Method::GET, "/api/v1/me/usage?range=all", Some(&u1_tok), None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(lu_all1["total"], 2);
    let (st, lu_all2) = h.req(Method::GET, "/api/v1/me/usage?range=all", Some(&u1_tok), None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(lu_all2["total"], 2);

    // Switch active u1 to approval team -> transitions user to `pending_team` & disables active keys (L671-673)!
    let (st, sw_pend) = h
        .req(Method::POST, "/api/v1/me/switch-team", Some(&u1_tok), Some(json!({ "team_id": t_appr_id })))
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(sw_pend["join_status"], "pending");
    assert_eq!(sw_pend["user"]["status"], "pending_team");
    assert_eq!(sw_pend["disabled_key_count"], 1);

    // 4. `join_team` 10/300s rate limit -> 429 TEAM_JOIN_RATE_LIMITED (L151-156)
    // Note: u1's switch_team attempt against `t_code_id` from 127.0.0.1 already consumed 1 of 10 slots on `team_code_team:{t_code_id}:127.0.0.1`.
    let (u2_tok, _) = h
        .register_member("m_join_rl@example.com", &fixture_pw(), 12)
        .await;
    for _ in 0..9 {
        let (st, _) = h
            .req(Method::POST, "/api/v1/me/join-team", Some(&u2_tok), Some(json!({ "team_id": t_code_id, "join_code": "BAD" })))
            .await;
        assert_eq!(st, StatusCode::FORBIDDEN);
    }
    let (st, v) = h
        .req(Method::POST, "/api/v1/me/join-team", Some(&u2_tok), Some(json!({ "team_id": t_code_id, "join_code": "BAD" })))
        .await;
    assert_eq!(st, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(v["error"]["code"], "TEAM_JOIN_RATE_LIMITED");

    // 5. Admin `list_member_groups`, `create_member_key` (GROUP_NOT_FOUND, NO_ACTIVE_GROUP, and 20/600s KEY_CREATE_RATE_LIMITED)
    let (st, adm_grps) = h.req(Method::GET, "/api/v1/me/groups", Some(&admin_tok), None).await;
    assert_eq!(st, StatusCode::OK);
    assert!(adm_grps["groups"].as_array().unwrap().len() >= 2);

    let (st, v) = h
        .req(Method::POST, "/api/v1/me/keys", Some(&admin_tok), Some(json!({ "name": "BadGrp", "group_id": 999999 })))
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"]["code"], "GROUP_NOT_FOUND");

    // Disable all groups temporarily -> admin key create without group_id returns 400 NO_ACTIVE_GROUP
    sqlx::query("UPDATE groups SET status = 'disabled' WHERE deleted_at IS NULL")
        .execute(&h.state.db)
        .await
        .unwrap();
    let (st, v) = h
        .req(Method::POST, "/api/v1/me/keys", Some(&admin_tok), Some(json!({ "name": "NoActiveGrp" })))
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"]["code"], "NO_ACTIVE_GROUP");
    sqlx::query("UPDATE groups SET status = 'active' WHERE deleted_at IS NULL")
        .execute(&h.state.db)
        .await
        .unwrap();

    // Exhaust 20/600s KEY_CREATE_RATE_LIMITED (2 above + 18 more invalid-name attempts -> 21st returns 429)
    let _ = admin_id;
    for i in 0..18 {
        let (st, _) = h
            .req(Method::POST, "/api/v1/me/keys", Some(&admin_tok), Some(json!({ "name": "" })))
            .await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "iter {i}");
    }
    let (st, v) = h
        .req(Method::POST, "/api/v1/me/keys", Some(&admin_tok), Some(json!({ "name": "OverRateLimit" })))
        .await;
    assert_eq!(st, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(v["error"]["code"], "KEY_CREATE_RATE_LIMITED");
}

#[tokio::test]
async fn test_wave2b_control_plane_credentials_safety_observability_and_partial_indexes() {
    use axum::routing::{get, post};

    #[derive(Clone)]
    struct MockWhamState {
        usage_queue: Arc<Mutex<VecDeque<(StatusCode, Value)>>>,
        sub_response: Arc<Mutex<(StatusCode, Value)>>,
        reset_query_queue: Arc<Mutex<VecDeque<(StatusCode, Value)>>>,
        reset_consume_queue: Arc<Mutex<VecDeque<(StatusCode, Value)>>>,
        /// Optional hook executed during `/subscriptions` to simulate concurrent OAuth rotation.
        on_sub_hook: Arc<Mutex<Option<(sqlx::PgPool, i64, String)>>>,
    }

    let mock_state = MockWhamState {
        usage_queue: Arc::new(Mutex::new(VecDeque::new())),
        sub_response: Arc::new(Mutex::new((StatusCode::OK, json!({})))),
        reset_query_queue: Arc::new(Mutex::new(VecDeque::new())),
        reset_consume_queue: Arc::new(Mutex::new(VecDeque::new())),
        on_sub_hook: Arc::new(Mutex::new(None)),
    };

    let mock_router = Router::new()
        .route(
            "/wham/usage",
            get({
                let st = mock_state.clone();
                move || {
                    let st = st.clone();
                    async move {
                        let (code, body) = st.usage_queue.lock().await.pop_front().unwrap_or((
                            StatusCode::OK,
                            json!({
                                "plan_type": "pro",
                                "rate_limit": {
                                    "primary_window": { "used_percent": 12.0, "limit_window_seconds": 18000, "reset_after_seconds": 3600 },
                                    "secondary_window": { "used_percent": 20.0, "limit_window_seconds": 604800, "reset_after_seconds": 86400 }
                                }
                            }),
                        ));
                        (code, axum::Json(body))
                    }
                }
            }),
        )
        .route(
            "/subscriptions",
            get({
                let st = mock_state.clone();
                move || {
                    let st = st.clone();
                    async move {
                        if let Some((pool, aid, rotated_enc)) = st.on_sub_hook.lock().await.take() {
                            sqlx::query(
                                "UPDATE accounts SET credentials_encrypted = $2, updated_at = now() WHERE id = $1",
                            )
                            .bind(aid)
                            .bind(&rotated_enc)
                            .execute(&pool)
                            .await
                            .unwrap();
                        }
                        let (code, body) = st.sub_response.lock().await.clone();
                        (code, axum::Json(body))
                    }
                }
            }),
        )
        .route(
            "/wham/rate-limit-reset-credits",
            get({
                let st = mock_state.clone();
                move || {
                    let st = st.clone();
                    async move {
                        let (code, body) = st
                            .reset_query_queue
                            .lock()
                            .await
                            .pop_front()
                            .unwrap_or((StatusCode::OK, json!({ "available_count": 0, "credits": [] })));
                        (code, axum::Json(body))
                    }
                }
            }),
        )
        .route(
            "/wham/rate-limit-reset-credits/consume",
            post({
                let st = mock_state.clone();
                move || {
                    let st = st.clone();
                    async move {
                        let (code, body) = st
                            .reset_consume_queue
                            .lock()
                            .await
                            .pop_front()
                            .unwrap_or((StatusCode::OK, json!({ "code": "reset", "windows_reset": 2 })));
                        (code, axum::Json(body))
                    }
                }
            }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_addr = listener.local_addr().unwrap();
    let mock_srv = tokio::spawn(async move {
        let _ = axum::serve(listener, mock_router).await;
    });

    let base = format!("http://{mock_addr}");
    let h = MtpHarness::new().await.with_overrides(TestUpstreamOverrides {
        wham_usage_url: Some(format!("{base}/wham/usage")),
        subscriptions_url: Some(format!("{base}/subscriptions")),
        wham_reset_credits_url: Some(format!("{base}/wham/rate-limit-reset-credits")),
        wham_reset_credits_consume_url: Some(format!(
            "{base}/wham/rate-limit-reset-credits/consume"
        )),
        ..TestUpstreamOverrides::default()
    });
    let (admin_tok, admin_id) = h.admin_login().await;

    // -------------------------------------------------------------------------
    // 1. Migration 0008: verify partial indexes exist on partitioned `ops_error_logs`
    // -------------------------------------------------------------------------
    let idx_rows: Vec<(String, String)> = sqlx::query_as(
        r#"
        SELECT indexname, indexdef
        FROM pg_indexes
        WHERE schemaname = 'public'
          AND tablename = 'ops_error_logs'
          AND indexname IN (
              'idx_ops_error_logs_has_account_created',
              'idx_ops_error_logs_sla_created'
          )
        ORDER BY indexname
        "#,
    )
    .fetch_all(&h.state.db)
    .await
    .unwrap();
    assert_eq!(
        idx_rows.len(),
        2,
        "migration 0008 must create both partial indexes on ops_error_logs, found: {idx_rows:?}"
    );
    assert_eq!(idx_rows[0].0, "idx_ops_error_logs_has_account_created");
    assert!(
        idx_rows[0].1.contains("account_id IS NOT NULL"),
        "unexpected indexdef: {}",
        idx_rows[0].1
    );
    assert_eq!(idx_rows[1].0, "idx_ops_error_logs_sla_created");
    assert!(
        idx_rows[1].1.contains("count_in_sla = true"),
        "unexpected indexdef: {}",
        idx_rows[1].1
    );
    // Verify child partitions inherit both partial indexes in PG19
    let child_idx_cnt: i64 = sqlx::query_scalar(
        r#"
        SELECT COUNT(*)::bigint
        FROM pg_indexes
        WHERE schemaname = 'public'
          AND tablename = 'ops_error_logs_default'
          AND (
              indexdef LIKE '%WHERE (account_id IS NOT NULL)%'
              OR indexdef LIKE '%WHERE (count_in_sla = true)%'
          )
        "#,
    )
    .fetch_one(&h.state.db)
    .await
    .unwrap();
    assert_eq!(
        child_idx_cnt, 2,
        "child partition ops_error_logs_default must inherit both partial indexes"
    );

    // -------------------------------------------------------------------------
    // 2. P0-1: `refresh_account_quota` persists `plan_type` & `subscription_expires_at`
    //    into `accounts.extra` (and `expires_at`) WITHOUT overwriting `credentials_encrypted`.
    // -------------------------------------------------------------------------
    let (st, acc_r) = h
        .req(
            Method::POST,
            "/api/v1/admin/accounts",
            Some(&admin_tok),
            Some(json!({
                "name": "Wave2BOAuthAcc",
                "auth_type": "oauth",
                "credentials": {
                    "access_token": "ey-initial-access",
                    "refresh_token": "rt-initial-single-use",
                    "token_expires_at": (Utc::now() + Duration::hours(2)).to_rfc3339(),
                    "plan_type": "plus",
                    "chatgpt_account_id": "org_wave2b"
                },
                "group_ids": [1]
            })),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "create oauth account failed: {acc_r}");
    let oauth_id = acc_r["id"].as_i64().unwrap();
    // Synchronous reload on create_account makes the new account immediately visible
    assert!(
        h.state.snapshots.load().by_id.contains_key(&oauth_id),
        "create_account must synchronously reload scheduler snapshot"
    );

    // Simulate concurrent OAuth refresh rotating `refresh_token` while `/subscriptions` is in flight.
    let rotated_creds = json!({
        "access_token": "ey-rotated-access",
        "refresh_token": "rt-rotated-concurrently",
        "token_expires_at": (Utc::now() + Duration::hours(3)).to_rfc3339(),
        "plan_type": "plus",
        "chatgpt_account_id": "org_wave2b"
    });
    let rotated_enc = encrypt_secret(h.state.aes_key_ref(), &rotated_creds.to_string()).unwrap();
    *mock_state.on_sub_hook.lock().await =
        Some((h.state.db.clone(), oauth_id, rotated_enc.clone()));
    let new_sub_exp = (Utc::now() + Duration::days(45))
        .date_naive()
        .and_hms_opt(12, 0, 0)
        .unwrap()
        .and_utc();
    *mock_state.sub_response.lock().await = (
        StatusCode::OK,
        json!({
            "plan_type": "pro",
            "active_until": new_sub_exp.to_rfc3339()
        }),
    );

    let (st, q_res) = h
        .req(
            Method::POST,
            &format!("/api/v1/admin/accounts/{oauth_id}/quota/refresh"),
            Some(&admin_tok),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK, "refresh_account_quota failed: {q_res}");

    let (db_creds_enc, db_extra, db_exp): (String, Value, Option<chrono::DateTime<Utc>>) =
        sqlx::query_as("SELECT credentials_encrypted, extra, expires_at FROM accounts WHERE id = $1")
            .bind(oauth_id)
            .fetch_one(&h.state.db)
            .await
            .unwrap();
    assert_eq!(
        db_creds_enc, rotated_enc,
        "P0-1: refresh_account_quota must NEVER overwrite credentials_encrypted"
    );
    let decrypted: Value =
        serde_json::from_str(&decrypt_secret(h.state.aes_key_ref(), &db_creds_enc).unwrap())
            .unwrap();
    assert_eq!(decrypted["refresh_token"], "rt-rotated-concurrently");
    assert_eq!(db_extra["plan_type"], "pro");
    assert!(db_extra["subscription_expires_at"].is_string());
    assert_eq!(db_exp, Some(new_sub_exp));
    assert_eq!(
        h.state.snapshots.load().by_id.get(&oauth_id).unwrap().plan_type(),
        Some("pro"),
        "extra.plan_type must override stale credentials.plan_type"
    );

    // -------------------------------------------------------------------------
    // 3. P1-1 / P1-2 / P2-5: Pub/Sub broadcasts, EWMA 403/timeout sliding window
    //    exposure & reset on update_account / consume_reset_credit / delete_account,
    //    plus proxy h1_fallback_remaining_secs & ProxyEvict broadcast.
    // -------------------------------------------------------------------------
    let redis_client = redis::Client::open(h.cfg.redis_url.as_str()).unwrap();
    let mut pubsub = redis_client.get_async_pubsub().await.unwrap();
    pubsub.subscribe(INVALIDATE_CHANNEL).await.unwrap();
    let mut ps_stream = pubsub.into_on_message();

    async fn expect_pubsub_event(
        stream: &mut (impl futures_util::Stream<Item = redis::Msg> + Unpin),
        expected_kind: &str,
        id_field: Option<(&str, i64)>,
    ) {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
        let mut seen = Vec::new();
        loop {
            let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
            assert!(
                !rem.is_zero(),
                "timed out waiting for PubSub kind={expected_kind} id={id_field:?}; seen={seen:?}"
            );
            let msg = tokio::time::timeout(rem, stream.next())
                .await
                .expect("pubsub timeout")
                .expect("pubsub closed");
            let payload: String = msg.get_payload().unwrap();
            let v: Value = serde_json::from_str(&payload).unwrap_or(json!({}));
            let ev = v.get("event").unwrap_or(&v);
            seen.push(payload.clone());
            if ev.get("kind").and_then(|k| k.as_str()) == Some(expected_kind) {
                if let Some((f, expected_id)) = id_field {
                    if ev.get(f).and_then(|x| x.as_i64()) == Some(expected_id) {
                        return;
                    }
                } else {
                    return;
                }
            }
        }
    }

    // Seed sliding-window 403s, stream timeouts, and overload streak
    h.state.ewma.record_forbidden_403(oauth_id);
    h.state.ewma.record_forbidden_403(oauth_id);
    h.state.ewma.record_stream_timeout(oauth_id);
    h.state.ewma.record_stream_timeout(oauth_id);
    h.state.ewma.record_overload(oauth_id);

    // Also verify `overload_until` & `temp_unschedulable_until` future vs expired filtering
    let future_ts = Utc::now() + Duration::minutes(10);
    let past_ts = Utc::now() - Duration::minutes(10);
    sqlx::query(
        "UPDATE accounts SET status = 'error', overload_until = $2, temp_unschedulable_until = $2 WHERE id = $1",
    )
    .bind(oauth_id)
    .bind(future_ts)
    .execute(&h.state.db)
    .await
    .unwrap();
    let (st, acc_b_r) = h
        .req(
            Method::POST,
            "/api/v1/admin/accounts",
            Some(&admin_tok),
            Some(json!({
                "name": "Wave2BExpiredCooldownAcc",
                "auth_type": "apikey",
                "credentials": { "api_key": "sk-wave2b-exp" },
                "group_ids": [1]
            })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let exp_acc_id = acc_b_r["id"].as_i64().unwrap();
    sqlx::query(
        "UPDATE accounts SET overload_until = $2, temp_unschedulable_until = $2 WHERE id = $1",
    )
    .bind(exp_acc_id)
    .bind(past_ts)
    .execute(&h.state.db)
    .await
    .unwrap();
    h.state.reload_scheduler_snapshot().await;

    let (st, list_obs) = h
        .req(Method::GET, "/api/v1/admin/accounts", Some(&admin_tok), None)
        .await;
    assert_eq!(st, StatusCode::OK);
    let arr = list_obs["accounts"].as_array().unwrap();
    let dto_a = arr.iter().find(|a| a["id"] == oauth_id).unwrap();
    assert_eq!(dto_a["plan_type"], "pro");
    assert_eq!(dto_a["health_metrics"]["forbidden_403_3h"], 2);
    assert_eq!(dto_a["health_metrics"]["stream_timeout_10m"], 2);
    assert!(
        dto_a["overload_until"].is_string(),
        "future overload_until must be exposed"
    );
    assert!(
        dto_a["temp_unschedulable_until"].is_string(),
        "future temp_unschedulable_until must be exposed"
    );
    let dto_b = arr.iter().find(|a| a["id"] == exp_acc_id).unwrap();
    assert!(
        dto_b["overload_until"].is_null(),
        "expired overload_until must be filtered as null"
    );
    assert!(
        dto_b["temp_unschedulable_until"].is_null(),
        "expired temp_unschedulable_until must be filtered as null"
    );

    // Recover account from `error` -> `active` via `update_account` -> clears 403/timeout/overload EWMA & broadcasts EwmaReset + Scheduler
    let (st, upd_r) = h
        .req(
            Method::PUT,
            &format!("/api/v1/admin/accounts/{oauth_id}"),
            Some(&admin_tok),
            Some(json!({ "status": "active" })),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "update_account failed: {upd_r}");
    expect_pubsub_event(&mut ps_stream, "ewma_reset", Some(("account_id", oauth_id))).await;
    expect_pubsub_event(&mut ps_stream, "scheduler", None).await;
    let health_after_upd = h.state.ewma.get(oauth_id);
    assert_eq!(health_after_upd.forbidden_403_3h, 0);
    assert_eq!(health_after_upd.stream_timeout_10m, 0);
    assert_eq!(health_after_upd.overload_streak, 0);

    // Immediate `list_accounts` sees active status and cleared sliding windows without manual reload
    let (st, list_after_upd) = h
        .req(Method::GET, "/api/v1/admin/accounts", Some(&admin_tok), None)
        .await;
    assert_eq!(st, StatusCode::OK);
    let dto_a_upd = list_after_upd["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["id"] == oauth_id)
        .unwrap();
    assert_eq!(dto_a_upd["status"], "active");
    assert_eq!(dto_a_upd["health_metrics"]["forbidden_403_3h"], 0);
    assert_eq!(dto_a_upd["health_metrics"]["stream_timeout_10m"], 0);

    // Also verify `schedulable = true` and `fingerprint_changed` reset EWMA & broadcast EwmaReset
    h.state.ewma.record_forbidden_403(oauth_id);
    let (st, _) = h
        .req(
            Method::PUT,
            &format!("/api/v1/admin/accounts/{oauth_id}"),
            Some(&admin_tok),
            Some(json!({ "schedulable": true })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    expect_pubsub_event(&mut ps_stream, "ewma_reset", Some(("account_id", oauth_id))).await;
    assert_eq!(h.state.ewma.get(oauth_id).forbidden_403_3h, 0);

    h.state.ewma.record_stream_timeout(oauth_id);
    let (st, _) = h
        .req(
            Method::PUT,
            &format!("/api/v1/admin/accounts/{oauth_id}"),
            Some(&admin_tok),
            Some(json!({ "codex_fingerprint_mode": "session" })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    expect_pubsub_event(&mut ps_stream, "ewma_reset", Some(("account_id", oauth_id))).await;
    assert_eq!(h.state.ewma.get(oauth_id).stream_timeout_10m, 0);

    // Consume reset credit with degraded follow-up `/wham/usage` (500):
    // must clear stale `codex_5h_reset_at` & `codex_7d_reset_at` to null AND reset EWMA + broadcast EwmaReset.
    h.state.ewma.record_overload(oauth_id);
    h.state.ewma.record_overload(oauth_id);
    {
        let exp_soon = (Utc::now() + Duration::days(3)).to_rfc3339();
        let mut rq = mock_state.reset_query_queue.lock().await;
        rq.push_back((
            StatusCode::OK,
            json!({
                "available_count": 1,
                "credits": [{ "credit_id": "rc_deg_1", "status": "available", "expires_at": exp_soon }]
            }),
        ));
        rq.push_back((StatusCode::INTERNAL_SERVER_ERROR, json!({"error": "transient"})));
    }
    mock_state
        .reset_consume_queue
        .lock()
        .await
        .push_back((StatusCode::OK, json!({"code": "reset", "windows_reset": 2})));
    mock_state
        .usage_queue
        .lock()
        .await
        .push_back((StatusCode::INTERNAL_SERVER_ERROR, json!({"error": "transient"})));

    let (st, cons_r) = h
        .req(
            Method::POST,
            &format!("/api/v1/admin/accounts/{oauth_id}/reset-credits/consume"),
            Some(&admin_tok),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK, "consume_account_reset_credit failed: {cons_r}");
    expect_pubsub_event(&mut ps_stream, "ewma_reset", Some(("account_id", oauth_id))).await;
    assert_eq!(h.state.ewma.get(oauth_id).overload_streak, 0);
    let (st, list_after_cons) = h
        .req(Method::GET, "/api/v1/admin/accounts", Some(&admin_tok), None)
        .await;
    assert_eq!(st, StatusCode::OK);
    let dto_after_cons = list_after_cons["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["id"] == oauth_id)
        .unwrap();
    assert!(
        dto_after_cons["codex_5h_reset_at"].is_null(),
        "P2-5: degraded reset-credit consume must clear stale codex_5h_reset_at"
    );
    assert!(
        dto_after_cons["codex_7d_reset_at"].is_null(),
        "P2-5: degraded reset-credit consume must clear stale codex_7d_reset_at"
    );

    // -------------------------------------------------------------------------
    // 4. Proxy `h1_fallback_remaining_secs` + `ProxyEvict` cluster broadcast
    // -------------------------------------------------------------------------
    let (st, px_r) = h
        .req(
            Method::POST,
            "/api/v1/admin/proxies",
            Some(&admin_tok),
            Some(json!({
                "name": "Wave2BH2Proxy",
                "protocol": "http",
                "host": "93.184.216.34",
                "port": 8080
            })),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "create_proxy failed: {px_r}");
    let proxy_id = px_r["id"].as_i64().unwrap();

    let (st, px_list1) = h
        .req(Method::GET, "/api/v1/admin/proxies", Some(&admin_tok), None)
        .await;
    assert_eq!(st, StatusCode::OK);
    let px1 = px_list1["proxies"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == proxy_id)
        .unwrap();
    assert!(px1["h1_fallback_remaining_secs"].is_null());

    // Trigger H2->H1 fallback on this proxy
    let h2_cfg = apicloud_core::config::TransportCooldownSettings {
        h2_fallback_error_threshold: 1,
        h2_fallback_window_seconds: 60,
        h2_fallback_ttl_seconds: 120,
        ..Default::default()
    };
    h.state.http_pool.record_proxy_h2_error(proxy_id, &h2_cfg);
    let (st, px_list2) = h
        .req(Method::GET, "/api/v1/admin/proxies", Some(&admin_tok), None)
        .await;
    assert_eq!(st, StatusCode::OK);
    let px2 = px_list2["proxies"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == proxy_id)
        .unwrap();
    let rem_secs = px2["h1_fallback_remaining_secs"].as_u64().unwrap_or(0);
    assert!(
        rem_secs > 0 && rem_secs <= 120,
        "expected positive h1_fallback_remaining_secs <= 120, got {px2}"
    );

    // Updating proxy clears local H1 fallback and broadcasts ProxyEvict
    let (st, _) = h
        .req(
            Method::PUT,
            &format!("/api/v1/admin/proxies/{proxy_id}"),
            Some(&admin_tok),
            Some(json!({ "name": "Wave2BH2ProxyUpd" })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    expect_pubsub_event(&mut ps_stream, "proxy_evict", Some(("proxy_id", proxy_id))).await;
    let (st, px_list3) = h
        .req(Method::GET, "/api/v1/admin/proxies", Some(&admin_tok), None)
        .await;
    assert_eq!(st, StatusCode::OK);
    let px3 = px_list3["proxies"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == proxy_id)
        .unwrap();
    assert!(px3["h1_fallback_remaining_secs"].is_null());

    // Deleting proxy broadcasts ProxyEvict
    let (st, _) = h
        .req(
            Method::DELETE,
            &format!("/api/v1/admin/proxies/{proxy_id}"),
            Some(&admin_tok),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    expect_pubsub_event(&mut ps_stream, "proxy_evict", Some(("proxy_id", proxy_id))).await;

    // -------------------------------------------------------------------------
    // 5. P1-7: `list_accounts` skips 90d scan by default, supports `?include_local_90d=true`
    // -------------------------------------------------------------------------
    let (st, key_r) = h
        .req(
            Method::POST,
            "/api/v1/me/keys",
            Some(&admin_tok),
            Some(json!({ "name": "Wave2BUsageKey" })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let key_id = key_r["id"].as_i64().unwrap();
    sqlx::query(
        r#"
        INSERT INTO usage_logs (
            request_id, user_id, api_key_id, account_id, group_id,
            model, requested_model, upstream_model, inbound_endpoint, upstream_endpoint,
            stream, input_tokens, output_tokens, cache_read_tokens,
            total_cost, actual_cost, account_cost, duration_ms, first_token_ms, created_at
        ) VALUES (
            'req_wave2b_45d', $1, $2, $3, 1,
            'gpt-5.4', 'gpt-5.4', 'gpt-5.4', '/v1/responses', '/v1/responses',
            TRUE, 200, 100, 50, 0.02, 0.02, 0.02, 120, 40, $4
        )
        "#,
    )
    .bind(admin_id)
    .bind(key_id)
    .bind(exp_acc_id)
    .bind(Utc::now() - Duration::days(45))
    .execute(&h.state.db)
    .await
    .unwrap();
    h.state.account_usage_l1.invalidate_all();

    let (st, list_default) = h
        .req(Method::GET, "/api/v1/admin/accounts", Some(&admin_tok), None)
        .await;
    assert_eq!(st, StatusCode::OK);
    let acc_default = list_default["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["id"] == exp_acc_id)
        .unwrap();
    assert_eq!(
        acc_default["local_usage"]["requests"], 0,
        "default list_accounts must skip 90d scan"
    );
    assert_eq!(acc_default["window_7d_usage"]["requests"], 0);

    let (st, list_90d) = h
        .req(
            Method::GET,
            "/api/v1/admin/accounts?include_local_90d=true",
            Some(&admin_tok),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let acc_90d = list_90d["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["id"] == exp_acc_id)
        .unwrap();
    assert_eq!(
        acc_90d["local_usage"]["requests"], 1,
        "include_local_90d=true must include 45d historical usage"
    );
    assert_eq!(acc_90d["window_7d_usage"]["requests"], 0);

    // -------------------------------------------------------------------------
    // 6. P1-2: `list_admin_errors`, `list_member_errors` & `team_error_logs` enriched diagnostics & filters
    // -------------------------------------------------------------------------
    let diag_tid: i64 = sqlx::query_scalar(
        "INSERT INTO teams (name, slug, description, join_policy) VALUES ('DiagTeam', 'diag-team', 'd', 'open') RETURNING id",
    )
    .fetch_one(&h.state.db)
    .await
    .unwrap();
    let diag_gid: i64 = sqlx::query_scalar("SELECT group_id FROM api_keys WHERE id = $1")
        .bind(key_id)
        .fetch_one(&h.state.db)
        .await
        .unwrap();
    sqlx::query(
        r#"
        INSERT INTO ops_error_logs (
            request_id, user_id, team_id, api_key_id, group_id, account_id, model, endpoint,
            status_code, upstream_status_code, error_phase, error_category,
            user_safe_category, user_safe_message, internal_message, duration_ms,
            client_ip, user_agent, cf_ray, count_in_sla
        ) VALUES
        ('err_w2b_shed', $1, $4, $2, $5, $3, 'gpt-5.4', '/v1/responses', 503, 503, 'upstream', 'capacity_shed', 'upstream', 'busy', 'shed_raw_marker', 200, '203.0.113.10', 'codex_cli_rs/0.180.0', 'ray-w2b-1', FALSE),
        ('err_w2b_timeout', $1, $4, $2, $5, $3, 'gpt-5.4', '/v1/responses', 504, 200, 'upstream', 'timeout', 'upstream', 'timeout', 'timeout_raw_marker', 45000, '203.0.113.11', 'codex_cli_rs/0.180.0', 'ray-w2b-2', TRUE),
        ('err_w2b_client', $1, $4, $2, $5, NULL, 'gpt-5.4', '/v1/responses', 429, NULL, 'client', 'rate_or_capacity', 'rate_limit', 'limited', 'limited_raw_marker', 10, '203.0.113.12', 'OpenAI/Python 1.99.0', NULL, TRUE)
        "#,
    )
    .bind(admin_id)
    .bind(key_id)
    .bind(oauth_id)
    .bind(diag_tid)
    .bind(diag_gid)
    .execute(&h.state.db)
    .await
    .unwrap();

    let (st, e_nonsla) = h
        .req(
            Method::GET,
            "/api/v1/admin/errors?count_in_sla=false",
            Some(&admin_tok),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK, "count_in_sla=false failed: {e_nonsla}");
    assert_eq!(e_nonsla["total"], 1);
    assert_eq!(e_nonsla["items"][0]["error_category"], "capacity_shed");
    assert_eq!(e_nonsla["items"][0]["count_in_sla"], false);
    assert_eq!(e_nonsla["items"][0]["team_name"], "DiagTeam");
    assert!(e_nonsla["items"][0]["api_key_name"].as_str().is_some());
    assert!(e_nonsla["items"][0]["group_name"].as_str().is_some());
    assert!(e_nonsla["items"][0]["username"].as_str().is_some());
    assert!(e_nonsla["items"][0]["user_email"].as_str().is_some());
    assert_eq!(e_nonsla["items"][0]["user_agent"], "codex_cli_rs/0.180.0");
    assert_eq!(e_nonsla["items"][0]["category"], "upstream");

    // Admin universal diagnostic search (`q`) + `request_id` filter (both ranged & range=all)
    let (st, e_q_ray) = h
        .req(
            Method::GET,
            "/api/v1/admin/errors?q=ray-w2b-2",
            Some(&admin_tok),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(e_q_ray["total"], 1);
    assert_eq!(e_q_ray["items"][0]["request_id"], "err_w2b_timeout");

    let (st, e_q_all) = h
        .req(
            Method::GET,
            "/api/v1/admin/errors?range=all&q=shed_raw_marker",
            Some(&admin_tok),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(e_q_all["total"], 1);
    assert_eq!(e_q_all["items"][0]["request_id"], "err_w2b_shed");

    let (st, e_req_id) = h
        .req(
            Method::GET,
            "/api/v1/admin/errors?request_id=err_w2b_client",
            Some(&admin_tok),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(e_req_id["total"], 1);
    assert_eq!(e_req_id["items"][0]["status_code"], 429);

    // Member & Team enriched safe diagnostics + status_code / error_category / request_id filters
    let (st, me_diag) = h
        .req(
            Method::GET,
            "/api/v1/me/errors?status_code=504&error_category=timeout&request_id=err_w2b_timeout",
            Some(&admin_tok),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK, "me/errors filter failed: {me_diag}");
    assert_eq!(me_diag["total"], 1);
    let me_item = &me_diag["items"][0];
    assert_eq!(me_item["error_phase"], "upstream");
    assert_eq!(me_item["error_category"], "timeout");
    assert_eq!(me_item["user_agent"], "codex_cli_rs/0.180.0");
    assert_eq!(me_item["client_ip"], "203.0.113.11");
    assert!(me_item["api_key_name"].as_str().is_some());
    assert!(me_item["group_name"].as_str().is_some());
    // Strict member isolation: NEVER leak upstream account, proxy, internal message, or cf_ray
    assert!(me_item.get("account_id").is_none());
    assert!(me_item.get("account_name").is_none());
    assert!(me_item.get("proxy_name").is_none());
    assert!(me_item.get("internal_message").is_none());
    assert!(me_item.get("cf_ray").is_none());

    let (st, team_diag) = h
        .req(
            Method::GET,
            &format!("/api/v1/team/{diag_tid}/errors?range=all&status_code=429&error_category=rate_or_capacity&request_id=err_w2b_client"),
            Some(&admin_tok),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK, "team/errors filter failed: {team_diag}");
    assert_eq!(team_diag["total"], 1);
    let team_item = &team_diag["items"][0];
    assert_eq!(team_item["error_phase"], "client");
    assert_eq!(team_item["error_category"], "rate_or_capacity");
    assert_eq!(team_item["user_agent"], "OpenAI/Python 1.99.0");
    assert!(team_item["username"].as_str().is_some());
    assert!(team_item["api_key_name"].as_str().is_some());
    assert!(team_item["group_name"].as_str().is_some());
    // Strict TL isolation: NEVER leak upstream account/proxy/internal/cf_ray/client_ip
    assert!(team_item.get("account_id").is_none());
    assert!(team_item.get("internal_message").is_none());
    assert!(team_item.get("cf_ray").is_none());
    assert!(team_item.get("client_ip").is_none());

    let (st, e_sla) = h
        .req(
            Method::GET,
            "/api/v1/admin/errors?count_in_sla=true",
            Some(&admin_tok),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(e_sla["total"], 2);

    let (st, e_cat) = h
        .req(
            Method::GET,
            "/api/v1/admin/errors?has_account=true&count_in_sla=true&error_category=timeout",
            Some(&admin_tok),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(e_cat["total"], 1);
    assert_eq!(e_cat["items"][0]["request_id"], "err_w2b_timeout");

    // Exercise `range=all` and joined count branches (`account_q`) with new filters
    let (st, e_all) = h
        .req(
            Method::GET,
            "/api/v1/admin/errors?range=all&count_in_sla=false&error_category=capacity_shed",
            Some(&admin_tok),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(e_all["total"], 1);

    let (st, e_join_ranged) = h
        .req(
            Method::GET,
            "/api/v1/admin/errors?account_q=Wave2BOAuthAcc&count_in_sla=false&error_category=capacity_shed",
            Some(&admin_tok),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(e_join_ranged["total"], 1);

    let (st, e_join_all) = h
        .req(
            Method::GET,
            "/api/v1/admin/errors?range=all&account_q=Wave2BOAuthAcc&count_in_sla=true&error_category=timeout",
            Some(&admin_tok),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(e_join_all["total"], 1);

    // -------------------------------------------------------------------------
    // 7. `delete_account` broadcasts `EwmaReset` and synchronously updates snapshot
    // -------------------------------------------------------------------------
    let (st, _) = h
        .req(
            Method::DELETE,
            &format!("/api/v1/admin/accounts/{exp_acc_id}"),
            Some(&admin_tok),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    expect_pubsub_event(&mut ps_stream, "ewma_reset", Some(("account_id", exp_acc_id))).await;
    assert!(
        !h.state.snapshots.load().by_id.contains_key(&exp_acc_id),
        "delete_account must synchronously remove account from local snapshot"
    );

    // -------------------------------------------------------------------------
    // 8. P1-7 negative cache guard: DB error during 7d usage aggregation must NOT
    //    insert zero/partial data into `account_usage_l1`.
    // -------------------------------------------------------------------------
    h.state.account_usage_l1.invalidate_all();
    h.state.db.close().await;
    let (st, list_degraded) = h
        .req(Method::GET, "/api/v1/admin/accounts", Some(&admin_tok), None)
        .await;
    assert_eq!(st, StatusCode::OK, "degraded list_accounts should still succeed");
    assert!(list_degraded["accounts"].is_array());
    assert!(
        h.state.account_usage_l1.get(&()).is_none(),
        "P1-7: DB error must never populate account_usage_l1 negative cache"
    );

    mock_srv.abort();
}
