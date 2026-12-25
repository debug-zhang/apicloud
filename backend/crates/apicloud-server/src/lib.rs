pub mod auth;
pub mod http_error;
pub mod routes;
pub mod state;

use apicloud_core::budget::BodyMemoryBudget;
use apicloud_core::config::BootstrapConfig;
use apicloud_core::crypto::derive_aes_key;
use apicloud_core::pricing::PricingCatalog;
use apicloud_db::batcher::SettlementBatcher;
use apicloud_db::migrations::run_migrations;
use apicloud_db::partitions::{ensure_partitions, spawn_partition_maintainer};
use apicloud_db::repos::{
    auto_pause_expired_accounts, load_model_pricing_overrides, load_or_create_secret,
    load_runtime_settings, load_scheduler_pool_data,
};
use apicloud_openai::pool::UpstreamClientPool;
use apicloud_openai::ws::UpstreamWsPool;
use apicloud_redis::cache::{GatewayCaches, InvalidationEvent, spawn_pubsub_listener};
use apicloud_redis::client::RedisPool;
use apicloud_scheduler::ewma::EwmaTracker;
use apicloud_scheduler::scheduler::AccountScheduler;
use apicloud_scheduler::snapshot::{SchedulerPoolSnapshot, SnapshotStore};
use arc_swap::ArcSwap;
use axum::extract::DefaultBodyLimit;
use axum::http::{HeaderName, HeaderValue, Method, StatusCode, header};
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use dashmap::DashMap;
use rand::RngCore;
use serde_json::json;
use sqlx::postgres::PgPoolOptions;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::time::Duration;
use tower_http::compression::CompressionLayer;
use tower_http::cors::{AllowOrigin, CorsLayer};
use tower_http::services::{ServeDir, ServeFile};
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::prelude::*;

use crate::auth::hash_password;
use crate::routes::{
    admin_routes, auth_routes, gateway_routes, member_routes, public_routes, team_routes,
};
use crate::state::AppState;

