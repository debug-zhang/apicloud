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
    load_or_create_secret, load_runtime_settings, load_scheduler_pool_data,
};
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
use axum::extract::DefaultBodyLimit;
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

    let (accounts, proxies) = load_scheduler_pool_data(&db, &aes_key).await?;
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
        models_sf: Arc::new(DashMap::new()),
        channel_monitor_l1: AppState::build_channel_monitor_l1(),
        channel_monitor_sf: AppState::build_channel_monitor_sf(),
        pricing_rev: Arc::new(AtomicU64::new(1)),
        filter_options_l1: AppState::build_filter_options_l1(),
        filter_options_sf: Arc::new(DashMap::new()),
        account_usage_l1: AppState::build_account_usage_l1(),
        account_usage_sf: Arc::new(Mutex::new(())),
        account_quota_refresh_sf: Arc::new(DashMap::new()),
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
                        }
                        InvalidationEvent::Settings => {
                            st.reload_runtime_settings().await;
                            // R2-060: Global fingerprint mode change evicts idle WS connections.
                            st.ws_pool.evict_all();
                        }
                        InvalidationEvent::ModelsCache => {
                            st.models_l1.invalidate_all();
                        }
                        InvalidationEvent::EwmaReset { account_id } => {
                            st.ewma.reset_account(account_id);
                            st.ws_pool.evict_account(account_id);
                            st.http_pool.evict_account(account_id);
                        }
                        InvalidationEvent::PricingOverrides => st.reload_pricing_overrides().await,
                        _ => {}
                    }
                });
            },
            // R2-193: Full state resync on PubSub reconnect after any Redis disconnect gap.
            move || {
                let st = state_resync.clone();
                tokio::spawn(async move {
                    st.reload_scheduler_snapshot().await;
                    st.reload_runtime_settings().await;
                    st.reload_pricing_overrides().await;
                    st.models_l1.invalidate_all();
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
            loop {
                tokio::select! {
                    _ = state_oauth.shutdown_token.cancelled() => break,
                    _ = ticker.tick() => {}
                }
                let snap = state_oauth.snapshots.load();
                let now = chrono::Utc::now();
                let refresh_horizon = now + chrono::Duration::minutes(10);
                for acc in snap.by_id.values() {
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
                    let has_rt = acc
                        .credentials
                        .get("refresh_token")
                        .and_then(|v| v.as_str())
                        .is_some_and(|s| !s.trim().is_empty());
                    if !has_rt {
                        continue;
                    }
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
                        // R2-194: HTTP request has its own 20s timeout inside oauth.rs; persistence is spawn-detached.
                        match state_oauth.refresh_and_persist_oauth_token(acc.id).await {
                            OAuthRefreshOutcome::Refreshed(_) => {}
                            OAuthRefreshOutcome::InProgressOrTransient(msg) => {
                                warn!(account_id = acc.id, error = %msg, "Proactive OAuth token refresh transient error");
                            }
                            OAuthRefreshOutcome::PermanentlyRejected(msg) => {
                                warn!(account_id = acc.id, error = %msg, "Proactive OAuth token refresh permanently rejected");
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
    let listener = tokio::net::TcpListener::bind(addr).await?;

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

pub fn build_router(state: AppState) -> Router {
    let max_body = state.cfg.max_body_size_bytes;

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
        .route("/v1/models/{model}", get(gateway_routes::get_single_model))
        .route("/models/{model}", get(gateway_routes::get_single_model))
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

    // Scoped CORS layer (F-039, R2-003): strict origin validation without wildcard or loose prefix matching.
    let allowed_origins = state.cfg.cors_allowed_origins.clone();
    let trust_proxy_headers = state.cfg.trust_proxy_headers;
    let cors_layer = CorsLayer::new()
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
            // Allow strict local loopback dev origins (http://localhost[:port] or http://127.0.0.1[:port])
            if origin_url.scheme() == "http"
                && (origin_host.eq_ignore_ascii_case("localhost") || origin_host == "127.0.0.1")
            {
                return true;
            }
            // Same-origin check matching exact host & expected scheme
            let host_header = if trust_proxy_headers {
                parts
                    .headers
                    .get("x-forwarded-host")
                    .or_else(|| parts.headers.get(header::HOST))
            } else {
                parts.headers.get(header::HOST)
            };
            let proto = if trust_proxy_headers {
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
            if let Some(host) = host_header
                .and_then(|h| h.to_str().ok())
                .map(|s| s.split(',').next().unwrap_or("").trim())
                && !host.is_empty()
            {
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
        ]);

    let mut router = Router::new()
        .route("/health", get(health_handler))
        .route("/healthz", get(health_handler))
        .route("/readyz", get(readyz_handler))
        .route("/robots.txt", get(robots_txt_handler))
        .route("/.well-known/tdmrep.json", get(tdmrep_json_handler))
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
        .with_state(state.clone());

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

    // R2-118: Apply security headers & CORS OUTERMOST so SPA HTML & static assets ALWAYS receive them!
    router
        .layer(axum::middleware::from_fn(security_headers_middleware))
        .layer(cors_layer)
}

async fn static_cache_control_middleware(
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let is_cacheable_method =
        *req.method() == axum::http::Method::GET || *req.method() == axum::http::Method::HEAD;
    let path = req.uri().path().to_string();
    // R2-126: Block direct access to precompressed `.gz` / `.br` files on disk.
    if path.ends_with(".gz") || path.ends_with(".br") {
        return StatusCode::NOT_FOUND.into_response();
    }
    let mut res = next.run(req).await;
    let status = res.status();
    if is_cacheable_method && (status == StatusCode::OK || status == StatusCode::NOT_MODIFIED) {
        // R2-126: Always emit Vary: Accept-Encoding for precompressed static responses.
        res.headers_mut()
            .entry(header::VARY)
            .or_insert_with(|| HeaderValue::from_static("Accept-Encoding"));
        if !res.headers().contains_key(header::CACHE_CONTROL) {
            let is_html = res
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .map(|ct| ct.to_ascii_lowercase().starts_with("text/html"))
                .unwrap_or(false);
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

async fn security_headers_middleware(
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

    let should_return_451 = !is_policy_doc
        && (matches_crawler_or_agent || (matches_any_claude && !is_gateway_gate));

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
        .entry(HeaderName::from_static("tdm-reservation"))
        .or_insert_with(|| HeaderValue::from_static("1"));
    headers
        .entry(HeaderName::from_static("x-robots-tag"))
        .or_insert_with(|| HeaderValue::from_static("noai, noimageai"));
    headers
        .entry(header::LINK)
        .or_insert_with(|| HeaderValue::from_static(MITNC_LICENSE_LINK));
    // R2-026: Add defensive Content-Security-Policy header.
    headers
        .entry(header::CONTENT_SECURITY_POLICY)
        .or_insert_with(|| {
            HeaderValue::from_static(
                "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; font-src 'self' data:; connect-src 'self' ws: wss:; frame-ancestors 'none'; base-uri 'self'; form-action 'self'",
            )
        });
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

        // 7. Embedded constants stay in sync with frontend/public static policy files
        let repo_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..");
        let pub_robots = repo_root.join("frontend/public/robots.txt");
        if pub_robots.exists() {
            assert_eq!(
                std::fs::read_to_string(&pub_robots).unwrap(),
                ROBOTS_TXT_CONTENT
            );
        }
        let pub_tdm = repo_root.join("frontend/public/.well-known/tdmrep.json");
        if pub_tdm.exists() {
            assert_eq!(
                std::fs::read_to_string(&pub_tdm).unwrap(),
                TDMREP_JSON_CONTENT
            );
        }
    }
}
