use std::fs::OpenOptions;
use std::io::{self, BufRead, BufReader, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context as _, bail};
use serde_json::json;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use apicloud_edge::codex_cfg::{
    LoopbackQuadCheck, append_loopback_no_proxy_to_rc, detect_default_shell_rc,
    disable_edge_in_codex_config, enable_edge_in_codex_config, extract_origin_from_codex_base_url,
    format_loopback_origin, read_codex_provider_snapshot, url_is_loopback_edge,
    verify_loopback_four_tuple_direct,
};
use apicloud_edge::config::{
    DEFAULT_LOG_MAX_BYTES, EdgeConfig, EdgePaths, RotatingLogWriter, RouteMode,
    normalize_origin_url, redact_proxy_url, rotate_log_if_needed, validate_proxy_url,
    write_atomic_0600,
};
use apicloud_edge::ctl::{
    CtlRequest, CtlResponse, DaemonStatusPayload, bind_ctl_uds_listener, send_ctl_request,
    serve_ctl_uds_with_listener,
};
use apicloud_edge::http_proxy::EdgeAppState;
use apicloud_edge::launchd::{LaunchdController, MacosLaunchdController, render_launchd_plist};
use apicloud_edge::models_cache::ModelsCache;
use apicloud_edge::proxy_macos::{
    EnvProxySnapshot, ScutilProxyProvider, SystemProxyProvider, scutil_excludes_loopback_for,
};
use apicloud_edge::router::RouteManager;
use apicloud_edge::server::{bind_loopback_listener, serve_edge_http};
use apicloud_edge::tls::{SharedTlsContext, install_ring_crypto_provider};