/// Built-in container healthcheck (`apicloud healthcheck`) eliminating curl/wget in minimal images.
pub fn run_builtin_healthcheck(port: &str) -> i32 {
    use std::io::{Read, Write};
    use std::net::TcpStream;

    let addr = format!("127.0.0.1:{port}");
    let Ok(mut stream) = TcpStream::connect_timeout(
        &addr
            .parse()
            .unwrap_or_else(|_| SocketAddr::from(([127, 0, 0, 1], 8080))),
        Duration::from_secs(3),
    ) else {
        return 1;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));
    let req = format!("GET /health HTTP/1.1\r\nHost: localhost:{port}\r\nConnection: close\r\n\r\n");
    if stream.write_all(req.as_bytes()).is_err() {
        return 1;
    }
    let mut buf = [0u8; 256];
    let Ok(n) = stream.read(&mut buf) else {
        return 1;
    };
    let head = std::str::from_utf8(&buf[..n]).unwrap_or("");
    if head.starts_with("HTTP/1.1 200") || head.starts_with("HTTP/1.0 200") {
        0
    } else {
        1
    }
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
        .connect(&cfg.database_url)
        .await?;

    run_migrations(&db).await?;
    ensure_partitions(&db, 2).await?;
    if spawn_background_tasks {
        spawn_partition_maintainer(db.clone());
    }

    let redis = Arc::new(RedisPool::connect(&cfg.redis_url).await?);
    redis.ping().await?;

    let mut rand_bytes = [0u8; 32];
    rand::rng().fill_bytes(&mut rand_bytes);
    let fallback_jwt = hex::encode(rand_bytes);
    let jwt_secret = if cfg.jwt_secret.is_empty() {
        load_or_create_secret(&db, "jwt_secret", &fallback_jwt).await?
    } else {
        if cfg.jwt_secret.len() < 16 {
            anyhow::bail!("JWT_SECRET must be at least 16 bytes long");
        }
        cfg.jwt_secret.clone()
    };

    rand::rng().fill_bytes(&mut rand_bytes);
    let fallback_enc = hex::encode(rand_bytes);
    let enc_secret = if cfg.encryption_key.is_empty() {
        load_or_create_secret(&db, "encryption_key", &fallback_enc).await?
    } else {
        if cfg.encryption_key.len() < 16 {
            anyhow::bail!("ENCRYPTION_KEY must be at least 16 bytes long");
        }
        cfg.encryption_key.clone()
    };
    let aes_key = derive_aes_key(&enc_secret);

    bootstrap_initial_admin_and_group(&db, &cfg).await?;

    let runtime_settings = load_runtime_settings(&db).await?;
    (log_reloader)(&runtime_settings.log_level);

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
        http_pool.clone().spawn_evictor();
    }
    let ws_pool = Arc::new(UpstreamWsPool::new());
    let batcher = SettlementBatcher::spawn(db.clone());

    let state = AppState {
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
        aes_key,
        jwt_secret,
        log_reloader,
        models_l1: AppState::build_models_l1(),
        models_sf: Arc::new(DashMap::new()),
        oauth_states: AppState::build_oauth_states(),
        channel_monitor_l1: AppState::build_channel_monitor_l1(),
        channel_monitor_sf: AppState::build_channel_monitor_sf(),
        pricing_rev: Arc::new(AtomicU64::new(1)),
        filter_options_l1: AppState::build_filter_options_l1(),
        account_usage_l1: AppState::build_account_usage_l1(),
    };

    if spawn_background_tasks {
        let state_pubsub = state.clone();
        spawn_pubsub_listener(redis.clone(), caches.clone(), move |ev| {
            let st = state_pubsub.clone();
            tokio::spawn(async move {
                match ev {
                    InvalidationEvent::Scheduler => st.reload_scheduler_snapshot().await,
                    InvalidationEvent::Settings => st.reload_runtime_settings().await,
                    InvalidationEvent::ModelsCache => st.models_l1.invalidate_all(),
                    InvalidationEvent::EwmaReset { account_id } => {
                        st.ewma.reset_account(account_id);
                    }
                    InvalidationEvent::PricingOverrides => st.reload_pricing_overrides().await,
                    _ => {}
                }
            });
        });

        // Dedicated account expiry & stale table cleanup sweep (isolated from slow OAuth proxy refreshes)
        let state_exp = state.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(60));
            loop {
                ticker.tick().await;
                match auto_pause_expired_accounts(&state_exp.db).await {
                    Ok(n) if n > 0 => {
                        info!(paused = n, "Auto-paused expired OpenAI accounts");
                        state_exp.reload_scheduler_snapshot().await;
                    }
                    Err(e) => warn!("Account expiry sweep error: {e}"),
                    _ => {}
                }
            }
        });

        // Separate proactive OAuth token refresh loop with per-account timeout so one slow proxy never blocks others
        let state_oauth = state.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(60));
            loop {
                ticker.tick().await;
                let snap = state_oauth.snapshots.load();
                let refresh_horizon = chrono::Utc::now() + chrono::Duration::minutes(10);
                for acc in snap.by_id.values() {
                    if acc.status != "active" || !acc.auth_type.is_codex_oauth_like() {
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
                        match tokio::time::timeout(
                            Duration::from_secs(20),
                            state_oauth.refresh_and_persist_oauth_token(acc.id),
                        )
                        .await
                        {
                            Ok(Err(e)) => {
                                warn!(account_id = acc.id, "Proactive OAuth token refresh failed: {e}");
                            }
                            Err(_) => {
                                warn!(account_id = acc.id, "Proactive OAuth token refresh timed out");
                            }
                            Ok(Ok(_)) => {}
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
    info!(
        host = %cfg.server_host,
        port = cfg.server_port,
        tz = %cfg.timezone.name(),
        "Starting APICloud (Rust OpenAI-only API Relay)"
    );

    let state = init_app_state(cfg.clone(), log_reloader, true).await?;
    let app = build_router(state.clone());

    let addr: SocketAddr = format!("{}:{}", cfg.server_host, cfg.server_port).parse()?;
    let listener = tokio::net::TcpListener::bind(addr).await?;
    info!(%addr, "APICloud listening");

    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await?;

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
        .route("/v1/responses/compact", post(gateway_routes::responses_compact))
        .route("/responses/compact", post(gateway_routes::responses_compact))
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
        .route("/v1/chat/completions", post(gateway_routes::chat_completions))
        .route("/chat/completions", post(gateway_routes::chat_completions))
        .route("/v1/models", get(gateway_routes::list_models))
        .route("/models", get(gateway_routes::list_models))
        .route("/backend-api/codex/models", get(gateway_routes::list_models))
        .route("/v1/models/{model}", get(gateway_routes::get_single_model))
        .route("/models/{model}", get(gateway_routes::get_single_model))
        .route("/v1/embeddings", post(gateway_routes::embeddings))
        .route("/embeddings", post(gateway_routes::embeddings))
        .route("/v1/images/generations", post(gateway_routes::images_generations))
        .route("/images/generations", post(gateway_routes::images_generations))
        .route("/v1/images/edits", post(gateway_routes::images_edits))
        .route("/images/edits", post(gateway_routes::images_edits))
        .route("/v1/alpha/search", post(gateway_routes::alpha_search))
        .route("/alpha/search", post(gateway_routes::alpha_search))
        .route("/backend-api/codex/alpha/search", post(gateway_routes::alpha_search))
        .route("/v1/messages", post(gateway_routes::anthropic_messages))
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
        .route("/v1/sub2api/billing", get(gateway_routes::v1_sub2api_billing))
        .route(
            "/v1/analytics/codex/turn-costs",
            post(gateway_routes::codex_turn_costs_silent),
        )
        .layer(DefaultBodyLimit::max(max_body));

    let api_router = Router::new()
        .route("/api/v1/settings/public", get(auth_routes::get_public_settings))
        .route("/api/v1/auth/send-verify-code", post(auth_routes::send_verify_code))
        .route("/api/v1/auth/register", post(auth_routes::register))
        .route("/api/v1/auth/login", post(auth_routes::login))
        .route("/api/v1/auth/me", get(auth_routes::me))
        .route("/api/v1/auth/profile", put(auth_routes::update_profile))
        .route("/api/v1/auth/password", put(auth_routes::change_password))
        .route(
            "/api/v1/public/channel-monitor",
            get(public_routes::get_channel_monitor),
        )
        .route("/api/v1/public/key-lookup", post(public_routes::public_key_lookup))
        .route("/api/v1/teams/joinable", get(member_routes::list_joinable_teams))
        .route("/api/v1/me/join-team", post(member_routes::join_team))
        .route("/api/v1/me/switch-team", post(member_routes::switch_team))
        .route("/api/v1/me/dashboard", get(member_routes::get_member_dashboard))
        .route("/api/v1/me/groups", get(member_routes::list_member_groups))
        .route(
            "/api/v1/me/keys",
            get(member_routes::list_member_keys).post(member_routes::create_member_key),
        )
        .route("/api/v1/me/keys/{id}", delete(member_routes::delete_member_key))
        .route("/api/v1/me/usage", get(member_routes::list_member_usage))
        .route("/api/v1/me/errors", get(member_routes::list_member_errors))
        // Team Lead STRICTLY READ-ONLY (`GET` ONLY!)
        .route("/api/v1/team/{team_id}/overview", get(team_routes::team_overview))
        .route("/api/v1/team/{team_id}/members", get(team_routes::team_members))
        .route("/api/v1/team/{team_id}/keys", get(team_routes::team_keys))
        .route("/api/v1/team/{team_id}/usage", get(team_routes::team_usage_logs))
        .route("/api/v1/team/{team_id}/errors", get(team_routes::team_error_logs))
        .route("/api/v1/team/{team_id}/pools", get(team_routes::team_pools_health))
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
        .route("/api/v1/admin/users/{id}/role", put(admin_routes::set_user_system_role))
        .route("/api/v1/admin/users/{id}/quota", put(admin_routes::update_user_quota))
        .route(
            "/api/v1/admin/users/{id}/reset-quota",
            post(admin_routes::reset_user_quota),
        )
        .route("/api/v1/admin/users/{id}/team", put(admin_routes::reassign_user_team))
        .route("/api/v1/admin/keys", get(admin_routes::list_all_keys))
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
        .route("/api/v1/admin/openai/oauth/url", post(admin_routes::openai_oauth_url))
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
        .route("/api/v1/admin/audit-logs", get(admin_routes::list_audit_logs))
        .layer(DefaultBodyLimit::max(4 * 1024 * 1024))
        .layer(CompressionLayer::new());

    // Scoped CORS layer (F-039): allow configured origins or local dev origins; never `permissive()` wildcard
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
            // Same-origin check: only trust X-Forwarded-Host when trust_proxy_headers is enabled (CR-B-09)
            let host_header = if trust_proxy_headers {
                parts
                    .headers
                    .get("x-forwarded-host")
                    .or_else(|| parts.headers.get(header::HOST))
            } else {
                parts.headers.get(header::HOST)
            };
            if let Some(host) = host_header
                .and_then(|h| h.to_str().ok())
                .map(|s| s.split(',').next().unwrap_or("").trim())
                && !host.is_empty()
                && (trimmed.eq_ignore_ascii_case(&format!("https://{host}"))
                    || trimmed.eq_ignore_ascii_case(&format!("http://{host}")))
            {
                return true;
            }
            trimmed.starts_with("http://localhost:")
                || trimmed.starts_with("http://127.0.0.1:")
                || trimmed == "http://localhost"
                || trimmed == "http://127.0.0.1"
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
        .route(
            "/codex-apicloud-setup.sh",
            get(public_routes::serve_codex_setup_script),
        )
        .merge(gateway_router)
        .merge(api_router)
        .route("/api/{*rest}", axum::routing::any(api_not_found_handler))
        .route("/v1/{*rest}", axum::routing::any(api_not_found_handler))
        .layer(axum::middleware::from_fn(security_headers_middleware))
        .layer(cors_layer)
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
            .fallback(ServeFile::new(index_file));
        let static_router = Router::new()
            .nest_service("/assets", assets_service)
            .fallback_service(serve)
            .layer(axum::middleware::from_fn(static_cache_control_middleware));
        router = router.fallback_service(static_router);
    }

    router
}

async fn static_cache_control_middleware(
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let is_cacheable_method =
        *req.method() == axum::http::Method::GET || *req.method() == axum::http::Method::HEAD;
    let path = req.uri().path().to_string();
    let mut res = next.run(req).await;
    let status = res.status();
    if is_cacheable_method
        && (status == StatusCode::OK || status == StatusCode::NOT_MODIFIED)
        && !res.headers().contains_key(axum::http::header::CACHE_CONTROL)
    {
        let is_html = res
            .headers()
            .get(axum::http::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(|ct| ct.to_ascii_lowercase().starts_with("text/html"))
            .unwrap_or(false);
        let value = if path.starts_with("/assets/") && !is_html {
            axum::http::HeaderValue::from_static("public, max-age=31536000, immutable")
        } else if (path == "/favicon.svg" || path == "/favicon.ico") && !is_html {
            axum::http::HeaderValue::from_static("public, max-age=86400")
        } else {
            axum::http::HeaderValue::from_static("no-cache")
        };
        res.headers_mut()
            .insert(axum::http::header::CACHE_CONTROL, value);
    }
    res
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
    let mut res = next.run(req).await;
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
    if let Ok(val) = HeaderValue::from_str(&req_id) {
        headers.entry(HeaderName::from_static("x-request-id")).or_insert(val);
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

pub async fn bootstrap_initial_admin_and_group(
    db: &sqlx::PgPool,
    cfg: &BootstrapConfig,
) -> anyhow::Result<()> {
    let (admin_cnt,): (i64,) = sqlx::query_as(
        "SELECT COUNT(*) FROM users WHERE role = 'admin' AND status = 'active' AND deleted_at IS NULL",
    )
    .fetch_one(db)
    .await?;
    if admin_cnt == 0 {
        let email = cfg.admin_email.trim().to_ascii_lowercase();
        let pw_chars = cfg.admin_password.chars().count();
        if !(8..=128).contains(&pw_chars) {
            anyhow::bail!("ADMIN_PASSWORD must be 8-128 characters long");
        }
        if cfg.admin_password == "Admin123456!" {
            warn!("Bootstrapping initial administrator with default fallback password; configure ADMIN_PASSWORD immediately");
        }
        let pw_hash = hash_password(&cfg.admin_password)?;
        sqlx::query(
            r#"
            INSERT INTO users (email, username, password_hash, role, status, quota_limit_7d, concurrency_limit)
            VALUES ($1, 'Admin', $2, 'admin', 'active', NULL, 100)
            ON CONFLICT (email) DO UPDATE SET
                password_hash = EXCLUDED.password_hash,
                role = 'admin',
                status = 'active',
                deleted_at = NULL,
                token_version = users.token_version + 1,
                updated_at = now()
            "#,
        )
        .bind(&email)
        .bind(&pw_hash)
        .execute(db)
        .await?;
        info!(email = %email, "Bootstrapped initial administrator account");
    }

    let (grp_cnt,): (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM groups WHERE deleted_at IS NULL")
            .fetch_one(db)
            .await?;
    if grp_cnt == 0 {
        sqlx::query(
            "INSERT INTO groups (name, description, rate_multiplier) VALUES ('Default OpenAI Pool', 'Default OpenAI routing pool', 1.0)",
        )
        .execute(db)
        .await?;
        info!("Created default OpenAI routing group");
    }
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

    #[tokio::test]
    async fn static_cache_control_headers_match_asset_types() {
        let tmp = std::env::temp_dir().join(format!("apicloud-static-test-{}", uuid::Uuid::new_v4()));
        let assets = tmp.join("assets");
        std::fs::create_dir_all(&assets).unwrap();
        std::fs::write(tmp.join("index.html"), "<!doctype html><html></html>").unwrap();
        std::fs::write(tmp.join("favicon.svg"), "<svg/>").unwrap();
        std::fs::write(assets.join("app-1234.js"), "console.log(1);").unwrap();

        let assets_service = ServeDir::new(&assets)
            .precompressed_br()
            .precompressed_gzip();
        let serve = ServeDir::new(&tmp)
            .precompressed_br()
            .precompressed_gzip()
            .fallback(ServeFile::new(tmp.join("index.html")));
        let app = Router::new()
            .nest_service("/assets", assets_service)
            .fallback_service(serve)
            .layer(axum::middleware::from_fn(static_cache_control_middleware));

        let r_asset = app
            .clone()
            .oneshot(Request::builder().uri("/assets/app-1234.js").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(r_asset.status(), StatusCode::OK);
        assert_eq!(
            r_asset.headers().get(axum::http::header::CACHE_CONTROL).and_then(|v| v.to_str().ok()),
            Some("public, max-age=31536000, immutable")
        );

        let r_missing_asset = app
            .clone()
            .oneshot(Request::builder().uri("/assets/nonexistent-hash.js").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(
            r_missing_asset.status(),
            StatusCode::NOT_FOUND,
            "Missing /assets/* file must 404 instead of SPA fallback with immutable HTML"
        );
        assert!(
            r_missing_asset.headers().get(axum::http::header::CACHE_CONTROL).is_none(),
            "404 missing asset must not receive immutable Cache-Control"
        );

        let r_fav = app
            .clone()
            .oneshot(Request::builder().uri("/favicon.svg").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(r_fav.status(), StatusCode::OK);
        assert_eq!(
            r_fav.headers().get(axum::http::header::CACHE_CONTROL).and_then(|v| v.to_str().ok()),
            Some("public, max-age=86400")
        );

        let r_root = app
            .clone()
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(r_root.status(), StatusCode::OK);
        assert_eq!(
            r_root.headers().get(axum::http::header::CACHE_CONTROL).and_then(|v| v.to_str().ok()),
            Some("no-cache")
        );

        let r_spa = app
            .clone()
            .oneshot(Request::builder().uri("/admin/accounts").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(r_spa.status(), StatusCode::OK);
        assert_eq!(
            r_spa.headers().get(axum::http::header::CACHE_CONTROL).and_then(|v| v.to_str().ok()),
            Some("no-cache")
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
