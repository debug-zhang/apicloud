use apicloud_core::config::{BootstrapConfig, EmailVerificationMode};
use apicloud_core::crypto::{derive_hmac_subkey, encrypt_secret, hmac_sha256};
use apicloud_core::domain::{OpsErrorLogEvent, ProxySnapshot, UsageSettlementEvent};
use apicloud_openai::fingerprint::{
    CODEX_FINGERPRINT_SEED_KEY, resolve_codex_fingerprint_ids, validate_canonical_uuid,
};
use apicloud_redis::lua::{QuotaHydration, api_key_quota_key, hydrate_quota_cache, user_quota_key};
use apicloud_redis::state::{
    acquire_oauth_refresh_lock, consume_oauth_pkce_state, peek_oauth_pkce_state,
    release_oauth_refresh_lock,
};
use apicloud_scheduler::snapshot::SchedulerPoolSnapshot;
use apicloud_server::state::{OAuthRefreshOutcome, TestUpstreamOverrides};
use apicloud_server::{bootstrap_initial_admin_and_group, build_router, init_app_state};
use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use axum::routing::{any, get, post};
use chrono::{Duration, Utc};
use rust_decimal::Decimal;
use serde_json::{Value, json};
use sqlx::{Connection, PgConnection};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, MutexGuard, Notify};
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
        jwt_secret: "ctl-admin-jwt-secret-0123456789abcdef0123456789abcdef".into(),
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

struct AdminHarness {
    _proc_guard: MutexGuard<'static, ()>,
    _pg_lock_conn: PgConnection,
    cfg: Arc<BootstrapConfig>,
    state: apicloud_server::state::AppState,
    app: Router,
}

impl AdminHarness {
    async fn new() -> Self {
        let proc_guard = PROCESS_TEST_LOCK.lock().await;
        let cfg = Arc::new(make_test_config());
        let mut lock_conn = PgConnection::connect(&cfg.database_url)
            .await
            .expect("connect PG advisory lock session");
        sqlx::query("SELECT pg_advisory_lock($1)")
            .bind(CTL_ADVISORY_LOCK_KEY)
            .execute(&mut lock_conn)
            .await
            .expect("acquire PG advisory lock");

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
        let mut builder = Request::builder().method(method).uri(uri);
        if let Some(tok) = bearer {
            builder = builder.header(header::AUTHORIZATION, format!("Bearer {tok}"));
        }
        let req = if let Some(b) = body {
            builder
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(b.to_string()))
                .unwrap()
        } else {
            builder.body(Body::empty()).unwrap()
        };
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

