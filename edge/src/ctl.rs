use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context as _, bail};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use crate::config::{EdgeConfig, RouteMode, ensure_private_dir, redact_proxy_url, validate_proxy_url};
use crate::http_proxy::{EdgeAppState, ProbeObservation};
use crate::router::{MetricsSnapshot, RouteStatusItem};

const MAX_CTL_LINE_BYTES: usize = 16 * 1024;
const CTL_CLIENT_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum CtlRequest {
    Status,
    Bench,
    SetRouteMode { mode: RouteMode },
    SetExplicitProxy { proxy: String },
    RegisterProbe { nonce: String },
    TakeProbe { nonce: String },
    PurgeModelsCache,
    ReloadConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonStatusPayload {
    pub running: bool,
    pub version: String,
    pub git_sha: String,
    pub pid: u32,
    pub listen_addr: String,
    pub upstreams: Vec<String>,
    pub active_upstream: Option<String>,
    pub active_cf_pop: Option<String>,
    pub route_mode: RouteMode,
    pub explicit_proxy_redacted: String,
    pub active_route_id: Option<String>,
    pub routes: Vec<RouteStatusItem>,
    pub metrics: MetricsSnapshot,
    pub zstd_saved_bytes: u64,
    pub models_cache_entries: u64,
    pub ws_prewarm_slots: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CtlResponse {
    Status(Box<DaemonStatusPayload>),
    Bench { routes: Vec<RouteStatusItem> },
    Ok { message: String },
    ProbeResult { observation: Option<ProbeObservation> },
    Error { message: String },
}

pub fn bind_ctl_uds_listener(sock_path: &Path) -> anyhow::Result<UnixListener> {
    if let Some(parent) = sock_path.parent() {
        ensure_private_dir(parent)?;
    }
    if sock_path.exists() {
        let _ = fs::remove_file(sock_path);
    }

    let listener = UnixListener::bind(sock_path)
        .with_context(|| format!("bind UDS {}", sock_path.display()))?;
    #[cfg(unix)]
    fs::set_permissions(sock_path, fs::Permissions::from_mode(0o600))
        .with_context(|| format!("chmod 0600 {}", sock_path.display()))?;
    Ok(listener)
}

pub async fn serve_ctl_uds(
    sock_path: PathBuf,
    config_path: PathBuf,
    state: EdgeAppState,
    shutdown: CancellationToken,
) -> anyhow::Result<()> {
    let listener = bind_ctl_uds_listener(&sock_path)?;
    serve_ctl_uds_with_listener(listener, sock_path, config_path, state, shutdown).await
}

pub async fn serve_ctl_uds_with_listener(
    listener: UnixListener,
    sock_path: PathBuf,
    config_path: PathBuf,
    state: EdgeAppState,
    shutdown: CancellationToken,
) -> anyhow::Result<()> {
    loop {
        tokio::select! {
            _ = shutdown.cancelled() => {
                break;
            }
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, _)) => {
                        let st = state.clone();
                        let cfg_p = config_path.clone();
                        tokio::spawn(async move {
                            if let Err(e) = handle_ctl_conn(stream, &cfg_p, &st).await {
                                debug!(error = %e, "UDS control connection ended");
                            }
                        });
                    }
                    Err(e) => {
                        warn!(error = %e, "UDS accept error");
                    }
                }
            }
        }
    }

    let _ = fs::remove_file(&sock_path);
    Ok(())
}

