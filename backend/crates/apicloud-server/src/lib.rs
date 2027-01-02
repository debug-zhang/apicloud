pub mod auth;
pub mod http_error;
pub mod routes;
pub mod state;

use apicloud_core::budget::BodyMemoryBudget;
use apicloud_core::config::BootstrapConfig;
use apicloud_core::crypto::derive_aes_key;
use apicloud_core::pricing::PricingCatalog;
use apicloud_core::validation::normalize_and_validate_email;
use apicloud_db::batcher::SettlementBatcher;
use apicloud_db::migrations::run_migrations;
use apicloud_db::partitions::{ensure_partitions, spawn_partition_maintainer};
use apicloud_db::repos::{
    auto_pause_expired_accounts, cleanup_stale_tables, load_model_pricing_overrides,
    load_or_create_secret, load_runtime_settings, load_scheduler_pool_data, set_account_error,
};
use apicloud_openai::oauth::OAuthRefreshReason;
use apicloud_openai::pool::UpstreamClientPool;
use apicloud_openai::ws::UpstreamWsPool;
use apicloud_redis::cache::{
    GatewayCaches, InvalidationEvent, spawn_pubsub_listener_with_resync,
};
use apicloud_redis::client::RedisPool;
use apicloud_scheduler::ewma::EwmaTracker;
use apicloud_scheduler::scheduler::AccountScheduler;
use apicloud_scheduler::snapshot::{SchedulerPoolSnapshot, SnapshotStore};
use arc_swap::ArcSwap;
use axum::extract::{ConnectInfo, DefaultBodyLimit, State};
use axum::http::{HeaderName, HeaderValue, Method, StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use dashmap::DashMap;
use rand::Rng;
use serde_json::json;
use sqlx::Executor;
use sqlx::postgres::PgPoolOptions;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64};
use std::time::{Duration, Instant};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tower_http::compression::CompressionLayer;
use tower_http::cors::{AllowOrigin, CorsLayer};
use tower_http::services::{ServeDir, ServeFile};
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::prelude::*;
use zeroize::Zeroizing;

use crate::auth::hash_password;
pub use crate::auth::peer_is_trusted_proxy;
use crate::routes::{
    admin_routes, auth_routes, gateway_routes, member_routes, public_routes, team_routes,
};
use crate::state::{AppState, OAuthRefreshOutcome, TestUpstreamOverrides};

/// Built-in container healthcheck (`apicloud healthcheck`) with bounded 2.5s total deadline,
/// looped status-line reads (handles TCP short reads), and strict host/port resolution (R2-208).
pub fn run_builtin_healthcheck(host: &str, port: &str) -> i32 {
    use std::io::{Read, Write};
    use std::net::TcpStream;

    let Ok(port_num) = port.trim().parse::<u16>() else {
        return 1;
    };
    if port_num == 0 {
        return 1;
    }
    let connect_host = match host.trim() {
        "" | "0.0.0.0" | "::" | "[::]" => "127.0.0.1",
        h => h.trim_start_matches('[').trim_end_matches(']'),
    };
    let Ok(ip) = connect_host.parse::<std::net::IpAddr>() else {
        return 1;
    };
    let sock_addr = SocketAddr::new(ip, port_num);
    let deadline = Instant::now() + Duration::from_millis(2400);

    let Ok(mut stream) = TcpStream::connect_timeout(&sock_addr, Duration::from_millis(800)) else {
        return 1;
    };
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return 1;
    }
    let _ = stream.set_read_timeout(Some(remaining));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));

    let req = format!(
        "GET /health HTTP/1.1\r\nHost: localhost:{port_num}\r\nConnection: close\r\n\r\n"
    );
    if stream.write_all(req.as_bytes()).is_err() {
        return 1;
    }

    // Loop until full HTTP status line `\r\n` is read or total deadline expires (R2-208).
    let mut buf = Vec::with_capacity(256);
    let mut tmp = [0u8; 128];
    while buf.len() < 256 {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return 1;
        }
        let _ = stream.set_read_timeout(Some(rem));
        match stream.read(&mut tmp) {
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&tmp[..n]);
                if buf.windows(2).any(|w| w == b"\r\n") {
                    break;
                }
            }
            Err(_) => return 1,
        }
    }

    let head = std::str::from_utf8(&buf).unwrap_or("");
    if head.starts_with("HTTP/1.1 200") || head.starts_with("HTTP/1.0 200") {
        0
    } else {
        1
    }
}

fn reject_placeholder_secret(name: &str, value: &str) -> anyhow::Result<()> {
    let lower = value.trim().to_ascii_lowercase();
    if lower.starts_with("change_me")
        || lower.contains("replace_with_")
        || lower == "changeme"
        || lower == "secret"
    {
        anyhow::bail!("{name} must not use a placeholder value like 'change_me_*'");
    }
    Ok(())
}