#[tokio::main]
async fn main() -> ExitCode {
    install_ring_crypto_provider();
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() || matches!(args[0].as_str(), "-h" | "--help" | "help") {
        print_usage();
        return ExitCode::SUCCESS;
    }

    let res = match args[0].as_str() {
        "version" | "--version" | "-V" => {
            print_version();
            Ok(())
        }
        "daemon" => cmd_daemon(&args[1..]).await,
        "status" => cmd_status(&args[1..]).await,
        "bench" => cmd_bench(&args[1..]).await,
        "route" => cmd_route(&args[1..]).await,
        "reload" => cmd_reload(&args[1..]).await,
        "enable" => cmd_enable(&args[1..]).await,
        "disable" => cmd_disable(&args[1..]).await,
        "doctor" => cmd_doctor(&args[1..]).await,
        other => {
            eprintln!("Unknown subcommand: {other}\n");
            print_usage();
            return ExitCode::from(2);
        }
    };

    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("Error: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn print_version() {
    println!(
        "apicloud-edge {} ({}) [{}-{}]",
        env!("CARGO_PKG_VERSION"),
        env!("APICLOUD_EDGE_GIT_SHA"),
        std::env::consts::ARCH,
        std::env::consts::OS
    );
}

fn print_usage() {
    println!(
        "apicloud-edge {} — Local macOS Apple Silicon network accelerator for APICloud\n\n\
Usage:\n  \
  apicloud-edge daemon [--config <path>] [--log-file <path>]\n  \
  apicloud-edge status [--json]\n  \
  apicloud-edge bench  [--json]\n  \
  apicloud-edge route  <auto|proxy|direct>\n  \
  apicloud-edge route  set-proxy <url|none>\n  \
  apicloud-edge reload\n  \
  apicloud-edge enable [--upstream <origin>] [--capture-env-proxy] [--allow-gui-only] [--yes] [--force]\n  \
  apicloud-edge disable [--no-codex-edit]\n  \
  apicloud-edge doctor [--json]\n  \
  apicloud-edge version",
        env!("CARGO_PKG_VERSION")
    );
}

#[cfg(unix)]
fn stderr_matches_log_path(log_path: &Path) -> bool {
    use std::os::fd::AsFd;
    use std::os::unix::fs::MetadataExt;
    let Ok(path_meta) = std::fs::metadata(log_path) else {
        return false;
    };
    let Ok(dup_fd) = io::stderr().as_fd().try_clone_to_owned() else {
        return false;
    };
    let file = std::fs::File::from(dup_fd);
    let Ok(fd_meta) = file.metadata() else {
        return false;
    };
    fd_meta.dev() == path_meta.dev() && fd_meta.ino() == path_meta.ino()
}

#[cfg(not(unix))]
fn stderr_matches_log_path(_log_path: &Path) -> bool {
    false
}

fn init_tracing(log_path: &Path, explicit_log_file: bool) {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    // Activate `RotatingLogWriter` ONLY when `--log-file` was explicitly requested OR when `stderr`
    // is bound to the exact same `(dev, ino)` as `log_path` (i.e. launched by `launchd` with
    // `StandardErrorPath = daemon.log`). Pipe/custom-redirect/TTY invocations keep writing to stderr
    // without hijacking or polluting `$HOME/Library/Logs/apicloud-edge/daemon.log`.
    let use_rotating_file = explicit_log_file || stderr_matches_log_path(log_path);
    if use_rotating_file
        && let Ok(rot) = RotatingLogWriter::open(log_path.to_path_buf(), DEFAULT_LOG_MAX_BYTES)
    {
        let _ = tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_target(false)
            .with_ansi(false)
            .with_writer(Mutex::new(rot))
            .try_init();
        return;
    }
    if use_rotating_file {
        let _ = rotate_log_if_needed(log_path, DEFAULT_LOG_MAX_BYTES);
    }
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .try_init();
}

async fn cmd_daemon(args: &[String]) -> anyhow::Result<()> {
    let paths = EdgePaths::from_env()?;
    let mut config_path = paths.config_path.clone();
    let mut log_path = paths.log_path.clone();
    let mut explicit_log_file = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--config" => {
                i += 1;
                let Some(p) = args.get(i) else {
                    bail!("--config requires a path argument");
                };
                config_path = PathBuf::from(p);
            }
            "--log-file" => {
                i += 1;
                let Some(p) = args.get(i) else {
                    bail!("--log-file requires a path argument");
                };
                log_path = PathBuf::from(p);
                explicit_log_file = true;
            }
            other => bail!("unknown daemon argument: {other}"),
        }
        i += 1;
    }

    init_tracing(&log_path, explicit_log_file);

    let mut cfg = EdgeConfig::load_or_default(&config_path)?;
    let listen_addr = cfg.validate_and_normalize()?;
    let tls_ctx = SharedTlsContext::load_native()?;
    let env_snap = EnvProxySnapshot::from_process();
    let proxy_provider: Arc<dyn SystemProxyProvider> = Arc::new(ScutilProxyProvider);

    let router = Arc::new(RouteManager::new(
        cfg.clone(),
        listen_addr,
        tls_ctx,
        env_snap,
        proxy_provider,
    )?);
    let models_cache = Arc::new(ModelsCache::new(
        Duration::from_secs(cfg.models_soft_ttl_secs),
        Duration::from_secs(cfg.models_hard_ttl_secs),
    ));
    let shutdown = CancellationToken::new();
    let state = EdgeAppState::new_with_shutdown(
        Arc::clone(&router),
        models_cache,
        shutdown.clone(),
    );

    // Bind BOTH loopback HTTP listener AND UDS control socket synchronously before background tasks
    // so failure on either immediately exits daemon instead of running a half-headless process.
    let listener = bind_loopback_listener(listen_addr).await?;
    let uds_listener = bind_ctl_uds_listener(&paths.ctl_sock_path)?;

    if !cfg.upstreams.is_empty() {
        let router_probe = Arc::clone(&router);
        tokio::spawn(async move {
            router_probe.probe_all_once().await;
        });
    }
    router.spawn_maintenance(shutdown.clone());

    // Listen for SIGHUP to perform serialized zero-downtime config reload
    // (shares `state.cfg_write_lock`, normalizes listen_addr, updates TTLs, preserves hot H2 pools).
    #[cfg(unix)]
    {
        let hup_shutdown = shutdown.clone();
        let hup_state = state.clone();
        let hup_cfg_path = config_path.clone();
        tokio::spawn(async move {
            if let Ok(mut sig) =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())
            {
                loop {
                    tokio::select! {
                        _ = hup_shutdown.cancelled() => break,
                        Some(()) = sig.recv() => {
                            match apicloud_edge::ctl::reload_config_from_disk(
                                &hup_state,
                                &hup_cfg_path,
                            )
                            .await
                            {
                                Ok(rebuilt) => {
                                    info!(rebuilt, "Reloaded apicloud-edge config via SIGHUP");
                                }
                                Err(e) => warn!(error = %e, "SIGHUP config reload failed"),
                            }
                        }
                    }
                }
            }
        });
    }

    let uds_shutdown = shutdown.clone();
    let uds_state = state.clone();
    let uds_sock = paths.ctl_sock_path.clone();
    let uds_cfg_path = config_path.clone();
    let uds_task = tokio::spawn(async move {
        if let Err(e) =
            serve_ctl_uds_with_listener(uds_listener, uds_sock, uds_cfg_path, uds_state, uds_shutdown)
                .await
        {
            warn!(error = %e, "UDS control server exited with error");
        }
    });

    info!(
        version = env!("CARGO_PKG_VERSION"),
        listen = %listen_addr,
        upstreams = ?cfg.upstreams,
        "apicloud-edge daemon started"
    );

    let sig_shutdown = shutdown.clone();
    tokio::spawn(async move {
        wait_for_shutdown_signal().await;
        info!("Shutdown signal received; draining apicloud-edge");
        sig_shutdown.cancel();
    });

    serve_edge_http(listener, state, shutdown).await?;
    let _ = uds_task.await;
    Ok(())
}

async fn wait_for_shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let term = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {}
        _ = term => {}
    }
}