    async fn register_member(&self, email: &str, password: &str) -> (String, i64) {
        let lower = email.to_ascii_lowercase();
        let code = "112233";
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

        // Bypass IP rate limit on register by varying peer or simply calling register (<5 per test)
        let (st, v) = self
            .req(
                Method::POST,
                "/api/v1/auth/register",
                None,
                Some(json!({
                    "email": lower,
                    "password": password,
                    "verification_code": code,
                })),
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
async fn test_admin_teams_users_quotas_in_place_redis_and_keys_lifecycle() {
    let h = AdminHarness::new().await;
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

    // 1. Create Team validation boundaries
    let (st, v) = h
        .req(Method::POST, "/api/v1/admin/teams", Some(&admin_tok), Some(json!({ "name": "   " })))
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"]["code"], "INVALID_TEAM_NAME");

    let (st, v) = h
        .req(
            Method::POST,
            "/api/v1/admin/teams",
            Some(&admin_tok),
            Some(json!({ "name": "BadPolicy", "join_policy": "magic" })),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"]["code"], "INVALID_JOIN_POLICY");

    let (st, v) = h
        .req(
            Method::POST,
            "/api/v1/admin/teams",
            Some(&admin_tok),
            Some(json!({ "name": "NoCode", "join_policy": "join_code" })),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"]["code"], "JOIN_CODE_REQUIRED");

    let (st, v) = h
        .req(
            Method::POST,
            "/api/v1/admin/teams",
            Some(&admin_tok),
            Some(json!({ "name": "ShortCode", "join_policy": "join_code", "join_code": "123" })),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"]["code"], "INVALID_JOIN_CODE");

    let (st, v) = h
        .req(
            Method::POST,
            "/api/v1/admin/teams",
            Some(&admin_tok),
            Some(json!({ "name": "BadRpm", "default_rpm_limit": 0 })),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"]["code"], "INVALID_RPM_LIMIT");

    let (st, v) = h
        .req(
            Method::POST,
            "/api/v1/admin/teams",
            Some(&admin_tok),
            Some(json!({ "name": "BadGroup", "default_group_id": 9999 })),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"]["code"], "GROUP_NOT_FOUND");

    let (st, v) = h
        .req(
            Method::POST,
            "/api/v1/admin/teams",
            Some(&admin_tok),
            Some(json!({ "name": "NegId", "group_ids": [0, -1] })),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"]["code"], "INVALID_ID_LIST");

    // Tri-state default_quota_7d: omitted => $0; explicit null => unlimited (R2-024)
    let (st, t_zero) = h
        .req(
            Method::POST,
            "/api/v1/admin/teams",
            Some(&admin_tok),
            Some(json!({
                "name": "TeamZeroDefault",
                "slug": "team-zero",
                "join_policy": "approval",
                "default_group_id": 1
            })),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "create team failed: {t_zero}");
    let t_zero_id = t_zero["id"].as_i64().unwrap();

    // Duplicate team name -> 409 TEAM_ALREADY_EXISTS
    let (st, v) = h
        .req(
            Method::POST,
            "/api/v1/admin/teams",
            Some(&admin_tok),
            Some(json!({ "name": "TeamZeroDefault" })),
        )
        .await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(v["error"]["code"], "TEAM_ALREADY_EXISTS");

    let (st, t_unlim) = h
        .req(
            Method::POST,
            "/api/v1/admin/teams",
            Some(&admin_tok),
            Some(json!({
                "name": "TeamUnlimited",
                "join_policy": "join_code",
                "join_code": "SECRET99",
                "default_quota_7d": null,
                "default_quota_1d": "15.00",
                "default_concurrency": 12,
                "default_rpm_limit": 60,
                "default_group_id": 1
            })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let t_unlim_id = t_unlim["id"].as_i64().unwrap();

    let (st, teams_list) = h.req(Method::GET, "/api/v1/admin/teams", Some(&admin_tok), None).await;
    assert_eq!(st, StatusCode::OK);
    let arr = teams_list["teams"].as_array().unwrap();
    let tz = arr.iter().find(|t| t["id"] == t_zero_id).unwrap();
    assert_eq!(
        tz["default_quota_7d"]
            .as_str()
            .and_then(|s| s.parse::<Decimal>().ok()),
        Some(Decimal::ZERO)
    );
    let tu = arr.iter().find(|t| t["id"] == t_unlim_id).unwrap();
    assert!(tu["default_quota_7d"].is_null());
    assert_eq!(tu["has_join_code"], true);

    // 2. Register 2 members: M1 applies to TeamZeroDefault (approval), M2 joins TeamUnlimited (join_code)
    let default_pw = fixture_pw();
    let (m1_tok, m1_id) = h.register_member("m1@example.com", &default_pw).await;
    let (m2_tok, m2_id) = h.register_member("m2@example.com", &default_pw).await;

    let (st, _) = h
        .req(
            Method::POST,
            "/api/v1/me/join-team",
            Some(&m1_tok),
            Some(json!({ "team_id": t_zero_id })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = h
        .req(
            Method::POST,
            "/api/v1/me/join-team",
            Some(&m2_tok),
            Some(json!({ "team_id": t_unlim_id, "join_code": "SECRET99" })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    // Setting role on pending member -> 404; invalid team_role -> 400
    let (st, _) = h
        .req(
            Method::PUT,
            &format!("/api/v1/admin/teams/{t_zero_id}/members/{m1_id}/role"),
            Some(&admin_tok),
            Some(json!({ "team_role": "owner" })),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    let (st, _) = h
        .req(
            Method::PUT,
            &format!("/api/v1/admin/teams/{t_zero_id}/members/{m1_id}/role"),
            Some(&admin_tok),
            Some(json!({ "team_role": "tl" })),
        )
        .await;
    assert_eq!(st, StatusCode::NOT_FOUND);

    // Approve M1 into disabled team -> 409 TEAM_DISABLED (R2-251)
    let (st, _) = h
        .req(
            Method::PUT,
            &format!("/api/v1/admin/teams/{t_zero_id}"),
            Some(&admin_tok),
            Some(json!({ "status": "disabled" })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, v) = h
        .req(
            Method::POST,
            &format!("/api/v1/admin/teams/{t_zero_id}/members/{m1_id}/approve"),
            Some(&admin_tok),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(v["error"]["code"], "TEAM_DISABLED");

    // Re-enable team and approve M1; duplicate approve -> 404 MEMBER_NOT_FOUND (R2-025)
    let (st, _) = h
        .req(
            Method::PUT,
            &format!("/api/v1/admin/teams/{t_zero_id}"),
            Some(&admin_tok),
            Some(json!({ "status": "active", "default_quota_7d": "20.00" })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, v) = h
        .req(
            Method::POST,
            &format!("/api/v1/admin/teams/{t_zero_id}/members/{m1_id}/approve"),
            Some(&admin_tok),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(v["approved"], true);

    let (st, _) = h
        .req(
            Method::POST,
            &format!("/api/v1/admin/teams/{t_zero_id}/members/{m1_id}/approve"),
            Some(&admin_tok),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::NOT_FOUND);

    // Now set M1 role -> tl -> member
    let (st, _) = h
        .req(
            Method::PUT,
            &format!("/api/v1/admin/teams/{t_zero_id}/members/{m1_id}/role"),
            Some(&admin_tok),
            Some(json!({ "team_role": "tl" })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    // 3. In-place Redis Hash quota update verification (NEVER DEL losing accumulated usage!)
    let uq_key = user_quota_key(m2_id);
    let now_s = Utc::now().timestamp();
    hydrate_quota_cache(
        &h.state.redis,
        &uq_key,
        &QuotaHydration {
            limit_5h: -1,
            limit_1d: 1_500_000_000,
            limit_7d: -1,
            limit_total: -1,
            usage_5h: 123_456,
            usage_1d: 555_000,
            usage_7d: 999_000,
            usage_total: 1_234_567,
            win_5h: now_s,
            win_1d: now_s,
            win_7d: now_s,
            reset_at: 0,
        },
        3600,
    )
    .await
    .unwrap();

    // Tri-state update_user_quota: update ONLY quota_limit_1d & notes; omitted quota_limit_7d stays intact
    let (st, _) = h
        .req(
            Method::PUT,
            &format!("/api/v1/admin/users/{m2_id}/quota"),
            Some(&admin_tok),
            Some(json!({
                "quota_limit_1d": "25.00",
                "quota_limit_5h": "5.00",
                "notes": "VIP tester"
            })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    // Verify Redis Hash was updated IN-PLACE with ZERO loss of usage_5h / usage_1d / usage_7d / usage_total!
    let mut conn = h.state.redis.manager();
    let hash_map: HashMap<String, i64> = redis::cmd("HGETALL")
        .arg(&uq_key)
        .query_async(&mut conn)
        .await
        .unwrap();
    assert_eq!(hash_map.get("limit_1d").copied(), Some(2_500_000_000));
    assert_eq!(hash_map.get("limit_5h").copied(), Some(500_000_000));
    assert_eq!(hash_map.get("limit_7d").copied(), Some(-1));
    assert_eq!(hash_map.get("usage_5h").copied(), Some(123_456));
    assert_eq!(hash_map.get("usage_1d").copied(), Some(555_000));
    assert_eq!(hash_map.get("usage_7d").copied(), Some(999_000));
    assert_eq!(hash_map.get("usage_total").copied(), Some(1_234_567));

    // Bulk team sync updates Redis in-place too!
    let (st, upd_team) = h
        .req(
            Method::PUT,
            &format!("/api/v1/admin/teams/{t_unlim_id}"),
            Some(&admin_tok),
            Some(json!({
                "default_quota_1d": "30.00",
                "default_quota_7d": "100.00",
                "sync_existing_members": true
            })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(upd_team["synced_member_count"], 1);
    let hash_after_sync: HashMap<String, i64> = redis::cmd("HGETALL")
        .arg(&uq_key)
        .query_async(&mut conn)
        .await
        .unwrap();
    assert_eq!(hash_after_sync.get("limit_1d").copied(), Some(3_000_000_000));
    assert_eq!(hash_after_sync.get("limit_7d").copied(), Some(10_000_000_000));
    assert_eq!(hash_after_sync.get("usage_1d").copied(), Some(555_000));

    // 4. Atomic quota reset with quota_reset_at ABA fence
    sqlx::query("UPDATE users SET usage_5h = 1.5, usage_1d = 2.5, usage_7d = 3.5 WHERE id = $1")
        .bind(m2_id)
        .execute(&h.state.db)
        .await
        .unwrap();
    let (st, v) = h
        .req(Method::POST, &format!("/api/v1/admin/users/{m2_id}/reset-quota"), Some(&admin_tok), None)
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(v["reset"], true);
    let reset_row: (Decimal, Decimal, Decimal, chrono::DateTime<Utc>) = sqlx::query_as(
        "SELECT usage_5h, usage_1d, usage_7d, quota_reset_at FROM users WHERE id = $1",
    )
    .bind(m2_id)
    .fetch_one(&h.state.db)
    .await
    .unwrap();
    assert_eq!(reset_row.0, Decimal::ZERO);
    assert_eq!(reset_row.1, Decimal::ZERO);
    assert_eq!(reset_row.2, Decimal::ZERO);
    assert!(reset_row.3 > Utc::now() - Duration::minutes(1));
    let exists_in_redis: i64 = redis::cmd("EXISTS").arg(&uq_key).query_async(&mut conn).await.unwrap();
    assert_eq!(exists_in_redis, 0);

    // 404 on missing user / invalid update_user_quota args
    let (st, _) = h
        .req(Method::POST, "/api/v1/admin/users/999999/reset-quota", Some(&admin_tok), None)
        .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    let (st, _) = h
        .req(
            Method::PUT,
            &format!("/api/v1/admin/users/{m2_id}/quota"),
            Some(&admin_tok),
            Some(json!({ "status": "bogus" })),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    // 5. Admin API key governance: list_all_keys, admin_update_key_status, reset_key_quota, admin_delete_key
    let (st, k_res) = h
        .req(Method::POST, "/api/v1/me/keys", Some(&m2_tok), Some(json!({ "name": "M2Key" })))
        .await;
    assert_eq!(st, StatusCode::OK);
    let k_id = k_res["id"].as_i64().unwrap();

    let (st, keys_list) = h.req(Method::GET, "/api/v1/admin/keys", Some(&admin_tok), None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(keys_list["keys"].as_array().unwrap().len(), 1);
    assert!(keys_list["keys"][0]["masked_key"].as_str().unwrap().contains('…'));

    // Invalid key status -> 400
    let (st, _) = h
        .req(
            Method::PUT,
            &format!("/api/v1/admin/keys/{k_id}/status"),
            Some(&admin_tok),
            Some(json!({ "status": "paused" })),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    // Disable & re-enable key
    let (st, _) = h
        .req(
            Method::PUT,
            &format!("/api/v1/admin/keys/{k_id}/status"),
            Some(&admin_tok),
            Some(json!({ "status": "disabled" })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = h
        .req(
            Method::PUT,
            &format!("/api/v1/admin/keys/{k_id}/status"),
            Some(&admin_tok),
            Some(json!({ "status": "active" })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    // Reset key quota + verify Redis key deleted
    let kq_key = api_key_quota_key(k_id);
    hydrate_quota_cache(
        &h.state.redis,
        &kq_key,
        &QuotaHydration {
            limit_5h: -1,
            limit_1d: 100_000_000,
            limit_7d: -1,
            limit_total: -1,
            usage_5h: 0,
            usage_1d: 50_000,
            usage_7d: 0,
            usage_total: 50_000,
            win_5h: 0,
            win_1d: now_s,
            win_7d: 0,
            reset_at: 0,
        },
        3600,
    )
    .await
    .unwrap();
    let (st, _) = h
        .req(Method::POST, &format!("/api/v1/admin/keys/{k_id}/reset-quota"), Some(&admin_tok), None)
        .await;
    assert_eq!(st, StatusCode::OK);
    let k_exists: i64 = redis::cmd("EXISTS").arg(&kq_key).query_async(&mut conn).await.unwrap();
    assert_eq!(k_exists, 0);

    // Delete key via admin endpoint + 404 on repeat
    let (st, _) = h
        .req(Method::DELETE, &format!("/api/v1/admin/keys/{k_id}"), Some(&admin_tok), None)
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = h
        .req(Method::DELETE, &format!("/api/v1/admin/keys/{k_id}"), Some(&admin_tok), None)
        .await;
    assert_eq!(st, StatusCode::NOT_FOUND);

    // List users & soft-delete M1
    let (st, users_list) = h.req(Method::GET, "/api/v1/admin/users", Some(&admin_tok), None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(users_list["users"].as_array().unwrap().len(), 3);

    let (st, del_u) = h
        .req(Method::DELETE, &format!("/api/v1/admin/users/{m1_id}"), Some(&admin_tok), None)
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(del_u["deleted"], true);
    let (st, _) = h
        .req(Method::DELETE, &format!("/api/v1/admin/users/{m1_id}"), Some(&admin_tok), None)
        .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn test_admin_groups_proxies_ssrf_accounts_oauth_pkce_and_state_methods() {
    let h = AdminHarness::new().await;
    let (admin_tok, _) = h.admin_login().await;

    // -------------------------------------------------------------------------
    // 1. Groups CRUD, multiplier/switches/allowlist boundaries & simulator
    // -------------------------------------------------------------------------
    let (st, v) = h
        .req(
            Method::POST,
            "/api/v1/admin/groups",
            Some(&admin_tok),
            Some(json!({ "name": "BadMult", "rate_multiplier": "0.00001" })),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"]["code"], "INVALID_MULTIPLIER");

    let (st, v) = h
        .req(
            Method::POST,
            "/api/v1/admin/groups",
            Some(&admin_tok),
            Some(json!({ "name": "HugeMult", "rate_multiplier": "1000.1" })),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"]["code"], "INVALID_MULTIPLIER");

    let (st, v) = h
        .req(
            Method::POST,
            "/api/v1/admin/groups",
            Some(&admin_tok),
            Some(json!({ "name": "BadAllowlist", "model_allowlist": "not-an-object" })),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"]["code"], "INVALID_MODEL_ALLOWLIST");

    let (st, grp) = h
        .req(
            Method::POST,
            "/api/v1/admin/groups",
            Some(&admin_tok),
            Some(json!({
                "name": "ProPool",
                "description": "High tier pool",
                "rate_multiplier": "1.5000",
                "rpm_limit": 120,
                "long_context_pricing_enabled": false,
                "allow_image_generation": true,
                "allow_alpha_search": true,
                "require_oauth_only": true,
                "model_allowlist": {
                    "enabled": true,
                    "models": ["gpt-5.4", "gpt-5.4", " gpt-5.4-mini ", ""]
                }
            })),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "create_group failed: {grp}");
    let gid = grp["id"].as_i64().unwrap();

    // Duplicate group name -> 409
    let (st, v) = h
        .req(
            Method::POST,
            "/api/v1/admin/groups",
            Some(&admin_tok),
            Some(json!({ "name": "ProPool" })),
        )
        .await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(v["error"]["code"], "GROUP_ALREADY_EXISTS");

    let (st, gl) = h.req(Method::GET, "/api/v1/admin/groups", Some(&admin_tok), None).await;
    assert_eq!(st, StatusCode::OK);
    let pro = gl["groups"].as_array().unwrap().iter().find(|g| g["id"] == gid).unwrap();
    assert_eq!(pro["allow_image_generation"], true);
    assert_eq!(pro["allow_alpha_search"], true);
    assert!(
        pro.get("allow_messages_dispatch").is_none(),
        "BE-18: legacy allow_messages_dispatch must not be exposed on admin group responses"
    );
    assert_eq!(pro["require_oauth_only"], true);
    assert_eq!(pro["long_context_pricing_enabled"], false);
    assert_eq!(pro["model_allowlist"]["models"], json!(["gpt-5.4", "gpt-5.4-mini"]));

    // Update group with invalid rpm_limit=0 (R2-024) -> 400
    let (st, _) = h
        .req(
            Method::PUT,
            &format!("/api/v1/admin/groups/{gid}"),
            Some(&admin_tok),
            Some(json!({ "rpm_limit": 0 })),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    // Scheduler simulator: valid default, valid custom, invalid top_k, missing group
    let (st, sim) = h
        .req(
            Method::POST,
            "/api/v1/admin/scheduler/simulate",
            Some(&admin_tok),
            Some(json!({ "group_id": gid })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(sim["group_id"], gid);

    let (st, v) = h
        .req(
            Method::POST,
            "/api/v1/admin/scheduler/simulate",
            Some(&admin_tok),
            Some(json!({ "group_id": gid, "scheduler": { "lb_top_k": 9 } })),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"]["code"], "INVALID_SCHEDULER_TOP_K");

    let (st, _) = h
        .req(
            Method::POST,
            "/api/v1/admin/scheduler/simulate",
            Some(&admin_tok),
            Some(json!({ "group_id": 99999 })),
        )
        .await;
    assert_eq!(st, StatusCode::NOT_FOUND);

    // -------------------------------------------------------------------------
    // 2. Proxies CRUD + SSRF matrix (F-010/R2-007) + backup cycle (R2-195) + delete ref guard
    // -------------------------------------------------------------------------
    for ssrf_host in [
        "127.0.0.1",
        "10.0.0.1",
        "172.16.0.1",
        "192.168.1.1",
        "169.254.169.254",
        "0.1.2.3",
        "198.18.0.1",
        "240.0.0.1",
        "::1",
        "fc00::1",
        "fe80::1",
        "localhost",
    ] {
        let (st, v) = h
            .req(
                Method::POST,
                "/api/v1/admin/proxies",
                Some(&admin_tok),
                Some(json!({
                    "name": format!("SSRF-{ssrf_host}"),
                    "protocol": "http",
                    "host": ssrf_host,
                    "port": 8080
                })),
            )
            .await;
        assert_eq!(
            st,
            StatusCode::BAD_REQUEST,
            "SSRF host '{ssrf_host}' MUST be rejected, got {st}: {v}"
        );
    }

    // Protocol / port / fallback_mode boundaries
    let (st, v) = h
        .req(
            Method::POST,
            "/api/v1/admin/proxies",
            Some(&admin_tok),
            Some(json!({ "name": "BadProto", "protocol": "ftp", "host": "93.184.216.34", "port": 8080 })),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"]["code"], "INVALID_PROXY_PROTOCOL");

    let (st, v) = h
        .req(
            Method::POST,
            "/api/v1/admin/proxies",
            Some(&admin_tok),
            Some(json!({ "name": "BadPort", "protocol": "http", "host": "93.184.216.34", "port": 70000 })),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"]["code"], "INVALID_PROXY_PORT");

    let (st, v) = h
        .req(
            Method::POST,
            "/api/v1/admin/proxies",
            Some(&admin_tok),
            Some(json!({
                "name": "MissingBackup",
                "protocol": "http",
                "host": "93.184.216.34",
                "port": 8080,
                "fallback_mode": "proxy"
            })),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"]["code"], "BACKUP_PROXY_REQUIRED");

    // Create 2 valid public-IP proxies (no external network call on create)
    let p1_exp = (Utc::now() + chrono::Duration::days(12)).to_rfc3339();
    let (st, p1) = h
        .req(
            Method::POST,
            "/api/v1/admin/proxies",
            Some(&admin_tok),
            Some(json!({
                "name": "ProxyA",
                "protocol": "socks5h",
                "host": "93.184.216.34",
                "port": 1080,
                "username": "u1",
                "password": "secret-proxy-password",
                "max_accounts": 1,
                "expires_at": p1_exp,
                "expiry_warn_days": 14
            })),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "create proxy A failed: {p1}");
    let p1_id = p1["id"].as_i64().unwrap();

    let (st, plist_init) = h.req(Method::GET, "/api/v1/admin/proxies", Some(&admin_tok), None).await;
    assert_eq!(st, StatusCode::OK);
    let p1_init = plist_init["proxies"].as_array().unwrap().iter().find(|p| p["id"] == p1_id).unwrap();
    assert!(p1_init["expires_at"].is_string());
    assert_eq!(p1_init["expiry_warn_days"], 14);

    let (st, p2) = h
        .req(
            Method::POST,
            "/api/v1/admin/proxies",
            Some(&admin_tok),
            Some(json!({
                "name": "ProxyB",
                "protocol": "https",
                "host": "1.1.1.1",
                "port": 443,
                "fallback_mode": "proxy",
                "backup_proxy_id": p1_id,
                "expiry_warn_days": 0
            })),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "create proxy B failed: {p2}");
    let p2_id = p2["id"].as_i64().unwrap();

    // Verify create_proxy clamps expiry_warn_days into 1..=90 (0 -> 1, 999 -> 90)
    let (st, p_clamp_hi) = h
        .req(
            Method::POST,
            "/api/v1/admin/proxies",
            Some(&admin_tok),
            Some(json!({
                "name": "ProxyClampHi",
                "protocol": "http",
                "host": "8.8.4.4",
                "port": 8080,
                "expiry_warn_days": 999
            })),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "create proxy clamp hi failed: {p_clamp_hi}");
    let p_clamp_hi_id = p_clamp_hi["id"].as_i64().unwrap();
    let (st, plist_clamp) = h.req(Method::GET, "/api/v1/admin/proxies", Some(&admin_tok), None).await;
    assert_eq!(st, StatusCode::OK);
    let p2_row = plist_clamp["proxies"].as_array().unwrap().iter().find(|p| p["id"] == p2_id).unwrap();
    assert_eq!(p2_row["expiry_warn_days"], 1);
    let p_hi_row = plist_clamp["proxies"].as_array().unwrap().iter().find(|p| p["id"] == p_clamp_hi_id).unwrap();
    assert_eq!(p_hi_row["expiry_warn_days"], 90);
    let (st, _) = h
        .req(Method::DELETE, &format!("/api/v1/admin/proxies/{p_clamp_hi_id}"), Some(&admin_tok), None)
        .await;
    assert_eq!(st, StatusCode::OK);

    // Backup proxy cycle detection (self cycle & 2-node cycle A->B->A, R2-195)
    let (st, v) = h
        .req(
            Method::PUT,
            &format!("/api/v1/admin/proxies/{p1_id}"),
            Some(&admin_tok),
            Some(json!({ "fallback_mode": "proxy", "backup_proxy_id": p1_id })),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"]["code"], "BACKUP_PROXY_CYCLE");

    let (st, v) = h
        .req(
            Method::PUT,
            &format!("/api/v1/admin/proxies/{p1_id}"),
            Some(&admin_tok),
            Some(json!({ "fallback_mode": "proxy", "backup_proxy_id": p2_id })),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"]["code"], "BACKUP_PROXY_CYCLE");

    // Cannot delete ProxyA while ProxyB references it as backup
    let (st, v) = h
        .req(Method::DELETE, &format!("/api/v1/admin/proxies/{p1_id}"), Some(&admin_tok), None)
        .await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(v["error"]["code"], "PROXY_REFERENCED_AS_BACKUP");

    // Update ProxyB to clear backup reference, verify omit-preserves & clamp on ProxyA, then clear expires_at
    let (st, _) = h
        .req(
            Method::PUT,
            &format!("/api/v1/admin/proxies/{p2_id}"),
            Some(&admin_tok),
            Some(json!({ "fallback_mode": "none", "backup_proxy_id": null })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    // Omitting expires_at & expiry_warn_days preserves existing DB values
    let (st, _) = h
        .req(
            Method::PUT,
            &format!("/api/v1/admin/proxies/{p1_id}"),
            Some(&admin_tok),
            Some(json!({ "name": "ProxyA-Preserve" })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, plist_keep) = h.req(Method::GET, "/api/v1/admin/proxies", Some(&admin_tok), None).await;
    assert_eq!(st, StatusCode::OK);
    let p1_keep = plist_keep["proxies"].as_array().unwrap().iter().find(|p| p["id"] == p1_id).unwrap();
    assert_eq!(p1_keep["expires_at"], p1_init["expires_at"]);
    assert_eq!(p1_keep["expiry_warn_days"], 14);

    // update_proxy clamps out-of-range expiry_warn_days (-5 -> 1, 999 -> 90)
    for (raw_warn, expected_warn) in [(-5, 1), (999, 90)] {
        let (st, _) = h
            .req(
                Method::PUT,
                &format!("/api/v1/admin/proxies/{p1_id}"),
                Some(&admin_tok),
                Some(json!({ "expiry_warn_days": raw_warn })),
            )
            .await;
        assert_eq!(st, StatusCode::OK);
        let (st, plist_c) = h.req(Method::GET, "/api/v1/admin/proxies", Some(&admin_tok), None).await;
        assert_eq!(st, StatusCode::OK);
        let p1_c = plist_c["proxies"].as_array().unwrap().iter().find(|p| p["id"] == p1_id).unwrap();
        assert_eq!(p1_c["expiry_warn_days"], expected_warn);
        assert_eq!(p1_c["expires_at"], p1_init["expires_at"]);
    }

    let (st, _) = h
        .req(
            Method::PUT,
            &format!("/api/v1/admin/proxies/{p1_id}"),
            Some(&admin_tok),
            Some(json!({
                "name": "ProxyA-Updated",
                "protocol": "socks5",
                "host": "8.8.8.8",
                "port": 1081,
                "username": null,
                "clear_password": true,
                "max_accounts": 1,
                "expires_at": null,
                "expiry_warn_days": 5
            })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, plist_upd) = h.req(Method::GET, "/api/v1/admin/proxies", Some(&admin_tok), None).await;
    assert_eq!(st, StatusCode::OK);
    let p1_upd = plist_upd["proxies"].as_array().unwrap().iter().find(|p| p["id"] == p1_id).unwrap();
    assert!(p1_upd["expires_at"].is_null());
    assert_eq!(p1_upd["expiry_warn_days"], 5);
    for bad_proxy_upd in [
        json!({ "host": "127.0.0.1" }),
        json!({ "protocol": "ftp" }),
        json!({ "port": 0 }),
        json!({ "status": "unknown" }),
        json!({ "fallback_mode": "bogus" }),
        json!({ "fallback_mode": "proxy", "backup_proxy_id": null }),
        json!({ "fallback_mode": "proxy", "backup_proxy_id": 999999 }),
    ] {
        let (st, _) = h
            .req(
                Method::PUT,
                &format!("/api/v1/admin/proxies/{p1_id}"),
                Some(&admin_tok),
                Some(bad_proxy_upd),
            )
            .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
    }
    // Restore ProxyA password so load_active_proxy_from_db decrypt assertion passes
    let (st, _) = h
        .req(
            Method::PUT,
            &format!("/api/v1/admin/proxies/{p1_id}"),
            Some(&admin_tok),
            Some(json!({ "password": "secret-proxy-password" })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    // Probe non-existent proxy -> 404 (no external network)
    let (st, _) = h
        .req(Method::POST, "/api/v1/admin/proxies/999999/probe", Some(&admin_tok), None)
        .await;
    assert_eq!(st, StatusCode::NOT_FOUND);

    // AppState::load_active_proxy_from_db active (decrypts password), disabled (503), missing (503)
    let loaded_p1 = h.state.load_active_proxy_from_db(p1_id).await.unwrap();
    assert_eq!(loaded_p1.password_plain.as_deref(), Some("secret-proxy-password"));
    assert_eq!(h.state.load_active_proxy_from_db(999_999).await.unwrap_err().status_code(), 503);

    // -------------------------------------------------------------------------
    // 3. Accounts CRUD + concurrency 1..=500 + base_url SSRF + extra whitelist + R2-008 proxy unbind
    // -------------------------------------------------------------------------
    // R2-007: credentials.base_url SSRF MUST be rejected!
    let (st, v) = h
        .req(
            Method::POST,
            "/api/v1/admin/accounts",
            Some(&admin_tok),
            Some(json!({
                "name": "SsrfAcc",
                "auth_type": "apikey",
                "credentials": { "api_key": "sk-up", "base_url": "http://169.254.169.254/latest/meta-data" }
            })),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "R2-007 base_url SSRF must fail: {v}");

    // Unknown auth_type & unknown extra key (R2-197) rejected
    let (st, v) = h
        .req(
            Method::POST,
            "/api/v1/admin/accounts",
            Some(&admin_tok),
            Some(json!({ "name": "BadAuth", "auth_type": "magic", "credentials": {} })),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"]["code"], "INVALID_AUTH_TYPE");

    let (st, v) = h
        .req(
            Method::POST,
            "/api/v1/admin/accounts",
            Some(&admin_tok),
            Some(json!({
                "name": "BadExtra",
                "auth_type": "apikey",
                "credentials": { "api_key": "sk-1" },
                "extra": { "rogue_internal_key": true }
            })),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"]["code"], "UNKNOWN_EXTRA_KEY");

    // Exhaustive sanitize_account_extra & credentials validation branches
    for bad_acc in [
        json!({ "name": "C1", "credentials": "not-an-object" }),
        json!({ "name": "C2", "credentials": {}, "extra": { "codex_cli_only": "yes" } }),
        json!({ "name": "C3", "credentials": {}, "extra": { "auto_pause_5h_threshold": 150.0 } }),
        json!({ "name": "C4", "credentials": {}, "extra": { "codex_fingerprint_mode": "invalid" } }),
        json!({ "name": "C5", "credentials": {}, "extra": { "codex_device_id": "bad\ndevice" } }),
        json!({ "name": "C6", "credentials": {}, "extra": { "model_mapping": "not-a-map" } }),
        json!({ "name": "C7", "credentials": {}, "extra": { "model_mapping": { "gpt-5": "" } } }),
        json!({ "name": "C8", "credentials": {}, "proxy_id": 999999 }),
    ] {
        let (st, _) = h
            .req(Method::POST, "/api/v1/admin/accounts", Some(&admin_tok), Some(bad_acc))
            .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
    }

    // Create 2 accounts bound to ProxyA (max_accounts=1 -> over_capacity_warning=true!)
    // Test concurrency clamping: 999 -> 500, 0 -> 1
    let (st, acc1) = h
        .req(
            Method::POST,
            "/api/v1/admin/accounts",
            Some(&admin_tok),
            Some(json!({
                "name": "OAuthAcc1",
                "auth_type": "oauth",
                "credentials": { "access_token": "tok1", "email": "oa1@test.dev" },
                "extra": {
                    "auto_pause_5h_threshold": 85.0,
                    "codex_fingerprint_mode": "device",
                    "model_mapping": { "gpt-5": "gpt-5.4" }
                },
                "proxy_id": p1_id,
                "priority": 1,
                "concurrency": 999,
                "group_ids": [1, gid],
                "codex_cli_only": true
            })),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "create oauth account failed: {acc1}");
    let acc1_id = acc1["id"].as_i64().unwrap();

    let (st, acc2) = h
        .req(
            Method::POST,
            "/api/v1/admin/accounts",
            Some(&admin_tok),
            Some(json!({
                "name": "ApiKeyAcc2",
                "auth_type": "apikey",
                "credentials": { "api_key": "sk-upstream-2", "base_url": "https://93.184.216.34/v1" },
                "proxy_id": p1_id,
                "concurrency": 0,
                "group_ids": [1]
            })),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "create apikey account failed: {acc2}");
    let acc2_id = acc2["id"].as_i64().unwrap();

    let (st, acc_def) = h
        .req(
            Method::POST,
            "/api/v1/admin/accounts",
            Some(&admin_tok),
            Some(json!({
                "name": "ApiKeyDefaultPrioConc",
                "auth_type": "apikey",
                "credentials": { "api_key": "sk-upstream-def", "base_url": "https://93.184.216.34/v1" },
                "group_ids": [1]
            })),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "create default apikey account failed: {acc_def}");
    let acc_def_id = acc_def["id"].as_i64().unwrap();

    // Reload snapshot synchronously so list_accounts sees both accounts immediately
    h.state.reload_scheduler_snapshot().await;
    let (st, accs) = h.req(Method::GET, "/api/v1/admin/accounts", Some(&admin_tok), None).await;
    assert_eq!(st, StatusCode::OK);
    let a1_dto = accs["accounts"].as_array().unwrap().iter().find(|a| a["id"] == acc1_id).unwrap();
    let a2_dto = accs["accounts"].as_array().unwrap().iter().find(|a| a["id"] == acc2_id).unwrap();
    let a_def_dto = accs["accounts"].as_array().unwrap().iter().find(|a| a["id"] == acc_def_id).unwrap();
    assert_eq!(a1_dto["concurrency"], 500, "concurrency must clamp to 500");
    assert_eq!(a2_dto["concurrency"], 1, "concurrency must clamp to 1");
    assert_eq!(a_def_dto["priority"], 1, "CreateAccountReq default priority must be 1");
    assert_eq!(a_def_dto["concurrency"], 5, "CreateAccountReq default concurrency must be 5");
    assert_eq!(a1_dto["codex_cli_only"], true);
    assert_eq!(a1_dto["codex_fingerprint_mode"], "device");

    // Verify ProxyA now reports over_capacity_warning=true (2 > max_accounts=1) and has_password=true (never plaintext!)
    let (st, plist) = h.req(Method::GET, "/api/v1/admin/proxies", Some(&admin_tok), None).await;
    assert_eq!(st, StatusCode::OK);
    assert!(!plist.to_string().contains("secret-proxy-password"));
    let pa = plist["proxies"].as_array().unwrap().iter().find(|p| p["id"] == p1_id).unwrap();
    assert_eq!(pa["account_count"], 2);
    assert_eq!(pa["over_capacity_warning"], true);

    // Cannot delete ProxyA while accounts are bound -> 409 PROXY_IN_USE
    let (st, v) = h
        .req(Method::DELETE, &format!("/api/v1/admin/proxies/{p1_id}"), Some(&admin_tok), None)
        .await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(v["error"]["code"], "PROXY_IN_USE");

    // Changing proxy without confirm_proxy_change -> 400 PROXY_CHANGE_CONFIRMATION_REQUIRED
    let (st, v) = h
        .req(
            Method::PUT,
            &format!("/api/v1/admin/accounts/{acc1_id}"),
            Some(&admin_tok),
            Some(json!({ "proxy_id": null })),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"]["code"], "PROXY_CHANGE_CONFIRMATION_REQUIRED");

    // R2-008 regression: proxy_id: null with confirm_proxy_change: true MUST unbind proxy in PG!
    for aid in [acc1_id, acc2_id] {
        let (st, _) = h
            .req(
                Method::PUT,
                &format!("/api/v1/admin/accounts/{aid}"),
                Some(&admin_tok),
                Some(json!({
                    "proxy_id": null,
                    "confirm_proxy_change": true,
                    "auto_pause_5h_threshold": null,
                    "codex_fingerprint_mode": "full"
                })),
            )
            .await;
        assert_eq!(st, StatusCode::OK);
    }
    let p1_after: Option<i64> = sqlx::query_scalar("SELECT proxy_id FROM accounts WHERE id = $1")
        .bind(acc1_id)
        .fetch_one(&h.state.db)
        .await
        .unwrap();
    assert_eq!(p1_after, None, "R2-008: proxy_id must be unbound to NULL");

    // Now ProxyA can be deleted cleanly!
    let (st, _) = h
        .req(Method::DELETE, &format!("/api/v1/admin/proxies/{p1_id}"), Some(&admin_tok), None)
        .await;
    assert_eq!(st, StatusCode::OK);

    // Account status reset guards (R2-135): disabled -> 409, expired -> 409, error -> 200 restored!
    sqlx::query("UPDATE accounts SET status = 'disabled' WHERE id = $1")
        .bind(acc1_id)
        .execute(&h.state.db)
        .await
        .unwrap();
    let (st, v) = h
        .req(Method::POST, &format!("/api/v1/admin/accounts/{acc1_id}/reset-status"), Some(&admin_tok), None)
        .await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(v["error"]["code"], "ACCOUNT_MANUALLY_DISABLED");

    sqlx::query("UPDATE accounts SET status = 'error', expires_at = now() - interval '1 hour', auto_pause_on_expired = TRUE WHERE id = $1")
        .bind(acc1_id)
        .execute(&h.state.db)
        .await
        .unwrap();
    let (st, v) = h
        .req(Method::POST, &format!("/api/v1/admin/accounts/{acc1_id}/reset-status"), Some(&admin_tok), None)
        .await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(v["error"]["code"], "ACCOUNT_EXPIRED");

    sqlx::query("UPDATE accounts SET status = 'error', error_message = 'boom', expires_at = NULL WHERE id = $1")
        .bind(acc1_id)
        .execute(&h.state.db)
        .await
        .unwrap();
    let (st, v) = h
        .req(Method::POST, &format!("/api/v1/admin/accounts/{acc1_id}/reset-status"), Some(&admin_tok), None)
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(v["reset"], true);

    // refresh_account_quota non-network paths: missing (404), non-OAuth apikey (400), disabled proxy (503 R2-136)
    let (st, _) = h
        .req(Method::POST, "/api/v1/admin/accounts/999999/quota/refresh", Some(&admin_tok), None)
        .await;
    assert_eq!(st, StatusCode::NOT_FOUND);

    h.state.reload_scheduler_snapshot().await;
    let (st, v) = h
        .req(Method::POST, &format!("/api/v1/admin/accounts/{acc2_id}/quota/refresh"), Some(&admin_tok), None)
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"]["code"], "NOT_OAUTH_ACCOUNT");

    // Disable ProxyB, bind acc1 to ProxyB in DB, reload snapshot -> refresh_account_quota fails closed 503 PROXY_DISABLED!
    let (st, _) = h
        .req(
            Method::PUT,
            &format!("/api/v1/admin/proxies/{p2_id}"),
            Some(&admin_tok),
            Some(json!({ "status": "disabled" })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    sqlx::query("UPDATE accounts SET proxy_id = $2 WHERE id = $1")
        .bind(acc1_id)
        .bind(p2_id)
        .execute(&h.state.db)
        .await
        .unwrap();
    h.state.reload_scheduler_snapshot().await;
    let (st, v) = h
        .req(Method::POST, &format!("/api/v1/admin/accounts/{acc1_id}/quota/refresh"), Some(&admin_tok), None)
        .await;
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(v["error"]["code"], "PROXY_DISABLED");

    // -------------------------------------------------------------------------
    // 4. OAuth PKCE URL + Redis GETDEL anti-replay + cross-admin owner check (R2-014)
    // -------------------------------------------------------------------------
    let (st, oauth_url) = h
        .req(Method::POST, "/api/v1/admin/openai/oauth/url", Some(&admin_tok), None)
        .await;
    assert_eq!(st, StatusCode::OK);
    let pkce_state = oauth_url["state"].as_str().unwrap().to_string();
    assert!(oauth_url["auth_url"].as_str().unwrap().contains(&pkce_state));

    // Create a second admin to verify cross-admin state hijack protection (R2-014)
    let (st, _) = h
        .req(
            Method::PUT,
            "/api/v1/admin/settings/registration",
            Some(&admin_tok),
            Some(json!({ "enabled": true, "allowed_email_domains": ["example.com"] })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let adm2_pw = fixture_pw();
    let (_, admin2_id) = h.register_member("adm2@example.com", &adm2_pw).await;
    let (st, _) = h
        .req(
            Method::PUT,
            &format!("/api/v1/admin/users/{admin2_id}/role"),
            Some(&admin_tok),
            Some(json!({ "role": "admin" })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (_, adm2_login) = h
        .req(
            Method::POST,
            "/api/v1/auth/login",
            None,
            Some(json!({ "email": "adm2@example.com", "password": &adm2_pw })),
        )
        .await;
    let admin2_tok = adm2_login["token"].as_str().unwrap().to_string();

    // Admin2 cannot consume Admin1's PKCE state -> 403 OAUTH_STATE_OWNER_MISMATCH (and state NOT consumed!)
    let (st, v) = h
        .req(
            Method::POST,
            "/api/v1/admin/openai/oauth/exchange",
            Some(&admin2_tok),
            Some(json!({ "name": "Hijack", "code": "code1234", "state": pkce_state })),
        )
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    assert_eq!(v["error"]["code"], "OAUTH_STATE_OWNER_MISMATCH");

    // Disabled proxy check fails closed BEFORE consuming PKCE state!
    let (st, v) = h
        .req(
            Method::POST,
            "/api/v1/admin/openai/oauth/exchange",
            Some(&admin_tok),
            Some(json!({ "name": "OAuthViaDisProxy", "code": "code1234", "state": pkce_state, "proxy_id": p2_id })),
        )
        .await;
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(v["error"]["code"], "PROXY_DISABLED");
    assert!(peek_oauth_pkce_state(&h.state.redis, &pkce_state).await.unwrap().is_some());

    // Atomic Redis GETDEL consume prevents replay: 1st consume succeeds, 2nd returns None, HTTP exchange returns 400!
    let first_consume = consume_oauth_pkce_state(&h.state.redis, &pkce_state).await.unwrap();
    assert!(first_consume.is_some());
    assert!(consume_oauth_pkce_state(&h.state.redis, &pkce_state).await.unwrap().is_none());

    let (st, v) = h
        .req(
            Method::POST,
            "/api/v1/admin/openai/oauth/exchange",
            Some(&admin_tok),
            Some(json!({ "name": "Replay", "code": "code1234", "state": pkce_state })),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"]["code"], "INVALID_OAUTH_STATE");

    // -------------------------------------------------------------------------
    // 5. AppState internal non-network refresh_and_persist_oauth_token & reload methods
    // -------------------------------------------------------------------------
    // Missing account -> InProgressOrTransient
    assert!(matches!(
        h.state.refresh_and_persist_oauth_token(999_999).await,
        OAuthRefreshOutcome::InProgressOrTransient(_)
    ));
    // Account with no refresh_token -> PermanentlyRejected
    assert!(matches!(
        h.state.refresh_and_persist_oauth_token(acc1_id).await,
        OAuthRefreshOutcome::PermanentlyRejected(_)
    ));
    // Account with refresh_token but disabled proxy -> InProgressOrTransient (fail-closed!)
    let enc_with_rt = encrypt_secret(
        h.state.aes_key_ref(),
        &json!({ "access_token": "old", "refresh_token": "rt_123" }).to_string(),
    )
    .unwrap();
    sqlx::query("UPDATE accounts SET credentials_encrypted = $2 WHERE id = $1")
        .bind(acc1_id)
        .bind(&enc_with_rt)
        .execute(&h.state.db)
        .await
        .unwrap();
    assert!(matches!(
        h.state.refresh_and_persist_oauth_token(acc1_id).await,
        OAuthRefreshOutcome::InProgressOrTransient(_)
    ));
    // Corrupted ciphertext -> PermanentlyRejected
    sqlx::query("UPDATE accounts SET credentials_encrypted = 'not-valid-base64-cipher' WHERE id = $1")
        .bind(acc1_id)
        .execute(&h.state.db)
        .await
        .unwrap();
    assert!(matches!(
        h.state.refresh_and_persist_oauth_token(acc1_id).await,
        OAuthRefreshOutcome::PermanentlyRejected(_)
    ));
    // Disabled account -> InProgressOrTransient (skips refresh)
    sqlx::query("UPDATE accounts SET status = 'disabled' WHERE id = $1")
        .bind(acc1_id)
        .execute(&h.state.db)
        .await
        .unwrap();
    assert!(matches!(
        h.state.refresh_and_persist_oauth_token(acc1_id).await,
        OAuthRefreshOutcome::InProgressOrTransient(_)
    ));

    // Delete accounts & delete group (revoking bound keys, R2-196)
    let (st, _) = h
        .req(Method::DELETE, &format!("/api/v1/admin/accounts/{acc1_id}"), Some(&admin_tok), None)
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = h
        .req(Method::DELETE, &format!("/api/v1/admin/accounts/{acc1_id}"), Some(&admin_tok), None)
        .await;
    assert_eq!(st, StatusCode::NOT_FOUND);

    let (st, k_grp) = h
        .req(Method::POST, "/api/v1/me/keys", Some(&admin_tok), Some(json!({ "name": "GrpKey", "group_id": gid })))
        .await;
    assert_eq!(st, StatusCode::OK);
    let k_grp_id = k_grp["id"].as_i64().unwrap();
    let (st, del_g) = h
        .req(Method::DELETE, &format!("/api/v1/admin/groups/{gid}"), Some(&admin_tok), None)
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(del_g["revoked_key_count"], 1);
    let (k_grp_status, k_grp_deleted): (String, bool) = sqlx::query_as(
        "SELECT status, deleted_at IS NOT NULL FROM api_keys WHERE id = $1",
    )
    .bind(k_grp_id)
    .fetch_one(&h.state.db)
    .await
    .unwrap();
    assert_eq!((k_grp_status.as_str(), k_grp_deleted), ("disabled", true));

    // Reload pricing overrides & hydrate_missing_quota("both") + concurrent OAuth refresh waiter path (state.rs coverage!)
    let rev_before = h.state.pricing_rev.load(std::sync::atomic::Ordering::Relaxed);
    h.state.reload_pricing_overrides().await;
    assert!(
        h.state.pricing_rev.load(std::sync::atomic::Ordering::Relaxed) > rev_before,
        "reload_pricing_overrides must bump pricing_rev"
    );
    let (_, admin_id) = h.admin_login().await;
    let (st, hk) = h
        .req(Method::POST, "/api/v1/me/keys", Some(&admin_tok), Some(json!({ "name": "HydrateKey" })))
        .await;
    assert_eq!(st, StatusCode::OK);
    let hk_id = hk["id"].as_i64().unwrap();
    h.state.hydrate_missing_quota("both", admin_id, hk_id).await.unwrap();
    h.state.sync_key_quota_limits_in_place(hk_id, -1, 100_000_000, -1, -1).await;
    let mut rconn = h.state.redis.manager();
    let hk_limit_1d: i64 = redis::cmd("HGET")
        .arg(api_key_quota_key(hk_id))
        .arg("limit_1d")
        .query_async(&mut rconn)
        .await
        .unwrap();
    assert_eq!(hk_limit_1d, 100_000_000);

    // Concurrent OAuth refresh waiter branch (`!locked` -> detects DB updated_at change & returns Refreshed!)
    let enc_wait_old = encrypt_secret(
        h.state.aes_key_ref(),
        &json!({ "access_token": "tok_before", "refresh_token": "rt_1" }).to_string(),
    )
    .unwrap();
    let wait_acc_id: i64 = sqlx::query_scalar(
        "INSERT INTO accounts (name, auth_type, credentials_encrypted, status) VALUES ('WaitOAuth', 'oauth', $1, 'active') RETURNING id",
    )
    .bind(&enc_wait_old)
    .fetch_one(&h.state.db)
    .await
    .unwrap();
    h.state.reload_scheduler_snapshot().await;

    let peer_lock_tok = "peer-worker-lock";
    assert!(
        acquire_oauth_refresh_lock(&h.state.redis, wait_acc_id, peer_lock_tok)
            .await
            .unwrap()
    );
    let st_clone = h.state.clone();
    let waiter = tokio::spawn(async move { st_clone.refresh_and_persist_oauth_token(wait_acc_id).await });
    let enc_wait_new = encrypt_secret(
        h.state.aes_key_ref(),
        &json!({ "access_token": "tok_after_rotation", "refresh_token": "rt_2" }).to_string(),
    )
    .unwrap();
    // Deterministically advance `updated_at` until the waiting task detects rotation and completes
    // (zero single-sleep timing race even under heavy CPU load!).
    let mut rotated = false;
    for step in 1..=25 {
        tokio::time::sleep(std::time::Duration::from_millis(120)).await;
        if waiter.is_finished() {
            rotated = true;
            break;
        }
        sqlx::query(
            "UPDATE accounts SET credentials_encrypted = $2, updated_at = now() + ($3 * interval '1 second') WHERE id = $1",
        )
        .bind(wait_acc_id)
        .bind(&enc_wait_new)
        .bind(step)
        .execute(&h.state.db)
        .await
        .unwrap();
    }
    let _ = release_oauth_refresh_lock(&h.state.redis, wait_acc_id, peer_lock_tok).await;
    assert!(rotated || waiter.is_finished(), "waiter did not observe rotation within timeout");
    match waiter.await.unwrap() {
        OAuthRefreshOutcome::Refreshed(tok) => assert_eq!(tok, "tok_after_rotation"),
        OAuthRefreshOutcome::InProgressOrTransient(_) => {
            panic!("expected Refreshed from concurrent waiter, got InProgressOrTransient")
        }
        OAuthRefreshOutcome::PermanentlyRejected(_) => {
            panic!("expected Refreshed from concurrent waiter, got PermanentlyRejected")
        }
    }
}

#[tokio::test]
async fn test_admin_settings_all_7_validation_boundaries_and_patch_idempotency() {
    let h = AdminHarness::new().await;
    let (admin_tok, _) = h.admin_login().await;

    // 1. Non-object payload rejected
    let (st, v) = h
        .req(
            Method::PUT,
            "/api/v1/admin/settings",
            Some(&admin_tok),
            Some(json!(["not", "an", "object"])),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"]["code"], "INVALID_SETTINGS_PAYLOAD");

    // 2. Seed registration domains, then verify F-029 partial patch NEVER wipes allowed_email_domains!
    let (st, _) = h
        .req(
            Method::PUT,
            "/api/v1/admin/settings/registration",
            Some(&admin_tok),
            Some(json!({ "enabled": true, "allowed_email_domains": ["Acme.Dev", "acme.dev", "corp.io"] })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let (st, patched) = h
        .req(
            Method::PUT,
            "/api/v1/admin/settings",
            Some(&admin_tok),
            Some(json!({ "log_level": "debug" })),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "partial patch failed: {patched}");
    assert_eq!(patched["log_level"], "debug");
    assert_eq!(
        patched["registration"]["allowed_email_domains"],
        json!(["acme.dev", "corp.io"]),
        "F-029: partial PUT /admin/settings must preserve allowed_email_domains"
    );

    // 3. Exhaustive validation matrix across all 7 areas in validate_runtime_settings:
    // (1) Registration domains: invalid domain & >200 domains
    let (st, _) = h
        .req(
            Method::PUT,
            "/api/v1/admin/settings",
            Some(&admin_tok),
            Some(json!({ "registration": { "allowed_email_domains": ["bad domain!"] } })),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    let too_many_domains: Vec<String> = (0..201).map(|i| format!("d{i}.example.com")).collect();
    let (st, v) = h
        .req(
            Method::PUT,
            "/api/v1/admin/settings/registration",
            Some(&admin_tok),
            Some(json!({ "enabled": true, "allowed_email_domains": too_many_domains })),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"]["code"], "TOO_MANY_DOMAINS");

    // (2) site_name & curated_monitor_models (empty/oversized site_name; >64 models; >128 char model)
    let (st, v) = h
        .req(
            Method::PUT,
            "/api/v1/admin/settings",
            Some(&admin_tok),
            Some(json!({ "site_name": "   " })),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"]["code"], "INVALID_SITE_NAME");

    let too_many_models: Vec<String> = (0..65).map(|i| format!("gpt-test-{i}")).collect();
    let (st, v) = h
        .req(
            Method::PUT,
            "/api/v1/admin/settings",
            Some(&admin_tok),
            Some(json!({ "curated_monitor_models": too_many_models })),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"]["code"], "INVALID_CURATED_MODELS");

    // (3) log_level invalid
    let (st, v) = h
        .req(
            Method::PUT,
            "/api/v1/admin/settings",
            Some(&admin_tok),
            Some(json!({ "log_level": "verbose" })),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"]["code"], "INVALID_LOG_LEVEL");

    // (4) Scheduler bounds: negative weight, >100 weight, lb_top_k=0/9, sticky_escape_ttft_ms>300000, error_rate>1.0
    for (patch, expected_code) in [
        (json!({ "scheduler": { "weight_priority": -0.1 } }), "INVALID_SCHEDULER_WEIGHT"),
        (json!({ "scheduler": { "weight_load": 100.1 } }), "INVALID_SCHEDULER_WEIGHT"),
        (json!({ "scheduler": { "lb_top_k": 0 } }), "INVALID_SCHEDULER_TOP_K"),
        (json!({ "scheduler": { "lb_top_k": 9 } }), "INVALID_SCHEDULER_TOP_K"),
        (json!({ "scheduler": { "sticky_escape_ttft_ms": 300_001.0 } }), "INVALID_STICKY_TTFT"),
        (json!({ "scheduler": { "sticky_escape_error_rate": 1.5 } }), "INVALID_STICKY_ERROR_RATE"),
    ] {
        let (st, v) = h
            .req(Method::PUT, "/api/v1/admin/settings", Some(&admin_tok), Some(patch))
            .await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "expected {expected_code}: {v}");
        assert_eq!(v["error"]["code"], expected_code);
    }

    // (5) quota_auto_pause threshold bounds (0..=100)
    for bad_q in [
        json!({ "quota_auto_pause": { "default_threshold_5h": -1.0 } }),
        json!({ "quota_auto_pause": { "default_threshold_7d": 100.5 } }),
    ] {
        let (st, v) = h
            .req(Method::PUT, "/api/v1/admin/settings", Some(&admin_tok), Some(bad_q))
            .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        assert_eq!(v["error"]["code"], "INVALID_QUOTA_THRESHOLD");
    }

    // (6) codex_client policy: invalid fingerprint_mode & empty canonical_originator
    let (st, v) = h
        .req(
            Method::PUT,
            "/api/v1/admin/settings",
            Some(&admin_tok),
            Some(json!({ "codex_client": { "default_fingerprint_mode": "turbo" } })),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"]["code"], "INVALID_FINGERPRINT_MODE");

    let (st, v) = h
        .req(
            Method::PUT,
            "/api/v1/admin/settings",
            Some(&admin_tok),
            Some(json!({ "codex_client": { "canonical_originator": "   " } })),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"]["code"], "INVALID_CODEX_POLICY");

    // (7) R2-125 regression: extreme u64::MAX cooldowns & models_cache bounds MUST be safely clamped + idempotent save!
    let clamp_patch = json!({
        "site_name": "APICloud QA",
        "curated_monitor_models": ["gpt-5.4", "GPT-5.4", "gpt-5.4-mini", "  "],
        "codex_client": {
            "default_fingerprint_mode": "full",
            "first_output_timeout_seconds": 1,
            "high_reasoning_first_output_timeout_seconds": 99999
        },
        "cooldowns": {
            "h2_fallback_ttl_seconds": u64::MAX,
            "h2_fallback_error_threshold": 0,
            "h2_fallback_window_seconds": 99999,
            "reachability_cooldown_seconds": 0,
            "retry_after_max_seconds": 999999
        },
        "models_cache": {
            "ttl_seconds": 5,
            "min_codex_models": 0,
            "min_visible_codex_models": 999
        }
    });
    let (st, saved1) = h
        .req(Method::PUT, "/api/v1/admin/settings", Some(&admin_tok), Some(clamp_patch.clone()))
        .await;
    assert_eq!(st, StatusCode::OK, "clamped settings save failed: {saved1}");
    assert_eq!(saved1["cooldowns"]["h2_fallback_ttl_seconds"], 86_400);
    assert_eq!(saved1["cooldowns"]["h2_fallback_error_threshold"], 1);
    assert_eq!(saved1["cooldowns"]["h2_fallback_window_seconds"], 3_600);
    assert_eq!(saved1["codex_client"]["first_output_timeout_seconds"], 5);
    assert_eq!(saved1["codex_client"]["high_reasoning_first_output_timeout_seconds"], 1_800);
    assert_eq!(saved1["models_cache"]["ttl_seconds"], 10);
    assert_eq!(saved1["models_cache"]["min_codex_models"], 1);
    assert_eq!(saved1["models_cache"]["min_visible_codex_models"], 100);
    assert_eq!(saved1["curated_monitor_models"], json!(["gpt-5.4", "gpt-5.4-mini"]));

    // Idempotent second save produces identical result and matches GET /api/v1/admin/settings
    let (st, saved2) = h
        .req(Method::PUT, "/api/v1/admin/settings", Some(&admin_tok), Some(clamp_patch))
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(saved1, saved2);
    let (st, fetched) = h.req(Method::GET, "/api/v1/admin/settings", Some(&admin_tok), None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(fetched, saved2);
}

#[tokio::test]
async fn test_admin_overview_usage_errors_and_audit_logs_filters_and_pagination() {
    let h = AdminHarness::new().await;
    let (admin_tok, admin_id) = h.admin_login().await;

    // Create 1 API key & 1 account to associate usage/error rows
    let (st, k) = h
        .req(Method::POST, "/api/v1/me/keys", Some(&admin_tok), Some(json!({ "name": "FilterKey_Alpha" })))
        .await;
    assert_eq!(st, StatusCode::OK);
    let key_id = k["id"].as_i64().unwrap();

    let (st, acc) = h
        .req(
            Method::POST,
            "/api/v1/admin/accounts",
            Some(&admin_tok),
            Some(json!({
                "name": "FilterAcc_One",
                "auth_type": "apikey",
                "credentials": { "api_key": "sk-test" },
                "group_ids": [1]
            })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let acc_id = acc["id"].as_i64().unwrap();
    h.state.reload_scheduler_snapshot().await;

    // Insert 2 usage logs: one recent (1h ago, stream=true, gpt-5.4), one historical (45d ago, stream=false, gpt-4o)
    let ts_recent = Utc::now() - Duration::hours(1);
    let ts_old = Utc::now() - Duration::days(45);
    sqlx::query(
        r#"
        INSERT INTO usage_logs (
            request_id, user_id, team_id, api_key_id, account_id, group_id,
            model, requested_model, upstream_model, inbound_endpoint, upstream_endpoint,
            stream, input_tokens, output_tokens, cache_read_tokens,
            total_cost, actual_cost, account_cost, duration_ms, first_token_ms, created_at
        ) VALUES
        ('req_recent', $1, NULL, $2, $3, 1, 'gpt-5.4', 'gpt-5.4', 'gpt-5.4', '/v1/responses', '/v1/responses', TRUE, 1000, 200, 100, 0.05, 0.05, 0.05, 400, 120, $4),
        ('req_old', $1, NULL, $2, $3, 1, 'gpt-4o', 'gpt-4o', 'gpt-4o', '/v1/chat/completions', '/v1/chat/completions', FALSE, 500, 100, 0, 0.02, 0.02, 0.02, 300, 90, $5)
        "#,
    )
    .bind(admin_id)
    .bind(key_id)
    .bind(acc_id)
    .bind(ts_recent)
    .bind(ts_old)
    .execute(&h.state.db)
    .await
    .unwrap();

    // Insert 2 error logs: 429 recent & 502 old
    sqlx::query(
        r#"
        INSERT INTO ops_error_logs (
            request_id, user_id, api_key_id, group_id, account_id,
            model, endpoint, status_code, upstream_status_code,
            error_phase, error_category, user_safe_category, user_safe_message, internal_message,
            duration_ms, client_ip, created_at
        ) VALUES
        ('err_recent', $1, $2, 1, $3, 'gpt-5.4', '/v1/responses', 429, 429, 'upstream', 'rate_or_capacity', 'rate_limit', 'Rate limited', 'internal 429', 50, '198.51.100.1', $4),
        ('err_old', $1, $2, 1, $3, 'gpt-4o', '/v1/chat/completions', 502, 502, 'upstream', 'upstream_5xx', 'upstream', 'Upstream error', 'internal 502', 80, '198.51.100.2', $5)
        "#,
    )
    .bind(admin_id)
    .bind(key_id)
    .bind(acc_id)
    .bind(ts_recent)
    .bind(ts_old)
    .execute(&h.state.db)
    .await
    .unwrap();

    // 1. Admin overview reflects counts & 24h metrics
    let (st, ov) = h.req(Method::GET, "/api/v1/admin/overview", Some(&admin_tok), None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(ov["counts"]["accounts_total"], 1);
    assert_eq!(ov["counts"]["accounts_active"], 1);
    assert_eq!(ov["last_24h"]["requests"], 1);
    assert_eq!(ov["last_24h"]["errors"], 1);

    // 2. list_admin_usage: default 30d (sees 1), range=all (sees 2), JOIN filters, non-JOIN filters, page=2 omits filter_options
    let (st, u30) = h.req(Method::GET, "/api/v1/admin/usage", Some(&admin_tok), None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(u30["total"], 1);
    assert!(u30["filter_options"]["models"].is_array());

    let (st, u_all) = h
        .req(Method::GET, "/api/v1/admin/usage?range=all", Some(&admin_tok), None)
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(u_all["total"], 2);

    let (st, u_join) = h
        .req(
            Method::GET,
            "/api/v1/admin/usage?range=all&user_q=admin&api_key_name=FilterKey_Alpha&account_q=FilterAcc_One&model=gpt-5.4&stream=true",
            Some(&admin_tok),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(u_join["total"], 1);

    // Also cover JOIN + default 30d count path on usage & errors + no-JOIN range=all on errors & audit-logs
    let (st, u_join30) = h
        .req(
            Method::GET,
            "/api/v1/admin/usage?user_q=admin&model=gpt-5.4",
            Some(&admin_tok),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(u_join30["total"], 1);

    let (st, e_join30) = h
        .req(
            Method::GET,
            "/api/v1/admin/errors?user_q=admin&status_code=429",
            Some(&admin_tok),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(e_join30["total"], 1);

    let (st, e_nojoin_all) = h
        .req(
            Method::GET,
            "/api/v1/admin/errors?range=all&status_code=502",
            Some(&admin_tok),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(e_nojoin_all["total"], 1);

    let (st, aud_30) = h
        .req(Method::GET, "/api/v1/admin/audit-logs?action=account.", Some(&admin_tok), None)
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(aud_30["total"].as_i64().unwrap() >= 1);

    let (st, u_p2) = h
        .req(Method::GET, "/api/v1/admin/usage?range=all&page=2&page_size=1", Some(&admin_tok), None)
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(u_p2.get("filter_options").is_none());

    // 3. list_admin_errors: status_code, range=all, JOIN filters
    let (st, e30) = h
        .req(Method::GET, "/api/v1/admin/errors?status_code=429", Some(&admin_tok), None)
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(e30["total"], 1);
    assert_eq!(e30["items"][0]["internal_message"], "internal 429");

    let (st, e_all) = h
        .req(
            Method::GET,
            "/api/v1/admin/errors?range=all&account_q=FilterAcc&status_code=502",
            Some(&admin_tok),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(e_all["total"], 1);
    assert_eq!(e_all["items"][0]["account_name"], "FilterAcc_One");

    // 3b. has_account=true/false + proxy_name across 7d, all, and JOIN filter branches
    let proxy_id: i64 = sqlx::query_scalar(
        r#"
        INSERT INTO proxies (name, protocol, host, port, status)
        VALUES ('FilterProxy_Edge', 'http', '203.0.113.10', 8080, 'active')
        RETURNING id
        "#,
    )
    .fetch_one(&h.state.db)
    .await
    .unwrap();
    sqlx::query("UPDATE ops_error_logs SET proxy_id = $1 WHERE request_id = 'err_recent'")
        .bind(proxy_id)
        .execute(&h.state.db)
        .await
        .unwrap();
    sqlx::query(
        r#"
        INSERT INTO ops_error_logs (
            request_id, user_id, api_key_id, group_id, account_id, proxy_id,
            model, endpoint, status_code, upstream_status_code,
            error_phase, error_category, user_safe_category, user_safe_message, internal_message,
            duration_ms, client_ip, created_at
        ) VALUES
        ('err_no_acc_recent', $1, $2, 1, NULL, NULL, 'gpt-5.4', '/v1/responses', 403, NULL, 'auth', 'client_gate', 'forbidden', 'Blocked', 'client gate rejected', 5, '198.51.100.3', $3),
        ('err_no_acc_old', $1, $2, 1, NULL, NULL, 'gpt-4o', '/v1/chat/completions', 401, NULL, 'auth', 'auth_invalid', 'unauthorized', 'Invalid key', 'invalid api key', 4, '198.51.100.4', $4)
        "#,
    )
    .bind(admin_id)
    .bind(key_id)
    .bind(ts_recent)
    .bind(ts_old)
    .execute(&h.state.db)
    .await
    .unwrap();

    // Non-JOIN + 7d
    let (st, e_has_acc_7d) = h
        .req(
            Method::GET,
            "/api/v1/admin/errors?range=7d&has_account=true",
            Some(&admin_tok),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(e_has_acc_7d["total"], 1);
    assert_eq!(e_has_acc_7d["items"][0]["account_name"], "FilterAcc_One");
    assert_eq!(e_has_acc_7d["items"][0]["proxy_name"], "FilterProxy_Edge");

    let (st, e_no_acc_7d) = h
        .req(
            Method::GET,
            "/api/v1/admin/errors?range=7d&has_account=false",
            Some(&admin_tok),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(e_no_acc_7d["total"], 1);
    assert!(e_no_acc_7d["items"][0]["account_id"].is_null());
    assert!(e_no_acc_7d["items"][0]["proxy_name"].is_null());

    // Non-JOIN + all
    let (st, e_has_acc_all) = h
        .req(
            Method::GET,
            "/api/v1/admin/errors?range=all&has_account=true",
            Some(&admin_tok),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(e_has_acc_all["total"], 2);

    let (st, e_no_acc_all) = h
        .req(
            Method::GET,
            "/api/v1/admin/errors?range=all&has_account=false",
            Some(&admin_tok),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(e_no_acc_all["total"], 2);

    // JOIN (user_q=admin) + 7d & all
    let (st, e_join_has_7d) = h
        .req(
            Method::GET,
            "/api/v1/admin/errors?range=7d&user_q=admin&has_account=true",
            Some(&admin_tok),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(e_join_has_7d["total"], 1);

    let (st, e_join_no_all) = h
        .req(
            Method::GET,
            "/api/v1/admin/errors?range=all&user_q=admin&has_account=false",
            Some(&admin_tok),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(e_join_no_all["total"], 2);

    // 4. list_audit_logs: action ILIKE filter, range=all
    let (st, aud) = h
        .req(
            Method::GET,
            "/api/v1/admin/audit-logs?action=account.&range=all&user_q=admin",
            Some(&admin_tok),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(aud["total"].as_i64().unwrap() >= 1);

    // 5. F-037 pagination overflow regression (page=i64::MAX, negative page, invalid range, NUL byte)
    for base in ["/api/v1/admin/usage", "/api/v1/admin/errors", "/api/v1/admin/audit-logs"] {
        let (st, v) = h
            .req(
                Method::GET,
                &format!("{base}?page=9223372036854775807&page_size=9999"),
                Some(&admin_tok),
                None,
            )
            .await;
        assert_eq!(st, StatusCode::OK, "F-037: page=i64::MAX must not panic on {base}: {v}");
        assert_eq!(v["page_size"], 100);

        let (st, v) = h
            .req(Method::GET, &format!("{base}?range=invalid_range"), Some(&admin_tok), None)
            .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        assert_eq!(v["error"]["code"], "INVALID_RANGE");

        let (st, _) = h
            .req(Method::GET, &format!("{base}?user_q=abc%00def"), Some(&admin_tok), None)
            .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
    }
}

fn make_mock_openai_id_token(
    email: Option<&str>,
    account_id: Option<&str>,
    user_id: Option<&str>,
    plan_type: Option<&str>,
    exp: i64,
) -> String {
    let mut auth = serde_json::Map::new();
    if let Some(cid) = account_id {
        auth.insert("chatgpt_account_id".into(), json!(cid));
    }
    if let Some(uid) = user_id {
        auth.insert("chatgpt_user_id".into(), json!(uid));
    }
    if let Some(pt) = plan_type {
        auth.insert("chatgpt_plan_type".into(), json!(pt));
    }
    let mut claims = serde_json::Map::new();
    claims.insert("iss".into(), json!("https://auth.openai.com"));
    claims.insert("aud".into(), json!(apicloud_openai::oauth::OPENAI_OAUTH_CLIENT_ID));
    claims.insert("exp".into(), json!(exp));
    if let Some(em) = email {
        claims.insert("email".into(), json!(em));
    }
    claims.insert("https://api.openai.com/auth".into(), Value::Object(auth));
    jsonwebtoken::encode(
        &jsonwebtoken::Header::default(),
        &Value::Object(claims),
        &jsonwebtoken::EncodingKey::from_secret(b"mock-openai-id-token-signing-key")
            .expect("valid mock signing key"),
    )
    .expect("encode mock id_token")
}

/// Minimal loopback-only HTTP forwarding proxy for `probe_proxy` integration tests.
/// Handles standard HTTP proxy requests (`GET/HEAD http://127.0.0.1:<port>/... HTTP/1.1`).
async fn spawn_loopback_http_proxy() -> (u16, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback mock proxy");
    let port = listener.local_addr().unwrap().port();
    let handle = tokio::spawn(async move {
        while let Ok((mut client, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = Vec::with_capacity(2048);
                let mut tmp = [0u8; 1024];
                let header_end = loop {
                    match client.read(&mut tmp).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => {
                            buf.extend_from_slice(&tmp[..n]);
                            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                break pos;
                            }
                            if buf.len() > 16 * 1024 {
                                return;
                            }
                        }
                    }
                };
                let head_str = String::from_utf8_lossy(&buf[..header_end]);
                let mut lines = head_str.lines();
                let Some(req_line) = lines.next() else {
                    return;
                };
                let parts: Vec<&str> = req_line.split_whitespace().collect();
                if parts.len() < 3 {
                    return;
                }
                let method = parts[0];
                let Ok(target_url) = url::Url::parse(parts[1]) else {
                    return;
                };
                // Safety: ONLY forward to strict loopback 127.0.0.1
                let Some(url::Host::Ipv4(ip)) = target_url.host() else {
                    return;
                };
                if ip != std::net::Ipv4Addr::LOCALHOST {
                    return;
                }
                let Some(target_port) = target_url.port_or_known_default() else {
                    return;
                };
                let mut path_and_q = target_url.path().to_string();
                if let Some(q) = target_url.query() {
                    path_and_q.push('?');
                    path_and_q.push_str(q);
                }
                let Ok(mut upstream) = TcpStream::connect(("127.0.0.1", target_port)).await else {
                    let _ = client
                        .write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .await;
                    return;
                };
                let mut out = format!("{method} {path_and_q} HTTP/1.1\r\n");
                for line in lines {
                    let lower = line.to_ascii_lowercase();
                    if lower.starts_with("proxy-connection:") || lower.starts_with("connection:") {
                        continue;
                    }
                    out.push_str(line);
                    out.push_str("\r\n");
                }
                out.push_str("Connection: close\r\n\r\n");
                if upstream.write_all(out.as_bytes()).await.is_err() {
                    return;
                }
                if header_end + 4 < buf.len()
                    && upstream.write_all(&buf[header_end + 4..]).await.is_err()
                {
                    return;
                }
                let _ = tokio::io::copy(&mut upstream, &mut client).await;
                let _ = client.shutdown().await;
            });
        }
    });
    (port, handle)
}

#[derive(Clone)]
struct MockProbeConfig {
    primary_status: StatusCode,
    primary_body: String,
    fallback_status: StatusCode,
    fallback_body: String,
    openai_status: StatusCode,
}

#[derive(Clone)]
enum MockTokenAction {
    Success(Value),
    Status(StatusCode, String),
    /// Mutate DB row before returning success to deterministically trigger CAS `rows_affected == 0`.
    MutateDbBeforeSuccess {
        account_id: i64,
        db: sqlx::PgPool,
        aes_key: [u8; 32],
        new_creds_json: String,
        response: Value,
    },
    /// Notify caller once lock is held and suspend until released/aborted to trigger `OAuthLockGuard::drop`.
    HoldUntilNotified {
        entered: Arc<Notify>,
        release: Arc<Notify>,
        response: Value,
    },
}

#[derive(Clone)]
struct MockOAuthServerState {
    token_action: Arc<Mutex<MockTokenAction>>,
    wham_queue: Arc<Mutex<std::collections::VecDeque<(StatusCode, Value)>>>,
    wham_seen_auth: Arc<Mutex<Vec<String>>>,
    sub_response: Arc<Mutex<(StatusCode, Value)>>,
    token_hits: Arc<AtomicUsize>,
}

#[tokio::test]
async fn test_admin_round2_mock_upstream_proxy_probe_oauth_exchange_quota_refresh_and_state_refresh()
{
    let base_h = AdminHarness::new().await;
    let default_app = base_h.app.clone();

    // 1. Spawn loopback mock HTTP forwarding proxy + mock probe endpoints
    let (mock_proxy_port, proxy_task) = spawn_loopback_http_proxy().await;
    let probe_cfg = Arc::new(Mutex::new(MockProbeConfig {
        primary_status: StatusCode::OK,
        primary_body: json!({
            "success": true,
            "ip": "203.0.113.10",
            "country_code": "JP",
            "city": "Tokyo",
            "connection": { "isp": "NTT Residential", "asn": 2914, "type": "isp" }
        })
        .to_string(),
        fallback_status: StatusCode::OK,
        fallback_body: json!({"error": true}).to_string(),
        openai_status: StatusCode::OK,
    }));
    let probe_cfg_router = probe_cfg.clone();
    let probe_router = Router::new()
        .route(
            "/ipwho",
            get({
                let cfg = probe_cfg_router.clone();
                move || {
                    let cfg = cfg.clone();
                    async move {
                        let c = cfg.lock().await.clone();
                        (c.primary_status, [("content-type", "application/json")], c.primary_body)
                    }
                }
            }),
        )
        .route(
            "/ipapi",
            get({
                let cfg = probe_cfg_router.clone();
                move || {
                    let cfg = cfg.clone();
                    async move {
                        let c = cfg.lock().await.clone();
                        (c.fallback_status, [("content-type", "application/json")], c.fallback_body)
                    }
                }
            }),
        )
        .route(
            "/robots",
            any({
                let cfg = probe_cfg_router.clone();
                move || {
                    let cfg = cfg.clone();
                    async move {
                        let c = cfg.lock().await.clone();
                        (c.openai_status, "User-agent: *\n")
                    }
                }
            }),
        );
    let probe_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let probe_port = probe_listener.local_addr().unwrap().port();
    let probe_task = tokio::spawn(async move {
        let _ = axum::serve(probe_listener, probe_router).await;
    });

    // 2. Spawn loopback mock OpenAI OAuth / wham / subscriptions server
    let future_exp = (Utc::now() + Duration::hours(2)).timestamp();
    let mock_oauth_state = MockOAuthServerState {
        token_action: Arc::new(Mutex::new(MockTokenAction::Status(
            StatusCode::BAD_REQUEST,
            json!({ "error": "invalid_grant", "error_description": "code expired" }).to_string(),
        ))),
        wham_queue: Arc::new(Mutex::new(std::collections::VecDeque::new())),
        wham_seen_auth: Arc::new(Mutex::new(Vec::new())),
        sub_response: Arc::new(Mutex::new((
            StatusCode::OK,
            json!({
                "plan_type": "plus",
                "active_until": (Utc::now() + Duration::days(30)).to_rfc3339()
            }),
        ))),
        token_hits: Arc::new(AtomicUsize::new(0)),
    };
    let oauth_router = Router::new()
        .route(
            "/oauth/token",
            post({
                let st = mock_oauth_state.clone();
                move || {
                    let st = st.clone();
                    async move {
                        st.token_hits.fetch_add(1, Ordering::SeqCst);
                        let act = st.token_action.lock().await.clone();
                        match act {
                            MockTokenAction::Success(v) => (StatusCode::OK, axum::Json(v)).into_response(),
                            MockTokenAction::Status(code, body) => (code, body).into_response(),
                            MockTokenAction::MutateDbBeforeSuccess {
                                account_id,
                                db,
                                aes_key,
                                new_creds_json,
                                response,
                            } => {
                                let enc = encrypt_secret(&aes_key, &new_creds_json).unwrap();
                                sqlx::query(
                                    "UPDATE accounts SET credentials_encrypted = $2 WHERE id = $1",
                                )
                                .bind(account_id)
                                .bind(&enc)
                                .execute(&db)
                                .await
                                .unwrap();
                                (StatusCode::OK, axum::Json(response)).into_response()
                            }
                            MockTokenAction::HoldUntilNotified {
                                entered,
                                release,
                                response,
                            } => {
                                entered.notify_one();
                                release.notified().await;
                                (StatusCode::OK, axum::Json(response)).into_response()
                            }
                        }
                    }
                }
            }),
        )
        .route(
            "/wham/usage",
            get({
                let st = mock_oauth_state.clone();
                move |headers: axum::http::HeaderMap| {
                    let st = st.clone();
                    async move {
                        let auth = headers
                            .get(header::AUTHORIZATION)
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("")
                            .to_string();
                        st.wham_seen_auth.lock().await.push(auth);
                        let (code, body) = st.wham_queue.lock().await.pop_front().unwrap_or((
                            StatusCode::OK,
                            json!({
                                "plan_type": "plus",
                                "credits": { "balance": 12.5 },
                                "rate_limit": {
                                    "primary_window": { "used_percent": 15.0, "limit_window_seconds": 18000, "reset_after_seconds": 3600 },
                                    "secondary_window": { "used_percent": 25.0, "limit_window_seconds": 604800, "reset_after_seconds": 86400 }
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
                let st = mock_oauth_state.clone();
                move || {
                    let st = st.clone();
                    async move {
                        let (code, body) = st.sub_response.lock().await.clone();
                        (code, axum::Json(body))
                    }
                }
            }),
        );
    use axum::response::IntoResponse;
    let oauth_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let oauth_port = oauth_listener.local_addr().unwrap().port();
    let oauth_task = tokio::spawn(async move {
        let _ = axum::serve(oauth_listener, oauth_router).await;
    });

    let overrides = TestUpstreamOverrides {
        oauth_token_url: Some(format!("http://127.0.0.1:{oauth_port}/oauth/token")),
        wham_usage_url: Some(format!("http://127.0.0.1:{oauth_port}/wham/usage")),
        subscriptions_url: Some(format!("http://127.0.0.1:{oauth_port}/subscriptions")),
        proxy_probe_primary_url: Some(format!("http://127.0.0.1:{probe_port}/ipwho")),
        proxy_probe_fallback_url: Some(format!("http://127.0.0.1:{probe_port}/ipapi")),
        proxy_probe_openai_url: Some(format!("http://127.0.0.1:{probe_port}/robots")),
        allow_loopback_proxy_probe: true,
        ..Default::default()
    };
    let h = base_h.with_overrides(overrides);
    let (admin_tok, _admin_id) = h.admin_login().await;

    // =========================================================================
    // PART A: `probe_proxy` full matrix + SSRF safety invariants + 429 limit
    // =========================================================================
    let loopback_proxy_id: i64 = sqlx::query_scalar(
        "INSERT INTO proxies (name, protocol, host, port, status, max_accounts) VALUES ('LoopbackMock', 'http', '127.0.0.1', $1, 'active', 5) RETURNING id",
    )
    .bind(mock_proxy_port as i32)
    .fetch_one(&h.state.db)
    .await
    .unwrap();
    let private_ssrf_proxy_id: i64 = sqlx::query_scalar(
        "INSERT INTO proxies (name, protocol, host, port, status, max_accounts) VALUES ('Private10', 'http', '10.0.0.1', 8080, 'active', 5) RETURNING id",
    )
    .fetch_one(&h.state.db)
    .await
    .unwrap();
    h.state.reload_scheduler_snapshot().await;

    // SSRF invariant 1: even with `allow_loopback_proxy_probe=true`, non-loopback RFC1918 10.0.0.1 MUST be rejected!
    let (st, v) = h
        .req(
            Method::POST,
            &format!("/api/v1/admin/proxies/{private_ssrf_proxy_id}/probe"),
            Some(&admin_tok),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "RFC1918 proxy must still be blocked: {v}");

    // SSRF invariant 2: production default state (allow_loopback_proxy_probe=false) MUST reject 127.0.0.1!
    let req_default = Request::builder()
        .method(Method::POST)
        .uri(format!("/api/v1/admin/proxies/{loopback_proxy_id}/probe"))
        .header(header::AUTHORIZATION, format!("Bearer {admin_tok}"))
        .body(Body::empty())
        .unwrap();
    let resp_default = default_app.clone().oneshot(req_default).await.unwrap();
    assert_eq!(
        resp_default.status(),
        StatusCode::BAD_REQUEST,
        "Default AppState without loopback override must block 127.0.0.1 proxy probe"
    );

    // Case A1: ipwho.is residential ISP + OpenAI 200 -> Grade A, DB persisted
    let (st, p1) = h
        .req(
            Method::POST,
            &format!("/api/v1/admin/proxies/{loopback_proxy_id}/probe"),
            Some(&admin_tok),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK, "probe A1 failed: {p1}");
    assert_eq!(p1["reachable"], true);
    assert_eq!(p1["openai_reachable"], true);
    assert_eq!(p1["last_exit_ip"], "203.0.113.10");
    assert_eq!(p1["last_quality_grade"], "A");
    assert!(p1["last_quality_score"].as_i64().unwrap() >= 85);
    assert!(p1["last_geo"].as_str().unwrap().contains("AS2914 NTT Residential"));
    let (db_grade, db_ip): (Option<String>, Option<String>) = sqlx::query_as(
        "SELECT last_quality_grade, last_exit_ip FROM proxies WHERE id = $1",
    )
    .bind(loopback_proxy_id)
    .fetch_one(&h.state.db)
    .await
    .unwrap();
    assert_eq!(db_grade.as_deref(), Some("A"));
    assert_eq!(db_ip.as_deref(), Some("203.0.113.10"));

    // Case A2: ipwho.is hosting + ASN-only (no ISP) + OpenAI 200
    {
        let mut c = probe_cfg.lock().await;
        c.primary_body = json!({
            "success": true,
            "ip": "198.51.100.20",
            "country_code": "US",
            "city": "",
            "connection": { "asn": 14061, "type": "hosting" }
        })
        .to_string();
    }
    let (st, p2) = h
        .req(
            Method::POST,
            &format!("/api/v1/admin/proxies/{loopback_proxy_id}/probe"),
            Some(&admin_tok),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(p2["last_exit_ip"], "198.51.100.20");
    assert!(p2["last_quality_score"].as_i64().unwrap() < p1["last_quality_score"].as_i64().unwrap());
    assert!(p2["last_geo"].as_str().unwrap().contains("AS14061"));

    // Case A3: ipwho.is mobile + ISP-only (no ASN) + OpenAI 403 (unreachable)
    {
        let mut c = probe_cfg.lock().await;
        c.primary_body = json!({
            "success": true,
            "ip": "198.51.100.21",
            "country_code": "SG",
            "city": "Singapore",
            "connection": { "isp": "Singtel Mobile", "type": "mobile" }
        })
        .to_string();
        c.openai_status = StatusCode::FORBIDDEN;
    }
    let (st, p3) = h
        .req(
            Method::POST,
            &format!("/api/v1/admin/proxies/{loopback_proxy_id}/probe"),
            Some(&admin_tok),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(p3["openai_reachable"], false);
    assert!(p3["last_geo"].as_str().unwrap().contains("Singtel Mobile"));

    // Case A4: ipwho.is fails -> fallback ipapi.co succeeds (hosting + vpn + region fallback + asn+org)
    {
        let mut c = probe_cfg.lock().await;
        c.primary_body = json!({ "success": false }).to_string();
        c.fallback_status = StatusCode::OK;
        c.fallback_body = json!({
            "ip": "203.0.113.30",
            "country_code": "DE",
            "city": "",
            "region": "Hesse",
            "asn": "AS16509",
            "org": "Amazon AWS Hosting VPN"
        })
        .to_string();
        c.openai_status = StatusCode::OK;
    }
    let (st, p4) = h
        .req(
            Method::POST,
            &format!("/api/v1/admin/proxies/{loopback_proxy_id}/probe"),
            Some(&admin_tok),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(p4["last_exit_ip"], "203.0.113.30");
    assert!(p4["last_geo"].as_str().unwrap().contains("Hesse"));
    assert!(p4["last_geo"].as_str().unwrap().contains("AS16509 Amazon AWS Hosting VPN"));

    // Case A5: fallback ipapi.co mobile/wireless org-only (no asn)
    {
        let mut c = probe_cfg.lock().await;
        c.primary_status = StatusCode::INTERNAL_SERVER_ERROR;
        c.fallback_body = json!({
            "ip": "203.0.113.31",
            "country_code": "GB",
            "city": "London",
            "asn": "",
            "org": "Vodafone Wireless"
        })
        .to_string();
    }
    let (st, p5) = h
        .req(
            Method::POST,
            &format!("/api/v1/admin/proxies/{loopback_proxy_id}/probe"),
            Some(&admin_tok),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(p5["last_geo"].as_str().unwrap().contains("Vodafone Wireless"));

    // Case A6: fallback ipapi.co asn-only (no org)
    {
        let mut c = probe_cfg.lock().await;
        c.fallback_body = json!({
            "ip": "203.0.113.32",
            "country_code": "NL",
            "city": "Amsterdam",
            "asn": "AS12345",
            "org": ""
        })
        .to_string();
    }
    let (st, p6) = h
        .req(
            Method::POST,
            &format!("/api/v1/admin/proxies/{loopback_proxy_id}/probe"),
            Some(&admin_tok),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(p6["last_geo"].as_str().unwrap().contains("AS12345"));

    // Case A7: primary & fallback both fail, OpenAI HEAD 200 -> latency from oai_start
    {
        let mut c = probe_cfg.lock().await;
        c.fallback_status = StatusCode::SERVICE_UNAVAILABLE;
        c.openai_status = StatusCode::OK;
    }
    let (st, p7) = h
        .req(
            Method::POST,
            &format!("/api/v1/admin/proxies/{loopback_proxy_id}/probe"),
            Some(&admin_tok),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(p7["openai_reachable"], true);
    assert!(p7["last_exit_ip"].is_null());

    // Case A8: all 3 fail -> score=0, grade=F, last_geo="代理不可达 / 连接超时"
    {
        let mut c = probe_cfg.lock().await;
        c.openai_status = StatusCode::BAD_GATEWAY;
    }
    let (st, p8) = h
        .req(
            Method::POST,
            &format!("/api/v1/admin/proxies/{loopback_proxy_id}/probe"),
            Some(&admin_tok),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(p8["last_quality_score"], 0);
    assert_eq!(p8["last_quality_grade"], "F");
    assert_eq!(p8["last_geo"], "代理不可达 / 连接超时");

    // Case A9: exhaust remaining quota up to 10 probes/60s -> 11th returns 429 PROXY_PROBE_RATE_LIMITED
    // Above we sent: 1 (private SSRF) + 1 (default app) + 8 (A1..A8) = 10 requests against ratelimit:proxy_probe:{admin}:unknown
    let (st, p_rl) = h
        .req(
            Method::POST,
            &format!("/api/v1/admin/proxies/{loopback_proxy_id}/probe"),
            Some(&admin_tok),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::TOO_MANY_REQUESTS, "11th probe must be rate limited: {p_rl}");
    assert_eq!(p_rl["error"]["code"], "PROXY_PROBE_RATE_LIMITED");

    // =========================================================================
    // PART B: `openai_oauth_exchange` full flow (failure + replay + success + fallback)
    // =========================================================================
    let (st, auth1) = h
        .req(Method::POST, "/api/v1/admin/openai/oauth/url", Some(&admin_tok), Some(json!({})))
        .await;
    assert_eq!(st, StatusCode::OK);
    let state1 = auth1["state"].as_str().unwrap().to_string();

    // Case B1: upstream exchange returns 400 -> evicts pool 0, returns 400 OAUTH_EXCHANGE_FAILED, state consumed (no replay)
    let (st, ex_fail) = h
        .req(
            Method::POST,
            "/api/v1/admin/openai/oauth/exchange",
            Some(&admin_tok),
            Some(json!({
                "name": "OAuthFailAcc",
                "code": "bad-code-1234",
                "state": state1,
                "group_ids": [1]
            })),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "expected exchange failure: {ex_fail}");
    assert_eq!(ex_fail["error"]["code"], "OAUTH_EXCHANGE_FAILED");
    let (st, ex_replay) = h
        .req(
            Method::POST,
            "/api/v1/admin/openai/oauth/exchange",
            Some(&admin_tok),
            Some(json!({
                "name": "OAuthReplayAcc",
                "code": "bad-code-1234",
                "state": state1
            })),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(ex_replay["error"]["code"], "INVALID_OAUTH_STATE");

    // Case B2: full happy path (token + id_token + /subscriptions -> creates account, binds group, writes audit)
    let id_tok_plus = make_mock_openai_id_token(
        Some("oauth-user@example.com"),
        Some("acct_mock_001"),
        Some("user_mock_001"),
        Some("team"),
        future_exp,
    );
    *mock_oauth_state.token_action.lock().await = MockTokenAction::Success(json!({
        "access_token": "ey-access-initial-1",
        "refresh_token": "rt-initial-1",
        "id_token": id_tok_plus,
        "expires_in": 3600,
        "token_type": "Bearer"
    }));
    let (st, auth2) = h
        .req(Method::POST, "/api/v1/admin/openai/oauth/url", Some(&admin_tok), Some(json!({})))
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, ex_ok) = h
        .req(
            Method::POST,
            "/api/v1/admin/openai/oauth/exchange",
            Some(&admin_tok),
            Some(json!({
                "name": "OAuthSuccessAcc",
                "code": "valid-code-5678",
                "state": auth2["state"],
                "priority": 5,
                "concurrency": 12,
                "group_ids": [1]
            })),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "oauth exchange success failed: {ex_ok}");
    let oauth_acc_id = ex_ok["id"].as_i64().unwrap();
    assert_eq!(ex_ok["plan_type"], "plus");
    assert!(ex_ok["subscription_expires_at"].is_string());
    let bound_groups: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM account_groups WHERE account_id = $1 AND group_id = 1",
    )
    .bind(oauth_acc_id)
    .fetch_one(&h.state.db)
    .await
    .unwrap();
    assert_eq!(bound_groups, 1);
    h.state.reload_scheduler_snapshot().await;

    // Case B3: /subscriptions fails -> falls back to id_token plan_type; when id_token lacks plan_type -> "unknown" (R2-222)
    *mock_oauth_state.sub_response.lock().await = (StatusCode::INTERNAL_SERVER_ERROR, json!({}));
    let id_tok_no_plan = make_mock_openai_id_token(
        Some("noplan@example.com"),
        Some("acct_noplan"),
        None,
        None,
        future_exp,
    );
    *mock_oauth_state.token_action.lock().await = MockTokenAction::Success(json!({
        "access_token": "ey-access-noplan",
        "refresh_token": "rt-noplan",
        "id_token": id_tok_no_plan,
        "expires_in": 3600
    }));
    let (st, auth3) = h
        .req(Method::POST, "/api/v1/admin/openai/oauth/url", Some(&admin_tok), Some(json!({})))
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, ex_unknown) = h
        .req(
            Method::POST,
            "/api/v1/admin/openai/oauth/exchange",
            Some(&admin_tok),
            Some(json!({
                "name": "OAuthUnknownPlan",
                "code": "valid-code-noplan",
                "state": auth3["state"]
            })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(ex_unknown["plan_type"], "unknown");
    let unknown_id = ex_unknown["id"].as_i64().unwrap();
    let (def_prio, def_conc): (i32, i32) =
        sqlx::query_as("SELECT priority, concurrency FROM accounts WHERE id = $1")
            .bind(unknown_id)
            .fetch_one(&h.state.db)
            .await
            .unwrap();
    assert_eq!((def_prio, def_conc), (1, 5));

    // =========================================================================
    // PART C: `refresh_account_quota` full flow (200 + plan_type writeback + pre-refresh + 401 retry + 429)
    // =========================================================================
    // Case C1: /wham/usage 200 + /subscriptions returns newer plan_type="pro" -> updates extra & encrypted credentials
    *mock_oauth_state.sub_response.lock().await = (
        StatusCode::OK,
        json!({
            "plan_type": "pro",
            "active_until": (Utc::now() + Duration::days(60)).to_rfc3339()
        }),
    );
    let (st, q1) = h
        .req(
            Method::POST,
            &format!("/api/v1/admin/accounts/{oauth_acc_id}/quota/refresh"),
            Some(&admin_tok),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK, "refresh_account_quota C1 failed: {q1}");
    assert_eq!(q1["quota"]["five_hour_used_percent"], 15.0);
    assert_eq!(q1["quota"]["seven_day_used_percent"], 25.0);
    h.state.reload_scheduler_snapshot().await;
    assert_eq!(
        h.state.snapshots.load().by_id.get(&oauth_acc_id).unwrap().plan_type(),
        Some("pro"),
        "R2-237: updated plan_type from /subscriptions must be persisted into encrypted credentials"
    );

    // Case C2: First /wham/usage returns 401 -> triggers refresh_and_persist_oauth_token -> retries /wham/usage with new token
    let id_tok_refreshed = make_mock_openai_id_token(
        Some("refreshed@example.com"),
        Some("acct_refreshed_002"),
        Some("user_refreshed_002"),
        Some("team"),
        future_exp,
    );
    *mock_oauth_state.token_action.lock().await = MockTokenAction::Success(json!({
        "access_token": "ey-access-after-401",
        "refresh_token": "rt-after-401",
        "id_token": id_tok_refreshed,
        "expires_in": 3600
    }));
    {
        let mut q = mock_oauth_state.wham_queue.lock().await;
        q.push_back((StatusCode::UNAUTHORIZED, json!({"detail": "token expired"})));
        q.push_back((
            StatusCode::OK,
            json!({
                "plan_type": "team",
                "rate_limit": {
                    "primary_window": { "used_percent": 42.0, "limit_window_seconds": 18000, "reset_after_seconds": 1800 },
                    "secondary_window": { "used_percent": 55.0, "limit_window_seconds": 604800, "reset_after_seconds": 86400 }
                }
            }),
        ));
    }
    mock_oauth_state.wham_seen_auth.lock().await.clear();
    let (st, q2) = h
        .req(
            Method::POST,
            &format!("/api/v1/admin/accounts/{oauth_acc_id}/quota/refresh"),
            Some(&admin_tok),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK, "401 retry refresh-quota failed: {q2}");
    assert_eq!(q2["quota"]["five_hour_used_percent"], 42.0);
    {
        let seen = mock_oauth_state.wham_seen_auth.lock().await;
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[1], "Bearer ey-access-after-401");
    }

    // Case C3: Near-expiry token_expires_at (< 5m) triggers proactive pre-refresh before /wham/usage
    {
        let expiring_creds = json!({
            "access_token": "ey-about-to-expire",
            "refresh_token": "rt-pre-refresh",
            "token_expires_at": (Utc::now() + Duration::seconds(60)).to_rfc3339(),
            "chatgpt_account_id": "acct_old"
        });
        let enc = encrypt_secret(h.state.aes_key_ref(), &expiring_creds.to_string()).unwrap();
        sqlx::query("UPDATE accounts SET credentials_encrypted = $2 WHERE id = $1")
            .bind(oauth_acc_id)
            .bind(&enc)
            .execute(&h.state.db)
            .await
            .unwrap();
        h.state.reload_scheduler_snapshot().await;
    }
    *mock_oauth_state.token_action.lock().await = MockTokenAction::Success(json!({
        "access_token": "ey-pre-refreshed-tok",
        "refresh_token": "rt-pre-refreshed-2",
        "expires_in": 7200
    }));
    mock_oauth_state.wham_seen_auth.lock().await.clear();
    let (st, q3) = h
        .req(
            Method::POST,
            &format!("/api/v1/admin/accounts/{oauth_acc_id}/quota/refresh"),
            Some(&admin_tok),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK, "pre-refresh quota failed: {q3}");
    assert_eq!(
        mock_oauth_state.wham_seen_auth.lock().await.as_slice(),
        &["Bearer ey-pre-refreshed-tok"]
    );

    // Case C4: 401 when OAuth refresh is permanently rejected -> returns original error; non-401 500 -> no refresh
    *mock_oauth_state.token_action.lock().await = MockTokenAction::Status(
        StatusCode::BAD_REQUEST,
        json!({"error": "invalid_grant"}).to_string(),
    );
    mock_oauth_state
        .wham_queue
        .lock()
        .await
        .push_back((StatusCode::UNAUTHORIZED, json!({"detail": "unauthorized"})));
    let (st, _) = h
        .req(
            Method::POST,
            &format!("/api/v1/admin/accounts/{oauth_acc_id}/quota/refresh"),
            Some(&admin_tok),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);

    let hits_before_500 = mock_oauth_state.token_hits.load(Ordering::SeqCst);
    mock_oauth_state
        .wham_queue
        .lock()
        .await
        .push_back((StatusCode::INTERNAL_SERVER_ERROR, json!({"detail": "boom"})));
    let (st, _) = h
        .req(
            Method::POST,
            &format!("/api/v1/admin/accounts/{oauth_acc_id}/quota/refresh"),
            Some(&admin_tok),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        mock_oauth_state.token_hits.load(Ordering::SeqCst),
        hits_before_500,
        "Non-401 wham error must not trigger OAuth refresh"
    );

    // Case C5: 30/60s rate limit -> 429 QUOTA_REFRESH_RATE_LIMITED
    // Above C1..C4 used 5 requests; send 25 more (total 30), then 31st MUST return 429
    for _ in 0..25 {
        let (st, _) = h
            .req(
                Method::POST,
                &format!("/api/v1/admin/accounts/{oauth_acc_id}/quota/refresh"),
                Some(&admin_tok),
                None,
            )
            .await;
        assert_eq!(st, StatusCode::OK);
    }
    let (st, rl_quota) = h
        .req(
            Method::POST,
            &format!("/api/v1/admin/accounts/{oauth_acc_id}/quota/refresh"),
            Some(&admin_tok),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::TOO_MANY_REQUESTS, "31st quota refresh must hit 429: {rl_quota}");
    assert_eq!(rl_quota["error"]["code"], "QUOTA_REFRESH_RATE_LIMITED");

    // =========================================================================
    // PART D: `state.rs` OAuth refresh + CAS + Drop lock guard + edge helpers
    // =========================================================================
    // D1: Refresh without plan_type (SQL branch without `extra || ...`)
    *mock_oauth_state.token_action.lock().await = MockTokenAction::Success(json!({
        "access_token": "ey-no-plan-refresh",
        "refresh_token": "rt-no-plan-refresh",
        "expires_in": 3600
    }));
    match h.state.refresh_and_persist_oauth_token(oauth_acc_id).await {
        OAuthRefreshOutcome::Refreshed(t) => assert_eq!(t, "ey-no-plan-refresh"),
        OAuthRefreshOutcome::InProgressOrTransient(_) => {
            panic!("expected Refreshed without plan_type, got InProgressOrTransient")
        }
        OAuthRefreshOutcome::PermanentlyRejected(_) => {
            panic!("expected Refreshed without plan_type, got PermanentlyRejected")
        }
    }

    // D2: Permanent rejection (OAUTH_REFRESH_REJECTED) vs transient 503
    *mock_oauth_state.token_action.lock().await = MockTokenAction::Status(
        StatusCode::BAD_REQUEST,
        json!({"error": "invalid_grant"}).to_string(),
    );
    assert!(matches!(
        h.state.refresh_and_persist_oauth_token(oauth_acc_id).await,
        OAuthRefreshOutcome::PermanentlyRejected(_)
    ));
    *mock_oauth_state.token_action.lock().await = MockTokenAction::Status(
        StatusCode::SERVICE_UNAVAILABLE,
        "upstream overloaded".to_string(),
    );
    assert!(matches!(
        h.state.refresh_and_persist_oauth_token(oauth_acc_id).await,
        OAuthRefreshOutcome::InProgressOrTransient(_)
    ));

    // D3: CAS rows_affected == 0 where another writer rotated access_token -> returns Refreshed(latest)
    *mock_oauth_state.token_action.lock().await = MockTokenAction::MutateDbBeforeSuccess {
        account_id: oauth_acc_id,
        db: h.state.db.clone(),
        aes_key: *h.state.aes_key_ref(),
        new_creds_json: json!({
            "access_token": "ey-concurrent-winner",
            "refresh_token": "rt-concurrent-winner"
        })
        .to_string(),
        response: json!({
            "access_token": "ey-loser-token",
            "refresh_token": "rt-loser",
            "expires_in": 3600
        }),
    };
    match h.state.refresh_and_persist_oauth_token(oauth_acc_id).await {
        OAuthRefreshOutcome::Refreshed(t) => assert_eq!(t, "ey-concurrent-winner"),
        OAuthRefreshOutcome::InProgressOrTransient(_) => {
            panic!("expected CAS Refreshed(concurrent-winner), got InProgressOrTransient")
        }
        OAuthRefreshOutcome::PermanentlyRejected(_) => {
            panic!("expected CAS Refreshed(concurrent-winner), got PermanentlyRejected")
        }
    }

    // D4: CAS rows_affected == 0 where DB ciphertext changed (fresh AES nonce) with SAME access_token -> InProgressOrTransient
    *mock_oauth_state.token_action.lock().await = MockTokenAction::MutateDbBeforeSuccess {
        account_id: oauth_acc_id,
        db: h.state.db.clone(),
        aes_key: *h.state.aes_key_ref(),
        new_creds_json: json!({
            "access_token": "ey-concurrent-winner",
            "refresh_token": "rt-concurrent-winner"
        })
        .to_string(),
        response: json!({
            "access_token": "ey-another-loser",
            "refresh_token": "rt-another-loser",
            "expires_in": 3600
        }),
    };
    assert!(matches!(
        h.state.refresh_and_persist_oauth_token(oauth_acc_id).await,
        OAuthRefreshOutcome::InProgressOrTransient(msg) if msg.contains("concurrently")
    ));

    // D5: R2-194 detached refresh survives caller abort AND concurrent waiter observes rotated token (`!locked` branch)
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    *mock_oauth_state.token_action.lock().await = MockTokenAction::HoldUntilNotified {
        entered: entered.clone(),
        release: release.clone(),
        response: json!({
            "access_token": "ey-detached-rotated-tok",
            "refresh_token": "rt-detached-rotated",
            "expires_in": 3600
        }),
    };
    let st_detached = h.state.clone();
    let caller_task = tokio::spawn(async move {
        st_detached.refresh_and_persist_oauth_token(oauth_acc_id).await
    });
    entered.notified().await;
    // Lock MUST currently be held in Redis; spawn a second concurrent refresher that enters the `!locked` waiter loop
    assert!(
        !acquire_oauth_refresh_lock(&h.state.redis, oauth_acc_id, "probe-held")
            .await
            .unwrap(),
        "OAuth refresh lock must be held while refresh is in flight"
    );
    let st_waiter = h.state.clone();
    let waiter_task = tokio::spawn(async move {
        st_waiter.refresh_and_persist_oauth_token(oauth_acc_id).await
    });
    // Abort caller #1 (simulates client TCP disconnect): detached inner task MUST still persist once upstream responds!
    caller_task.abort();
    let _ = caller_task.await;
    // Release upstream response so detached task persists new token and releases lock
    release.notify_one();
    // Waiter #2 polls snapshot / DB `updated_at` and MUST receive `Refreshed("ey-detached-rotated-tok")`
    match waiter_task.await.unwrap() {
        OAuthRefreshOutcome::Refreshed(t) => assert_eq!(t, "ey-detached-rotated-tok"),
        OAuthRefreshOutcome::InProgressOrTransient(_) => {
            panic!("Expected concurrent waiter to observe detached rotation, got InProgressOrTransient")
        }
        OAuthRefreshOutcome::PermanentlyRejected(_) => {
            panic!("Expected concurrent waiter to observe detached rotation, got PermanentlyRejected")
        }
    }
    // Verify lock is now released in Redis
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
    loop {
        if acquire_oauth_refresh_lock(&h.state.redis, oauth_acc_id, "probe-after-detached")
            .await
            .unwrap()
        {
            let _ = release_oauth_refresh_lock(&h.state.redis, oauth_acc_id, "probe-after-detached")
                .await;
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "Detached refresh did not release Redis lock within 3s"
        );
        tokio::task::yield_now().await;
    }

    // D6: Pre-condition rejection branches in execute_locked_oauth_refresh
    // (a) Nonexistent account
    assert!(matches!(
        h.state.refresh_and_persist_oauth_token(999_999).await,
        OAuthRefreshOutcome::InProgressOrTransient(msg) if msg.contains("not found")
    ));
    // (b) Disabled account
    sqlx::query("UPDATE accounts SET status = 'disabled' WHERE id = $1")
        .bind(oauth_acc_id)
        .execute(&h.state.db)
        .await
        .unwrap();
    assert!(matches!(
        h.state.refresh_and_persist_oauth_token(oauth_acc_id).await,
        OAuthRefreshOutcome::InProgressOrTransient(msg) if msg.contains("disabled")
    ));
    sqlx::query("UPDATE accounts SET status = 'active' WHERE id = $1")
        .bind(oauth_acc_id)
        .execute(&h.state.db)
        .await
        .unwrap();
    // (c) Corrupted ciphertext
    let orig_enc: String = sqlx::query_scalar("SELECT credentials_encrypted FROM accounts WHERE id = $1")
        .bind(oauth_acc_id)
        .fetch_one(&h.state.db)
        .await
        .unwrap();
    sqlx::query("UPDATE accounts SET credentials_encrypted = 'not-valid-ciphertext' WHERE id = $1")
        .bind(oauth_acc_id)
        .execute(&h.state.db)
        .await
        .unwrap();
    assert!(matches!(
        h.state.refresh_and_persist_oauth_token(oauth_acc_id).await,
        OAuthRefreshOutcome::PermanentlyRejected(msg) if msg.contains("decrypted")
    ));
    // (d) Malformed JSON credentials
    let bad_json_enc = encrypt_secret(h.state.aes_key_ref(), "not-json{{{").unwrap();
    sqlx::query("UPDATE accounts SET credentials_encrypted = $2 WHERE id = $1")
        .bind(oauth_acc_id)
        .bind(&bad_json_enc)
        .execute(&h.state.db)
        .await
        .unwrap();
    assert!(matches!(
        h.state.refresh_and_persist_oauth_token(oauth_acc_id).await,
        OAuthRefreshOutcome::PermanentlyRejected(msg) if msg.contains("malformed")
    ));
    // (e) Missing refresh_token
    let no_rt_enc = encrypt_secret(h.state.aes_key_ref(), r#"{"access_token":"only-at"}"#).unwrap();
    sqlx::query("UPDATE accounts SET credentials_encrypted = $2 WHERE id = $1")
        .bind(oauth_acc_id)
        .bind(&no_rt_enc)
        .execute(&h.state.db)
        .await
        .unwrap();
    assert!(matches!(
        h.state.refresh_and_persist_oauth_token(oauth_acc_id).await,
        OAuthRefreshOutcome::PermanentlyRejected(msg) if msg.contains("no refresh_token")
    ));
    // (f) Assigned disabled proxy -> fail-closed InProgressOrTransient (R2-194)
    let disabled_proxy_id: i64 = sqlx::query_scalar(
        "INSERT INTO proxies (name, protocol, host, port, status, password_encrypted, max_accounts) VALUES ('BadPwDisabled', 'http', '203.0.113.99', 8080, 'disabled', 'bad-enc-pw', 5) RETURNING id",
    )
    .fetch_one(&h.state.db)
    .await
    .unwrap();
    sqlx::query("UPDATE accounts SET credentials_encrypted = $2, proxy_id = $3 WHERE id = $1")
        .bind(oauth_acc_id)
        .bind(&orig_enc)
        .bind(disabled_proxy_id)
        .execute(&h.state.db)
        .await
        .unwrap();
    assert!(matches!(
        h.state.refresh_and_persist_oauth_token(oauth_acc_id).await,
        OAuthRefreshOutcome::InProgressOrTransient(msg) if msg.contains("proxy")
    ));
    // Also cover `load_active_proxy_from_db` error branches (not found, disabled, corrupted password on active proxy)
    assert!(h.state.load_active_proxy_from_db(999_999).await.is_err());
    assert!(h.state.load_active_proxy_from_db(disabled_proxy_id).await.is_err());
    sqlx::query("UPDATE proxies SET status = 'active' WHERE id = $1")
        .bind(disabled_proxy_id)
        .execute(&h.state.db)
        .await
        .unwrap();
    assert!(h.state.load_active_proxy_from_db(disabled_proxy_id).await.is_err());

    // D7: `sync_user_quota_decimals_in_place` overflow guard (state.rs:294-295)
    h.state
        .sync_user_quota_decimals_in_place(1, Some(Decimal::MAX), None, None, None)
        .await;

    proxy_task.abort();
    probe_task.abort();
    oauth_task.abort();
}

#[tokio::test]
async fn test_admin_round2_pure_local_validation_and_edge_branches() {
    let h = AdminHarness::new().await;
    let (admin_tok, admin_id) = h.admin_login().await;

    // -------------------------------------------------------------------------
    // 1. Groups & `validate_model_allowlist_value` + `update_group` edge matrix
    // -------------------------------------------------------------------------
    let (st, g1) = h
        .req(Method::POST, "/api/v1/admin/groups", Some(&admin_tok), Some(json!({ "name": "R2PoolA" })))
        .await;
    assert_eq!(st, StatusCode::OK);
    let g1_id = g1["id"].as_i64().unwrap();
    let (st, g2) = h
        .req(Method::POST, "/api/v1/admin/groups", Some(&admin_tok), Some(json!({ "name": "R2PoolB" })))
        .await;
    assert_eq!(st, StatusCode::OK);
    let g2_id = g2["id"].as_i64().unwrap();

    // Invalid model_allowlist shapes / length / NUL / >500 entries
    for bad_al in [
        json!("not-an-object"),
        json!({ "enabled": true, "models": ["a".repeat(129)] }),
        json!({ "enabled": true, "models": ["gpt\x00bad"] }),
        json!({ "enabled": true, "models": (0..501).map(|i| format!("m-{i}")).collect::<Vec<_>>() }),
    ] {
        let (st, v) = h
            .req(
                Method::PUT,
                &format!("/api/v1/admin/groups/{g1_id}"),
                Some(&admin_tok),
                Some(json!({ "model_allowlist": bad_al })),
            )
            .await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "expected allowlist rejection: {v}");
    }
    // Invalid status, rate_multiplier, rpm_limit=0, duplicate name, 404
    let (st, _) = h
        .req(Method::PUT, "/api/v1/admin/groups/999999", Some(&admin_tok), Some(json!({ "name": "Nope" })))
        .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    let (st, v) = h
        .req(Method::PUT, &format!("/api/v1/admin/groups/{g1_id}"), Some(&admin_tok), Some(json!({ "status": "paused" })))
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"]["code"], "INVALID_STATUS");
    let (st, _) = h
        .req(Method::PUT, &format!("/api/v1/admin/groups/{g1_id}"), Some(&admin_tok), Some(json!({ "rate_multiplier": "-1" })))
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    let (st, _) = h
        .req(Method::PUT, &format!("/api/v1/admin/groups/{g1_id}"), Some(&admin_tok), Some(json!({ "rpm_limit": 0 })))
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    let (st, v) = h
        .req(Method::PUT, &format!("/api/v1/admin/groups/{g1_id}"), Some(&admin_tok), Some(json!({ "name": "R2PoolB" })))
        .await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(v["error"]["code"], "GROUP_ALREADY_EXISTS");

    // -------------------------------------------------------------------------
    // 2. Proxies & `create_proxy` / `update_proxy` 3-hop cycle + credentials + tri-state matrix
    // -------------------------------------------------------------------------
    for (bad_create_proxy, expected_code) in [
        (json!({ "name": "BadPort", "protocol": "http", "host": "1.1.1.1", "port": 0 }), "INVALID_PROXY_PORT"),
        (json!({ "name": "BadProto", "protocol": "ftp", "host": "1.1.1.1", "port": 8080 }), "INVALID_PROXY_PROTOCOL"),
        (json!({ "name": "BadFb", "protocol": "http", "host": "1.1.1.1", "port": 8080, "fallback_mode": "unknown" }), "INVALID_FALLBACK_MODE"),
        (json!({ "name": "NoBackup", "protocol": "http", "host": "1.1.1.1", "port": 8080, "fallback_mode": "proxy" }), "BACKUP_PROXY_REQUIRED"),
        (json!({ "name": "MissingBackup", "protocol": "http", "host": "1.1.1.1", "port": 8080, "fallback_mode": "proxy", "backup_proxy_id": 999999 }), "BACKUP_PROXY_NOT_FOUND"),
        (json!({ "name": "LongPw", "protocol": "http", "host": "1.1.1.1", "port": 8080, "password": "p".repeat(257) }), "INVALID_PROXY_CREDENTIALS"),
    ] {
        let (st, v) = h
            .req(Method::POST, "/api/v1/admin/proxies", Some(&admin_tok), Some(bad_create_proxy))
            .await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "create_proxy expected {expected_code}, got {v}");
        assert_eq!(v["error"]["code"], expected_code);
    }

    let p_a: i64 = sqlx::query_scalar(
        "INSERT INTO proxies (name, protocol, host, port, status, max_accounts) VALUES ('CycleA', 'http', '203.0.113.41', 8080, 'active', 5) RETURNING id",
    )
    .fetch_one(&h.state.db)
    .await
    .unwrap();
    let p_b: i64 = sqlx::query_scalar(
        "INSERT INTO proxies (name, protocol, host, port, status, max_accounts) VALUES ('CycleB', 'http', '203.0.113.42', 8080, 'active', 5) RETURNING id",
    )
    .fetch_one(&h.state.db)
    .await
    .unwrap();
    let p_c: i64 = sqlx::query_scalar(
        "INSERT INTO proxies (name, protocol, host, port, status, max_accounts) VALUES ('CycleC', 'http', '203.0.113.43', 8080, 'active', 5) RETURNING id",
    )
    .fetch_one(&h.state.db)
    .await
    .unwrap();
    let p_dis: i64 = sqlx::query_scalar(
        "INSERT INTO proxies (name, protocol, host, port, status, max_accounts) VALUES ('DisabledP', 'http', '203.0.113.44', 8080, 'disabled', 5) RETURNING id",
    )
    .fetch_one(&h.state.db)
    .await
    .unwrap();

    // Validation failures on update_proxy
    let (st, _) = h
        .req(Method::PUT, "/api/v1/admin/proxies/999999", Some(&admin_tok), Some(json!({ "name": "X" })))
        .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    let (st, _) = h
        .req(Method::PUT, "/api/v1/admin/proxies/999999", Some(&admin_tok), Some(json!({ "port": 8081 })))
        .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    for (payload, expected_code) in [
        (json!({ "port": 0 }), "INVALID_PROXY_PORT"),
        (json!({ "protocol": "ftp" }), "INVALID_PROXY_PROTOCOL"),
        (json!({ "status": "broken" }), "INVALID_STATUS"),
        (json!({ "fallback_mode": "random" }), "INVALID_FALLBACK_MODE"),
        (json!({ "fallback_mode": "proxy", "backup_proxy_id": null }), "BACKUP_PROXY_REQUIRED"),
        (json!({ "fallback_mode": "proxy", "backup_proxy_id": p_a }), "BACKUP_PROXY_CYCLE"),
        (json!({ "fallback_mode": "proxy", "backup_proxy_id": p_dis }), "BACKUP_PROXY_NOT_FOUND"),
        (json!({ "password": "x".repeat(257) }), "INVALID_PROXY_CREDENTIALS"),
    ] {
        let (st, v) = h
            .req(Method::PUT, &format!("/api/v1/admin/proxies/{p_a}"), Some(&admin_tok), Some(payload))
            .await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "expected {expected_code}, got {v}");
        assert_eq!(v["error"]["code"], expected_code);
    }
    // 3-hop cycle detection: A -> B, B -> C, then C -> A MUST fail with BACKUP_PROXY_CYCLE!
    let (st, _) = h
        .req(Method::PUT, &format!("/api/v1/admin/proxies/{p_a}"), Some(&admin_tok), Some(json!({ "fallback_mode": "proxy", "backup_proxy_id": p_b })))
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = h
        .req(Method::PUT, &format!("/api/v1/admin/proxies/{p_b}"), Some(&admin_tok), Some(json!({ "fallback_mode": "proxy", "backup_proxy_id": p_c })))
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, v) = h
        .req(Method::PUT, &format!("/api/v1/admin/proxies/{p_c}"), Some(&admin_tok), Some(json!({ "fallback_mode": "proxy", "backup_proxy_id": p_a })))
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"]["code"], "BACKUP_PROXY_CYCLE");

    // Username / password / expires_at tri-states & duplicate name
    let exp_future = (Utc::now() + Duration::days(15)).to_rfc3339();
    let (st, _) = h
        .req(
            Method::PUT,
            &format!("/api/v1/admin/proxies/{p_c}"),
            Some(&admin_tok),
            Some(json!({
                "username": "u_proxy",
                "password": "p_secret",
                "expires_at": exp_future
            })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = h
        .req(
            Method::PUT,
            &format!("/api/v1/admin/proxies/{p_c}"),
            Some(&admin_tok),
            Some(json!({ "username": "   ", "password": "", "expires_at": null })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = h
        .req(
            Method::PUT,
            &format!("/api/v1/admin/proxies/{p_c}"),
            Some(&admin_tok),
            Some(json!({ "username": null, "password": null })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = h
        .req(Method::PUT, &format!("/api/v1/admin/proxies/{p_c}"), Some(&admin_tok), Some(json!({ "name": "CycleC_Renamed", "clear_password": true })))
        .await;
    assert_eq!(st, StatusCode::OK);

    // -------------------------------------------------------------------------
    // 3. `create_account`, `sanitize_account_extra`, `update_account`, `list_accounts` L1 cache
    // -------------------------------------------------------------------------
    for (bad_acc, expected_code) in [
        (json!({ "name": "BadType", "auth_type": "magic", "credentials": {"api_key": "sk-1"} }), "INVALID_AUTH_TYPE"),
        (json!({ "name": "BadCreds", "auth_type": "apikey", "credentials": "not-obj" }), "INVALID_CREDENTIALS"),
        (json!({ "name": "BigCreds", "auth_type": "apikey", "credentials": {"pad": "x".repeat(66_000)} }), "CREDENTIALS_TOO_LARGE"),
        (json!({ "name": "BadProxy", "auth_type": "apikey", "credentials": {"api_key": "sk-1"}, "proxy_id": p_dis }), "PROXY_NOT_FOUND"),
        (json!({ "name": "BadExtra1", "auth_type": "apikey", "credentials": {"api_key": "sk-1"}, "extra": {"codex_cli_only": "yes"} }), "INVALID_EXTRA"),
        (json!({ "name": "BadExtra2", "auth_type": "apikey", "credentials": {"api_key": "sk-1"}, "extra": {"auto_pause_5h_threshold": 120} }), "INVALID_EXTRA"),
        (json!({ "name": "BadExtra3", "auth_type": "apikey", "credentials": {"api_key": "sk-1"}, "extra": {"auto_pause_7d_threshold": "bad"} }), "INVALID_EXTRA"),
        (json!({ "name": "BadExtra4", "auth_type": "apikey", "credentials": {"api_key": "sk-1"}, "extra": {"codex_fingerprint_mode": 42} }), "INVALID_FINGERPRINT_MODE"),
        (json!({ "name": "BadExtra5", "auth_type": "apikey", "credentials": {"api_key": "sk-1"}, "extra": {"codex_fingerprint_mode": "invalid"} }), "INVALID_FINGERPRINT_MODE"),
        (json!({ "name": "BadExtra6", "auth_type": "apikey", "credentials": {"api_key": "sk-1"}, "extra": {"codex_device_id": 123} }), "INVALID_DEVICE_ID"),
        (json!({ "name": "BadExtra7", "auth_type": "apikey", "credentials": {"api_key": "sk-1"}, "extra": {"codex_device_id": "bad id !@#"} }), "INVALID_DEVICE_ID"),
        (json!({ "name": "BadExtra8", "auth_type": "apikey", "credentials": {"api_key": "sk-1"}, "extra": {"model_mapping": "nope"} }), "INVALID_MODEL_MAPPING"),
        (json!({ "name": "BadExtra9", "auth_type": "apikey", "credentials": {"api_key": "sk-1"}, "extra": {"model_mapping": {"gpt-5": ""}} }), "INVALID_MODEL_MAPPING"),
        (json!({ "name": "BadExtra10", "auth_type": "apikey", "credentials": {"api_key": "sk-1"}, "extra": {"unknown_secret": 1} }), "UNKNOWN_EXTRA_KEY"),
        (json!({ "name": "BadExtra11", "auth_type": "apikey", "credentials": {"api_key": "sk-1"}, "extra": {"model_mapping": {"k": "v".repeat(17_000)}} }), "EXTRA_TOO_LARGE"),
    ] {
        let (st, v) = h.req(Method::POST, "/api/v1/admin/accounts", Some(&admin_tok), Some(bad_acc)).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "expected {expected_code}, got {v}");
        assert_eq!(v["error"]["code"], expected_code);
    }

    // Valid account with rich extra (codex_device_id, model_mapping, codex_fingerprint_mode, subscription_expires_at)
    let (st, acc_r) = h
        .req(
            Method::POST,
            "/api/v1/admin/accounts",
            Some(&admin_tok),
            Some(json!({
                "name": "RichAccountR2",
                "auth_type": "oauth",
                "credentials": {
                    "access_token": "tok-rich",
                    "subscription_expires_at": (Utc::now() + Duration::days(10)).to_rfc3339()
                },
                "extra": {
                    "codex_cli_only": true,
                    "auto_pause_5h_threshold": 80.0,
                    "codex_fingerprint_mode": "session",
                    "codex_device_id": "dev-abcdef-0123456789",
                    "model_mapping": { "gpt-5": "gpt-5.4" }
                },
                "proxy_id": p_a,
                "group_ids": [g1_id]
            })),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "create rich account failed: {acc_r}");
    let rich_acc_id = acc_r["id"].as_i64().unwrap();

    // Bind & unbind accounts via `update_group`
    let (st, _) = h
        .req(
            Method::PUT,
            &format!("/api/v1/admin/groups/{g2_id}"),
            Some(&admin_tok),
            Some(json!({
                "account_ids": [rich_acc_id],
                "model_allowlist": { "enabled": true, "models": ["gpt-5.4", " ", "gpt-5.4"] }
            })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = h
        .req(Method::PUT, &format!("/api/v1/admin/groups/{g2_id}"), Some(&admin_tok), Some(json!({ "account_ids": [] })))
        .await;
    assert_eq!(st, StatusCode::OK);

    // `update_account` validation errors + proxy change + threshold/fingerprint tri-states + expires_at + disabled
    let (st, _) = h
        .req(Method::PUT, "/api/v1/admin/accounts/999999", Some(&admin_tok), Some(json!({ "name": "No" })))
        .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    for (payload, expected_code) in [
        (json!({ "status": "weird" }), "INVALID_STATUS"),
        (json!({ "rate_multiplier": "0" }), "INVALID_MULTIPLIER"),
        (json!({ "auto_pause_5h_threshold": -5.0 }), "INVALID_QUOTA_THRESHOLD"),
        (json!({ "auto_pause_7d_threshold": 150.0 }), "INVALID_QUOTA_THRESHOLD"),
        (json!({ "codex_fingerprint_mode": "quantum" }), "INVALID_FINGERPRINT_MODE"),
        (json!({ "proxy_id": p_b, "confirm_proxy_change": false }), "PROXY_CHANGE_CONFIRMATION_REQUIRED"),
        (json!({ "proxy_id": p_dis, "confirm_proxy_change": true }), "PROXY_NOT_FOUND"),
    ] {
        let (st, v) = h
            .req(Method::PUT, &format!("/api/v1/admin/accounts/{rich_acc_id}"), Some(&admin_tok), Some(payload))
            .await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "expected {expected_code}, got {v}");
        assert_eq!(v["error"]["code"], expected_code);
    }
    // Apply valid updates: change proxy to p_b, set thresholds & fingerprint="full", rebind groups, set & clear expires_at, disable
    let (st, _) = h
        .req(
            Method::PUT,
            &format!("/api/v1/admin/accounts/{rich_acc_id}"),
            Some(&admin_tok),
            Some(json!({
                "name": "RichAccountR2_Upd",
                "proxy_id": p_b,
                "confirm_proxy_change": true,
                "codex_cli_only": false,
                "auto_pause_5h_threshold": 75.0,
                "auto_pause_7d_threshold": 85.0,
                "codex_fingerprint_mode": "full",
                "group_ids": [g1_id, g2_id],
                "expires_at": (Utc::now() - Duration::hours(1)).to_rfc3339(),
                "auto_pause_on_expired": true
            })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    // Reset status on expired account MUST fail 409 ACCOUNT_EXPIRED
    let (st, v) = h
        .req(Method::POST, &format!("/api/v1/admin/accounts/{rich_acc_id}/reset-status"), Some(&admin_tok), None)
        .await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(v["error"]["code"], "ACCOUNT_EXPIRED");
    let (st, _) = h
        .req(Method::POST, "/api/v1/admin/accounts/999999/reset-status", Some(&admin_tok), None)
        .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    // Clear thresholds/fingerprint/expires_at/groups and disable
    let (st, _) = h
        .req(
            Method::PUT,
            &format!("/api/v1/admin/accounts/{rich_acc_id}"),
            Some(&admin_tok),
            Some(json!({
                "auto_pause_5h_threshold": null,
                "auto_pause_7d_threshold": null,
                "codex_fingerprint_mode": null,
                "expires_at": null,
                "group_ids": [],
                "status": "disabled"
            })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    // `list_accounts`: insert usage_log row so 90d aggregation runs, then call twice to hit `account_usage_l1`
    h.state.reload_scheduler_snapshot().await;
    h.state.account_usage_l1.invalidate_all();
    let (st, k_adm) = h
        .req(Method::POST, "/api/v1/me/keys", Some(&admin_tok), Some(json!({ "name": "AccUsageKey" })))
        .await;
    assert_eq!(st, StatusCode::OK);
    sqlx::query(
        r#"
        INSERT INTO usage_logs (
            request_id, user_id, api_key_id, account_id, group_id,
            model, requested_model, upstream_model, inbound_endpoint, upstream_endpoint,
            stream, input_tokens, output_tokens, cache_read_tokens,
            total_cost, actual_cost, account_cost, duration_ms, first_token_ms
        ) VALUES ('req_acc_l1', $1, $2, $3, 1, 'gpt-5.4', 'gpt-5.4', 'gpt-5.4', '/v1/responses', '/v1/responses', true, 100, 50, 20, 0.01, 0.01, 0.01, 100, 50)
        "#,
    )
    .bind(admin_id)
    .bind(k_adm["id"].as_i64().unwrap())
    .bind(rich_acc_id)
    .execute(&h.state.db)
    .await
    .unwrap();
    let (st, list1) = h.req(Method::GET, "/api/v1/admin/accounts", Some(&admin_tok), None).await;
    assert_eq!(st, StatusCode::OK);
    let found1 = list1["accounts"].as_array().unwrap().iter().find(|a| a["id"] == rich_acc_id).unwrap();
    assert_eq!(found1["proxy_name"], "CycleB");
    assert_eq!(found1["local_usage"]["requests"], 1);
    // Second call hits `account_usage_l1` cache directly
    let (st, list2) = h.req(Method::GET, "/api/v1/admin/accounts", Some(&admin_tok), None).await;
    assert_eq!(st, StatusCode::OK);
    let found2 = list2["accounts"].as_array().unwrap().iter().find(|a| a["id"] == rich_acc_id).unwrap();
    assert_eq!(found2["local_usage"]["requests"], 1);

    // -------------------------------------------------------------------------
    // 4. `update_team`, `approve_team_member`, `reassign_user_team`, `set_user_system_role`, `delete_user`, `admin_update_key_status`
    // -------------------------------------------------------------------------
    let (st, t1) = h
        .req(
            Method::POST,
            "/api/v1/admin/teams",
            Some(&admin_tok),
            Some(json!({
                "name": "R2TeamOne",
                "join_policy": "approval",
                "default_group_id": g1_id,
                "group_ids": [g1_id],
                "default_quota_1d": "10",
                "default_concurrency": 6
            })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let t1_id = t1["id"].as_i64().unwrap();
    let (st, t2) = h
        .req(
            Method::POST,
            "/api/v1/admin/teams",
            Some(&admin_tok),
            Some(json!({ "name": "R2TeamTwo", "join_policy": "open", "default_group_id": g2_id, "group_ids": [g2_id] })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let t2_id = t2["id"].as_i64().unwrap();
    let (st, t_nopool) = h
        .req(
            Method::POST,
            "/api/v1/admin/teams",
            Some(&admin_tok),
            Some(json!({ "name": "R2TeamNoPool", "join_policy": "open" })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let t_nopool_id = t_nopool["id"].as_i64().unwrap();
    let (st, t_dis) = h
        .req(
            Method::POST,
            "/api/v1/admin/teams",
            Some(&admin_tok),
            Some(json!({ "name": "R2TeamDisabled", "join_policy": "open" })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let t_dis_id = t_dis["id"].as_i64().unwrap();
    let (st, _) = h
        .req(Method::PUT, &format!("/api/v1/admin/teams/{t_dis_id}"), Some(&admin_tok), Some(json!({ "status": "disabled" })))
        .await;
    assert_eq!(st, StatusCode::OK);

    // `update_team` validation matrix
    let (st, _) = h
        .req(Method::PUT, "/api/v1/admin/teams/999999", Some(&admin_tok), Some(json!({ "name": "X" })))
        .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    for (payload, expected_code) in [
        (json!({ "status": "paused" }), "INVALID_STATUS"),
        (json!({ "join_policy": "magic" }), "INVALID_JOIN_POLICY"),
        (json!({ "join_policy": "join_code" }), "JOIN_CODE_REQUIRED"),
        (json!({ "default_group_id": 999999 }), "GROUP_NOT_FOUND"),
        (json!({ "default_rpm_limit": 0 }), "INVALID_RPM_LIMIT"),
        (json!({ "default_quota_1d": "-5" }), "INVALID_QUOTA_LIMIT"),
    ] {
        let (st, v) = h
            .req(Method::PUT, &format!("/api/v1/admin/teams/{t1_id}"), Some(&admin_tok), Some(payload))
            .await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "expected {expected_code}, got {v}");
        assert_eq!(v["error"]["code"], expected_code);
    }
    // Switch to join_code with code, then update again preserving existing hash, then change default_group_id only, then group_ids dropping default
    let (st, _) = h
        .req(Method::PUT, &format!("/api/v1/admin/teams/{t1_id}"), Some(&admin_tok), Some(json!({ "join_policy": "join_code", "join_code": "SECRET-99" })))
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = h
        .req(Method::PUT, &format!("/api/v1/admin/teams/{t1_id}"), Some(&admin_tok), Some(json!({ "join_policy": "join_code", "description": "keep code" })))
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = h
        .req(Method::PUT, &format!("/api/v1/admin/teams/{t1_id}"), Some(&admin_tok), Some(json!({ "default_group_id": g2_id })))
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = h
        .req(Method::PUT, &format!("/api/v1/admin/teams/{t1_id}"), Some(&admin_tok), Some(json!({ "group_ids": [g1_id] })))
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = h
        .req(Method::PUT, &format!("/api/v1/admin/teams/{t1_id}"), Some(&admin_tok), Some(json!({ "default_group_id": g1_id, "join_policy": "approval" })))
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, v) = h
        .req(Method::PUT, &format!("/api/v1/admin/teams/{t1_id}"), Some(&admin_tok), Some(json!({ "name": "R2TeamTwo" })))
        .await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(v["error"]["code"], "TEAM_ALREADY_EXISTS");

    // Seed customized user + disabled user + second admin for approve / reassign / role / delete / key status tests
    let pw_hash = apicloud_server::auth::hash_password("MemberPass123!").unwrap();
    let custom_uid: i64 = sqlx::query_scalar(
        "INSERT INTO users (email, username, password_hash, role, status, quota_limit_1d, concurrency_limit, quota_customized, initial_zero_lifted) VALUES ('custom@test.local', 'Custom', $1, 'member', 'pending_team', 88, 9, TRUE, TRUE) RETURNING id",
    )
    .bind(&pw_hash)
    .fetch_one(&h.state.db)
    .await
    .unwrap();
    let dis_uid: i64 = sqlx::query_scalar(
        "INSERT INTO users (email, username, password_hash, role, status) VALUES ('dis@test.local', 'Dis', $1, 'member', 'disabled') RETURNING id",
    )
    .bind(&pw_hash)
    .fetch_one(&h.state.db)
    .await
    .unwrap();
    let admin2_uid: i64 = sqlx::query_scalar(
        "INSERT INTO users (email, username, password_hash, role, status, concurrency_limit, initial_zero_lifted) VALUES ('admin2@test.local', 'Admin2', $1, 'admin', 'active', 100, TRUE) RETURNING id",
    )
    .bind(&pw_hash)
    .fetch_one(&h.state.db)
    .await
    .unwrap();

    // `approve_team_member` error branches + customized quota preservation
    let (st, _) = h
        .req(Method::POST, &format!("/api/v1/admin/teams/999999/members/{custom_uid}/approve"), Some(&admin_tok), None)
        .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    let (st, v) = h
        .req(Method::POST, &format!("/api/v1/admin/teams/{t_dis_id}/members/{custom_uid}/approve"), Some(&admin_tok), None)
        .await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(v["error"]["code"], "TEAM_DISABLED");
    let (st, _) = h
        .req(Method::POST, &format!("/api/v1/admin/teams/{t1_id}/members/999999/approve"), Some(&admin_tok), None)
        .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    let (st, v) = h
        .req(Method::POST, &format!("/api/v1/admin/teams/{t1_id}/members/{dis_uid}/approve"), Some(&admin_tok), None)
        .await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(v["error"]["code"], "USER_DISABLED");
    let (st, v) = h
        .req(Method::POST, &format!("/api/v1/admin/teams/{t1_id}/members/{custom_uid}/approve"), Some(&admin_tok), None)
        .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    assert_eq!(v["error"]["code"], "MEMBER_NOT_FOUND");
    sqlx::query("INSERT INTO team_members (team_id, user_id, team_role, join_status) VALUES ($1, $2, 'member', 'pending')")
        .bind(t1_id)
        .bind(custom_uid)
        .execute(&h.state.db)
        .await
        .unwrap();
    let (st, _) = h
        .req(Method::POST, &format!("/api/v1/admin/teams/{t1_id}/members/{custom_uid}/approve"), Some(&admin_tok), None)
        .await;
    assert_eq!(st, StatusCode::OK);
    let (q1d_after, conc_after): (Option<Decimal>, i32) = sqlx::query_as(
        "SELECT quota_limit_1d, concurrency_limit FROM users WHERE id = $1",
    )
    .bind(custom_uid)
    .fetch_one(&h.state.db)
    .await
    .unwrap();
    assert_eq!(q1d_after, Some(Decimal::from(88)), "Customized quota must NOT be overwritten on approve");
    assert_eq!(conc_after, 9);

    // Create an API key for custom_uid on g1_id to test `reassign_user_team` & `admin_update_key_status`
    let (st, login_c) = h
        .req(Method::POST, "/api/v1/auth/login", None, Some(json!({ "email": "custom@test.local", "password": "MemberPass123!" })))
        .await;
    assert_eq!(st, StatusCode::OK);
    let custom_tok = login_c["token"].as_str().unwrap().to_string();
    let (st, ck) = h
        .req(Method::POST, "/api/v1/me/keys", Some(&custom_tok), Some(json!({ "name": "CustomKey1", "group_id": g1_id })))
        .await;
    assert_eq!(st, StatusCode::OK);
    let custom_key_id = ck["id"].as_i64().unwrap();

    // `reassign_user_team` error branches
    let (st, v) = h
        .req(Method::PUT, &format!("/api/v1/admin/users/{custom_uid}/team"), Some(&admin_tok), Some(json!({ "team_id": t2_id, "team_role": "owner" })))
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"]["code"], "INVALID_TEAM_ROLE");
    let (st, _) = h
        .req(Method::PUT, &format!("/api/v1/admin/users/{custom_uid}/team"), Some(&admin_tok), Some(json!({ "team_id": 999999, "team_role": "member" })))
        .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    let (st, v) = h
        .req(Method::PUT, &format!("/api/v1/admin/users/{custom_uid}/team"), Some(&admin_tok), Some(json!({ "team_id": t_dis_id, "team_role": "member" })))
        .await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(v["error"]["code"], "TEAM_DISABLED");
    let (st, _) = h
        .req(Method::PUT, "/api/v1/admin/users/999999/team", Some(&admin_tok), Some(json!({ "team_id": t2_id, "team_role": "member" })))
        .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    let (st, v) = h
        .req(Method::PUT, &format!("/api/v1/admin/users/{dis_uid}/team"), Some(&admin_tok), Some(json!({ "team_id": t2_id, "team_role": "member" })))
        .await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(v["error"]["code"], "USER_DISABLED");

    // Reassign with `migrate_keys_to_default_group: true` into t2 (has active default g2_id) -> key migrates to g2_id!
    let (st, r_mig) = h
        .req(
            Method::PUT,
            &format!("/api/v1/admin/users/{custom_uid}/team"),
            Some(&admin_tok),
            Some(json!({ "team_id": t2_id, "team_role": "member", "migrate_keys_to_default_group": true })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(r_mig["keys_affected"], 1);
    let key_gid: i64 = sqlx::query_scalar("SELECT group_id FROM api_keys WHERE id = $1")
        .bind(custom_key_id)
        .fetch_one(&h.state.db)
        .await
        .unwrap();
    assert_eq!(key_gid, g2_id);

    // Reassign with `migrate_keys_to_default_group: true` into t_nopool (NO default group) -> disables out-of-pool key!
    let (st, r_nopool) = h
        .req(
            Method::PUT,
            &format!("/api/v1/admin/users/{custom_uid}/team"),
            Some(&admin_tok),
            Some(json!({ "team_id": t_nopool_id, "team_role": "member", "migrate_keys_to_default_group": true })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(r_nopool["keys_affected"], 1);

    // `admin_update_key_status`: error paths (INVALID_STATUS, KEY_NOT_FOUND, GROUP_NOT_PERMITTED_FOR_TEAM, GROUP_NOT_ACTIVE, USER_NOT_ACTIVE)
    let (st, v) = h
        .req(Method::PUT, &format!("/api/v1/admin/keys/{custom_key_id}/status"), Some(&admin_tok), Some(json!({ "status": "revoked" })))
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"]["code"], "INVALID_STATUS");
    let (st, _) = h
        .req(Method::PUT, "/api/v1/admin/keys/999999/status", Some(&admin_tok), Some(json!({ "status": "active" })))
        .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    let (st, v) = h
        .req(Method::PUT, &format!("/api/v1/admin/keys/{custom_key_id}/status"), Some(&admin_tok), Some(json!({ "status": "active" })))
        .await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(v["error"]["code"], "GROUP_NOT_PERMITTED_FOR_TEAM");
    // Disable g2_id -> GROUP_NOT_ACTIVE
    let (st, _) = h
        .req(Method::PUT, &format!("/api/v1/admin/groups/{g2_id}"), Some(&admin_tok), Some(json!({ "status": "disabled" })))
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, v) = h
        .req(Method::PUT, &format!("/api/v1/admin/keys/{custom_key_id}/status"), Some(&admin_tok), Some(json!({ "status": "active" })))
        .await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(v["error"]["code"], "GROUP_NOT_ACTIVE");
    // Unassign custom_uid (status becomes pending_team) -> USER_NOT_ACTIVE
    let (st, _) = h
        .req(Method::PUT, &format!("/api/v1/admin/users/{custom_uid}/team"), Some(&admin_tok), Some(json!({ "team_id": null, "team_role": "member" })))
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, v) = h
        .req(Method::PUT, &format!("/api/v1/admin/keys/{custom_key_id}/status"), Some(&admin_tok), Some(json!({ "status": "active" })))
        .await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(v["error"]["code"], "USER_NOT_ACTIVE");

    // `set_user_system_role`: invalid role, 404, demoting admin who belongs to an active team converges to team default quota
    let (st, v) = h
        .req(Method::PUT, &format!("/api/v1/admin/users/{admin2_uid}/role"), Some(&admin_tok), Some(json!({ "role": "super" })))
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"]["code"], "INVALID_ROLE");
    let (st, _) = h
        .req(Method::PUT, "/api/v1/admin/users/999999/role", Some(&admin_tok), Some(json!({ "role": "member" })))
        .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    sqlx::query("INSERT INTO team_members (team_id, user_id, team_role, join_status) VALUES ($1, $2, 'member', 'active')")
        .bind(t1_id)
        .bind(admin2_uid)
        .execute(&h.state.db)
        .await
        .unwrap();
    let (st, _) = h
        .req(Method::PUT, &format!("/api/v1/admin/users/{admin2_uid}/role"), Some(&admin_tok), Some(json!({ "role": "member" })))
        .await;
    assert_eq!(st, StatusCode::OK);
    let (a2_q1d, a2_conc): (Option<Decimal>, i32) = sqlx::query_as(
        "SELECT quota_limit_1d, concurrency_limit FROM users WHERE id = $1",
    )
    .bind(admin2_uid)
    .fetch_one(&h.state.db)
    .await
    .unwrap();
    assert_eq!(a2_q1d, Some(Decimal::from(10)), "Demoted admin in active team must converge to team default_quota_1d");
    assert_eq!(a2_conc, 6);

    // `delete_user`: self delete, 404, and concurrent mutual-delete of 2 active admins (F-006 LAST_ADMIN_REQUIRED)
    let (st, v) = h
        .req(Method::DELETE, &format!("/api/v1/admin/users/{admin_id}"), Some(&admin_tok), None)
        .await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(v["error"]["code"], "CANNOT_DELETE_SELF");
    let (st, _) = h
        .req(Method::DELETE, "/api/v1/admin/users/999999", Some(&admin_tok), None)
        .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    // Re-promote admin2 and delete admin2 cleanly, plus verify deleting a regular user succeeds
    let (st, _) = h
        .req(Method::PUT, &format!("/api/v1/admin/users/{admin2_uid}/role"), Some(&admin_tok), Some(json!({ "role": "admin" })))
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, a2_login) = h
        .req(Method::POST, "/api/v1/auth/login", None, Some(json!({ "email": "admin2@test.local", "password": "MemberPass123!" })))
        .await;
    assert_eq!(st, StatusCode::OK);
    let admin2_tok = a2_login["token"].as_str().unwrap().to_string();
    let del_a2_path = format!("/api/v1/admin/users/{admin2_uid}");
    let del_a1_path = format!("/api/v1/admin/users/{admin_id}");
    let req_del_a2 = h.req(Method::DELETE, &del_a2_path, Some(&admin_tok), None);
    let req_del_a1 = h.req(Method::DELETE, &del_a1_path, Some(&admin2_tok), None);
    let ((st1, b1), (st2, b2)) = tokio::join!(req_del_a2, req_del_a1);
    let (failed_st, failed_body) = match (st1 == StatusCode::OK, st2 == StatusCode::OK) {
        (true, false) => (st2, &b2),
        (false, true) => (st1, &b1),
        _ => panic!(
            "F-006: concurrent mutual admin delete must succeed for exactly 1 admin: r1=({st1}, {b1}), r2=({st2}, {b2})"
        ),
    };
    let del_err_code = failed_body["error"]["code"].as_str().unwrap_or("");
    let del_valid_rejection = (failed_st == StatusCode::CONFLICT
        && del_err_code == "LAST_ADMIN_REQUIRED")
        || (failed_st == StatusCode::UNAUTHORIZED
            && matches!(del_err_code, "INVALID_TOKEN" | "USER_NOT_FOUND"))
        || (failed_st == StatusCode::FORBIDDEN
            && matches!(del_err_code, "USER_DISABLED" | "ADMIN_INACTIVE"));
    assert!(
        del_valid_rejection,
        "F-006: losing mutual admin delete must fail with 409 LAST_ADMIN_REQUIRED or 401/403 auth guard: ({failed_st}, {failed_body})"
    );
    let active_admins: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM users WHERE role = 'admin' AND status = 'active' AND deleted_at IS NULL",
    )
    .fetch_one(&h.state.db)
    .await
    .unwrap();
    assert_eq!(active_admins, 1, "F-006: concurrent mutual admin delete must leave exactly 1 active admin");
    // Ensure we still have a valid admin token for remaining assertions
    let surviving_tok = if st2 == StatusCode::OK { admin2_tok } else { admin_tok };

    // -------------------------------------------------------------------------
    // 5. `update_admin_settings` & `update_registration_policy` remaining bounds
    // -------------------------------------------------------------------------
    let (st, v) = h
        .req(Method::PUT, "/api/v1/admin/settings", Some(&surviving_tok), Some(json!(["not-an-object"])))
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"]["code"], "INVALID_SETTINGS_PAYLOAD");

    let many_domains: Vec<String> = (0..201).map(|i| format!("d{i}.example.com")).collect();
    let many_models: Vec<String> = (0..65).map(|i| format!("gpt-m-{i}")).collect();
    for (patch, expected_code) in [
        (json!({ "registration": { "allowed_email_domains": many_domains } }), "TOO_MANY_DOMAINS"),
        (json!({ "curated_monitor_models": ["m".repeat(129)] }), "INVALID_CURATED_MODELS"),
        (json!({ "curated_monitor_models": many_models }), "INVALID_CURATED_MODELS"),
        (json!({ "log_level": "verbose" }), "INVALID_LOG_LEVEL"),
        (json!({ "scheduler": { "weight_priority": 150.0 } }), "INVALID_SCHEDULER_WEIGHT"),
        (json!({ "scheduler": { "lb_top_k": 9 } }), "INVALID_SCHEDULER_TOP_K"),
        (json!({ "scheduler": { "sticky_escape_ttft_ms": -1.0 } }), "INVALID_STICKY_TTFT"),
        (json!({ "scheduler": { "sticky_escape_error_rate": 1.5 } }), "INVALID_STICKY_ERROR_RATE"),
        (json!({ "quota_auto_pause": { "default_threshold_5h": 101.0 } }), "INVALID_QUOTA_THRESHOLD"),
        (json!({ "quota_auto_pause": { "default_threshold_7d": -1.0 } }), "INVALID_QUOTA_THRESHOLD"),
    ] {
        let (st, v) = h
            .req(Method::PUT, "/api/v1/admin/settings", Some(&surviving_tok), Some(patch))
            .await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "expected {expected_code}, got {v}");
        assert_eq!(v["error"]["code"], expected_code);
    }
    // `PUT /api/v1/admin/settings/registration` >200 domains & invalid domain
    let many_domains2: Vec<String> = (0..201).map(|i| format!("r{i}.example.com")).collect();
    let (st, v) = h
        .req(
            Method::PUT,
            "/api/v1/admin/settings/registration",
            Some(&surviving_tok),
            Some(json!({ "enabled": true, "allowed_email_domains": many_domains2 })),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(v["error"]["code"], "TOO_MANY_DOMAINS");
}

// WEIGHTED-SAFE: pure admin control-plane CRUD/validation test with no data-plane scheduling
#[tokio::test]
async fn test_admin_control_plane_be09_be12_be13_be14_be18_be19_be20_be22_be23() {
    let h = AdminHarness::new().await.with_overrides(TestUpstreamOverrides {
        allow_loopback_proxy_probe: true,
        ..Default::default()
    });
    let (admin_tok, admin_id) = h.admin_login().await;

    // -------------------------------------------------------------------------
    // BE-09: `probe_proxy` invalid proxy URL error must NEVER leak username/password/URL
    // -------------------------------------------------------------------------
    let mut bad_proxies = HashMap::new();
    bad_proxies.insert(
        77_777,
        ProxySnapshot {
            id: 77_777,
            name: "BadPortProxy".into(),
            protocol: "http".into(),
            host: "127.0.0.1".into(),
            port: -1,
            username: Some("probe_secret_user".into()),
            password_plain: Some("ProbeSuperSecretPass99!".into()),
            status: "active".into(),
            fallback_mode: "none".into(),
            backup_proxy_id: None,
        },
    );
    h.state
        .snapshots
        .swap(SchedulerPoolSnapshot::build(Vec::new(), bad_proxies));

    let (st, v) = h
        .req(
            Method::POST,
            "/api/v1/admin/proxies/77777/probe",
            Some(&admin_tok),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "BE-09 expected 400: {v}");
    assert_eq!(v["error"]["code"], "INVALID_PROXY_URL");
    assert_eq!(v["error"]["message"], "Invalid proxy URL configuration");
    let raw_err = v.to_string();
    for forbidden in [
        "probe_secret_user",
        "ProbeSuperSecretPass99",
        "127.0.0.1",
        ":-1",
        "http://",
    ] {
        assert!(
            !raw_err.contains(forbidden),
            "BE-09 violation: probe error response leaked sensitive token {forbidden:?}: {raw_err}"
        );
    }
    h.state.reload_scheduler_snapshot().await;

    // -------------------------------------------------------------------------
    // BE-12: `validate_runtime_settings` clamps `h2_fallback_window_seconds` floor to 10
    // -------------------------------------------------------------------------
    let (st, updated_settings) = h
        .req(
            Method::PUT,
            "/api/v1/admin/settings",
            Some(&admin_tok),
            Some(json!({ "cooldowns": { "h2_fallback_window_seconds": 5 } })),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "BE-12 settings update failed: {updated_settings}");
    assert_eq!(updated_settings["cooldowns"]["h2_fallback_window_seconds"], 10);
    let (st, persisted_settings) = h
        .req(Method::GET, "/api/v1/admin/settings", Some(&admin_tok), None)
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(persisted_settings["cooldowns"]["h2_fallback_window_seconds"], 10);

    // -------------------------------------------------------------------------
    // BE-18: Legacy `allow_messages_dispatch` hidden from admin groups API (DB stays false)
    // -------------------------------------------------------------------------
    let (st, g_created) = h
        .req(
            Method::POST,
            "/api/v1/admin/groups",
            Some(&admin_tok),
            Some(json!({
                "name": "Be18Group",
                "allow_messages_dispatch": true
            })),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "create group failed: {g_created}");
    let g_be18_id = g_created["id"].as_i64().unwrap();
    let (st, _) = h
        .req(
            Method::PUT,
            &format!("/api/v1/admin/groups/{g_be18_id}"),
            Some(&admin_tok),
            Some(json!({ "allow_messages_dispatch": true })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, g_list) = h
        .req(Method::GET, "/api/v1/admin/groups", Some(&admin_tok), None)
        .await;
    assert_eq!(st, StatusCode::OK);
    let g_dto = g_list["groups"]
        .as_array()
        .unwrap()
        .iter()
        .find(|g| g["id"] == g_be18_id)
        .unwrap();
    assert!(g_dto.get("allow_messages_dispatch").is_none());
    let db_allow_msg: bool =
        sqlx::query_scalar("SELECT allow_messages_dispatch FROM groups WHERE id = $1")
            .bind(g_be18_id)
            .fetch_one(&h.state.db)
            .await
            .unwrap();
    assert!(!db_allow_msg, "BE-18: DB column must remain false");

    // -------------------------------------------------------------------------
    // BE-13: `credentials.model_mapping` enforces identical validation (<=200 entries, <=128 chars)
    // -------------------------------------------------------------------------
    let mut oversize_cred_map = serde_json::Map::new();
    for i in 0..201 {
        oversize_cred_map.insert(format!("model-{i}"), json!("gpt-5.4"));
    }
    for bad_creds_mm in [
        json!("not-an-object"),
        json!({ "": "gpt-5.4" }),
        json!({ "gpt-5": "" }),
        json!({ "k".repeat(129): "gpt-5.4" }),
        json!({ "gpt-5": "v".repeat(129) }),
        Value::Object(oversize_cred_map),
    ] {
        let (st, v) = h
            .req(
                Method::POST,
                "/api/v1/admin/accounts",
                Some(&admin_tok),
                Some(json!({
                    "name": "BadCredMapAcc",
                    "auth_type": "apikey",
                    "credentials": { "api_key": "sk-test", "model_mapping": bad_creds_mm }
                })),
            )
            .await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "BE-13 must reject invalid credentials.model_mapping: {v}");
        assert_eq!(v["error"]["code"], "INVALID_MODEL_MAPPING");
    }

    let (st, mm_acc) = h
        .req(
            Method::POST,
            "/api/v1/admin/accounts",
            Some(&admin_tok),
            Some(json!({
                "name": "ModelMapPriorityAcc",
                "auth_type": "apikey",
                "credentials": {
                    "api_key": "sk-test-mm",
                    "model_mapping": {
                        "gpt-5": "gpt-5.4-from-creds"
                    }
                },
                "extra": {
                    "model_mapping": {
                        "gpt-5": "gpt-5.4-from-extra"
                    }
                },
                "group_ids": [1]
            })),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "BE-13 valid account creation failed: {mm_acc}");
    let mm_acc_id = mm_acc["id"].as_i64().unwrap();

    let (st, cred_only_acc) = h
        .req(
            Method::POST,
            "/api/v1/admin/accounts",
            Some(&admin_tok),
            Some(json!({
                "name": "ModelMapCredsFallbackAcc",
                "auth_type": "apikey",
                "credentials": {
                    "api_key": "sk-test-mm-cred",
                    "model_mapping": {
                        "gpt-5-mini": "gpt-5.4-mini-from-creds"
                    }
                },
                "group_ids": [1]
            })),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "BE-13 cred-fallback account creation failed: {cred_only_acc}");
    let cred_only_acc_id = cred_only_acc["id"].as_i64().unwrap();
    h.state.reload_scheduler_snapshot().await;
    {
        let snap = h.state.snapshots.load();
        let acc = snap.by_id.get(&mm_acc_id).expect("mm account in snapshot");
        assert_eq!(acc.map_model("gpt-5"), "gpt-5.4-from-extra");
        let cred_acc = snap
            .by_id
            .get(&cred_only_acc_id)
            .expect("cred fallback account in snapshot");
        assert_eq!(cred_acc.map_model("gpt-5-mini"), "gpt-5.4-mini-from-creds");
    }

    // -------------------------------------------------------------------------
    // BE-19: `list_accounts` returns `ttft_ms: null` when samples == 0, rounded value after sample
    // -------------------------------------------------------------------------
    let (st, accs_before) = h
        .req(Method::GET, "/api/v1/admin/accounts", Some(&admin_tok), None)
        .await;
    assert_eq!(st, StatusCode::OK);
    let mm_dto_0 = accs_before["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["id"] == mm_acc_id)
        .unwrap();
    assert_eq!(mm_dto_0["health_metrics"]["samples"], 0);
    assert!(
        mm_dto_0["health_metrics"]["ttft_ms"].is_null(),
        "BE-19: zero-sample account must report ttft_ms = null, got {}",
        mm_dto_0["health_metrics"]["ttft_ms"]
    );

    h.state.ewma.record_success(mm_acc_id, 420.6);
    let (st, accs_after) = h
        .req(Method::GET, "/api/v1/admin/accounts", Some(&admin_tok), None)
        .await;
    assert_eq!(st, StatusCode::OK);
    let mm_dto_1 = accs_after["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["id"] == mm_acc_id)
        .unwrap();
    assert_eq!(mm_dto_1["health_metrics"]["samples"], 1);
    assert_eq!(mm_dto_1["health_metrics"]["ttft_ms"], 421);

    // -------------------------------------------------------------------------
    // BE-14: `reset_account_status` synchronously reloads snapshot before computing `quota_paused`
    // -------------------------------------------------------------------------
    let now = Utc::now();
    let qp_creds_enc = encrypt_secret(
        h.state.aes_key_ref(),
        &json!({ "access_token": "tok-qp", "email": "qp@test.local" }).to_string(),
    )
    .unwrap();
    let qp_extra = json!({
        "auto_pause_5h_threshold": 80.0,
        "codex_5h_used_percent": 95.0,
        "codex_5h_reset_at": (now + Duration::hours(2)).to_rfc3339(),
        "codex_usage_updated_at": now.to_rfc3339(),
    });
    let qp_acc_id: i64 = sqlx::query_scalar(
        "INSERT INTO accounts (name, auth_type, status, error_message, credentials_encrypted, extra) VALUES ('QuotaPausedErrAcc', 'oauth', 'error', 'upstream 500', $1, $2) RETURNING id",
    )
    .bind(&qp_creds_enc)
    .bind(&qp_extra)
    .fetch_one(&h.state.db)
    .await
    .unwrap();
    // Load snapshot while account is still in `error` state to reproduce the pre-BE-14 stale-read bug
    h.state.reload_scheduler_snapshot().await;
    let (st, reset_res) = h
        .req(
            Method::POST,
            &format!("/api/v1/admin/accounts/{qp_acc_id}/reset-status"),
            Some(&admin_tok),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK, "BE-14 reset_status failed: {reset_res}");
    assert_eq!(reset_res["reset"], true);
    assert_eq!(
        reset_res["quota_paused"], true,
        "BE-14: reset_account_status must report quota_paused=true after synchronous snapshot reload"
    );

    // -------------------------------------------------------------------------
    // BE-23: `update_account` backfills deterministic legacy seed with ZERO fingerprint mutation,
    //        while newly created OAuth accounts continue receiving distinct random UUIDv4 seeds
    // -------------------------------------------------------------------------
    let legacy_creds_enc = encrypt_secret(
        h.state.aes_key_ref(),
        &json!({
            "access_token": "tok-legacy",
            "chatgpt_user_id": "usr-legacy-be23",
            "chatgpt_account_id": "acct-legacy-be23"
        })
        .to_string(),
    )
    .unwrap();
    let legacy_acc_id: i64 = sqlx::query_scalar(
        "INSERT INTO accounts (name, auth_type, status, credentials_encrypted, extra) VALUES ('LegacyOAuthBe23', 'oauth', 'active', $1, $2) RETURNING id",
    )
    .bind(&legacy_creds_enc)
    .bind(json!({ "codex_fingerprint_mode": "device" }))
    .fetch_one(&h.state.db)
    .await
    .unwrap();
    h.state.reload_scheduler_snapshot().await;
    let fp_before = {
        let snap = h.state.snapshots.load();
        let acc = snap.by_id.get(&legacy_acc_id).unwrap();
        assert!(acc.extra.get(CODEX_FINGERPRINT_SEED_KEY).is_none());
        resolve_codex_fingerprint_ids(acc, &axum::http::HeaderMap::new(), "off").unwrap()
    };

    // Ordinary account update backfills legacy stable seed without mutating installation_id
    let (st, _) = h
        .req(
            Method::PUT,
            &format!("/api/v1/admin/accounts/{legacy_acc_id}"),
            Some(&admin_tok),
            Some(json!({ "priority": 5 })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let legacy_extra_after: Value =
        sqlx::query_scalar("SELECT extra FROM accounts WHERE id = $1")
            .bind(legacy_acc_id)
            .fetch_one(&h.state.db)
            .await
            .unwrap();
    let persisted_seed = legacy_extra_after[CODEX_FINGERPRINT_SEED_KEY]
        .as_str()
        .expect("BE-23: update_account must persist codex_fingerprint_seed for legacy OAuth account")
        .to_string();
    assert!(validate_canonical_uuid(&persisted_seed).is_some());

    h.state.reload_scheduler_snapshot().await;
    let fp_after = {
        let snap = h.state.snapshots.load();
        let acc = snap.by_id.get(&legacy_acc_id).unwrap();
        resolve_codex_fingerprint_ids(acc, &axum::http::HeaderMap::new(), "off").unwrap()
    };
    assert_eq!(
        fp_before.installation_id, fp_after.installation_id,
        "BE-23: backfilling legacy seed must cause ZERO device fingerprint mutation"
    );

    // Changing fingerprint mode on the backfilled account keeps the exact same persisted seed
    let (st, _) = h
        .req(
            Method::PUT,
            &format!("/api/v1/admin/accounts/{legacy_acc_id}"),
            Some(&admin_tok),
            Some(json!({ "codex_fingerprint_mode": "session" })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let legacy_extra_session: Value =
        sqlx::query_scalar("SELECT extra FROM accounts WHERE id = $1")
            .bind(legacy_acc_id)
            .fetch_one(&h.state.db)
            .await
            .unwrap();
    assert_eq!(legacy_extra_session[CODEX_FINGERPRINT_SEED_KEY], persisted_seed);

    // Newly onboarded OAuth accounts still get distinct random UUIDv4 seeds (never legacy fallback)
    let mut new_seeds = Vec::new();
    for idx in 1..=2 {
        let (st, res) = h
            .req(
                Method::POST,
                "/api/v1/admin/accounts",
                Some(&admin_tok),
                Some(json!({
                    "name": format!("FreshOAuthBe23-{idx}"),
                    "auth_type": "oauth",
                    "credentials": {
                        "access_token": format!("tok-fresh-{idx}"),
                        "chatgpt_user_id": "usr-legacy-be23",
                        "chatgpt_account_id": "acct-legacy-be23"
                    }
                })),
            )
            .await;
        assert_eq!(st, StatusCode::OK, "create fresh oauth account failed: {res}");
        let aid = res["id"].as_i64().unwrap();
        let ex: Value = sqlx::query_scalar("SELECT extra FROM accounts WHERE id = $1")
            .bind(aid)
            .fetch_one(&h.state.db)
            .await
            .unwrap();
        let seed = ex[CODEX_FINGERPRINT_SEED_KEY].as_str().unwrap().to_string();
        assert!(validate_canonical_uuid(&seed).is_some());
        assert_ne!(seed, persisted_seed);
        new_seeds.push(seed);
    }
    assert_ne!(new_seeds[0], new_seeds[1]);

    // -------------------------------------------------------------------------
    // BE-20: Singleflight DashMap pruning (>256) + `team_error_logs` range=all parallel query
    // -------------------------------------------------------------------------
    let kept_quota_sf = Arc::new(tokio::sync::Mutex::new(()));
    h.state
        .account_quota_refresh_sf
        .insert(999_001, kept_quota_sf.clone());
    for i in 100_000..100_270 {
        h.state
            .account_quota_refresh_sf
            .insert(i, Arc::new(tokio::sync::Mutex::new(())));
    }
    assert!(h.state.account_quota_refresh_sf.len() > 256);
    let (st, _) = h
        .req(
            Method::POST,
            &format!("/api/v1/admin/accounts/{mm_acc_id}/quota/refresh"),
            Some(&admin_tok),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    let remaining_quota_sf = h.state.account_quota_refresh_sf.len();
    assert!(
        remaining_quota_sf <= 2,
        "BE-20: idle account_quota_refresh_sf entries must be pruned"
    );
    assert!(h.state.account_quota_refresh_sf.contains_key(&999_001));
    drop(kept_quota_sf);

    let kept_filter_sf = Arc::new(tokio::sync::Mutex::new(()));
    h.state
        .filter_options_sf
        .insert("active:in-flight".into(), kept_filter_sf.clone());
    for i in 0..270 {
        h.state
            .filter_options_sf
            .insert(format!("idle:{i}"), Arc::new(tokio::sync::Mutex::new(())));
    }
    h.state.filter_options_l1.invalidate_all();
    assert!(h.state.filter_options_sf.len() > 256);
    let (st, _) = h
        .req(Method::GET, "/api/v1/admin/usage?page=1", Some(&admin_tok), None)
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(
        h.state.filter_options_sf.len() <= 2,
        "BE-20: idle filter_options_sf entries must be pruned, got len={}",
        h.state.filter_options_sf.len()
    );
    assert!(h.state.filter_options_sf.contains_key("active:in-flight"));
    drop(kept_filter_sf);

    // -------------------------------------------------------------------------
    // BE-20 (`team_error_logs` range=all) & BE-22 (`0006_usage_rollups_team_idx.sql` + rollup parity)
    // -------------------------------------------------------------------------
    let idx_def: Option<String> = sqlx::query_scalar(
        "SELECT indexdef FROM pg_indexes WHERE tablename = 'usage_rollups_hourly' AND indexname = 'idx_usage_rollups_hourly_team'",
    )
    .fetch_optional(&h.state.db)
    .await
    .unwrap();
    let idx_def = idx_def.expect("BE-22: migration 0006 idx_usage_rollups_hourly_team must exist");
    assert!(
        idx_def.contains("team_id") && idx_def.contains("hour_bucket DESC"),
        "BE-22: unexpected index definition: {idx_def}"
    );

    let (st, t_res) = h
        .req(
            Method::POST,
            "/api/v1/admin/teams",
            Some(&admin_tok),
            Some(json!({ "name": "Be22Team", "default_group_id": 1 })),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "create team failed: {t_res}");
    let tid = t_res["id"].as_i64().unwrap();
    let (st, k_res) = h
        .req(
            Method::POST,
            "/api/v1/me/keys",
            Some(&admin_tok),
            Some(json!({ "name": "Be22Key", "group_id": 1 })),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "create key failed: {k_res}");
    let kid = k_res["id"].as_i64().unwrap();

    let recent_ts = Utc::now() - Duration::hours(1);
    let old_ts = Utc::now() - Duration::days(40);
    let run_nonce = uuid::Uuid::new_v4();
    for (req_id, ts, in_tok, out_tok, cost) in [
        (format!("be22-req-recent-{run_nonce}"), recent_ts, 120, 30, Decimal::new(25, 2)),
        (format!("be22-req-old-{run_nonce}"), old_ts, 200, 50, Decimal::new(50, 2)),
    ] {
        h.state
            .batcher
            .enqueue_usage(UsageSettlementEvent {
                id: uuid::Uuid::now_v7(),
                request_id: req_id,
                upstream_request_id: None,
                session_id: None,
                user_id: admin_id,
                team_id: Some(tid),
                api_key_id: kid,
                account_id: mm_acc_id,
                group_id: 1,
                model: "gpt-5.4".into(),
                requested_model: "gpt-5.4".into(),
                upstream_model: "gpt-5.4".into(),
                inbound_endpoint: "/v1/responses".into(),
                upstream_endpoint: "/backend-api/codex/responses".into(),
                stream: true,
                openai_ws_mode: None,
                service_tier: None,
                reasoning_effort: None,
                input_tokens: in_tok,
                output_tokens: out_tok,
                cache_read_tokens: 0,
                cache_creation_tokens: 0,
                input_cost: cost,
                output_cost: Decimal::ZERO,
                cache_read_cost: Decimal::ZERO,
                cache_creation_cost: Decimal::ZERO,
                total_cost: cost,
                actual_cost: cost,
                account_cost: cost,
                rate_multiplier: Decimal::ONE,
                long_context_applied: false,
                duration_ms: 450,
                first_token_ms: Some(120),
                user_agent: None,
                ip_address: None,
                admitted_at: Some(ts),
                settled_at: ts,
                today_midnight_epoch: 0,
                week_monday_midnight_epoch: 0,
            })
            .await;
    }
    let retry_hop_req_id = format!("be15-retry-hop-{run_nonce}");
    for (req_id, ts, count_in_sla) in [
        (format!("be20-err-recent-{run_nonce}"), recent_ts, true),
        (format!("be20-err-old-{run_nonce}"), old_ts, true),
        (retry_hop_req_id.clone(), recent_ts, false),
    ] {
        h.state.batcher.try_enqueue_error(OpsErrorLogEvent {
            id: uuid::Uuid::now_v7(),
            request_id: req_id,
            user_id: Some(admin_id),
            team_id: Some(tid),
            api_key_id: Some(kid),
            group_id: Some(1),
            account_id: Some(mm_acc_id),
            proxy_id: None,
            model: Some("gpt-5.4".into()),
            endpoint: "/v1/responses".into(),
            status_code: 502,
            upstream_status_code: Some(502),
            error_phase: "upstream".into(),
            error_category: "upstream_5xx".into(),
            user_safe_category: "upstream_error".into(),
            user_safe_message: "Upstream error".into(),
            internal_message: "mock error".into(),
            duration_ms: 100,
            client_ip: None,
            user_agent: None,
            cf_ray: None,
            created_at: ts,
            count_in_sla,
        });
    }
    h.state.batcher.flush_now().await.unwrap();

    // BE-20 / BE-15: `team_error_logs` filters `count_in_sla = TRUE` on both unbounded (`range=all`) and ranged queries
    let (st, team_errs) = h
        .req(
            Method::GET,
            &format!("/api/v1/team/{tid}/errors?range=all"),
            Some(&admin_tok),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK, "BE-20 team_error_logs range=all failed: {team_errs}");
    assert_eq!(team_errs["total"], 2);
    assert_eq!(team_errs["items"].as_array().unwrap().len(), 2);
    assert!(
        !team_errs["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["request_id"] == retry_hop_req_id),
        "BE-15: team_error_logs(range=all) must exclude count_in_sla=false retry hops"
    );

    let (st, team_errs_7d) = h
        .req(
            Method::GET,
            &format!("/api/v1/team/{tid}/errors?range=7d"),
            Some(&admin_tok),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(team_errs_7d["total"], 1);
    assert_eq!(team_errs_7d["items"].as_array().unwrap().len(), 1);

    // BE-15: `list_member_errors` filters `count_in_sla = TRUE` on both `range=all` and `range=7d`
    let (st, me_errs_all) = h
        .req(Method::GET, "/api/v1/me/errors?range=all", Some(&admin_tok), None)
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(me_errs_all["total"], 2);
    assert!(
        !me_errs_all["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["request_id"] == retry_hop_req_id),
        "BE-15: list_member_errors(range=all) must exclude count_in_sla=false retry hops"
    );

    let (st, me_errs_7d) = h
        .req(Method::GET, "/api/v1/me/errors?range=7d", Some(&admin_tok), None)
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(me_errs_7d["total"], 1);

    // BE-15: `list_admin_errors` retains full visibility AND exposes `count_in_sla`
    let (st, adm_errs_all) = h
        .req(Method::GET, "/api/v1/admin/errors?range=all", Some(&admin_tok), None)
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(adm_errs_all["total"], 3);
    let adm_items = adm_errs_all["items"].as_array().unwrap();
    let retry_row = adm_items
        .iter()
        .find(|item| item["request_id"] == retry_hop_req_id)
        .expect("BE-15: list_admin_errors must retain visibility of count_in_sla=false retry hops");
    assert_eq!(retry_row["count_in_sla"], false);
    assert_eq!(
        adm_items.iter().filter(|item| item["count_in_sla"] == true).count(),
        2
    );

    // BE-22: Team rollup aggregation matches raw usage_logs + SLA ops_error_logs totals exactly
    let (rollup_reqs, rollup_errs, rollup_tokens, rollup_cost): (i64, i64, i64, Decimal) =
        sqlx::query_as(
            r#"
            SELECT COALESCE(SUM(request_count), 0)::bigint,
                   COALESCE(SUM(error_count), 0)::bigint,
                   COALESCE(SUM(input_tokens + output_tokens + cache_read_tokens + cache_creation_tokens), 0)::bigint,
                   COALESCE(SUM(actual_cost), 0)
            FROM usage_rollups_hourly
            WHERE team_id = $1
            "#,
        )
        .bind(tid)
        .fetch_one(&h.state.db)
        .await
        .unwrap();
    assert_eq!(rollup_reqs, 4, "2 usage + 2 SLA errors in usage_rollups_hourly");
    assert_eq!(rollup_errs, 2);
    assert_eq!(rollup_tokens, 400);
    assert_eq!(rollup_cost, Decimal::new(75, 2));

    // BE-22 / BE-15: Rolling exact 24h overview endpoints count ONLY recent SLA records (excluding retry hop)
    let (st, adm_ov) = h
        .req(Method::GET, "/api/v1/admin/overview", Some(&admin_tok), None)
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(adm_ov["last_24h"]["requests"], 1);
    assert_eq!(adm_ov["last_24h"]["errors"], 1);
    assert_eq!(adm_ov["last_24h"]["total_tokens"], 150);

    let (st, team_ov) = h
        .req(
            Method::GET,
            &format!("/api/v1/team/{tid}/overview"),
            Some(&admin_tok),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(team_ov["last_24h"]["requests"], 1);
    assert_eq!(team_ov["last_24h"]["errors"], 1);
    assert_eq!(team_ov["last_24h"]["total_tokens"], 150);
}

#[tokio::test]
async fn admin_account_reset_credits_and_7d_window_usage_flow() {
    use std::collections::VecDeque;

    // Start local loopback mock server for /wham/usage, /wham/rate-limit-reset-credits, /consume, /oauth/token
    let query_queue: Arc<tokio::sync::Mutex<VecDeque<(StatusCode, serde_json::Value)>>> =
        Arc::new(tokio::sync::Mutex::new(VecDeque::new()));
    let consume_queue: Arc<tokio::sync::Mutex<VecDeque<(StatusCode, serde_json::Value)>>> =
        Arc::new(tokio::sync::Mutex::new(VecDeque::new()));
    let usage_queue: Arc<tokio::sync::Mutex<VecDeque<(StatusCode, serde_json::Value)>>> =
        Arc::new(tokio::sync::Mutex::new(VecDeque::new()));
    let consumed_ids: Arc<tokio::sync::Mutex<Vec<String>>> =
        Arc::new(tokio::sync::Mutex::new(Vec::new()));
    let consumed_redeem_ids: Arc<tokio::sync::Mutex<Vec<String>>> =
        Arc::new(tokio::sync::Mutex::new(Vec::new()));

    let q_clone = query_queue.clone();
    let c_clone = consume_queue.clone();
    let u_clone = usage_queue.clone();
    let cid_clone = consumed_ids.clone();
    let rid_clone = consumed_redeem_ids.clone();

    let mock_router = axum::Router::new()
        .route(
            "/wham/rate-limit-reset-credits",
            axum::routing::get(move || {
                let q = q_clone.clone();
                async move {
                    let (st, body) = q
                        .lock()
                        .await
                        .pop_front()
                        .unwrap_or((StatusCode::OK, json!({"available_count": 0, "credits": []})));
                    (st, axum::Json(body))
                }
            }),
        )
        .route(
            "/wham/rate-limit-reset-credits/consume",
            axum::routing::post(move |axum::Json(payload): axum::Json<serde_json::Value>| {
                let c = c_clone.clone();
                let cid_log = cid_clone.clone();
                let rid_log = rid_clone.clone();
                async move {
                    if let Some(cid) = payload.get("credit_id").and_then(|v| v.as_str()) {
                        cid_log.lock().await.push(cid.to_string());
                    }
                    if let Some(rid) = payload.get("redeem_request_id").and_then(|v| v.as_str()) {
                        rid_log.lock().await.push(rid.to_string());
                    }
                    let (st, body) = c
                        .lock()
                        .await
                        .pop_front()
                        .unwrap_or((StatusCode::OK, json!({"code": "reset", "windows_reset": 1})));
                    (st, axum::Json(body))
                }
            }),
        )
        .route(
            "/wham/usage",
            axum::routing::get(move || {
                let u = u_clone.clone();
                async move {
                    let (st, body) = u.lock().await.pop_front().unwrap_or((
                        StatusCode::OK,
                        json!({
                            "plan_type": "pro",
                            "rate_limit": {
                                "primary_window": { "used_percent": 0.0, "limit_window_seconds": 18000, "reset_after_seconds": 18000 },
                                "secondary_window": { "used_percent": 0.0, "limit_window_seconds": 604800, "reset_after_seconds": 604800 }
                            },
                            "credits": { "has_credits": true, "unlimited": false, "balance": 15.5 }
                        }),
                    ));
                    (st, axum::Json(body))
                }
            }),
        )
        .route(
            "/oauth/token",
            axum::routing::post(|| async {
                (
                    StatusCode::OK,
                    axum::Json(json!({
                        "access_token": "ey-fresh-reset-tok",
                        "refresh_token": "rt-fresh-reset-tok",
                        "expires_in": 3600
                    })),
                )
            }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv_handle = tokio::spawn(async move {
        let _ = axum::serve(listener, mock_router).await;
    });

    let h = AdminHarness::new()
        .await
        .with_overrides(TestUpstreamOverrides {
            oauth_token_url: Some(format!("http://{addr}/oauth/token")),
            wham_usage_url: Some(format!("http://{addr}/wham/usage")),
            wham_reset_credits_url: Some(format!("http://{addr}/wham/rate-limit-reset-credits")),
            wham_reset_credits_consume_url: Some(format!(
                "http://{addr}/wham/rate-limit-reset-credits/consume"
            )),
            ..Default::default()
        });
    let (admin_tok, admin_uid) = h.admin_login().await;

    // Create one OAuth account and one API key account
    let (st, oauth_res) = h
        .req(
            Method::POST,
            "/api/v1/admin/accounts",
            Some(&admin_tok),
            Some(json!({
                "name": "ResetCreditsOAuth",
                "auth_type": "oauth",
                "credentials": {
                    "access_token": "ey-init-tok",
                    "refresh_token": "rt-init-tok",
                    "token_expires_at": (Utc::now() + Duration::hours(1)).to_rfc3339(),
                    "chatgpt_account_id": "acct_rc_e2e",
                    "email": "rc@example.com",
                    "plan_type": "pro"
                },
                "group_ids": [1]
            })),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "create oauth account failed");
    let oauth_id = oauth_res["id"].as_i64().unwrap();

    let (st, api_res) = h
        .req(
            Method::POST,
            "/api/v1/admin/accounts",
            Some(&admin_tok),
            Some(json!({
                "name": "PlainApiKeyAcc",
                "auth_type": "apikey",
                "credentials": { "api_key": "sk-test-key" },
                "group_ids": [1]
            })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let apikey_id = api_res["id"].as_i64().unwrap();
    h.state.reload_scheduler_snapshot().await;

    // Non-OAuth account rejected on both reset-credits endpoints
    let (st, err_non_oauth) = h
        .req(
            Method::POST,
            &format!("/api/v1/admin/accounts/{apikey_id}/reset-credits/query"),
            Some(&admin_tok),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(err_non_oauth["error"]["code"], "NOT_OAUTH_ACCOUNT");

    // Seed usage_logs for oauth_id within current 7d window so window_7d_usage aggregates accurately
    let (st, key_res) = h
        .req(
            Method::POST,
            "/api/v1/me/keys",
            Some(&admin_tok),
            Some(json!({ "name": "rc-usage-key", "group_id": 1 })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let key_id = key_res["id"].as_i64().unwrap();

    sqlx::query(
        r#"
        INSERT INTO usage_logs (
            request_id, user_id, api_key_id, account_id, group_id,
            model, requested_model, upstream_model, inbound_endpoint, upstream_endpoint,
            stream, input_tokens, output_tokens, cache_read_tokens,
            total_cost, actual_cost, account_cost, rate_multiplier, duration_ms, created_at
        ) VALUES (
            'req-rc-1', $1, $2, $3, 1,
            'gpt-5.4', 'gpt-5.4', 'gpt-5.4', '/v1/responses', '/backend-api/codex/responses',
            TRUE, 1000, 500, 2000,
            2.50, 2.25, 2.50, 1.0, 420, now() - interval '2 hours'
        )
        "#,
    )
    .bind(admin_uid)
    .bind(key_id)
    .bind(oauth_id)
    .execute(&h.state.db)
    .await
    .unwrap();
    h.state.account_usage_l1.invalidate_all();

    // 1. Query reset credits with 401 -> auto refresh -> retry succeeds
    let exp_soon = (Utc::now() + Duration::days(2)).timestamp();
    let exp_later = (Utc::now() + Duration::days(15)).timestamp();
    {
        let mut q = query_queue.lock().await;
        q.push_back((StatusCode::UNAUTHORIZED, json!({"error": "expired"})));
        q.push_back((
            StatusCode::OK,
            json!({
                "available_count": 2,
                "credits": [
                    { "credit_id": "rc_later", "status": "available", "expires_at": exp_later },
                    { "credit_id": "rc_soon", "status": "available", "expires_at": exp_soon }
                ]
            }),
        ));
    }
    let (st, q_res) = h
        .req(
            Method::POST,
            &format!("/api/v1/admin/accounts/{oauth_id}/reset-credits/query"),
            Some(&admin_tok),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK, "query reset credits failed: {q_res}");
    assert_eq!(q_res["available_count"], 2);
    assert_eq!(q_res["credits"][0]["credit_id"], "rc_soon");

    // 2. Refresh quota to populate codex_credits & verify list_accounts returns window_7d_usage + credits + reset_credits_count
    usage_queue.lock().await.push_back((
        StatusCode::OK,
        json!({
            "plan_type": "pro",
            "rate_limit": {
                "primary_window": { "used_percent": 10.0, "limit_window_seconds": 18000, "reset_after_seconds": 3600 },
                "secondary_window": { "used_percent": 50.0, "limit_window_seconds": 604800, "reset_after_seconds": 432000 }
            },
            "credits": { "has_credits": true, "unlimited": false, "balance": 12.5 }
        }),
    ));
    let (st, _) = h
        .req(
            Method::POST,
            &format!("/api/v1/admin/accounts/{oauth_id}/quota/refresh"),
            Some(&admin_tok),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    // M3 regression: immediate GET /api/v1/admin/accounts MUST observe refreshed extra without manual snapshot reload
    let (st, list_res) = h
        .req(Method::GET, "/api/v1/admin/accounts", Some(&admin_tok), None)
        .await;
    assert_eq!(st, StatusCode::OK);
    let acc_dto = list_res["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["id"] == oauth_id)
        .expect("oauth account present");
    assert_eq!(acc_dto["codex_credits"], 12.5);
    assert_eq!(acc_dto["codex_reset_credits_count"], 2);
    assert!(acc_dto["codex_usage_updated_at"].is_string());
    assert_eq!(acc_dto["window_7d_usage"]["requests"], 1);
    assert_eq!(acc_dto["window_7d_usage"]["total_tokens"], 3500);
    assert_eq!(acc_dto["window_7d_usage"]["account_cost"], "2.50000000");
    assert_eq!(acc_dto["window_7d_usage"]["actual_cost"], "2.25000000");

    // Seed temporary rate-limit/overload timestamps to verify consume clears them on active accounts
    sqlx::query(
        "UPDATE accounts SET rate_limited_at = now(), rate_limit_reset_at = now() + interval '10 minutes', overload_until = now() + interval '5 minutes' WHERE id = $1",
    )
    .bind(oauth_id)
    .execute(&h.state.db)
    .await
    .unwrap();

    // 3. Consume reset credit with 401 retry: picks earliest expiring credit ("rc_soon"), reuses exact same redeem_request_id, clears cooldowns
    {
        let mut q = query_queue.lock().await;
        q.push_back((
            StatusCode::OK,
            json!({
                "available_count": 2,
                "credits": [
                    { "credit_id": "rc_later", "status": "available", "expires_at": exp_later },
                    { "credit_id": "rc_soon", "status": "available", "expires_at": exp_soon }
                ]
            }),
        ));
        // M4 regression: post-consume query succeeds with 0 remaining credits & null next_expires_at (must NOT fall back to stale exp_later!)
        q.push_back((
            StatusCode::OK,
            json!({
                "available_count": 0,
                "credits": []
            }),
        ));
    }
    {
        let mut c = consume_queue.lock().await;
        c.push_back((StatusCode::UNAUTHORIZED, json!({"error": "token_expired"})));
        c.push_back((StatusCode::OK, json!({"code": "reset", "windows_reset": 2})));
    }
    usage_queue.lock().await.push_back((
        StatusCode::OK,
        json!({
            "plan_type": "pro",
            "rate_limit": {
                "primary_window": { "used_percent": 0.0, "limit_window_seconds": 18000, "reset_after_seconds": 18000 },
                "secondary_window": { "used_percent": 0.0, "limit_window_seconds": 604800, "reset_after_seconds": 604800 }
            },
            "credits": { "has_credits": true, "unlimited": false, "balance": 12.5 }
        }),
    ));

    let (st, c_res) = h
        .req(
            Method::POST,
            &format!("/api/v1/admin/accounts/{oauth_id}/reset-credits/consume"),
            Some(&admin_tok),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK, "consume reset credit failed: {c_res}");
    assert_eq!(c_res["consumed"], true);
    assert_eq!(c_res["available_count"], 0);
    assert!(c_res["next_expires_at"].is_null(), "M4: must not fall back to stale next_expires_at when post-query succeeded empty");
    assert_eq!(c_res["quota_refreshed"], true);
    assert_eq!(consumed_ids.lock().await.as_slice(), &["rc_soon", "rc_soon"]);
    {
        let rids = consumed_redeem_ids.lock().await;
        assert_eq!(rids.len(), 2);
        assert_eq!(rids[0], rids[1], "401 consume retry must reuse identical redeem_request_id");
    }

    // Active account cooldowns cleared & immediate list_accounts reflects cleared window_7d_usage + 0 count (M3)
    let (st, list_after) = h
        .req(Method::GET, "/api/v1/admin/accounts", Some(&admin_tok), None)
        .await;
    assert_eq!(st, StatusCode::OK);
    let acc_after = list_after["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["id"] == oauth_id)
        .unwrap();
    assert_eq!(acc_after["codex_reset_credits_count"], 0);
    assert!(acc_after["codex_reset_credits_next_expires_at"].is_null());
    assert!(acc_after["rate_limit_reset_at"].is_null());
    assert_eq!(acc_after["window_7d_usage"]["requests"], 0);

    // 4. Consume fallback when post-consume /wham/usage & /rate-limit-reset-credits fail transiently, AND disabled account stays disabled
    sqlx::query("UPDATE accounts SET status = 'disabled', rate_limit_reset_at = now() + interval '5 minutes' WHERE id = $1")
        .bind(oauth_id)
        .execute(&h.state.db)
        .await
        .unwrap();
    h.state.reload_scheduler_snapshot().await;
    {
        let mut q = query_queue.lock().await;
        q.push_back((
            StatusCode::OK,
            json!({
                "available_count": 2,
                "credits": [
                    { "credit_id": "rc_a", "status": "available", "expires_at": exp_soon },
                    { "credit_id": "rc_b", "status": "available", "expires_at": exp_later }
                ]
            }),
        ));
        q.push_back((StatusCode::INTERNAL_SERVER_ERROR, json!({"error": "transient"})));
    }
    consume_queue
        .lock()
        .await
        .push_back((StatusCode::OK, json!({"code": "reset", "windows_reset": 1})));
    usage_queue
        .lock()
        .await
        .push_back((StatusCode::INTERNAL_SERVER_ERROR, json!({"error": "transient"})));
    let (st, c_deg) = h
        .req(
            Method::POST,
            &format!("/api/v1/admin/accounts/{oauth_id}/reset-credits/consume"),
            Some(&admin_tok),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK, "consume degraded follow-up failed: {c_deg}");
    assert_eq!(c_deg["available_count"], 1);
    assert!(c_deg["next_expires_at"].is_string());
    assert_eq!(c_deg["quota_refreshed"], false);
    let (acc_status, acc_rl): (String, Option<chrono::DateTime<Utc>>) =
        sqlx::query_as("SELECT status, rate_limit_reset_at FROM accounts WHERE id = $1")
            .bind(oauth_id)
            .fetch_one(&h.state.db)
            .await
            .unwrap();
    assert_eq!(acc_status, "disabled", "consume must never un-disable manually disabled account");
    assert!(acc_rl.is_some(), "disabled account cooldown row must remain untouched");

    // Verify list_admin_accounts only exposes active (future) rate_limit_reset_at and hides expired ones
    let (st, list_future_rl) = h
        .req(Method::GET, "/api/v1/admin/accounts", Some(&admin_tok), None)
        .await;
    assert_eq!(st, StatusCode::OK);
    let acc_future_rl = list_future_rl["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["id"] == oauth_id)
        .unwrap();
    assert!(acc_future_rl["rate_limit_reset_at"].is_string(), "future rate_limit_reset_at must be exposed");

    sqlx::query("UPDATE accounts SET rate_limit_reset_at = now() - interval '6 hours' WHERE id = $1")
        .bind(oauth_id)
        .execute(&h.state.db)
        .await
        .unwrap();
    h.state.reload_scheduler_snapshot().await;
    let (st, list_expired_rl) = h
        .req(Method::GET, "/api/v1/admin/accounts", Some(&admin_tok), None)
        .await;
    assert_eq!(st, StatusCode::OK);
    let acc_expired_rl = list_expired_rl["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["id"] == oauth_id)
        .unwrap();
    assert!(
        acc_expired_rl["rate_limit_reset_at"].is_null(),
        "expired historical rate_limit_reset_at must be suppressed as null"
    );

    // 5. Consume when 0 credits available -> returns 400 NO_RESET_CREDITS_AVAILABLE
    query_queue
        .lock()
        .await
        .push_back((StatusCode::OK, json!({"available_count": 0, "credits": []})));
    let (st, no_rc) = h
        .req(
            Method::POST,
            &format!("/api/v1/admin/accounts/{oauth_id}/reset-credits/consume"),
            Some(&admin_tok),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "expected 400 NO_RESET_CREDITS_AVAILABLE: {no_rc}");
    assert_eq!(no_rc["error"]["code"], "NO_RESET_CREDITS_AVAILABLE");

    // 6. Non-admin gets 403 ADMIN_REQUIRED on both reset-credits endpoints
    let (st, _) = h
        .req(
            Method::PUT,
            "/api/v1/admin/settings/registration",
            Some(&admin_tok),
            Some(json!({ "enabled": true, "allowed_email_domains": ["example.com"] })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let rc_member_pw = fixture_pw();
    let (member_tok, _) = h
        .register_member("rc-member@example.com", &rc_member_pw)
        .await;
    for ep in ["query", "consume"] {
        let (st, f_res) = h
            .req(
                Method::POST,
                &format!("/api/v1/admin/accounts/{oauth_id}/reset-credits/{ep}"),
                Some(&member_tok),
                None,
            )
            .await;
        assert_eq!(st, StatusCode::FORBIDDEN);
        assert_eq!(f_res["error"]["code"], "ADMIN_REQUIRED");
    }

    // 7. Rate-limit 429 RESET_CREDITS_RATE_LIMITED on consume (10/60s; 3 already used above -> 7 more then 11th returns 429)
    for _ in 0..7 {
        query_queue
            .lock()
            .await
            .push_back((StatusCode::OK, json!({"available_count": 0, "credits": []})));
        let (st, _) = h
            .req(
                Method::POST,
                &format!("/api/v1/admin/accounts/{oauth_id}/reset-credits/consume"),
                Some(&admin_tok),
                None,
            )
            .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
    }
    let (st, rl_res) = h
        .req(
            Method::POST,
            &format!("/api/v1/admin/accounts/{oauth_id}/reset-credits/consume"),
            Some(&admin_tok),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::TOO_MANY_REQUESTS, "11th consume must hit 429: {rl_res}");
    assert_eq!(rl_res["error"]["code"], "RESET_CREDITS_RATE_LIMITED");

    srv_handle.abort();
}

#[tokio::test]
async fn test_admin_group_quota_planner_recommendation_and_apply_lifecycle() {
    use apicloud_core::validation::decimal_usd_to_micros;
    use apicloud_redis::lua::{QuotaHydration, hydrate_quota_cache, user_quota_key};
    use chrono::DateTime;
    use sqlx::Row;

    let h = AdminHarness::new().await;
    let (admin_tok, admin_uid) = h.admin_login().await;

    // Enable registration for example.com so we can create diverse test users
    let (st, _) = h
        .req(
            Method::PUT,
            "/api/v1/admin/settings/registration",
            Some(&admin_tok),
            Some(json!({ "enabled": true, "allowed_email_domains": ["example.com"] })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    // 1. Create groups: main active group, secondary active group, disabled group, empty active group
    let (st, g_main) = h
        .req(
            Method::POST,
            "/api/v1/admin/groups",
            Some(&admin_tok),
            Some(json!({ "name": "Planner-Main", "rate_multiplier": "1.0" })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let grp_main = g_main["id"].as_i64().unwrap();

    let (st, g_other) = h
        .req(
            Method::POST,
            "/api/v1/admin/groups",
            Some(&admin_tok),
            Some(json!({ "name": "Planner-Other", "rate_multiplier": "1.0" })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let grp_other = g_other["id"].as_i64().unwrap();

    let (st, g_disabled) = h
        .req(
            Method::POST,
            "/api/v1/admin/groups",
            Some(&admin_tok),
            Some(json!({ "name": "Planner-Disabled", "rate_multiplier": "1.0" })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let grp_disabled = g_disabled["id"].as_i64().unwrap();
    let (st, _) = h
        .req(
            Method::PUT,
            &format!("/api/v1/admin/groups/{grp_disabled}"),
            Some(&admin_tok),
            Some(json!({ "status": "disabled" })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let (st, g_empty) = h
        .req(
            Method::POST,
            "/api/v1/admin/groups",
            Some(&admin_tok),
            Some(json!({ "name": "Planner-Empty", "rate_multiplier": "1.0" })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let grp_empty = g_empty["id"].as_i64().unwrap();

    // 2. Create multi-group active team bound to grp_main + grp_other
    let (st, t_res) = h
        .req(
            Method::POST,
            "/api/v1/admin/teams",
            Some(&admin_tok),
            Some(json!({
                "name": "Planner Team",
                "join_policy": "open",
                "inherit_default_quota_on_open_join": true,
                "default_quota_1d": "30",
                "default_quota_7d": "100",
                "default_group_id": grp_main,
                "group_ids": [grp_main, grp_other]
            })),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "create team: {t_res}");
    let team_id = t_res["id"].as_i64().unwrap();

    // 3. Create users: heavy (TL via register_member for auth token), plus idle, customized, disabled, pending, and unbound historical user
    let pw = fixture_pw();
    let (heavy_tok, heavy_uid) = h.register_member("heavy@example.com", &pw).await;
    let insert_user = |email: &'static str, uname: &'static str| {
        let db = h.state.db.clone();
        async move {
            sqlx::query_scalar::<_, i64>(
                "INSERT INTO users (email, username, password_hash, role, status) VALUES ($1, $2, 'hash', 'member', 'pending_team') RETURNING id",
            )
            .bind(email)
            .bind(uname)
            .fetch_one(&db)
            .await
            .unwrap()
        }
    };
    let idle_uid = insert_user("idle@example.com", "idle").await;
    let cust_uid = insert_user("cust@example.com", "cust").await;
    let dis_uid = insert_user("disabled-u@example.com", "disabled-u").await;
    let pend_uid = insert_user("pending-u@example.com", "pending-u").await;
    let left_uid = insert_user("left-u@example.com", "left-u").await;

    for uid in [heavy_uid, idle_uid, cust_uid, dis_uid] {
        let (st, _) = h
            .req(
                Method::PUT,
                &format!("/api/v1/admin/users/{uid}/team"),
                Some(&admin_tok),
                Some(json!({ "team_id": team_id })),
            )
            .await;
        assert_eq!(st, StatusCode::OK);
    }
    // Promote heavy_uid to team TL (still non-admin -> must get 403 ADMIN_REQUIRED)
    let (st, _) = h
        .req(
            Method::PUT,
            &format!("/api/v1/admin/teams/{team_id}/members/{heavy_uid}/role"),
            Some(&admin_tok),
            Some(json!({ "team_role": "tl" })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    // Customize cust_uid (sets quota_customized = TRUE)
    let (st, _) = h
        .req(
            Method::PUT,
            &format!("/api/v1/admin/users/{cust_uid}/quota"),
            Some(&admin_tok),
            Some(json!({ "quota_limit_1d": "40", "quota_limit_7d": "150", "quota_limit_5h": "25" })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    // Set distinct 5h/total/concurrency/rpm on heavy_uid to verify apply preserves non-1d/7d dimensions
    let (st, _) = h
        .req(
            Method::PUT,
            &format!("/api/v1/admin/users/{heavy_uid}/quota"),
            Some(&admin_tok),
            Some(json!({
                "quota_limit_5h": "15",
                "quota_limit_1d": "20",
                "quota_limit_7d": "80",
                "quota_limit_total": "9999",
                "concurrency_limit": 9,
                "rpm_limit": 77
            })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    // Reset heavy_uid quota_customized=false so skip_customized_users=true still includes heavy_uid
    sqlx::query("UPDATE users SET quota_customized = FALSE WHERE id = $1")
        .bind(heavy_uid)
        .execute(&h.state.db)
        .await
        .unwrap();

    // Disable dis_uid
    let (st, _) = h
        .req(
            Method::PUT,
            &format!("/api/v1/admin/users/{dis_uid}/quota"),
            Some(&admin_tok),
            Some(json!({ "status": "disabled", "quota_limit_7d": "55" })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    // Insert pending membership for pend_uid
    sqlx::query(
        "INSERT INTO team_members (team_id, user_id, team_role, join_status) VALUES ($1, $2, 'member', 'pending') ON CONFLICT (user_id) DO UPDATE SET team_id = $1, join_status = 'pending'",
    )
    .bind(team_id)
    .bind(pend_uid)
    .execute(&h.state.db)
    .await
    .unwrap();

    // Record original admin quota to ensure admin is never modified
    let (st, _) = h
        .req(
            Method::PUT,
            &format!("/api/v1/admin/users/{admin_uid}/quota"),
            Some(&admin_tok),
            Some(json!({ "quota_limit_1d": "500", "quota_limit_7d": "3000" })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    // 4. Verify non-admin (TL) is blocked with 403 ADMIN_REQUIRED
    let (st, forb1) = h
        .req(
            Method::POST,
            &format!("/api/v1/admin/groups/{grp_main}/quota-recommendation"),
            Some(&heavy_tok),
            Some(json!({})),
        )
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN, "forb1: {forb1}");
    assert_eq!(forb1["error"]["code"], "ADMIN_REQUIRED");

    let (st, forb2) = h
        .req(
            Method::POST,
            &format!("/api/v1/admin/groups/{grp_main}/quota-recommendation/apply"),
            Some(&heavy_tok),
            Some(json!({ "quota_limit_7d": "100" })),
        )
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    assert_eq!(forb2["error"]["code"], "ADMIN_REQUIRED");

    // 5. Verify 404 / 409 / 400 validation boundaries
    let (st, nf) = h
        .req(
            Method::POST,
            "/api/v1/admin/groups/999999/quota-recommendation",
            Some(&admin_tok),
            Some(json!({})),
        )
        .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    assert_eq!(nf["error"]["code"], "GROUP_NOT_FOUND");

    let (st, dis_apply) = h
        .req(
            Method::POST,
            &format!("/api/v1/admin/groups/{grp_disabled}/quota-recommendation/apply"),
            Some(&admin_tok),
            Some(json!({ "quota_limit_7d": "100" })),
        )
        .await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(dis_apply["error"]["code"], "GROUP_DISABLED");

    for bad_rec in [
        json!({ "lookback_days": 0 }),
        json!({ "lookback_days": 91 }),
        json!({ "strategy": "turbo" }),
        json!({ "target_utilization": 0.4 }),
        json!({ "target_utilization": 1.1 }),
        json!({ "pool_capacity_7d_override": "0" }),
        json!({ "pool_capacity_7d_override": "-10" }),
    ] {
        let (st, body) = h
            .req(
                Method::POST,
                &format!("/api/v1/admin/groups/{grp_main}/quota-recommendation"),
                Some(&admin_tok),
                Some(bad_rec),
            )
            .await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "expected 400: {body}");
        assert_eq!(body["error"]["code"], "INVALID_QUOTA_PLANNER_PARAMS");
    }

    for bad_apply in [
        json!({}),
        json!({ "quota_limit_1d": "0" }),
        json!({ "quota_limit_7d": "0" }),
        json!({ "quota_limit_1d": "120", "quota_limit_7d": "100" }),
        json!({ "quota_limit_7d": "100", "lookback_days": 0 }),
        json!({ "quota_limit_7d": "100", "strategy": "invalid" }),
    ] {
        let (st, body) = h
            .req(
                Method::POST,
                &format!("/api/v1/admin/groups/{grp_main}/quota-recommendation/apply"),
                Some(&admin_tok),
                Some(bad_apply),
            )
            .await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "expected 400 apply: {body}");
        assert_eq!(body["error"]["code"], "INVALID_QUOTA_PLANNER_PARAMS");
    }

    // 6. Seed diverse accounts for capacity estimation
    let now = Utc::now();
    let updated_recent = (now - Duration::minutes(5)).to_rfc3339();
    let reset_future = (now + Duration::days(3)).to_rfc3339();
    let reset_consumed_at = (now - Duration::days(1)).to_rfc3339();

    let (st, a_obs) = h
        .req(
            Method::POST,
            "/api/v1/admin/accounts",
            Some(&admin_tok),
            Some(json!({
                "name": "pro-observed",
                "auth_type": "oauth",
                "credentials": { "access_token": "ey-obs", "plan_type": "pro" },
                "extra": {
                    "auto_pause_7d_threshold": 80.0
                },
                "group_ids": [grp_main]
            })),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "a_obs: {a_obs}");
    let acc_obs_id = a_obs["id"].as_i64().unwrap();
    apicloud_db::repos::update_account_codex_extra(
        &h.state.db,
        acc_obs_id,
        json!({
            "plan_type": "pro",
            "codex_7d_used_percent": 50.0,
            "codex_7d_reset_at": reset_future,
            "codex_usage_updated_at": updated_recent,
            "codex_7d_window_minutes": 10080,
            "codex_last_reset_consumed_at": reset_consumed_at
        }),
        None,
    )
    .await
    .unwrap();

    // Shared pro account with no 7d percent yet -> imputed by pro median ($200) * 100% * share
    let (st, a_shared) = h
        .req(
            Method::POST,
            "/api/v1/admin/accounts",
            Some(&admin_tok),
            Some(json!({
                "name": "pro-shared-new",
                "auth_type": "oauth",
                "credentials": { "access_token": "ey-sh", "plan_type": "PRO" },
                "extra": {
                    "auto_pause_7d_threshold": 0.0
                },
                "group_ids": [grp_main, grp_other, grp_disabled]
            })),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "a_shared: {a_shared}");
    let acc_shared_id = a_shared["id"].as_i64().unwrap();
    apicloud_db::repos::update_account_codex_extra(
        &h.state.db,
        acc_shared_id,
        json!({ "plan_type": "PRO", "codex_7d_used_percent": 0.0 }),
        None,
    )
    .await
    .unwrap();

    // Plus account in grp_main with no sample -> imputed by global plus account in grp_other ($100 * 100% = $100)
    let (st, a_plus_local) = h
        .req(
            Method::POST,
            "/api/v1/admin/accounts",
            Some(&admin_tok),
            Some(json!({
                "name": "plus-new-local",
                "auth_type": "oauth",
                "credentials": { "access_token": "ey-pl", "plan_type": "plus" },
                "extra": { "auto_pause_7d_threshold": 0.0 },
                "group_ids": [grp_main]
            })),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "a_plus_local: {a_plus_local}");
    let acc_plus_local_id = a_plus_local["id"].as_i64().unwrap();
    apicloud_db::repos::update_account_codex_extra(
        &h.state.db,
        acc_plus_local_id,
        json!({ "plan_type": "plus" }),
        None,
    )
    .await
    .unwrap();

    let (st, a_plus_global) = h
        .req(
            Method::POST,
            "/api/v1/admin/accounts",
            Some(&admin_tok),
            Some(json!({
                "name": "plus-global-donor",
                "auth_type": "oauth",
                "credentials": { "access_token": "ey-pg", "plan_type": "plus" },
                "extra": { "auto_pause_7d_threshold": 0.0 },
                "group_ids": [grp_other]
            })),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "a_plus_global: {a_plus_global}");
    let acc_plus_global_id = a_plus_global["id"].as_i64().unwrap();
    apicloud_db::repos::update_account_codex_extra(
        &h.state.db,
        acc_plus_global_id,
        json!({
            "plan_type": "plus",
            "codex_7d_used_percent": 50.0,
            "codex_7d_reset_at": reset_future,
            "codex_usage_updated_at": updated_recent
        }),
        None,
    )
    .await
    .unwrap();
    h.state.reload_scheduler_snapshot().await;

    // API key account (unestimated, excluded when require_oauth_only=true) + disabled account
    let (st, a_apikey) = h
        .req(
            Method::POST,
            "/api/v1/admin/accounts",
            Some(&admin_tok),
            Some(json!({
                "name": "apikey-acct",
                "auth_type": "apikey",
                "credentials": { "api_key": "sk-test-apikey" },
                "group_ids": [grp_main]
            })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let _acc_apikey_id = a_apikey["id"].as_i64().unwrap();

    let (st, a_dis) = h
        .req(
            Method::POST,
            "/api/v1/admin/accounts",
            Some(&admin_tok),
            Some(json!({
                "name": "disabled-acct",
                "auth_type": "oauth",
                "credentials": { "access_token": "ey-dis", "plan_type": "pro" },
                "group_ids": [grp_main]
            })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let acc_dis_id = a_dis["id"].as_i64().unwrap();
    let (st, _) = h
        .req(
            Method::PUT,
            &format!("/api/v1/admin/accounts/{acc_dis_id}"),
            Some(&admin_tok),
            Some(json!({ "status": "disabled" })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    // 7. Insert deterministic usage_logs rows across past complete days
    let insert_log = |uid: i64, acc_id: i64, gid: i64, cost: &str, created_at: DateTime<Utc>| {
        let db = h.state.db.clone();
        let req_id = format!("req-{}", uuid::Uuid::new_v4());
        let dec = Decimal::from_str_exact(cost).unwrap();
        async move {
            sqlx::query(
                r#"
                INSERT INTO usage_logs (
                    request_id, user_id, team_id, api_key_id, account_id, group_id,
                    model, requested_model, upstream_model, inbound_endpoint, upstream_endpoint,
                    input_tokens, output_tokens, total_cost, actual_cost, account_cost, created_at
                ) VALUES (
                    $1, $2, $3, 1, $4, $5,
                    'gpt-5.4', 'gpt-5.4', 'gpt-5.4', '/v1/responses', '/v1/responses',
                    1000, 500, $6, $6, $6, $7
                )
                "#,
            )
            .bind(req_id)
            .bind(uid)
            .bind(team_id)
            .bind(acc_id)
            .bind(gid)
            .bind(dec)
            .bind(created_at)
            .execute(&db)
            .await
            .unwrap();
        }
    };

    // Pre-reset log for acc_obs (2 days ago, BEFORE reset_consumed_at 1 day ago) -> MUST NOT inflate acc_obs 7d window!
    insert_log(heavy_uid, acc_obs_id, grp_main, "999", now - Duration::days(2)).await;
    // Post-reset log for acc_obs (12 hours ago, BEFORE updated_recent 5m ago) -> $100 at 50% => raw_full $200, usable(80%) $160
    insert_log(heavy_uid, acc_obs_id, grp_main, "100", now - Duration::hours(12)).await;
    // Global plus donor log (12 hours ago) -> $50 at 50% => raw_full $100
    insert_log(heavy_uid, acc_plus_global_id, grp_other, "50", now - Duration::hours(12)).await;
    // Shared pro account logs: $75 in grp_main + $25 in grp_other + $500 in grp_disabled (disabled group must NOT dilute active share!)
    insert_log(heavy_uid, acc_shared_id, grp_main, "75", now - Duration::days(3)).await;
    insert_log(heavy_uid, acc_shared_id, grp_other, "25", now - Duration::days(3)).await;
    insert_log(heavy_uid, acc_shared_id, grp_disabled, "500", now - Duration::days(3)).await;
    // Disabled admin historical usage must count as other_historical_7d, NOT active admin_background_7d (Minor #3)
    let dis_admin_uid: i64 = sqlx::query_scalar(
        "INSERT INTO users (email, username, password_hash, role, status) VALUES ('disabled-admin@example.com', 'dis-admin', 'hash', 'admin', 'disabled') RETURNING id",
    )
    .fetch_one(&h.state.db)
    .await
    .unwrap();
    // Customized user usage, active admin background usage, disabled admin + unbound left_uid historical usage (3-4 days ago)
    insert_log(cust_uid, acc_shared_id, grp_main, "40", now - Duration::days(4)).await;
    insert_log(admin_uid, acc_shared_id, grp_main, "28", now - Duration::days(4)).await;
    insert_log(left_uid, acc_shared_id, grp_main, "14", now - Duration::days(4)).await;
    insert_log(dis_admin_uid, acc_shared_id, grp_main, "14", now - Duration::days(4)).await;

    // 8. Run recommendation on grp_main (lookback 14d, balanced)
    let (st, rec) = h
        .req(
            Method::POST,
            &format!("/api/v1/admin/groups/{grp_main}/quota-recommendation"),
            Some(&admin_tok),
            Some(json!({ "lookback_days": 14, "strategy": "balanced" })),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "recommend: {rec}");

    // Exact pool capacity check (ignoring grp_disabled $500 log):
    // acc_obs: $160; acc_shared: $200 * (75+40+28+14+14) / (171+25) = 200 * 171 / 196 = 174.4898; acc_plus_local: $100 => total $434.49
    let expected_cap = 160.0 + (200.0 * 171.0 / 196.0) + 100.0;
    let est_cap: f64 = rec["pool"]["estimated_capacity_7d"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!(
        (est_cap - expected_cap).abs() < 0.02,
        "expected ${expected_cap:.2} estimated pool capacity, got {est_cap} ({rec})"
    );
    // Nit #3: apikey account breakdown must show effective_pause_7d_threshold == 0.0
    let apikey_item = rec["pool"]["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["name"] == "apikey-acct")
        .unwrap();
    assert_eq!(apikey_item["effective_pause_7d_threshold"], 0.0);

    assert_eq!(rec["pool"]["observed_accounts"], 1);
    assert_eq!(rec["pool"]["median_imputed_accounts"], 2);
    assert_eq!(rec["pool"]["unestimated_accounts"], 1);
    assert_eq!(rec["pool"]["healthy_accounts"], 4);
    assert_eq!(rec["pool"]["total_accounts"], 5);
    assert_eq!(
        Decimal::from_str_exact(rec["pool"]["admin_background_7d"].as_str().unwrap()).unwrap(),
        Decimal::from(14)
    ); // Active admin $28 over 14d => $14/wk (disabled admin excluded!)
    assert_eq!(
        Decimal::from_str_exact(rec["pool"]["other_historical_7d"].as_str().unwrap()).unwrap(),
        Decimal::from(14)
    ); // left_uid $14 + disabled_admin $14 = $28 over 14d => $14/wk
    assert_eq!(rec["simulation"]["bound_user_count"], 3); // heavy, idle, cust (excludes admin, disabled, pending, left)
    assert_eq!(rec["bound_teams"][0]["is_multi_group"], true);

    let r7: f64 = rec["recommendation"]["recommended_7d"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let r1: f64 = rec["recommendation"]["recommended_1d"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let fair7: f64 = rec["recommendation"]["fair_share_7d"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!(r7 > fair7, "oversubscription should raise 7d above fair share ({r7} vs {fair7})");
    assert!(r1 > 0.0 && r1 <= r7);

    // 9. Verify manual override + skip_customized_users=true + lookback_days=1 + empty group
    let (st, rec_ov) = h
        .req(
            Method::POST,
            &format!("/api/v1/admin/groups/{grp_main}/quota-recommendation"),
            Some(&admin_tok),
            Some(json!({
                "lookback_days": 14,
                "strategy": "balanced",
                "pool_capacity_7d_override": "1000",
                "skip_customized_users": true
            })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(rec_ov["pool"]["manual_override_used"], true);
    assert_eq!(
        Decimal::from_str_exact(rec_ov["pool"]["effective_capacity_7d"].as_str().unwrap()).unwrap(),
        Decimal::from(1000)
    );
    assert_eq!(
        Decimal::from_str_exact(
            rec_ov["pool"]["skipped_customized_background_7d"].as_str().unwrap()
        )
        .unwrap(),
        Decimal::from(20)
    );
    assert_eq!(rec_ov["simulation"]["target_user_count"], 2);

    let (st, rec_1d) = h
        .req(
            Method::POST,
            &format!("/api/v1/admin/groups/{grp_main}/quota-recommendation"),
            Some(&admin_tok),
            Some(json!({ "lookback_days": 1 })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(rec_1d["params"]["window_mode"], "rolling_fallback");
    assert_eq!(rec_1d["params"]["effective_lookback_days"], 1);

    let (st, rec_empty) = h
        .req(
            Method::POST,
            &format!("/api/v1/admin/groups/{grp_empty}/quota-recommendation"),
            Some(&admin_tok),
            Some(json!({ "pool_capacity_7d_override": "500" })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(rec_empty["recommendation"]["recommended_7d"].is_null());
    assert!(rec_empty["recommendation"]["recommended_1d"].is_null());

    // Toggle require_oauth_only=true -> apikey account moves from unestimated to inactive_excluded & cache invalidates
    let (st, _) = h
        .req(
            Method::PUT,
            &format!("/api/v1/admin/groups/{grp_main}"),
            Some(&admin_tok),
            Some(json!({ "require_oauth_only": true })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (st, rec_oauth) = h
        .req(
            Method::POST,
            &format!("/api/v1/admin/groups/{grp_main}/quota-recommendation"),
            Some(&admin_tok),
            Some(json!({ "lookback_days": 14 })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(rec_oauth["pool"]["unestimated_accounts"], 0);
    assert_eq!(rec_oauth["pool"]["healthy_accounts"], 3);

    // 10. Hydrate Redis quota hash for heavy_uid with live usage, then test single-dimension apply
    let ukey = user_quota_key(heavy_uid);
    hydrate_quota_cache(
        &h.state.redis,
        &ukey,
        &QuotaHydration {
            limit_5h: decimal_usd_to_micros(Decimal::from(15)).unwrap(),
            limit_1d: decimal_usd_to_micros(Decimal::from(20)).unwrap(),
            limit_7d: decimal_usd_to_micros(Decimal::from(80)).unwrap(),
            limit_total: decimal_usd_to_micros(Decimal::from(9999)).unwrap(),
            usage_5h: 0,
            usage_1d: decimal_usd_to_micros(Decimal::new(1234, 2)).unwrap(),
            usage_7d: decimal_usd_to_micros(Decimal::new(4567, 2)).unwrap(),
            usage_total: 0,
            win_5h: 0,
            win_1d: 0,
            win_7d: 0,
            reset_at: 0,
        },
        3600,
    )
    .await
    .unwrap();

    // Single-dimension apply (only 7d) + skip_customized_users=true + sync_teams=false
    let (st, ap1) = h
        .req(
            Method::POST,
            &format!("/api/v1/admin/groups/{grp_main}/quota-recommendation/apply"),
            Some(&admin_tok),
            Some(json!({
                "quota_limit_7d": "220",
                "skip_customized_users": true,
                "sync_bound_teams_default_quota": false,
                "lookback_days": 14,
                "strategy": "balanced"
            })),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "apply1: {ap1}");
    assert_eq!(ap1["applied"], true);
    assert_eq!(ap1["updated_user_count"], 2); // heavy + idle
    assert_eq!(ap1["skipped_customized_count"], 1); // cust skipped
    assert_eq!(ap1["updated_team_count"], 0);

    // Verify heavy_uid preserved 1d/5h/total/concurrency/rpm, updated 7d=220, set quota_customized=true
    let heavy_row = sqlx::query(
        "SELECT quota_limit_5h, quota_limit_1d, quota_limit_7d, quota_limit_total, concurrency_limit, rpm_limit, quota_customized FROM users WHERE id = $1",
    )
    .bind(heavy_uid)
    .fetch_one(&h.state.db)
    .await
    .unwrap();
    assert_eq!(heavy_row.get::<Option<Decimal>, _>("quota_limit_5h"), Some(Decimal::from(15)));
    assert_eq!(heavy_row.get::<Option<Decimal>, _>("quota_limit_1d"), Some(Decimal::from(20)));
    assert_eq!(heavy_row.get::<Option<Decimal>, _>("quota_limit_7d"), Some(Decimal::from(220)));
    assert_eq!(heavy_row.get::<Option<Decimal>, _>("quota_limit_total"), Some(Decimal::from(9999)));
    assert_eq!(heavy_row.get::<i32, _>("concurrency_limit"), 9);
    assert_eq!(heavy_row.get::<Option<i32>, _>("rpm_limit"), Some(77));
    assert!(heavy_row.get::<bool, _>("quota_customized"));

    // Verify Redis Hash updated lim_7d in-place AND preserved usage_1d / usage_7d!
    let mut rconn = h.state.redis.manager();
    let hash_map: std::collections::HashMap<String, i64> = redis::cmd("HGETALL")
        .arg(&ukey)
        .query_async(&mut rconn)
        .await
        .unwrap();
    assert_eq!(
        hash_map.get("limit_7d").copied(),
        Some(decimal_usd_to_micros(Decimal::from(220)).unwrap())
    );
    assert_eq!(
        hash_map.get("limit_1d").copied(),
        Some(decimal_usd_to_micros(Decimal::from(20)).unwrap())
    );
    assert_eq!(
        hash_map.get("usage_1d").copied(),
        Some(decimal_usd_to_micros(Decimal::new(1234, 2)).unwrap())
    );
    assert_eq!(
        hash_map.get("usage_7d").copied(),
        Some(decimal_usd_to_micros(Decimal::new(4567, 2)).unwrap())
    );

    // Verify cust_uid was skipped, admin/disabled/pending untouched
    let cust_q7: Option<Decimal> = sqlx::query_scalar("SELECT quota_limit_7d FROM users WHERE id = $1")
        .bind(cust_uid)
        .fetch_one(&h.state.db)
        .await
        .unwrap();
    assert_eq!(cust_q7, Some(Decimal::from(150)));
    let admin_q7: Option<Decimal> = sqlx::query_scalar("SELECT quota_limit_7d FROM users WHERE id = $1")
        .bind(admin_uid)
        .fetch_one(&h.state.db)
        .await
        .unwrap();
    assert_eq!(admin_q7, Some(Decimal::from(3000)));
    let dis_q7: Option<Decimal> = sqlx::query_scalar("SELECT quota_limit_7d FROM users WHERE id = $1")
        .bind(dis_uid)
        .fetch_one(&h.state.db)
        .await
        .unwrap();
    assert_eq!(dis_q7, Some(Decimal::from(55)));
    let pend_q7: Option<Decimal> = sqlx::query_scalar("SELECT quota_limit_7d FROM users WHERE id = $1")
        .bind(pend_uid)
        .fetch_one(&h.state.db)
        .await
        .unwrap();
    assert_eq!(pend_q7, Some(Decimal::ZERO));

    // Verify immediate re-recommend reflects updated live user quota even while L1 usage cache is warm!
    let (st, rec_after) = h
        .req(
            Method::POST,
            &format!("/api/v1/admin/groups/{grp_main}/quota-recommendation"),
            Some(&admin_tok),
            Some(json!({ "lookback_days": 14 })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let heavy_sim = rec_after["simulation"]["users"]
        .as_array()
        .unwrap()
        .iter()
        .find(|u| u["user_id"] == heavy_uid)
        .unwrap();
    assert_eq!(
        Decimal::from_str_exact(heavy_sim["current_limit_7d"].as_str().unwrap()).unwrap(),
        Decimal::from(220)
    );

    // 11. Dual-dimension apply + sync_bound_teams_default_quota=true + skip_customized_users=false
    sqlx::query("UPDATE users SET quota_customized = FALSE WHERE id = $1")
        .bind(idle_uid)
        .execute(&h.state.db)
        .await
        .unwrap();
    let (st, ap2) = h
        .req(
            Method::POST,
            &format!("/api/v1/admin/groups/{grp_main}/quota-recommendation/apply"),
            Some(&admin_tok),
            Some(json!({
                "quota_limit_1d": "65",
                "quota_limit_7d": "240",
                "skip_customized_users": false,
                "sync_bound_teams_default_quota": true
            })),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "apply2: {ap2}");
    assert_eq!(ap2["updated_user_count"], 3);
    assert_eq!(ap2["updated_team_count"], 1);

    let (t_q1, t_q7): (Option<Decimal>, Option<Decimal>) =
        sqlx::query_as("SELECT default_quota_1d, default_quota_7d FROM teams WHERE id = $1")
            .bind(team_id)
            .fetch_one(&h.state.db)
            .await
            .unwrap();
    assert_eq!(t_q1, Some(Decimal::from(65)));
    assert_eq!(t_q7, Some(Decimal::from(240)));

    // idle_uid kept quota_customized=false, cust_uid kept quota_customized=true (R2-251)
    let idle_cust: bool = sqlx::query_scalar("SELECT quota_customized FROM users WHERE id = $1")
        .bind(idle_uid)
        .fetch_one(&h.state.db)
        .await
        .unwrap();
    let cust_still: bool = sqlx::query_scalar("SELECT quota_customized FROM users WHERE id = $1")
        .bind(cust_uid)
        .fetch_one(&h.state.db)
        .await
        .unwrap();
    assert!(!idle_cust);
    assert!(cust_still);

    // Verify audit_logs entry
    let audit_cnt: i64 = sqlx::query_scalar(
        "SELECT COUNT(*)::bigint FROM audit_logs WHERE action = 'group.apply_quota_recommendation' AND target_id = $1",
    )
    .bind(grp_main.to_string())
    .fetch_one(&h.state.db)
    .await
    .unwrap();
    assert_eq!(audit_cnt, 2);

    // 11b. Additional CR regressions:
    // (a) Disabled group read-only recommendation returns 200 with status="disabled"
    let (st, rec_dis) = h
        .req(
            Method::POST,
            &format!("/api/v1/admin/groups/{grp_disabled}/quota-recommendation"),
            Some(&admin_tok),
            Some(json!({ "lookback_days": 14 })),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "disabled group read-only preview: {rec_dis}");
    assert_eq!(rec_dis["group"]["status"], "disabled");

    // (b) Major #1 + frozen ceiling snapshot + peak_rate_enabled effective multiplier + N=14 today-only rolling_fallback
    let (st, g_edge) = h
        .req(
            Method::POST,
            "/api/v1/admin/groups",
            Some(&admin_tok),
            Some(json!({ "name": "Planner-Edge", "rate_multiplier": "1.0" })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let grp_edge = g_edge["id"].as_i64().unwrap();
    sqlx::query("UPDATE groups SET peak_rate_enabled = TRUE WHERE id = $1")
        .bind(grp_edge)
        .execute(&h.state.db)
        .await
        .unwrap();

    // Account 1 in grp_edge: `team` plan with valid snapshot (30%) but $0 local usage -> must impute from global `team` donor ($200)
    let (st, a_team_zero) = h
        .req(
            Method::POST,
            "/api/v1/admin/accounts",
            Some(&admin_tok),
            Some(json!({
                "name": "team-zero-local",
                "auth_type": "oauth",
                "credentials": { "access_token": "ey-tz", "plan_type": "team" },
                "extra": { "auto_pause_7d_threshold": 0.0 },
                "group_ids": [grp_edge]
            })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let acc_team_zero_id = a_team_zero["id"].as_i64().unwrap();
    apicloud_db::repos::update_account_codex_extra(
        &h.state.db,
        acc_team_zero_id,
        json!({
            "plan_type": "team",
            "codex_7d_used_percent": 30.0,
            "codex_7d_reset_at": reset_future,
            "codex_usage_updated_at": updated_recent
        }),
        None,
    )
    .await
    .unwrap();

    // Global `team` donor in grp_other: $60 at 30% => raw_full $200
    let (st, a_team_donor) = h
        .req(
            Method::POST,
            "/api/v1/admin/accounts",
            Some(&admin_tok),
            Some(json!({
                "name": "team-global-donor",
                "auth_type": "oauth",
                "credentials": { "access_token": "ey-td", "plan_type": "team" },
                "extra": { "auto_pause_7d_threshold": 0.0 },
                "group_ids": [grp_other]
            })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let acc_team_donor_id = a_team_donor["id"].as_i64().unwrap();
    apicloud_db::repos::update_account_codex_extra(
        &h.state.db,
        acc_team_donor_id,
        json!({
            "plan_type": "team",
            "codex_7d_used_percent": 30.0,
            "codex_7d_reset_at": reset_future,
            "codex_usage_updated_at": updated_recent
        }),
        None,
    )
    .await
    .unwrap();

    // Account 2 in grp_edge: frozen at auto-pause ceiling (85% >= 80%, stale 5h ago, reset_at > now) -> still valid observed_7d!
    // $85 at 85% => raw_full $100, usable(80%) = $80
    let stale_5h = (now - Duration::hours(5)).to_rfc3339();
    let (st, a_frozen) = h
        .req(
            Method::POST,
            "/api/v1/admin/accounts",
            Some(&admin_tok),
            Some(json!({
                "name": "frozen-ceiling-acct",
                "auth_type": "oauth",
                "credentials": { "access_token": "ey-fr", "plan_type": "enterprise" },
                "extra": { "auto_pause_7d_threshold": 80.0 },
                "group_ids": [grp_edge]
            })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let acc_frozen_id = a_frozen["id"].as_i64().unwrap();
    apicloud_db::repos::update_account_codex_extra(
        &h.state.db,
        acc_frozen_id,
        json!({
            "plan_type": "enterprise",
            "codex_7d_used_percent": 85.0,
            "codex_7d_reset_at": reset_future,
            "codex_usage_updated_at": stale_5h
        }),
        None,
    )
    .await
    .unwrap();

    // Account 3 in grp_edge: overnight idle account (10% used, auto_pause=0, updated 10h ago > stale_snapshot_seconds,
    // but reset_at > now and updated_at inside current 7d window) -> MUST be observed_7d ($15 / 10% = $150)!
    let stale_10h = (now - Duration::hours(10)).to_rfc3339();
    let (st, a_overnight) = h
        .req(
            Method::POST,
            "/api/v1/admin/accounts",
            Some(&admin_tok),
            Some(json!({
                "name": "overnight-idle-acct",
                "auth_type": "oauth",
                "credentials": { "access_token": "ey-ov", "plan_type": "prolite" },
                "extra": { "auto_pause_7d_threshold": 0.0 },
                "group_ids": [grp_edge]
            })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let acc_overnight_id = a_overnight["id"].as_i64().unwrap();
    apicloud_db::repos::update_account_codex_extra(
        &h.state.db,
        acc_overnight_id,
        json!({
            "plan_type": "prolite",
            "codex_7d_used_percent": 10.0,
            "codex_7d_reset_at": reset_future,
            "codex_usage_updated_at": stale_10h
        }),
        None,
    )
    .await
    .unwrap();

    // Account 4 in grp_edge: past reset_at (reset 1h ago) -> MUST be excluded as unestimated
    let reset_past = (now - Duration::hours(1)).to_rfc3339();
    let (st, a_past_reset) = h
        .req(
            Method::POST,
            "/api/v1/admin/accounts",
            Some(&admin_tok),
            Some(json!({
                "name": "past-reset-acct",
                "auth_type": "oauth",
                "credentials": { "access_token": "ey-pr", "plan_type": "ultra_unseen" },
                "group_ids": [grp_edge]
            })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let acc_past_reset_id = a_past_reset["id"].as_i64().unwrap();
    apicloud_db::repos::update_account_codex_extra(
        &h.state.db,
        acc_past_reset_id,
        json!({
            "plan_type": "ultra_unseen",
            "codex_7d_used_percent": 20.0,
            "codex_7d_reset_at": reset_past,
            "codex_usage_updated_at": updated_recent
        }),
        None,
    )
    .await
    .unwrap();

    // Account 5 in grp_edge: missing reset_at + stale updated_at (10h ago) -> MUST be excluded as unestimated
    let (st, a_no_reset_stale) = h
        .req(
            Method::POST,
            "/api/v1/admin/accounts",
            Some(&admin_tok),
            Some(json!({
                "name": "no-reset-stale-acct",
                "auth_type": "oauth",
                "credentials": { "access_token": "ey-nr", "plan_type": "ultra_unseen" },
                "group_ids": [grp_edge]
            })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let acc_no_reset_stale_id = a_no_reset_stale["id"].as_i64().unwrap();
    apicloud_db::repos::update_account_codex_extra(
        &h.state.db,
        acc_no_reset_stale_id,
        json!({
            "plan_type": "ultra_unseen",
            "codex_7d_used_percent": 25.0,
            "codex_usage_updated_at": stale_10h
        }),
        None,
    )
    .await
    .unwrap();

    // Account 6 in grp_edge: missing reset_at + FRESH updated_at (5m ago) -> is_fresh_without_reset = true!
    // $10 at 20% => raw_full $50, usable = $50
    let (st, a_fresh_no_reset) = h
        .req(
            Method::POST,
            "/api/v1/admin/accounts",
            Some(&admin_tok),
            Some(json!({
                "name": "fresh-no-reset-acct",
                "auth_type": "oauth",
                "credentials": { "access_token": "ey-fnr", "plan_type": "ultra_fresh" },
                "extra": { "auto_pause_7d_threshold": 0.0 },
                "group_ids": [grp_edge]
            })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let acc_fresh_no_reset_id = a_fresh_no_reset["id"].as_i64().unwrap();
    apicloud_db::repos::update_account_codex_extra(
        &h.state.db,
        acc_fresh_no_reset_id,
        json!({
            "plan_type": "ultra_fresh",
            "codex_7d_used_percent": 20.0,
            "codex_usage_updated_at": updated_recent
        }),
        None,
    )
    .await
    .unwrap();

    // Account 7 in grp_edge: future updated_at (now + 10m > max_future_skew 5m) -> MUST be rejected as unestimated
    let updated_future_10m = (now + Duration::minutes(10)).to_rfc3339();
    let (st, a_future_skew) = h
        .req(
            Method::POST,
            "/api/v1/admin/accounts",
            Some(&admin_tok),
            Some(json!({
                "name": "future-skew-acct",
                "auth_type": "oauth",
                "credentials": { "access_token": "ey-fs", "plan_type": "ultra_unseen" },
                "group_ids": [grp_edge]
            })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let acc_future_skew_id = a_future_skew["id"].as_i64().unwrap();
    apicloud_db::repos::update_account_codex_extra(
        &h.state.db,
        acc_future_skew_id,
        json!({
            "plan_type": "ultra_unseen",
            "codex_7d_used_percent": 20.0,
            "codex_7d_reset_at": reset_future,
            "codex_usage_updated_at": updated_future_10m
        }),
        None,
    )
    .await
    .unwrap();

    // Account 8 in grp_edge: codex_last_reset_consumed_at (1h ago) AFTER updated_at (3h ago) -> u < window_start -> unestimated
    let consumed_1h = (now - Duration::hours(1)).to_rfc3339();
    let updated_3h = (now - Duration::hours(3)).to_rfc3339();
    let (st, a_reset_after_upd) = h
        .req(
            Method::POST,
            "/api/v1/admin/accounts",
            Some(&admin_tok),
            Some(json!({
                "name": "reset-consumed-after-upd-acct",
                "auth_type": "oauth",
                "credentials": { "access_token": "ey-rc", "plan_type": "ultra_unseen" },
                "group_ids": [grp_edge]
            })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let acc_reset_after_upd_id = a_reset_after_upd["id"].as_i64().unwrap();
    apicloud_db::repos::update_account_codex_extra(
        &h.state.db,
        acc_reset_after_upd_id,
        json!({
            "plan_type": "ultra_unseen",
            "codex_7d_used_percent": 30.0,
            "codex_7d_reset_at": reset_future,
            "codex_usage_updated_at": updated_3h,
            "codex_last_reset_consumed_at": consumed_1h
        }),
        None,
    )
    .await
    .unwrap();

    // Account 9 in grp_edge: corrupted negative used_percent (-5.0) -> unestimated & usage_7d_percent sanitized to null
    let (st, a_neg_pct) = h
        .req(
            Method::POST,
            "/api/v1/admin/accounts",
            Some(&admin_tok),
            Some(json!({
                "name": "neg-pct-acct",
                "auth_type": "oauth",
                "credentials": { "access_token": "ey-np", "plan_type": "ultra_unseen" },
                "group_ids": [grp_edge]
            })),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let acc_neg_pct_id = a_neg_pct["id"].as_i64().unwrap();
    apicloud_db::repos::update_account_codex_extra(
        &h.state.db,
        acc_neg_pct_id,
        json!({
            "plan_type": "ultra_unseen",
            "codex_7d_used_percent": -5.0,
            "codex_7d_reset_at": reset_future,
            "codex_usage_updated_at": stale_10h
        }),
        None,
    )
    .await
    .unwrap();
    h.state.reload_scheduler_snapshot().await;

    // Insert donor log ($60) + frozen account log ($85 in grp_other 6h ago before stale_5h)
    // + overnight idle account log ($15 in grp_other 11h ago before stale_10h; plus $5 AFTER stale_10h that MUST NOT inflate window cost!)
    // + fresh-no-reset account log ($10 in grp_other 1h ago before updated_recent)
    insert_log(heavy_uid, acc_team_donor_id, grp_other, "60", now - Duration::hours(12)).await;
    insert_log(heavy_uid, acc_frozen_id, grp_other, "85", now - Duration::hours(6)).await;
    insert_log(heavy_uid, acc_overnight_id, grp_other, "15", now - Duration::hours(11)).await;
    insert_log(heavy_uid, acc_overnight_id, grp_other, "5", now - Duration::hours(2)).await;
    insert_log(heavy_uid, acc_fresh_no_reset_id, grp_other, "10", now - Duration::hours(1)).await;

    // Insert TODAY-ONLY log in grp_edge with total_cost=$10, actual_cost=$15 (1.5x peak effective multiplier, rolling_fallback!)
    // Pin timestamp >= business-tz today_start so test is deterministic even during 00:00-00:01 midnight window.
    let today_start_epoch =
        apicloud_core::validation::business_day_midnight_epoch(now, h.state.cfg.timezone);
    let today_start_ts = DateTime::from_timestamp(today_start_epoch, 0).unwrap_or(now);
    let edge_today_ts = Utc::now().max(today_start_ts + Duration::seconds(1));
    sqlx::query(
        r#"
        INSERT INTO usage_logs (
            request_id, user_id, team_id, api_key_id, account_id, group_id,
            model, requested_model, upstream_model, inbound_endpoint, upstream_endpoint,
            input_tokens, output_tokens, total_cost, actual_cost, account_cost, created_at
        ) VALUES (
            $1, $2, $3, 1, $4, $5,
            'gpt-5.4', 'gpt-5.4', 'gpt-5.4', '/v1/responses', '/v1/responses',
            1000, 500, 10, 15, 10, $6
        )
        "#,
    )
    .bind(format!("req-edge-{}", uuid::Uuid::new_v4()))
    .bind(heavy_uid)
    .bind(team_id)
    .bind(acc_team_donor_id)
    .bind(grp_edge)
    .bind(edge_today_ts)
    .execute(&h.state.db)
    .await
    .unwrap();

    let (st, rec_edge) = h
        .req(
            Method::POST,
            &format!("/api/v1/admin/groups/{grp_edge}/quota-recommendation"),
            Some(&admin_tok),
            Some(json!({ "lookback_days": 14 })),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "edge recommend: {rec_edge}");
    assert_eq!(rec_edge["params"]["window_mode"], "rolling_fallback");
    assert_eq!(rec_edge["params"]["effective_lookback_days"], 1);
    assert_eq!(rec_edge["group"]["effective_multiplier"], 1.5);
    // team-zero-local imputed $200 + frozen-ceiling observed $80 + overnight-idle observed $150 + fresh-no-reset observed $50
    // = $480 raw usable * 1.5x = $720.00!
    // past-reset, no-reset-stale, future-skew, reset-consumed-after-upd, neg-pct must remain unestimated (5).
    assert_eq!(rec_edge["pool"]["observed_accounts"], 3);
    assert_eq!(rec_edge["pool"]["median_imputed_accounts"], 1);
    assert_eq!(rec_edge["pool"]["unestimated_accounts"], 5);
    assert_eq!(
        Decimal::from_str_exact(rec_edge["pool"]["estimated_capacity_7d"].as_str().unwrap()).unwrap(),
        Decimal::from(720)
    );
    let edge_accs = rec_edge["pool"]["accounts"].as_array().unwrap();
    let ov_item = edge_accs.iter().find(|a| a["account_id"] == acc_overnight_id).unwrap();
    assert_eq!(ov_item["estimation_source"], "observed_7d");
    assert_eq!(ov_item["usage_7d_percent"], 10.0);
    let fnr_item = edge_accs.iter().find(|a| a["account_id"] == acc_fresh_no_reset_id).unwrap();
    assert_eq!(fnr_item["estimation_source"], "observed_7d");
    assert_eq!(fnr_item["usage_7d_percent"], 20.0);
    let pr_item = edge_accs.iter().find(|a| a["account_id"] == acc_past_reset_id).unwrap();
    assert_eq!(pr_item["estimation_source"], "unestimated");
    assert_eq!(pr_item["usage_7d_percent"], 0.0);
    let nr_item = edge_accs.iter().find(|a| a["account_id"] == acc_no_reset_stale_id).unwrap();
    assert_eq!(nr_item["estimation_source"], "unestimated");
    assert!(nr_item["usage_7d_percent"].is_null());
    let fs_item = edge_accs.iter().find(|a| a["account_id"] == acc_future_skew_id).unwrap();
    assert_eq!(fs_item["estimation_source"], "unestimated");
    let rc_item = edge_accs.iter().find(|a| a["account_id"] == acc_reset_after_upd_id).unwrap();
    assert_eq!(rc_item["estimation_source"], "unestimated");
    assert!(rc_item["usage_7d_percent"].is_null());
    let np_item = edge_accs.iter().find(|a| a["account_id"] == acc_neg_pct_id).unwrap();
    assert_eq!(np_item["estimation_source"], "unestimated");
    assert!(np_item["usage_7d_percent"].is_null());

    // 12. Rate-limit test: exhaust 30/60s budget on recommend endpoint -> 429 QUOTA_PLANNER_RATE_LIMITED
    let mut hit_429 = false;
    for _ in 0..35 {
        let (st, body) = h
            .req(
                Method::POST,
                &format!("/api/v1/admin/groups/{grp_main}/quota-recommendation"),
                Some(&admin_tok),
                Some(json!({ "lookback_days": 14 })),
            )
            .await;
        if st == StatusCode::TOO_MANY_REQUESTS {
            assert_eq!(body["error"]["code"], "QUOTA_PLANNER_RATE_LIMITED");
            hit_429 = true;
            break;
        }
        assert_eq!(st, StatusCode::OK);
    }
    assert!(hit_429, "expected 429 QUOTA_PLANNER_RATE_LIMITED after 30 requests");
}
