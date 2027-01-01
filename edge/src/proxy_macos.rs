use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
#[cfg(target_os = "macos")]
use std::process::Command;

use url::Url;

use crate::config::{EdgeConfig, ProxyDiscovery, is_loopback_host, validate_proxy_url};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExceptionRule {
    LocalShortHost,
    IpCidr { network: IpAddr, prefix_len: u8 },
    ExactHost(String),
    WildcardSuffix(String),
}

impl ExceptionRule {
    pub fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        if trimmed.eq_ignore_ascii_case("<local>") {
            return Some(Self::LocalShortHost);
        }
        if let Some((ip_str, prefix_str)) = trimmed.split_once('/')
            && let (Ok(ip), Ok(prefix)) = (ip_str.trim().parse::<IpAddr>(), prefix_str.trim().parse::<u8>())
        {
            let max_bits = match ip {
                IpAddr::V4(_) => 32,
                IpAddr::V6(_) => 128,
            };
            if prefix <= max_bits {
                return Some(Self::IpCidr {
                    network: ip,
                    prefix_len: prefix,
                });
            }
        }
        let lower = trimmed.to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("*.") {
            let clean = rest.trim_start_matches('.');
            if !clean.is_empty() {
                return Some(Self::WildcardSuffix(clean.to_string()));
            }
            return None;
        }
        if let Some(rest) = lower.strip_prefix('.') {
            if !rest.is_empty() {
                return Some(Self::WildcardSuffix(rest.to_string()));
            }
            return None;
        }
        let clean = lower
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_string();
        Some(Self::ExactHost(clean))
    }

    pub fn matches(&self, host: &str) -> bool {
        let h = host
            .trim()
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_ascii_lowercase();
        if h.is_empty() {
            return false;
        }
        match self {
            Self::LocalShortHost => !h.contains('.') && !h.contains(':'),
            Self::IpCidr {
                network,
                prefix_len,
            } => {
                let Ok(ip) = h.parse::<IpAddr>() else {
                    return false;
                };
                ip_in_cidr(ip, *network, *prefix_len)
            }
            Self::ExactHost(expected) => h == *expected,
            Self::WildcardSuffix(suffix) => {
                if h.parse::<IpAddr>().is_ok() {
                    return false;
                }
                h == *suffix
                    || (h.len() > suffix.len()
                        && h.ends_with(suffix.as_str())
                        && h.as_bytes()[h.len() - suffix.len() - 1] == b'.')
            }
        }
    }
}

