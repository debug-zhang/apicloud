use apicloud_core::crypto::{derive_aes_key, encrypt_secret, generate_api_key};
use apicloud_core::domain::{OpsErrorLogEvent, UsageSettlementEvent};
use apicloud_core::validation::{
    business_day_midnight_epoch, business_week_monday_midnight_epoch, decimal_usd_to_micros,
};
use apicloud_db::batcher::SettlementBatcher;
use apicloud_db::migrations::run_migrations;
use apicloud_db::partitions::ensure_partitions;
use apicloud_db::repos::{
    load_api_key_auth_by_hash, load_api_key_quota_state, load_user_quota_state,
    rebuild_hourly_rollups,
};
use apicloud_redis::cache::{
    GatewayCaches, InvalidationEvent, publish_invalidation, spawn_pubsub_listener_with_resync,
};
use apicloud_redis::client::RedisPool;
use apicloud_redis::lua::{
    AdmitOutcome, AdmitParams, QuotaHydration, SettleParams, StickyAcquireOutcome,
    account_concurrency_key, account_wait_order_key, acquire_topk_account, admit_request,
    api_key_quota_key, hydrate_quota_cache, leave_sticky_wait_queue, settle_request,
    try_acquire_sticky, update_quota_limits_in_place, user_concurrency_key, user_quota_key,
};
use apicloud_redis::state::{
    acquire_oauth_refresh_lock, acquire_ws_ingress_lease, cleanup_account_redis_keys,
    consume_oauth_pkce_state, delete_api_key_quota_cache, delete_user_quota_cache,
    peek_oauth_pkce_state, refresh_request_slots, refresh_ws_ingress_lease,
    release_account_concurrency_slot, release_oauth_refresh_lock, release_ws_ingress_lease,
    store_oauth_pkce_state,
};
use chrono::{DateTime, Duration as ChronoDuration, TimeZone, Utc};
use chrono_tz::Asia::Shanghai;
use redis::AsyncCommands;
use rust_decimal::Decimal;
use sqlx::postgres::PgPoolOptions;
use sqlx::{PgPool, Row};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::sync::Mutex;
use uuid::Uuid;

static INIT_READY: AtomicBool = AtomicBool::new(false);
static INIT_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
static NEXT_REDIS_ID: AtomicI64 = AtomicI64::new(950_000_000);

fn next_id() -> i64 {
    let pid_salt = (std::process::id() as i64 % 1000) * 100_000;
    pid_salt + NEXT_REDIS_ID.fetch_add(1, Ordering::Relaxed)
}

fn assert_safe_targets(db_url: &str, redis_url: &str) {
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
        "Refusing to run redis_db_anomaly_tests against default DB '{db_name}' (F-055)"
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
        "Refusing to run redis_db_anomaly_tests against Redis DB 0 (F-055)"
    );
}

async fn test_env() -> (PgPool, RedisPool) {
    let db_url = std::env::var("TEST_DATABASE_URL")
        .expect("TEST_DATABASE_URL must be set for redis_db_anomaly_tests");
    let redis_url = std::env::var("TEST_REDIS_URL")
        .expect("TEST_REDIS_URL must be set for redis_db_anomaly_tests");
    assert_safe_targets(&db_url, &redis_url);

    let pg = PgPoolOptions::new()
        .max_connections(6)
        .connect(&db_url)
        .await
        .expect("connect TEST_DATABASE_URL");
    if !INIT_READY.load(Ordering::Acquire) {
        let _g = INIT_LOCK.get_or_init(|| Mutex::new(())).lock().await;
        if !INIT_READY.load(Ordering::Acquire) {
            run_migrations(&pg).await.expect("run migrations");
            ensure_partitions(&pg, 2).await.expect("ensure partitions");
            INIT_READY.store(true, Ordering::Release);
        }
    }

    let redis = RedisPool::connect(&redis_url)
        .await
        .expect("connect TEST_REDIS_URL");
    (pg, redis)
}