/// Construct a fully initialized `AppState` (usable both in production and integration tests).
pub async fn init_app_state(
    cfg: Arc<BootstrapConfig>,
    log_reloader: Arc<dyn Fn(&str) + Send + Sync>,
    spawn_background_tasks: bool,
) -> anyhow::Result<AppState> {
    let db = PgPoolOptions::new()
        .max_connections(cfg.database_max_connections)
        .acquire_timeout(Duration::from_secs(10))
        // R2-144: Enforce statement and idle-in-transaction timeouts on every PG session.
        .after_connect(|conn, _meta| {
            Box::pin(async move {
                conn.execute(
                    "SET statement_timeout = '30s'; SET idle_in_transaction_session_timeout = '30s';",
                )
                .await?;
                Ok(())
            })
        })
        .connect(&cfg.database_url)
        .await?;

    run_migrations(&db).await?;
    ensure_partitions(&db, 2).await?;
    if spawn_background_tasks {
        std::mem::drop(spawn_partition_maintainer(db.clone()));
    }

    let redis = Arc::new(RedisPool::connect(&cfg.redis_url).await?);
    redis.ping().await?;

    let mut rand_bytes = [0u8; 32];
    rand::rng().fill_bytes(&mut rand_bytes);
    let fallback_jwt = hex::encode(rand_bytes);
    let jwt_secret = if cfg.jwt_secret.is_empty() {
        warn!(
            "JWT_SECRET is unset; loading/generating fallback secret in PostgreSQL security_secrets. Set explicit JWT_SECRET in production!"
        );
        load_or_create_secret(&db, "jwt_secret", &fallback_jwt).await?
    } else {
        reject_placeholder_secret("JWT_SECRET", &cfg.jwt_secret)?;
        if cfg.jwt_secret.len() < 16 {
            anyhow::bail!("JWT_SECRET must be at least 16 bytes long");
        }
        cfg.jwt_secret.clone()
    };

    rand::rng().fill_bytes(&mut rand_bytes);
    let fallback_enc = hex::encode(rand_bytes);
    let enc_secret = if cfg.encryption_key.is_empty() {
        warn!(
            "ENCRYPTION_KEY is unset; loading/generating fallback secret in PostgreSQL security_secrets. Set explicit ENCRYPTION_KEY in production!"
        );
        load_or_create_secret(&db, "encryption_key", &fallback_enc).await?
    } else {
        reject_placeholder_secret("ENCRYPTION_KEY", &cfg.encryption_key)?;
        if cfg.encryption_key.len() < 16 {
            anyhow::bail!("ENCRYPTION_KEY must be at least 16 bytes long");
        }
        cfg.encryption_key.clone()
    };
    let aes_key = derive_aes_key(&enc_secret);

    bootstrap_initial_admin_and_group(&db, &cfg).await?;

    let runtime_settings = load_runtime_settings(&db).await?;
    // R2-209: Only override initial RUST_LOG if DB runtime_settings has a non-empty log_level.
    if !runtime_settings.log_level.trim().is_empty() {
        (log_reloader)(&runtime_settings.log_level);
    }

    let pricing = Arc::new(PricingCatalog::load_embedded());
    if let Ok(overrides) = load_model_pricing_overrides(&db).await {
        pricing.apply_db_overrides(overrides);
    }

    let (mut accounts, proxies) = load_scheduler_pool_data(&db, &aes_key).await?;
    // BE-23 (Minor-6): Idempotently backfill deterministic legacy fingerprint seeds for live OAuth
    // accounts lacking an explicit seed so device fingerprints never mutate across restarts.
    backfill_legacy_oauth_fingerprint_seeds(&db, &mut accounts).await;
    let snapshots = Arc::new(SnapshotStore::new());
    snapshots.swap(SchedulerPoolSnapshot::build(accounts, proxies));

    let caches = Arc::new(GatewayCaches::new());
    let ewma = Arc::new(EwmaTracker::new());
    let scheduler = Arc::new(AccountScheduler::new(
        snapshots.clone(),
        ewma.clone(),
        redis.clone(),
        caches.clone(),
    ));
    let http_pool = Arc::new(UpstreamClientPool::new());
    if spawn_background_tasks {
        std::mem::drop(http_pool.clone().spawn_evictor());
    }
    let ws_pool = Arc::new(UpstreamWsPool::new());
    let batcher = SettlementBatcher::spawn(db.clone());
    let node_id = uuid::Uuid::new_v4().to_string();

    let state = AppState {
        node_id: node_id.clone(),
        cfg: cfg.clone(),
        db: db.clone(),
        redis: redis.clone(),
        caches: caches.clone(),
        batcher,
        pricing,
        snapshots,
        ewma,
        scheduler,
        http_pool,
        ws_pool,
        body_budget: BodyMemoryBudget::new(cfg.body_memory_budget_mb),
        settings: Arc::new(ArcSwap::from_pointee(runtime_settings)),
        aes_key: Arc::new(Zeroizing::new(aes_key)),
        jwt_secret: Arc::new(Zeroizing::new(jwt_secret)),
        log_reloader,
        shutdown_token: CancellationToken::new(),
        bg_tasks: TaskTracker::new(),
        scheduler_reload_lock: Arc::new(Mutex::new(())),
        scheduler_reload_pending: Arc::new(AtomicBool::new(false)),
        models_l1: AppState::build_models_l1(),
        models_encoded_l1: AppState::build_models_encoded_l1(),
        last_served_models_etag: AppState::build_last_served_models_etag(),
        models_sf: Arc::new(DashMap::new()),
        channel_monitor_l1: AppState::build_channel_monitor_l1(),
        channel_monitor_sf: AppState::build_channel_monitor_sf(),
        pricing_rev: Arc::new(AtomicU64::new(1)),
        filter_options_l1: AppState::build_filter_options_l1(),
        filter_options_sf: Arc::new(DashMap::new()),
        account_usage_l1: AppState::build_account_usage_l1(),
        account_usage_sf: Arc::new(Mutex::new(())),
        account_quota_refresh_sf: Arc::new(DashMap::new()),
        quota_planner_l1: AppState::build_quota_planner_l1(),
        quota_planner_sf: Arc::new(DashMap::new()),
        test_upstream_overrides: Arc::new(TestUpstreamOverrides::default()),
    };

    if spawn_background_tasks {
        let state_pubsub = state.clone();
        let state_resync = state.clone();
        std::mem::drop(spawn_pubsub_listener_with_resync(
            redis.clone(),
            caches.clone(),
            node_id,
            move |ev| {
                let st = state_pubsub.clone();
                tokio::spawn(async move {
                    match ev {
                        InvalidationEvent::Scheduler => {
                            st.reload_scheduler_snapshot().await;
                            st.account_usage_l1.invalidate_all();
                            st.quota_planner_l1.invalidate_all();
                        }
                        InvalidationEvent::Settings => {
                            st.reload_runtime_settings().await;
                            st.channel_monitor_l1.invalidate_all();
                            // R2-060: Global fingerprint mode change evicts idle WS connections.
                            st.ws_pool.evict_all();
                        }
                        InvalidationEvent::ModelsCache => {
                            st.models_l1.invalidate_all();
                            st.models_encoded_l1.invalidate_all();
                            st.last_served_models_etag.invalidate_all();
                        }
                        InvalidationEvent::AuthAll | InvalidationEvent::AuthKey { .. } => {
                            st.last_served_models_etag.invalidate_all();
                        }
                        InvalidationEvent::EwmaReset { account_id } => {
                            st.ewma.reset_account(account_id);
                            st.ws_pool.evict_account(account_id);
                            st.http_pool.evict_account(account_id);
                        }
                        InvalidationEvent::ProxyEvict { proxy_id } => {
                            st.http_pool.evict_proxy(proxy_id);
                            st.ws_pool.evict_proxy(proxy_id);
                            st.ewma.reset_proxy(proxy_id);
                        }
                        InvalidationEvent::PricingOverrides => st.reload_pricing_overrides().await,
                    }
                });
            },
            // R2-193: Full state resync on PubSub reconnect after any Redis disconnect gap.
            move || {
                let st = state_resync.clone();
                tokio::spawn(async move {
                    st.reload_scheduler_snapshot().await;
                    st.account_usage_l1.invalidate_all();
                    st.quota_planner_l1.invalidate_all();
                    st.reload_runtime_settings().await;
                    st.channel_monitor_l1.invalidate_all();
                    st.reload_pricing_overrides().await;
                    st.models_l1.invalidate_all();
                    st.models_encoded_l1.invalidate_all();
                    st.last_served_models_etag.invalidate_all();
                });
            },
        ));

        // Dedicated account expiry, stale table cleanup, and partition retention sweep (R2-052, R2-212, R2-215)
        let state_exp = state.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(60));
            let mut tick_count: u64 = 0;
            loop {
                tokio::select! {
                    _ = state_exp.shutdown_token.cancelled() => break,
                    _ = ticker.tick() => {}
                }
                tick_count = tick_count.saturating_add(1);

                match auto_pause_expired_accounts(&state_exp.db).await {
                    Ok(n) if n > 0 => {
                        info!(paused = n, "Auto-paused expired OpenAI accounts");
                        state_exp.reload_scheduler_snapshot().await;
                        // R2-215: Broadcast Scheduler invalidation so peer replicas drop expired accounts too.
                        state_exp
                            .publish_invalidation_cluster(&InvalidationEvent::Scheduler)
                            .await;
                    }
                    Err(e) => warn!("Account expiry sweep error: {e}"),
                    _ => {}
                }

                // R2-052: Periodically clean up expired email_verifications & old usage_billing_dedup (every 10m).
                if tick_count.is_multiple_of(10) {
                    match cleanup_stale_tables(&state_exp.db).await {
                        Ok((ev_del, dedup_del)) if ev_del > 0 || dedup_del > 0 => {
                            info!(
                                email_verifications_deleted = ev_del,
                                billing_dedup_deleted = dedup_del,
                                "Cleaned up stale auxiliary tables"
                            );
                        }
                        Err(e) => warn!("Stale table cleanup error: {e}"),
                        _ => {}
                    }
                }
            }
        });

        // Separate proactive OAuth token refresh loop (R2-194: skip unschedulable/expired, never wrap persistence in timeout)
        let state_oauth = state.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(60));
            let mut transient_backoff: std::collections::HashMap<i64, (u32, Instant)> =
                std::collections::HashMap::new();
            loop {
                tokio::select! {
                    _ = state_oauth.shutdown_token.cancelled() => break,
                    _ = ticker.tick() => {}
                }
                let now_inst = Instant::now();
                if transient_backoff.len() > 2048 {
                    transient_backoff.retain(|_, (_, until)| *until > now_inst);
                }
                let snap = state_oauth.snapshots.load();
                let now = chrono::Utc::now();
                let mut refreshed_in_tick = false;
                for acc in snap.by_id.values() {
                    if state_oauth.shutdown_token.is_cancelled() {
                        return;
                    }
                    if acc.status != "active"
                        || !acc.schedulable
                        || !acc.auth_type.is_codex_oauth_like()
                    {
                        continue;
                    }
                    if let Some(exp_at) = acc.expires_at
                        && exp_at <= now
                    {
                        continue;
                    }
                    if transient_backoff
                        .get(&acc.id)
                        .is_some_and(|(_, until)| Instant::now() < *until)
                    {
                        continue;
                    }
                    let has_rt = acc
                        .credentials
                        .get("refresh_token")
                        .and_then(|v| v.as_str())
                        .is_some_and(|s| !s.trim().is_empty());
                    if !has_rt {
                        continue;
                    }
                    let jitter_secs =
                        ((acc.id.wrapping_mul(2_654_435_761) as u64) % 241) as i64 - 120;
                    let refresh_horizon = now + chrono::Duration::seconds(600 + jitter_secs);
                    let needs_refresh = match acc
                        .credentials
                        .get("token_expires_at")
                        .and_then(|v| v.as_str())
                        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                    {
                        Some(exp) => exp.with_timezone(&chrono::Utc) <= refresh_horizon,
                        None => acc
                            .credentials
                            .get("access_token")
                            .and_then(|v| v.as_str())
                            .is_none_or(|s| s.is_empty()),
                    };
                    if needs_refresh {
                        if refreshed_in_tick {
                            tokio::select! {
                                _ = state_oauth.shutdown_token.cancelled() => return,
                                _ = tokio::time::sleep(Duration::from_millis(1500)) => {}
                            }
                        }
                        refreshed_in_tick = true;
                        // R2-194: HTTP request has its own 20s timeout inside oauth.rs; persistence is spawn-detached.
                        match state_oauth
                            .refresh_and_persist_oauth_token_with_reason(
                                acc.id,
                                OAuthRefreshReason::ProactiveExpiry,
                            )
                            .await
                        {
                            OAuthRefreshOutcome::Refreshed(_) => {
                                transient_backoff.remove(&acc.id);
                            }
                            OAuthRefreshOutcome::InProgressOrTransient(msg) => {
                                let streak = transient_backoff
                                    .get(&acc.id)
                                    .map(|(s, _)| s.saturating_add(1))
                                    .unwrap_or(1);
                                let shift = streak.saturating_sub(1).min(5);
                                let backoff_secs = (30u64.saturating_mul(1u64 << shift)).min(600);
                                transient_backoff.insert(
                                    acc.id,
                                    (streak, Instant::now() + Duration::from_secs(backoff_secs)),
                                );
                                warn!(
                                    account_id = acc.id,
                                    streak,
                                    backoff_secs,
                                    error = %msg,
                                    "Proactive OAuth token refresh transient error"
                                );
                            }
                            OAuthRefreshOutcome::PermanentlyRejected(msg) => {
                                warn!(account_id = acc.id, error = %msg, "Proactive OAuth token refresh permanently rejected");
                                let _ = set_account_error(
                                    &state_oauth.db,
                                    acc.id,
                                    &format!("Proactive OAuth refresh rejected: {msg}"),
                                )
                                .await;
                                state_oauth.trigger_scheduler_reload_and_broadcast();
                                transient_backoff.remove(&acc.id);
                            }
                        }
                    }
                }
            }
        });
    }

    Ok(state)
}

/// Build a clean scoped `EnvFilter` so enabling `debug` emits rich diagnostics across all
/// `apicloud_*` crates without flooding disk logs with noisy third-party `h2`/`hyper`/`sqlx` frames.
pub fn build_scoped_log_filter(level: &str) -> EnvFilter {
    let trimmed = level.trim();
    let expr = if trimmed.contains('=') {
        trimmed.to_string()
    } else if trimmed.eq_ignore_ascii_case("debug") {
        "info,apicloud_server=debug,apicloud_scheduler=debug,apicloud_openai=debug,apicloud_redis=debug,apicloud_db=debug,apicloud_core=debug,sqlx::query=warn".to_string()
    } else if trimmed.eq_ignore_ascii_case("trace") {
        "info,apicloud_server=trace,apicloud_scheduler=trace,apicloud_openai=trace,apicloud_redis=trace,apicloud_db=debug,apicloud_core=debug,sqlx::query=warn".to_string()
    } else if trimmed.is_empty() {
        "info".to_string()
    } else {
        trimmed.to_string()
    };
    EnvFilter::try_new(&expr).unwrap_or_else(|_| EnvFilter::new("info"))
}

/// Bind an inbound TCP listener with a 4096 listen backlog (replacing OS default 128)
/// and `SO_REUSEADDR` for fast restarts and burst resilience.
fn bind_low_latency_tcp_listener(addr: SocketAddr) -> std::io::Result<tokio::net::TcpListener> {
    let socket = match addr {
        SocketAddr::V4(_) => tokio::net::TcpSocket::new_v4()?,
        SocketAddr::V6(_) => tokio::net::TcpSocket::new_v6()?,
    };
    socket.set_reuseaddr(true)?;
    socket.bind(addr)?;
    socket.listen(4096)
}

pub async fn run_server() -> anyhow::Result<()> {
    // R2-209: Install structured panic hook so background task panics are always visible in logs.
    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        error!(panic = %info, "Unhandled panic in APICloud runtime");
        prev_hook(info);
    }));

    let initial_level = std::env::var("RUST_LOG").unwrap_or_else(|_| "info".to_string());
    let initial_filter = build_scoped_log_filter(&initial_level);
    let (filter_layer, reload_handle) = tracing_subscriber::reload::Layer::new(initial_filter);
    tracing_subscriber::registry()
        .with(filter_layer)
        .with(tracing_subscriber::fmt::layer().with_target(true))
        .init();

    let log_reloader = Arc::new(move |level: &str| {
        let next = build_scoped_log_filter(level);
        if reload_handle.reload(next).is_ok() {
            info!(log_level = %level, "Applied runtime log filter");
        }
    });

    let cfg = Arc::new(BootstrapConfig::from_env()?);
    // R2-209: Bind listening socket BEFORE spawning background tasks so port conflicts fail fast cleanly.
    let addr: SocketAddr = format!("{}:{}", cfg.server_host, cfg.server_port).parse()?;
    let listener = {
        use axum::serve::ListenerExt as _;
        bind_low_latency_tcp_listener(addr)?.tap_io(|tcp_stream| {
            let _ = tcp_stream.set_nodelay(true);
        })
    };

    info!(
        host = %cfg.server_host,
        port = cfg.server_port,
        tz = %cfg.timezone.name(),
        "Starting APICloud (Rust OpenAI-only API Relay)"
    );

    let state = init_app_state(cfg.clone(), log_reloader, true).await?;
    let app = build_router(state.clone());
    let shutdown_token = state.shutdown_token.clone();

    info!(%addr, "APICloud listening");

    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        shutdown_signal().await;
        shutdown_token.cancel();
    })
    .await?;

    // R2-044: Drain tracked SSE drain & WS sessions cleanly (up to 20s) before flushing SettlementBatcher.
    state.bg_tasks.close();
    if tokio::time::timeout(Duration::from_secs(20), state.bg_tasks.wait())
        .await
        .is_err()
    {
        warn!("Timed out waiting for in-flight SSE/WS tasks to drain during shutdown");
    }

    state.batcher.shutdown().await;
    info!("APICloud exited cleanly");
    Ok(())
}

