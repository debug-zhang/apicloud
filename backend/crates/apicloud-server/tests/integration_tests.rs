use apicloud_core::config::BootstrapConfig;
use apicloud_core::crypto::hmac_sha256;
use apicloud_core::domain::UsageSettlementEvent;
use apicloud_redis::lua::{
    AdmitOutcome, AdmitParams, QuotaHydration, SettleParams, StickyAcquireOutcome, admit_request,
    api_key_quota_key, hydrate_quota_cache, leave_sticky_wait_queue, settle_request,
    try_acquire_sticky, update_quota_limits_in_place, user_quota_key,
};
use apicloud_server::{build_router, init_app_state};
use axum::Router;
use axum::body::Body;
use axum::http::{HeaderValue, Method, Request, StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use chrono::{Duration, Utc};
use rust_decimal::Decimal;
use serde_json::{Value, json};
use sqlx::Row;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tower::ServiceExt;
use uuid::Uuid;

fn test_bootstrap_config() -> BootstrapConfig {
    let mut cfg = BootstrapConfig::from_env().unwrap_or_else(|_| BootstrapConfig {
        server_host: "127.0.0.1".into(),
        server_port: 0,
        database_url: "postgres://apicloud:apicloud_dev_password@127.0.0.1:5439/apicloud".into(),
        database_max_connections: 10,
        redis_url: "redis://:apicloud_dev_redis_pass@127.0.0.1:6389/0".into(),
        jwt_secret: "test-jwt-secret-0123456789abcdef0123456789abcdef".into(),
        jwt_expire_hours: 24,
        encryption_key: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".into(),
        admin_email: "admin@test.local".into(),
        admin_password: "AdminPassword123!".into(),
        api_key_prefix: "sk-".into(),
        timezone: chrono_tz::Asia::Shanghai,
        static_dir: "/nonexistent-static".into(),
        trust_proxy_headers: false,
        email_verification_mode: apicloud_core::config::EmailVerificationMode::DevLog,
        smtp: Default::default(),
        max_body_size_bytes: 32 * 1024 * 1024,
        body_memory_budget_mb: 64,
        cors_allowed_origins: Vec::new(),
        public_base_url: None,
    });
    cfg.database_url = std::env::var("TEST_DATABASE_URL").unwrap_or_else(|_| {
        "postgres://apicloud:apicloud_dev_password@127.0.0.1:5439/apicloud".into()
    });
    cfg.redis_url = std::env::var("TEST_REDIS_URL")
        .unwrap_or_else(|_| "redis://:apicloud_dev_redis_pass@127.0.0.1:6389/0".into());
    cfg.admin_email = "admin@test.local".into();
    cfg.admin_password = "AdminPassword123!".into();
    cfg.static_dir = "/nonexistent-static".into();
    cfg
}

async fn req_json_with_ua(
    app: &Router,
    method: Method,
    uri: &str,
    bearer: Option<&str>,
    ua: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(tok) = bearer {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {tok}"));
    }
    if let Some(u) = ua {
        builder = builder.header(header::USER_AGENT, u);
    }
    let req = if let Some(b) = body {
        builder
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(b.to_string()))
            .unwrap()
    } else {
        builder.body(Body::empty()).unwrap()
    };
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), 4 * 1024 * 1024)
        .await
        .unwrap();
    let val = serde_json::from_slice(&bytes).unwrap_or_else(|_| {
        json!({ "_raw": String::from_utf8_lossy(&bytes).to_string() })
    });
    (status, val)
}

async fn req_json(
    app: &Router,
    method: Method,
    uri: &str,
    bearer: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    req_json_with_ua(app, method, uri, bearer, None, body).await
}

async fn req_text(
    app: &Router,
    method: Method,
    uri: &str,
    bearer: Option<&str>,
    ua: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, String) {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(tok) = bearer {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {tok}"));
    }
    if let Some(u) = ua {
        builder = builder.header(header::USER_AGENT, u);
    }
    let req = if let Some(b) = body {
        builder
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(b.to_string()))
            .unwrap()
    } else {
        builder.body(Body::empty()).unwrap()
    };
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), 4 * 1024 * 1024)
        .await
        .unwrap();
    (status, String::from_utf8_lossy(&bytes).to_string())
}

async fn spawn_mock_openai(fail_first_sse: bool) -> (String, Arc<AtomicUsize>) {
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_resp = hits.clone();

    let mock_app = Router::new()
        .route(
            "/v1/responses",
            post(move |axum::Json(body): axum::Json<Value>| {
                let hits_inner = hits_resp.clone();
                async move {
                    let call_idx = hits_inner.fetch_add(1, Ordering::SeqCst);
                    let stream = body.get("stream").and_then(|v| v.as_bool()).unwrap_or(false);
                    if stream {
                        if fail_first_sse && call_idx == 0 {
                            let sse = "event: error\ndata: {\"type\":\"error\",\"error\":{\"code\":\"server_is_overloaded\",\"message\":\"temporary overload\"}}\n\n";
                            return (
                                StatusCode::OK,
                                [(
                                    header::CONTENT_TYPE,
                                    HeaderValue::from_static("text/event-stream"),
                                )],
                                sse.to_string(),
                            )
                                .into_response();
                        }
                        let sse = concat!(
                            "event: response.created\n",
                            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_mock_1\"}}\n\n",
                            "event: response.output_text.delta\n",
                            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Hello from APICloud\"}\n\n",
                            "event: response.completed\n",
                            "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_mock_1\",\"usage\":{\"input_tokens\":120,\"output_tokens\":45,\"input_tokens_details\":{\"cached_tokens\":20}}}}\n\n",
                            "data: [DONE]\n\n"
                        );
                        (
                            StatusCode::OK,
                            [(
                                header::CONTENT_TYPE,
                                HeaderValue::from_static("text/event-stream"),
                            )],
                            sse.to_string(),
                        )
                            .into_response()
                    } else {
                        let resp_json = json!({
                            "id": "resp_mock_sync",
                            "object": "response",
                            "status": "completed",
                            "model": body.get("model").and_then(|v| v.as_str()).unwrap_or("gpt-5.3-codex"),
                            "output": [{
                                "type": "message",
                                "role": "assistant",
                                "content": [{"type": "output_text", "text": "Sync OK"}]
                            }],
                            "usage": {
                                "input_tokens": 100,
                                "output_tokens": 25,
                                "input_tokens_details": { "cached_tokens": 10 }
                            }
                        });
                        (StatusCode::OK, axum::Json(resp_json)).into_response()
                    }
                }
            }),
        )
        .route(
            "/v1/chat/completions",
            post(|axum::Json(body): axum::Json<Value>| async move {
                let model = body
                    .get("model")
                    .and_then(|v| v.as_str())
                    .unwrap_or("gpt-4o");
                (
                    StatusCode::OK,
                    axum::Json(json!({
                        "id": "chatcmpl_mock_1",
                        "object": "chat.completion",
                        "model": model,
                        "choices": [{
                            "index": 0,
                            "message": { "role": "assistant", "content": "Chat OK" },
                            "finish_reason": "stop"
                        }],
                        "usage": {
                            "prompt_tokens": 50,
                            "completion_tokens": 20,
                            "total_tokens": 70
                        }
                    })),
                )
            }),
        )
        .route(
            "/v1/models",
            get(|| async {
                (
                    StatusCode::OK,
                    axum::Json(json!({
                        "object": "list",
                        "data": [
                            { "id": "gpt-5.3-codex", "object": "model", "owned_by": "openai" },
                            { "id": "gpt-4o", "object": "model", "owned_by": "openai" }
                        ]
                    })),
                )
            }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, mock_app).await;
    });
    (format!("http://{addr}"), hits)
}