async fn cmd_status(args: &[String]) -> anyhow::Result<()> {
    let mut as_json = false;
    for a in args {
        match a.as_str() {
            "--json" => as_json = true,
            other => bail!("unknown status argument: {other}"),
        }
    }
    let paths = EdgePaths::from_env()?;
    let resp = send_ctl_request(&paths.ctl_sock_path, &CtlRequest::Status).await?;
    match resp {
        CtlResponse::Status(st) => {
            if as_json {
                println!("{}", serde_json::to_string_pretty(&st)?);
            } else {
                print_human_status(&st);
            }
            Ok(())
        }
        CtlResponse::Error { message } => bail!("{message}"),
        other => bail!("unexpected status response: {other:?}"),
    }
}

fn print_human_status(st: &DaemonStatusPayload) {
    println!("apicloud-edge {} ({}) [pid={}]", st.version, st.git_sha, st.pid);
    println!("  Listen:          http://{}", st.listen_addr);
    println!("  Route mode:      {}", st.route_mode.as_str());
    println!(
        "  Explicit proxy:  {}",
        if st.explicit_proxy_redacted.is_empty() {
            "(none)"
        } else {
            &st.explicit_proxy_redacted
        }
    );
    println!(
        "  Cache / WS pool: {} /models entries, {} prewarmed WS tunnel(s)",
        st.models_cache_entries, st.ws_prewarm_slots
    );
    let m = &st.metrics;
    let saved_pct = if m.zstd_raw_bytes > 0 {
        (1.0 - (m.zstd_compressed_bytes as f64 / m.zstd_raw_bytes as f64)) * 100.0
    } else {
        0.0
    };
    println!(
        "  Metrics:         reqs={} ws={} (prewarm_hits={}) models_hits={}/{} zstd_reqs={} (saved {:.1}%)",
        m.requests_total,
        m.ws_connections_total,
        m.ws_prewarm_hits,
        m.models_cache_hits,
        m.models_cache_hits + m.models_cache_misses,
        m.zstd_compressed_requests,
        saved_pct
    );
    println!("  Routes:");
    for r in &st.routes {
        let marker = if r.active { "*" } else { " " };
        let ewma = r
            .ewma_rtt_ms
            .map(|v| format!("{v:.0}ms"))
            .unwrap_or_else(|| "-".into());
        let pop = r.cf_pop.as_deref().unwrap_or("-");
        let via = r.proxy_redacted.as_deref().unwrap_or("direct");
        let src = r
            .proxy_source
            .as_deref()
            .map(|s| format!(" [{s}]"))
            .unwrap_or_default();
        println!(
            "   {marker} {} via {via}{src} | healthy={} ewma={ewma} pop={pop} errs={}",
            r.upstream, r.healthy, r.consecutive_errors
        );
    }
}

async fn cmd_bench(args: &[String]) -> anyhow::Result<()> {
    let mut as_json = false;
    for a in args {
        match a.as_str() {
            "--json" => as_json = true,
            other => bail!("unknown bench argument: {other}"),
        }
    }
    let paths = EdgePaths::from_env()?;
    let resp = send_ctl_request(&paths.ctl_sock_path, &CtlRequest::Bench).await?;
    match resp {
        CtlResponse::Bench { routes } => {
            if as_json {
                println!("{}", serde_json::to_string_pretty(&routes)?);
            } else {
                println!("Benchmark results:");
                for r in &routes {
                    let marker = if r.active { "*" } else { " " };
                    let rtt = r
                        .last_rtt_ms
                        .map(|v| format!("{v:.0}ms"))
                        .unwrap_or_else(|| "ERR".into());
                    let pop = r.cf_pop.as_deref().unwrap_or("-");
                    let via = r.proxy_redacted.as_deref().unwrap_or("direct");
                    println!(
                        "  {marker} {} via {via} | status={:?} rtt={rtt} pop={pop}",
                        r.upstream, r.last_http_status
                    );
                }
            }
            Ok(())
        }
        CtlResponse::Error { message } => bail!("{message}"),
        other => bail!("unexpected bench response: {other:?}"),
    }
}

