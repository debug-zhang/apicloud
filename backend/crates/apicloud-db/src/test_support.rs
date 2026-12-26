use apicloud_core::crypto::{derive_aes_key, encrypt_secret, generate_api_key};
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use tokio::sync::Mutex;

static MIGRATIONS_READY: AtomicBool = AtomicBool::new(false);
static MIGRATIONS_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
static DB_SERIAL_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
static UNIQUE_SEQ: AtomicI64 = AtomicI64::new(1);

pub fn db_serial_lock() -> &'static Mutex<()> {
    DB_SERIAL_LOCK.get_or_init(|| Mutex::new(()))
}

pub fn unique_tag(prefix: &str) -> String {
    let seq = UNIQUE_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{prefix}_{}_{seq}", std::process::id())
}

pub fn assert_safe_db_url(db_url: &str) {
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
        "Refusing to run apicloud-db tests against default database '{db_name}' (F-055). Set TEST_DATABASE_URL to an isolated DB (e.g. .../apicloud_test_db1)."
    );
}

pub fn test_db_url() -> String {
    let url = std::env::var("TEST_DATABASE_URL")
        .expect("TEST_DATABASE_URL must be explicitly set for apicloud-db tests");
    assert_safe_db_url(&url);
    url
}

/// Create a fresh PgPool bound to the current `#[tokio::test]` runtime (avoids cross-runtime shutdown errors)
/// while running migrations idempotently once per test process.
pub async fn test_db_pool() -> PgPool {
    let url = test_db_url();
    let pool = PgPoolOptions::new()
        .max_connections(5)
        .connect(&url)
        .await
        .expect("connect TEST_DATABASE_URL");
    if !MIGRATIONS_READY.load(Ordering::Acquire) {
        let _g = MIGRATIONS_LOCK.get_or_init(|| Mutex::new(())).lock().await;
        if !MIGRATIONS_READY.load(Ordering::Acquire) {
            crate::migrations::run_migrations(&pool)
                .await
                .expect("run migrations on test DB");
            MIGRATIONS_READY.store(true, Ordering::Release);
        }
    }
    pool
}

pub async fn closed_db_pool() -> PgPool {
    let url = test_db_url();
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await
        .expect("connect for closed pool");
    pool.close().await;
    pool
}

pub struct SeedEntities {
    pub group_id: i64,
    pub team_id: i64,
    pub user_id: i64,
    pub api_key_id: i64,
    pub key_hash: [u8; 32],
    pub proxy_id: i64,
    pub account_id: i64,
    pub aes_key: [u8; 32],
}

pub async fn seed_basic_entities(pool: &PgPool, tag: &str) -> SeedEntities {
    let aes_key = derive_aes_key("apicloud-db-unit-test-aes-key-32bytes");
    let group_id: i64 = sqlx::query_scalar(
        "INSERT INTO groups (name, description) VALUES ($1, 'unit test group') RETURNING id",
    )
    .bind(format!("grp_{tag}"))
    .fetch_one(pool)
    .await
    .expect("insert group");

    let team_id: i64 = sqlx::query_scalar(
        "INSERT INTO teams (name, slug, status, default_group_id) VALUES ($1, $2, 'active', $3) RETURNING id",
    )
    .bind(format!("team_{tag}"))
    .bind(format!("slug-{tag}").to_ascii_lowercase().replace('_', "-"))
    .bind(group_id)
    .fetch_one(pool)
    .await
    .expect("insert team");

    sqlx::query("INSERT INTO team_groups (team_id, group_id) VALUES ($1, $2)")
        .bind(team_id)
        .bind(group_id)
        .execute(pool)
        .await
        .expect("insert team_groups");

    let email = format!("u.{}@test.example.com", tag.to_ascii_lowercase().replace('_', "."));
    let user_id: i64 = sqlx::query_scalar(
        "INSERT INTO users (email, username, password_hash, role, status, quota_limit_7d) VALUES ($1, $2, 'hash', 'member', 'active', 100) RETURNING id",
    )
    .bind(&email)
    .bind(format!("user_{tag}"))
    .fetch_one(pool)
    .await
    .expect("insert user");

    sqlx::query(
        "INSERT INTO team_members (team_id, user_id, team_role, join_status) VALUES ($1, $2, 'member', 'active')",
    )
    .bind(team_id)
    .bind(user_id)
    .execute(pool)
    .await
    .expect("insert team_members");

    let (_full, key_hash, key_prefix, key_last4) = generate_api_key("sk-");
    let api_key_id: i64 = sqlx::query_scalar(
        "INSERT INTO api_keys (user_id, group_id, name, key_hash, key_prefix, key_last4, status) VALUES ($1, $2, $3, $4, $5, $6, 'active') RETURNING id",
    )
    .bind(user_id)
    .bind(group_id)
    .bind(format!("key_{tag}"))
    .bind(key_hash.as_slice())
    .bind(&key_prefix)
    .bind(&key_last4)
    .fetch_one(pool)
    .await
    .expect("insert api_key");

    let enc_pw = encrypt_secret(&aes_key, "proxy-pass-123").unwrap();
    let proxy_id: i64 = sqlx::query_scalar(
        "INSERT INTO proxies (name, protocol, host, port, username, password_encrypted, status) VALUES ($1, 'http', '203.0.113.10', 8080, 'puser', $2, 'active') RETURNING id",
    )
    .bind(format!("proxy_{tag}"))
    .bind(&enc_pw)
    .fetch_one(pool)
    .await
    .expect("insert proxy");

    let enc_creds =
        encrypt_secret(&aes_key, r#"{"api_key":"sk-upstream-test","plan_type":"pro"}"#).unwrap();
    let account_id: i64 = sqlx::query_scalar(
        "INSERT INTO accounts (name, auth_type, status, credentials_encrypted, proxy_id, priority, concurrency) VALUES ($1, 'oauth', 'active', $2, $3, 2, 6) RETURNING id",
    )
    .bind(format!("acc_{tag}"))
    .bind(&enc_creds)
    .bind(proxy_id)
    .fetch_one(pool)
    .await
    .expect("insert account");

    sqlx::query("INSERT INTO account_groups (account_id, group_id) VALUES ($1, $2)")
        .bind(account_id)
        .bind(group_id)
        .execute(pool)
        .await
        .expect("insert account_groups");

    SeedEntities {
        group_id,
        team_id,
        user_id,
        api_key_id,
        key_hash,
        proxy_id,
        account_id,
        aes_key,
    }
}