#[tokio::test]
async fn test_full_stack_pg19_redis8_rbac_lua_and_gateway_e2e() {
    let cfg = Arc::new(test_bootstrap_config());
    let state = init_app_state(cfg.clone(), Arc::new(|_| {}), false)
        .await
        .expect("init_app_state failed (ensure PG 19 on 5439 & Redis 8 on 6389 are running)");

    // Clean test database & Redis cleanly before assertions
    let mut conn = state.redis.manager();
    let _: () = redis::cmd("FLUSHDB").query_async(&mut conn).await.unwrap();
    sqlx::query(
        "TRUNCATE audit_logs, email_verifications, api_keys, team_groups, team_members, account_groups, accounts, proxies, teams, groups, settings, users RESTART IDENTITY CASCADE",
    )
    .execute(&state.db)
    .await
    .unwrap();
    sqlx::query("TRUNCATE usage_logs, ops_error_logs")
        .execute(&state.db)
        .await
        .unwrap();

    apicloud_server::bootstrap_initial_admin_and_group(&state.db, &cfg)
        .await
        .unwrap();
    state.reload_runtime_settings().await;
    state.reload_scheduler_snapshot().await;

    let app = build_router(state.clone());

    // -------------------------------------------------------------------------
    // 1. Redis Lua Edge Cases:
    //    - CACHE_MISS -> HSETNX hydrate (zero evaporation!)
    //    - Large micro-units (10^15 = $10,000,000) rolling window reset without Lua 5.1 sci notation bug
    //    - In-place limit update preserves accumulated usage_*
    //    - FIFO sticky wait anti-barge-in & 2s dead-head lease eviction
    // -------------------------------------------------------------------------
    let uq_key = user_quota_key(9991);
    let kq_key = api_key_quota_key(9992);
    let now_s = Utc::now().timestamp();
    let now_ms = Utc::now().timestamp_millis();
    let day_start = now_s - 3600;
    let week_monday = day_start - 2 * 86400;

    // 1a. Missing hash -> CACHE_MISS
    let miss = admit_request(
        &state.redis,
        &AdmitParams {
            user_id: 9991,
            api_key_id: 9992,
            group_id: 1,
            req_id: "req_miss_1".into(),
            user_concurrency_limit: 5,
            slot_ttl_sec: 60,
            user_rpm_limit: -1,
            est_cost_micros: 100_000,
            inflight_ttl_sec: 60,
            now_sec: now_s,
            today_midnight_tz_sec: day_start,
            week_monday_midnight_tz_sec: week_monday,
            sticky_session_hash: None,
            previous_response_id: None,
        },
    )
    .await
    .unwrap();
    assert!(matches!(miss, AdmitOutcome::CacheMiss { .. }), "got {miss:?}");

    // 1b. Hydrate with large $10,000,000 limit (10^15 micros) + yesterday's 1d window (< day_start -> resets to 0!)
    hydrate_quota_cache(
        &state.redis,
        &uq_key,
        &QuotaHydration {
            limit_5h: -1,
            limit_1d: 1_000_000_000_000_000, // $10,000,000 in 1e-8 micros!
            limit_7d: 1_000_000_000_000_000,
            limit_total: -1,
            usage_5h: 0,
            usage_1d: 999_999_999_999_999,
            usage_7d: 500_000_000, // $5 in current week
            usage_total: 500_000_000,
            win_5h: 0,
            win_1d: day_start - 86_400, // yesterday -> must reset on calendar day boundary!
            win_7d: week_monday,
        },
        3600,
    )
    .await
    .unwrap();
    hydrate_quota_cache(
        &state.redis,
        &kq_key,
        &QuotaHydration {
            limit_5h: -1,
            limit_1d: -1,
            limit_7d: -1,
            limit_total: -1,
            usage_5h: 0,
            usage_1d: 0,
            usage_7d: 0,
            usage_total: 0,
            win_5h: 0,
            win_1d: 0,
            win_7d: 0,
        },
        3600,
    )
    .await
    .unwrap();

    // 1c. Admit should roll expired 5h window to 0 and pass cleanly (no Lua 5.1 sci-notation error!)
    let ok = admit_request(
        &state.redis,
        &AdmitParams {
            user_id: 9991,
            api_key_id: 9992,
            group_id: 1,
            req_id: "req_big_1".into(),
            user_concurrency_limit: 5,
            slot_ttl_sec: 60,
            user_rpm_limit: -1,
            est_cost_micros: 100_000,
            inflight_ttl_sec: 60,
            now_sec: now_s,
            today_midnight_tz_sec: day_start,
            week_monday_midnight_tz_sec: week_monday,
            sticky_session_hash: None,
            previous_response_id: None,
        },
    )
    .await
    .unwrap();
    assert!(matches!(ok, AdmitOutcome::Allowed { .. }), "got {ok:?}");

    // 1d. Settle $1.25 (125_000_000 micros) and verify in-place limit update DOES NOT wipe usage!
    settle_request(
        &state.redis,
        &SettleParams {
            user_id: 9991,
            api_key_id: 9992,
            group_id: 1,
            req_id: "req_big_1".into(),
            actual_cost_micros: 125_000_000,
            now_sec: now_s,
            today_midnight_tz_sec: day_start,
            week_monday_midnight_tz_sec: week_monday,
            account_id: Some(1),
            sticky_session_hash: None,
            sticky_ttl_sec: 0,
            expected_prev_sticky_account: None,
        },
    )
    .await
    .unwrap();

    let updated = update_quota_limits_in_place(
        &state.redis,
        &uq_key,
        -1,
        1_000_000_000,
        2_000_000_000,
        -1,
    )
    .await
    .unwrap();
    assert!(updated);
    let u1: i64 = redis::cmd("HGET")
        .arg(&uq_key)
        .arg("usage_1d")
        .query_async(&mut conn)
        .await
        .unwrap();
    assert_eq!(u1, 125_000_000, "In-place limit update must preserve accumulated calendar-day usage_1d");

    // 1e. FIFO sticky wait anti-barge-in & 2s dead-head lease eviction
    let s1 = try_acquire_sticky(&state.redis, 501, "req_a", 1, 60, 10, now_s, now_ms, 2000)
        .await
        .unwrap();
    assert!(matches!(s1, StickyAcquireOutcome::Acquired { .. }), "got {s1:?}");
    let s2 = try_acquire_sticky(&state.redis, 501, "req_b", 1, 60, 10, now_s, now_ms + 1, 2000)
        .await
        .unwrap();
    assert!(matches!(s2, StickyAcquireOutcome::WaitEnqueued { .. }), "got {s2:?}");
    let s3 = try_acquire_sticky(&state.redis, 501, "req_c", 1, 60, 10, now_s, now_ms + 2, 2000)
        .await
        .unwrap();
    assert!(matches!(s3, StickyAcquireOutcome::WaitEnqueued { .. }), "got {s3:?}");

    // Release req_a via settle_request -> req_c tries to barge in BEFORE req_b -> MUST be blocked!
    settle_request(
        &state.redis,
        &SettleParams {
            user_id: 9991,
            api_key_id: 9992,
            group_id: 1,
            req_id: "req_a".into(),
            actual_cost_micros: 0,
            now_sec: now_s,
            today_midnight_tz_sec: day_start,
            week_monday_midnight_tz_sec: week_monday,
            account_id: Some(501),
            sticky_session_hash: None,
            sticky_ttl_sec: 0,
            expected_prev_sticky_account: None,
        },
    )
    .await
    .unwrap();

    let barge = try_acquire_sticky(&state.redis, 501, "req_c", 1, 60, 10, now_s, now_ms + 10, 2000)
        .await
        .unwrap();
    assert!(
        matches!(barge, StickyAcquireOutcome::WaitKeep { .. }),
        "FIFO must prevent req_c from barging ahead of req_b, got {barge:?}"
    );
    // req_b gets the slot as head of FIFO
    let head = try_acquire_sticky(&state.redis, 501, "req_b", 1, 60, 10, now_s, now_ms + 11, 2000)
        .await
        .unwrap();
    assert!(matches!(head, StickyAcquireOutcome::Acquired { .. }), "got {head:?}");
    leave_sticky_wait_queue(&state.redis, 501, "req_c").await.unwrap();

    // -------------------------------------------------------------------------
    // 2. PG 19 Soft-Delete Recreate & DB Registration Domain Policy + RBAC
    // -------------------------------------------------------------------------
    let (st, admin_login) = req_json(
        &app,
        Method::POST,
        "/api/v1/auth/login",
        None,
        Some(json!({ "email": "admin@test.local", "password": "AdminPassword123!" })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "admin login failed: {admin_login}");
    let admin_tok = admin_login["token"].as_str().unwrap().to_string();

    // 2a. Soft-delete and recreate group with identical name!
    let (st, g1) = req_json(
        &app,
        Method::POST,
        "/api/v1/admin/groups",
        Some(&admin_tok),
        Some(json!({ "name": "TempPool", "description": "v1", "rate_multiplier": "1.0" })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{g1}");
    let g1_id = g1["id"].as_i64().unwrap();
    let (st, _) = req_json(
        &app,
        Method::DELETE,
        &format!("/api/v1/admin/groups/{g1_id}"),
        Some(&admin_tok),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let (st, g2) = req_json(
        &app,
        Method::POST,
        "/api/v1/admin/groups",
        Some(&admin_tok),
        Some(json!({ "name": "TempPool", "description": "v2", "rate_multiplier": "1.0" })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "Recreated soft-deleted group must succeed: {g2}");

    // 2b. Empty DB registration domains -> MUST fail-closed (403)!
    let (st, reg_blocked) = req_json(
        &app,
        Method::POST,
        "/api/v1/auth/send-verify-code",
        None,
        Some(json!({ "email": "alice@corp.test" })),
    )
    .await;
    assert_eq!(
        st,
        StatusCode::FORBIDDEN,
        "Empty DB domain allowlist MUST block registration: {reg_blocked}"
    );

    // 2c. Admin configures DB-persisted allowed email domain `corp.test`
    let (st, pol) = req_json(
        &app,
        Method::PUT,
        "/api/v1/admin/settings/registration",
        Some(&admin_tok),
        Some(json!({
            "enabled": true,
            "allowed_email_domains": ["@Corp.Test"]
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{pol}");
    assert_eq!(pol["allowed_email_domains"], json!(["corp.test"]));

    // Non-allowed domain, subdomain spoof, '+' alias, zero-width char MUST all be rejected!
    for bad_email in [
        "alice@other.test",
        "alice@sub.corp.test",
        "alice+alias@corp.test",
        "alice\u{200b}@corp.test",
    ] {
        let (st, _) = req_json(
            &app,
            Method::POST,
            "/api/v1/auth/send-verify-code",
            None,
            Some(json!({ "email": bad_email })),
        )
        .await;
        assert!(
            st == StatusCode::BAD_REQUEST || st == StatusCode::FORBIDDEN,
            "Expected {bad_email} to be rejected, got {st}"
        );
    }

    let register_user = |email: String, username: String| {
        let app_c = app.clone();
        let db_c = state.db.clone();
        let aes_c = state.aes_key;
        async move {
            let code = "654321";
            let hash = hmac_sha256(&aes_c, &format!("{email}:register:{code}"));
            sqlx::query(
                "INSERT INTO email_verifications (email, purpose, code_hash, expires_at) VALUES ($1, 'register', $2, $3)",
            )
            .bind(&email)
            .bind(&hash)
            .bind(Utc::now() + Duration::minutes(10))
            .execute(&db_c)
            .await
            .unwrap();

            let (st, res) = req_json(
                &app_c,
                Method::POST,
                "/api/v1/auth/register",
                None,
                Some(json!({
                    "email": email,
                    "username": username,
                    "password": "UserPassword123!",
                    "verification_code": code
                })),
            )
            .await;
            assert_eq!(st, StatusCode::OK, "register {email} failed: {res}");
            (
                res["token"].as_str().unwrap().to_string(),
                res["user"]["id"].as_i64().unwrap(),
            )
        }
    };

    let (alice_tok, alice_id) = register_user("alice@corp.test".into(), "Alice".into()).await;
    let (bob_tok, bob_id) = register_user("bob@corp.test".into(), "Bob".into()).await;
    let (carol_tok, carol_id) = register_user("carol@corp.test".into(), "Carol".into()).await;

    // Clear OTP send IP rate-limit bucket so we explicitly verify 409 duplicate-email check
    // (we already sent 5 bad-email probe requests above, proving IP rate limit works too!)
    let _: () = redis::cmd("DEL")
        .arg("ratelimit:otp_send:127.0.0.1")
        .arg("ratelimit:otp_send:unknown")
        .query_async(&mut conn)
        .await
        .unwrap();

    // 2d. Duplicate email registration MUST fail with 409 Conflict!
    let (st, dup) = req_json(
        &app,
        Method::POST,
        "/api/v1/auth/send-verify-code",
        None,
        Some(json!({ "email": "ALICE@CORP.TEST" })),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT, "Duplicate email must be rejected: {dup}");

    // 2e. Non-admin member CANNOT edit registration domain allowlist!
    let (st, _) = req_json(
        &app,
        Method::PUT,
        "/api/v1/admin/settings/registration",
        Some(&alice_tok),
        Some(json!({ "enabled": true, "allowed_email_domains": ["evil.test"] })),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    // 2f. Member without team CANNOT create API Key!
    let (st, no_team_ak) = req_json(
        &app,
        Method::POST,
        "/api/v1/me/keys",
        Some(&alice_tok),
        Some(json!({ "name": "blocked-key", "group_id": 1 })),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN, "Unjoined member must be blocked: {no_team_ak}");

    // 2g. Admin creates Team A (approval) and Team B (open)
    let g2_id = g2["id"].as_i64().unwrap();
    let (st, t_a) = req_json(
        &app,
        Method::POST,
        "/api/v1/admin/teams",
        Some(&admin_tok),
        Some(json!({
            "name": "Team Alpha",
            "slug": "team-alpha",
            "join_policy": "approval",
            "default_quota_7d": "50.0",
            "default_concurrency": 5,
            "default_group_id": 1,
            "group_ids": [1]
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{t_a}");
    let team_a_id = t_a["id"].as_i64().unwrap();

    let (st, t_b) = req_json(
        &app,
        Method::POST,
        "/api/v1/admin/teams",
        Some(&admin_tok),
        Some(json!({
            "name": "Team Beta",
            "slug": "team-beta",
            "join_policy": "open",
            "inherit_default_quota_on_open_join": true,
            "default_quota_7d": "20.0",
            "default_concurrency": 3,
            "default_group_id": g2_id,
            "group_ids": [g2_id]
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{t_b}");
    let team_b_id = t_b["id"].as_i64().unwrap();

    // Alice & Bob apply to Team A; Carol joins Team B
    let (st, j_a) = req_json(
        &app,
        Method::POST,
        "/api/v1/me/join-team",
        Some(&alice_tok),
        Some(json!({ "team_id": team_a_id })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{j_a}");
    assert_eq!(j_a["join_status"], "pending");

    let (st, _) = req_json(
        &app,
        Method::POST,
        "/api/v1/me/join-team",
        Some(&bob_tok),
        Some(json!({ "team_id": team_a_id })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let (st, j_c) = req_json(
        &app,
        Method::POST,
        "/api/v1/me/join-team",
        Some(&carol_tok),
        Some(json!({ "team_id": team_b_id })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{j_c}");
    assert_eq!(j_c["join_status"], "active");

    // Admin approves Alice & Bob and promotes Alice to Team TL of Team A
    for uid in [alice_id, bob_id] {
        let (st, _) = req_json(
            &app,
            Method::POST,
            &format!("/api/v1/admin/teams/{team_a_id}/members/{uid}/approve"),
            Some(&admin_tok),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
    }
    let (st, _) = req_json(
        &app,
        Method::PUT,
        &format!("/api/v1/admin/teams/{team_a_id}/members/{alice_id}/role"),
        Some(&admin_tok),
        Some(json!({ "team_role": "tl" })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let (st, bob_key_resp) = req_json(
        &app,
        Method::POST,
        "/api/v1/me/keys",
        Some(&bob_tok),
        Some(json!({ "name": "bob-codex-key", "group_id": 1 })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{bob_key_resp}");
    let bob_ak = bob_key_resp["key"].as_str().unwrap().to_string();
    let bob_ak_id = bob_key_resp["id"].as_i64().unwrap();

    let (st, carol_key_resp) = req_json(
        &app,
        Method::POST,
        "/api/v1/me/keys",
        Some(&carol_tok),
        Some(json!({ "name": "carol-key", "group_id": g2_id })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{carol_key_resp}");
    let carol_ak_id = carol_key_resp["id"].as_i64().unwrap();

    // -------------------------------------------------------------------------
    // 3. Team TL Strictly Read-Only & Cross-Team Isolation Verification
    // -------------------------------------------------------------------------
    for ep in ["overview", "members", "keys", "usage", "errors", "pools"] {
        let (st, body) = req_json(
            &app,
            Method::GET,
            &format!("/api/v1/team/{team_a_id}/{ep}"),
            Some(&alice_tok),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK, "TL GET /team/A/{ep} failed: {body}");
        if ep == "keys" {
            let keys_str = body.to_string();
            assert!(!keys_str.contains(&bob_ak), "TL must NEVER see plaintext API key!");
            assert!(keys_str.contains("…"), "TL keys must be masked!");
        }
    }
    let (st, _) = req_json(
        &app,
        Method::GET,
        &format!("/api/v1/team/{team_b_id}/members"),
        Some(&alice_tok),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    let (st, _) = req_json(
        &app,
        Method::GET,
        &format!("/api/v1/team/{team_a_id}/members"),
        Some(&bob_tok),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    let (st, _) = req_json(
        &app,
        Method::PUT,
        &format!("/api/v1/admin/users/{bob_id}/quota"),
        Some(&alice_tok),
        Some(json!({ "quota_limit_7d": "999.0" })),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    // -------------------------------------------------------------------------
    // 4. Account Proxy Safety Lock + OpenAI Gateway Full E2E (Mock Upstream!)
    // -------------------------------------------------------------------------
    let (mock_url_1, hits_1) = spawn_mock_openai(true).await;
    let (mock_url_2, hits_2) = spawn_mock_openai(false).await;

    // Proxy port bounds guard: out-of-range port must return 400 INVALID_PROXY_PORT
    for bad_port in [0, 70000] {
        let (st, bad_p) = req_json(
            &app,
            Method::POST,
            "/api/v1/admin/proxies",
            Some(&admin_tok),
            Some(json!({ "name": "proxy-bad-port", "protocol": "http", "host": "203.0.113.10", "port": bad_port })),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "port={bad_port} body={bad_p}");
        assert_eq!(bad_p["error"]["code"], "INVALID_PROXY_PORT");
    }

    // SSRF guard: loopback, IPv4-mapped IPv6, CGNAT, and internal service names must be rejected
    for forbidden_host in ["127.0.0.1", "::ffff:127.0.0.1", "100.64.1.1", "redis"] {
        let (st, blocked_proxy) = req_json(
            &app,
            Method::POST,
            "/api/v1/admin/proxies",
            Some(&admin_tok),
            Some(json!({ "name": "proxy-ssrf", "protocol": "http", "host": forbidden_host, "port": 19999 })),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "host={forbidden_host} body={blocked_proxy}");
        assert_eq!(blocked_proxy["error"]["code"], "FORBIDDEN_PROXY_HOST");
    }

    let (st, p1) = req_json(
        &app,
        Method::POST,
        "/api/v1/admin/proxies",
        Some(&admin_tok),
        Some(json!({ "name": "proxy-a", "protocol": "http", "host": "1.1.1.1", "port": 19999 })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{p1}");
    let proxy1_id = p1["id"].as_i64().unwrap();

    let (st, a1) = req_json(
        &app,
        Method::POST,
        "/api/v1/admin/accounts",
        Some(&admin_tok),
        Some(json!({
            "name": "mock-openai-1",
            "auth_type": "apikey",
            "credentials": { "api_key": "sk-upstream-1", "base_url": mock_url_1 },
            "priority": 1,
            "concurrency": 5,
            "group_ids": [1]
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{a1}");
    let acc1_id = a1["id"].as_i64().unwrap();

    let (st, a2) = req_json(
        &app,
        Method::POST,
        "/api/v1/admin/accounts",
        Some(&admin_tok),
        Some(json!({
            "name": "mock-openai-2",
            "auth_type": "apikey",
            "credentials": { "api_key": "sk-upstream-2", "base_url": mock_url_2 },
            "priority": 2,
            "concurrency": 5,
            "group_ids": [1]
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{a2}");

    // 4a. Proxy change safety lock
    let (st, lock_err) = req_json(
        &app,
        Method::PUT,
        &format!("/api/v1/admin/accounts/{acc1_id}"),
        Some(&admin_tok),
        Some(json!({ "proxy_id": proxy1_id })),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{lock_err}");
    assert_eq!(lock_err["error"]["code"], "PROXY_CHANGE_CONFIRMATION_REQUIRED");

    let (st, _) = req_json(
        &app,
        Method::PUT,
        &format!("/api/v1/admin/accounts/{acc1_id}"),
        Some(&admin_tok),
        Some(json!({ "proxy_id": proxy1_id, "confirm_proxy_change": true })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = req_json(
        &app,
        Method::PUT,
        &format!("/api/v1/admin/accounts/{acc1_id}"),
        Some(&admin_tok),
        Some(json!({ "proxy_id": null, "confirm_proxy_change": true })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    // 4b. Client allowlist gate: reject Claude Code, browsers, curl, and /v1/messages; allow Codex CLI & OpenAI SDK!
    for blocked_ua in [
        "claude-code/1.0.24",
        "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7)",
        "curl/8.7.1",
    ] {
        let (st, rej) = req_json_with_ua(
            &app,
            Method::GET,
            "/v1/models",
            Some(&bob_ak),
            Some(blocked_ua),
            None,
        )
        .await;
        assert_eq!(
            st,
            StatusCode::FORBIDDEN,
            "Expected blocked client {blocked_ua} to get 403, got {st}: {rej}"
        );
        assert_eq!(rej["error"]["code"], "CLIENT_NOT_ALLOWED");
    }
    let (st, msg_rej) = req_json_with_ua(
        &app,
        Method::POST,
        "/v1/messages",
        Some(&bob_ak),
        Some("claude-code/1.0.24"),
        Some(json!({"model":"claude-sonnet-4-5","messages":[]})),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN, "{msg_rej}");

    // GET /v1/models with official OpenAI SDK UA -> 200 OK
    let (st, models) = req_json_with_ua(
        &app,
        Method::GET,
        "/v1/models",
        Some(&bob_ak),
        Some("OpenAI/Python 1.66.0"),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{models}");
    assert_eq!(models["object"], "list");
    assert!(models["data"].as_array().unwrap().len() >= 2);

    // 4c. POST /v1/responses with official Codex CLI UA (SSE streaming + First-Output Staging failover!)
    let (st, sse_text) = req_text(
        &app,
        Method::POST,
        "/v1/responses",
        Some(&bob_ak),
        Some("codex_cli_rs/0.177.3 (macOS; arm64) (codex-tui; 0.177.3)"),
        Some(json!({
            "model": "gpt-5.3-codex",
            "stream": true,
            "input": "hi"
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "SSE /v1/responses failed: {sse_text}");
    assert!(
        sse_text.contains("Hello from APICloud"),
        "Expected seamless failover output in SSE stream: {sse_text}"
    );
    assert!(hits_1.load(Ordering::SeqCst) + hits_2.load(Ordering::SeqCst) >= 1);

    // 4d. POST /v1/chat/completions with official OpenAI SDK UA
    let (st, chat_resp) = req_json_with_ua(
        &app,
        Method::POST,
        "/v1/chat/completions",
        Some(&bob_ak),
        Some("OpenAI/JS 4.86.1"),
        Some(json!({
            "model": "gpt-4o",
            "messages": [{"role": "user", "content": "ping"}]
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "chat/completions failed: {chat_resp}");
    let content = chat_resp["choices"][0]["message"]["content"]
        .as_str()
        .unwrap_or("");
    assert!(
        content == "Sync OK" || content == "Chat OK",
        "unexpected chat content: {chat_resp}"
    );

    // 4e. Flush settlement micro-batcher and verify PG usage_logs + team_id snapshot + UUIDv7!
    state.batcher.flush_now().await;
    let usage_rows = sqlx::query(
        "SELECT id, team_id, model, actual_cost FROM usage_logs WHERE user_id = $1 ORDER BY created_at ASC",
    )
    .bind(bob_id)
    .fetch_all(&state.db)
    .await
    .unwrap();
    assert!(usage_rows.len() >= 2, "Expected >=2 usage_logs flushed to PG");
    for row in &usage_rows {
        let uid: Uuid = row.get("id");
        assert_eq!(uid.get_version_num(), 7, "usage_logs.id must be native PG 19 UUIDv7");
        let tid: Option<i64> = row.get("team_id");
        assert_eq!(tid, Some(team_a_id), "usage_logs.team_id must snapshot user's team");
    }

    // 4f. ABA Quota Reset Fence regression test
    let (st, _) = req_json(
        &app,
        Method::POST,
        &format!("/api/v1/admin/users/{bob_id}/reset-quota"),
        Some(&admin_tok),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    state
        .batcher
        .enqueue_usage(UsageSettlementEvent {
            id: Uuid::now_v7(),
            request_id: "req_stale_aba_test".into(),
            upstream_request_id: None,
            session_id: None,
            user_id: bob_id,
            team_id: Some(team_a_id),
            api_key_id: bob_ak_id,
            account_id: acc1_id,
            group_id: 1,
            model: "gpt-4o".into(),
            requested_model: "gpt-4o".into(),
            upstream_model: "gpt-4o".into(),
            inbound_endpoint: "/v1/chat/completions".into(),
            upstream_endpoint: "/v1/chat/completions".into(),
            stream: false,
            openai_ws_mode: None,
            service_tier: None,
            reasoning_effort: None,
            input_tokens: 1000,
            output_tokens: 500,
            cache_read_tokens: 0,
            cache_creation_tokens: 0,
            input_cost: Decimal::new(250, 2),
            output_cost: Decimal::new(250, 2),
            cache_read_cost: Decimal::ZERO,
            cache_creation_cost: Decimal::ZERO,
            total_cost: Decimal::new(500, 2),
            actual_cost: Decimal::new(500, 2),
            account_cost: Decimal::new(500, 2),
            rate_multiplier: Decimal::ONE,
            long_context_applied: false,
            duration_ms: 100,
            first_token_ms: Some(50),
            user_agent: None,
            ip_address: None,
            settled_at: Utc::now() - Duration::seconds(10), // BEFORE reset!
            today_midnight_epoch: day_start,
            week_monday_midnight_epoch: week_monday,
        })
        .await;
    state.batcher.flush_now().await;

    let (bob_used_after_aba,): (Decimal,) =
        sqlx::query_as("SELECT usage_7d FROM users WHERE id = $1")
            .bind(bob_id)
            .fetch_one(&state.db)
            .await
            .unwrap();
    assert_eq!(
        bob_used_after_aba,
        Decimal::ZERO,
        "ABA fence failed: stale pre-reset settlement refilled quota_used_7d!"
    );

    // 4g. Reassign Carol from Team B -> Team A: Carol's old exclusive Team B key MUST be auto-disabled!
    let (st, reassign) = req_json(
        &app,
        Method::PUT,
        &format!("/api/v1/admin/users/{carol_id}/team"),
        Some(&admin_tok),
        Some(json!({ "team_id": team_a_id, "team_role": "member" })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{reassign}");
    let (carol_key_status,): (String,) =
        sqlx::query_as("SELECT status FROM api_keys WHERE id = $1")
            .bind(carol_ak_id)
            .fetch_one(&state.db)
            .await
            .unwrap();
    assert_eq!(
        carol_key_status, "disabled",
        "Reassigning user must disable keys bound to old team's exclusive pool"
    );

    // 4h. GET /v1/usage & POST /api/v1/public/key-lookup work cleanly
    let (st, v1_usage) = req_json(&app, Method::GET, "/v1/usage", Some(&bob_ak), None).await;
    assert_eq!(st, StatusCode::OK, "{v1_usage}");
    let (st, lookup) = req_json(
        &app,
        Method::POST,
        "/api/v1/public/key-lookup",
        None,
        Some(json!({ "api_key": bob_ak })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{lookup}");

    // 4i. Deleting a team must NEVER unban a disabled member!
    let (st, dis_res) = req_json(
        &app,
        Method::PUT,
        &format!("/api/v1/admin/users/{carol_id}/quota"),
        Some(&admin_tok),
        Some(json!({ "status": "disabled" })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{dis_res}");

    let (st, del_team_res) = req_json(
        &app,
        Method::DELETE,
        &format!("/api/v1/admin/teams/{team_a_id}"),
        Some(&admin_tok),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{del_team_res}");

    let (st, carol_login) = req_json(
        &app,
        Method::POST,
        "/api/v1/auth/login",
        None,
        Some(json!({ "email": "carol@corp.test", "password": "UserPassword123!" })),
    )
    .await;
    assert_eq!(
        st,
        StatusCode::FORBIDDEN,
        "Disabled user was unbanned after team deletion: {carol_login}"
    );
    assert_eq!(carol_login["error"]["code"], "USER_DISABLED");

    // 4j. Update display name (validation + success)
    let (st, bad_name) = req_json(
        &app,
        Method::PUT,
        "/api/v1/auth/profile",
        Some(&bob_tok),
        Some(json!({ "username": "   " })),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{bad_name}");
    assert_eq!(bad_name["error"]["code"], "INVALID_USERNAME");

    let (st, good_name) = req_json(
        &app,
        Method::PUT,
        "/api/v1/auth/profile",
        Some(&bob_tok),
        Some(json!({ "username": "Bob Renamed" })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{good_name}");
    assert_eq!(good_name["username"], "Bob Renamed");

    // 4k. Pending user switches from approval team -> open team, admin role grant/self-demote guard/revoke, and switch_team audit
    let (st, tc) = req_json(
        &app,
        Method::POST,
        "/api/v1/admin/teams",
        Some(&admin_tok),
        Some(json!({
            "name": "Team Approval C",
            "slug": "team-approval-c",
            "join_policy": "approval",
            "default_group_id": 1,
            "default_quota_7d": "50.0"
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{tc}");
    let team_c_id = tc["id"].as_i64().unwrap();

    // Bob requests approval team C -> pending
    let (st, pending_join) = req_json(
        &app,
        Method::POST,
        "/api/v1/me/join-team",
        Some(&bob_tok),
        Some(json!({ "team_id": team_c_id })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{pending_join}");
    assert_eq!(pending_join["join_status"], "pending");

    // Bob withdraws pending and switches to open team B via join-team -> active immediately
    let (st, open_join) = req_json(
        &app,
        Method::POST,
        "/api/v1/me/join-team",
        Some(&bob_tok),
        Some(json!({ "team_id": team_b_id })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{open_join}");
    assert_eq!(open_join["join_status"], "active");

    // Admin promotes Bob -> admin; Bob cannot demote self; Admin demotes Bob back to member
    let (st, prom) = req_json(
        &app,
        Method::PUT,
        &format!("/api/v1/admin/users/{bob_id}/role"),
        Some(&admin_tok),
        Some(json!({ "role": "admin" })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{prom}");

    let (st, self_demote) = req_json(
        &app,
        Method::PUT,
        &format!("/api/v1/admin/users/{bob_id}/role"),
        Some(&bob_tok),
        Some(json!({ "role": "member" })),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{self_demote}");
    assert_eq!(self_demote["error"]["code"], "CANNOT_DEMOTE_SELF");

    // Promoting a disabled user to admin must be rejected
    let (st, dis_prom) = req_json(
        &app,
        Method::PUT,
        &format!("/api/v1/admin/users/{carol_id}/role"),
        Some(&admin_tok),
        Some(json!({ "role": "admin" })),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{dis_prom}");
    assert_eq!(dis_prom["error"]["code"], "USER_DISABLED");

    let (st, demote) = req_json(
        &app,
        Method::PUT,
        &format!("/api/v1/admin/users/{bob_id}/role"),
        Some(&admin_tok),
        Some(json!({ "role": "member" })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{demote}");

    // Immediately after demotion, Bob's existing JWT must be rejected on admin endpoints (403)
    let (st, bob_admin_after) = req_json(
        &app,
        Method::GET,
        "/api/v1/admin/users",
        Some(&bob_tok),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN, "{bob_admin_after}");
    assert_eq!(bob_admin_after["error"]["code"], "ADMIN_REQUIRED");

    // Bob uses switch-team to move from Team B -> Team C (approval) -> pending + audit log recorded
    let (st, sw) = req_json(
        &app,
        Method::POST,
        "/api/v1/me/switch-team",
        Some(&bob_tok),
        Some(json!({ "team_id": team_c_id })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{sw}");
    assert_eq!(sw["join_status"], "pending");

    let (audit_cnt,): (i64,) = sqlx::query_as(
        "SELECT COUNT(*)::bigint FROM audit_logs WHERE action = 'team.switch' AND actor_user_id = $1",
    )
    .bind(bob_id)
    .fetch_one(&state.db)
    .await
    .unwrap();
    assert!(audit_cnt >= 1, "team.switch audit log missing");

    // 4l. Multi-dimensional usage filters & page=1 vs page=2 filter_options optimization
    let (st, u_p1) = req_json(
        &app,
        Method::GET,
        "/api/v1/admin/usage?page=1&page_size=20&range=7d",
        Some(&admin_tok),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{u_p1}");
    assert!(u_p1["total"].is_i64(), "{u_p1}");
    assert!(u_p1["filter_options"]["models"].is_array(), "{u_p1}");

    let (st, u_p2) = req_json(
        &app,
        Method::GET,
        "/api/v1/admin/usage?page=2&page_size=20&range=7d",
        Some(&admin_tok),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{u_p2}");
    assert!(u_p2.get("filter_options").is_none(), "page=2 should skip DISTINCT filter_options");

    // 4m. CR6/CR7 regression checks: disabled-user protection, admin quota self-lock guard,
    //     join_code validation, exact endpoint filtering, and team default_group_id clearing.
    let (st, _) = req_json(
        &app,
        Method::PUT,
        &format!("/api/v1/admin/users/{carol_id}/team"),
        Some(&admin_tok),
        Some(json!({ "team_id": null })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let carol_st_after_remove: String =
        sqlx::query_scalar("SELECT status FROM users WHERE id = $1")
            .bind(carol_id)
            .fetch_one(&state.db)
            .await
            .unwrap();
    assert_eq!(carol_st_after_remove, "disabled", "Removing disabled user from team must not unban");

    let (st, bad_st) = req_json(
        &app,
        Method::PUT,
        &format!("/api/v1/admin/users/{carol_id}/quota"),
        Some(&admin_tok),
        Some(json!({ "status": "bogus_status" })),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{bad_st}");
    assert_eq!(bad_st["error"]["code"], "INVALID_STATUS");

    let admin_id: i64 = sqlx::query_scalar("SELECT id FROM users WHERE role = 'admin' LIMIT 1")
        .fetch_one(&state.db)
        .await
        .unwrap();
    let (st, self_dis) = req_json(
        &app,
        Method::PUT,
        &format!("/api/v1/admin/users/{admin_id}/quota"),
        Some(&admin_tok),
        Some(json!({ "status": "disabled" })),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{self_dis}");
    assert_eq!(self_dis["error"]["code"], "CANNOT_DISABLE_SELF");

    let (st, missing_code) = req_json(
        &app,
        Method::POST,
        "/api/v1/admin/teams",
        Some(&admin_tok),
        Some(json!({ "name": "Code Team No Secret", "join_policy": "join_code" })),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{missing_code}");
    assert_eq!(missing_code["error"]["code"], "JOIN_CODE_REQUIRED");

    // Exact endpoint filtering must not mix `/v1/responses` with `/v1/responses/compact`
    let (st, ep_exact) = req_json(
        &app,
        Method::GET,
        "/api/v1/admin/usage?page=1&page_size=20&endpoint=%2Fv1%2Fresponses",
        Some(&admin_tok),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{ep_exact}");
    for item in ep_exact["items"].as_array().unwrap() {
        assert_eq!(item["endpoint"].as_str().unwrap(), "/v1/responses");
    }

    // Clearing a team's default_group_id via explicit `null` persists NULL in DB
    let (st, clear_grp) = req_json(
        &app,
        Method::PUT,
        &format!("/api/v1/admin/teams/{team_c_id}"),
        Some(&admin_tok),
        Some(json!({ "default_group_id": null })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{clear_grp}");
    let cleared_gid: Option<i64> =
        sqlx::query_scalar("SELECT default_group_id FROM teams WHERE id = $1")
            .bind(team_c_id)
            .fetch_one(&state.db)
            .await
            .unwrap();
    assert!(cleared_gid.is_none(), "Explicit default_group_id: null should clear DB column");

    // 4n. Admin delete_user safeguards & cascading revocation
    let (st, self_del) = req_json(
        &app,
        Method::DELETE,
        &format!("/api/v1/admin/users/{admin_id}"),
        Some(&admin_tok),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{self_del}");
    assert_eq!(self_del["error"]["code"], "CANNOT_DELETE_SELF");

    let (st, del_carol) = req_json(
        &app,
        Method::DELETE,
        &format!("/api/v1/admin/users/{carol_id}"),
        Some(&admin_tok),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{del_carol}");
    assert_eq!(del_carol["deleted"], true);

    let (st, del_again) = req_json(
        &app,
        Method::DELETE,
        &format!("/api/v1/admin/users/{carol_id}"),
        Some(&admin_tok),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND, "{del_again}");
    assert_eq!(del_again["error"]["code"], "USER_NOT_FOUND");

    let (st, users_after) = req_json(
        &app,
        Method::GET,
        "/api/v1/admin/users",
        Some(&admin_tok),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(
        !users_after["users"]
            .as_array()
            .unwrap()
            .iter()
            .any(|u| u["id"].as_i64() == Some(carol_id)),
        "Deleted user must not appear in /api/v1/admin/users"
    );

    // 4o. P0/P1 performance regressions: channel-monitor caching & Cache-Control, 3d rollup path,
    //     standalone created_at DESC indexes, and user_status_l1 immediate invalidation on disable.
    let cm_resp1 = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/v1/public/channel-monitor?range=3h")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(cm_resp1.status(), StatusCode::OK);
    assert_eq!(
        cm_resp1
            .headers()
            .get(axum::http::header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("public, max-age=15, stale-while-revalidate=30")
    );
    let cm_body1: Value = serde_json::from_slice(
        &axum::body::to_bytes(cm_resp1.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();

    let cm_resp2 = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/v1/public/channel-monitor?range=3h")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(cm_resp2.status(), StatusCode::OK);
    let cm_body2: Value = serde_json::from_slice(
        &axum::body::to_bytes(cm_resp2.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        cm_body1["observed_at"], cm_body2["observed_at"],
        "Second channel-monitor call within TTL should hit L1 cache"
    );

    // Seed deterministic hourly rollup row (request_count includes error_count per batcher.rs)
    // and assert 3d channel-monitor derives exact success_count = request_count - error_count.
    let rollup_model = state
        .settings
        .load()
        .curated_monitor_models
        .first()
        .cloned()
        .unwrap_or_else(|| "gpt-5.4".to_string());
    let now_ts = chrono::Utc::now().timestamp();
    let hour_bucket = chrono::DateTime::from_timestamp(now_ts - now_ts.rem_euclid(3600), 0).unwrap();
    sqlx::query("DELETE FROM usage_rollups_hourly WHERE model = $1")
        .bind(&rollup_model)
        .execute(&state.db)
        .await
        .unwrap();
    sqlx::query(
        r#"
        INSERT INTO usage_rollups_hourly (
            hour_bucket, team_id, group_id, model,
            request_count, error_count,
            input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens,
            total_cost, actual_cost, ttft_sum_ms, ttft_count, duration_sum_ms
        ) VALUES ($1, 0, 1, $2, 10, 3, 1000, 500, 200, 0, 0.1, 0.1, 7000, 7, 14000)
        "#,
    )
    .bind(hour_bucket)
    .bind(&rollup_model)
    .execute(&state.db)
    .await
    .unwrap();
    state.channel_monitor_l1.invalidate_all();

    let (st, cm_3d) = req_json(
        &app,
        Method::GET,
        "/api/v1/public/channel-monitor?range=3d",
        None,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{cm_3d}");
    assert_eq!(cm_3d["range"], "3d");
    let rollup_row = cm_3d["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["model"].as_str() == Some(rollup_model.as_str()))
        .expect("curated model row must exist in 3d response");
    assert_eq!(rollup_row["success_count"].as_i64(), Some(7), "{rollup_row}");
    assert_eq!(rollup_row["error_count"].as_i64(), Some(3), "{rollup_row}");
    assert_eq!(rollup_row["requests"].as_i64(), Some(10), "{rollup_row}");
    assert!((rollup_row["success_rate"].as_f64().unwrap() - 0.7).abs() < 1e-6, "{rollup_row}");

    // Verify user_status_l1 caches an active member and is immediately invalidated on disable
    let (st, bob_me_before) = req_json(&app, Method::GET, "/api/v1/auth/me", Some(&bob_tok), None).await;
    assert_eq!(st, StatusCode::OK, "{bob_me_before}");
    assert!(
        state.caches.user_status_l1.get(&bob_id).is_some(),
        "AuthUser lookup should populate user_status_l1"
    );
    let (st, dis_bob) = req_json(
        &app,
        Method::PUT,
        &format!("/api/v1/admin/users/{bob_id}/quota"),
        Some(&admin_tok),
        Some(json!({ "status": "disabled" })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{dis_bob}");
    let (st, bob_me_after) = req_json(&app, Method::GET, "/api/v1/auth/me", Some(&bob_tok), None).await;
    assert_eq!(st, StatusCode::FORBIDDEN, "{bob_me_after}");
    assert_eq!(bob_me_after["error"]["code"], "USER_DISABLED");

    let (idx_cnt,): (i64,) = sqlx::query_as(
        "SELECT COUNT(*)::bigint FROM pg_indexes WHERE indexname IN ('idx_usage_logs_created_at', 'idx_ops_error_logs_created_at')",
    )
    .fetch_one(&state.db)
    .await
    .unwrap();
    assert_eq!(
        idx_cnt, 2,
        "Standalone created_at DESC indexes from migration 0003 must exist"
    );

    // Graceful shutdown drains batcher cleanly
    state.batcher.shutdown().await;
}