async fn cmd_route(args: &[String]) -> anyhow::Result<()> {
    if args.is_empty() {
        bail!("usage: apicloud-edge route <auto|proxy|direct> | set-proxy <url|none>");
    }
    let paths = EdgePaths::from_env()?;
    if args[0] == "set-proxy" {
        if args.len() != 2 {
            bail!("usage: apicloud-edge route set-proxy <url|none>");
        }
        let raw = &args[1];
        let proxy = if raw.eq_ignore_ascii_case("none") || raw.trim().is_empty() {
            String::new()
        } else {
            validate_proxy_url(raw)?;
            raw.trim().to_string()
        };
        match send_ctl_request(
            &paths.ctl_sock_path,
            &CtlRequest::SetExplicitProxy {
                proxy: proxy.clone(),
            },
        )
        .await
        {
            Ok(CtlResponse::Ok { message }) => {
                println!("{message}");
                return Ok(());
            }
            Ok(CtlResponse::Error { message }) => bail!("{message}"),
            _ => {
                // Daemon offline: update config.toml directly
                let mut cfg = EdgeConfig::load_or_default(&paths.config_path)?;
                cfg.explicit_proxy = proxy.clone();
                cfg.save_atomic(&paths.config_path)?;
                println!(
                    "Saved explicit_proxy={} (daemon not running)",
                    if proxy.is_empty() {
                        "(cleared)".into()
                    } else {
                        redact_proxy_url(&proxy)
                    }
                );
                return Ok(());
            }
        }
    }

    if args.len() != 1 {
        bail!("usage: apicloud-edge route <auto|proxy|direct> | set-proxy <url|none>");
    }
    let Some(mode) = RouteMode::parse_cli(&args[0]) else {
        bail!("invalid route mode '{}'; expected auto, proxy, or direct", args[0]);
    };
    match send_ctl_request(&paths.ctl_sock_path, &CtlRequest::SetRouteMode { mode }).await {
        Ok(CtlResponse::Ok { message }) => {
            println!("{message}");
            Ok(())
        }
        Ok(CtlResponse::Error { message }) => bail!("{message}"),
        _ => {
            let mut cfg = EdgeConfig::load_or_default(&paths.config_path)?;
            cfg.route_mode = mode;
            cfg.save_atomic(&paths.config_path)?;
            println!(
                "Saved route_mode={} (daemon not running)",
                mode.as_str()
            );
            Ok(())
        }
    }
}

async fn cmd_reload(args: &[String]) -> anyhow::Result<()> {
    if !args.is_empty() {
        bail!("unknown reload argument: {}", args[0]);
    }
    let paths = EdgePaths::from_env()?;
    match send_ctl_request(&paths.ctl_sock_path, &CtlRequest::ReloadConfig).await? {
        CtlResponse::Ok { message } => {
            println!("{message}");
            Ok(())
        }
        CtlResponse::Error { message } => bail!("{message}"),
        other => bail!("unexpected reload response: {other:?}"),
    }
}

