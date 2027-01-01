use std::fs::{self, OpenOptions};
use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context as _, bail};
use rand::Rng;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use toml_edit::{DocumentMut, Item, Table, TableLike, Value};
use url::Url;

use crate::config::{is_loopback_host, normalize_origin_url, write_atomic_0600};
use crate::ctl::{CtlRequest, CtlResponse, send_ctl_request};
use crate::http_proxy::{PROBE_NONCE_HEADER, PROBE_PATH, ProbeObservation};
use crate::proxy_macos::EnvProxySnapshot;

pub const SHELL_RC_MARKER: &str = "# apicloud-edge loopback bypass";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CodexProviderSnapshot {
    pub model_provider: Option<String>,
    pub has_openai_provider: bool,
    pub base_url: Option<String>,
    pub model_catalog_url: Option<String>,
    pub supports_websockets: Option<bool>,
    pub websocket_connect_timeout_ms: Option<i64>,
}

/// Read-only audit of `~/.codex/config.toml` (NEVER reads or logs `experimental_bearer_token`).
pub fn read_codex_provider_snapshot(path: &Path) -> anyhow::Result<CodexProviderSnapshot> {
    if !path.exists() {
        return Ok(CodexProviderSnapshot::default());
    }
    let raw = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    let doc: DocumentMut = raw
        .parse()
        .with_context(|| format!("parse TOML {}", path.display()))?;

    let model_provider = doc
        .get("model_provider")
        .and_then(|v| v.as_str())
        .map(ToString::to_string);

    let oai = doc
        .get("model_providers")
        .and_then(|m| m.as_table_like())
        .and_then(|m| m.get("OpenAI"))
        .and_then(|o| o.as_table_like());

    let mut snap = CodexProviderSnapshot {
        model_provider,
        has_openai_provider: oai.is_some(),
        ..Default::default()
    };
    if let Some(tbl) = oai {
        snap.base_url = tbl
            .get("base_url")
            .and_then(|v| v.as_str())
            .map(ToString::to_string);
        snap.model_catalog_url = tbl
            .get("model_catalog_url")
            .and_then(|v| v.as_str())
            .map(ToString::to_string);
        snap.supports_websockets = tbl.get("supports_websockets").and_then(|v| v.as_bool());
        snap.websocket_connect_timeout_ms = tbl
            .get("websocket_connect_timeout_ms")
            .and_then(|v| v.as_integer());
    }
    Ok(snap)
}

pub fn url_is_loopback_edge(raw_url: &str, listen_addr: SocketAddr) -> bool {
    let Ok(parsed) = Url::parse(raw_url.trim()) else {
        return false;
    };
    let Some(host) = parsed.host_str() else {
        return false;
    };
    parsed.scheme() == "http"
        && is_loopback_host(host)
        && parsed.port_or_known_default() == Some(listen_addr.port())
}

pub fn format_loopback_origin(listen_addr: SocketAddr) -> String {
    match listen_addr {
        SocketAddr::V4(v4) => format!("http://{}:{}", v4.ip(), v4.port()),
        SocketAddr::V6(v6) => format!("http://[{}]:{}", v6.ip(), v6.port()),
    }
}

pub fn extract_origin_from_codex_base_url(base_url: &str) -> anyhow::Result<String> {
    let parsed = Url::parse(base_url.trim()).context("invalid Codex base_url")?;
    let host = parsed
        .host_str()
        .ok_or_else(|| anyhow::anyhow!("Codex base_url missing host"))?
        .trim_matches(&['[', ']'][..]);
    let host_part = if host.contains(':') {
        format!("[{host}]")
    } else {
        host.to_string()
    };
    let raw_origin = match parsed.port() {
        Some(p) => format!("{}://{host_part}:{p}", parsed.scheme()),
        None => format!("{}://{host_part}", parsed.scheme()),
    };
    Ok(normalize_origin_url(&raw_origin)?)
}

