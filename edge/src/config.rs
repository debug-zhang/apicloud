use std::fs::{self, OpenOptions};
use std::io::Write;
use std::net::SocketAddr;
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rand::RngExt;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use url::Url;

pub const DEFAULT_LISTEN_ADDR: &str = "127.0.0.1:18789";
pub const LAUNCHD_LABEL: &str = "io.apicloud.edge";
pub const DEFAULT_ZSTD_MIN_BYTES: usize = 8 * 1024;
pub const DEFAULT_ZSTD_MAX_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_ALLOWED_ZSTD_MAX_BYTES: usize = 32 * 1024 * 1024;
pub const DEFAULT_MODELS_SOFT_TTL_SECS: u64 = 300;
pub const DEFAULT_MODELS_HARD_TTL_SECS: u64 = 1800;
pub const DEFAULT_PROBE_INTERVAL_SECS: u64 = 120;
pub const MIN_PROBE_INTERVAL_SECS: u64 = 60;
pub const MAX_PROBE_INTERVAL_SECS: u64 = 3600;
pub const DEFAULT_LOG_MAX_BYTES: u64 = 5 * 1024 * 1024;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("invalid listen_addr '{0}': {1}")]
    InvalidListenAddr(String, String),
    #[error("listen_addr '{0}' must be a loopback address (127.0.0.1 or ::1)")]
    NonLoopbackListenAddr(String),
    #[error("invalid upstream URL '{0}': {1}")]
    InvalidUpstream(String, String),
    #[error("invalid explicit_proxy URL '{0}': {1}")]
    InvalidProxyUrl(String, String),
    #[error("invalid config file {0}: {1}")]
    Parse(PathBuf, String),
    #[error("I/O error on {0}: {1}")]
    Io(PathBuf, std::io::Error),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum RouteMode {
    #[default]
    Auto,
    Proxy,
    Direct,
}