async fn cmd_enable(args: &[String]) -> anyhow::Result<()> {
    let mut upstream_arg: Option<String> = None;
    let mut capture_env_proxy = false;
    let mut allow_gui_only = false;
    let mut auto_yes = false;
    let mut force = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--upstream" => {
                i += 1;
                let Some(u) = args.get(i) else {
                    bail!("--upstream requires a URL");
                };
                upstream_arg = Some(normalize_origin_url(u)?);
            }
            "--capture-env-proxy" => capture_env_proxy = true,
            "--allow-gui-only" => allow_gui_only = true,
            "--yes" | "-y" => auto_yes = true,
            "--force" => force = true,
            other => bail!("unknown enable flag: {other}"),
        }
        i += 1;
    }

    let paths = EdgePaths::from_env()?;
    let prev_cfg_bytes = std::fs::read(&paths.config_path).ok();
    let prev_plist_bytes = std::fs::read(&paths.plist_path).ok();
    let prev_cfg = EdgeConfig::load_or_default(&paths.config_path)?;
    let prev_listen_addr = prev_cfg.parsed_listen_addr().ok();
    let mut cfg = prev_cfg;
    let listen_addr = cfg.validate_and_normalize()?;

    // 1. Pre-flight validate ~/.codex/config.toml BEFORE installing any LaunchAgent (no orphan daemon on error)
    if !paths.codex_config_path.exists() {
        bail!(
            "{} not found; run APICloud one-click setup script (options 1-5) first before enabling apicloud-edge",
            paths.codex_config_path.display()
        );
    }
    let codex_snap = read_codex_provider_snapshot(&paths.codex_config_path)?;
    if !codex_snap.has_openai_provider {
        bail!(
            "[model_providers.OpenAI] section missing in {}; run APICloud setup script (options 1-5) first",
            paths.codex_config_path.display()
        );
    }
    if codex_snap.model_provider.as_deref() != Some("OpenAI") {
        let cur = codex_snap.model_provider.as_deref().unwrap_or("(unset)");
        bail!(
            "top-level `model_provider` in {} is '{}', expected \"OpenAI\"; Codex traffic would bypass apicloud-edge. Run APICloud setup script (options 1-5) first to activate the OpenAI provider.",
            paths.codex_config_path.display(),
            cur
        );
    }

    let resolved_origin = if let Some(u) = upstream_arg {
        u
    } else if let Some(ref b) = codex_snap.base_url
        && !url_is_loopback_edge(b, listen_addr)
    {
        extract_origin_from_codex_base_url(b)?
    } else if let Some(u) = cfg.upstreams.first() {
        u.clone()
    } else {
        bail!(
            "cannot determine upstream APICloud origin: configure ~/.codex/config.toml via setup script first or pass --upstream <https://...>"
        );
    };

    // Security boundary: replace `cfg.upstreams` with the single active upstream origin rather than
    // accumulating distinct gateways into one failover pool (prevents leaking Gateway B's Bearer token
    // to an older Gateway A during failover or lower-RTT selection!).
    let upstream_changed = cfg.upstreams.first().map(String::as_str) != Some(resolved_origin.as_str())
        || cfg.upstreams.len() != 1;
    cfg.upstreams = vec![resolved_origin.clone()];

    // Keep saved_base_url / saved_model_catalog_url synced with the active upstream so `disable`
    // always restores to the current gateway rather than a stale gateway from a previous install.
    let codex_matches_resolved = codex_snap.base_url.as_deref().is_some_and(|b| {
        !url_is_loopback_edge(b, listen_addr)
            && extract_origin_from_codex_base_url(b)
                .is_ok_and(|orig| orig == resolved_origin)
    });
    if upstream_changed || cfg.saved_base_url.is_none() {
        cfg.saved_base_url = if codex_matches_resolved {
            codex_snap
                .base_url
                .as_deref()
                .map(|b| b.trim_end_matches('/').to_string())
        } else {
            Some(format!("{resolved_origin}/v1"))
        };
    }
    if upstream_changed || cfg.saved_model_catalog_url.is_none() {
        cfg.saved_model_catalog_url = if codex_matches_resolved
            && let Some(ref c) = codex_snap.model_catalog_url
            && !url_is_loopback_edge(c, listen_addr)
        {
            Some(c.trim_end_matches('/').to_string())
        } else {
            Some(format!("{resolved_origin}/backend-api/codex/models"))
        };
    }

    // 2. Check shell NO_PROXY & macOS scutil ExceptionsList BEFORE switching ~/.codex/config.toml
    let mut env_snap = EnvProxySnapshot::from_process();
    let scutil = ScutilProxyProvider.query();
    let has_tty = has_interactive_tty();
    let mut rc_source_reminder: Option<PathBuf> = None;

    if !scutil_excludes_loopback_for(&scutil, listen_addr) {
        eprintln!(
            "WARN: macOS system proxy (HTTP/SOCKS) is enabled without excluding loopback ({listen_addr} / localhost) in ExceptionsList."
        );
        eprintln!(
            "      GUI apps (Codex Desktop / IDE) may route loopback traffic through the system proxy."
        );
    }

    if !allow_gui_only && env_snap.would_hijack_loopback(listen_addr) {
        let rc_path = detect_default_shell_rc(&paths.home_dir);
        eprintln!(
            "WARN: Current terminal has HTTP_PROXY/ALL_PROXY set without NO_PROXY/no_proxy exempting 127.0.0.1, localhost, and ::1."
        );
        eprintln!(
            "      Without this exemption, `codex` CLI will send http://{listen_addr} requests to your proxy (causing 502 / WS failures)."
        );
        let accept_no_proxy = if auto_yes {
            true
        } else if force {
            false
        } else if has_tty {
            prompt_yes_no_default_yes(&format!(
                "Append loopback NO_PROXY & no_proxy exemption to {} and continue? [Y/n]: ",
                rc_path.display()
            ))?
        } else {
            false
        };
        if accept_no_proxy {
            let added = append_loopback_no_proxy_to_rc(&rc_path)?;
            if added {
                println!(
                    "Appended NO_PROXY & no_proxy exemption to {}.",
                    rc_path.display()
                );
            } else {
                println!(
                    "Loopback exemption marker already exists in {}, but current shell env still lacks it.",
                    rc_path.display()
                );
                println!(
                    "Please check whether later lines in {} override NO_PROXY/no_proxy, or run `source {}`.",
                    rc_path.display(),
                    rc_path.display()
                );
            }
            rc_source_reminder = Some(rc_path);
            // Apply in current process snapshot so the 4-tuple check below verifies the exempted path
            let cur_np = env_snap.effective_no_proxy().unwrap_or("").to_string();
            let merged = if cur_np.is_empty() {
                "127.0.0.1,localhost,::1".to_string()
            } else {
                format!("127.0.0.1,localhost,::1,{cur_np}")
            };
            env_snap.vars.insert("NO_PROXY".into(), merged.clone());
            env_snap.vars.insert("no_proxy".into(), merged);
        } else if !force {
            eprintln!("\nRun these lines in your shell (and add them to {}):", rc_path.display());
            eprintln!("  _apicloud_np=\"${{no_proxy:-${{NO_PROXY:-}}}}\"");
            eprintln!("  export NO_PROXY=\"127.0.0.1,localhost,::1${{_apicloud_np:+,$_apicloud_np}}\"");
            eprintln!("  export no_proxy=\"$NO_PROXY\"");
            eprintln!("  unset _apicloud_np");
            bail!(
                "aborted enable (fail-closed) to avoid breaking Codex CLI; fix NO_PROXY, pass --allow-gui-only, or pass --force"
            );
        }
    }

    // 3. Detect `launchd` environment blind spot (proxy only in shell env, not in macOS scutil)
    let upstream_url = url::Url::parse(&resolved_origin)?;
    if cfg.explicit_proxy.is_empty()
        && !scutil.any_enabled()
        && let Some(env_proxy) = env_snap.resolve_for_url(&upstream_url)
    {
        let redacted = redact_proxy_url(&env_proxy);
        if capture_env_proxy || auto_yes {
            cfg.explicit_proxy = env_proxy;
            println!("Captured shell proxy {redacted} into explicit_proxy for launchd daemon.");
        } else if has_tty && !force {
            eprintln!(
                "INFO: Detected terminal proxy {redacted}, while macOS system proxy (scutil) is OFF."
            );
            eprintln!(
                "      Background launchd agents do not inherit ~/.zshrc env vars and would fall back to direct routing."
            );
            if prompt_yes_no_default_yes(&format!(
                "Save {redacted} as explicit_proxy in {} (mode 0600)? [Y/n]: ",
                paths.config_path.display()
            ))? {
                cfg.explicit_proxy = env_proxy;
            }
        }
    }

    cfg.save_atomic(&paths.config_path)?;

    // 4. Zero-downtime reload if daemon is already running on the same listen_addr + binary path;
    //    otherwise install/restart LaunchAgent. Always keep full config rollback on post-check failure!
    let current_exe = std::env::current_exe().unwrap_or_else(|_| paths.binary_path.clone());
    let launchd_bin = if paths.binary_path.exists() {
        paths.binary_path.clone()
    } else {
        current_exe
    };
    let ctl = MacosLaunchdController;
    let was_loaded_before = ctl.is_loaded();
    let expected_plist = render_launchd_plist(&launchd_bin, &paths.config_path, &paths.log_path);
    let plist_matches = std::fs::read_to_string(&paths.plist_path)
        .is_ok_and(|existing| existing == expected_plist);
    let running_same_build = if was_loaded_before
        && plist_matches
        && prev_listen_addr == Some(listen_addr)
        && paths.ctl_sock_path.exists()
    {
        // Only hot-reload when the running daemon binary matches THIS CLI's version & non-unknown git_sha;
        // after an in-place binary upgrade (or unknown/tarball build), restart via `install_and_start`!
        let my_sha = env!("APICLOUD_EDGE_GIT_SHA");
        !my_sha.is_empty()
            && my_sha != "unknown"
            && matches!(
                send_ctl_request(&paths.ctl_sock_path, &CtlRequest::Status).await,
                Ok(CtlResponse::Status(st))
                    if st.version == env!("CARGO_PKG_VERSION") && st.git_sha == my_sha
            )
    } else {
        false
    };

    let mut did_hot_reload = false;
    if running_same_build
        && let Ok(CtlResponse::Ok { .. }) =
            send_ctl_request(&paths.ctl_sock_path, &CtlRequest::ReloadConfig).await
    {
        did_hot_reload = true;
    }

    if !did_hot_reload
        && let Err(e) = ctl.install_and_start(
            &paths.plist_path,
            &launchd_bin,
            &paths.config_path,
            &paths.log_path,
        )
    {
        restore_config_snapshot(&paths.config_path, prev_cfg_bytes.as_deref());
        if was_loaded_before
            && let Some(ref prev_plist) = prev_plist_bytes
        {
            let _ = ctl.restore_plist_and_restart(&paths.plist_path, prev_plist);
        }
        return Err(e);
    }

    let rollback_on_failure = || async {
        restore_config_snapshot(&paths.config_path, prev_cfg_bytes.as_deref());
        if !was_loaded_before {
            let _ = ctl.stop_and_remove(&paths.plist_path);
            let _ = std::fs::remove_file(&paths.ctl_sock_path);
        } else if did_hot_reload {
            let _ = send_ctl_request(&paths.ctl_sock_path, &CtlRequest::ReloadConfig).await;
        } else if let Some(ref prev_plist) = prev_plist_bytes {
            // Daemon was restarted with changed plist/listen_addr; restore original plist & restart it
            // so the active listener matches the rolled-back config.toml!
            let _ = ctl.restore_plist_and_restart(&paths.plist_path, prev_plist);
        } else {
            let _ = send_ctl_request(&paths.ctl_sock_path, &CtlRequest::ReloadConfig).await;
        }
    };

    // Wait up to 5s for UDS readiness
    if let Err(e) = wait_for_uds_ready(&paths.ctl_sock_path, Duration::from_secs(5)).await {
        rollback_on_failure().await;
        return Err(e);
    }

    // 5. Run native TcpStream 4-tuple loopback anti-hijack probe before touching ~/.codex/config.toml
    if !allow_gui_only {
        match verify_loopback_four_tuple_direct(listen_addr, &paths.ctl_sock_path, &env_snap).await
        {
            LoopbackQuadCheck::DirectVerified { .. } => {}
            LoopbackQuadCheck::HijackedByProxy { reason } => {
                if !force {
                    rollback_on_failure().await;
                    bail!(
                        "loopback anti-hijack 4-tuple verification FAILED: {reason}. Refusing to modify ~/.codex/config.toml (pass --force to override)."
                    );
                }
                eprintln!("WARN (--force): loopback 4-tuple check failed: {reason}");
            }
            LoopbackQuadCheck::Unreachable { reason } => {
                rollback_on_failure().await;
                bail!("daemon health probe failed before editing Codex config: {reason}");
            }
        }
    }

    // 6. Atomically update BOTH `base_url` AND `model_catalog_url` in ~/.codex/config.toml
    //    (restore targets `saved_base_url` & `saved_model_catalog_url` are already populated & persisted above).
    if let Err(e) = enable_edge_in_codex_config(&paths.codex_config_path, listen_addr) {
        rollback_on_failure().await;
        return Err(e);
    }

    let edge_origin = format_loopback_origin(listen_addr);
    println!("apicloud-edge enabled successfully!");
    println!("  Codex base_url:          {edge_origin}/v1");
    println!("  Codex model_catalog_url: {edge_origin}/backend-api/codex/models");
    println!("  Upstream gateway:        {resolved_origin}");
    if let Some(rc) = rc_source_reminder {
        println!(
            "\nIMPORTANT: Run `source {}` (or open a new terminal) so NO_PROXY/no_proxy takes effect in this shell before running `codex`.",
            rc.display()
        );
    }
    Ok(())
}