/// Serialized zero-downtime config reload shared by UDS `CtlRequest::ReloadConfig` and Unix `SIGHUP`:
/// - Serializes against concurrent UDS config writers via `state.cfg_write_lock`
/// - Compares normalized `SocketAddr` for `listen_addr`
/// - Hot-applies updated `/models` soft/hard TTLs even when routing topology is unchanged
/// - Preserves hot H2 pools & `/models` cache when routing topology is unchanged
pub async fn reload_config_from_disk(
    state: &EdgeAppState,
    config_path: &Path,
) -> Result<bool, String> {
    let _guard = state.cfg_write_lock.lock().await;
    let cfg = EdgeConfig::load_or_default(config_path)
        .map_err(|e| format!("failed to load config: {e}"))?;
    let current_cfg = state.router.config_snapshot();
    let new_listen = cfg
        .parsed_listen_addr()
        .map_err(|e| format!("invalid listen_addr in config: {e}"))?;
    let cur_listen = current_cfg
        .parsed_listen_addr()
        .map_err(|e| format!("invalid active listen_addr: {e}"))?;
    if new_listen != cur_listen {
        return Err(format!(
            "listen_addr changed ({cur_listen} -> {new_listen}); restart daemon via launchctl kickstart to rebind"
        ));
    }
    let rebuilt = state
        .router
        .reload_config(cfg)
        .await
        .map_err(|e| format!("failed to reload config: {e}"))?;
    // Read clamped/normalized TTLs from the active router snapshot after `validate_and_normalize()`.
    let normalized = state.router.config_snapshot();
    state.models_cache.update_ttls(
        Duration::from_secs(normalized.models_soft_ttl_secs),
        Duration::from_secs(normalized.models_hard_ttl_secs),
    );
    if rebuilt {
        state.models_cache.invalidate_all();
    }
    Ok(rebuilt)
}

async fn handle_ctl_conn(
    stream: UnixStream,
    config_path: &Path,
    state: &EdgeAppState,
) -> anyhow::Result<()> {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half.take(MAX_CTL_LINE_BYTES as u64));
    let mut line = String::new();
    let n = tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line)).await??;
    if n == 0 {
        return Ok(());
    }

    let resp = match serde_json::from_str::<CtlRequest>(line.trim()) {
        Ok(req) => execute_ctl_request(req, config_path, state).await,
        Err(e) => CtlResponse::Error {
            message: format!("invalid control request JSON: {e}"),
        },
    };
    let mut encoded = serde_json::to_string(&resp)?;
    encoded.push('\n');
    write_half.write_all(encoded.as_bytes()).await?;
    write_half.flush().await?;
    Ok(())
}

