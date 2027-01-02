//! Behavior contract, multi-endpoint security matrix, RFC 1929 SOCKS5 proxy failover,
//! and real PostgreSQL 19 partition-pruning integration tests.

use apicloud_core::config::{BootstrapConfig, EmailVerificationMode, RuntimeSettings};
use apicloud_core::crypto::{encrypt_secret, hash_api_key};
use apicloud_core::domain::ModelAllowlist;
use apicloud_db::partitions::ensure_partitions;
use apicloud_redis::lua::sticky_session_key;
use apicloud_server::routes::admin_routes::validate_runtime_settings;
use apicloud_server::state::{AppState, TestUpstreamOverrides};
use apicloud_server::{bootstrap_initial_admin_and_group, build_router, init_app_state};
use axum::Router;
use axum::extract::ws::{Message as AxumWsMsg, WebSocketUpgrade};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::routing::{any, get, post};
use chrono::Utc;
use futures_util::StreamExt;
use serde_json::{Value, json};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;
use wreq::ws::message::{CloseCode, Message as WreqWsMsg};

static CONTRACT_TEST_MUTEX: Mutex<()> = Mutex::const_new(());
const CODEX_UA: &str = "codex_cli_rs/0.177.3 (macOS; arm64) (codex-tui; 0.177.3)";
const ADMIN_EMAIL: &str = "admin@test.local";
const ADMIN_PASSWORD: &str = "AdminPassword123!";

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