fn ip_in_cidr(ip: IpAddr, net: IpAddr, prefix_len: u8) -> bool {
    match (ip, net) {
        (IpAddr::V4(a), IpAddr::V4(b)) => {
            if prefix_len == 0 {
                return true;
            }
            let mask = u32::MAX.checked_shl(u32::from(32 - prefix_len)).unwrap_or(0);
            (u32::from(a) & mask) == (u32::from(b) & mask)
        }
        (IpAddr::V6(a), IpAddr::V6(b)) => {
            if prefix_len == 0 {
                return true;
            }
            let mask = u128::MAX.checked_shl(u32::from(128 - prefix_len)).unwrap_or(0);
            (u128::from(a) & mask) == (u128::from(b) & mask)
        }
        _ => false,
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScutilProxyState {
    pub http_enabled: bool,
    pub http_host: Option<String>,
    pub http_port: Option<u16>,
    pub https_enabled: bool,
    pub https_host: Option<String>,
    pub https_port: Option<u16>,
    pub socks_enabled: bool,
    pub socks_host: Option<String>,
    pub socks_port: Option<u16>,
    pub exceptions: Vec<ExceptionRule>,
}

impl ScutilProxyState {
    pub fn is_excluded(&self, host: &str) -> bool {
        self.exceptions.iter().any(|r| r.matches(host))
    }

    pub fn proxy_for_scheme(&self, scheme: &str, target_host: &str) -> Option<String> {
        if self.is_excluded(target_host) {
            return None;
        }
        let try_https = || {
            if self.https_enabled {
                format_proxy_url("http", self.https_host.as_deref()?, self.https_port?)
            } else {
                None
            }
        };
        let try_http = || {
            if self.http_enabled {
                format_proxy_url("http", self.http_host.as_deref()?, self.http_port?)
            } else {
                None
            }
        };
        let try_socks = || {
            if self.socks_enabled {
                format_proxy_url("socks5h", self.socks_host.as_deref()?, self.socks_port?)
            } else {
                None
            }
        };
        match scheme {
            "https" | "wss" => try_https().or_else(try_socks),
            "http" | "ws" => try_http().or_else(try_socks),
            _ => try_https().or_else(try_http).or_else(try_socks),
        }
    }

    pub fn any_enabled(&self) -> bool {
        (self.https_enabled && self.https_host.is_some() && self.https_port.is_some())
            || (self.http_enabled && self.http_host.is_some() && self.http_port.is_some())
            || (self.socks_enabled && self.socks_host.is_some() && self.socks_port.is_some())
    }
}

pub fn format_proxy_url(scheme: &str, host: &str, port: u16) -> Option<String> {
    let clean = host.trim().trim_start_matches('[').trim_end_matches(']');
    if clean.is_empty() || port == 0 {
        return None;
    }
    if clean.parse::<Ipv6Addr>().is_ok() || clean.contains(':') {
        Some(format!("{scheme}://[{clean}]:{port}"))
    } else {
        Some(format!("{scheme}://{clean}:{port}"))
    }
}

/// Parse real macOS `/usr/sbin/scutil --proxy` output:
/// ```text
/// <dictionary> {
///   ExceptionsList : <array> {
///     0 : 127.0.0.1
///     1 : 192.168.0.0/16
///     2 : *.local
///     3 : <local>
///   }
///   HTTPSEnable : 1
///   HTTPSPort : 7897
///   HTTPSProxy : 127.0.0.1
/// }
/// ```
pub fn parse_scutil_proxy_output(raw: &str) -> ScutilProxyState {
    let mut state = ScutilProxyState::default();
    let mut in_exceptions = false;

    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if in_exceptions {
            if trimmed == "}" {
                in_exceptions = false;
                continue;
            }
            if let Some((_, val)) = trimmed.split_once(':')
                && let Some(rule) = ExceptionRule::parse(val)
            {
                state.exceptions.push(rule);
            }
            continue;
        }
        let Some((key_raw, val_raw)) = trimmed.split_once(':') else {
            continue;
        };
        let key = key_raw.trim();
        let val = val_raw.trim();
        if key == "ExceptionsList" && val.contains('{') {
            in_exceptions = true;
            continue;
        }
        match key {
            "HTTPEnable" => state.http_enabled = val == "1",
            "HTTPProxy" if !val.is_empty() => state.http_host = Some(val.to_string()),
            "HTTPPort" => state.http_port = val.parse::<u16>().ok(),
            "HTTPSEnable" => state.https_enabled = val == "1",
            "HTTPSProxy" if !val.is_empty() => state.https_host = Some(val.to_string()),
            "HTTPSPort" => state.https_port = val.parse::<u16>().ok(),
            "SOCKSEnable" => state.socks_enabled = val == "1",
            "SOCKSProxy" if !val.is_empty() => state.socks_host = Some(val.to_string()),
            "SOCKSPort" => state.socks_port = val.parse::<u16>().ok(),
            _ => {}
        }
    }
    state
}

pub trait SystemProxyProvider: Send + Sync {
    fn query(&self) -> ScutilProxyState;
}

#[derive(Debug, Default)]
pub struct ScutilProxyProvider;

impl SystemProxyProvider for ScutilProxyProvider {
    fn query(&self) -> ScutilProxyState {
        #[cfg(target_os = "macos")]
        {
            let Ok(output) = Command::new("/usr/sbin/scutil").arg("--proxy").output() else {
                return ScutilProxyState::default();
            };
            if !output.status.success() {
                return ScutilProxyState::default();
            }
            let text = String::from_utf8_lossy(&output.stdout);
            parse_scutil_proxy_output(&text)
        }
        #[cfg(not(target_os = "macos"))]
        {
            ScutilProxyState::default()
        }
    }
}

/// Snapshot of process proxy environment variables honoring exact `curl`/`reqwest` precedence
/// (lowercase variables override uppercase, including empty `no_proxy=""`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EnvProxySnapshot {
    pub vars: BTreeMap<String, String>,
}