/// Idempotently backfill deterministic legacy `codex_fingerprint_seed` values on startup for
/// existing OAuth accounts that already hold ChatGPT identity claims (`chatgpt_user_id` /
/// `chatgpt_account_id`) but lack a persisted seed (BE-23). Guarantees zero fingerprint mutation
/// and never overwrites concurrent edits to unrelated `extra` keys.
async fn backfill_legacy_oauth_fingerprint_seeds(
    db: &sqlx::PgPool,
    accounts: &mut [apicloud_core::domain::AccountSnapshot],
) {
    let mut backfilled = 0usize;
    for acc in accounts.iter_mut() {
        if !acc.auth_type.is_codex_oauth_like() {
            continue;
        }
        let uid = acc
            .credentials
            .get("chatgpt_user_id")
            .and_then(|v| v.as_str());
        let aid = acc
            .credentials
            .get("chatgpt_account_id")
            .and_then(|v| v.as_str());
        let mut candidate_extra = acc.extra.clone();
        if !apicloud_openai::fingerprint::ensure_legacy_stable_seed_in_extra(
            &mut candidate_extra,
            uid,
            aid,
        ) {
            continue;
        }
        let Some(seed) = candidate_extra
            .get(apicloud_openai::fingerprint::CODEX_FINGERPRINT_SEED_KEY)
            .and_then(|v| v.as_str())
            .map(ToString::to_string)
        else {
            continue;
        };
        match sqlx::query(
            r#"
            UPDATE accounts
            SET extra = (CASE WHEN jsonb_typeof(extra) = 'object' THEN extra ELSE '{}'::jsonb END)
                        || jsonb_build_object('codex_fingerprint_seed', $2::text),
                updated_at = now()
            WHERE id = $1
              AND deleted_at IS NULL
              AND (
                  jsonb_typeof(extra) IS DISTINCT FROM 'object'
                  OR extra->>'codex_fingerprint_seed' IS NULL
                  OR extra->>'codex_fingerprint_seed' !~ '^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$'
                  OR extra->>'codex_fingerprint_seed' = '00000000-0000-0000-0000-000000000000'
              )
            "#,
        )
        .bind(acc.id)
        .bind(&seed)
        .execute(db)
        .await
        {
            Ok(done) => {
                if done.rows_affected() > 0 {
                    acc.extra = candidate_extra;
                    backfilled += 1;
                }
            }
            Err(e) => {
                warn!(
                    account_id = acc.id,
                    error = %e,
                    "Failed to backfill legacy codex_fingerprint_seed on startup"
                );
            }
        }
    }
    if backfilled > 0 {
        info!(
            backfilled_accounts = backfilled,
            "Backfilled persistent legacy codex_fingerprint_seed for existing OAuth accounts"
        );
    }
}

fn is_loopback_host_authority(raw_host: &str) -> bool {
    let trimmed = raw_host.trim();
    if trimmed.is_empty() || trimmed.contains('@') {
        return false;
    }
    let Ok(auth) = trimmed.parse::<http::uri::Authority>() else {
        return false;
    };
    let host = auth.host().to_ascii_lowercase();
    matches!(host.as_str(), "localhost" | "127.0.0.1" | "::1" | "[::1]")
}

fn parse_valid_public_base_url(raw: Option<&str>) -> Option<url::Url> {
    let trimmed = raw?.trim();
    if trimmed.is_empty()
        || trimmed
            .bytes()
            .any(|b| b < 0x20 || b == 0x7f || matches!(b, b'\'' | b'"' | b'$' | b'`' | b' ' | b'\\'))
    {
        return None;
    }
    let parsed = url::Url::parse(trimmed).ok()?;
    if matches!(parsed.scheme(), "https" | "http")
        && parsed.username().is_empty()
        && parsed.password().is_none()
        && parsed.query().is_none()
        && parsed.fragment().is_none()
        && parsed.host_str().is_some()
    {
        Some(parsed)
    } else {
        None
    }
}

fn should_enable_hsts(public_base_url: Option<&str>) -> bool {
    parse_valid_public_base_url(public_base_url).is_some_and(|u| u.scheme() == "https")
}