impl RouteMode {
    pub fn parse_cli(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "proxy" => Some(Self::Proxy),
            "direct" => Some(Self::Direct),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Proxy => "proxy",
            Self::Direct => "direct",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ProxyDiscovery {
    #[default]
    Auto,
    EnvOnly,
    SystemOnly,
    None,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct EdgeConfig {
    pub listen_addr: String,
    pub route_mode: RouteMode,
    /// Upstream origin URLs (empty by default in the public binary; populated on `enable`).
    pub upstreams: Vec<String>,
    /// Original Codex `[model_providers.OpenAI].base_url` recorded prior to `enable`.
    pub saved_base_url: Option<String>,
    /// Original Codex `[model_providers.OpenAI].model_catalog_url` recorded prior to `enable`.
    pub saved_model_catalog_url: Option<String>,
    pub proxy_discovery: ProxyDiscovery,
    pub explicit_proxy: String,
    pub zstd_min_bytes: usize,
    pub zstd_max_bytes: usize,
    pub models_soft_ttl_secs: u64,
    pub models_hard_ttl_secs: u64,
    pub probe_interval_secs: u64,
}

impl Default for EdgeConfig {
    fn default() -> Self {
        Self {
            listen_addr: DEFAULT_LISTEN_ADDR.to_string(),
            route_mode: RouteMode::Auto,
            upstreams: Vec::new(),
            saved_base_url: None,
            saved_model_catalog_url: None,
            proxy_discovery: ProxyDiscovery::Auto,
            explicit_proxy: String::new(),
            zstd_min_bytes: DEFAULT_ZSTD_MIN_BYTES,
            zstd_max_bytes: DEFAULT_ZSTD_MAX_BYTES,
            models_soft_ttl_secs: DEFAULT_MODELS_SOFT_TTL_SECS,
            models_hard_ttl_secs: DEFAULT_MODELS_HARD_TTL_SECS,
            probe_interval_secs: DEFAULT_PROBE_INTERVAL_SECS,
        }
    }
}

impl EdgeConfig {
    pub fn load_or_default(path: &Path) -> Result<Self, ConfigError> {
        if !path.exists() {
            let mut cfg = Self::default();
            cfg.validate_and_normalize()?;
            return Ok(cfg);
        }
        let raw = fs::read_to_string(path).map_err(|e| ConfigError::Io(path.to_path_buf(), e))?;
        let mut cfg: Self =
            toml::from_str(&raw).map_err(|e| ConfigError::Parse(path.to_path_buf(), e.to_string()))?;
        cfg.validate_and_normalize()?;
        Ok(cfg)
    }

    pub fn parsed_listen_addr(&self) -> Result<SocketAddr, ConfigError> {
        let trimmed = self.listen_addr.trim();
        let addr: SocketAddr = trimmed
            .parse()
            .map_err(|e: std::net::AddrParseError| {
                ConfigError::InvalidListenAddr(trimmed.to_string(), e.to_string())
            })?;
        if !addr.ip().is_loopback() {
            return Err(ConfigError::NonLoopbackListenAddr(trimmed.to_string()));
        }
        Ok(addr)
    }

    pub fn validate_and_normalize(&mut self) -> Result<SocketAddr, ConfigError> {
        let listen = self.parsed_listen_addr()?;
        self.listen_addr = listen.to_string();

        let mut normalized_upstreams = Vec::with_capacity(self.upstreams.len());
        for raw in &self.upstreams {
            let norm = normalize_origin_url(raw)?;
            if !normalized_upstreams.contains(&norm) {
                normalized_upstreams.push(norm);
            }
        }
        self.upstreams = normalized_upstreams;

        self.explicit_proxy = self.explicit_proxy.trim().to_string();
        if !self.explicit_proxy.is_empty() {
            validate_proxy_url(&self.explicit_proxy)?;
        }

        if let Some(ref mut base) = self.saved_base_url {
            let trimmed = base.trim().trim_end_matches('/').to_string();
            if trimmed.is_empty() {
                self.saved_base_url = None;
            } else {
                *base = trimmed;
            }
        }
        if let Some(ref mut cat) = self.saved_model_catalog_url {
            let trimmed = cat.trim().trim_end_matches('/').to_string();
            if trimmed.is_empty() {
                self.saved_model_catalog_url = None;
            } else {
                *cat = trimmed;
            }
        }

        self.zstd_max_bytes = self.zstd_max_bytes.min(MAX_ALLOWED_ZSTD_MAX_BYTES);
        if self.zstd_min_bytes > 0 && self.zstd_max_bytes < self.zstd_min_bytes {
            self.zstd_max_bytes = self.zstd_min_bytes;
        }
        self.models_soft_ttl_secs = self.models_soft_ttl_secs.min(86_400);
        self.models_hard_ttl_secs = self
            .models_hard_ttl_secs
            .max(self.models_soft_ttl_secs)
            .min(86_400);
        self.probe_interval_secs = self
            .probe_interval_secs
            .clamp(MIN_PROBE_INTERVAL_SECS, MAX_PROBE_INTERVAL_SECS);

        Ok(listen)
    }

    pub fn save_atomic(&self, path: &Path) -> Result<(), ConfigError> {
        let mut copy = self.clone();
        copy.validate_and_normalize()?;
        let serialized = toml::to_string_pretty(&copy)
            .map_err(|e| ConfigError::Parse(path.to_path_buf(), e.to_string()))?;
        write_atomic_0600(path, serialized.as_bytes())
    }
}

pub fn normalize_origin_url(raw: &str) -> Result<String, ConfigError> {
    let trimmed = raw.trim().trim_end_matches('/');
    let parsed = Url::parse(trimmed)
        .map_err(|e| ConfigError::InvalidUpstream(raw.to_string(), e.to_string()))?;
    let host = parsed
        .host_str()
        .ok_or_else(|| ConfigError::InvalidUpstream(raw.to_string(), "missing host".into()))?;
    match parsed.scheme() {
        "https" => {}
        "http" if is_loopback_host(host) => {}
        other => {
            return Err(ConfigError::InvalidUpstream(
                raw.to_string(),
                format!("unsupported scheme '{other}' (only https or loopback http allowed)"),
            ));
        }
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(ConfigError::InvalidUpstream(
            raw.to_string(),
            "credentials in upstream origin URL are not allowed".into(),
        ));
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err(ConfigError::InvalidUpstream(
            raw.to_string(),
            "query or fragment in upstream origin URL is not allowed".into(),
        ));
    }
    let mut origin = format!("{}://{}", parsed.scheme(), host_for_url(&parsed));
    if let Some(port) = parsed.port() {
        origin.push(':');
        origin.push_str(&port.to_string());
    }
    Ok(origin)
}

pub fn validate_proxy_url(raw: &str) -> Result<Url, ConfigError> {
    let parsed = Url::parse(raw.trim())
        .map_err(|e| ConfigError::InvalidProxyUrl(redact_proxy_url(raw), e.to_string()))?;
    match parsed.scheme() {
        "http" | "https" | "socks5" | "socks5h" => {}
        other => {
            return Err(ConfigError::InvalidProxyUrl(
                redact_proxy_url(raw),
                format!("unsupported proxy scheme '{other}'"),
            ));
        }
    }
    if parsed.host_str().is_none() {
        return Err(ConfigError::InvalidProxyUrl(
            redact_proxy_url(raw),
            "missing proxy host".into(),
        ));
    }
    Ok(parsed)
}

pub fn redact_proxy_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    match Url::parse(trimmed) {
        Ok(parsed) => {
            let host = host_for_url(&parsed);
            let port_part = parsed
                .port()
                .map(|p| format!(":{p}"))
                .unwrap_or_default();
            if !parsed.username().is_empty() || parsed.password().is_some() {
                format!("{}://***@{}{}", parsed.scheme(), host, port_part)
            } else {
                format!("{}://{}{}", parsed.scheme(), host, port_part)
            }
        }
        Err(_) => "<invalid-proxy-url>".to_string(),
    }
}

pub fn is_loopback_host(host: &str) -> bool {
    let clean = host
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase();
    if clean == "localhost" {
        return true;
    }
    clean
        .parse::<std::net::IpAddr>()
        .map(|ip| ip.is_loopback())
        .unwrap_or(false)
}

fn host_for_url(parsed: &Url) -> String {
    match parsed.host() {
        Some(url::Host::Ipv6(v6)) => format!("[{v6}]"),
        Some(url::Host::Ipv4(v4)) => v4.to_string(),
        Some(url::Host::Domain(d)) => d.to_ascii_lowercase(),
        None => String::new(),
    }
}

#[derive(Debug, Clone)]
pub struct EdgePaths {
    pub home_dir: PathBuf,
    pub binary_path: PathBuf,
    pub config_path: PathBuf,
    pub ctl_sock_path: PathBuf,
    pub plist_path: PathBuf,
    pub log_path: PathBuf,
    pub codex_config_path: PathBuf,
}

impl EdgePaths {
    pub fn from_env() -> Result<Self, ConfigError> {
        let home = std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .ok_or_else(|| {
                ConfigError::Io(
                    PathBuf::from("~"),
                    std::io::Error::new(std::io::ErrorKind::NotFound, "HOME is not set"),
                )
            })?;
        let codex_dir = std::env::var_os("CODEX_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".codex"));
        Ok(Self::from_roots(home, codex_dir))
    }

    pub fn from_roots(home_dir: PathBuf, codex_dir: PathBuf) -> Self {
        Self {
            binary_path: home_dir.join(".local/bin/apicloud-edge"),
            config_path: home_dir.join(".config/apicloud-edge/config.toml"),
            ctl_sock_path: home_dir.join("Library/Caches/apicloud-edge/ctl.sock"),
            plist_path: home_dir.join(format!("Library/LaunchAgents/{LAUNCHD_LABEL}.plist")),
            log_path: home_dir.join("Library/Logs/apicloud-edge/daemon.log"),
            codex_config_path: codex_dir.join("config.toml"),
            home_dir,
        }
    }
}

pub fn ensure_private_dir(dir: &Path) -> Result<(), ConfigError> {
    if !dir.exists() {
        fs::create_dir_all(dir).map_err(|e| ConfigError::Io(dir.to_path_buf(), e))?;
    }
    #[cfg(unix)]
    {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
            .map_err(|e| ConfigError::Io(dir.to_path_buf(), e))?;
    }
    Ok(())
}

pub fn write_atomic_0600(path: &Path, content: &[u8]) -> Result<(), ConfigError> {
    let parent = path
        .parent()
        .ok_or_else(|| ConfigError::Io(path.to_path_buf(), std::io::Error::other("missing parent")))?;
    ensure_private_dir(parent)?;
    write_atomic_file_only(parent, path, content, 0o600)
}

/// Atomically write a file without mutating permissions of its existing parent directory
/// (e.g. `~/Library/LaunchAgents`, which is a macOS user system directory normally 0755).
pub fn write_atomic_preserving_parent_mode(
    path: &Path,
    content: &[u8],
    file_mode: u32,
) -> Result<(), ConfigError> {
    let parent = path
        .parent()
        .ok_or_else(|| ConfigError::Io(path.to_path_buf(), std::io::Error::other("missing parent")))?;
    if !parent.exists() {
        fs::create_dir_all(parent).map_err(|e| ConfigError::Io(parent.to_path_buf(), e))?;
    }
    write_atomic_file_only(parent, path, content, file_mode)
}

fn write_atomic_file_only(
    parent: &Path,
    path: &Path,
    content: &[u8],
    file_mode: u32,
) -> Result<(), ConfigError> {
    let suffix: u64 = rand::rng().random();
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("tmp");
    let tmp_path = parent.join(format!(".{file_name}.tmp.{suffix:016x}"));

    let mut opts = OpenOptions::new();
    opts.create_new(true).write(true);
    #[cfg(unix)]
    opts.mode(file_mode);

    let res = (|| -> Result<(), std::io::Error> {
        let mut f = opts.open(&tmp_path)?;
        f.write_all(content)?;
        f.sync_all()?;
        drop(f);
        #[cfg(unix)]
        fs::set_permissions(&tmp_path, fs::Permissions::from_mode(file_mode))?;
        fs::rename(&tmp_path, path)?;
        Ok(())
    })();

    if let Err(e) = res {
        let _ = fs::remove_file(&tmp_path);
        return Err(ConfigError::Io(path.to_path_buf(), e));
    }
    #[cfg(not(unix))]
    let _ = file_mode;
    Ok(())
}

/// Rotate log file safely under `launchd` `StandardOutPath`/`StandardErrorPath`:
/// `launchd` opens `daemon.log` BEFORE `exec`, so renaming it would keep fd 1/2 writing into
/// `daemon.log.1` forever. Instead:
/// 1) Stream-copy into a fresh `0600` temp file in the same directory (eliminates 0644 TOCTOU)
/// 2) Atomically `rename` onto `daemon.log.1` (never corrupts previous backup on partial write)
/// 3) Truncate `daemon.log` in-place preserving the original inode.
pub fn rotate_log_if_needed(path: &Path, max_bytes: u64) -> Result<(), ConfigError> {
    let meta = match fs::metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(ConfigError::Io(path.to_path_buf(), e)),
    };
    if meta.len() < max_bytes {
        return Ok(());
    }
    let rotated = path.with_extension("log.1");
    let parent = rotated.parent().unwrap_or_else(|| Path::new("."));
    let mut rand_bytes = [0u8; 6];
    rand::rng().fill(&mut rand_bytes);
    let tmp_name = format!(
        ".{}.rot.{}.tmp",
        rotated
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("daemon.log.1"),
        hex::encode(rand_bytes)
    );
    let tmp_path = parent.join(tmp_name);

    let copy_res: std::io::Result<()> = (|| {
        let mut src = fs::File::open(path)?;
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        opts.mode(0o600);
        let mut dst = opts.open(&tmp_path)?;
        #[cfg(unix)]
        let _ = fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600));
        std::io::copy(&mut src, &mut dst)?;
        dst.sync_all()?;
        Ok(())
    })();
    if let Err(e) = copy_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(ConfigError::Io(tmp_path, e));
    }
    if let Err(e) = fs::rename(&tmp_path, &rotated) {
        let _ = fs::remove_file(&tmp_path);
        return Err(ConfigError::Io(rotated, e));
    }
    let f = OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(path)
        .map_err(|e| ConfigError::Io(path.to_path_buf(), e))?;
    let _ = f.sync_all();
    Ok(())
}