impl EnvProxySnapshot {
    pub fn from_process() -> Self {
        let mut vars = BTreeMap::new();
        for key in [
            "http_proxy",
            "HTTP_PROXY",
            "https_proxy",
            "HTTPS_PROXY",
            "all_proxy",
            "ALL_PROXY",
            "no_proxy",
            "NO_PROXY",
        ] {
            if let Ok(val) = std::env::var(key) {
                vars.insert(key.to_string(), val);
            }
        }
        Self { vars }
    }

    pub fn from_pairs<I, K, V>(pairs: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        let vars = pairs
            .into_iter()
            .map(|(k, v)| (k.into(), v.into()))
            .collect();
        Self { vars }
    }

    pub fn effective_no_proxy(&self) -> Option<&str> {
        if let Some(low) = self.vars.get("no_proxy") {
            Some(low.as_str())
        } else {
            self.vars.get("NO_PROXY").map(String::as_str)
        }
    }

    pub fn has_any_proxy_var(&self) -> bool {
        [
            "http_proxy",
            "HTTP_PROXY",
            "https_proxy",
            "HTTPS_PROXY",
            "all_proxy",
            "ALL_PROXY",
        ]
        .iter()
        .any(|k| self.vars.get(*k).is_some_and(|v| !v.trim().is_empty()))
    }

    pub fn has_loopback_hijacking_proxy_var(&self) -> bool {
        ["http_proxy", "HTTP_PROXY", "all_proxy", "ALL_PROXY"]
            .iter()
            .any(|k| self.vars.get(*k).is_some_and(|v| !v.trim().is_empty()))
    }

    /// Resolve proxy URL from environment variables for `target_url` following `curl`/`reqwest` rules.
    pub fn resolve_for_url(&self, target_url: &Url) -> Option<String> {
        let host = target_url.host_str()?;
        let port = target_url.port_or_known_default();
        if let Some(np) = self.effective_no_proxy()
            && host_matches_no_proxy(host, port, np)
        {
            return None;
        }
        let get_non_empty = |k: &str| {
            self.vars
                .get(k)
                .map(|v| v.trim())
                .filter(|v| !v.is_empty())
                .map(ToString::to_string)
        };
        match target_url.scheme() {
            "https" | "wss" => get_non_empty("https_proxy")
                .or_else(|| get_non_empty("HTTPS_PROXY"))
                .or_else(|| get_non_empty("all_proxy"))
                .or_else(|| get_non_empty("ALL_PROXY")),
            "http" | "ws" => get_non_empty("http_proxy")
                .or_else(|| get_non_empty("HTTP_PROXY"))
                .or_else(|| get_non_empty("all_proxy"))
                .or_else(|| get_non_empty("ALL_PROXY")),
            _ => get_non_empty("all_proxy").or_else(|| get_non_empty("ALL_PROXY")),
        }
    }

    /// Returns true if current shell proxy env vars would hijack loopback HTTP/WS to `listen_addr`.
    pub fn would_hijack_loopback(&self, listen_addr: SocketAddr) -> bool {
        if !self.has_loopback_hijacking_proxy_var() {
            return false;
        }
        let np = self.effective_no_proxy().unwrap_or("");
        let port = Some(listen_addr.port());
        let covers_localhost = host_matches_no_proxy("localhost", port, np);
        if listen_addr.ip().is_ipv6() {
            let covers_v6 = host_matches_no_proxy("::1", port, np);
            !(covers_v6 && covers_localhost)
        } else {
            let covers_v4 = host_matches_no_proxy("127.0.0.1", port, np);
            !(covers_v4 && covers_localhost)
        }
    }
}