async fn cmd_disable(args: &[String]) -> anyhow::Result<()> {
    let mut no_codex_edit = false;
    for a in args {
        match a.as_str() {
            "--no-codex-edit" => no_codex_edit = true,
            other => bail!("unknown disable argument: {other}"),
        }
    }
    let paths = EdgePaths::from_env()?;
    let cfg = EdgeConfig::load_or_default(&paths.config_path).unwrap_or_default();

    // 1. Restore ~/.codex/config.toml FIRST (zero downtime before stopping daemon)
    if !no_codex_edit {
        let restore_base = cfg
            .saved_base_url
            .clone()
            .or_else(|| cfg.upstreams.first().map(|u| format!("{u}/v1")));
        let restore_cat = cfg.saved_model_catalog_url.clone().or_else(|| {
            cfg.upstreams
                .first()
                .map(|u| format!("{u}/backend-api/codex/models"))
        });

        if let (Some(rb), Some(rc)) = (restore_base, restore_cat) {
            if disable_edge_in_codex_config(&paths.codex_config_path, &rb, &rc)? {
                println!("Restored Codex config to direct upstream:");
                println!("  base_url:          {rb}");
                println!("  model_catalog_url: {rc}");
            }
        } else {
            eprintln!(
                "WARN: No saved upstream origin found in {}; skipped restoring ~/.codex/config.toml.",
                paths.config_path.display()
            );
        }
    }

    // 2. Unload LaunchAgent & remove plist + stale socket
    let ctl = MacosLaunchdController;
    ctl.stop_and_remove(&paths.plist_path)?;
    let _ = std::fs::remove_file(&paths.ctl_sock_path);
    println!("apicloud-edge LaunchAgent stopped and removed.");
    Ok(())
}