/// Losslessly switch both `[model_providers.OpenAI].base_url` AND `model_catalog_url` to
/// `apicloud-edge`'s loopback address while preserving comments, order, `experimental_bearer_token`,
/// `[mcp_servers.*]`, and `[projects.*]`.
/// Returns `(previous_base_url, previous_model_catalog_url)`.
pub fn enable_edge_in_codex_config(
    codex_cfg_path: &Path,
    listen_addr: SocketAddr,
) -> anyhow::Result<(Option<String>, Option<String>)> {
    if !codex_cfg_path.exists() {
        bail!(
            "{} not found; run APICloud one-click setup script (options 1-7) first",
            codex_cfg_path.display()
        );
    }
    let raw = fs::read_to_string(codex_cfg_path)
        .with_context(|| format!("read {}", codex_cfg_path.display()))?;
    let mut doc: DocumentMut = raw
        .parse()
        .with_context(|| format!("parse TOML {}", codex_cfg_path.display()))?;

    let mp_item = doc
        .entry("model_providers")
        .or_insert_with(|| Item::Table(Table::new()));
    let mp_tbl = mp_item
        .as_table_like_mut()
        .ok_or_else(|| anyhow::anyhow!("model_providers is not a TOML table"))?;
    if !mp_tbl.contains_key("OpenAI") {
        bail!("[model_providers.OpenAI] section missing in Codex config; configure APICloud first");
    }
    let oai_item = mp_tbl
        .get_mut("OpenAI")
        .ok_or_else(|| anyhow::anyhow!("missing [model_providers.OpenAI]"))?;
    let oai_tbl = oai_item
        .as_table_like_mut()
        .ok_or_else(|| anyhow::anyhow!("[model_providers.OpenAI] is not a TOML table"))?;

    let prev_base = oai_tbl
        .get("base_url")
        .and_then(|v| v.as_str())
        .map(ToString::to_string);
    let prev_cat = oai_tbl
        .get("model_catalog_url")
        .and_then(|v| v.as_str())
        .map(ToString::to_string);

    let origin = format_loopback_origin(listen_addr);
    set_toml_value_preserving_decor(oai_tbl, "base_url", Value::from(format!("{origin}/v1")));
    set_toml_value_preserving_decor(
        oai_tbl,
        "model_catalog_url",
        Value::from(format!("{origin}/backend-api/codex/models")),
    );
    set_toml_value_preserving_decor(oai_tbl, "supports_websockets", Value::from(true));
    if oai_tbl.get("websocket_connect_timeout_ms").is_none() {
        set_toml_value_preserving_decor(oai_tbl, "websocket_connect_timeout_ms", Value::from(5000_i64));
    }

    write_atomic_0600(codex_cfg_path, doc.to_string().as_bytes())?;
    Ok((prev_base, prev_cat))
}

fn set_toml_value_preserving_decor(tbl: &mut dyn TableLike, key: &str, mut new_val: Value) {
    if let Some(existing_item) = tbl.get_mut(key)
        && let Some(existing_val) = existing_item.as_value_mut()
    {
        *new_val.decor_mut() = existing_val.decor().clone();
        *existing_val = new_val;
        return;
    }
    tbl.insert(key, Item::Value(new_val));
}