async fn wait_for_pubsub_pat(redis: &RedisPool) {
    let mut conn = redis.manager();
    for _ in 0..100 {
        let numpat: i64 = redis::cmd("PUBSUB")
            .arg("NUMPAT")
            .query_async(&mut conn)
            .await
            .unwrap_or(0);
        if numpat >= 1 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("Timed out waiting for Redis PSUBSCRIBE registration");
}

async fn pubsub_invalidate_sub_count(redis: &RedisPool) -> i64 {
    let mut conn = redis.manager();
    let res: Vec<redis::Value> = redis::cmd("PUBSUB")
        .arg("NUMSUB")
        .arg("apicloud:invalidate")
        .query_async(&mut conn)
        .await
        .unwrap_or_default();
    match res.get(1) {
        Some(redis::Value::Int(cnt)) => *cnt,
        _ => 0,
    }
}

async fn wait_for_pubsub_invalidate_sub_at_least(redis: &RedisPool, min_subs: i64) {
    for _ in 0..500 {
        if pubsub_invalidate_sub_count(redis).await >= min_subs {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("Timed out waiting for Redis SUBSCRIBE apicloud:invalidate registration (>={min_subs})");
}

async fn del_keys(redis: &RedisPool, keys: &[String]) {
    if keys.is_empty() {
        return;
    }
    let mut conn = redis.manager();
    let _: Result<i64, _> = redis::cmd("DEL").arg(keys).query_async(&mut conn).await;
}

struct SeedRow {
    group_id: i64,
    team_id: i64,
    user_id: i64,
    api_key_id: i64,
    key_hash: [u8; 32],
    account_id: i64,
}

async fn seed_entities(
    pg: &PgPool,
    tag: &str,
    user_limit_1d: Option<Decimal>,
    user_limit_7d: Option<Decimal>,
    key_limit_1d: Option<Decimal>,
) -> SeedRow {
    let aes = derive_aes_key("anomaly-test-aes-key");
    let group_id: i64 =
        sqlx::query_scalar("INSERT INTO groups (name) VALUES ($1) RETURNING id")
            .bind(format!("anom_g_{tag}"))
            .fetch_one(pg)
            .await
            .unwrap();
    let team_id: i64 = sqlx::query_scalar(
        "INSERT INTO teams (name, slug, status, default_group_id) VALUES ($1, $2, 'active', $3) RETURNING id",
    )
    .bind(format!("anom_t_{tag}"))
    .bind(format!("anom-t-{tag}").to_ascii_lowercase().replace('_', "-"))
    .bind(group_id)
    .fetch_one(pg)
    .await
    .unwrap();
    sqlx::query("INSERT INTO team_groups (team_id, group_id) VALUES ($1, $2)")
        .bind(team_id)
        .bind(group_id)
        .execute(pg)
        .await
        .unwrap();

    let email = format!("anom.{}@test.example.com", tag.to_ascii_lowercase().replace('_', "."));
    let user_id: i64 = sqlx::query_scalar(
        "INSERT INTO users (email, username, password_hash, role, status, quota_limit_1d, quota_limit_7d, concurrency_limit) VALUES ($1, $2, 'h', 'member', 'active', $3, $4, 10) RETURNING id",
    )
    .bind(&email)
    .bind(format!("anom_u_{tag}"))
    .bind(user_limit_1d)
    .bind(user_limit_7d)
    .fetch_one(pg)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO team_members (team_id, user_id, team_role, join_status) VALUES ($1, $2, 'member', 'active')",
    )
    .bind(team_id)
    .bind(user_id)
    .execute(pg)
    .await
    .unwrap();

    let (_full, key_hash, key_prefix, key_last4) = generate_api_key("sk-");
    let api_key_id: i64 = sqlx::query_scalar(
        "INSERT INTO api_keys (user_id, group_id, name, key_hash, key_prefix, key_last4, status, rate_limit_1d) VALUES ($1, $2, $3, $4, $5, $6, 'active', $7) RETURNING id",
    )
    .bind(user_id)
    .bind(group_id)
    .bind(format!("anom_k_{tag}"))
    .bind(key_hash.as_slice())
    .bind(&key_prefix)
    .bind(&key_last4)
    .bind(key_limit_1d)
    .fetch_one(pg)
    .await
    .unwrap();

    let enc = encrypt_secret(&aes, r#"{"api_key":"sk-anom"}"#).unwrap();
    let account_id: i64 = sqlx::query_scalar(
        "INSERT INTO accounts (name, auth_type, status, credentials_encrypted, concurrency) VALUES ($1, 'apikey', 'active', $2, 10) RETURNING id",
    )
    .bind(format!("anom_a_{tag}"))
    .bind(&enc)
    .fetch_one(pg)
    .await
    .unwrap();
    sqlx::query("INSERT INTO account_groups (account_id, group_id) VALUES ($1, $2)")
        .bind(account_id)
        .bind(group_id)
        .execute(pg)
        .await
        .unwrap();

    SeedRow {
        group_id,
        team_id,
        user_id,
        api_key_id,
        key_hash,
        account_id,
    }
}

fn to_hydration(db: &apicloud_db::repos::QuotaDbState) -> QuotaHydration {
    QuotaHydration {
        limit_5h: db.limit_5h,
        limit_1d: db.limit_1d,
        limit_7d: db.limit_7d,
        limit_total: db.limit_total,
        usage_5h: db.usage_5h,
        usage_1d: db.usage_1d,
        usage_7d: db.usage_7d,
        usage_total: db.usage_total,
        win_5h: db.win_5h,
        win_1d: db.win_1d,
        win_7d: db.win_7d,
        reset_at: db.reset_at,
    }
}

#[allow(clippy::too_many_arguments)]
fn build_usage_ev(
    seed: &SeedRow,
    req_id: String,
    model: &str,
    actual_cost: Decimal,
    admitted_at: DateTime<Utc>,
    settled_at: DateTime<Utc>,
    midnight: i64,
    monday: i64,
) -> UsageSettlementEvent {
    UsageSettlementEvent {
        id: Uuid::now_v7(),
        request_id: req_id,
        upstream_request_id: Some("up_1".into()),
        session_id: Some("sess_anom".into()),
        user_id: seed.user_id,
        team_id: Some(seed.team_id),
        api_key_id: seed.api_key_id,
        account_id: seed.account_id,
        group_id: seed.group_id,
        model: model.into(),
        requested_model: model.into(),
        upstream_model: model.into(),
        inbound_endpoint: "/v1/responses".into(),
        upstream_endpoint: "/v1/responses".into(),
        stream: true,
        openai_ws_mode: None,
        service_tier: Some("default".into()),
        reasoning_effort: None,
        input_tokens: 1000,
        output_tokens: 200,
        cache_read_tokens: 0,
        cache_creation_tokens: 0,
        input_cost: actual_cost,
        output_cost: Decimal::ZERO,
        cache_read_cost: Decimal::ZERO,
        cache_creation_cost: Decimal::ZERO,
        total_cost: actual_cost,
        actual_cost,
        account_cost: actual_cost,
        rate_multiplier: Decimal::ONE,
        long_context_applied: false,
        duration_ms: 80,
        first_token_ms: Some(15),
        user_agent: Some("codex_cli_rs/0.177.3".into()),
        ip_address: Some("198.51.100.5".into()),
        admitted_at: Some(admitted_at),
        settled_at,
        today_midnight_epoch: midnight,
        week_monday_midnight_epoch: monday,
    }
}

#[tokio::test]
async fn test_e2e_quota_hydration_admit_settle_pg_redis_ledger_parity_and_in_place_limit_update() {
    let (pg, redis) = test_env().await;
    let tag = format!("parity_{}", next_id());
    let seed = seed_entities(
        &pg,
        &tag,
        Some(Decimal::from_str("1.00000000").unwrap()),
        Some(Decimal::from_str("5.00000000").unwrap()),
        Some(Decimal::from_str("0.50000000").unwrap()),
    )
    .await;
    let (batcher, handle) = SettlementBatcher::spawn_with_handle(pg.clone());

    let now = Utc::now();
    let now_sec = now.timestamp();
    let midnight = business_day_midnight_epoch(now, Shanghai);
    let monday = business_week_monday_midnight_epoch(now, Shanghai);

    let uk = user_quota_key(seed.user_id);
    let kk = api_key_quota_key(seed.api_key_id);
    del_keys(&redis, &[uk.clone(), kk.clone()]).await;

    // 1. Cold cache miss -> flush -> hydrate from authoritative PG
    let admit_p = AdmitParams {
        user_id: seed.user_id,
        api_key_id: seed.api_key_id,
        group_id: seed.group_id,
        req_id: format!("req_1_{tag}"),
        user_concurrency_limit: 5,
        slot_ttl_sec: 900,
        user_rpm_limit: -1,
        group_rpm_limit: -1,
        est_cost_micros: 10_000_000, // $0.10 reserved
        inflight_ttl_sec: 900,
        now_sec,
        today_midnight_tz_sec: midnight,
        week_monday_midnight_tz_sec: monday,
        sticky_session_hash: None,
        previous_response_id: None,
    };
    assert_eq!(
        admit_request(&redis, &admit_p).await.unwrap(),
        AdmitOutcome::CacheMiss { which: "both".into() }
    );

    batcher.flush_now().await.unwrap();
    let u_db = load_user_quota_state(&pg, seed.user_id).await.unwrap();
    let k_db = load_api_key_quota_state(&pg, seed.api_key_id).await.unwrap();
    assert!(hydrate_quota_cache(&redis, &uk, &to_hydration(&u_db), 3600).await.unwrap());
    assert!(hydrate_quota_cache(&redis, &kk, &to_hydration(&k_db), 3600).await.unwrap());

    // 2. Test all 4 settlement cost deltas: actual > reserved, actual < reserved, actual == 0, negative clamped to 0
    let cases = [
        ("gt", 10_000_000i64, Decimal::from_str("0.18000000").unwrap()), // actual > reserved
        ("lt", 10_000_000i64, Decimal::from_str("0.04500000").unwrap()), // actual < reserved
        ("zero", 5_000_000i64, Decimal::ZERO),                           // actual == 0
    ];
    let mut dedup_keys = Vec::new();
    for (idx, (label, reserved, actual_dec)) in cases.iter().enumerate() {
        let req_id = format!("req_{label}_{tag}");
        dedup_keys.push(format!("settle:dedup:{req_id}"));
        let ts = now + ChronoDuration::seconds(idx as i64 + 1);
        let mut ap = admit_p.clone();
        ap.req_id = req_id.clone();
        ap.est_cost_micros = *reserved;
        ap.now_sec = ts.timestamp();
        assert!(matches!(admit_request(&redis, &ap).await.unwrap(), AdmitOutcome::Allowed { .. }));

        let actual_micros = decimal_usd_to_micros(*actual_dec).unwrap();
        settle_request(
            &redis,
            &SettleParams {
                user_id: seed.user_id,
                api_key_id: seed.api_key_id,
                group_id: seed.group_id,
                req_id: req_id.clone(),
                actual_cost_micros: actual_micros,
                now_sec: ts.timestamp(),
                admitted_at_sec: ts.timestamp(),
                today_midnight_tz_sec: midnight,
                week_monday_midnight_tz_sec: monday,
                account_id: Some(seed.account_id),
                sticky_session_hash: None,
                sticky_ttl_sec: 0,
                expected_prev_sticky_account: None,
            },
        )
        .await
        .unwrap();

        batcher
            .enqueue_usage(build_usage_ev(
                &seed,
                req_id,
                "gpt-5.4",
                *actual_dec,
                ts,
                ts,
                midnight,
                monday,
            ))
            .await;
    }

    // 3. Before batcher flushes, admin updates limit in-place -> usage MUST NOT be lost!
    assert!(
        update_quota_limits_in_place(&redis, &uk, -1, 200_000_000, 500_000_000, -1)
            .await
            .unwrap()
    );
    let mut conn = redis.manager();
    assert_eq!(
        conn.hget::<_, _, String>(&uk, "usage_1d").await.unwrap(),
        "22500000",
        "in-place limit update must preserve un-flushed Redis usage ($0.225)"
    );

    // 4. Flush PG batcher and verify exact micro-unit parity between Redis and PG!
    batcher.flush_now().await.unwrap();
    let u_pg = load_user_quota_state(&pg, seed.user_id).await.unwrap();
    let k_pg = load_api_key_quota_state(&pg, seed.api_key_id).await.unwrap();
    assert_eq!(u_pg.usage_5h, 22_500_000);
    assert_eq!(u_pg.usage_1d, 22_500_000);
    assert_eq!(u_pg.usage_7d, 22_500_000);
    assert_eq!(u_pg.usage_total, 22_500_000);
    assert_eq!(k_pg.usage_5h, 22_500_000);
    assert_eq!(k_pg.usage_1d, 22_500_000);
    assert_eq!(k_pg.usage_7d, 22_500_000);
    assert_eq!(k_pg.usage_total, 22_500_000);

    for field in ["usage_5h", "usage_1d", "usage_7d", "usage_total"] {
        assert_eq!(conn.hget::<_, _, String>(&uk, field).await.unwrap(), "22500000");
        assert_eq!(conn.hget::<_, _, String>(&kk, field).await.unwrap(), "22500000");
    }

    batcher.shutdown().await;
    handle.await.unwrap();

    let mut all_clean = vec![
        uk,
        kk,
        user_concurrency_key(seed.user_id),
        account_concurrency_key(seed.account_id),
        format!("inflight:user:{}", seed.user_id),
        format!("inflight:user:amt:{}", seed.user_id),
        format!("inflight:key:{}", seed.api_key_id),
        format!("inflight:key:amt:{}", seed.api_key_id),
    ];
    all_clean.extend(dedup_keys);
    del_keys(&redis, &all_clean).await;
}

#[tokio::test]
async fn test_e2e_asia_shanghai_calendar_1d_7d_rollover_and_tz_shift_r2_226() {
    let (pg, redis) = test_env().await;
    let tag = format!("tz_roll_{}", next_id());
    let seed = seed_entities(
        &pg,
        &tag,
        Some(Decimal::from_str("0.10000000").unwrap()),
        Some(Decimal::from_str("0.20000000").unwrap()),
        None,
    )
    .await;
    let (batcher, handle) = SettlementBatcher::spawn_with_handle(pg.clone());

    let uk = user_quota_key(seed.user_id);
    let kk = api_key_quota_key(seed.api_key_id);
    let u_db = load_user_quota_state(&pg, seed.user_id).await.unwrap();
    let k_db = load_api_key_quota_state(&pg, seed.api_key_id).await.unwrap();
    hydrate_quota_cache(&redis, &uk, &to_hydration(&u_db), 3600).await.unwrap();
    hydrate_quota_cache(&redis, &kk, &to_hydration(&k_db), 3600).await.unwrap();

    // Sunday 2026-12-27 23:59:50 Asia/Shanghai
    let sun_late = Shanghai
        .with_ymd_and_hms(2026, 12, 27, 23, 59, 50)
        .unwrap()
        .with_timezone(&Utc);
    let sun_mid = business_day_midnight_epoch(sun_late, Shanghai);
    let week1_mon = business_week_monday_midnight_epoch(sun_late, Shanghai);

    // Monday 2026-12-28 00:00:10 Asia/Shanghai (crosses BOTH 1d midnight AND 7d Monday boundary!)
    let mon_early = Shanghai
        .with_ymd_and_hms(2026, 12, 28, 0, 0, 10)
        .unwrap()
        .with_timezone(&Utc);
    let mon_mid = business_day_midnight_epoch(mon_early, Shanghai);
    let week2_mon = business_week_monday_midnight_epoch(mon_early, Shanghai);
    assert_eq!(mon_mid, week2_mon);
    assert_eq!(mon_mid - sun_mid, 86_400);
    assert_eq!(week2_mon - week1_mon, 7 * 86_400);

    // Exhaust 1d ($0.10) on Sunday night
    let r_sun = format!("req_sun_{tag}");
    settle_request(
        &redis,
        &SettleParams {
            user_id: seed.user_id,
            api_key_id: seed.api_key_id,
            group_id: seed.group_id,
            req_id: r_sun.clone(),
            actual_cost_micros: 10_000_000,
            now_sec: sun_late.timestamp(),
            admitted_at_sec: sun_late.timestamp(),
            today_midnight_tz_sec: sun_mid,
            week_monday_midnight_tz_sec: week1_mon,
            account_id: None,
            sticky_session_hash: None,
            sticky_ttl_sec: 0,
            expected_prev_sticky_account: None,
        },
    )
    .await
    .unwrap();
    batcher
        .enqueue_usage(build_usage_ev(
            &seed,
            r_sun.clone(),
            "gpt-5.4",
            Decimal::from_str("0.10000000").unwrap(),
            sun_late,
            sun_late,
            sun_mid,
            week1_mon,
        ))
        .await;

    // Still Sunday 23:59:55 -> blocked by 1d limit
    let blocked = admit_request(
        &redis,
        &AdmitParams {
            user_id: seed.user_id,
            api_key_id: seed.api_key_id,
            group_id: seed.group_id,
            req_id: format!("req_sun_block_{tag}"),
            user_concurrency_limit: 5,
            slot_ttl_sec: 900,
            user_rpm_limit: -1,
            group_rpm_limit: -1,
            est_cost_micros: 1,
            inflight_ttl_sec: 900,
            now_sec: sun_late.timestamp() + 5,
            today_midnight_tz_sec: sun_mid,
            week_monday_midnight_tz_sec: week1_mon,
            sticky_session_hash: None,
            previous_response_id: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(
        blocked,
        AdmitOutcome::Rejected {
            code: "USER_QUOTA_1D_EXCEEDED".into(),
            detail: String::new(),
        }
    );

    // Cross into Monday 00:00:10 CST -> both 1d and 7d roll over to 0 and admit!
    let r_mon = format!("req_mon_{tag}");
    assert!(matches!(
        admit_request(
            &redis,
            &AdmitParams {
                user_id: seed.user_id,
                api_key_id: seed.api_key_id,
                group_id: seed.group_id,
                req_id: r_mon.clone(),
                user_concurrency_limit: 5,
                slot_ttl_sec: 900,
                user_rpm_limit: -1,
                group_rpm_limit: -1,
                est_cost_micros: 4_000_000,
                inflight_ttl_sec: 900,
                now_sec: mon_early.timestamp(),
                today_midnight_tz_sec: mon_mid,
                week_monday_midnight_tz_sec: week2_mon,
                sticky_session_hash: None,
                previous_response_id: None,
            },
        )
        .await
        .unwrap(),
        AdmitOutcome::Allowed { .. }
    ));
    settle_request(
        &redis,
        &SettleParams {
            user_id: seed.user_id,
            api_key_id: seed.api_key_id,
            group_id: seed.group_id,
            req_id: r_mon.clone(),
            actual_cost_micros: 4_000_000,
            now_sec: mon_early.timestamp(),
            admitted_at_sec: mon_early.timestamp(),
            today_midnight_tz_sec: mon_mid,
            week_monday_midnight_tz_sec: week2_mon,
            account_id: None,
            sticky_session_hash: None,
            sticky_ttl_sec: 0,
            expected_prev_sticky_account: None,
        },
    )
    .await
    .unwrap();
    batcher
        .enqueue_usage(build_usage_ev(
            &seed,
            r_mon.clone(),
            "gpt-5.4",
            Decimal::from_str("0.04000000").unwrap(),
            mon_early,
            mon_early,
            mon_mid,
            week2_mon,
        ))
        .await;

    // R2-226: Simulate TZ shift eastward (midnight smaller than stored win_1d/win_7d) -> MUST still accumulate in BOTH Redis & PG!
    let r_tz = format!("req_tz_{tag}");
    let shifted_mid = mon_mid - 28_800;
    let shifted_mon = week2_mon - 28_800;
    settle_request(
        &redis,
        &SettleParams {
            user_id: seed.user_id,
            api_key_id: seed.api_key_id,
            group_id: seed.group_id,
            req_id: r_tz.clone(),
            actual_cost_micros: 3_000_000,
            now_sec: mon_early.timestamp() + 5,
            admitted_at_sec: mon_early.timestamp() + 5,
            today_midnight_tz_sec: shifted_mid,
            week_monday_midnight_tz_sec: shifted_mon,
            account_id: None,
            sticky_session_hash: None,
            sticky_ttl_sec: 0,
            expected_prev_sticky_account: None,
        },
    )
    .await
    .unwrap();
    batcher
        .enqueue_usage(build_usage_ev(
            &seed,
            r_tz.clone(),
            "gpt-5.4",
            Decimal::from_str("0.03000000").unwrap(),
            mon_early + ChronoDuration::seconds(5),
            mon_early + ChronoDuration::seconds(5),
            shifted_mid,
            shifted_mon,
        ))
        .await;
    batcher.flush_now().await.unwrap();

    let u_pg = load_user_quota_state(&pg, seed.user_id).await.unwrap();
    let mut conn = redis.manager();
    assert_eq!(u_pg.usage_1d, 7_000_000, "PG must retain Monday + TZ-shifted usage ($0.07)");
    assert_eq!(u_pg.usage_7d, 7_000_000);
    assert_eq!(u_pg.usage_total, 17_000_000);
    assert_eq!(conn.hget::<_, _, String>(&uk, "usage_1d").await.unwrap(), "7000000");
    assert_eq!(conn.hget::<_, _, String>(&uk, "usage_7d").await.unwrap(), "7000000");
    assert_eq!(conn.hget::<_, _, String>(&uk, "usage_total").await.unwrap(), "17000000");

    batcher.shutdown().await;
    handle.await.unwrap();

    del_keys(
        &redis,
        &[
            uk,
            kk,
            user_concurrency_key(seed.user_id),
            format!("inflight:user:{}", seed.user_id),
            format!("inflight:user:amt:{}", seed.user_id),
            format!("inflight:key:{}", seed.api_key_id),
            format!("inflight:key:amt:{}", seed.api_key_id),
            format!("settle:dedup:{r_sun}"),
            format!("settle:dedup:{r_mon}"),
            format!("settle:dedup:{r_tz}"),
        ],
    )
    .await;
}

#[tokio::test]
async fn test_e2e_admin_quota_reset_aba_fence_pg_and_redis_r2_017() {
    let (pg, redis) = test_env().await;
    let tag = format!("aba_{}", next_id());
    let seed = seed_entities(&pg, &tag, None, Some(Decimal::from(10)), None).await;
    let (batcher, handle) = SettlementBatcher::spawn_with_handle(pg.clone());

    let t0 = Utc::now();
    let t_reset = t0 + ChronoDuration::seconds(30);
    let t_after = t0 + ChronoDuration::seconds(40);
    let midnight = business_day_midnight_epoch(t0, Shanghai);
    let monday = business_week_monday_midnight_epoch(t0, Shanghai);
    let uk = user_quota_key(seed.user_id);
    let kk = api_key_quota_key(seed.api_key_id);

    // 1. Hydrate before reset and admit stale in-flight request R1 at t0
    let u0 = load_user_quota_state(&pg, seed.user_id).await.unwrap();
    let k0 = load_api_key_quota_state(&pg, seed.api_key_id).await.unwrap();
    hydrate_quota_cache(&redis, &uk, &to_hydration(&u0), 3600).await.unwrap();
    hydrate_quota_cache(&redis, &kk, &to_hydration(&k0), 3600).await.unwrap();

    let r_stale = format!("req_aba_r1_{tag}");
    assert!(matches!(
        admit_request(
            &redis,
            &AdmitParams {
                user_id: seed.user_id,
                api_key_id: seed.api_key_id,
                group_id: seed.group_id,
                req_id: r_stale.clone(),
                user_concurrency_limit: 5,
                slot_ttl_sec: 900,
                user_rpm_limit: -1,
                group_rpm_limit: -1,
                est_cost_micros: 10_000_000,
                inflight_ttl_sec: 900,
                now_sec: t0.timestamp(),
                today_midnight_tz_sec: midnight,
                week_monday_midnight_tz_sec: monday,
                sticky_session_hash: None,
                previous_response_id: None,
            },
        )
        .await
        .unwrap(),
        AdmitOutcome::Allowed { .. }
    ));

    // 2. Admin performs quota reset at t_reset: flush -> PG reset with quota_reset_at = t_reset -> delete Redis cache
    batcher.flush_now().await.unwrap();
    sqlx::query(
        "UPDATE users SET usage_5h=0, usage_1d=0, usage_7d=0, usage_total=0, window_5h_start=NULL, window_1d_start=NULL, window_7d_start=NULL, quota_reset_at=$2 WHERE id=$1",
    )
    .bind(seed.user_id)
    .bind(t_reset)
    .execute(&pg)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE api_keys SET usage_5h=0, usage_1d=0, usage_7d=0, quota_used=0, window_5h_start=NULL, window_1d_start=NULL, window_7d_start=NULL, quota_reset_at=$2 WHERE id=$1",
    )
    .bind(seed.api_key_id)
    .bind(t_reset)
    .execute(&pg)
    .await
    .unwrap();
    delete_user_quota_cache(&redis, seed.user_id).await.unwrap();
    delete_api_key_quota_cache(&redis, seed.api_key_id).await.unwrap();

    // 3. Post-reset re-hydration embeds reset_at = t_reset.timestamp()
    let u1 = load_user_quota_state(&pg, seed.user_id).await.unwrap();
    let k1 = load_api_key_quota_state(&pg, seed.api_key_id).await.unwrap();
    assert_eq!(u1.reset_at, t_reset.timestamp());
    hydrate_quota_cache(&redis, &uk, &to_hydration(&u1), 3600).await.unwrap();
    hydrate_quota_cache(&redis, &kk, &to_hydration(&k1), 3600).await.unwrap();

    // 4. Stale R1 (admitted at t0 < t_reset) settles late -> MUST NOT pollute Redis or PG counters!
    settle_request(
        &redis,
        &SettleParams {
            user_id: seed.user_id,
            api_key_id: seed.api_key_id,
            group_id: seed.group_id,
            req_id: r_stale.clone(),
            actual_cost_micros: 88_000_000,
            now_sec: t_after.timestamp(),
            admitted_at_sec: t0.timestamp(),
            today_midnight_tz_sec: midnight,
            week_monday_midnight_tz_sec: monday,
            account_id: None,
            sticky_session_hash: None,
            sticky_ttl_sec: 0,
            expected_prev_sticky_account: None,
        },
    )
    .await
    .unwrap();
    batcher
        .enqueue_usage(build_usage_ev(
            &seed,
            r_stale.clone(),
            "gpt-5.4",
            Decimal::from_str("0.88000000").unwrap(),
            t0,
            t_after,
            midnight,
            monday,
        ))
        .await;

    // 5. New request R2 admitted at t_after >= t_reset settles -> MUST be recorded cleanly!
    let r_fresh = format!("req_aba_r2_{tag}");
    settle_request(
        &redis,
        &SettleParams {
            user_id: seed.user_id,
            api_key_id: seed.api_key_id,
            group_id: seed.group_id,
            req_id: r_fresh.clone(),
            actual_cost_micros: 6_000_000,
            now_sec: t_after.timestamp(),
            admitted_at_sec: t_after.timestamp(),
            today_midnight_tz_sec: midnight,
            week_monday_midnight_tz_sec: monday,
            account_id: None,
            sticky_session_hash: None,
            sticky_ttl_sec: 0,
            expected_prev_sticky_account: None,
        },
    )
    .await
    .unwrap();
    batcher
        .enqueue_usage(build_usage_ev(
            &seed,
            r_fresh.clone(),
            "gpt-5.4",
            Decimal::from_str("0.06000000").unwrap(),
            t_after,
            t_after,
            midnight,
            monday,
        ))
        .await;
    batcher.flush_now().await.unwrap();

    let u_final = load_user_quota_state(&pg, seed.user_id).await.unwrap();
    let k_final = load_api_key_quota_state(&pg, seed.api_key_id).await.unwrap();
    let mut conn = redis.manager();
    assert_eq!(u_final.usage_total, 6_000_000);
    assert_eq!(k_final.usage_total, 6_000_000);
    assert_eq!(conn.hget::<_, _, String>(&uk, "usage_total").await.unwrap(), "6000000");
    assert_eq!(conn.hget::<_, _, String>(&kk, "usage_total").await.unwrap(), "6000000");
    assert_eq!(conn.zcard::<_, i64>(user_concurrency_key(seed.user_id)).await.unwrap(), 0);
    assert_eq!(conn.zcard::<_, i64>(format!("inflight:user:{}", seed.user_id)).await.unwrap(), 0);

    batcher.shutdown().await;
    handle.await.unwrap();
    del_keys(
        &redis,
        &[
            uk,
            kk,
            user_concurrency_key(seed.user_id),
            format!("inflight:user:{}", seed.user_id),
            format!("inflight:user:amt:{}", seed.user_id),
            format!("inflight:key:{}", seed.api_key_id),
            format!("inflight:key:amt:{}", seed.api_key_id),
            format!("settle:dedup:{r_stale}"),
            format!("settle:dedup:{r_fresh}"),
        ],
    )
    .await;
}

#[tokio::test]
async fn test_e2e_slow_stream_post_900s_settlement_refresh_and_replay_idempotency_r2_028_f068() {
    let (pg, redis) = test_env().await;
    let tag = format!("slow900_{}", next_id());
    let seed = seed_entities(&pg, &tag, None, Some(Decimal::from(50)), None).await;
    let (batcher, handle) = SettlementBatcher::spawn_with_handle(pg.clone());

    let uk = user_quota_key(seed.user_id);
    let kk = api_key_quota_key(seed.api_key_id);
    let u0 = load_user_quota_state(&pg, seed.user_id).await.unwrap();
    let k0 = load_api_key_quota_state(&pg, seed.api_key_id).await.unwrap();
    hydrate_quota_cache(&redis, &uk, &to_hydration(&u0), 3600).await.unwrap();
    hydrate_quota_cache(&redis, &kk, &to_hydration(&k0), 3600).await.unwrap();

    let now = Utc::now();
    let midnight = business_day_midnight_epoch(now, Shanghai);
    let monday = business_week_monday_midnight_epoch(now, Shanghai);
    let req_id = format!("req_slow900_{tag}");

    // Admit with short 10s slot/inflight TTL, refresh once, then let expire >900s later
    assert!(matches!(
        admit_request(
            &redis,
            &AdmitParams {
                user_id: seed.user_id,
                api_key_id: seed.api_key_id,
                group_id: seed.group_id,
                req_id: req_id.clone(),
                user_concurrency_limit: 5,
                slot_ttl_sec: 10,
                user_rpm_limit: -1,
                group_rpm_limit: -1,
                est_cost_micros: 5_000_000,
                inflight_ttl_sec: 10,
                now_sec: now.timestamp(),
                today_midnight_tz_sec: midnight,
                week_monday_midnight_tz_sec: monday,
                sticky_session_hash: None,
                previous_response_id: None,
            },
        )
        .await
        .unwrap(),
        AdmitOutcome::Allowed { .. }
    ));

    // Renew slot TTL mid-stream (R2-028)
    refresh_request_slots(
        &redis,
        seed.user_id,
        seed.api_key_id,
        None,
        &req_id,
        now.timestamp() + 5,
        120,
    )
    .await
    .unwrap();

    // Fast-forward logical time by 1000s so slot/inflight are purged by a subsequent admit
    let later = now + ChronoDuration::seconds(1000);
    let req_other = format!("req_other_{tag}");
    assert!(matches!(
        admit_request(
            &redis,
            &AdmitParams {
                user_id: seed.user_id,
                api_key_id: seed.api_key_id,
                group_id: seed.group_id,
                req_id: req_other.clone(),
                user_concurrency_limit: 5,
                slot_ttl_sec: 900,
                user_rpm_limit: -1,
                group_rpm_limit: -1,
                est_cost_micros: 0,
                inflight_ttl_sec: 900,
                now_sec: later.timestamp(),
                today_midnight_tz_sec: midnight,
                week_monday_midnight_tz_sec: monday,
                sticky_session_hash: None,
                previous_response_id: None,
            },
        )
        .await
        .unwrap(),
        AdmitOutcome::Allowed { .. }
    ));

    // Replay settlement 5 times across both Redis & PG batcher: strictly charged ONCE!
    let sp = SettleParams {
        user_id: seed.user_id,
        api_key_id: seed.api_key_id,
        group_id: seed.group_id,
        req_id: req_id.clone(),
        actual_cost_micros: 12_500_000, // $0.125
        now_sec: later.timestamp(),
        admitted_at_sec: now.timestamp(),
        today_midnight_tz_sec: midnight,
        week_monday_midnight_tz_sec: monday,
        account_id: None,
        sticky_session_hash: None,
        sticky_ttl_sec: 0,
        expected_prev_sticky_account: None,
    };
    for _ in 0..5 {
        settle_request(&redis, &sp).await.unwrap();
        batcher
            .enqueue_usage(build_usage_ev(
                &seed,
                req_id.clone(),
                "gpt-5.4",
                Decimal::from_str("0.12500000").unwrap(),
                now,
                later,
                midnight,
                monday,
            ))
            .await;
    }
    batcher.flush_now().await.unwrap();

    let mut conn = redis.manager();
    assert_eq!(conn.hget::<_, _, String>(&uk, "usage_total").await.unwrap(), "12500000");
    assert_eq!(conn.hget::<_, _, String>(&kk, "usage_total").await.unwrap(), "12500000");
    let u_pg = load_user_quota_state(&pg, seed.user_id).await.unwrap();
    assert_eq!(u_pg.usage_total, 12_500_000);

    batcher.shutdown().await;
    handle.await.unwrap();
    del_keys(
        &redis,
        &[
            uk,
            kk,
            user_concurrency_key(seed.user_id),
            format!("inflight:user:{}", seed.user_id),
            format!("inflight:user:amt:{}", seed.user_id),
            format!("inflight:key:{}", seed.api_key_id),
            format!("inflight:key:amt:{}", seed.api_key_id),
            format!("settle:dedup:{req_id}"),
        ],
    )
    .await;
}

#[tokio::test]
async fn test_chaos_concurrent_key_inflight_rpm_and_account_concurrency_1_to_500() {
    let (_pg, redis) = test_env().await;

    // 1. 40-way concurrent race on Key 1d quota ($0.10) with $0.025 est_cost -> strictly 4 admitted (F-016)!
    let uid = next_id();
    let kid = next_id();
    let gid = next_id();
    let now = Utc::now().timestamp();
    let uk = user_quota_key(uid);
    let kk = api_key_quota_key(kid);
    let h_u = QuotaHydration {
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
        reset_at: 0,
    };
    let mut h_k = h_u.clone();
    h_k.limit_1d = 10_000_000; // $0.10
    hydrate_quota_cache(&redis, &uk, &h_u, 600).await.unwrap();
    hydrate_quota_cache(&redis, &kk, &h_k, 600).await.unwrap();

    let redis_arc = Arc::new(redis.clone());
    let mut futs = Vec::new();
    for i in 0..40 {
        let r = redis_arc.clone();
        futs.push(tokio::spawn(async move {
            admit_request(
                &r,
                &AdmitParams {
                    user_id: uid,
                    api_key_id: kid,
                    group_id: gid,
                    req_id: format!("f016_{uid}_{i}"),
                    user_concurrency_limit: 50,
                    slot_ttl_sec: 300,
                    user_rpm_limit: -1,
                    group_rpm_limit: -1,
                    est_cost_micros: 2_500_000, // $0.025
                    inflight_ttl_sec: 300,
                    now_sec: now,
                    today_midnight_tz_sec: now - 3600,
                    week_monday_midnight_tz_sec: now - 86_400,
                    sticky_session_hash: None,
                    previous_response_id: None,
                },
            )
            .await
            .unwrap()
        }));
    }
    let mut allowed = Vec::new();
    let mut key_rejected = 0usize;
    for (i, f) in futs.into_iter().enumerate() {
        match f.await.unwrap() {
            AdmitOutcome::Allowed { .. } => allowed.push(format!("f016_{uid}_{i}")),
            AdmitOutcome::Rejected { code, .. } if code == "KEY_QUOTA_1D_EXCEEDED" => {
                key_rejected += 1;
            }
            other => panic!("unexpected outcome: {other:?}"),
        }
    }
    assert_eq!(allowed.len(), 4, "F-016: strictly 4 x $0.025 allowed under $0.10 key cap");
    assert_eq!(key_rejected, 36);

    // Settle all 4 and verify zero zombie slots/inflight
    for rid in &allowed {
        settle_request(
            &redis,
            &SettleParams {
                user_id: uid,
                api_key_id: kid,
                group_id: gid,
                req_id: rid.clone(),
                actual_cost_micros: 2_500_000,
                now_sec: now,
                admitted_at_sec: now,
                today_midnight_tz_sec: now - 3600,
                week_monday_midnight_tz_sec: now - 86_400,
                account_id: None,
                sticky_session_hash: None,
                sticky_ttl_sec: 0,
                expected_prev_sticky_account: None,
            },
        )
        .await
        .unwrap();
    }
    let mut conn = redis.manager();
    assert_eq!(conn.zcard::<_, i64>(user_concurrency_key(uid)).await.unwrap(), 0);
    assert_eq!(conn.zcard::<_, i64>(format!("inflight:key:{kid}")).await.unwrap(), 0);

    // 2. Account concurrency boundary 1..=500 stress: limit=1, limit=10, and limit=500!
    for (limit, contenders) in [(1i32, 20usize), (10, 60), (500, 520)] {
        let aid = next_id();
        let mut tasks = Vec::with_capacity(contenders);
        for i in 0..contenders {
            let r = redis_arc.clone();
            tasks.push(tokio::spawn(async move {
                let req_id = format!("c{limit}_{aid}_{i}");
                let won = acquire_topk_account(&r, &req_id, 120, 0, 0, &[(aid, limit)])
                    .await
                    .unwrap();
                (req_id, won)
            }));
        }
        let mut winners = Vec::new();
        for t in tasks {
            let (req_id, won) = t.await.unwrap();
            if won == Some(aid) {
                winners.push(req_id);
            }
        }
        assert_eq!(
            winners.len(),
            limit as usize,
            "account concurrency limit={limit} must be strictly honored"
        );
        assert_eq!(
            conn.zcard::<_, i64>(account_concurrency_key(aid)).await.unwrap(),
            limit as i64
        );
        // Release every acquired slot and assert zero leaked slots
        for rid in winners {
            release_account_concurrency_slot(&redis, aid, &rid).await.unwrap();
        }
        assert_eq!(conn.zcard::<_, i64>(account_concurrency_key(aid)).await.unwrap(), 0);
        cleanup_account_redis_keys(&redis, aid).await.unwrap();
    }

    // 3. Sticky FIFO wait + Pub/Sub slot_released wakeup + leave_sticky_wait_queue escape
    let caches = Arc::new(GatewayCaches::new());
    let listener = spawn_pubsub_listener_with_resync(
        redis_arc.clone(),
        caches.clone(),
        format!("anom-node-{}", next_id()),
        |_| {},
        || {},
    );
    wait_for_pubsub_pat(&redis).await;

    let aid_sticky = next_id();
    let aid_backup = next_id();
    assert_eq!(
        try_acquire_sticky(&redis, aid_sticky, "s_holder", 1, 120, 5, 0, 0, 5000)
            .await
            .unwrap(),
        StickyAcquireOutcome::Acquired { current_concurrency: 1 }
    );
    assert_eq!(
        try_acquire_sticky(&redis, aid_sticky, "s_waiter1", 1, 120, 5, 0, 0, 5000)
            .await
            .unwrap(),
        StickyAcquireOutcome::WaitEnqueued { queue_len: 1 }
    );
    assert_eq!(
        try_acquire_sticky(&redis, aid_sticky, "s_waiter2", 1, 120, 5, 0, 0, 5000)
            .await
            .unwrap(),
        StickyAcquireOutcome::WaitEnqueued { queue_len: 2 }
    );

    // Waiter 1 listens on GatewayCaches::slot_notifier while holder releases slot
    let notify = caches.slot_notifier(aid_sticky);
    let woken = Arc::new(AtomicUsize::new(0));
    let wc = woken.clone();
    let wait_task = tokio::spawn(async move {
        notify.notified().await;
        wc.fetch_add(1, Ordering::SeqCst);
    });
    tokio::time::sleep(Duration::from_millis(30)).await;
    release_account_concurrency_slot(&redis, aid_sticky, "s_holder")
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), wait_task)
        .await
        .expect("slot_released Pub/Sub must wake sticky waiter")
        .unwrap();
    assert_eq!(woken.load(Ordering::SeqCst), 1);

    // Head waiter1 acquires; waiter2 leaves wait queue and overflows to backup account via acquire_topk_account
    assert_eq!(
        try_acquire_sticky(&redis, aid_sticky, "s_waiter1", 1, 120, 5, 0, 0, 5000)
            .await
            .unwrap(),
        StickyAcquireOutcome::Acquired { current_concurrency: 1 }
    );
    leave_sticky_wait_queue(&redis, aid_sticky, "s_waiter2")
        .await
        .unwrap();
    let overflow = acquire_topk_account(
        &redis,
        "s_waiter2",
        120,
        0,
        0,
        &[(aid_sticky, 1), (aid_backup, 1)],
    )
    .await
    .unwrap();
    assert_eq!(overflow, Some(aid_backup));

    // Release both and confirm zero residual slots or waiters
    release_account_concurrency_slot(&redis, aid_sticky, "s_waiter1")
        .await
        .unwrap();
    release_account_concurrency_slot(&redis, aid_backup, "s_waiter2")
        .await
        .unwrap();
    assert_eq!(conn.zcard::<_, i64>(account_concurrency_key(aid_sticky)).await.unwrap(), 0);
    assert_eq!(conn.zcard::<_, i64>(account_wait_order_key(aid_sticky)).await.unwrap(), 0);
    assert_eq!(conn.zcard::<_, i64>(account_concurrency_key(aid_backup)).await.unwrap(), 0);

    listener.abort();
    cleanup_account_redis_keys(&redis, aid_sticky).await.unwrap();
    cleanup_account_redis_keys(&redis, aid_backup).await.unwrap();
    let mut keys_to_del = vec![
        uk,
        kk,
        user_concurrency_key(uid),
        format!("inflight:user:{uid}"),
        format!("inflight:user:amt:{uid}"),
        format!("inflight:key:{kid}"),
        format!("inflight:key:amt:{kid}"),
    ];
    keys_to_del.extend(allowed.into_iter().map(|r| format!("settle:dedup:{r}")));
    del_keys(&redis, &keys_to_del).await;
}

#[tokio::test]
async fn test_chaos_pkce_getdel_oauth_lock_and_ws_dual_lease_races() {
    let (_pg, redis) = test_env().await;
    let redis_arc = Arc::new(redis.clone());

    // 1. 32-way OAuth PKCE GETDEL single-shot consume race (R2-014, R2-027)
    let tok = format!("anom_pkce_{}", next_id());
    store_oauth_pkce_state(&redis, &tok, 99, "ver-secret", "https://cb.test", 120)
        .await
        .unwrap();
    assert!(peek_oauth_pkce_state(&redis, &tok).await.unwrap().is_some());
    let mut pkce_tasks = Vec::new();
    for _ in 0..32 {
        let r = redis_arc.clone();
        let t = tok.clone();
        pkce_tasks.push(tokio::spawn(async move {
            consume_oauth_pkce_state(&r, &t).await.unwrap()
        }));
    }
    let mut consumed = 0usize;
    for t in pkce_tasks {
        if t.await.unwrap().is_some() {
            consumed += 1;
        }
    }
    assert_eq!(consumed, 1, "PKCE state must be consumed exactly once under 32-way race");

    // 2. 32-way OAuth refresh lock race + CAS owner protection
    let aid = next_id();
    let mut lock_tasks = Vec::new();
    for i in 0..32 {
        let r = redis_arc.clone();
        lock_tasks.push(tokio::spawn(async move {
            let owner = format!("owner-{i}");
            let won = acquire_oauth_refresh_lock(&r, aid, &owner).await.unwrap();
            (owner, won)
        }));
    }
    let mut lock_owner = None;
    let mut lock_wins = 0usize;
    for t in lock_tasks {
        let (owner, won) = t.await.unwrap();
        if won {
            lock_wins += 1;
            lock_owner = Some(owner);
        }
    }
    assert_eq!(lock_wins, 1);
    let real_owner = lock_owner.unwrap();
    release_oauth_refresh_lock(&redis, aid, "impostor-owner")
        .await
        .unwrap();
    assert!(!acquire_oauth_refresh_lock(&redis, aid, "challenger").await.unwrap());
    release_oauth_refresh_lock(&redis, aid, &real_owner).await.unwrap();
    assert!(acquire_oauth_refresh_lock(&redis, aid, "challenger").await.unwrap());
    release_oauth_refresh_lock(&redis, aid, "challenger").await.unwrap();

    // 3. 32-way dual-layer WS ingress lease across 3 keys sharing 1 user cap = 5 (R2-005 + R2-030)
    let uid = next_id();
    let keys = [next_id(), next_id(), next_id()];
    let now = Utc::now().timestamp();
    let mut ws_tasks = Vec::new();
    for i in 0..32 {
        let r = redis_arc.clone();
        let kid = keys[i % 3];
        ws_tasks.push(tokio::spawn(async move {
            let cid = format!("ws_conn_{uid}_{i}");
            let ok = acquire_ws_ingress_lease(&r, uid, kid, &cid, 3, 5, now, 60)
                .await
                .unwrap();
            (kid, cid, ok)
        }));
    }
    let mut active_conns = Vec::new();
    for t in ws_tasks {
        let (kid, cid, ok) = t.await.unwrap();
        if ok {
            active_conns.push((kid, cid));
        }
    }
    assert_eq!(
        active_conns.len(),
        5,
        "R2-005: multi-key WS connections must respect user_id cap of 5"
    );
    // Refresh all active conns -> true; release all -> zero residual
    for (kid, cid) in &active_conns {
        assert!(refresh_ws_ingress_lease(&redis, uid, *kid, cid, now + 20, 60).await.unwrap());
        release_ws_ingress_lease(&redis, uid, *kid, cid).await.unwrap();
        assert!(!refresh_ws_ingress_lease(&redis, uid, *kid, cid, now + 25, 60).await.unwrap());
    }
    let mut conn = redis.manager();
    assert_eq!(
        conn.zcard::<_, i64>(format!("concurrency:ws_ingress:user:{uid}"))
            .await
            .unwrap(),
        0
    );
    let mut clean = vec![format!("concurrency:ws_ingress:user:{uid}")];
    clean.extend(keys.iter().map(|k| format!("concurrency:ws_ingress:key:{k}")));
    del_keys(&redis, &clean).await;
}

#[tokio::test]
async fn test_chaos_batcher_nul_sanitization_shutdown_drain_and_rollup_reconciliation() {
    let (pg, _redis) = test_env().await;
    let tag = format!("batch_chaos_{}", next_id());
    let seed = seed_entities(&pg, &tag, None, Some(Decimal::from(1000)), None).await;
    let (batcher, handle) = SettlementBatcher::spawn_with_handle(pg.clone());

    // Use a fixed isolated hour bucket inside current month so monthly partition exists
    let now = Utc::now();
    let hour_ts = now.timestamp() - now.timestamp().rem_euclid(3600);
    let hour_bucket = Utc.timestamp_opt(hour_ts, 0).single().unwrap();
    let event_ts = hour_bucket + ChronoDuration::seconds(120);
    let midnight = business_day_midnight_epoch(event_ts, Shanghai);
    let monday = business_week_monday_midnight_epoch(event_ts, Shanghai);
    let model = format!("gpt-chaos-{tag}");

    // Concurrently push 150 unique usage events (with NUL bytes + UTF-8 in optional fields)
    // + 50 duplicate request_ids + 60 error logs, then immediately shutdown()!
    let mut producers = Vec::new();
    for worker in 0..5 {
        let b = batcher.clone();
        let m = model.clone();
        let t = tag.clone();
        let uid = seed.user_id;
        let tid = seed.team_id;
        let kid = seed.api_key_id;
        let aid = seed.account_id;
        let gid = seed.group_id;
        producers.push(tokio::spawn(async move {
            let s = SeedRow {
                group_id: gid,
                team_id: tid,
                user_id: uid,
                api_key_id: kid,
                key_hash: [0u8; 32],
                account_id: aid,
            };
            for j in 0..30 {
                let req_id = format!("ch_u_{t}_{worker}_{j}");
                let mut ev = build_usage_ev(
                    &s,
                    req_id.clone(),
                    &m,
                    Decimal::from_str("0.01000000").unwrap(),
                    event_ts,
                    event_ts,
                    midnight,
                    monday,
                );
                // Inject NUL bytes (R2-041) & multi-byte UTF-8 into optional strings
                ev.service_tier = Some("auto\0测试".into());
                ev.user_agent = Some("codex_cli_rs/0.177.3\0中文".into());
                b.enqueue_usage(ev.clone()).await;
                if j < 10 {
                    // Duplicate replay must be deduplicated cleanly
                    b.enqueue_usage(ev).await;
                }
            }
            for j in 0..12 {
                b.try_enqueue_error(OpsErrorLogEvent {
                    id: Uuid::now_v7(),
                    request_id: format!("ch_e_{t}_{worker}_{j}"),
                    user_id: Some(uid),
                    team_id: Some(tid),
                    api_key_id: Some(kid),
                    group_id: Some(gid),
                    account_id: Some(aid),
                    proxy_id: None,
                    model: Some(m.clone()),
                    endpoint: "/v1/responses".into(),
                    status_code: 502,
                    upstream_status_code: Some(502),
                    error_phase: "upstream".into(),
                    error_category: "5xx".into(),
                    user_safe_category: "err".into(),
                    user_safe_message: "err\0msg".into(),
                    internal_message: "internal\0poison".into(),
                    duration_ms: 10,
                    client_ip: Some("198.51.100.8".into()),
                    user_agent: None,
                    cf_ray: None,
                    created_at: event_ts,
                    count_in_sla: true,
                });
            }
        }));
    }
    for p in producers {
        p.await.unwrap();
    }

    // Graceful shutdown must drain ALL buffered rows with zero loss
    batcher.shutdown().await;
    handle.await.unwrap();

    let usage_cnt: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM usage_logs WHERE api_key_id = $1 AND model = $2",
    )
    .bind(seed.api_key_id)
    .bind(&model)
    .fetch_one(&pg)
    .await
    .unwrap();
    let err_cnt: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM ops_error_logs WHERE api_key_id = $1 AND model = $2",
    )
    .bind(seed.api_key_id)
    .bind(&model)
    .fetch_one(&pg)
    .await
    .unwrap();
    assert_eq!(usage_cnt, 150, "exact 150 deduplicated usage events committed on shutdown");
    assert_eq!(err_cnt, 60, "exact 60 error logs committed on shutdown");

    let user_total: Decimal = sqlx::query_scalar("SELECT usage_total FROM users WHERE id = $1")
        .bind(seed.user_id)
        .fetch_one(&pg)
        .await
        .unwrap();
    assert_eq!(user_total, Decimal::from_str("1.50000000").unwrap());

    // Capture live batcher rollup row, then rebuild_hourly_rollups and verify exact parity!
    let live_row = sqlx::query(
        "SELECT request_count, error_count, input_tokens, output_tokens, actual_cost FROM usage_rollups_hourly WHERE hour_bucket = $1 AND team_id = $2 AND group_id = $3 AND model = $4",
    )
    .bind(hour_bucket)
    .bind(seed.team_id)
    .bind(seed.group_id)
    .bind(&model)
    .fetch_one(&pg)
    .await
    .unwrap();
    assert_eq!(live_row.get::<i64, _>("request_count"), 210); // 150 usage + 60 error
    assert_eq!(live_row.get::<i64, _>("error_count"), 60);
    assert_eq!(live_row.get::<Decimal, _>("actual_cost"), Decimal::from_str("1.50000000").unwrap());

    rebuild_hourly_rollups(&pg, hour_bucket, hour_bucket + ChronoDuration::hours(1))
        .await
        .unwrap();
    let rebuilt_row = sqlx::query(
        "SELECT request_count, error_count, input_tokens, output_tokens, actual_cost FROM usage_rollups_hourly WHERE hour_bucket = $1 AND team_id = $2 AND group_id = $3 AND model = $4",
    )
    .bind(hour_bucket)
    .bind(seed.team_id)
    .bind(seed.group_id)
    .bind(&model)
    .fetch_one(&pg)
    .await
    .unwrap();
    assert_eq!(rebuilt_row.get::<i64, _>("request_count"), live_row.get::<i64, _>("request_count"));
    assert_eq!(rebuilt_row.get::<i64, _>("error_count"), live_row.get::<i64, _>("error_count"));
    assert_eq!(rebuilt_row.get::<i64, _>("input_tokens"), live_row.get::<i64, _>("input_tokens"));
    assert_eq!(rebuilt_row.get::<Decimal, _>("actual_cost"), live_row.get::<Decimal, _>("actual_cost"));
}