pub fn build_router(state: AppState) -> Router {
    let max_body = state.cfg.max_body_size_bytes;

    // BE-03: Single-model metadata routes use CompressionLayer; list_models routes handle
    // zero-copy pre-compressed br/gzip/zstd responses directly in `build_cached_json_response_precompressed`
    // (avoiding CompressionLayer 406 conflicts on `Accept-Encoding: zstd, identity;q=0` and double-Vary).
    let single_model_router = Router::new()
        .route("/v1/models/{model}", get(gateway_routes::get_single_model))
        .route("/models/{model}", get(gateway_routes::get_single_model))
        .layer(CompressionLayer::new());

    let gateway_router = Router::new()
        .route(
            "/v1/responses",
            post(gateway_routes::responses_http).get(gateway_routes::responses_ws),
        )
        .route(
            "/responses",
            post(gateway_routes::responses_http).get(gateway_routes::responses_ws),
        )
        .route(
            "/backend-api/codex/responses",
            post(gateway_routes::responses_http).get(gateway_routes::responses_ws),
        )
        .route(
            "/v1/responses/compact",
            post(gateway_routes::responses_compact),
        )
        .route(
            "/responses/compact",
            post(gateway_routes::responses_compact),
        )
        .route(
            "/backend-api/codex/responses/compact",
            post(gateway_routes::responses_compact),
        )
        .route(
            "/v1/responses/input_tokens",
            post(gateway_routes::responses_input_tokens),
        )
        .route(
            "/responses/input_tokens",
            post(gateway_routes::responses_input_tokens),
        )
        .route(
            "/v1/chat/completions",
            post(gateway_routes::chat_completions),
        )
        .route("/chat/completions", post(gateway_routes::chat_completions))
        .route("/v1/models", get(gateway_routes::list_models))
        .route("/models", get(gateway_routes::list_models))
        .route("/backend-api/codex/models", get(gateway_routes::list_models))
        .merge(single_model_router)
        .route("/v1/embeddings", post(gateway_routes::embeddings))
        .route("/embeddings", post(gateway_routes::embeddings))
        .route(
            "/v1/images/generations",
            post(gateway_routes::images_generations),
        )
        .route(
            "/images/generations",
            post(gateway_routes::images_generations),
        )
        .route("/v1/images/edits", post(gateway_routes::images_edits))
        .route("/images/edits", post(gateway_routes::images_edits))
        .route("/v1/alpha/search", post(gateway_routes::alpha_search))
        .route("/alpha/search", post(gateway_routes::alpha_search))
        .route(
            "/backend-api/codex/alpha/search",
            post(gateway_routes::alpha_search),
        )
        .route("/v1/messages", post(gateway_routes::anthropic_messages))
        // R2-126: Also block unprefixed `/messages` consistently with `/v1/messages`.
        .route("/messages", post(gateway_routes::anthropic_messages))
        .route(
            "/v1/messages/count_tokens",
            post(gateway_routes::anthropic_count_tokens),
        )
        .route(
            "/messages/count_tokens",
            post(gateway_routes::anthropic_count_tokens),
        )
        .route("/v1/usage", get(gateway_routes::v1_usage))
        .route("/v1/usage/me", get(gateway_routes::v1_usage_me))
        .route("/v1/usage/errors", get(gateway_routes::v1_usage_errors))
        .route(
            "/v1/sub2api/billing",
            get(gateway_routes::v1_sub2api_billing),
        )
        .route(
            "/v1/analytics/codex/turn-costs",
            post(gateway_routes::codex_turn_costs_silent),
        )
        // R2-004: Pre-buffer auth + client gate middleware rejects unauthenticated/blocked clients
        // BEFORE Axum reads large POST bodies into heap memory.
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            gateway_routes::gateway_pre_auth_middleware,
        ))
        .layer(DefaultBodyLimit::max(max_body));

    let api_router = Router::new()
        .route(
            "/api/v1/settings/public",
            get(auth_routes::get_public_settings),
        )
        .route(
            "/api/v1/auth/send-verify-code",
            post(auth_routes::send_verify_code),
        )
        .route("/api/v1/auth/register", post(auth_routes::register))
        .route("/api/v1/auth/login", post(auth_routes::login))
        .route("/api/v1/auth/logout", post(auth_routes::logout))
        .route("/api/v1/auth/me", get(auth_routes::me))
        .route("/api/v1/auth/profile", put(auth_routes::update_profile))
        .route("/api/v1/auth/password", put(auth_routes::change_password))
        .route(
            "/api/v1/public/channel-monitor",
            get(public_routes::get_channel_monitor),
        )
        .route(
            "/api/v1/public/key-lookup",
            post(public_routes::public_key_lookup),
        )
        .route(
            "/api/v1/teams/joinable",
            get(member_routes::list_joinable_teams),
        )
        .route("/api/v1/me/join-team", post(member_routes::join_team))
        .route("/api/v1/me/switch-team", post(member_routes::switch_team))
        .route(
            "/api/v1/me/dashboard",
            get(member_routes::get_member_dashboard),
        )
        .route("/api/v1/me/groups", get(member_routes::list_member_groups))
        .route(
            "/api/v1/me/keys",
            get(member_routes::list_member_keys).post(member_routes::create_member_key),
        )
        .route(
            "/api/v1/me/keys/{id}",
            delete(member_routes::delete_member_key),
        )
        .route("/api/v1/me/usage", get(member_routes::list_member_usage))
        .route("/api/v1/me/errors", get(member_routes::list_member_errors))
        // Team Lead STRICTLY READ-ONLY (`GET` ONLY!)
        .route(
            "/api/v1/team/{team_id}/overview",
            get(team_routes::team_overview),
        )
        .route(
            "/api/v1/team/{team_id}/members",
            get(team_routes::team_members),
        )
        .route("/api/v1/team/{team_id}/keys", get(team_routes::team_keys))
        .route(
            "/api/v1/team/{team_id}/usage",
            get(team_routes::team_usage_logs),
        )
        .route(
            "/api/v1/team/{team_id}/errors",
            get(team_routes::team_error_logs),
        )
        .route(
            "/api/v1/team/{team_id}/pools",
            get(team_routes::team_pools_health),
        )
        // Admin (full platform governance)
        .route("/api/v1/admin/overview", get(admin_routes::admin_overview))
        .route(
            "/api/v1/admin/teams",
            get(admin_routes::list_teams).post(admin_routes::create_team),
        )
        .route(
            "/api/v1/admin/teams/{id}",
            put(admin_routes::update_team).delete(admin_routes::delete_team),
        )
        .route(
            "/api/v1/admin/teams/{team_id}/members/{user_id}/role",
            put(admin_routes::set_team_member_role),
        )
        .route(
            "/api/v1/admin/teams/{team_id}/members/{user_id}/approve",
            post(admin_routes::approve_team_member),
        )
        .route("/api/v1/admin/users", get(admin_routes::list_users))
        .route("/api/v1/admin/users/{id}", delete(admin_routes::delete_user))
        .route(
            "/api/v1/admin/users/{id}/role",
            put(admin_routes::set_user_system_role),
        )
        .route(
            "/api/v1/admin/users/{id}/quota",
            put(admin_routes::update_user_quota),
        )
        .route(
            "/api/v1/admin/users/{id}/reset-quota",
            post(admin_routes::reset_user_quota),
        )
        .route(
            "/api/v1/admin/users/{id}/team",
            put(admin_routes::reassign_user_team),
        )
        .route("/api/v1/admin/keys", get(admin_routes::list_all_keys))
        .route(
            "/api/v1/admin/keys/{id}",
            delete(admin_routes::admin_delete_key),
        )
        .route(
            "/api/v1/admin/keys/{id}/status",
            put(admin_routes::admin_update_key_status),
        )
        .route(
            "/api/v1/admin/keys/{id}/reset-quota",
            post(admin_routes::reset_key_quota),
        )
        .route(
            "/api/v1/admin/groups",
            get(admin_routes::list_groups).post(admin_routes::create_group),
        )
        .route(
            "/api/v1/admin/groups/{id}",
            put(admin_routes::update_group).delete(admin_routes::delete_group),
        )
        .route(
            "/api/v1/admin/groups/{id}/quota-recommendation",
            post(admin_routes::recommend_group_quota),
        )
        .route(
            "/api/v1/admin/groups/{id}/quota-recommendation/apply",
            post(admin_routes::apply_group_quota_recommendation),
        )
        .route(
            "/api/v1/admin/scheduler/simulate",
            post(admin_routes::simulate_scheduler),
        )
        .route(
            "/api/v1/admin/proxies",
            get(admin_routes::list_proxies).post(admin_routes::create_proxy),
        )
        .route(
            "/api/v1/admin/proxies/{id}",
            put(admin_routes::update_proxy).delete(admin_routes::delete_proxy),
        )
        .route(
            "/api/v1/admin/proxies/{id}/probe",
            post(admin_routes::probe_proxy),
        )
        .route(
            "/api/v1/admin/accounts",
            get(admin_routes::list_accounts).post(admin_routes::create_account),
        )
        .route(
            "/api/v1/admin/accounts/{id}",
            put(admin_routes::update_account).delete(admin_routes::delete_account),
        )
        .route(
            "/api/v1/admin/accounts/{id}/quota/refresh",
            post(admin_routes::refresh_account_quota),
        )
        .route(
            "/api/v1/admin/accounts/{id}/reset-credits/query",
            post(admin_routes::query_account_reset_credits),
        )
        .route(
            "/api/v1/admin/accounts/{id}/reset-credits/consume",
            post(admin_routes::consume_account_reset_credit),
        )
        .route(
            "/api/v1/admin/accounts/{id}/reset-status",
            post(admin_routes::reset_account_status),
        )
        .route(
            "/api/v1/admin/openai/oauth/url",
            post(admin_routes::openai_oauth_url),
        )
        .route(
            "/api/v1/admin/openai/oauth/exchange",
            post(admin_routes::openai_oauth_exchange),
        )
        .route(
            "/api/v1/admin/settings",
            get(admin_routes::get_admin_settings).put(admin_routes::update_admin_settings),
        )
        .route(
            "/api/v1/admin/settings/registration",
            put(admin_routes::update_registration_policy),
        )
        .route("/api/v1/admin/usage", get(admin_routes::list_admin_usage))
        .route("/api/v1/admin/errors", get(admin_routes::list_admin_errors))
        .route(
            "/api/v1/admin/audit-logs",
            get(admin_routes::list_audit_logs),
        )
        .layer(DefaultBodyLimit::max(4 * 1024 * 1024))
        .layer(CompressionLayer::new());

    // Scoped CORS layer (F-039, R2-003, BE-08): strict origin validation with trusted-proxy peer check
    // and loopback-host gating for default localhost dev origins.
    let allowed_origins = state.cfg.cors_allowed_origins.clone();
    let trust_proxy_headers = state.cfg.trust_proxy_headers;
    let public_base_is_non_loopback = parse_valid_public_base_url(state.cfg.public_base_url.as_deref())
        .and_then(|u| u.host_str().map(ToString::to_string))
        .is_some_and(|h| !is_loopback_host_authority(&h));
    let cors_layer = build_cors_layer(
        allowed_origins,
        trust_proxy_headers,
        public_base_is_non_loopback,
    );

    // BE-06: Scope CorsLayer strictly to API/Gateway/Health/Setup routes (NOT static_router) so
    // `/assets/*` and `/` do not emit redundant `Vary: origin`, while keeping `security_headers_middleware`
    // outermost (R2-118).
    let cors_scoped_router = Router::new()
        .route("/health", get(health_handler))
        .route("/healthz", get(health_handler))
        .route("/readyz", get(readyz_handler))
        .route(
            "/codex-apicloud-setup.sh",
            get(public_routes::serve_codex_setup_script),
        )
        .merge(gateway_router)
        .merge(api_router)
        .route("/api", axum::routing::any(api_not_found_handler))
        .route("/api/{*rest}", axum::routing::any(api_not_found_handler))
        .route("/v1", axum::routing::any(api_not_found_handler))
        .route("/v1/{*rest}", axum::routing::any(api_not_found_handler))
        .route("/backend-api", axum::routing::any(api_not_found_handler))
        .route(
            "/backend-api/{*rest}",
            axum::routing::any(api_not_found_handler),
        )
        .with_state(state.clone())
        .layer(cors_layer);

    let mut router = Router::new()
        .route("/robots.txt", get(robots_txt_handler))
        .route("/.well-known/tdmrep.json", get(tdmrep_json_handler))
        .merge(cors_scoped_router);

    let static_dir = Path::new(&state.cfg.static_dir);
    let index_file = static_dir.join("index.html");
    if index_file.exists() {
        let assets_dir = static_dir.join("assets");
        let assets_service = ServeDir::new(assets_dir)
            .precompressed_br()
            .precompressed_gzip();
        let serve = ServeDir::new(static_dir)
            .precompressed_br()
            .precompressed_gzip()
            .fallback(
                ServeFile::new(index_file)
                    .precompressed_br()
                    .precompressed_gzip(),
            );
        let static_router = Router::new()
            .nest_service("/assets", assets_service)
            .fallback_service(serve)
            .layer(axum::middleware::from_fn(static_cache_control_middleware));
        router = router.fallback_service(static_router);
    }

    let enable_hsts = should_enable_hsts(state.cfg.public_base_url.as_deref());
    // R2-118 / BE-06 / BE-11: Security headers & Anthropic guard ALWAYS stay OUTERMOST across all routes & SPA assets.
    router.layer(axum::middleware::from_fn_with_state(
        enable_hsts,
        security_headers_middleware_with_hsts,
    ))
}

fn build_cors_layer(
    allowed_origins: Vec<String>,
    trust_proxy_headers: bool,
    public_base_is_non_loopback: bool,
) -> CorsLayer {
    CorsLayer::new()
        .allow_origin(AllowOrigin::predicate(move |origin: &HeaderValue, parts| {
            let Ok(origin_str) = origin.to_str() else {
                return false;
            };
            let trimmed = origin_str.trim_end_matches('/');
            if !allowed_origins.is_empty() {
                return allowed_origins
                    .iter()
                    .any(|a| a.eq_ignore_ascii_case(trimmed));
            }
            let Ok(origin_url) = url::Url::parse(trimmed) else {
                return false;
            };
            let Some(origin_host) = origin_url.host_str() else {
                return false;
            };

            let peer = parts
                .extensions
                .get::<ConnectInfo<SocketAddr>>()
                .map(|c| c.0);
            let trust_fwd = peer_is_trusted_proxy(trust_proxy_headers, peer);

            let host_header = if trust_fwd {
                parts
                    .headers
                    .get("x-forwarded-host")
                    .or_else(|| parts.headers.get(header::HOST))
            } else {
                parts.headers.get(header::HOST)
            };
            let effective_host = host_header
                .and_then(|h| h.to_str().ok())
                .map(|s| s.split(',').next().unwrap_or("").trim())
                .filter(|s| !s.is_empty());

            // BE-08: Only auto-allow http://localhost[:port] / http://127.0.0.1[:port] dev origins
            // when the request target Host itself is loopback (and PUBLIC_BASE_URL is not a public host).
            if origin_url.scheme() == "http"
                && (origin_host.eq_ignore_ascii_case("localhost") || origin_host == "127.0.0.1")
                && !public_base_is_non_loopback
                && effective_host.is_some_and(is_loopback_host_authority)
            {
                return true;
            }

            // Same-origin check matching exact host & expected scheme
            let proto = if trust_fwd {
                parts
                    .headers
                    .get("x-forwarded-proto")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|s| s.split(',').next())
                    .map(str::trim)
                    .filter(|p| *p == "https" || *p == "http")
            } else {
                None
            };
            if let Some(host) = effective_host {
                let expected_scheme = proto.unwrap_or("https");
                return trimmed.eq_ignore_ascii_case(&format!("{expected_scheme}://{host}"));
            }
            false
        }))
        .allow_methods([
            Method::GET,
            Method::POST,
            Method::PUT,
            Method::PATCH,
            Method::DELETE,
            Method::OPTIONS,
        ])
        .allow_headers([
            header::AUTHORIZATION,
            header::CONTENT_TYPE,
            header::ACCEPT,
            HeaderName::from_static("x-api-key"),
            HeaderName::from_static("originator"),
            HeaderName::from_static("x-stainless-lang"),
            HeaderName::from_static("x-request-id"),
        ])
}

/// Phase 1 of BE-10: Block scanner probe paths (hidden dotfiles except `/.well-known/`,
/// precompressed `.gz`/`.br`, and sensitive backend/config suffixes) BEFORE hitting `ServeDir`.
fn should_block_static_probe_path(path: &str) -> bool {
    let lower_path = path.to_ascii_lowercase();
    // R2-126: Block direct access to precompressed `.gz` / `.br` files on disk.
    if lower_path.ends_with(".gz") || lower_path.ends_with(".br") {
        return true;
    }

    let mut last_seg: Option<&str> = None;
    for (idx, seg) in path.split('/').filter(|s| !s.is_empty()).enumerate() {
        last_seg = Some(seg);
        if idx == 0 && seg == ".well-known" {
            continue;
        }
        let seg_lower = seg.to_ascii_lowercase();
        if seg.starts_with('.') || seg_lower.starts_with("%2e") {
            return true;
        }
    }

    if let Some(last) = last_seg {
        let last_lower = last.to_ascii_lowercase();
        const BLOCKED_SUFFIXES: &[&str] = &[
            ".php", ".asp", ".aspx", ".jsp", ".sql", ".bak", ".xml", ".yaml", ".yml", ".toml",
            ".env",
        ];
        if BLOCKED_SUFFIXES.iter().any(|sfx| last_lower.ends_with(sfx)) {
            return true;
        }
    }

    false
}