/// Exact `curl`-compatible `NO_PROXY` matcher:
/// - `*` matches everything
/// - IPv4/IPv6 literals only match exact IP (or CIDR), NEVER domain dot-suffixes
/// - Entries with explicit `:port` (including `[::1]:port`) only match when target port equals it
pub fn host_matches_no_proxy(host: &str, target_port: Option<u16>, no_proxy: &str) -> bool {
    let h = host
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase();
    if h.is_empty() || no_proxy.trim().is_empty() {
        return false;
    }
    let parsed_ip = h.parse::<IpAddr>().ok();

    for raw_item in no_proxy.split(',') {
        let item = raw_item.trim();
        if item.is_empty() {
            continue;
        }
        if item == "*" {
            return true;
        }

        // CIDR entry (e.g. 127.0.0.0/8)
        if let Some((net_str, pref_str)) = item.split_once('/')
            && let (Ok(net_ip), Ok(pref)) = (net_str.trim().parse::<IpAddr>(), pref_str.trim().parse::<u8>())
        {
            if let Some(target_ip) = parsed_ip
                && ip_in_cidr(target_ip, net_ip, pref)
            {
                return true;
            }
            continue;
        }

        let (item_host_raw, item_port) = split_no_proxy_host_port(item);
        if let Some(p) = item_port
            && let Some(tp) = target_port
            && p != tp
        {
            continue;
        }
        let item_host = item_host_raw
            .trim()
            .trim_start_matches('.')
            .to_ascii_lowercase();
        if item_host.is_empty() {
            continue;
        }
        if h == item_host {
            return true;
        }
        if parsed_ip.is_none()
            && h.len() > item_host.len()
            && h.ends_with(item_host.as_str())
            && h.as_bytes()[h.len() - item_host.len() - 1] == b'.'
        {
            return true;
        }
    }
    false
}

fn split_no_proxy_host_port(item: &str) -> (&str, Option<u16>) {
    if let Some(rest) = item.strip_prefix('[') {
        if let Some((inner, after)) = rest.split_once(']') {
            let port = after
                .strip_prefix(':')
                .and_then(|p| p.parse::<u16>().ok());
            return (inner, port);
        }
        return (rest, None);
    }
    if item.matches(':').count() == 1
        && let Some((host, port_s)) = item.split_once(':')
        && let Ok(port) = port_s.parse::<u16>()
    {
        return (host, Some(port));
    }
    (item, None)
}