async fn cmd_doctor(args: &[String]) -> anyhow::Result<()> {
    let mut as_json = false;
    for a in args {
        match a.as_str() {
            "--json" => as_json = true,
            other => bail!("unknown doctor argument: {other}"),
        }
    }
    let paths = EdgePaths::from_env()?;
    let cfg = EdgeConfig::load_or_default(&paths.config_path).unwrap_or_default();
    let listen_addr = cfg.parsed_listen_addr()?;
    let env_snap = EnvProxySnapshot::from_process();
    let scutil = ScutilProxyProvider.query();
    let codex_snap = read_codex_provider_snapshot(&paths.codex_config_path).unwrap_or_default();
    let launchd_loaded = MacosLaunchdController.is_loaded();

    let daemon_status = match send_ctl_request(&paths.ctl_sock_path, &CtlRequest::Status).await {
        Ok(CtlResponse::Status(st)) => Some(st),
        _ => None,
    };

    let quad_check = if daemon_status.is_some() {
        Some(verify_loopback_four_tuple_direct(listen_addr, &paths.ctl_sock_path, &env_snap).await)
    } else {
        None
    };

    let env_hijacks_loopback = env_snap.would_hijack_loopback(listen_addr);
    let scutil_ok = scutil_excludes_loopback_for(&scutil, listen_addr);
    let model_provider_is_openai = codex_snap.model_provider.as_deref() == Some("OpenAI");
    let base_points_edge = codex_snap
        .base_url
        .as_deref()
        .is_some_and(|u| url_is_loopback_edge(u, listen_addr));
    let cat_points_edge = codex_snap
        .model_catalog_url
        .as_deref()
        .is_some_and(|u| url_is_loopback_edge(u, listen_addr));

    // Check launchd env blind spot: shell has proxy, but daemon active route is direct
    let daemon_missing_shell_proxy = env_snap.has_any_proxy_var()
        && daemon_status.as_ref().is_some_and(|st| {
            st.explicit_proxy_redacted.is_empty()
                && st
                    .routes
                    .iter()
                    .find(|r| r.active)
                    .is_some_and(|r| r.proxy_redacted.is_none())
        });

    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "launchd_loaded": launchd_loaded,
                "daemon_running": daemon_status.is_some(),
                "daemon_status": daemon_status,
                "env_hijacks_loopback": env_hijacks_loopback,
                "scutil_excludes_loopback": scutil_ok,
                "daemon_missing_shell_proxy": daemon_missing_shell_proxy,
                "codex_model_provider": codex_snap.model_provider,
                "codex_model_provider_is_openai": model_provider_is_openai,
                "codex_base_url_uses_edge": base_points_edge,
                "codex_model_catalog_url_uses_edge": cat_points_edge,
                "loopback_quad_check": format!("{quad_check:?}"),
            }))?
        );
        return Ok(());
    }

    println!("=== apicloud-edge doctor ===");
    println!("  LaunchAgent loaded:           {launchd_loaded}");
    println!("  Daemon UDS reachable:         {}", daemon_status.is_some());
    println!("  Codex model_provider=OpenAI:  {model_provider_is_openai}");
    println!("  Codex base_url -> edge:       {base_points_edge}");
    println!("  Codex model_catalog -> edge:  {cat_points_edge}");
    println!(
        "  Shell NO_PROXY loopback safe: {}",
        !env_hijacks_loopback
    );
    println!("  macOS scutil loopback safe:   {scutil_ok}");
    if let Some(ref qc) = quad_check {
        println!("  TCP 4-tuple loopback check:   {qc:?}");
    }
    if !model_provider_is_openai {
        println!(
            "  WARN: ~/.codex/config.toml top-level model_provider is '{}', NOT \"OpenAI\"; Codex traffic bypasses apicloud-edge.",
            codex_snap.model_provider.as_deref().unwrap_or("(unset)")
        );
    }
    if base_points_edge && !cat_points_edge {
        println!(
            "  WARN: base_url points to edge, but model_catalog_url still bypasses it; run `apicloud-edge enable`."
        );
    }
    if daemon_missing_shell_proxy {
        println!(
            "  WARN: Shell has proxy env vars, but background daemon is running DIRECT (launchd cannot read ~/.zshrc)."
        );
        println!("        Run `apicloud-edge route set-proxy <proxy-url>` or enable macOS System Proxy.");
    }
    if let Some(st) = daemon_status {
        println!();
        print_human_status(&st);
    }
    Ok(())
}