const LOG_ROTATE_FAILURE_COOLDOWN: Duration = Duration::from_secs(60);

/// Long-running `O_APPEND` rotating log writer for `apicloud-edge daemon`:
/// - Continuously rotates mid-process via `0600` temp copy + atomic rename + in-place truncate
/// - Detects external deletion/replacement (unlinked inode) and cleanly reopens `self.path`
/// - Applies a 60s failure cooldown so disk-full errors never spin `stat/copy` on every log line.
pub struct RotatingLogWriter {
    path: PathBuf,
    max_bytes: u64,
    file: fs::File,
    approx_len: u64,
    last_rotate_failure: Option<Instant>,
}

impl RotatingLogWriter {
    fn open_append_0600(path: &Path) -> Result<(fs::File, u64), ConfigError> {
        let mut opts = OpenOptions::new();
        opts.create(true).append(true);
        #[cfg(unix)]
        opts.mode(0o600);
        let file = opts
            .open(path)
            .map_err(|e| ConfigError::Io(path.to_path_buf(), e))?;
        #[cfg(unix)]
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
        let approx_len = file.metadata().map(|m| m.len()).unwrap_or(0);
        Ok((file, approx_len))
    }

    pub fn open(path: PathBuf, max_bytes: u64) -> Result<Self, ConfigError> {
        if let Some(parent) = path.parent() {
            ensure_private_dir(parent)?;
        }
        let _ = rotate_log_if_needed(&path, max_bytes);
        let (file, approx_len) = Self::open_append_0600(&path)?;
        Ok(Self {
            path,
            max_bytes: max_bytes.max(1024),
            file,
            approx_len,
            last_rotate_failure: None,
        })
    }