/// Phase 2 of BE-10: Detect missing static asset paths (non-`.html`/`.htm` file extension in last
/// path segment) that erroneously fell back to SPA `index.html` (`200 OK text/html`).
fn has_non_html_static_extension(path: &str) -> bool {
    let Some(last) = path.split('/').rfind(|s| !s.is_empty()) else {
        return false;
    };
    let Some((stem, ext)) = last.rsplit_once('.') else {
        return false;
    };
    if stem.is_empty() || ext.is_empty() || ext.len() > 8 {
        return false;
    }
    if !ext.bytes().all(|b| b.is_ascii_alphanumeric())
        || !ext.bytes().any(|b| b.is_ascii_alphabetic())
    {
        return false;
    }
    !ext.eq_ignore_ascii_case("html") && !ext.eq_ignore_ascii_case("htm")
}

async fn static_cache_control_middleware(
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let is_cacheable_method =
        *req.method() == axum::http::Method::GET || *req.method() == axum::http::Method::HEAD;
    let path = req.uri().path().to_string();
    // BE-10 Phase 1 & R2-126: Reject hidden dotfile segments (except `/.well-known/`),
    // sensitive backend extensions, and direct `.gz`/`.br` artifacts before ServeDir fallback.
    if should_block_static_probe_path(&path) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let mut res = next.run(req).await;
    let status = res.status();
    let is_html = res
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|ct| ct.to_ascii_lowercase().starts_with("text/html"))
        .unwrap_or(false);
    // BE-10 Phase 2: If a missing static asset path (e.g. `/js/missing.js`) fell back to SPA
    // `index.html` with `200 OK text/html`, convert it to `404 Not Found` without affecting real files.
    if status == StatusCode::OK && is_html && has_non_html_static_extension(&path) {
        return StatusCode::NOT_FOUND.into_response();
    }
    if is_cacheable_method && (status == StatusCode::OK || status == StatusCode::NOT_MODIFIED) {
        // R2-126: Always emit Vary: Accept-Encoding for precompressed static responses.
        res.headers_mut()
            .entry(header::VARY)
            .or_insert_with(|| HeaderValue::from_static("Accept-Encoding"));
        if !res.headers().contains_key(header::CACHE_CONTROL) {
            let value = if path.starts_with("/assets/") && !is_html {
                HeaderValue::from_static("public, max-age=31536000, immutable")
            } else if (path == "/favicon.svg" || path == "/favicon.ico") && !is_html {
                HeaderValue::from_static("public, max-age=86400")
            } else {
                HeaderValue::from_static("no-cache")
            };
            res.headers_mut().insert(header::CACHE_CONTROL, value);
        }
    }
    res
}

const ROBOTS_TXT_CONTENT: &str = "\
# Anthropic / Claude crawler & agent opt-out (MITNC-1.0 / EU DSM Art. 4(3))
# User-agent tokens are case-insensitive per RFC 9309 §2.2.1.
# Refs:
#   https://privacy.claude.com/en/articles/8896518
#   https://support.claude.com/en/articles/18234133
#   https://github.com/no-claude/guard

User-agent: ClaudeBot
Disallow: /

User-agent: Claude-User
Disallow: /

User-agent: Claude-SearchBot
Disallow: /

User-agent: Claude-Agent
Disallow: /

User-agent: anthropic-ai
Disallow: /

User-agent: claude-web
Disallow: /

User-agent: claude-code
Disallow: /
";

const TDMREP_JSON_CONTENT: &str = "[\n  {\n    \"location\": \"/\",\n    \"tdm-reservation\": 1\n  }\n]\n";

const ANTHROPIC_451_BODY: &str = "Unavailable For Legal Reasons: Access by Anthropic / Claude crawlers, agents, and infrastructure is prohibited (MITNC-1.0).\n";

const EARLY_DATA_425_BODY: &str = "{\"error\":{\"type\":\"too_early\",\"code\":\"TOO_EARLY\",\"message\":\"TLS 1.3 0-RTT early data is not allowed for this request; please retry\"}}\n";

/// RFC 8470 §5.1 / §5.2 defense-in-depth guard: reject non-idempotent requests (or WebSocket
/// upgrade handshakes) arriving with `Early-Data` from a reverse proxy / CDN with `425 Too Early`.
/// Per RFC 8470 §5.1, multiple, folded (e.g. `1, 1` / `0, 1`), malformed, or non-UTF-8 `Early-Data`
/// header values MUST fail closed and be treated as `Early-Data: 1`.
fn is_unsafe_early_data_request(method: &Method, headers: &axum::http::HeaderMap) -> bool {
    let mut saw_header = false;
    let mut all_explicit_zero_or_empty = true;
    for v in headers.get_all("early-data") {
        saw_header = true;
        match v.to_str() {
            Ok(s) => {
                let t = s.trim();
                if !t.is_empty() && t != "0" {
                    all_explicit_zero_or_empty = false;
                    break;
                }
            }
            Err(_) => {
                all_explicit_zero_or_empty = false;
                break;
            }
        }
    }
    if !saw_header || all_explicit_zero_or_empty {
        return false;
    }
    let is_safe_method = matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS);
    let is_upgrade = headers.contains_key(header::UPGRADE);
    !is_safe_method || is_upgrade
}

const MITNC_LICENSE_LINK: &str = "<https://github.com/the-shop/mitnc/blob/v1.0/LICENSE>; rel=\"license\"";

/// Machine-readable policy documents that must remain readable (`200 OK`) via `GET`/`HEAD`
/// so compliant crawlers and TDM agents can fetch and cache opt-out directives
/// (RFC 9309 §2.3.1.3 treats 4xx on `/robots.txt` as unavailable/full-allow).
fn is_public_crawler_policy_path(method: &Method, path: &str) -> bool {
    (*method == Method::GET || *method == Method::HEAD)
        && matches!(path, "/robots.txt" | "/.well-known/tdmrep.json")
}

/// Gateway endpoints that enforce structured JSON `403 CLIENT_NOT_ALLOWED` in `gateway_pre_auth_middleware`
/// or dedicated Anthropic endpoint handlers.
///
/// Intentionally excludes `POST /v1/analytics/codex/turn-costs` (which is exempt from `gateway_pre_auth_middleware`
/// and returns 204 for Codex telemetry), ensuring Anthropic/Claude clients receive `451` there instead of `204`.
fn is_gateway_client_gate_endpoint(method: &Method, path: &str) -> bool {
    match *method {
        Method::POST => matches!(
            path,
            "/v1/messages"
                | "/messages"
                | "/v1/messages/count_tokens"
                | "/messages/count_tokens"
                | "/v1/responses"
                | "/responses"
                | "/backend-api/codex/responses"
                | "/v1/responses/compact"
                | "/responses/compact"
                | "/backend-api/codex/responses/compact"
                | "/v1/responses/input_tokens"
                | "/responses/input_tokens"
                | "/v1/chat/completions"
                | "/chat/completions"
                | "/v1/embeddings"
                | "/embeddings"
                | "/v1/images/generations"
                | "/images/generations"
                | "/v1/images/edits"
                | "/images/edits"
                | "/v1/alpha/search"
                | "/alpha/search"
                | "/backend-api/codex/alpha/search"
        ),
        Method::GET => {
            matches!(
                path,
                "/v1/responses"
                    | "/responses"
                    | "/backend-api/codex/responses"
                    | "/v1/models"
                    | "/models"
                    | "/backend-api/codex/models"
                    | "/v1/usage"
                    | "/v1/usage/me"
                    | "/v1/usage/errors"
                    | "/v1/sub2api/billing"
            ) || path
                .strip_prefix("/v1/models/")
                .or_else(|| path.strip_prefix("/models/"))
                .is_some_and(|model| !model.is_empty() && !model.contains('/'))
        }
        _ => false,
    }
}

async fn robots_txt_handler() -> axum::response::Response {
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "text/plain; charset=utf-8"),
            (header::CACHE_CONTROL, "public, max-age=3600"),
        ],
        ROBOTS_TXT_CONTENT,
    )
        .into_response()
}

async fn tdmrep_json_handler() -> axum::response::Response {
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "application/json; charset=utf-8"),
            (header::CACHE_CONTROL, "public, max-age=3600"),
        ],
        TDMREP_JSON_CONTENT,
    )
        .into_response()
}

async fn security_headers_middleware_with_hsts(
    State(enable_hsts): State<bool>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    security_headers_middleware_inner(enable_hsts, req, next).await
}

#[cfg(test)]
async fn security_headers_middleware(
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    security_headers_middleware_inner(false, req, next).await
}