/// Losslessly restore `[model_providers.OpenAI].base_url` AND `model_catalog_url` back to direct upstream URLs.
pub fn disable_edge_in_codex_config(
    codex_cfg_path: &Path,
    restore_base_url: &str,
    restore_catalog_url: &str,
) -> anyhow::Result<bool> {
    if !codex_cfg_path.exists() {
        return Ok(false);
    }
    let raw = fs::read_to_string(codex_cfg_path)
        .with_context(|| format!("read {}", codex_cfg_path.display()))?;
    let mut doc: DocumentMut = raw
        .parse()
        .with_context(|| format!("parse TOML {}", codex_cfg_path.display()))?;

    let Some(oai_tbl) = doc
        .get_mut("model_providers")
        .and_then(|m| m.as_table_like_mut())
        .and_then(|m| m.get_mut("OpenAI"))
        .and_then(|o| o.as_table_like_mut())
    else {
        return Ok(false);
    };

    set_toml_value_preserving_decor(
        oai_tbl,
        "base_url",
        Value::from(restore_base_url.trim_end_matches('/')),
    );
    set_toml_value_preserving_decor(
        oai_tbl,
        "model_catalog_url",
        Value::from(restore_catalog_url.trim_end_matches('/')),
    );

    write_atomic_0600(codex_cfg_path, doc.to_string().as_bytes())?;
    Ok(true)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoopbackQuadCheck {
    DirectVerified {
        client_local: SocketAddr,
        daemon_peer: SocketAddr,
    },
    HijackedByProxy {
        reason: String,
    },
    Unreachable {
        reason: String,
    },
}

/// Native `TcpStream` 4-tuple loopback anti-hijack probe:
/// 1. Registers a one-time `nonce` over UDS
/// 2. Resolves proxy using the exact same `EnvProxySnapshot` precedence as `curl`/`reqwest`/`codex-cli`
/// 3. Connects via raw `TcpStream` (recording exact `stream.local_addr()`) to `/_apicloud_edge_probe`
///    (locally intercepted by daemon returning 204, NEVER forwarded upstream)
/// 4. Fetches `ProbeObservation` over UDS and asserts:
///    `obs.peer_addr == client_local_addr && !obs.is_absolute_form && !obs.has_proxy_headers`
///
/// This catches 100% of transparent local proxies (like Clash/Mihomo `127.0.0.1:7897`) that forward
/// loopback requests back to `127.0.0.1:18789` with the nonce intact!
pub async fn verify_loopback_four_tuple_direct(
    listen_addr: SocketAddr,
    ctl_sock_path: &Path,
    env_snap: &EnvProxySnapshot,
) -> LoopbackQuadCheck {
    let mut nonce_bytes = [0u8; 16];
    rand::rng().fill_bytes(&mut nonce_bytes);
    let nonce = hex::encode(nonce_bytes);

    match send_ctl_request(
        ctl_sock_path,
        &CtlRequest::RegisterProbe {
            nonce: nonce.clone(),
        },
    )
    .await
    {
        Ok(CtlResponse::Ok { .. }) => {}
        Ok(other) => {
            return LoopbackQuadCheck::Unreachable {
                reason: format!("unexpected UDS register response: {other:?}"),
            };
        }
        Err(e) => {
            return LoopbackQuadCheck::Unreachable {
                reason: format!("daemon UDS unreachable: {e}"),
            };
        }
    }

    let target_origin = format_loopback_origin(listen_addr);
    let target_url_str = format!("{target_origin}{PROBE_PATH}");
    let Ok(target_url) = Url::parse(&target_url_str) else {
        return LoopbackQuadCheck::Unreachable {
            reason: "invalid target probe URL".into(),
        };
    };

    let host_hdr = match listen_addr {
        SocketAddr::V4(v4) => format!("{}:{}", v4.ip(), v4.port()),
        SocketAddr::V6(v6) => format!("[{}]:{}", v6.ip(), v6.port()),
    };

    let env_proxy = env_snap.resolve_for_url(&target_url);
    let client_local_addr = if let Some(proxy_str) = env_proxy {
        // Send HTTP probe through the resolved proxy to prove whether the proxy hijacks loopback.
        // For non-plain-HTTP proxies (https:// TLS proxy or socks5://), never send raw plaintext HTTP;
        // the fact that env proxy resolved for a loopback URL already proves hijacking.
        let Ok(proxy_url) = Url::parse(&proxy_str) else {
            return LoopbackQuadCheck::HijackedByProxy {
                reason: format!("invalid proxy URL in environment ({proxy_str})"),
            };
        };
        if proxy_url.scheme() != "http" {
            return LoopbackQuadCheck::HijackedByProxy {
                reason: format!(
                    "environment {} proxy would intercept loopback traffic to {listen_addr} (NO_PROXY missing exemption)",
                    proxy_url.scheme()
                ),
            };
        }
        let Some(phost) = proxy_url.host_str() else {
            return LoopbackQuadCheck::HijackedByProxy {
                reason: "environment proxy missing host".into(),
            };
        };
        let pport = proxy_url.port_or_known_default().unwrap_or(80);
        let connect_res = tokio::time::timeout(
            Duration::from_secs(3),
            TcpStream::connect((phost.trim_matches(&['[', ']'][..]), pport)),
        )
        .await;
        match connect_res {
            Ok(Ok(mut stream)) => {
                let local = match stream.local_addr() {
                    Ok(a) => a,
                    Err(e) => {
                        return LoopbackQuadCheck::Unreachable {
                            reason: e.to_string(),
                        };
                    }
                };
                let req = format!(
                    "GET {target_url_str} HTTP/1.1\r\nHost: {host_hdr}\r\n{PROBE_NONCE_HEADER}: {nonce}\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(req.as_bytes()).await;
                let _ = stream.flush().await;
                let mut drain = [0u8; 256];
                let _ = tokio::time::timeout(Duration::from_secs(2), stream.read(&mut drain)).await;
                local
            }
            _ => {
                return LoopbackQuadCheck::HijackedByProxy {
                    reason: format!(
                        "loopback request routed to proxy {phost}:{pport} (which refused or timed out)"
                    ),
                };
            }
        }
    } else {
        // Direct connection to loopback listener
        let connect_res =
            tokio::time::timeout(Duration::from_secs(3), TcpStream::connect(listen_addr)).await;
        match connect_res {
            Ok(Ok(mut stream)) => {
                let local = match stream.local_addr() {
                    Ok(a) => a,
                    Err(e) => {
                        return LoopbackQuadCheck::Unreachable {
                            reason: e.to_string(),
                        };
                    }
                };
                let req = format!(
                    "GET {PROBE_PATH} HTTP/1.1\r\nHost: {host_hdr}\r\n{PROBE_NONCE_HEADER}: {nonce}\r\nConnection: close\r\n\r\n"
                );
                if let Err(e) = stream.write_all(req.as_bytes()).await {
                    return LoopbackQuadCheck::Unreachable {
                        reason: format!("failed writing direct probe: {e}"),
                    };
                }
                let _ = stream.flush().await;
                let mut drain = [0u8; 256];
                let _ = tokio::time::timeout(Duration::from_secs(2), stream.read(&mut drain)).await;
                local
            }
            Ok(Err(e)) => {
                return LoopbackQuadCheck::Unreachable {
                    reason: format!("direct connect to {listen_addr} failed: {e}"),
                };
            }
            Err(_) => {
                return LoopbackQuadCheck::Unreachable {
                    reason: format!("direct connect to {listen_addr} timed out"),
                };
            }
        }
    };

    let obs = match send_ctl_request(ctl_sock_path, &CtlRequest::TakeProbe { nonce }).await {
        Ok(CtlResponse::ProbeResult { observation }) => observation,
        Ok(other) => {
            return LoopbackQuadCheck::Unreachable {
                reason: format!("unexpected UDS probe fetch response: {other:?}"),
            };
        }
        Err(e) => {
            return LoopbackQuadCheck::Unreachable {
                reason: format!("failed reading probe observation over UDS: {e}"),
            };
        }
    };

    let Some(ProbeObservation {
        peer_addr,
        is_absolute_form,
        has_proxy_headers,
    }) = obs
    else {
        return LoopbackQuadCheck::HijackedByProxy {
            reason: "probe never reached apicloud-edge directly (intercepted by external proxy)"
                .into(),
        };
    };

    if peer_addr != client_local_addr {
        return LoopbackQuadCheck::HijackedByProxy {
            reason: format!(
                "TCP 4-tuple source port mismatch (client={client_local_addr}, daemon_saw={peer_addr}): traffic was relayed through a local proxy"
            ),
        };
    }
    if is_absolute_form || has_proxy_headers {
        return LoopbackQuadCheck::HijackedByProxy {
            reason: "request arrived with proxy absolute-form URI or forwarding headers".into(),
        };
    }

    LoopbackQuadCheck::DirectVerified {
        client_local: client_local_addr,
        daemon_peer: peer_addr,
    }
}

pub fn detect_default_shell_rc(home_dir: &Path) -> PathBuf {
    let shell = std::env::var("SHELL").unwrap_or_default();
    if shell.ends_with("/bash") {
        let bp = home_dir.join(".bash_profile");
        if bp.exists() {
            return bp;
        }
        return home_dir.join(".bashrc");
    }
    home_dir.join(".zshrc")
}

/// Idempotently append BOTH uppercase `NO_PROXY` and lowercase `no_proxy` loopback exemptions
/// (so an earlier `no_proxy` can never shadow `NO_PROXY` under `curl`/`reqwest` precedence).
/// Returns `Ok(true)` if appended, `Ok(false)` if marker already present.
pub fn append_loopback_no_proxy_to_rc(rc_path: &Path) -> anyhow::Result<bool> {
    let existing = if rc_path.exists() {
        fs::read_to_string(rc_path).with_context(|| format!("read {}", rc_path.display()))?
    } else {
        String::new()
    };
    if existing.contains(SHELL_RC_MARKER) {
        return Ok(false);
    }

    let mut block = String::new();
    if !existing.is_empty() && !existing.ends_with('\n') {
        block.push('\n');
    }
    block.push('\n');
    block.push_str(SHELL_RC_MARKER);
    block.push('\n');
    // Merge existing lowercase `no_proxy` or uppercase `NO_PROXY` before exporting both cases so
    // exporting `no_proxy` never shadows pre-existing uppercase `NO_PROXY` intranet exemptions.
    block.push_str("_apicloud_np=\"${no_proxy:-${NO_PROXY:-}}\"\n");
    block.push_str("export NO_PROXY=\"127.0.0.1,localhost,::1${_apicloud_np:+,$_apicloud_np}\"\n");
    block.push_str("export no_proxy=\"$NO_PROXY\"\n");
    block.push_str("unset _apicloud_np\n");

    let mut f = OpenOptions::new()
        .create(true)
        .append(true)
        .open(rc_path)
        .with_context(|| format!("open {}", rc_path.display()))?;
    f.write_all(block.as_bytes())?;
    f.sync_all()?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_enable_and_disable_codex_config_preserves_comments_and_dual_urls() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("config.toml");
        let seed = r#"# User top comment
model_provider = "OpenAI"
model = "gpt-6.3-astra"

[model_providers.OpenAI]
# Keep token untouched
base_url = "https://gateway.example/v1"
experimental_bearer_token = "sk-keep-me-123"
model_catalog_url = "https://gateway.example/backend-api/codex/models"
name = "OpenAI"
requires_openai_auth = false
supports_websockets = true
wire_api = "responses"

[mcp_servers.demo]
command = "echo"
"#;
        fs::write(&cfg, seed).unwrap();

        let listen: SocketAddr = "127.0.0.1:18789".parse().unwrap();
        let (old_base, old_cat) = enable_edge_in_codex_config(&cfg, listen).unwrap();
        assert_eq!(old_base.as_deref(), Some("https://gateway.example/v1"));
        assert_eq!(
            old_cat.as_deref(),
            Some("https://gateway.example/backend-api/codex/models")
        );

        let after_enable = fs::read_to_string(&cfg).unwrap();
        assert!(after_enable.contains("# User top comment"));
        assert!(after_enable.contains("# Keep token untouched"));
        assert!(after_enable.contains("sk-keep-me-123"));
        assert!(after_enable.contains("base_url = \"http://127.0.0.1:18789/v1\""));
        assert!(after_enable.contains("model_catalog_url = \"http://127.0.0.1:18789/backend-api/codex/models\""));
        assert!(after_enable.contains("websocket_connect_timeout_ms = 5000"));
        assert!(after_enable.contains("[mcp_servers.demo]"));

        let restored = disable_edge_in_codex_config(
            &cfg,
            old_base.as_deref().unwrap(),
            old_cat.as_deref().unwrap(),
        )
        .unwrap();
        assert!(restored);
        let snap = read_codex_provider_snapshot(&cfg).unwrap();
        assert_eq!(snap.base_url.as_deref(), Some("https://gateway.example/v1"));
        assert_eq!(
            snap.model_catalog_url.as_deref(),
            Some("https://gateway.example/backend-api/codex/models")
        );
    }

    #[test]
    fn test_append_loopback_no_proxy_is_idempotent_and_sets_both_cases() {
        let dir = tempfile::tempdir().unwrap();
        let rc = dir.path().join(".zshrc");
        fs::write(&rc, "export NO_PROXY=\"internal.corp,10.0.0.0/8\"\n").unwrap();
        assert!(append_loopback_no_proxy_to_rc(&rc).unwrap());
        assert!(!append_loopback_no_proxy_to_rc(&rc).unwrap());
        let txt = fs::read_to_string(&rc).unwrap();
        assert!(txt.contains("_apicloud_np=\"${no_proxy:-${NO_PROXY:-}}\""));
        assert!(txt.contains("export no_proxy=\"$NO_PROXY\""));

        // Execute in real /bin/sh to verify uppercase NO_PROXY is preserved in BOTH NO_PROXY and no_proxy
        let out = std::process::Command::new("/bin/sh")
            .env_remove("no_proxy")
            .env_remove("NO_PROXY")
            .args([
                "-c",
                &format!(
                    ". '{}' && printf '%s|%s' \"$NO_PROXY\" \"$no_proxy\"",
                    rc.display()
                ),
            ])
            .output()
            .expect("run /bin/sh to source rc");
        assert!(out.status.success());
        let rendered = String::from_utf8_lossy(&out.stdout);
        assert_eq!(
            rendered,
            "127.0.0.1,localhost,::1,internal.corp,10.0.0.0/8|127.0.0.1,localhost,::1,internal.corp,10.0.0.0/8"
        );
    }

    #[test]
    fn test_extract_origin_handles_ipv6_without_double_brackets() {
        assert_eq!(
            extract_origin_from_codex_base_url("http://[::1]:8080/v1").unwrap(),
            "http://[::1]:8080"
        );
        assert_eq!(
            extract_origin_from_codex_base_url("https://gateway.example:8443/v1/").unwrap(),
            "https://gateway.example:8443"
        );
    }
}