    fn path_detached_from_fd(&self) -> bool {
        let Ok(path_meta) = fs::metadata(&self.path) else {
            return true;
        };
        #[cfg(unix)]
        {
            if let Ok(fd_meta) = self.file.metadata() {
                return path_meta.ino() != fd_meta.ino() || path_meta.dev() != fd_meta.dev();
            }
        }
        #[cfg(not(unix))]
        let _ = path_meta;
        false
    }

    fn maybe_rotate(&mut self) {
        if self.approx_len < self.max_bytes {
            return;
        }
        if let Some(failed_at) = self.last_rotate_failure
            && failed_at.elapsed() < LOG_ROTATE_FAILURE_COOLDOWN
        {
            return;
        }
        let _ = self.file.flush();
        if self.path_detached_from_fd() {
            if let Ok((new_file, new_len)) = Self::open_append_0600(&self.path) {
                self.file = new_file;
                self.approx_len = new_len;
                self.last_rotate_failure = None;
            } else {
                self.last_rotate_failure = Some(Instant::now());
            }
            return;
        }
        match rotate_log_if_needed(&self.path, self.max_bytes) {
            Ok(()) => {
                self.approx_len = self.file.metadata().map(|m| m.len()).unwrap_or(0);
                self.last_rotate_failure = None;
            }
            Err(_) => {
                self.last_rotate_failure = Some(Instant::now());
            }
        }
    }
}