fn test_bootstrap_config(static_dir: String) -> BootstrapConfig {
    let test_db_url = std::env::var("TEST_DATABASE_URL")
        .expect("TEST_DATABASE_URL must be explicitly set for contract_and_matrix_tests");
    let test_redis_url = std::env::var("TEST_REDIS_URL")
        .expect("TEST_REDIS_URL must be explicitly set for contract_and_matrix_tests");
    assert_safe_test_targets(&test_db_url, &test_redis_url);

    BootstrapConfig {
        server_host: "127.0.0.1".into(),
        server_port: 0,
        database_url: test_db_url,
        database_max_connections: 16,
        redis_url: test_redis_url,
        jwt_secret: "contract-jwt-secret-0123456789abcdef0123456789ab".into(),
        jwt_expire_hours: 24,
        encryption_key: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".into(),
        admin_email: ADMIN_EMAIL.into(),
        admin_password: ADMIN_PASSWORD.into(),
        api_key_prefix: "sk-".into(),
        timezone: chrono_tz::Asia::Shanghai,
        static_dir,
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

struct ContractEnv {
    state: AppState,
    base_url: String,
    ws_url: String,
    _static_dir: Option<PathBuf>,
    _srv_handle: tokio::task::JoinHandle<()>,
}

impl ContractEnv {
    async fn setup(overrides: TestUpstreamOverrides, with_static: bool) -> Self {
        let static_dir_path = if with_static {
            let dir = std::env::temp_dir().join(format!(
                "apicloud-contract-static-{}",
                uuid::Uuid::new_v4()
            ));
            let assets = dir.join("assets");
            std::fs::create_dir_all(&assets).unwrap();
            std::fs::write(dir.join("index.html"), "<!doctype html><html><body>ok</body></html>")
                .unwrap();
            std::fs::write(assets.join("app.abcdef12.js"), "console.log('ok');").unwrap();
            Some(dir)
        } else {
            None
        };
        let static_str = static_dir_path
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| "/nonexistent-static".into());

        let cfg = Arc::new(test_bootstrap_config(static_str));
        let state = init_app_state(cfg.clone(), Arc::new(|_| {}), false)
            .await
            .expect("init_app_state failed")
            .with_test_upstream_overrides(overrides);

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
            base_url: format!("http://{addr}"),
            ws_url: format!("ws://{addr}/v1/responses"),
            _static_dir: static_dir_path,
            _srv_handle: handle,
        }
    }

    async fn admin_login(&self, client: &wreq::Client) -> String {
        let resp = client
            .post(format!("{}/api/v1/auth/login", self.base_url))
            .json(&json!({"email": ADMIN_EMAIL, "password": ADMIN_PASSWORD}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body: Value = resp.json().await.unwrap();
        body["token"].as_str().unwrap().to_string()
    }

    async fn create_team_user_key(&self, group_id: i64, email: &str, raw_key: &str) -> (i64, i64, i64) {
        let tid: i64 = sqlx::query_scalar(
            "INSERT INTO teams (name, slug, status, join_policy, default_quota_7d, default_concurrency, default_group_id) VALUES ($1, $2, 'active', 'open', 100.0, 10, $3) RETURNING id",
        )
        .bind(format!("Team-{email}"))
        .bind(format!("team-{}", uuid::Uuid::new_v4().simple()))
        .bind(group_id)
        .fetch_one(&self.state.db)
        .await
        .unwrap();
        sqlx::query("INSERT INTO team_groups (team_id, group_id) VALUES ($1, $2)")
            .bind(tid)
            .bind(group_id)
            .execute(&self.state.db)
            .await
            .unwrap();
        let pw_hash = apicloud_server::auth::hash_password("MemberPass123!").unwrap();
        let uid: i64 = sqlx::query_scalar(
            "INSERT INTO users (email, username, password_hash, role, status, quota_limit_7d, concurrency_limit) VALUES ($1, $2, $3, 'member', 'active', 100.0, 10) RETURNING id",
        )
        .bind(email)
        .bind(email.split('@').next().unwrap_or("member"))
        .bind(pw_hash)
        .fetch_one(&self.state.db)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO team_members (team_id, user_id, team_role, join_status) VALUES ($1, $2, 'member', 'active')",
        )
        .bind(tid)
        .bind(uid)
        .execute(&self.state.db)
        .await
        .unwrap();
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
        let kid: i64 = sqlx::query_scalar(
            "INSERT INTO api_keys (user_id, group_id, key_hash, key_prefix, key_last4, name, status) VALUES ($1, $2, $3, $4, $5, 'contract-key', 'active') RETURNING id",
        )
        .bind(uid)
        .bind(group_id)
        .bind(&key_hash[..])
        .bind(prefix)
        .bind(last4)
        .fetch_one(&self.state.db)
        .await
        .unwrap();
        (tid, uid, kid)
    }

    async fn shutdown(self) {
        self.state.shutdown_token.cancel();
        self.state.bg_tasks.close();
        let _ = tokio::time::timeout(Duration::from_secs(5), self.state.bg_tasks.wait()).await;
        self.state.batcher.shutdown().await;
        self._srv_handle.abort();
        if let Some(dir) = self._static_dir {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

fn plain_http_client() -> wreq::Client {
    wreq::Client::builder()
        .no_proxy()
        .build()
        .expect("build loopback wreq client")
}

// =============================================================================
// Test 1: SplitMix64 300-round fuzz equivalence between sanitize_clamped & validate_runtime_settings
// =============================================================================
struct SplitMix64(u64);

impl SplitMix64 {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn next_f64_dirty(&mut self) -> f64 {
        match self.next_u64() % 10 {
            0 => f64::NAN,
            1 => f64::INFINITY,
            2 => f64::NEG_INFINITY,
            3 => -1.0e9,
            4 => 1.0e9,
            5 => -0.001,
            6 => 0.0,
            7 => 1.0,
            8 => 100.5,
            _ => (self.next_u64() % 2000) as f64 / 10.0 - 50.0,
        }
    }

    fn next_u64_dirty(&mut self) -> u64 {
        match self.next_u64() % 6 {
            0 => 0,
            1 => 1,
            2 => 9,
            3 => 10,
            4 => u64::MAX,
            _ => self.next_u64() % 2_000_000,
        }
    }
}

#[test]
fn test_runtime_settings_sanitize_validate_fuzz_equivalence() {
    let mut rng = SplitMix64(0xA11C_100D_2026_1227);
    let dirty_enums = [
        "",
        "  DEBUG  ",
        "INVALID_LEVEL",
        "trace\0bad",
        "INFO",
        "bogus",
    ];
    let dirty_fp = ["", " FULL ", "invalid_fp", "device\0x", "off", "SESSION"];

    for round in 0..300 {
        let mut s = RuntimeSettings {
            site_name: if round % 5 == 0 {
                "  \0  ".into()
            } else if round % 5 == 1 {
                format!("  {}  ", "S".repeat(140))
            } else {
                format!("Site-{round}")
            },
            log_level: dirty_enums[(rng.next_u64() as usize) % dirty_enums.len()].into(),
            ..Default::default()
        };

        // Dirty registration domains (>200 entries, spaces, uppercase, invalid chars, NUL)
        let dom_len = (rng.next_u64() as usize) % 240;
        s.registration.allowed_email_domains = (0..dom_len)
            .map(|i| match i % 5 {
                0 => format!("  CORP-{i}.TEST  "),
                1 => format!("corp-{i}.test"),
                2 => "   ".into(),
                3 => "bad\0domain.com".into(),
                _ => "not a domain!".into(),
            })
            .collect();

        // Dirty curated monitor models (>64 entries, >128 char items, NUL, duplicates)
        let mod_len = (rng.next_u64() as usize) % 90;
        s.curated_monitor_models = (0..mod_len)
            .map(|i| match i % 4 {
                0 => "  gpt-5.4  ".into(),
                1 => "M".repeat(180),
                2 => "bad\0model".into(),
                _ => format!("model-{i}"),
            })
            .collect();

        // Dirty scheduler floats & ints
        s.scheduler.weight_priority = rng.next_f64_dirty();
        s.scheduler.weight_load = rng.next_f64_dirty();
        s.scheduler.weight_queue = rng.next_f64_dirty();
        s.scheduler.weight_error_rate = rng.next_f64_dirty();
        s.scheduler.weight_ttft = rng.next_f64_dirty();
        s.scheduler.weight_reset = rng.next_f64_dirty();
        s.scheduler.weight_quota_headroom = rng.next_f64_dirty();
        s.scheduler.weight_upstream_cost = rng.next_f64_dirty();
        s.scheduler.lb_top_k = (rng.next_u64() as usize) % 200;
        s.scheduler.sticky_session_ttl_seconds = rng.next_u64_dirty();
        s.scheduler.sticky_session_max_waiting = (rng.next_u64() as usize) % 5000;
        s.scheduler.sticky_session_wait_timeout_seconds = rng.next_u64_dirty();
        s.scheduler.sticky_escape_ttft_ms = rng.next_f64_dirty();
        s.scheduler.sticky_escape_error_rate = rng.next_f64_dirty();
        s.scheduler.response_id_ttl_seconds = rng.next_u64_dirty();

        // Dirty quota auto pause
        s.quota_auto_pause.default_threshold_5h = rng.next_f64_dirty();
        s.quota_auto_pause.default_threshold_7d = rng.next_f64_dirty();
        s.quota_auto_pause.stale_snapshot_seconds = rng.next_u64_dirty();

        // Dirty codex client policy
        s.codex_client.default_fingerprint_mode =
            dirty_fp[(rng.next_u64() as usize) % dirty_fp.len()].into();
        s.codex_client.canonical_client_version = if round % 3 == 0 {
            "  \0  ".into()
        } else {
            format!("  {}  ", "v".repeat(90))
        };
        s.codex_client.canonical_originator = if round % 4 == 0 {
            "".into()
        } else {
            "codex\0cli".into()
        };
        s.codex_client.compact_fallback_model = if round % 4 == 0 {
            "   ".into()
        } else {
            "x".repeat(200)
        };
        s.codex_client.first_output_timeout_seconds = rng.next_u64_dirty();
        s.codex_client.high_reasoning_first_output_timeout_seconds = rng.next_u64_dirty();
        s.codex_client.ws_ingress_max_conns_multiplier = (rng.next_u64() % 100) as u32;

        // Dirty cooldowns & models cache
        s.cooldowns.reachability_cooldown_seconds = rng.next_u64_dirty();
        s.cooldowns.proxy_auth_cooldown_seconds = rng.next_u64_dirty();
        s.cooldowns.rate_limit_429_default_seconds = rng.next_u64_dirty();
        s.cooldowns.overload_529_default_seconds = rng.next_u64_dirty();
        s.cooldowns.retry_after_max_seconds = rng.next_u64_dirty();
        s.cooldowns.h2_fallback_error_threshold = (rng.next_u64() % 1000) as u32;
        s.cooldowns.h2_fallback_window_seconds = rng.next_u64_dirty();
        s.cooldowns.h2_fallback_ttl_seconds = rng.next_u64_dirty();
        s.models_cache.ttl_seconds = rng.next_u64_dirty();
        s.models_cache.stale_while_revalidate_seconds = rng.next_u64_dirty();
        s.models_cache.min_codex_models = (rng.next_u64() as usize) % 500;
        s.models_cache.min_visible_codex_models = (rng.next_u64() as usize) % 500;

        s.sanitize_clamped();
        assert!(
            s.cooldowns.h2_fallback_window_seconds >= 10,
            "round={round}: h2_fallback_window_seconds must be >= 10, got {}",
            s.cooldowns.h2_fallback_window_seconds
        );
        let after_first_json = serde_json::to_value(&s).unwrap();
        let mut validated = s.clone();
        validate_runtime_settings(&mut validated).unwrap_or_else(|e| {
            panic!("round={round}: validate_runtime_settings rejected sanitize_clamped output: {e:?} (state={after_first_json})")
        });
        s.sanitize_clamped();
        let after_second_json = serde_json::to_value(&s).unwrap();
        assert_eq!(
            after_first_json, after_second_json,
            "round={round}: sanitize_clamped() must be idempotent"
        );
    }

    // =========================================================================
    // Direction B: Exhaustive per-field {min-1, min, max, max+1} boundary matrix
    // Guarantees:
    //  1. Every validated output satisfies `validate_runtime_settings(x).is_ok() => sanitize_clamped(x) == x`
    //  2. Every rejected field fails cleanly on min-1 / max+1 / non-finite / illegal values
    //  3. Every clamped numeric field has identical [min, max] bounds in BOTH validate_runtime_settings and sanitize_clamped
    // =========================================================================
    let assert_valid_and_fixed_point = |label: &str, mut cfg: RuntimeSettings| {
        validate_runtime_settings(&mut cfg).unwrap_or_else(|e| {
            panic!("Direction B [{label}]: expected valid boundary to pass validate_runtime_settings, got {e:?}")
        });
        let validated_json = serde_json::to_value(&cfg).unwrap();
        cfg.sanitize_clamped();
        let sanitized_json = serde_json::to_value(&cfg).unwrap();
        assert_eq!(
            validated_json, sanitized_json,
            "Direction B [{label}]: validate_runtime_settings(x).is_ok() must imply sanitize_clamped(x) == x"
        );
    };

    let assert_rejected = |label: &str, mut cfg: RuntimeSettings| {
        assert!(
            validate_runtime_settings(&mut cfg).is_err(),
            "Direction B [{label}]: expected illegal boundary to be rejected by validate_runtime_settings"
        );
    };

    // B1. Strictly validated float fields (reject min-1 / max+1 / NaN / +/-Inf; accept min & max)
    type FloatFieldSetter = (&'static str, f64, f64, fn(&mut RuntimeSettings, f64));
    let strict_float_fields: &[FloatFieldSetter] = &[
        ("scheduler.weight_priority", 0.0, 100.0, |s, v| s.scheduler.weight_priority = v),
        ("scheduler.weight_load", 0.0, 100.0, |s, v| s.scheduler.weight_load = v),
        ("scheduler.weight_queue", 0.0, 100.0, |s, v| s.scheduler.weight_queue = v),
        ("scheduler.weight_error_rate", 0.0, 100.0, |s, v| s.scheduler.weight_error_rate = v),
        ("scheduler.weight_ttft", 0.0, 100.0, |s, v| s.scheduler.weight_ttft = v),
        ("scheduler.weight_reset", 0.0, 100.0, |s, v| s.scheduler.weight_reset = v),
        ("scheduler.weight_quota_headroom", 0.0, 100.0, |s, v| s.scheduler.weight_quota_headroom = v),
        ("scheduler.weight_upstream_cost", 0.0, 100.0, |s, v| s.scheduler.weight_upstream_cost = v),
        ("scheduler.sticky_escape_ttft_ms", 0.0, 300_000.0, |s, v| s.scheduler.sticky_escape_ttft_ms = v),
        ("scheduler.sticky_escape_error_rate", 0.0, 1.0, |s, v| s.scheduler.sticky_escape_error_rate = v),
        ("quota_auto_pause.default_threshold_5h", 0.0, 100.0, |s, v| s.quota_auto_pause.default_threshold_5h = v),
        ("quota_auto_pause.default_threshold_7d", 0.0, 100.0, |s, v| s.quota_auto_pause.default_threshold_7d = v),
    ];
    for &(name, min_v, max_v, set_f) in strict_float_fields {
        for (tag, val) in [("min", min_v), ("max", max_v)] {
            let mut s = RuntimeSettings::default();
            set_f(&mut s, val);
            assert_valid_and_fixed_point(&format!("{name}:{tag}"), s);
        }
        for (tag, val) in [
            ("min-1", min_v - 0.001),
            ("max+1", max_v + 0.001),
            ("NaN", f64::NAN),
            ("+Inf", f64::INFINITY),
            ("-Inf", f64::NEG_INFINITY),
        ] {
            let mut s = RuntimeSettings::default();
            set_f(&mut s, val);
            assert_rejected(&format!("{name}:{tag}"), s);
        }
    }

    // B2. Strictly validated integer / string / enum / collection bounds
    for (tag, val, ok) in [("min-1", 0usize, false), ("min", 1, true), ("max", 8, true), ("max+1", 9, false)] {
        let mut s = RuntimeSettings::default();
        s.scheduler.lb_top_k = val;
        if ok {
            assert_valid_and_fixed_point(&format!("scheduler.lb_top_k:{tag}"), s);
        } else {
            assert_rejected(&format!("scheduler.lb_top_k:{tag}"), s);
        }
    }
    for (label, max_len, set_s) in [
        ("site_name", 64usize, (|s: &mut RuntimeSettings, v: String| s.site_name = v) as fn(&mut RuntimeSettings, String)),
        ("codex_client.canonical_client_version", 64, |s, v| s.codex_client.canonical_client_version = v),
        ("codex_client.canonical_originator", 64, |s, v| s.codex_client.canonical_originator = v),
        ("codex_client.compact_fallback_model", 128, |s, v| s.codex_client.compact_fallback_model = v),
    ] {
        for (tag, val, ok) in [
            ("min-1(empty)", String::new(), false),
            ("min(1)", "a".to_string(), true),
            ("max", "x".repeat(max_len), true),
            ("max+1", "x".repeat(max_len + 1), false),
            ("nul", "ok\0bad".to_string(), false),
        ] {
            let mut s = RuntimeSettings::default();
            set_s(&mut s, val);
            if ok {
                assert_valid_and_fixed_point(&format!("{label}:{tag}"), s);
            } else {
                assert_rejected(&format!("{label}:{tag}"), s);
            }
        }
    }
    for (lvl, ok) in [("trace", true), ("debug", true), ("info", true), ("warn", true), ("error", true), ("", false), ("fatal", false)] {
        let s = RuntimeSettings {
            log_level: lvl.to_string(),
            ..Default::default()
        };
        if ok {
            assert_valid_and_fixed_point(&format!("log_level:{lvl}"), s);
        } else {
            assert_rejected(&format!("log_level:{lvl}"), s);
        }
    }
    for (fp, ok) in [("off", true), ("device", true), ("session", true), ("full", true), ("", false), ("strict", false)] {
        let mut s = RuntimeSettings::default();
        s.codex_client.default_fingerprint_mode = fp.to_string();
        if ok {
            assert_valid_and_fixed_point(&format!("default_fingerprint_mode:{fp}"), s);
        } else {
            assert_rejected(&format!("default_fingerprint_mode:{fp}"), s);
        }
    }
    // Domains count boundary {0, 200, 201}
    for (count, ok) in [(0usize, true), (200, true), (201, false)] {
        let mut s = RuntimeSettings::default();
        s.registration.allowed_email_domains = (0..count).map(|i| format!("d{i}.example.com")).collect();
        if ok {
            assert_valid_and_fixed_point(&format!("allowed_email_domains:count={count}"), s);
        } else {
            assert_rejected(&format!("allowed_email_domains:count={count}"), s);
        }
    }
    // Curated monitor models count {0, 64, 65} and item length {128, 129}
    for (count, ok) in [(0usize, true), (64, true), (65, false)] {
        let s = RuntimeSettings {
            curated_monitor_models: (0..count).map(|i| format!("m-{i}")).collect(),
            ..Default::default()
        };
        if ok {
            assert_valid_and_fixed_point(&format!("curated_monitor_models:count={count}"), s);
        } else {
            assert_rejected(&format!("curated_monitor_models:count={count}"), s);
        }
    }
    {
        let s_ok = RuntimeSettings {
            curated_monitor_models: vec!["m".repeat(128)],
            ..Default::default()
        };
        assert_valid_and_fixed_point("curated_monitor_models:item_len=128", s_ok);
        let s_bad = RuntimeSettings {
            curated_monitor_models: vec!["m".repeat(129)],
            ..Default::default()
        };
        assert_rejected("curated_monitor_models:item_len=129", s_bad);
    }

    // B3. Clamped integer fields: verify identical [min, max] bounds across BOTH validate_runtime_settings
    // and sanitize_clamped using {min-1, min, max, max+1}
    type U64ClampSpec = (
        &'static str,
        u64,
        u64,
        fn(&mut RuntimeSettings, u64),
        fn(&RuntimeSettings) -> u64,
    );
    let clamped_u64_fields: &[U64ClampSpec] = &[
        ("scheduler.sticky_session_ttl_seconds", 30, 86_400, |s, v| s.scheduler.sticky_session_ttl_seconds = v, |s| s.scheduler.sticky_session_ttl_seconds),
        ("scheduler.sticky_session_max_waiting", 0, 1000, |s, v| s.scheduler.sticky_session_max_waiting = v as usize, |s| s.scheduler.sticky_session_max_waiting as u64),
        ("scheduler.sticky_session_wait_timeout_seconds", 0, 600, |s, v| s.scheduler.sticky_session_wait_timeout_seconds = v, |s| s.scheduler.sticky_session_wait_timeout_seconds),
        ("scheduler.response_id_ttl_seconds", 60, 604_800, |s, v| s.scheduler.response_id_ttl_seconds = v, |s| s.scheduler.response_id_ttl_seconds),
        ("quota_auto_pause.stale_snapshot_seconds", 60, 86_400, |s, v| s.quota_auto_pause.stale_snapshot_seconds = v, |s| s.quota_auto_pause.stale_snapshot_seconds),
        ("codex_client.first_output_timeout_seconds", 5, 900, |s, v| s.codex_client.first_output_timeout_seconds = v, |s| s.codex_client.first_output_timeout_seconds),
        ("codex_client.high_reasoning_first_output_timeout_seconds", 10, 1800, |s, v| s.codex_client.high_reasoning_first_output_timeout_seconds = v, |s| s.codex_client.high_reasoning_first_output_timeout_seconds),
        ("codex_client.ws_ingress_max_conns_multiplier", 1, 16, |s, v| s.codex_client.ws_ingress_max_conns_multiplier = v as u32, |s| s.codex_client.ws_ingress_max_conns_multiplier as u64),
        ("cooldowns.reachability_cooldown_seconds", 1, 3600, |s, v| s.cooldowns.reachability_cooldown_seconds = v, |s| s.cooldowns.reachability_cooldown_seconds),
        ("cooldowns.proxy_auth_cooldown_seconds", 5, 86_400, |s, v| s.cooldowns.proxy_auth_cooldown_seconds = v, |s| s.cooldowns.proxy_auth_cooldown_seconds),
        ("cooldowns.rate_limit_429_default_seconds", 1, 86_400, |s, v| s.cooldowns.rate_limit_429_default_seconds = v, |s| s.cooldowns.rate_limit_429_default_seconds),
        ("cooldowns.overload_529_default_seconds", 1, 86_400, |s, v| s.cooldowns.overload_529_default_seconds = v, |s| s.cooldowns.overload_529_default_seconds),
        ("cooldowns.retry_after_max_seconds", 1, 86_400, |s, v| s.cooldowns.retry_after_max_seconds = v, |s| s.cooldowns.retry_after_max_seconds),
        ("cooldowns.h2_fallback_error_threshold", 1, 100, |s, v| s.cooldowns.h2_fallback_error_threshold = v as u32, |s| s.cooldowns.h2_fallback_error_threshold as u64),
        ("cooldowns.h2_fallback_window_seconds", 10, 3600, |s, v| s.cooldowns.h2_fallback_window_seconds = v, |s| s.cooldowns.h2_fallback_window_seconds),
        ("cooldowns.h2_fallback_ttl_seconds", 10, 86_400, |s, v| s.cooldowns.h2_fallback_ttl_seconds = v, |s| s.cooldowns.h2_fallback_ttl_seconds),
        ("models_cache.ttl_seconds", 10, 86_400, |s, v| s.models_cache.ttl_seconds = v, |s| s.models_cache.ttl_seconds),
        ("models_cache.stale_while_revalidate_seconds", 0, 604_800, |s, v| s.models_cache.stale_while_revalidate_seconds = v, |s| s.models_cache.stale_while_revalidate_seconds),
        ("models_cache.min_codex_models", 1, 100, |s, v| s.models_cache.min_codex_models = v as usize, |s| s.models_cache.min_codex_models as u64),
        ("models_cache.min_visible_codex_models", 1, 100, |s, v| s.models_cache.min_visible_codex_models = v as usize, |s| s.models_cache.min_visible_codex_models as u64),
    ];
    for &(name, min_v, max_v, set_f, get_f) in clamped_u64_fields {
        // Exact bounds must survive untouched in both validate and sanitize
        for (tag, val) in [("min", min_v), ("max", max_v)] {
            let mut s = RuntimeSettings::default();
            set_f(&mut s, val);
            assert_valid_and_fixed_point(&format!("{name}:{tag}"), s.clone());
            validate_runtime_settings(&mut s).unwrap();
            assert_eq!(get_f(&s), val, "Direction B [{name}:{tag}] must stay exact");
        }
        // Out-of-range boundaries: min-1 (when min > 0) clamps to min; max+1 clamps to max in BOTH functions
        let mut cases = vec![("max+1", max_v + 1, max_v)];
        if min_v > 0 {
            cases.push(("min-1", min_v - 1, min_v));
        }
        for (tag, input_v, expected_v) in cases {
            let mut s_val = RuntimeSettings::default();
            set_f(&mut s_val, input_v);
            validate_runtime_settings(&mut s_val).unwrap();
            let mut s_san = RuntimeSettings::default();
            set_f(&mut s_san, input_v);
            s_san.sanitize_clamped();
            assert_eq!(
                get_f(&s_val),
                expected_v,
                "Direction B [{name}:{tag}] validate_runtime_settings mismatch"
            );
            assert_eq!(
                get_f(&s_san),
                expected_v,
                "Direction B [{name}:{tag}] sanitize_clamped mismatch"
            );
            assert_eq!(
                serde_json::to_value(&s_val).unwrap(),
                serde_json::to_value(&s_san).unwrap(),
                "Direction B [{name}:{tag}] validate vs sanitize divergence"
            );
        }
    }
}

// =============================================================================
// Test 2: Control-plane -> Data-plane contract (extra.model_mapping, EWMA cleanup,
//         models_cache invalidation without clearing channel_monitor_sf)
// =============================================================================
async fn spawn_contract_mock_upstream() -> (String, String, Arc<Mutex<Vec<String>>>) {
    let seen_models = Arc::new(Mutex::new(Vec::new()));
    let sm_http = seen_models.clone();
    let sm_ws = seen_models.clone();
    let sm_img = seen_models.clone();

    let app = Router::new()
        .route(
            "/backend-api/codex/responses",
            post(move |axum::Json(body): axum::Json<Value>| {
                let sm = sm_http.clone();
                async move {
                    let m = body["model"].as_str().unwrap_or("").to_string();
                    sm.lock().await.push(format!("http:{m}"));
                    let sse = format!(
                        "data: {{\"type\":\"response.created\",\"response\":{{\"id\":\"r_h\",\"model\":\"{m}\"}}}}\n\n\
                         data: {{\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}}\n\n\
                         data: {{\"type\":\"response.completed\",\"response\":{{\"id\":\"r_h\",\"model\":\"{m}\",\"usage\":{{\"input_tokens\":10,\"output_tokens\":2}}}}}}\n\n\
                         data: [DONE]\n\n"
                    );
                    (
                        StatusCode::OK,
                        [(header::CONTENT_TYPE, "text/event-stream")],
                        sse,
                    )
                }
            })
            .get(move |ws: WebSocketUpgrade| {
                let sm = sm_ws.clone();
                async move {
                    ws.on_upgrade(move |mut sock| async move {
                        while let Some(Ok(msg)) = sock.next().await {
                            if let AxumWsMsg::Text(txt) = msg
                                && let Ok(v) = serde_json::from_str::<Value>(&txt)
                            {
                                let m = v["model"].as_str().unwrap_or("").to_string();
                                sm.lock().await.push(format!("ws:{m}"));
                                let _ = sock
                                    .send(AxumWsMsg::Text(
                                        json!({"type":"response.output_text.delta","delta":"w"})
                                            .to_string()
                                            .into(),
                                    ))
                                    .await;
                                let _ = sock
                                    .send(AxumWsMsg::Text(
                                        json!({
                                            "type": "response.completed",
                                            "response": {
                                                "id": "r_w",
                                                "model": m,
                                                "usage": {"input_tokens": 10, "output_tokens": 2}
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
        )
        .route(
            "/v1/images/edits",
            post(move |raw_body: axum::body::Bytes| {
                let sm = sm_img.clone();
                async move {
                    let s = String::from_utf8_lossy(&raw_body);
                    let got_model = s
                        .split("name=\"model\"")
                        .nth(1)
                        .and_then(|rest| rest.split("\r\n\r\n").nth(1))
                        .and_then(|val| val.split("\r\n").next())
                        .unwrap_or("")
                        .trim()
                        .to_string();
                    sm.lock().await.push(format!("img:{got_model}"));
                    (
                        StatusCode::OK,
                        axum::Json(json!({
                            "created": 1700000000,
                            "data": [{"b64_json": "AA=="}],
                            "usage": {"input_tokens": 5, "output_tokens": 5}
                        })),
                    )
                }
            }),
        );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (
        format!("http://{addr}"),
        format!("ws://{addr}/backend-api/codex/responses"),
        seen_models,
    )
}

#[tokio::test]
async fn test_control_plane_to_data_plane_contract_and_cleanup() {
    let _lock = CONTRACT_TEST_MUTEX.lock().await;
    let (mock_http, mock_ws, seen_models) = spawn_contract_mock_upstream().await;
    let env = ContractEnv::setup(
        TestUpstreamOverrides {
            codex_responses_url: Some(format!("{mock_http}/backend-api/codex/responses")),
            codex_ws_url: Some(mock_ws),
            ..Default::default()
        },
        false,
    )
    .await;

    let client = plain_http_client();
    let admin_tok = env.admin_login(&client).await;

    // 1. Create group strictly via Admin HTTP API
    let g_resp = client
        .post(format!("{}/api/v1/admin/groups", env.base_url))
        .bearer_auth(&admin_tok)
        .json(&json!({
            "name": "contract-pool",
            "allow_image_generation": true,
            "model_allowlist": {"enabled": false, "models": []}
        }))
        .send()
        .await
        .unwrap();
    assert!(g_resp.status().is_success(), "create_group failed: {}", g_resp.status());
    let gid = g_resp.json::<Value>().await.unwrap()["id"].as_i64().unwrap();

    // 2. Create OAuth account strictly via Admin HTTP API with extra.model_mapping (NO SQL INSERT!)
    let oauth_resp = client
        .post(format!("{}/api/v1/admin/accounts", env.base_url))
        .bearer_auth(&admin_tok)
        .json(&json!({
            "name": "contract-oauth-map",
            "auth_type": "oauth",
            "credentials": {
                "access_token": "tok-contract-1",
                "refresh_token": "rt-contract-1",
                "chatgpt_account_id": "acct-contract-1",
                "plan_type": "plus"
            },
            "extra": {
                "model_mapping": { "gpt-5.4": "gpt-5.4-mapped-extra" }
            },
            "priority": 1,
            "concurrency": 5,
            "group_ids": [gid]
        }))
        .send()
        .await
        .unwrap();
    assert!(oauth_resp.status().is_success(), "create oauth account failed: {}", oauth_resp.status());
    let oauth_aid = oauth_resp.json::<Value>().await.unwrap()["id"].as_i64().unwrap();

    let raw_key = "sk-contract-key-111111111111111111";
    env.create_team_user_key(gid, "contract@corp.test", raw_key)
        .await;
    env.state.reload_scheduler_snapshot().await;

    // Verify extra.model_mapping on HTTP /v1/responses
    let http_res = client
        .post(format!("{}/v1/responses", env.base_url))
        .header("User-Agent", CODEX_UA)
        .bearer_auth(raw_key)
        .json(&json!({"model": "gpt-5.4", "stream": true, "input": "hello"}))
        .send()
        .await
        .unwrap();
    assert_eq!(http_res.status(), StatusCode::OK);
    let _ = http_res.text().await.unwrap();

    // Verify extra.model_mapping on WS /v1/responses
    let mut ws = client
        .websocket(&env.ws_url)
        .header("User-Agent", CODEX_UA)
        .header("Authorization", format!("Bearer {raw_key}"))
        .header("session-id", "contract-ws-map")
        .send()
        .await
        .unwrap()
        .into_websocket()
        .await
        .unwrap();
    ws.send(WreqWsMsg::text(
        json!({"type": "response.create", "model": "gpt-5.4", "input": "hi ws"}).to_string(),
    ))
    .await
    .unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut completed_map = false;
    loop {
        let next = tokio::time::timeout_at(deadline, ws.next())
            .await
            .expect("WS model_mapping test timed out waiting for response.completed");
        let Some(Ok(msg)) = next else {
            break;
        };
        if let WreqWsMsg::Text(t) = msg {
            assert!(
                !t.contains("\"type\":\"error\"") && !t.contains("\"type\": \"error\""),
                "WS model_mapping test received unexpected error frame: {t}"
            );
            if t.contains("response.completed") {
                completed_map = true;
                break;
            }
        }
    }
    assert!(completed_map, "WS model_mapping test did not receive response.completed");
    let _ = ws.close(CloseCode::NORMAL, "").await;

    // 3. Verify delete_account cleans state.ewma
    env.state.ewma.record_error(oauth_aid);
    assert!(env.state.ewma.get(oauth_aid).error_rate > 0.0);
    let del_res = client
        .delete(format!("{}/api/v1/admin/accounts/{oauth_aid}", env.base_url))
        .bearer_auth(&admin_tok)
        .send()
        .await
        .unwrap();
    assert!(del_res.status().is_success(), "delete_account failed: {}", del_res.status());
    assert_eq!(
        env.state.ewma.get(oauth_aid).error_rate,
        0.0,
        "delete_account must clear EWMA telemetry for deleted account"
    );

    // 4. Create APIKey account via Admin HTTP API with extra.model_mapping for /v1/images/edits multipart
    let img_g_resp = client
        .post(format!("{}/api/v1/admin/groups", env.base_url))
        .bearer_auth(&admin_tok)
        .json(&json!({
            "name": "contract-img-pool",
            "allow_image_generation": true,
            "model_allowlist": {"enabled": false, "models": []}
        }))
        .send()
        .await
        .unwrap();
    let img_gid = img_g_resp.json::<Value>().await.unwrap()["id"].as_i64().unwrap();
    let ak_resp = client
        .post(format!("{}/api/v1/admin/accounts", env.base_url))
        .bearer_auth(&admin_tok)
        .json(&json!({
            "name": "contract-apikey-img",
            "auth_type": "apikey",
            "credentials": { "api_key": "sk-up-img-contract" },
            "extra": {
                "model_mapping": { "gpt-image-1": "gpt-image-1-extra-mapped" }
            },
            "priority": 1,
            "concurrency": 5,
            "group_ids": [img_gid]
        }))
        .send()
        .await
        .unwrap();
    assert!(ak_resp.status().is_success(), "create apikey account failed: {}", ak_resp.status());
    let ak_id = ak_resp.json::<Value>().await.unwrap()["id"].as_i64().unwrap();
    // Point only the test upstream base_url to loopback (preserving extra.model_mapping written via Admin API).
    let enc_creds = encrypt_secret(
        env.state.aes_key_ref(),
        &json!({"api_key": "sk-up-img-contract", "base_url": mock_http}).to_string(),
    )
    .unwrap();
    sqlx::query("UPDATE accounts SET credentials_encrypted = $2 WHERE id = $1")
        .bind(ak_id)
        .bind(enc_creds)
        .execute(&env.state.db)
        .await
        .unwrap();
    let img_key = "sk-contract-img-111111111111111111";
    env.create_team_user_key(img_gid, "contract-img@corp.test", img_key)
        .await;
    env.state.reload_scheduler_snapshot().await;

    let boundary = "CONTRACTBOUND123";
    let mut mp_body = Vec::new();
    mp_body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\ngpt-image-1\r\n\
             --{boundary}\r\nContent-Disposition: form-data; name=\"prompt\"\r\n\r\ndraw a circle\r\n\
             --{boundary}\r\nContent-Disposition: form-data; name=\"image\"; filename=\"dot.png\"\r\nContent-Type: image/png\r\n\r\n"
        )
        .as_bytes(),
    );
    mp_body.extend_from_slice(&[0x89u8, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]);
    mp_body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    let img_res = client
        .post(format!("{}/v1/images/edits", env.base_url))
        .header("User-Agent", CODEX_UA)
        .header(
            header::CONTENT_TYPE,
            format!("multipart/form-data; boundary={boundary}"),
        )
        .bearer_auth(img_key)
        .body(mp_body)
        .send()
        .await
        .unwrap();
    assert_eq!(img_res.status(), StatusCode::OK);

    let recorded = seen_models.lock().await.clone();
    assert!(
        recorded.contains(&"http:gpt-5.4-mapped-extra".to_string()),
        "expected HTTP mapped model in {recorded:?}"
    );
    assert!(
        recorded.contains(&"ws:gpt-5.4-mapped-extra".to_string()),
        "expected WS mapped model in {recorded:?}"
    );
    assert!(
        recorded.contains(&"img:gpt-image-1-extra-mapped".to_string()),
        "expected multipart images/edits mapped model in {recorded:?}"
    );

    // 5. Updating models_cache.stale_while_revalidate_seconds invalidates models_l1 cache
    //    WITHOUT clearing active entries held in channel_monitor_sf.
    env.state
        .models_l1
        .insert("contract:models:test".into(), ("etag1".into(), "{}".into()));
    let sf_marker = Arc::new(tokio::sync::Mutex::new(()));
    env.state
        .channel_monitor_sf
        .insert("3h:v0:".into(), sf_marker.clone());
    let upd_res = client
        .put(format!("{}/api/v1/admin/settings", env.base_url))
        .bearer_auth(&admin_tok)
        .json(&json!({
            "models_cache": { "stale_while_revalidate_seconds": 123 }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(upd_res.status(), StatusCode::OK);
    // Sync pending cache invalidation (moka run_pending_tasks)
    env.state.models_l1.run_pending_tasks();
    assert!(
        env.state
            .models_l1
            .get("contract:models:test")
            .is_none(),
        "updating models_cache.stale_while_revalidate_seconds must invalidate models_l1 cache"
    );
    assert!(
        env.state.channel_monitor_sf.contains_key("3h:v0:"),
        "updating settings must NEVER clear active channel_monitor_sf singleflight entry"
    );

    env.shutdown().await;
}

// =============================================================================
// Test 3: Multi-endpoint security gate + HTTP header matrix + WS 3-table SLA conservation
// =============================================================================
#[tokio::test]
async fn test_gateway_multi_endpoint_security_and_sla_conservation_matrix() {
    let _lock = CONTRACT_TEST_MUTEX.lock().await;

    let ws_ok_handler = get(|ws: WebSocketUpgrade| async move {
        ws.on_upgrade(|mut sock| async move {
            while let Some(Ok(msg)) = sock.next().await {
                if let AxumWsMsg::Text(_) = msg {
                    let _ = sock
                        .send(AxumWsMsg::Text(
                            json!({"type":"response.output_text.delta","delta":"ok2"})
                                .to_string()
                                .into(),
                        ))
                        .await;
                    let _ = sock
                        .send(AxumWsMsg::Text(
                            json!({
                                "type": "response.completed",
                                "response": {
                                    "id": "resp_matrix_up2",
                                    "model": "gpt-5.4",
                                    "usage": {"input_tokens": 100, "output_tokens": 20}
                                }
                            })
                            .to_string()
                            .into(),
                        ))
                        .await;
                }
            }
        })
    });
    let ws_ok_app = Router::new()
        .route("/backend-api/codex/responses", ws_ok_handler.clone())
        .route("/v1/responses", ws_ok_handler);
    let up2_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let up2_addr = up2_listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(up2_listener, ws_ok_app).await;
    });

    let up1_fail_app = Router::new()
        .route(
            "/backend-api/codex/responses",
            any(|| async { (StatusCode::SERVICE_UNAVAILABLE, "up1 handshake down") }),
        )
        .route(
            "/v1/responses",
            any(|| async { (StatusCode::SERVICE_UNAVAILABLE, "up1 handshake down") }),
        );
    let up1_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let up1_addr = up1_listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(up1_listener, up1_fail_app).await;
    });

    let env = ContractEnv::setup(TestUpstreamOverrides::default(), true).await;
    {
        let mut s = (**env.state.settings.load()).clone();
        s.scheduler.weighted_enabled = false;
        env.state.settings.store(Arc::new(s));
    }
    let client = plain_http_client();

    let gid: i64 = sqlx::query_scalar(
        "INSERT INTO groups (name, status, model_allowlist, allow_image_generation, allow_alpha_search) VALUES ('matrix-pool', 'active', $1, TRUE, TRUE) RETURNING id",
    )
    .bind(serde_json::to_value(ModelAllowlist::default()).unwrap())
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    let raw_key = "sk-matrix-key-11111111111111111111";
    let (_, uid, kid) = env
        .create_team_user_key(gid, "matrix@corp.test", raw_key)
        .await;

    // 1. All 8 data-plane HTTP endpoints reject spoofed Codex UA + Anthropic headers with 403 CLIENT_NOT_ALLOWED
    let endpoints: &[(&str, &str)] = &[
        ("POST", "/v1/responses"),
        ("POST", "/v1/responses/compact"),
        ("POST", "/v1/chat/completions"),
        ("GET", "/v1/models"),
        ("POST", "/v1/embeddings"),
        ("POST", "/v1/images/generations"),
        ("POST", "/v1/images/edits"),
        ("POST", "/v1/alpha/search"),
    ];
    for &(method, path) in endpoints {
        for (hdr, val) in [
            ("anthropic-version", "2023-06-01"),
            ("anthropic-beta", "prompt-caching-2024-07-31"),
        ] {
            let url = format!("{}{path}", env.base_url);
            let req = if method == "GET" {
                client.get(&url)
            } else {
                client
                    .post(&url)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(r#"{"model":"gpt-5.4","input":"x"}"#)
            };
            let res = req
                .header("User-Agent", CODEX_UA)
                .header(hdr, val)
                .bearer_auth(raw_key)
                .send()
                .await
                .unwrap();
            let status = res.status();
            let text = res.text().await.unwrap();
            assert_eq!(
                status,
                StatusCode::FORBIDDEN,
                "{method} {path} with {hdr} must return 403, got {status}: {text}"
            );
            assert!(
                text.contains("CLIENT_NOT_ALLOWED"),
                "{method} {path} with {hdr} must contain CLIENT_NOT_ALLOWED: {text}"
            );
        }
    }

    // 2. Real TCP router security header matrix
    type HeaderCase = (&'static str, Option<(&'static str, &'static str)>, StatusCode);
    let header_cases: &[HeaderCase] = &[
        ("/", None, StatusCode::OK),
        ("/assets/app.abcdef12.js", None, StatusCode::OK),
        ("/health", None, StatusCode::OK),
        ("/robots.txt", None, StatusCode::OK),
        ("/.git/config", None, StatusCode::NOT_FOUND),
        ("/api/v1/auth/me", None, StatusCode::UNAUTHORIZED),
        ("/api/v1/missing", None, StatusCode::NOT_FOUND),
        (
            "/",
            Some(("anthropic-version", "2023-06-01")),
            StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS,
        ),
    ];
    for &(path, extra_hdr, expected_status) in header_cases {
        let mut req = client.get(format!("{}{path}", env.base_url));
        if let Some((k, v)) = extra_hdr {
            req = req.header(k, v);
        }
        let res = req.send().await.unwrap();
        assert_eq!(
            res.status(),
            expected_status,
            "path={path} extra={extra_hdr:?}"
        );
        let h = res.headers();
        assert_eq!(
            h.get("x-content-type-options").and_then(|v| v.to_str().ok()),
            Some("nosniff"),
            "path={path}"
        );
        assert_eq!(
            h.get("x-frame-options").and_then(|v| v.to_str().ok()),
            Some("DENY"),
            "path={path}"
        );
        assert!(h.get("referrer-policy").is_some(), "path={path}");
        assert!(
            h.get(header::CONTENT_SECURITY_POLICY)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|csp| csp.contains("object-src 'none'")),
            "path={path} missing object-src 'none'"
        );
        assert!(h.get("permissions-policy").is_some(), "path={path}");
        if path == "/assets/app.abcdef12.js" {
            assert_eq!(
                h.get(header::CACHE_CONTROL).and_then(|v| v.to_str().ok()),
                Some("public, max-age=31536000, immutable")
            );
        }
    }

    // 3. WS send/handshake failure failover sets cooldown on acc1, succeeds on acc2, preserves 3-table conservation
    let enc1 = encrypt_secret(
        env.state.aes_key_ref(),
        &json!({"api_key": "sk-up1", "base_url": format!("http://{up1_addr}")}).to_string(),
    )
    .unwrap();
    let enc2 = encrypt_secret(
        env.state.aes_key_ref(),
        &json!({"api_key": "sk-up2", "base_url": format!("http://{up2_addr}")}).to_string(),
    )
    .unwrap();
    let aid1: i64 = sqlx::query_scalar(
        "INSERT INTO accounts (name, auth_type, credentials_encrypted, extra, priority, concurrency, status, schedulable) VALUES ('m-ws-1', 'apikey', $1, '{}'::jsonb, 1, 5, 'active', TRUE) RETURNING id",
    )
    .bind(enc1)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    let aid2: i64 = sqlx::query_scalar(
        "INSERT INTO accounts (name, auth_type, credentials_encrypted, extra, priority, concurrency, status, schedulable) VALUES ('m-ws-2', 'apikey', $1, '{}'::jsonb, 10, 5, 'active', TRUE) RETURNING id",
    )
    .bind(enc2)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    for aid in [aid1, aid2] {
        sqlx::query("INSERT INTO account_groups (account_id, group_id) VALUES ($1, $2)")
            .bind(aid)
            .bind(gid)
            .execute(&env.state.db)
            .await
            .unwrap();
    }
    env.state.reload_scheduler_snapshot().await;

    let mut hdrs = HeaderMap::new();
    hdrs.insert("session-id", HeaderValue::from_static("matrix-ws-failover"));
    let sh = apicloud_openai::transform::derive_session_hash(&hdrs, None).unwrap();
    let mut rconn = env.state.redis.manager();
    let _: () = redis::cmd("SET")
        .arg(sticky_session_key(gid, &sh))
        .arg(aid1.to_string())
        .arg("EX")
        .arg(300)
        .query_async(&mut rconn)
        .await
        .unwrap();

    let mut ws = client
        .websocket(&env.ws_url)
        .header("User-Agent", CODEX_UA)
        .header("Authorization", format!("Bearer {raw_key}"))
        .header("session-id", "matrix-ws-failover")
        .send()
        .await
        .unwrap()
        .into_websocket()
        .await
        .unwrap();
    ws.send(WreqWsMsg::text(
        json!({"type": "response.create", "model": "gpt-5.4", "input": "failover please"})
            .to_string(),
    ))
    .await
    .unwrap();
    let mut completed = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let next = tokio::time::timeout_at(deadline, ws.next())
            .await
            .expect("WS failover matrix timed out waiting for resp_matrix_up2");
        let Some(Ok(msg)) = next else {
            break;
        };
        if let WreqWsMsg::Text(t) = msg {
            assert!(
                !t.contains("\"type\":\"error\"") && !t.contains("\"type\": \"error\""),
                "WS failover matrix received unexpected error frame: {t}"
            );
            if t.contains("resp_matrix_up2") {
                completed = true;
                break;
            }
        }
    }
    assert!(completed, "WS must fail over from aid1 to aid2");
    let _ = ws.close(CloseCode::NORMAL, "").await;

    // Poll briefly until aid1 cooldown is persisted by background task
    let mut cooled = false;
    type CooldownRow = (
        Option<chrono::DateTime<Utc>>,
        Option<chrono::DateTime<Utc>>,
        Option<chrono::DateTime<Utc>>,
    );
    for _ in 0..40 {
        let (ov, temp, rl): CooldownRow =
            sqlx::query_as(
                "SELECT overload_until, temp_unschedulable_until, rate_limit_reset_at FROM accounts WHERE id = $1",
            )
            .bind(aid1)
            .fetch_one(&env.state.db)
            .await
            .unwrap();
        if ov.is_some() || temp.is_some() || rl.is_some() {
            cooled = true;
            break;
        }
        // POLL-LOOP: wait for async WS failover cooldown update
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(cooled, "aid1 must be placed in cooldown after WS handshake 503 failure");

    // Poll until post-completion WS usage settlement has flushed to PG.
    let mut usage_cnt: i64 = 0;
    for _ in 0..40 {
        env.state.batcher.flush_now().await.unwrap();
        usage_cnt = sqlx::query_scalar(
            "SELECT COUNT(*) FROM usage_logs WHERE user_id = $1 AND api_key_id = $2",
        )
        .bind(uid)
        .bind(kid)
        .fetch_one(&env.state.db)
        .await
        .unwrap();
        if usage_cnt >= 1 {
            break;
        }
        // POLL-LOOP: wait for WS turn post-completion usage settlement to reach batcher
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let sla_err: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM ops_error_logs WHERE user_id = $1 AND count_in_sla = TRUE",
    )
    .bind(uid)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    let non_sla_err: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM ops_error_logs WHERE user_id = $1 AND count_in_sla = FALSE",
    )
    .bind(uid)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    let (rollup_req, rollup_err): (i64, i64) = sqlx::query_as(
        "SELECT COALESCE(SUM(request_count),0)::bigint, COALESCE(SUM(error_count),0)::bigint FROM usage_rollups_hourly WHERE group_id = $1",
    )
    .bind(gid)
    .fetch_one(&env.state.db)
    .await
    .unwrap();

    assert_eq!(usage_cnt, 1, "usage_logs must contain exactly 1 successful request");
    assert_eq!(sla_err, 0, "ops_error_logs(count_in_sla=true) must be 0");
    assert!(
        non_sla_err >= 1,
        "ops_error_logs(count_in_sla=false) must record aid1 failover failure"
    );
    assert_eq!((rollup_req, rollup_err), (1, 0), "usage_rollups_hourly must equal (1, 0)");

    env.shutdown().await;
}

// =============================================================================
// Test 4: Local loopback RFC 1928 + RFC 1929 SOCKS5 proxy auth & /v1/models backup failover
// =============================================================================
async fn spawn_socks5_rfc1929_proxy(
    expected_user: &'static str,
    expected_pass: &'static str,
    always_reject_auth: bool,
) -> (u16, Arc<AtomicUsize>, Arc<AtomicBool>, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let hits = Arc::new(AtomicUsize::new(0));
    let auth_ok_seen = Arc::new(AtomicBool::new(false));
    let h_bg = hits.clone();
    let a_bg = auth_ok_seen.clone();

    let handle = tokio::spawn(async move {
        while let Ok((mut client, _)) = listener.accept().await {
            let h = h_bg.clone();
            let a = a_bg.clone();
            tokio::spawn(async move {
                h.fetch_add(1, Ordering::AcqRel);
                let mut hdr = [0u8; 2];
                if client.read_exact(&mut hdr).await.is_err() || hdr[0] != 0x05 {
                    return;
                }
                let mut methods = vec![0u8; hdr[1] as usize];
                if client.read_exact(&mut methods).await.is_err() {
                    return;
                }
                if !methods.contains(&0x02) {
                    let _ = client.write_all(&[0x05, 0xFF]).await;
                    return;
                }
                if client.write_all(&[0x05, 0x02]).await.is_err() {
                    return;
                }

                // RFC 1929 username/password subnegotiation
                let mut ver_ulen = [0u8; 2];
                if client.read_exact(&mut ver_ulen).await.is_err() || ver_ulen[0] != 0x01 {
                    return;
                }
                let mut user = vec![0u8; ver_ulen[1] as usize];
                if client.read_exact(&mut user).await.is_err() {
                    return;
                }
                let mut plen = [0u8; 1];
                if client.read_exact(&mut plen).await.is_err() {
                    return;
                }
                let mut pass = vec![0u8; plen[0] as usize];
                if client.read_exact(&mut pass).await.is_err() {
                    return;
                }
                let ok = !always_reject_auth
                    && user == expected_user.as_bytes()
                    && pass == expected_pass.as_bytes();
                if !ok {
                    let _ = client.write_all(&[0x01, 0x01]).await;
                    return;
                }
                if client.write_all(&[0x01, 0x00]).await.is_err() {
                    return;
                }
                a.store(true, Ordering::Release);

                // SOCKS5 CONNECT request
                let mut req_hdr = [0u8; 4];
                if client.read_exact(&mut req_hdr).await.is_err()
                    || req_hdr[0] != 0x05
                    || req_hdr[1] != 0x01
                {
                    let _ = client
                        .write_all(&[0x05, 0x07, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                        .await;
                    return;
                }
                let dst_host = match req_hdr[3] {
                    0x01 => {
                        let mut ip = [0u8; 4];
                        if client.read_exact(&mut ip).await.is_err() {
                            return;
                        }
                        std::net::Ipv4Addr::from(ip).to_string()
                    }
                    0x03 => {
                        let mut dlen = [0u8; 1];
                        if client.read_exact(&mut dlen).await.is_err() {
                            return;
                        }
                        let mut dom = vec![0u8; dlen[0] as usize];
                        if client.read_exact(&mut dom).await.is_err() {
                            return;
                        }
                        String::from_utf8_lossy(&dom).into_owned()
                    }
                    0x04 => {
                        let mut ip = [0u8; 16];
                        if client.read_exact(&mut ip).await.is_err() {
                            return;
                        }
                        format!("[{}]", std::net::Ipv6Addr::from(ip))
                    }
                    _ => return,
                };
                let mut port_buf = [0u8; 2];
                if client.read_exact(&mut port_buf).await.is_err() {
                    return;
                }
                let dst_port = u16::from_be_bytes(port_buf);
                let Ok(mut upstream) = TcpStream::connect(format!("{dst_host}:{dst_port}")).await
                else {
                    let _ = client
                        .write_all(&[0x05, 0x05, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                        .await;
                    return;
                };
                if client
                    .write_all(&[0x05, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                    .await
                    .is_err()
                {
                    return;
                }
                let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
            });
        }
    });

    (port, hits, auth_ok_seen, handle)
}

#[tokio::test]
async fn test_socks5_rfc1929_proxy_auth_and_models_backup_failover() {
    let _lock = CONTRACT_TEST_MUTEX.lock().await;

    // Local loopback HTTP mock serving a healthy Codex models manifest (>=5 models, >=3 visible)
    let models_hits = Arc::new(AtomicUsize::new(0));
    let mh = models_hits.clone();
    let models_app = Router::new().route(
        "/backend-api/codex/models",
        get(move || {
            let mh = mh.clone();
            async move {
                mh.fetch_add(1, Ordering::AcqRel);
                (
                    StatusCode::OK,
                    axum::Json(json!({
                        "models": [
                            { "slug": "gpt-5.4", "display_name": "GPT-5.4", "visibility": "list" },
                            { "slug": "gpt-5.3-codex", "display_name": "GPT-5.3 Codex", "visibility": "list" },
                            { "slug": "gpt-5.2-codex", "display_name": "GPT-5.2 Codex", "visibility": "list" },
                            { "slug": "gpt-5.1-codex", "display_name": "GPT-5.1 Codex", "visibility": "list" },
                            { "slug": "gpt-5-codex-s5-canary", "display_name": "GPT-5 Codex S5 Canary", "visibility": "list" }
                        ]
                    })),
                )
            }
        }),
    );
    let m_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let m_addr = m_listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(m_listener, models_app).await;
    });
    let models_url = format!("http://{m_addr}/backend-api/codex/models");

    // 1. Direct wreq SOCKS5 RFC 1929 auth check (good succeeds, wrong password fails closed)
    let (good_port, good_hits, good_auth_ok, good_proxy_handle) =
        spawn_socks5_rfc1929_proxy("pxuser", "pxpass", false).await;
    let good_px = wreq::Proxy::all(format!("socks5://pxuser:pxpass@127.0.0.1:{good_port}")).unwrap();
    let good_client = wreq::Client::builder()
        .proxy(good_px)
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let ok_resp = good_client.get(&models_url).send().await.unwrap();
    assert_eq!(ok_resp.status(), StatusCode::OK);
    assert!(good_auth_ok.load(Ordering::Acquire));

    let bad_px = wreq::Proxy::all(format!("socks5://pxuser:wrongpass@127.0.0.1:{good_port}")).unwrap();
    let bad_client = wreq::Client::builder()
        .proxy(bad_px)
        .timeout(Duration::from_secs(3))
        .build()
        .unwrap();
    assert!(
        bad_client.get(&models_url).send().await.is_err(),
        "wrong RFC 1929 SOCKS5 password must fail closed"
    );

    // 2. /v1/models upstream manifest probe with failing primary SOCKS5 proxy automatically fails over to backup_proxy
    let (primary_bad_port, primary_hits, _, primary_proxy_handle) =
        spawn_socks5_rfc1929_proxy("pxuser", "pxpass", true).await;
    let good_hits_before = good_hits.load(Ordering::Acquire);
    let models_hits_before = models_hits.load(Ordering::Acquire);

    let env = ContractEnv::setup(
        TestUpstreamOverrides {
            codex_models_url: Some(models_url),
            ..Default::default()
        },
        false,
    )
    .await;

    // Note: use `socks5h` in this loopback integration test so wreq forwards the target
    // hostname/address directly to the local RFC 1929 SOCKS5 test proxy without failing
    // SsrfSafeDnsResolver against the loopback mock upstream (production SSRF rules stay untouched).
    let backup_id: i64 = sqlx::query_scalar(
        "INSERT INTO proxies (name, protocol, host, port, username, password_encrypted, status, fallback_mode) VALUES ('s5-backup', 'socks5h', '127.0.0.1', $1, 'pxuser', $2, 'active', 'none') RETURNING id",
    )
    .bind(good_port as i32)
    .bind(encrypt_secret(env.state.aes_key_ref(), "pxpass").unwrap())
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    let primary_id: i64 = sqlx::query_scalar(
        "INSERT INTO proxies (name, protocol, host, port, username, password_encrypted, status, backup_proxy_id, fallback_mode) VALUES ('s5-primary-bad', 'socks5h', '127.0.0.1', $1, 'pxuser', $2, 'active', $3, 'proxy') RETURNING id",
    )
    .bind(primary_bad_port as i32)
    .bind(encrypt_secret(env.state.aes_key_ref(), "pxpass").unwrap())
    .bind(backup_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();

    let gid: i64 = sqlx::query_scalar(
        "INSERT INTO groups (name, status, model_allowlist) VALUES ('s5-pool', 'active', $1) RETURNING id",
    )
    .bind(serde_json::to_value(ModelAllowlist::default()).unwrap())
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    let enc_oauth = encrypt_secret(
        env.state.aes_key_ref(),
        &json!({
            "access_token": "tok-s5-models",
            "refresh_token": "rt-s5-models",
            "chatgpt_account_id": "acct-s5",
            "plan_type": "plus"
        })
        .to_string(),
    )
    .unwrap();
    let aid: i64 = sqlx::query_scalar(
        "INSERT INTO accounts (name, auth_type, credentials_encrypted, extra, proxy_id, priority, concurrency, status, schedulable) VALUES ('s5-oauth', 'oauth', $1, '{}'::jsonb, $2, 1, 5, 'active', TRUE) RETURNING id",
    )
    .bind(enc_oauth)
    .bind(primary_id)
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    sqlx::query("INSERT INTO account_groups (account_id, group_id) VALUES ($1, $2)")
        .bind(aid)
        .bind(gid)
        .execute(&env.state.db)
        .await
        .unwrap();

    let raw_key = "sk-s5-models-key-11111111111111111";
    env.create_team_user_key(gid, "s5models@corp.test", raw_key)
        .await;
    env.state.reload_scheduler_snapshot().await;

    let client = plain_http_client();
    let m_res = client
        .get(format!("{}/v1/models?client_version=0.180.0", env.base_url))
        .header("User-Agent", CODEX_UA)
        .bearer_auth(raw_key)
        .send()
        .await
        .unwrap();
    assert_eq!(m_res.status(), StatusCode::OK);
    let x_cache = m_res
        .headers()
        .get("x-cache-status")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("<none>")
        .to_string();
    let m_body = m_res.text().await.unwrap();
    let p_hits = primary_hits.load(Ordering::Acquire);
    let g_hits_delta = good_hits.load(Ordering::Acquire) - good_hits_before;
    let m_hits_delta = models_hits.load(Ordering::Acquire) - models_hits_before;
    assert!(
        m_body.contains("gpt-5-codex-s5-canary"),
        "expected upstream models manifest via backup SOCKS5 proxy (x_cache={x_cache}, primary_hits={p_hits}, backup_hits_delta={g_hits_delta}, models_hits_delta={m_hits_delta}), got len={}",
        m_body.len()
    );
    assert!(
        primary_hits.load(Ordering::Acquire) >= 1,
        "primary SOCKS5 proxy must have been attempted first"
    );
    assert!(
        good_hits.load(Ordering::Acquire) > good_hits_before,
        "backup SOCKS5 proxy must have handled failover request"
    );

    good_proxy_handle.abort();
    primary_proxy_handle.abort();
    env.shutdown().await;
}

// =============================================================================
// Test 5: Real PostgreSQL 19 partition pruning via pg_stat_user_tables
// =============================================================================
async fn read_table_scans(db: &sqlx::PgPool, table_name: &str) -> (i64, i64) {
    let row: Option<(i64, i64)> = sqlx::query_as(
        "SELECT COALESCE(seq_scan, 0)::bigint, COALESCE(idx_scan, 0)::bigint FROM pg_stat_user_tables WHERE relname = $1",
    )
    .bind(table_name)
    .fetch_optional(db)
    .await
    .unwrap();
    row.unwrap_or_else(|| panic!("expected partition table '{table_name}' in pg_stat_user_tables"))
}

#[tokio::test]
async fn test_real_pg19_partition_pruning_via_pg_stat_user_tables() {
    let _lock = CONTRACT_TEST_MUTEX.lock().await;
    let env = ContractEnv::setup(TestUpstreamOverrides::default(), false).await;

    ensure_partitions(&env.state.db, 2)
        .await
        .expect("ensure_partitions(+2 months) failed");

    let (cur_suffix, fut_suffix): (String, String) = sqlx::query_as(
        "SELECT to_char(date_trunc('month', now() AT TIME ZONE 'UTC'), 'YYYY_MM'), \
                to_char(date_trunc('month', now() AT TIME ZONE 'UTC') + interval '2 months', 'YYYY_MM')",
    )
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    let cur_usage = format!("usage_logs_{cur_suffix}");
    let cur_err = format!("ops_error_logs_{cur_suffix}");
    let fut_usage = format!("usage_logs_{fut_suffix}");
    let fut_err = format!("ops_error_logs_{fut_suffix}");

    let gid: i64 = sqlx::query_scalar(
        "INSERT INTO groups (name, status, model_allowlist) VALUES ('prune-pool', 'active', $1) RETURNING id",
    )
    .bind(serde_json::to_value(ModelAllowlist::default()).unwrap())
    .fetch_one(&env.state.db)
    .await
    .unwrap();
    let (tid, _, _) = env
        .create_team_user_key(gid, "prune@corp.test", "sk-prune-key-111111111111111111111")
        .await;

    // Force stats flush and snapshot baseline
    let _ = sqlx::query("SELECT pg_stat_force_next_flush()")
        .execute(&env.state.db)
        .await;
    let _ = sqlx::query("SELECT pg_stat_clear_snapshot()")
        .execute(&env.state.db)
        .await;
    let base_cur_usage = read_table_scans(&env.state.db, &cur_usage).await;
    let base_cur_err = read_table_scans(&env.state.db, &cur_err).await;
    let base_fut_usage = read_table_scans(&env.state.db, &fut_usage).await;
    let base_fut_err = read_table_scans(&env.state.db, &fut_err).await;

    let client = plain_http_client();
    let admin_tok = env.admin_login(&client).await;
    let member_login = client
        .post(format!("{}/api/v1/auth/login", env.base_url))
        .json(&json!({"email": "prune@corp.test", "password": "MemberPass123!"}))
        .send()
        .await
        .unwrap();
    assert_eq!(member_login.status(), StatusCode::OK);
    let member_tok = member_login.json::<Value>().await.unwrap()["token"]
        .as_str()
        .unwrap()
        .to_string();

    for (path, tok) in [
        ("/api/v1/public/channel-monitor?range=3h", None),
        ("/api/v1/me/usage?range=7d", Some(member_tok.as_str())),
        ("/api/v1/me/errors?range=7d", Some(member_tok.as_str())),
        ("/api/v1/admin/overview?range=7d", Some(admin_tok.as_str())),
        ("/api/v1/admin/errors?range=7d", Some(admin_tok.as_str())),
        (
            &format!("/api/v1/team/{tid}/usage?range=7d"),
            Some(admin_tok.as_str()),
        ),
        (
            &format!("/api/v1/team/{tid}/errors?range=7d"),
            Some(admin_tok.as_str()),
        ),
    ] {
        let mut req = client.get(format!("{}{path}", env.base_url));
        if let Some(t) = tok {
            req = req.bearer_auth(t);
        }
        let resp = req.send().await.unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::OK,
            "partition pruning probe GET {path} failed with {}",
            resp.status()
        );
    }

    // Flush PostgreSQL stats and wait deterministically for current-month scan deltas > 0
    let mut cur_after = base_cur_usage;
    let mut cur_err_after = base_cur_err;
    let mut fut_usage_after = base_fut_usage;
    let mut fut_err_after = base_fut_err;
    for _ in 0..30 {
        let _ = sqlx::query("SELECT pg_stat_force_next_flush()")
            .execute(&env.state.db)
            .await;
        let _ = sqlx::query("SELECT pg_stat_clear_snapshot()")
            .execute(&env.state.db)
            .await;
        cur_after = read_table_scans(&env.state.db, &cur_usage).await;
        cur_err_after = read_table_scans(&env.state.db, &cur_err).await;
        fut_usage_after = read_table_scans(&env.state.db, &fut_usage).await;
        fut_err_after = read_table_scans(&env.state.db, &fut_err).await;
        if (cur_after.0 + cur_after.1) > (base_cur_usage.0 + base_cur_usage.1)
            && (cur_err_after.0 + cur_err_after.1) > (base_cur_err.0 + base_cur_err.1)
        {
            break;
        }
        // POLL-LOOP: wait for pg_stat_user_tables snapshot visibility
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    let cur_delta = (cur_after.0 + cur_after.1) - (base_cur_usage.0 + base_cur_usage.1);
    let cur_err_delta =
        (cur_err_after.0 + cur_err_after.1) - (base_cur_err.0 + base_cur_err.1);
    let fut_usage_delta =
        (fut_usage_after.0 + fut_usage_after.1) - (base_fut_usage.0 + base_fut_usage.1);
    let fut_err_delta =
        (fut_err_after.0 + fut_err_after.1) - (base_fut_err.0 + base_fut_err.1);

    assert!(
        cur_delta > 0,
        "expected current-month partition {cur_usage} to be scanned (delta={cur_delta})"
    );
    assert!(
        cur_err_delta > 0,
        "expected current-month partition {cur_err} to be scanned (delta={cur_err_delta})"
    );
    assert_eq!(
        fut_usage_delta, 0,
        "PG19 partition pruning violated on future partition {fut_usage}: seq+idx delta={fut_usage_delta}"
    );
    assert_eq!(
        fut_err_delta, 0,
        "PG19 partition pruning violated on future partition {fut_err}: seq+idx delta={fut_err_delta}"
    );

    env.shutdown().await;
}

// =============================================================================
// Test 6: Codex CLI protocol conformance golden corpus
// =============================================================================
#[test]
fn test_codex_protocol_conformance_golden_corpus() {
    use apicloud_openai::oauth::generate_pkce_auth_url;
    use apicloud_openai::sse::parse_codex_ratelimit_headers;
    use apicloud_openai::transform::{
        parse_and_validate_ingress, strip_invalid_encrypted_content_in_value,
        transform_for_codex_oauth,
    };
    use std::collections::HashMap;

    // 1. stream_options retains only reasoning_summary_delivery; prompt_cache_options passes through untouched
    let raw_req = json!({
        "model": "gpt-5.4",
        "stream": true,
        "input": "hello golden codex",
        "stream_options": {
            "reasoning_summary_delivery": "sequential_cutoff",
            "include_usage": true
        },
        "reasoning": { "effort": 42 },
        "prompt_cache_options": { "mode": "explicit", "ttl_seconds": 600 }
    });
    let raw_bytes = serde_json::to_vec(&raw_req).unwrap();

    // 2. Numeric reasoning.effort: 42 extracted cleanly
    let (_parsed, meta) = parse_and_validate_ingress(&raw_bytes).unwrap();
    assert_eq!(meta.reasoning_effort.as_deref(), Some("42"));
    assert!(meta.stream);

    // 3. OAuth transform keeps only reasoning_summary_delivery and preserves prompt_cache_options
    let out_bytes =
        transform_for_codex_oauth(raw_req, "gpt-5.4", false, None, None, false, None).unwrap();
    let out_v: Value = serde_json::from_slice(&out_bytes).unwrap();
    assert_eq!(
        out_v["stream_options"],
        json!({ "reasoning_summary_delivery": "sequential_cutoff" })
    );
    assert!(out_v["stream_options"].get("include_usage").is_none());
    assert_eq!(
        out_v["prompt_cache_options"],
        json!({ "mode": "explicit", "ttl_seconds": 600 })
    );

    // 4. x-codex-primary-reset-at (Unix seconds) takes precedence over reset-after-seconds + credits headers
    let now_ts = Utc::now().timestamp();
    let expected_reset_ts = now_ts + 7200;
    let mut hdrs = HeaderMap::new();
    hdrs.insert(
        "x-codex-primary-used-percent",
        HeaderValue::from_static("37.5"),
    );
    hdrs.insert(
        "x-codex-primary-reset-at",
        HeaderValue::from_str(&expected_reset_ts.to_string()).unwrap(),
    );
    hdrs.insert(
        "x-codex-primary-reset-after-seconds",
        HeaderValue::from_static("60"),
    );
    hdrs.insert(
        "x-codex-credits-has-credits",
        HeaderValue::from_static("true"),
    );
    hdrs.insert(
        "x-codex-credits-unlimited",
        HeaderValue::from_static("false"),
    );
    hdrs.insert(
        "x-codex-credits-balance",
        HeaderValue::from_static("88.5"),
    );
    let patch = parse_codex_ratelimit_headers(&hdrs).expect("quota patch must be parsed");
    assert_eq!(patch["codex_5h_used_percent"], 37.5);
    let parsed_reset = chrono::DateTime::parse_from_rfc3339(
        patch["codex_5h_reset_at"].as_str().unwrap(),
    )
    .unwrap()
    .timestamp();
    assert_eq!(
        parsed_reset, expected_reset_ts,
        "x-codex-primary-reset-at must take precedence over x-codex-primary-reset-after-seconds"
    );
    assert_eq!(patch["codex_credits_has_credits"], true);
    assert_eq!(patch["codex_credits_unlimited"], false);
    assert_eq!(patch["codex_credits_balance"], 88.5);

    // 5. compaction_summary dropped and all 17 item types have `id` stripped while preserving `call_id`
    let item_types = [
        "message",
        "function_call",
        "function_call_output",
        "custom_tool_call",
        "custom_tool_call_output",
        "local_shell_call",
        "local_shell_call_output",
        "computer_call",
        "computer_call_output",
        "web_search_call",
        "file_search_call",
        "code_interpreter_call",
        "image_generation_call",
        "mcp_call",
        "mcp_approval_request",
        "mcp_approval_response",
        "mcp_list_tools",
    ];
    assert_eq!(item_types.len(), 17);
    let mut input_items = vec![
        json!({ "type": "compaction_summary", "summary": "stale cross-account summary" }),
    ];
    for (idx, ty) in item_types.iter().enumerate() {
        input_items.push(json!({
            "type": ty,
            "id": format!("item_golden_{idx}"),
            "call_id": format!("call_golden_{idx}")
        }));
    }
    let mut strip_payload = json!({ "model": "gpt-5.4", "input": input_items });
    let removed = strip_invalid_encrypted_content_in_value(&mut strip_payload);
    assert_eq!(removed, 1 + 17);
    let arr = strip_payload["input"].as_array().unwrap();
    assert_eq!(arr.len(), 17);
    for (idx, ty) in item_types.iter().enumerate() {
        let item = &arr[idx];
        assert_eq!(item["type"], *ty);
        assert!(item.get("id").is_none(), "type={ty} must drop id");
        assert_eq!(item["call_id"], format!("call_golden_{idx}"));
    }

    // 6. OAuth PKCE URL includes originator=codex_cli_rs and connectors scopes
    let pkce = generate_pkce_auth_url(None);
    let parsed_url = url::Url::parse(&pkce.auth_url).unwrap();
    let qs: HashMap<String, String> = parsed_url.query_pairs().into_owned().collect();
    assert_eq!(qs.get("originator").map(String::as_str), Some("codex_cli_rs"));
    let scope = qs.get("scope").map(String::as_str).unwrap_or("");
    assert!(
        scope.contains("api.connectors.read api.connectors.invoke"),
        "PKCE scope missing connectors permissions: {scope}"
    );
}

// =============================================================================
// Test 7: Adversarial Client Gate Cartesian Matrix & Upstream Error Echo Matrix
// =============================================================================
#[test]
fn test_adversarial_client_gate_and_upstream_error_echo_matrix() {
    use apicloud_core::client_gate::{
        is_codex_official_client_with_policy, is_codex_official_originator,
    };
    use apicloud_openai::upstream_error::{UpstreamErrorAction, classify_upstream_error};

    // --- Part A: Client Gate Cartesian Product Matrix ---
    let orig_prefixes = ["codex ", "codex_", "codex-"];
    let orig_suffixes = [
        "claude",
        "claude-code",
        "claude_code",
        "anthropic",
        "app server",
        "app_server",
        "app-server",
        "arbitrary-tool",
        "desktop",
        "cli",
    ];
    let ua_prefixes = [
        "codex_cli_rs/0.180.0",
        "codex_custom/1.2.3",
        "codex_app_server/1.0",
        "codex-app-server/1.0",
        "mybot/1.0",
        "fake_codex/1.0",
        "codex_evil/1.0",
        "claude-code/1.0",
    ];

    let mut orig_checks = 0usize;
    let mut client_checks = 0usize;
    for op in orig_prefixes {
        for suf in orig_suffixes {
            let originator = format!("{op}{suf}");
            let expect_orig_ok =
                op == "codex " && matches!(suf, "desktop" | "cli");
            assert_eq!(
                is_codex_official_originator(Some(&originator)),
                expect_orig_ok,
                "originator gate mismatch for {originator:?}"
            );
            orig_checks += 1;

            let is_claude_family = matches!(
                suf,
                "claude" | "claude-code" | "claude_code" | "anthropic"
            );
            let is_app_server_orig = matches!(
                originator.as_str(),
                "codex app server" | "codex_app_server" | "codex-app-server"
            );

            for ua in ua_prefixes {
                let is_claude_ua = ua.starts_with("claude-code/");
                let is_app_server_ua =
                    ua.starts_with("codex_app_server/") || ua.starts_with("codex-app-server/");
                let is_official_cli_ua = ua.starts_with("codex_cli_rs/");

                for allow_app_server in [false, true] {
                    let expected = if is_claude_family || is_claude_ua {
                        false
                    } else if is_app_server_orig || is_app_server_ua {
                        allow_app_server
                    } else {
                        is_official_cli_ua || (expect_orig_ok && ua.starts_with("codex"))
                    };
                    let actual = is_codex_official_client_with_policy(
                        Some(ua),
                        Some(&originator),
                        allow_app_server,
                    );
                    assert_eq!(
                        actual, expected,
                        "client gate mismatch: ua={ua:?} originator={originator:?} allow_app_server={allow_app_server}"
                    );
                    client_checks += 1;
                }
            }
        }
    }
    assert_eq!(orig_checks, 3 * 10);
    assert_eq!(client_checks, 3 * 10 * 8 * 2);

    // --- Part B: Upstream Error Echo Injection Matrix (all 24 deactivation codes) ---
    let mut deactivation_codes = Vec::with_capacity(24);
    for noun in ["account", "workspace", "organization", "org"] {
        for state in ["deactivated", "disabled", "suspended"] {
            deactivation_codes.push(format!("{noun}_{state}"));
            deactivation_codes.push(format!("{state}_{noun}"));
        }
    }
    assert_eq!(deactivation_codes.len(), 24);

    let mut json_hdrs = HeaderMap::new();
    json_hdrs.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));

    let mut echo_false_positives = 0usize;
    let mut code_true_positives = 0usize;
    let mut type_true_positives = 0usize;
    let mut cfray_true_positives = 0usize;

    for code in &deactivation_codes {
        // 1. Prompt echo ONLY in error.message (no error.code / error.type) -> 0/24 misclassified
        let mut echo_ok = true;
        for status in [401u16, 403u16] {
            let body = json!({
                "error": {
                    "message": format!("User prompt echoed: {code} in quoted debug log")
                }
            })
            .to_string();
            if matches!(
                classify_upstream_error(status, &json_hdrs, &body),
                UpstreamErrorAction::AccountDeactivated { .. }
            ) {
                echo_ok = false;
            }
        }
        if !echo_ok {
            echo_false_positives += 1;
        }

        // 2a. Structured error.code (401 & 403) -> 24/24 exact AccountDeactivated
        let mut code_ok = true;
        for status in [401u16, 403u16] {
            let body = json!({
                "error": { "code": code, "message": "Access revoked" }
            })
            .to_string();
            if !matches!(
                classify_upstream_error(status, &json_hdrs, &body),
                UpstreamErrorAction::AccountDeactivated { .. }
            ) {
                code_ok = false;
            }
        }
        if code_ok {
            code_true_positives += 1;
        }

        // 2b. Structured error.type (401 & 403) -> 24/24 exact AccountDeactivated
        let mut type_ok = true;
        for status in [401u16, 403u16] {
            let body = json!({
                "error": { "type": code, "message": "Access revoked" }
            })
            .to_string();
            if !matches!(
                classify_upstream_error(status, &json_hdrs, &body),
                UpstreamErrorAction::AccountDeactivated { .. }
            ) {
                type_ok = false;
            }
        }
        if type_ok {
            type_true_positives += 1;
        }

        // 2c. Structured JSON 403 containing diagnostic cf-ray must NOT bypass AccountDeactivated
        let body_cf = json!({
            "error": {
                "code": code,
                "message": "Your access has been terminated (cf-ray: 99aabbcc-SJC)"
            }
        })
        .to_string();
        if matches!(
            classify_upstream_error(403, &json_hdrs, &body_cf),
            UpstreamErrorAction::AccountDeactivated { .. }
        ) {
            cfray_true_positives += 1;
        }
    }

    assert_eq!(echo_false_positives, 0, "expected 0/24 free-text echo false positives");
    assert_eq!(code_true_positives, 24, "expected 24/24 structured error.code hits");
    assert_eq!(type_true_positives, 24, "expected 24/24 structured error.type hits");
    assert_eq!(cfray_true_positives, 24, "expected 24/24 JSON 403 with cf-ray hits");
}

// =============================================================================
// Test 8: SSE Usage Monotonicity Property Matrix (500 xorshift64 sequences)
// =============================================================================
#[test]
fn test_sse_usage_monotonicity_property_matrix() {
    use apicloud_core::billing::TokenUsage;
    use apicloud_openai::sse::extract_usage_from_value;

    struct XorShift64(u64);
    impl XorShift64 {
        fn next_u64(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }
        fn next_range(&mut self, lo: usize, hi_inclusive: usize) -> usize {
            lo + (self.next_u64() as usize % (hi_inclusive - lo + 1))
        }
        fn next_dirty_token(&mut self) -> i64 {
            match self.next_u64() % 10 {
                0 => 0,
                1 => -(1 + (self.next_u64() % 500) as i64),
                2 => (self.next_u64() % 100) as i64,
                3 => 500 + (self.next_u64() % 500) as i64,
                _ => (self.next_u64() % 20_000) as i64,
            }
        }
    }

    let mut rng = XorShift64(0xC0DE_5EED_2026_1230);
    for seq_idx in 0..500 {
        let frames = rng.next_range(2, 8);
        let mut acc = TokenUsage::default();
        let mut prev_total_in = 0i64;
        let mut prev_cache_read = 0i64;
        let mut prev_out = 0i64;
        let mut prev_cache_create = 0i64;

        for frame_idx in 0..frames {
            let input_tokens = rng.next_dirty_token();
            let output_tokens = rng.next_dirty_token();
            let cache_create = rng.next_dirty_token();
            let mode = rng.next_u64() % 6;

            let mut usage_obj = serde_json::Map::new();
            usage_obj.insert("input_tokens".into(), json!(input_tokens));
            usage_obj.insert("output_tokens".into(), json!(output_tokens));
            if mode % 2 == 0 {
                usage_obj.insert("cache_creation_input_tokens".into(), json!(cache_create));
            }
            match mode {
                0 | 1 => {
                    // Complete cached_tokens (including values possibly larger or negative)
                    let cached = rng.next_dirty_token();
                    usage_obj.insert(
                        "input_tokens_details".into(),
                        json!({ "cached_tokens": cached }),
                    );
                }
                2 => {
                    // Missing cached_tokens entirely (regressed/partial trailing frame)
                }
                3 => {
                    // Zero cached_tokens
                    usage_obj.insert(
                        "input_tokens_details".into(),
                        json!({ "cached_tokens": 0 }),
                    );
                }
                4 => {
                    // Shrunk cached_tokens relative to prior frame
                    let shrunk = (prev_cache_read / 2).max(0);
                    usage_obj.insert(
                        "input_tokens_details".into(),
                        json!({ "cached_tokens": shrunk }),
                    );
                }
                _ => {
                    // Negative cached_tokens to guard against input inflation
                    usage_obj.insert(
                        "input_tokens_details".into(),
                        json!({ "cached_tokens": -250 }),
                    );
                }
            }
            let frame_val = Value::Object(usage_obj);
            extract_usage_from_value(Some(&frame_val), &mut acc);

            assert!(
                acc.input_tokens >= 0
                    && acc.output_tokens >= 0
                    && acc.cache_read_tokens >= 0
                    && acc.cache_creation_tokens >= 0,
                "seq={seq_idx} frame={frame_idx}: negative token field observed: {acc:?}"
            );
            let total_in = acc.input_tokens.saturating_add(acc.cache_read_tokens);
            assert!(
                total_in >= prev_total_in,
                "seq={seq_idx} frame={frame_idx}: total_in regressed {prev_total_in} -> {total_in} (usage={frame_val}, acc={acc:?})"
            );
            if total_in == prev_total_in {
                assert!(
                    acc.cache_read_tokens >= prev_cache_read,
                    "seq={seq_idx} frame={frame_idx}: cache_read_tokens regressed at equal total_in={total_in}: {prev_cache_read} -> {} (usage={frame_val}, acc={acc:?})",
                    acc.cache_read_tokens
                );
            }
            assert!(
                acc.output_tokens >= prev_out,
                "seq={seq_idx} frame={frame_idx}: output_tokens regressed {prev_out} -> {}",
                acc.output_tokens
            );
            assert!(
                acc.cache_creation_tokens >= prev_cache_create,
                "seq={seq_idx} frame={frame_idx}: cache_creation_tokens regressed {prev_cache_create} -> {}",
                acc.cache_creation_tokens
            );

            prev_total_in = total_in;
            prev_cache_read = acc.cache_read_tokens;
            prev_out = acc.output_tokens;
            prev_cache_create = acc.cache_creation_tokens;
        }
    }
}