fn restore_config_snapshot(config_path: &Path, prev_bytes: Option<&[u8]>) {
    match prev_bytes {
        Some(bytes) => {
            let _ = write_atomic_0600(config_path, bytes);
        }
        None => {
            let _ = std::fs::remove_file(config_path);
        }
    }
}

async fn wait_for_uds_ready(sock_path: &Path, timeout: Duration) -> anyhow::Result<()> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if let Ok(CtlResponse::Status(_)) = send_ctl_request(sock_path, &CtlRequest::Status).await {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            bail!(
                "timed out waiting for apicloud-edge daemon UDS at {}",
                sock_path.display()
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn has_interactive_tty() -> bool {
    if io::stdin().is_terminal() && io::stdout().is_terminal() {
        return true;
    }
    #[cfg(unix)]
    {
        OpenOptions::new().read(true).write(true).open("/dev/tty").is_ok()
    }
    #[cfg(not(unix))]
    {
        false
    }
}

fn prompt_yes_no_default_yes(prompt: &str) -> anyhow::Result<bool> {
    if io::stdin().is_terminal() && io::stdout().is_terminal() {
        print!("{prompt}");
        io::stdout().flush().context("flush stdout")?;
        let mut input = String::new();
        io::stdin().read_line(&mut input).context("read stdin")?;
        let ans = input.trim().to_ascii_lowercase();
        return Ok(ans.is_empty() || ans == "y" || ans == "yes");
    }
    #[cfg(unix)]
    {
        let mut tty = OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/tty")
            .context("open /dev/tty for interactive prompt")?;
        tty.write_all(prompt.as_bytes()).context("write /dev/tty")?;
        tty.flush().context("flush /dev/tty")?;
        let mut reader = BufReader::new(tty);
        let mut input = String::new();
        reader.read_line(&mut input).context("read /dev/tty")?;
        let ans = input.trim().to_ascii_lowercase();
        Ok(ans.is_empty() || ans == "y" || ans == "yes")
    }
    #[cfg(not(unix))]
    {
        Ok(false)
    }
}