impl Write for RotatingLogWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.maybe_rotate();
        let n = self.file.write(buf)?;
        self.approx_len = self.approx_len.saturating_add(n as u64);
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.file.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_config_rejects_non_loopback_and_normalizes_origins() {
        let mut bad = EdgeConfig {
            listen_addr: "0.0.0.0:18789".to_string(),
            ..Default::default()
        };
        assert!(matches!(
            bad.validate_and_normalize(),
            Err(ConfigError::NonLoopbackListenAddr(_))
        ));

        let mut ok_v6 = EdgeConfig {
            listen_addr: "[::1]:18789".to_string(),
            upstreams: vec![
                "https://Example.COM/".to_string(),
                "https://example.com".to_string(),
                "http://127.0.0.1:8080/".to_string(),
            ],
            probe_interval_secs: 5,
            zstd_max_bytes: 999 * 1024 * 1024,
            ..Default::default()
        };
        let addr = ok_v6.validate_and_normalize().unwrap();
        assert_eq!(addr.to_string(), "[::1]:18789");
        assert_eq!(
            ok_v6.upstreams,
            vec!["https://example.com", "http://127.0.0.1:8080"]
        );
        assert_eq!(ok_v6.probe_interval_secs, MIN_PROBE_INTERVAL_SECS);
        assert_eq!(ok_v6.zstd_max_bytes, MAX_ALLOWED_ZSTD_MAX_BYTES);

        // Plain HTTP on non-loopback upstream is rejected
        let mut bad_http = EdgeConfig {
            upstreams: vec!["http://example.com".to_string()],
            ..Default::default()
        };
        assert!(matches!(
            bad_http.validate_and_normalize(),
            Err(ConfigError::InvalidUpstream(_, _))
        ));
    }

    #[test]
    fn test_redact_proxy_url_masks_credentials() {
        assert_eq!(
            redact_proxy_url("http://alice:s3cr3t@127.0.0.1:7897"),
            "http://***@127.0.0.1:7897"
        );
        assert_eq!(
            redact_proxy_url("socks5h://[::1]:1080"),
            "socks5h://[::1]:1080"
        );
        assert_eq!(redact_proxy_url("not a url"), "<invalid-proxy-url>");
    }

    #[test]
    fn test_save_atomic_and_rotate_log() {
        let dir = tempfile::tempdir().unwrap();
        let cfg_path = dir.path().join("sub/config.toml");
        let cfg = EdgeConfig {
            upstreams: vec!["https://gateway.example".to_string()],
            saved_base_url: Some("https://gateway.example/v1/".to_string()),
            saved_model_catalog_url: Some("https://gateway.example/backend-api/codex/models/".to_string()),
            ..Default::default()
        };
        cfg.save_atomic(&cfg_path).unwrap();
        let loaded = EdgeConfig::load_or_default(&cfg_path).unwrap();
        assert_eq!(loaded.upstreams, vec!["https://gateway.example"]);
        assert_eq!(loaded.saved_base_url.as_deref(), Some("https://gateway.example/v1"));
        assert_eq!(
            loaded.saved_model_catalog_url.as_deref(),
            Some("https://gateway.example/backend-api/codex/models")
        );
        #[cfg(unix)]
        {
            let mode = fs::metadata(&cfg_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let log_path = dir.path().join("daemon.log");
        fs::write(&log_path, vec![b'x'; 200]).unwrap();
        #[cfg(unix)]
        let orig_ino = {
            use std::os::unix::fs::MetadataExt;
            fs::metadata(&log_path).unwrap().ino()
        };
        rotate_log_if_needed(&log_path, 100).unwrap();
        assert!(log_path.exists(), "in-place truncation must preserve original log inode");
        assert_eq!(fs::metadata(&log_path).unwrap().len(), 0);
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(fs::metadata(&log_path).unwrap().ino(), orig_ino);
        }
        assert_eq!(fs::metadata(dir.path().join("daemon.log.1")).unwrap().len(), 200);

        // RotatingLogWriter continuously rotates mid-process via O_APPEND + in-place truncate
        // without changing inode or introducing NUL sparse holes.
        let live_log = dir.path().join("live_daemon.log");
        let mut rot = RotatingLogWriter::open(live_log.clone(), 1024).unwrap();
        #[cfg(unix)]
        let live_ino = {
            use std::os::unix::fs::MetadataExt;
            fs::metadata(&live_log).unwrap().ino()
        };
        rot.write_all(&vec![b'A'; 1200]).unwrap();
        rot.write_all(b"after-rotation-line\n").unwrap();
        rot.flush().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(fs::metadata(&live_log).unwrap().ino(), live_ino);
        }
        let rotated_bytes = fs::read(dir.path().join("live_daemon.log.1")).unwrap();
        assert_eq!(rotated_bytes.len(), 1200);
        let cur_bytes = fs::read(&live_log).unwrap();
        assert_eq!(cur_bytes, b"after-rotation-line\n", "O_APPEND must avoid NUL holes after in-place truncate");
        #[cfg(unix)]
        {
            let rot_mode = fs::metadata(dir.path().join("live_daemon.log.1"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(rot_mode, 0o600);
        }

        // Unlinking the log externally while over threshold must trigger clean reopen instead of looping
        rot.write_all(&vec![b'B'; 1100]).unwrap();
        fs::remove_file(&live_log).unwrap();
        rot.write_all(b"reopened-fresh\n").unwrap();
        rot.flush().unwrap();
        assert_eq!(fs::read(&live_log).unwrap(), b"reopened-fresh\n");
    }
}