async fn security_headers_middleware_inner(
    enable_hsts: bool,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let req_id = req
        .headers()
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 128 && s.is_ascii())
        .map(ToString::to_string)
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());

    let is_head = *req.method() == Method::HEAD;
    let is_policy_doc = is_public_crawler_policy_path(req.method(), req.uri().path());
    let is_gateway_gate = is_gateway_client_gate_endpoint(req.method(), req.uri().path());

    // Inspect ALL User-Agent & originator header values lossily so duplicate headers and
    // non-UTF-8 obs-text bytes (0x80..=0xFF) cannot bypass blocking.
    let mut matches_crawler_or_agent = false;
    let mut matches_any_claude = false;
    for val in req
        .headers()
        .get_all(header::USER_AGENT)
        .iter()
        .chain(req.headers().get_all("originator").iter())
    {
        let lossy = String::from_utf8_lossy(val.as_bytes());
        if apicloud_core::client_gate::is_anthropic_crawler_or_agent_ua(Some(lossy.as_ref())) {
            matches_crawler_or_agent = true;
            matches_any_claude = true;
            break;
        }
        if apicloud_core::client_gate::is_anthropic_claude_ua(Some(lossy.as_ref())) {
            matches_any_claude = true;
        }
    }

    // BE-11: Also block requests carrying Anthropic protocol headers (`anthropic-version` / `anthropic-beta`).
    // Non-gateway endpoints return 451 immediately; gateway endpoints pass through to `check_inbound_client_gate` (403 JSON).
    let has_anthropic_proto_header = req.headers().contains_key("anthropic-version")
        || req.headers().contains_key("anthropic-beta");

    let should_return_451 = !is_policy_doc
        && (matches_crawler_or_agent
            || ((matches_any_claude || has_anthropic_proto_header) && !is_gateway_gate));

    let should_return_425 = !should_return_451 && is_unsafe_early_data_request(req.method(), req.headers());

    let mut res = if should_return_451 {
        if is_head {
            (
                StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS,
                [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
                axum::body::Body::empty(),
            )
                .into_response()
        } else {
            (
                StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS,
                [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
                ANTHROPIC_451_BODY,
            )
                .into_response()
        }
    } else if should_return_425 {
        if is_head {
            (
                StatusCode::TOO_EARLY,
                [
                    (header::CONTENT_TYPE, "application/json"),
                    (header::CACHE_CONTROL, "no-store"),
                ],
                axum::body::Body::empty(),
            )
                .into_response()
        } else {
            (
                StatusCode::TOO_EARLY,
                [
                    (header::CONTENT_TYPE, "application/json"),
                    (header::CACHE_CONTROL, "no-store"),
                ],
                EARLY_DATA_425_BODY,
            )
                .into_response()
        }
    } else {
        next.run(req).await
    };
    let headers = res.headers_mut();
    headers
        .entry(header::X_CONTENT_TYPE_OPTIONS)
        .or_insert_with(|| HeaderValue::from_static("nosniff"));
    headers
        .entry(header::X_FRAME_OPTIONS)
        .or_insert_with(|| HeaderValue::from_static("DENY"));
    headers
        .entry(header::REFERRER_POLICY)
        .or_insert_with(|| HeaderValue::from_static("strict-origin-when-cross-origin"));
    headers
        .entry(HeaderName::from_static("permissions-policy"))
        .or_insert_with(|| HeaderValue::from_static("camera=(), microphone=(), geolocation=()"));
    headers
        .entry(HeaderName::from_static("tdm-reservation"))
        .or_insert_with(|| HeaderValue::from_static("1"));
    headers
        .entry(HeaderName::from_static("x-robots-tag"))
        .or_insert_with(|| HeaderValue::from_static("noai, noimageai"));
    headers
        .entry(header::LINK)
        .or_insert_with(|| HeaderValue::from_static(MITNC_LICENSE_LINK));
    // R2-026 / BE-11: Defensive Content-Security-Policy header including `object-src 'none'`.
    headers
        .entry(header::CONTENT_SECURITY_POLICY)
        .or_insert_with(|| {
            HeaderValue::from_static(
                "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; font-src 'self' data:; connect-src 'self' ws: wss:; object-src 'none'; frame-ancestors 'none'; base-uri 'self'; form-action 'self'",
            )
        });
    // BE-11: Emit HSTS from application layer whenever PUBLIC_BASE_URL is configured as HTTPS.
    if enable_hsts {
        headers
            .entry(header::STRICT_TRANSPORT_SECURITY)
            .or_insert_with(|| HeaderValue::from_static("max-age=31536000; includeSubDomains"));
    }
    if let Ok(val) = HeaderValue::from_str(&req_id) {
        headers
            .entry(HeaderName::from_static("x-request-id"))
            .or_insert(val);
    }
    res
}

async fn api_not_found_handler() -> (StatusCode, Json<serde_json::Value>) {
    (
        StatusCode::NOT_FOUND,
        Json(json!({
            "error": {
                "code": "NOT_FOUND",
                "type": "not_found_error",
                "message": "The requested API endpoint does not exist"
            }
        })),
    )
}

async fn health_handler() -> (StatusCode, Json<serde_json::Value>) {
    (
        StatusCode::OK,
        Json(json!({
            "status": "ok",
            "service": "apicloud",
            "version": env!("CARGO_PKG_VERSION"),
        })),
    )
}

/// Dependency readiness probe verifying PostgreSQL and Redis connectivity (R2-071).
async fn readyz_handler(
    axum::extract::State(state): axum::extract::State<AppState>,
) -> (StatusCode, Json<serde_json::Value>) {
    let pg_ok = tokio::time::timeout(
        Duration::from_secs(2),
        sqlx::query_scalar::<_, i32>("SELECT 1").fetch_one(&state.db),
    )
    .await
    .map(|r| r.is_ok())
    .unwrap_or(false);

    let redis_ok = tokio::time::timeout(Duration::from_secs(2), state.redis.ping())
        .await
        .map(|r| r.is_ok())
        .unwrap_or(false);

    if pg_ok && redis_ok {
        (
            StatusCode::OK,
            Json(json!({
                "status": "ready",
                "postgres": "ok",
                "redis": "ok",
                "version": env!("CARGO_PKG_VERSION"),
            })),
        )
    } else {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "status": "not_ready",
                "postgres": if pg_ok { "ok" } else { "error" },
                "redis": if redis_ok { "ok" } else { "error" },
            })),
        )
    }
}