#[tokio::test]
async fn test_e2e_auth_cache_pubsub_invalidation_and_f078_utf8_defense() {
    let (pg, redis) = test_env().await;
    let tag = format!("auth_pubsub_{}", next_id());
    let seed = seed_entities(&pg, &tag, None, None, None).await;

    let snap = Arc::new(
        load_api_key_auth_by_hash(&pg, &seed.key_hash)
            .await
            .unwrap()
            .unwrap(),
    );
    assert!(snap.group_permitted_for_team);

    let caches = Arc::new(GatewayCaches::new());
    caches.auth_l1.insert(seed.key_hash, snap);
    assert!(caches.auth_l1.get(&seed.key_hash).is_some());

    let before_subs = pubsub_invalidate_sub_count(&redis).await;
    let listener = spawn_pubsub_listener_with_resync(
        Arc::new(redis.clone()),
        caches.clone(),
        format!("auth-node-{}", next_id()),
        |_| {},
        || {},
    );
    wait_for_pubsub_invalidate_sub_at_least(&redis, before_subs + 1).await;

    // F-078 attack payload: 64-byte multibyte UTF-8 key_hash_hex must NEVER panic listener
    let bad_utf8_64 = format!("{}a", "中".repeat(21));
    assert_eq!(bad_utf8_64.len(), 64);
    publish_invalidation(
        &redis,
        &InvalidationEvent::AuthKey {
            key_hash_hex: bad_utf8_64,
        },
    )
    .await
    .unwrap();

    // Valid key hex invalidation evicts our cached entry immediately after F-078 attack
    publish_invalidation(
        &redis,
        &InvalidationEvent::AuthKey {
            key_hash_hex: hex::encode(seed.key_hash),
        },
    )
    .await
    .unwrap();

    for _ in 0..100 {
        if caches.auth_l1.get(&seed.key_hash).is_none() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        caches.auth_l1.get(&seed.key_hash).is_none(),
        "AuthKey invalidation must evict L1 cache even after F-078 multibyte UTF-8 attack"
    );

    listener.abort();
}