async fn execute_ctl_request(
    req: CtlRequest,
    config_path: &Path,
    state: &EdgeAppState,
) -> CtlResponse {
    match req {
        CtlRequest::Status => {
            let (cfg, active_route_id, routes, metrics) = state.router.status_snapshot();
            let active_item = routes.iter().find(|r| r.active);
            let active_upstream = active_item
                .map(|r| r.upstream.clone())
                .or_else(|| cfg.upstreams.first().cloned());
            let active_cf_pop = active_item.and_then(|r| r.cf_pop.clone());
            state
                .models_cache
                .sync_epoch(state.router.topology_epoch());
            let zstd_saved_bytes = metrics
                .zstd_raw_bytes
                .saturating_sub(metrics.zstd_compressed_bytes);
            CtlResponse::Status(Box::new(DaemonStatusPayload {
                running: true,
                version: env!("CARGO_PKG_VERSION").to_string(),
                git_sha: env!("APICLOUD_EDGE_GIT_SHA").to_string(),
                pid: std::process::id(),
                listen_addr: cfg.listen_addr,
                upstreams: cfg.upstreams,
                active_upstream,
                active_cf_pop,
                route_mode: cfg.route_mode,
                explicit_proxy_redacted: redact_proxy_url(&cfg.explicit_proxy),
                active_route_id,
                routes,
                metrics,
                zstd_saved_bytes,
                models_cache_entries: state.models_cache.entry_count(),
                ws_prewarm_slots: state.router.ws_transport_pool.active_slot_count(),
            }))
        }
        CtlRequest::Bench => {
            let routes = state.router.probe_all_once().await;
            CtlResponse::Bench { routes }
        }
        CtlRequest::SetRouteMode { mode } => {
            let _guard = state.cfg_write_lock.lock().await;
            let mut cfg = state.router.config_snapshot();
            cfg.route_mode = mode;
            if let Err(e) = cfg.save_atomic(config_path) {
                return CtlResponse::Error {
                    message: format!("failed to persist config: {e}"),
                };
            }
            match state.router.reload_config(cfg).await {
                Ok(rebuilt) => {
                    if rebuilt {
                        state.models_cache.invalidate_all();
                    }
                }
                Err(e) => {
                    return CtlResponse::Error {
                        message: format!("failed to reload router: {e}"),
                    };
                }
            }
            CtlResponse::Ok {
                message: format!("route_mode updated to '{}'", mode.as_str()),
            }
        }
        CtlRequest::SetExplicitProxy { proxy } => {
            let trimmed = proxy.trim().to_string();
            if !trimmed.is_empty()
                && let Err(e) = validate_proxy_url(&trimmed)
            {
                return CtlResponse::Error {
                    message: e.to_string(),
                };
            }
            let _guard = state.cfg_write_lock.lock().await;
            let mut cfg = state.router.config_snapshot();
            cfg.explicit_proxy = trimmed.clone();
            if let Err(e) = cfg.save_atomic(config_path) {
                return CtlResponse::Error {
                    message: format!("failed to persist config: {e}"),
                };
            }
            match state.router.reload_config(cfg).await {
                Ok(rebuilt) => {
                    if rebuilt {
                        state.models_cache.invalidate_all();
                    }
                }
                Err(e) => {
                    return CtlResponse::Error {
                        message: format!("failed to reload router: {e}"),
                    };
                }
            }
            let shown = if trimmed.is_empty() {
                "(cleared)".to_string()
            } else {
                redact_proxy_url(&trimmed)
            };
            CtlResponse::Ok {
                message: format!("explicit_proxy updated to {shown}"),
            }
        }
        CtlRequest::RegisterProbe { nonce } => {
            if nonce.len() < 16 || nonce.len() > 128 {
                return CtlResponse::Error {
                    message: "invalid probe nonce length".into(),
                };
            }
            state.probes.register_nonce(nonce);
            CtlResponse::Ok {
                message: "probe nonce registered".into(),
            }
        }
        CtlRequest::TakeProbe { nonce } => {
            let observation = state.probes.take_observation(&nonce);
            CtlResponse::ProbeResult { observation }
        }
        CtlRequest::PurgeModelsCache => {
            state.models_cache.invalidate_all();
            state.router.clear_zstd_support();
            state.router.ws_transport_pool.clear_all().await;
            CtlResponse::Ok {
                message: "models cache, zstd state, and prewarmed WS slots cleared".into(),
            }
        }
        CtlRequest::ReloadConfig => match reload_config_from_disk(state, config_path).await {
            Ok(true) => CtlResponse::Ok {
                message: "config reloaded (routing topology updated)".into(),
            },
            Ok(false) => CtlResponse::Ok {
                message: "config reloaded (hot H2 pools & /models cache preserved)".into(),
            },
            Err(message) => CtlResponse::Error { message },
        },
    }
}

pub async fn send_ctl_request(sock_path: &Path, req: &CtlRequest) -> anyhow::Result<CtlResponse> {
    tokio::time::timeout(CTL_CLIENT_TIMEOUT, async move {
        let mut stream = UnixStream::connect(sock_path)
            .await
            .with_context(|| format!("connect UDS {}", sock_path.display()))?;
        let mut line = serde_json::to_string(req)?;
        line.push('\n');
        stream.write_all(line.as_bytes()).await?;
        stream.flush().await?;
        stream.shutdown().await?;

        let mut resp_buf = String::new();
        let mut reader = BufReader::new(stream.take(256 * 1024));
        reader.read_line(&mut resp_buf).await?;
        if resp_buf.trim().is_empty() {
            bail!("empty response from daemon UDS");
        }
        let parsed: CtlResponse = serde_json::from_str(resp_buf.trim())?;
        Ok(parsed)
    })
    .await
    .map_err(|_| anyhow::anyhow!("UDS control request timed out"))?
}