pub async fn bootstrap_initial_admin_and_group(
    db: &sqlx::PgPool,
    cfg: &BootstrapConfig,
) -> anyhow::Result<()> {
    // R2-141: Serialize multi-replica cold bootstrap with a transaction advisory lock.
    let mut tx = db.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(783124901)")
        .execute(&mut *tx)
        .await?;

    let (admin_cnt,): (i64,) = sqlx::query_as(
        "SELECT COUNT(*) FROM users WHERE role = 'admin' AND status = 'active' AND deleted_at IS NULL",
    )
    .fetch_one(&mut *tx)
    .await?;
    if admin_cnt == 0 {
        // R2-148: Validate ADMIN_EMAIL through canonical validator.
        let email = normalize_and_validate_email(&cfg.admin_email)
            .map_err(|e| anyhow::anyhow!("Invalid ADMIN_EMAIL: {e}"))?;
        let pw_chars = cfg.admin_password.chars().count();
        if !(8..=128).contains(&pw_chars) {
            anyhow::bail!("ADMIN_PASSWORD must be 8-128 characters long");
        }
        if cfg.admin_password == "Admin123456!" {
            warn!("Bootstrapping initial administrator with default fallback password; configure ADMIN_PASSWORD immediately");
        }
        let pw_hash = hash_password(&cfg.admin_password)?;
        // R2-215: Reset old quota/concurrency/customization flags when resurrecting a soft-deleted account as admin.
        sqlx::query(
            r#"
            INSERT INTO users (email, username, password_hash, role, status, quota_limit_7d, concurrency_limit, quota_customized, initial_zero_lifted)
            VALUES ($1, 'Admin', $2, 'admin', 'active', NULL, 100, FALSE, TRUE)
            ON CONFLICT (email) DO UPDATE SET
                password_hash = EXCLUDED.password_hash,
                role = 'admin',
                status = 'active',
                deleted_at = NULL,
                quota_limit_5h = NULL,
                quota_limit_1d = NULL,
                quota_limit_7d = NULL,
                quota_limit_total = NULL,
                concurrency_limit = 100,
                rpm_limit = NULL,
                quota_customized = FALSE,
                initial_zero_lifted = TRUE,
                token_version = users.token_version + 1,
                updated_at = now()
            "#,
        )
        .bind(&email)
        .bind(&pw_hash)
        .execute(&mut *tx)
        .await?;
        info!(email = %email, "Bootstrapped initial administrator account");
    }

    let (grp_cnt,): (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM groups WHERE deleted_at IS NULL")
            .fetch_one(&mut *tx)
            .await?;
    if grp_cnt == 0 {
        sqlx::query(
            r#"
            INSERT INTO groups (name, description, rate_multiplier)
            VALUES ('Default OpenAI Pool', 'Default OpenAI routing pool', 1.0)
            ON CONFLICT (name) WHERE deleted_at IS NULL DO NOTHING
            "#,
        )
        .execute(&mut *tx)
        .await?;
        info!("Created default OpenAI routing group");
    }

    tx.commit().await?;
    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        } else {
            // R2-209: Never immediately return if signal registration fails.
            std::future::pending::<()>().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
    info!("Shutdown signal received, draining in-flight requests and micro-batcher...");
}

#[cfg(test)]
mod static_cache_tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    struct TempDirGuard(std::path::PathBuf);

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn has_vary_accept_encoding(headers: &axum::http::HeaderMap) -> bool {
        headers
            .get_all(header::VARY)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|s| s.split(','))
            .any(|v| v.trim().eq_ignore_ascii_case("accept-encoding"))
    }

    #[tokio::test]
    async fn static_cache_control_headers_match_asset_types() {
        let tmp_guard = TempDirGuard(std::env::temp_dir().join(format!(
            "apicloud-static-test-{}",
            uuid::Uuid::new_v4()
        )));
        let tmp = &tmp_guard.0;
        let assets = tmp.join("assets");
        std::fs::create_dir_all(&assets).unwrap();
        std::fs::write(tmp.join("index.html"), "<!doctype html><html></html>").unwrap();
        std::fs::write(tmp.join("index.html.gz"), b"fakegz").unwrap();
        std::fs::write(tmp.join("favicon.svg"), "<svg/>").unwrap();
        std::fs::write(assets.join("app-1234.js"), "console.log(1);").unwrap();

        let assets_service = ServeDir::new(&assets)
            .precompressed_br()
            .precompressed_gzip();
        let serve = ServeDir::new(tmp)
            .precompressed_br()
            .precompressed_gzip()
            .fallback(ServeFile::new(tmp.join("index.html")));
        let app = Router::new()
            .nest_service("/assets", assets_service)
            .fallback_service(serve)
            .layer(axum::middleware::from_fn(static_cache_control_middleware))
            .layer(axum::middleware::from_fn(security_headers_middleware));

        let resp_asset = app
            .clone()
            .oneshot(Request::builder().uri("/assets/app-1234.js").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp_asset.status(), StatusCode::OK);
        assert_eq!(
            resp_asset.headers().get(header::CACHE_CONTROL).unwrap(),
            "public, max-age=31536000, immutable"
        );
        assert!(has_vary_accept_encoding(resp_asset.headers()));
        assert_eq!(
            resp_asset.headers().get(header::X_FRAME_OPTIONS).unwrap(),
            "DENY"
        );

        // R2-126: Direct access to `.gz` precompressed artifact must be blocked with 404.
        let resp_gz = app
            .clone()
            .oneshot(Request::builder().uri("/index.html.gz").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp_gz.status(), StatusCode::NOT_FOUND);

        let resp_index = app
            .clone()
            .oneshot(Request::builder().uri("/login").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp_index.status(), StatusCode::OK);
        assert_eq!(
            resp_index.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-cache"
        );
        assert!(resp_index.headers().contains_key(header::CONTENT_SECURITY_POLICY));
    }

    #[tokio::test]
    async fn tower_http_precompressed_cors_and_compression_regression() {
        use axum::body::to_bytes;

        let tmp_guard = TempDirGuard(std::env::temp_dir().join(format!(
            "apicloud-tower-http-test-{}",
            uuid::Uuid::new_v4()
        )));
        let tmp = &tmp_guard.0;
        let assets = tmp.join("assets");
        std::fs::create_dir_all(&assets).unwrap();
        std::fs::write(tmp.join("index.html"), "<!doctype html><html>spa</html>").unwrap();
        std::fs::write(assets.join("bundle.js"), "console.log('plain');").unwrap();
        std::fs::write(assets.join("bundle.js.gz"), b"precompressed-gz-bytes").unwrap();
        std::fs::write(assets.join("bundle.js.br"), b"precompressed-br-bytes").unwrap();

        let assets_service = ServeDir::new(&assets)
            .precompressed_br()
            .precompressed_gzip();
        let serve = ServeDir::new(tmp)
            .precompressed_br()
            .precompressed_gzip()
            .fallback(
                ServeFile::new(tmp.join("index.html"))
                    .precompressed_br()
                    .precompressed_gzip(),
            );
        let static_router = Router::new()
            .nest_service("/assets", assets_service)
            .fallback_service(serve)
            .layer(axum::middleware::from_fn(static_cache_control_middleware));

        let api_router = Router::new()
            .route(
                "/api/v1/echo",
                get(|| async { "apicloud-compressible-json-payload-".repeat(64) }),
            )
            .layer(CompressionLayer::new());

        let cors_layer = CorsLayer::new()
            .allow_origin(AllowOrigin::predicate(|origin: &HeaderValue, _parts| {
                origin
                    .to_str()
                    .ok()
                    .map(|o| o.eq_ignore_ascii_case("http://localhost:5173"))
                    .unwrap_or(false)
            }))
            .allow_methods([Method::GET, Method::POST, Method::OPTIONS])
            .allow_headers([header::AUTHORIZATION, header::CONTENT_TYPE]);

        let app = Router::new()
            .merge(api_router)
            .fallback_service(static_router)
            .layer(axum::middleware::from_fn(security_headers_middleware))
            .layer(cors_layer);

        // 1. Precompressed .br negotiation on ServeDir
        let resp_br = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/assets/bundle.js")
                    .header(header::ACCEPT_ENCODING, "br, gzip")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp_br.status(), StatusCode::OK);
        assert_eq!(resp_br.headers().get(header::CONTENT_ENCODING).unwrap(), "br");
        assert!(has_vary_accept_encoding(resp_br.headers()));
        let body_br = to_bytes(resp_br.into_body(), 1024).await.unwrap();
        assert_eq!(&body_br[..], b"precompressed-br-bytes");

        // 2. Precompressed .gz negotiation on ServeDir
        let resp_gz = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/assets/bundle.js")
                    .header(header::ACCEPT_ENCODING, "gzip")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp_gz.status(), StatusCode::OK);
        assert_eq!(resp_gz.headers().get(header::CONTENT_ENCODING).unwrap(), "gzip");
        let body_gz = to_bytes(resp_gz.into_body(), 1024).await.unwrap();
        assert_eq!(&body_gz[..], b"precompressed-gz-bytes");

        // 3. Direct access to .br artifact blocked with 404 (R2-126)
        let resp_direct_br = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/assets/bundle.js.br")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp_direct_br.status(), StatusCode::NOT_FOUND);

        // 4. CompressionLayer compresses API response on Accept-Encoding: gzip
        let resp_api = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/echo")
                    .header(header::ACCEPT_ENCODING, "gzip")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp_api.status(), StatusCode::OK);
        assert_eq!(
            resp_api.headers().get(header::CONTENT_ENCODING).unwrap(),
            "gzip"
        );
        let compressed_body = to_bytes(resp_api.into_body(), 64 * 1024).await.unwrap();
        // Gzip magic bytes 0x1f 0x8b
        assert!(compressed_body.starts_with(&[0x1f, 0x8b]));
        assert!(compressed_body.len() < 512);

        // 5. CorsLayer allows whitelisted origin & OPTIONS preflight, rejects unknown origin
        let resp_preflight = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::OPTIONS)
                    .uri("/api/v1/echo")
                    .header(header::ORIGIN, "http://localhost:5173")
                    .header(header::ACCESS_CONTROL_REQUEST_METHOD, "POST")
                    .header(header::ACCESS_CONTROL_REQUEST_HEADERS, "authorization")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp_preflight.status(), StatusCode::OK);
        assert_eq!(
            resp_preflight
                .headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .unwrap(),
            "http://localhost:5173"
        );
        assert!(
            resp_preflight
                .headers()
                .contains_key(header::ACCESS_CONTROL_ALLOW_METHODS)
        );

        let resp_evil = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/echo")
                    .header(header::ORIGIN, "https://evil.example")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(
            resp_evil
                .headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .is_none()
        );

        // 6. SPA fallback continues serving index.html with no-cache for deep routes
        let resp_spa = app
            .oneshot(
                Request::builder()
                    .uri("/admin/accounts")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp_spa.status(), StatusCode::OK);
        assert_eq!(
            resp_spa.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-cache"
        );
    }

    #[tokio::test]
    async fn anthropic_guard_robots_tdm_and_451_blocking() {
        use axum::body::{Body, to_bytes};
        use axum::http::Request;
        use tower::ServiceExt;

        let app = Router::new()
            .route("/", get(|| async { "ok" }))
            .route("/robots.txt", get(robots_txt_handler))
            .route("/.well-known/tdmrep.json", get(tdmrep_json_handler))
            .route("/v1/responses", post(|| async { "gateway-stub" }))
            .layer(axum::middleware::from_fn(security_headers_middleware));

        // 1. Normal browser gets 200 + TDM & MITNC headers
        let normal = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/")
                    .header(header::USER_AGENT, "Mozilla/5.0 Chrome/126.0")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(normal.status(), StatusCode::OK);
        assert_eq!(normal.headers().get("tdm-reservation").unwrap(), "1");
        assert_eq!(normal.headers().get("x-robots-tag").unwrap(), "noai, noimageai");
        assert!(
            normal
                .headers()
                .get(header::LINK)
                .unwrap()
                .to_str()
                .unwrap()
                .contains("mitnc")
        );

        // 2. robots.txt disallows all Anthropic crawlers/agents and stays readable (200) for crawlers (RFC 9309 §2.3.1.3)
        for ua in ["Mozilla/5.0 Chrome/126.0", "ClaudeBot/1.0"] {
            let robots = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/robots.txt")
                        .header(header::USER_AGENT, ua)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(robots.status(), StatusCode::OK, "robots.txt must be 200 for {ua}");
            assert_eq!(robots.headers().get("tdm-reservation").unwrap(), "1");
            let robots_body =
                String::from_utf8(to_bytes(robots.into_body(), 8192).await.unwrap().to_vec())
                    .unwrap();
            let lower_robots = robots_body.to_ascii_lowercase();
            for bot in [
                "claudebot",
                "claude-user",
                "claude-searchbot",
                "claude-agent",
                "anthropic-ai",
                "claude-web",
                "claude-code",
            ] {
                assert!(
                    lower_robots.contains(&format!("user-agent: {bot}")),
                    "robots.txt missing {bot}"
                );
            }
        }

        // 3. /.well-known/tdmrep.json parses with tdm-reservation: 1 and stays readable (200) for crawlers
        for ua in ["Mozilla/5.0 Chrome/126.0", "ClaudeBot/1.0"] {
            let tdm = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/.well-known/tdmrep.json")
                        .header(header::USER_AGENT, ua)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(tdm.status(), StatusCode::OK, "tdmrep.json must be 200 for {ua}");
            let tdm_json: serde_json::Value =
                serde_json::from_slice(&to_bytes(tdm.into_body(), 4096).await.unwrap()).unwrap();
            assert_eq!(tdm_json[0]["tdm-reservation"], 1);
        }

        // 4. All 6 Anthropic crawler/agent UAs + claude-code get 451 on web routes; HEAD returns empty body (RFC 9110 §9.3.2)
        for ua in [
            "Mozilla/5.0 (compatible; ClaudeBot/1.0; +claudebot@anthropic.com)",
            "Mozilla/5.0 (compatible; Claude-User/1.0; +https://support.claude.com)",
            "Mozilla/5.0 (compatible; Claude-SearchBot/1.0)",
            "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko; compatible; Claude-Agent/1.0) Chrome/154.0.0.0 Safari/537.36",
            "anthropic-ai/1.0",
            "claude-web/1.0",
            "claude-code/1.0.24",
        ] {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/")
                        .header(header::USER_AGENT, ua)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                resp.status(),
                StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS,
                "Expected 451 for UA: {ua}"
            );
            assert_eq!(resp.headers().get("tdm-reservation").unwrap(), "1");
            assert_eq!(resp.headers().get("x-robots-tag").unwrap(), "noai, noimageai");
        }

        let head_451 = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::HEAD)
                    .uri("/")
                    .header(header::USER_AGENT, "ClaudeBot/1.0")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(head_451.status(), StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS);
        assert!(to_bytes(head_451.into_body(), 1024).await.unwrap().is_empty());

        // 4b. Duplicate User-Agent / originator headers and non-UTF-8 obs-text bytes cannot bypass 451
        let dup_ua_req = Request::builder()
            .uri("/")
            .header(header::USER_AGENT, "Mozilla/5.0 Chrome/126.0")
            .header(header::USER_AGENT, "ClaudeBot/1.0")
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            app.clone().oneshot(dup_ua_req).await.unwrap().status(),
            StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS
        );

        let obs_ua_req = Request::builder()
            .uri("/")
            .header(
                header::USER_AGENT,
                HeaderValue::from_bytes(b"ClaudeBot/1.0 \x80").unwrap(),
            )
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            app.clone().oneshot(obs_ua_req).await.unwrap().status(),
            StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS
        );

        let orig_claude_req = Request::builder()
            .uri("/")
            .header(header::USER_AGENT, "Mozilla/5.0 Chrome/126.0")
            .header("originator", "claude-code")
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            app.clone().oneshot(orig_claude_req).await.unwrap().status(),
            StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS
        );

        // 5. Crawler/agent UAs still get 451 even on gateway endpoints; claude-code passes to gateway client_gate (403 JSON)
        let crawler_gw = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/v1/responses")
                    .header(header::USER_AGENT, "Claude-Agent/1.0")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(crawler_gw.status(), StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS);

        let cli_gw = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/v1/responses")
                    .header(header::USER_AGENT, "claude-code/1.0.24")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(cli_gw.status(), StatusCode::OK);

        // 6. Codex CLI & OpenAI SDK are unaffected
        for allowed_ua in ["codex_cli_rs/0.177.3", "OpenAI/Python 1.99.0"] {
            let ok = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::POST)
                        .uri("/v1/responses")
                        .header(header::USER_AGENT, allowed_ua)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(ok.status(), StatusCode::OK);
        }

        // 7. Embedded constants stay in sync with frontend/public static policy files (unconditional)
        let repo_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..");
        let pub_robots = repo_root.join("frontend/public/robots.txt");
        assert_eq!(
            std::fs::read_to_string(&pub_robots)
                .unwrap_or_else(|e| panic!("missing {}: {e}", pub_robots.display())),
            ROBOTS_TXT_CONTENT
        );
        let pub_tdm = repo_root.join("frontend/public/.well-known/tdmrep.json");
        assert_eq!(
            std::fs::read_to_string(&pub_tdm)
                .unwrap_or_else(|e| panic!("missing {}: {e}", pub_tdm.display())),
            TDMREP_JSON_CONTENT
        );

        // 8. BE-11: CSP contains `object-src 'none'`, Permissions-Policy is set, and Anthropic protocol headers are blocked (451 on web, passed through on gateway gate)
        assert!(
            normal
                .headers()
                .get(header::CONTENT_SECURITY_POLICY)
                .unwrap()
                .to_str()
                .unwrap()
                .contains("object-src 'none'")
        );
        assert_eq!(
            normal.headers().get("permissions-policy").unwrap(),
            "camera=(), microphone=(), geolocation=()"
        );
        assert!(normal.headers().get(header::STRICT_TRANSPORT_SECURITY).is_none());

        for (hdr_name, hdr_val) in [
            ("anthropic-version", "2023-06-01"),
            ("anthropic-beta", "prompt-caching-2024-07-31"),
        ] {
            let web_451 = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/")
                        .header(header::USER_AGENT, "Mozilla/5.0 Chrome/126.0")
                        .header(hdr_name, hdr_val)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                web_451.status(),
                StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS,
                "BE-11: non-gateway request with {hdr_name} must return 451"
            );

            // Gateway endpoint lets check_inbound_client_gate return structured 403 JSON
            let gw_pass = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::POST)
                        .uri("/v1/responses")
                        .header(header::USER_AGENT, "codex_cli_rs/0.177.3")
                        .header(hdr_name, hdr_val)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(gw_pass.status(), StatusCode::OK);
        }

        // 9. BE-11: HSTS emitted when enable_hsts = true (PUBLIC_BASE_URL=https://...)
        assert!(should_enable_hsts(Some("https://api.example.com")));
        assert!(!should_enable_hsts(Some("http://localhost:8080")));
        assert!(!should_enable_hsts(Some("https://evil.com';rm -rf /")));
        assert!(!should_enable_hsts(None));

        let app_hsts = Router::new()
            .route("/", get(|| async { "ok" }))
            .layer(axum::middleware::from_fn_with_state(
                true,
                security_headers_middleware_with_hsts,
            ));
        let hsts_resp = app_hsts
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(hsts_resp.status(), StatusCode::OK);
        assert_eq!(
            hsts_resp.headers().get(header::STRICT_TRANSPORT_SECURITY).unwrap(),
            "max-age=31536000; includeSubDomains"
        );
    }

    #[tokio::test]
    async fn be06_be08_be10_cors_scoping_loopback_gating_and_two_phase_spa_404() {
        let tmp_guard = TempDirGuard(std::env::temp_dir().join(format!(
            "apicloud-be06-be10-test-{}",
            uuid::Uuid::new_v4()
        )));
        let tmp = &tmp_guard.0;
        let assets = tmp.join("assets");
        let well_known = tmp.join(".well-known");
        std::fs::create_dir_all(&assets).unwrap();
        std::fs::create_dir_all(&well_known).unwrap();
        std::fs::write(tmp.join("index.html"), "<!doctype html><html>spa</html>").unwrap();
        std::fs::write(tmp.join("favicon.svg"), "<svg/>").unwrap();
        std::fs::write(assets.join("app-abc.js"), "console.log('ok');").unwrap();
        std::fs::write(well_known.join("security.txt"), "Contact: sec@example.com").unwrap();

        let assets_service = ServeDir::new(&assets)
            .precompressed_br()
            .precompressed_gzip();
        let serve = ServeDir::new(tmp)
            .precompressed_br()
            .precompressed_gzip()
            .fallback(ServeFile::new(tmp.join("index.html")));
        let static_router = Router::new()
            .nest_service("/assets", assets_service)
            .fallback_service(serve)
            .layer(axum::middleware::from_fn(static_cache_control_middleware));

        let cors_layer = build_cors_layer(Vec::new(), true, false);
        let api_router = Router::new()
            .route("/api/v1/ping", get(|| async { "pong" }))
            .layer(cors_layer);

        let app = Router::new()
            .route("/.well-known/tdmrep.json", get(tdmrep_json_handler))
            .merge(api_router)
            .fallback_service(static_router)
            .layer(axum::middleware::from_fn_with_state(
                false,
                security_headers_middleware_with_hsts,
            ));

        // BE-06: Static assets and `/` do NOT emit `Vary: origin`, while keeping security headers!
        for p in ["/", "/assets/app-abc.js", "/favicon.svg"] {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(p)
                        .header(header::ORIGIN, "https://example.com")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "path {p}");
            let vary_vals: Vec<String> = resp
                .headers()
                .get_all(header::VARY)
                .iter()
                .filter_map(|v| v.to_str().ok())
                .map(|s| s.to_ascii_lowercase())
                .collect();
            assert!(
                !vary_vals.iter().any(|v| v.contains("origin")),
                "BE-06: {p} must not emit Vary: origin, got {vary_vals:?}"
            );
            assert!(has_vary_accept_encoding(resp.headers()));
            assert_eq!(resp.headers().get(header::X_FRAME_OPTIONS).unwrap(), "DENY");
            assert!(resp.headers().contains_key("permissions-policy"));
        }

        // BE-08: Default localhost CORS allowed ONLY when Host is loopback; rejected for public Host or untrusted peer spoofing X-Forwarded-Host
        let local_ok = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::OPTIONS)
                    .uri("/api/v1/ping")
                    .header(header::HOST, "localhost:8080")
                    .header(header::ORIGIN, "http://localhost:5173")
                    .header(header::ACCESS_CONTROL_REQUEST_METHOD, "GET")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(local_ok.status(), StatusCode::OK);
        assert_eq!(
            local_ok.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN),
            Some(&HeaderValue::from_static("http://localhost:5173"))
        );

        let public_host_deny = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::OPTIONS)
                    .uri("/api/v1/ping")
                    .header(header::HOST, "api.example.com")
                    .header(header::ORIGIN, "http://localhost:3000")
                    .header(header::ACCESS_CONTROL_REQUEST_METHOD, "GET")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(
            public_host_deny
                .headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .is_none(),
            "BE-08: public Host must reject http://localhost:3000 origin"
        );

        // Untrusted public TCP peer spoofing X-Forwarded-Host: localhost:8080 must be ignored
        let mut spoof_req = Request::builder()
            .method(Method::OPTIONS)
            .uri("/api/v1/ping")
            .header(header::HOST, "api.example.com")
            .header("x-forwarded-host", "localhost:8080")
            .header(header::ORIGIN, "http://localhost:3000")
            .header(header::ACCESS_CONTROL_REQUEST_METHOD, "GET")
            .body(Body::empty())
            .unwrap();
        spoof_req
            .extensions_mut()
            .insert(ConnectInfo("203.0.113.55:44321".parse::<SocketAddr>().unwrap()));
        let spoof_resp = app.clone().oneshot(spoof_req).await.unwrap();
        assert!(
            spoof_resp
                .headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .is_none(),
            "BE-08: untrusted public peer must not spoof X-Forwarded-Host to gain localhost CORS"
        );

        // BE-10: Two-phase SPA 404 blocks probes without breaking real static files or SPA routes
        for blocked in [
            "/.git/config",
            "/.env",
            "/.env.local",
            "/.vite/manifest.json",
            "//xmlrpc.php",
            "//wp-includes/wlwmanifest.xml",
            "/config.yaml",
            "/backup.sql",
            "/js/missing.js",
            "/missing.png",
            "/.well-known/.env",
            "/.well-known/shell.php",
            "/.well-known/missing.json",
        ] {
            let r = app
                .clone()
                .oneshot(Request::builder().uri(blocked).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(
                r.status(),
                StatusCode::NOT_FOUND,
                "BE-10: expected 404 for scanner/missing static path {blocked}"
            );
        }

        for allowed in [
            "/",
            "/admin/users",
            "/favicon.svg",
            "/assets/app-abc.js",
            "/.well-known/tdmrep.json",
            "/.well-known/security.txt",
        ] {
            let r = app
                .clone()
                .oneshot(Request::builder().uri(allowed).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(
                r.status(),
                StatusCode::OK,
                "BE-10: expected 200 for legitimate path {allowed}"
            );
        }

        // Verify explicit CIDR peer trust helper (shared with auth.rs)
        let cidrs = vec!["203.0.113.0/24".to_string()];
        assert!(crate::auth::peer_is_trusted_proxy_with_cidrs(
            true,
            Some("203.0.113.9:443".parse().unwrap()),
            &cidrs
        ));
        assert!(!crate::auth::peer_is_trusted_proxy_with_cidrs(
            true,
            Some("10.0.0.5:443".parse().unwrap()),
            &cidrs
        ));
        assert!(!crate::auth::peer_is_trusted_proxy_with_cidrs(
            false,
            Some("127.0.0.1:443".parse().unwrap()),
            &[]
        ));
    }

    #[tokio::test]
    async fn test_bind_low_latency_tcp_listener_accepts_nodelay_connection() {
        use axum::serve::{Listener as _, ListenerExt as _};
        let mut listener =
            bind_low_latency_tcp_listener("127.0.0.1:0".parse().unwrap())
                .unwrap()
                .tap_io(|tcp_stream| {
                    let _ = tcp_stream.set_nodelay(true);
                });
        let addr = listener.local_addr().unwrap();
        let connect_fut = tokio::net::TcpStream::connect(addr);
        let ((server_stream, _), connected) = tokio::join!(listener.accept(), connect_fut);
        let _client_stream = connected.unwrap();
        assert!(
            server_stream.nodelay().unwrap(),
            "tap_io callback must automatically enable TCP_NODELAY on accepted sockets"
        );
    }

    #[tokio::test]
    async fn test_rfc8470_early_data_replay_guard() {
        let app = Router::new()
            .route("/v1/responses", axum::routing::get(|| async { "ok" }).post(|| async { "ok" }))
            .route("/api/v1/me/keys", axum::routing::post(|| async { "ok" }).delete(|| async { "ok" }))
            .route("/v1/models", axum::routing::get(|| async { "ok" }))
            .layer(axum::middleware::from_fn(security_headers_middleware));

        // 1. Safe GET/HEAD/OPTIONS without Upgrade pass through even with Early-Data: 1
        for method in [Method::GET, Method::HEAD, Method::OPTIONS] {
            let r = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri("/v1/models")
                        .header("early-data", "1")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_ne!(r.status(), StatusCode::TOO_EARLY);
        }

        // 2. Non-idempotent POST / DELETE with Early-Data: 1 MUST be rejected with 425 Too Early
        for (method, uri) in [
            (Method::POST, "/v1/responses"),
            (Method::POST, "/api/v1/me/keys"),
            (Method::DELETE, "/api/v1/me/keys"),
        ] {
            let r = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(uri)
                        .header("early-data", "1")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::TOO_EARLY, "expected 425 for {uri}");
            assert!(r.headers().contains_key(header::X_CONTENT_TYPE_OPTIONS));
        }

        // 3. WebSocket GET Upgrade with Early-Data: 1 MUST be rejected with 425 Too Early
        let ws_early = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/v1/responses")
                    .header("early-data", "1")
                    .header(header::UPGRADE, "websocket")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ws_early.status(), StatusCode::TOO_EARLY);

        // 3b. RFC 8470 §5.1 fail-closed: folded/malformed/non-UTF-8 Early-Data headers MUST be rejected
        for folded in ["1, 1", "0, 1", "1;foo", "true", "0, 0"] {
            let r = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::POST)
                        .uri("/v1/responses")
                        .header("early-data", folded)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                r.status(),
                StatusCode::TOO_EARLY,
                "RFC 8470 fail-closed must reject folded/malformed Early-Data: {folded:?}"
            );
        }
        let non_utf8_early = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/v1/responses")
                    .header("early-data", HeaderValue::from_bytes(&[0x31, 0xff]).unwrap())
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(non_utf8_early.status(), StatusCode::TOO_EARLY);

        // 3c. RFC 9110 §9.3.2: HEAD hitting 425 MUST return an empty body
        let head_early = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::HEAD)
                    .uri("/v1/models")
                    .header("early-data", "1")
                    .header(header::UPGRADE, "websocket")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(head_early.status(), StatusCode::TOO_EARLY);
        let head_body = axum::body::to_bytes(head_early.into_body(), 1024)
            .await
            .unwrap();
        assert!(head_body.is_empty(), "HEAD 425 response must have empty body");

        // 4. Normal POST without Early-Data (or with Early-Data: 0 / empty) succeeds normally
        for ed in [None, Some("0"), Some("")] {
            let mut b = Request::builder().method(Method::POST).uri("/v1/responses");
            if let Some(v) = ed {
                b = b.header("early-data", v);
            }
            let r = app.clone().oneshot(b.body(Body::empty()).unwrap()).await.unwrap();
            assert_eq!(r.status(), StatusCode::OK);
        }
    }
}