pub fn is_self_loopback_proxy(proxy_url: &str, listen_addr: SocketAddr) -> bool {
    let Ok(parsed) = Url::parse(proxy_url.trim()) else {
        return false;
    };
    let Some(host) = parsed.host_str() else {
        return false;
    };
    if !is_loopback_host(host) {
        return false;
    }
    let proxy_port = parsed.port().unwrap_or(match parsed.scheme() {
        "https" => 443,
        "socks5" | "socks5h" => 1080,
        _ => 80,
    });
    proxy_port == listen_addr.port()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProxySource {
    Explicit,
    Env,
    Scutil,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedProxy {
    pub url: String,
    pub source: ProxySource,
}

/// Resolve the upstream proxy candidate for `upstream_origin` respecting `ProxyDiscovery`,
/// `NO_PROXY` / `ExceptionsList`, and static self-loopback filtering.
pub fn resolve_upstream_proxy(
    upstream_origin: &str,
    config: &EdgeConfig,
    env: &EnvProxySnapshot,
    scutil: &ScutilProxyState,
    listen_addr: SocketAddr,
) -> Option<ResolvedProxy> {
    if config.proxy_discovery == ProxyDiscovery::None {
        return None;
    }
    let target = Url::parse(upstream_origin).ok()?;
    let target_host = target.host_str()?;

    let filter_self = |url: String, source: ProxySource| -> Option<ResolvedProxy> {
        if validate_proxy_url(&url).is_err() || is_self_loopback_proxy(&url, listen_addr) {
            None
        } else {
            Some(ResolvedProxy { url, source })
        }
    };

    if !config.explicit_proxy.trim().is_empty()
        && let Some(p) = filter_self(config.explicit_proxy.trim().to_string(), ProxySource::Explicit)
    {
        return Some(p);
    }

    if matches!(
        config.proxy_discovery,
        ProxyDiscovery::Auto | ProxyDiscovery::EnvOnly
    ) && let Some(env_proxy) = env.resolve_for_url(&target)
        && let Some(p) = filter_self(env_proxy, ProxySource::Env)
    {
        return Some(p);
    }

    if matches!(
        config.proxy_discovery,
        ProxyDiscovery::Auto | ProxyDiscovery::SystemOnly
    ) && let Some(sys_proxy) = scutil.proxy_for_scheme(target.scheme(), target_host)
        && let Some(p) = filter_self(sys_proxy, ProxySource::Scutil)
    {
        return Some(p);
    }

    None
}

/// Helper for checking whether loopback literals (including `::1` when listening on IPv6)
/// are covered by macOS `scutil` `ExceptionsList`.
pub fn scutil_excludes_loopback(scutil: &ScutilProxyState) -> bool {
    scutil_excludes_loopback_for(scutil, SocketAddr::from(([127, 0, 0, 1], 18789)))
}

pub fn scutil_excludes_loopback_for(scutil: &ScutilProxyState, listen_addr: SocketAddr) -> bool {
    if !scutil.http_enabled && !scutil.socks_enabled {
        return true;
    }
    let lh = scutil.is_excluded("localhost");
    if listen_addr.ip().is_ipv6() {
        scutil.is_excluded("::1") && lh
    } else {
        scutil.is_excluded(&Ipv4Addr::LOCALHOST.to_string()) && lh
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_SCUTIL: &str = r#"
<dictionary> {
  ExceptionsList : <array> {
    0 : 127.0.0.1
    1 : 192.168.0.0/16
    2 : 10.0.0.0/8
    3 : 172.16.0.0/12
    4 : localhost
    5 : *.local
    6 : fe80::/10
    7 : <local>
  }
  HTTPEnable : 1
  HTTPPort : 7897
  HTTPProxy : 127.0.0.1
  HTTPSEnable : 1
  HTTPSPort : 7897
  HTTPSProxy : 127.0.0.1
  SOCKSEnable : 1
  SOCKSPort : 7897
  SOCKSProxy : ::1
}
"#;

    #[test]
    fn test_parse_scutil_proxy_colon_and_cidr_exceptions() {
        let parsed = parse_scutil_proxy_output(SAMPLE_SCUTIL);
        assert!(parsed.https_enabled);
        assert_eq!(parsed.https_host.as_deref(), Some("127.0.0.1"));
        assert_eq!(parsed.https_port, Some(7897));
        assert!(parsed.socks_enabled);
        assert_eq!(parsed.socks_host.as_deref(), Some("::1"));

        assert!(parsed.is_excluded("127.0.0.1"));
        assert!(parsed.is_excluded("192.168.12.34"));
        assert!(!parsed.is_excluded("192.169.0.1"));
        assert!(parsed.is_excluded("10.255.0.1"));
        assert!(parsed.is_excluded("foo.local"));
        assert!(!parsed.is_excluded("notlocal.com"));
        assert!(parsed.is_excluded("intranet")); // <local> short host
        assert!(parsed.is_excluded("fe80::1"));
        assert!(!parsed.is_excluded("api.example.com"));

        assert_eq!(
            parsed.proxy_for_scheme("https", "api.example.com").as_deref(),
            Some("http://127.0.0.1:7897")
        );
        assert_eq!(parsed.proxy_for_scheme("https", "192.168.1.5"), None);
        assert!(scutil_excludes_loopback(&parsed));

        // SOCKS-only macOS system proxy without loopback exceptions MUST report unsafe (false)
        let socks_only = parse_scutil_proxy_output(
            "<dictionary> {\n  SOCKSEnable : 1\n  SOCKSProxy : 127.0.0.1\n  SOCKSPort : 7897\n}\n",
        );
        assert!(!scutil_excludes_loopback(&socks_only));

        // IPv6 listen_addr requires `::1` in ExceptionsList and NO_PROXY
        let v6_addr: SocketAddr = "[::1]:18789".parse().unwrap();
        assert!(!scutil_excludes_loopback_for(&parsed, v6_addr));
        let mut env_v6 = EnvProxySnapshot::default();
        env_v6
            .vars
            .insert("HTTP_PROXY".into(), "http://127.0.0.1:7897".into());
        env_v6
            .vars
            .insert("NO_PROXY".into(), "127.0.0.1,localhost".into());
        assert!(env_v6.would_hijack_loopback(v6_addr));
        env_v6
            .vars
            .insert("NO_PROXY".into(), "127.0.0.1,localhost,::1".into());
        assert!(!env_v6.would_hijack_loopback(v6_addr));
    }

    #[test]
    fn test_scutil_ipv6_socks_fallback_formats_brackets() {
        let raw = r#"
<dictionary> {
  HTTPSEnable : 0
  SOCKSEnable : 1
  SOCKSPort : 1080
  SOCKSProxy : ::1
}
"#;
        let parsed = parse_scutil_proxy_output(raw);
        assert_eq!(
            parsed.proxy_for_scheme("https", "api.example.com").as_deref(),
            Some("socks5h://[::1]:1080")
        );
    }

    #[test]
    fn test_no_proxy_curl_precedence_ip_guard_and_ports() {
        assert!(!host_matches_no_proxy("127.0.0.1", Some(18789), "0.1"));
        assert!(!host_matches_no_proxy("127.0.0.1", Some(18789), "127.0.0.1:9999"));
        assert!(host_matches_no_proxy("127.0.0.1", Some(18789), "127.0.0.1:18789"));
        assert!(host_matches_no_proxy("127.0.0.1", Some(18789), "127.0.0.0/8"));
        assert!(host_matches_no_proxy("::1", Some(18789), "[::1]:18789"));
        assert!(host_matches_no_proxy("api.example.com", Some(443), ".example.com"));
        assert!(!host_matches_no_proxy("badexample.com", Some(443), "example.com"));

        // Lowercase empty `no_proxy=""` overrides `NO_PROXY="127.0.0.1,localhost"`
        let listen: SocketAddr = "127.0.0.1:18789".parse().unwrap();
        let snap = EnvProxySnapshot::from_pairs([
            ("HTTP_PROXY", "http://127.0.0.1:7897"),
            ("NO_PROXY", "127.0.0.1,localhost"),
            ("no_proxy", ""),
        ]);
        assert!(snap.would_hijack_loopback(listen));

        let safe_snap = EnvProxySnapshot::from_pairs([
            ("HTTP_PROXY", "http://127.0.0.1:7897"),
            ("no_proxy", "127.0.0.1,localhost"),
        ]);
        assert!(!safe_snap.would_hijack_loopback(listen));
    }

    #[test]
    fn test_self_loopback_proxy_is_filtered_for_all_loopback_forms() {
        let listen: SocketAddr = "127.0.0.1:18789".parse().unwrap();
        assert!(is_self_loopback_proxy("http://127.0.0.1:18789", listen));
        assert!(is_self_loopback_proxy("http://localhost:18789", listen));
        assert!(is_self_loopback_proxy("http://[::1]:18789", listen));
        assert!(is_self_loopback_proxy("http://127.0.0.2:18789", listen));
        assert!(!is_self_loopback_proxy("http://127.0.0.1:7897", listen));

        let cfg = EdgeConfig {
            explicit_proxy: "http://localhost:18789".to_string(),
            ..Default::default()
        };
        let resolved = resolve_upstream_proxy(
            "https://api.example.com",
            &cfg,
            &EnvProxySnapshot::default(),
            &ScutilProxyState::default(),
            listen,
        );
        assert!(resolved.is_none());
    }
}
