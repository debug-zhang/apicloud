use std::collections::HashMap;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use anyhow::{Context as _, bail};
use base64::Engine as _;
use bytes::Bytes;
use rustls_pki_types::ServerName;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::TcpStream;
use tokio_rustls::client::TlsStream;
use url::Url;

use crate::tls::SharedTlsContext;

pub const WS_TUNNEL_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
pub const WS_PREWARM_TTL: Duration = Duration::from_secs(30);
pub const WS_PREWARM_DEBOUNCE: Duration = Duration::from_secs(2);
pub const WS_PREWARM_MAX_SLOTS: usize = 2;
const HAPPY_EYEBALLS_STAGGER: Duration = Duration::from_millis(250);
const PER_ADDR_TCP_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_CONNECT_RESPONSE_BYTES: usize = 16 * 1024;

/// Async stream that replays any pre-read trailing bytes received right after an HTTP `CONNECT 200`
/// header block before delegating subsequent reads directly to the underlying `TcpStream`.
pub struct PrefixedStream<S> {
    prefix: Bytes,
    inner: S,
}

impl<S> PrefixedStream<S> {
    pub fn new(prefix: Bytes, inner: S) -> Self {
        Self { prefix, inner }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for PrefixedStream<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if !self.prefix.is_empty() {
            let take = self.prefix.len().min(buf.remaining());
            let chunk = self.prefix.split_to(take);
            buf.put_slice(&chunk);
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for PrefixedStream<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

pub enum TunnelStream {
    Tcp(TcpStream),
    PrefixedTcp(PrefixedStream<TcpStream>),
    PrefixedProxyTls(Box<PrefixedStream<TlsStream<TcpStream>>>),
}

impl AsyncRead for TunnelStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match &mut *self {
            Self::Tcp(s) => Pin::new(s).poll_read(cx, buf),
            Self::PrefixedTcp(s) => Pin::new(s).poll_read(cx, buf),
            Self::PrefixedProxyTls(s) => Pin::new(&mut **s).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for TunnelStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match &mut *self {
            Self::Tcp(s) => Pin::new(s).poll_write(cx, buf),
            Self::PrefixedTcp(s) => Pin::new(s).poll_write(cx, buf),
            Self::PrefixedProxyTls(s) => Pin::new(&mut **s).poll_write(cx, buf),
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut *self {
            Self::Tcp(s) => Pin::new(s).poll_flush(cx),
            Self::PrefixedTcp(s) => Pin::new(s).poll_flush(cx),
            Self::PrefixedProxyTls(s) => Pin::new(&mut **s).poll_flush(cx),
        }
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut *self {
            Self::Tcp(s) => Pin::new(s).poll_shutdown(cx),
            Self::PrefixedTcp(s) => Pin::new(s).poll_shutdown(cx),
            Self::PrefixedProxyTls(s) => Pin::new(&mut **s).poll_shutdown(cx),
        }
    }
}

pub enum WsStream {
    Plain(TunnelStream),
    Tls(Box<TlsStream<TunnelStream>>),
}

impl AsyncRead for WsStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match &mut *self {
            Self::Plain(s) => Pin::new(s).poll_read(cx, buf),
            Self::Tls(s) => Pin::new(&mut **s).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for WsStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match &mut *self {
            Self::Plain(s) => Pin::new(s).poll_write(cx, buf),
            Self::Tls(s) => Pin::new(&mut **s).poll_write(cx, buf),
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut *self {
            Self::Plain(s) => Pin::new(s).poll_flush(cx),
            Self::Tls(s) => Pin::new(&mut **s).poll_flush(cx),
        }
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut *self {
            Self::Plain(s) => Pin::new(s).poll_shutdown(cx),
            Self::Tls(s) => Pin::new(&mut **s).poll_shutdown(cx),
        }
    }
}

/// Dial an upstream transport stream ready for `tokio_tungstenite::client_async_with_config`:
/// - Direct TCP, HTTP `CONNECT` proxy (preserving any pre-read bytes after `\r\n\r\n`), or `SOCKS5h`
/// - Wrapped in `tokio_rustls` (`ALPN=http/1.1`, shared TLS 1.3 session cache) when target is `https`/`wss`
pub async fn dial_ws_transport(
    upstream_origin: &str,
    proxy_url: Option<&str>,
    tls_ctx: &SharedTlsContext,
    timeout: Duration,
) -> anyhow::Result<WsStream> {
    tokio::time::timeout(
        timeout,
        dial_ws_transport_inner(upstream_origin, proxy_url, tls_ctx, timeout),
    )
    .await
    .map_err(|_| anyhow::anyhow!("upstream WS transport dial timed out after {timeout:?}"))?
}

async fn dial_ws_transport_inner(
    upstream_origin: &str,
    proxy_url: Option<&str>,
    tls_ctx: &SharedTlsContext,
    timeout: Duration,
) -> anyhow::Result<WsStream> {
    let per_addr_timeout = PER_ADDR_TCP_TIMEOUT.min(timeout.max(Duration::from_millis(250)));
    let parsed = Url::parse(upstream_origin).context("invalid upstream origin URL")?;
    let use_tls = matches!(parsed.scheme(), "https" | "wss");
    let target_host = parsed
        .host_str()
        .ok_or_else(|| anyhow::anyhow!("upstream URL missing host"))?
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_string();
    let target_port = parsed
        .port_or_known_default()
        .ok_or_else(|| anyhow::anyhow!("upstream URL missing port"))?;

    let tunnel = match proxy_url {
        None => {
            let tcp = connect_tcp_happy_eyeballs(&target_host, target_port, per_addr_timeout)
                .await
                .with_context(|| format!("direct TCP connect to {target_host}:{target_port}"))?;
            TunnelStream::Tcp(tcp)
        }
        Some(raw_proxy) => {
            let p_url = Url::parse(raw_proxy).context("invalid proxy URL")?;
            match p_url.scheme() {
                "http" => {
                    connect_http_proxy(&p_url, &target_host, target_port, None, per_addr_timeout)
                        .await?
                }
                "https" => {
                    connect_http_proxy(
                        &p_url,
                        &target_host,
                        target_port,
                        Some(tls_ctx),
                        per_addr_timeout,
                    )
                    .await?
                }
                "socks5" | "socks5h" => {
                    connect_socks5_proxy(&p_url, &target_host, target_port, per_addr_timeout)
                        .await?
                }
                other => bail!("unsupported WS tunnel proxy scheme '{other}'"),
            }
        }
    };

    if !use_tls {
        return Ok(WsStream::Plain(tunnel));
    }

    let server_name = ServerName::try_from(target_host.clone())
        .map_err(|_| anyhow::anyhow!("invalid TLS server name '{target_host}'"))?;
    let tls_stream = tls_ctx
        .ws_connector()
        .connect(server_name, tunnel)
        .await
        .context("upstream WS TLS handshake failed")?;
    Ok(WsStream::Tls(Box::new(tls_stream)))
}

/// Lightweight RFC 8305 Happy Eyeballs TCP dialer:
/// Interleaves IPv6 and IPv4 candidates from DNS resolution and staggers attempts by 250ms
/// so a blackholed AAAA record never stalls direct WebSocket connections until total timeout.
async fn connect_tcp_happy_eyeballs(
    host: &str,
    port: u16,
    per_addr_timeout: Duration,
) -> anyhow::Result<TcpStream> {
    let resolved: Vec<std::net::SocketAddr> = tokio::net::lookup_host((host, port))
        .await
        .with_context(|| format!("DNS lookup failed for {host}:{port}"))?
        .collect();
    if resolved.is_empty() {
        bail!("DNS returned no addresses for {host}:{port}");
    }

    let mut v6 = Vec::new();
    let mut v4 = Vec::new();
    for addr in resolved {
        if addr.is_ipv6() {
            v6.push(addr);
        } else {
            v4.push(addr);
        }
    }
    let mut ordered = Vec::with_capacity(v6.len() + v4.len());
    let max_len = v6.len().max(v4.len());
    for idx in 0..max_len {
        if let Some(a) = v6.get(idx) {
            ordered.push(*a);
        }
        if let Some(a) = v4.get(idx) {
            ordered.push(*a);
        }
    }
    ordered.truncate(8);

    if ordered.len() == 1 {
        let tcp = tokio::time::timeout(per_addr_timeout, TcpStream::connect(ordered[0]))
            .await
            .map_err(|_| anyhow::anyhow!("TCP connect to {} timed out", ordered[0]))??;
        let _ = tcp.set_nodelay(true);
        return Ok(tcp);
    }

    let mut join_set = tokio::task::JoinSet::new();
    let mut last_err: Option<anyhow::Error> = None;

    for addr in ordered {
        join_set.spawn(async move {
            match tokio::time::timeout(per_addr_timeout, TcpStream::connect(addr)).await {
                Ok(Ok(tcp)) => {
                    let _ = tcp.set_nodelay(true);
                    Ok(tcp)
                }
                Ok(Err(e)) => Err(anyhow::anyhow!("{addr}: {e}")),
                Err(_) => Err(anyhow::anyhow!("{addr}: connect timed out")),
            }
        });

        // Observe in-flight candidates for up to 250ms; if an earlier candidate fails quickly
        // while a newer candidate is still connecting, hold the stagger window until `deadline`
        // (or until all in-flight attempts finish) before starting the next address.
        let deadline = tokio::time::Instant::now() + HAPPY_EYEBALLS_STAGGER;
        while !join_set.is_empty() {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            match tokio::time::timeout(remaining, join_set.join_next()).await {
                Ok(Some(Ok(Ok(stream)))) => {
                    join_set.abort_all();
                    return Ok(stream);
                }
                Ok(Some(Ok(Err(e)))) => last_err = Some(e),
                Ok(Some(Err(e))) => last_err = Some(e.into()),
                Ok(None) | Err(_) => break,
            }
        }
    }

    while let Some(res) = join_set.join_next().await {
        match res {
            Ok(Ok(stream)) => {
                join_set.abort_all();
                return Ok(stream);
            }
            Ok(Err(e)) => last_err = Some(e),
            Err(e) => last_err = Some(e.into()),
        }
    }

    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("all TCP connect attempts failed for {host}:{port}")))
}

async fn connect_http_proxy(
    proxy_url: &Url,
    target_host: &str,
    target_port: u16,
    outer_tls: Option<&SharedTlsContext>,
    per_addr_timeout: Duration,
) -> anyhow::Result<TunnelStream> {
    let proxy_host = proxy_url
        .host_str()
        .ok_or_else(|| anyhow::anyhow!("proxy URL missing host"))?
        .trim_start_matches('[')
        .trim_end_matches(']');
    let proxy_port = proxy_url.port_or_known_default().unwrap_or(80);
    let tcp = connect_tcp_happy_eyeballs(proxy_host, proxy_port, per_addr_timeout)
        .await
        .context("connect to HTTP proxy failed")?;

    let authority = if target_host.contains(':') {
        format!("[{target_host}]:{target_port}")
    } else {
        format!("{target_host}:{target_port}")
    };
    let mut req = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n");
    if !proxy_url.username().is_empty() || proxy_url.password().is_some() {
        let user = percent_decode_basic(proxy_url.username());
        let pass = percent_decode_basic(proxy_url.password().unwrap_or(""));
        let creds = base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pass}"));
        req.push_str(&format!("Proxy-Authorization: Basic {creds}\r\n"));
    }
    req.push_str("\r\n");

    if let Some(tls_ctx) = outer_tls {
        let server_name = ServerName::try_from(proxy_host.to_string())
            .map_err(|_| anyhow::anyhow!("invalid HTTPS proxy server name"))?;
        let mut tls = tls_ctx
            .ws_connector()
            .connect(server_name, tcp)
            .await
            .context("HTTPS proxy outer TLS handshake failed")?;
        let leftover = perform_http_connect(&mut tls, req.as_bytes()).await?;
        Ok(TunnelStream::PrefixedProxyTls(Box::new(
            PrefixedStream::new(leftover, tls),
        )))
    } else {
        let mut tcp = tcp;
        let leftover = perform_http_connect(&mut tcp, req.as_bytes()).await?;
        if leftover.is_empty() {
            Ok(TunnelStream::Tcp(tcp))
        } else {
            Ok(TunnelStream::PrefixedTcp(PrefixedStream::new(leftover, tcp)))
        }
    }
}

async fn perform_http_connect<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    req_bytes: &[u8],
) -> anyhow::Result<Bytes> {
    stream
        .write_all(req_bytes)
        .await
        .context("failed to write HTTP CONNECT request")?;
    stream.flush().await.context("failed to flush HTTP CONNECT")?;

    let mut buf = Vec::with_capacity(512);
    let mut tmp = [0u8; 1024];
    let hdr_end = loop {
        let n = stream
            .read(&mut tmp)
            .await
            .context("failed reading HTTP CONNECT response")?;
        if n == 0 {
            bail!("HTTP proxy closed connection before completing CONNECT response");
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = find_header_end(&buf) {
            break pos;
        }
        if buf.len() > MAX_CONNECT_RESPONSE_BYTES {
            bail!("HTTP CONNECT response header exceeded {MAX_CONNECT_RESPONSE_BYTES} bytes");
        }
    };

    // Use lossy UTF-8 decoding so non-UTF-8 proxy Reason-Phrases do not break valid 200 CONNECT tunnels
    let header_text = String::from_utf8_lossy(&buf[..hdr_end]);
    let status_line = header_text
        .lines()
        .next()
        .ok_or_else(|| anyhow::anyhow!("empty HTTP CONNECT response"))?;
    let mut parts = status_line.split_whitespace();
    let http_ver = parts.next().unwrap_or("");
    let status_code = parts.next().unwrap_or("");
    if !http_ver.starts_with("HTTP/1.") || status_code != "200" {
        bail!("HTTP CONNECT rejected by proxy: status={status_code}");
    }

    let leftover = Bytes::copy_from_slice(&buf[hdr_end..]);
    Ok(leftover)
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|idx| idx + 4)
}

async fn connect_socks5_proxy(
    proxy_url: &Url,
    target_host: &str,
    target_port: u16,
    per_addr_timeout: Duration,
) -> anyhow::Result<TunnelStream> {
    let proxy_host = proxy_url
        .host_str()
        .ok_or_else(|| anyhow::anyhow!("SOCKS5 proxy URL missing host"))?
        .trim_start_matches('[')
        .trim_end_matches(']');
    let proxy_port = proxy_url.port_or_known_default().unwrap_or(1080);

    let mut tcp = connect_tcp_happy_eyeballs(proxy_host, proxy_port, per_addr_timeout)
        .await
        .context("connect to SOCKS5 proxy failed")?;

    let has_auth = !proxy_url.username().is_empty() || proxy_url.password().is_some();
    if has_auth {
        tcp.write_all(&[0x05, 0x02, 0x00, 0x02]).await?;
    } else {
        tcp.write_all(&[0x05, 0x01, 0x00]).await?;
    }

    let mut method_resp = [0u8; 2];
    tcp.read_exact(&mut method_resp).await?;
    if method_resp[0] != 0x05 {
        bail!("invalid SOCKS5 greeting version: {}", method_resp[0]);
    }
    match method_resp[1] {
        0x00 => {}
        0x02 if has_auth => {
            let user = percent_decode_basic(proxy_url.username());
            let pass = percent_decode_basic(proxy_url.password().unwrap_or(""));
            if user.len() > 255 || pass.len() > 255 {
                bail!("SOCKS5 username/password exceeds 255 bytes");
            }
            let mut auth_msg = Vec::with_capacity(3 + user.len() + pass.len());
            auth_msg.push(0x01);
            auth_msg.push(user.len() as u8);
            auth_msg.extend_from_slice(user.as_bytes());
            auth_msg.push(pass.len() as u8);
            auth_msg.extend_from_slice(pass.as_bytes());
            tcp.write_all(&auth_msg).await?;
            let mut auth_resp = [0u8; 2];
            tcp.read_exact(&mut auth_resp).await?;
            if auth_resp[1] != 0x00 {
                bail!("SOCKS5 username/password authentication failed");
            }
        }
        other => bail!("SOCKS5 proxy rejected authentication methods (code={other})"),
    }

    let mut req = Vec::with_capacity(7 + target_host.len());
    req.extend_from_slice(&[0x05, 0x01, 0x00]); // VER=5, CMD=CONNECT, RSV=0
    if let Ok(ip) = target_host.parse::<std::net::IpAddr>() {
        match ip {
            std::net::IpAddr::V4(v4) => {
                req.push(0x01);
                req.extend_from_slice(&v4.octets());
            }
            std::net::IpAddr::V6(v6) => {
                req.push(0x04);
                req.extend_from_slice(&v6.octets());
            }
        }
    } else {
        if target_host.len() > 255 {
            bail!("SOCKS5 target domain exceeds 255 bytes");
        }
        req.push(0x03); // ATYP=DOMAINNAME (SOCKS5h remote DNS)
        req.push(target_host.len() as u8);
        req.extend_from_slice(target_host.as_bytes());
    }
    req.extend_from_slice(&target_port.to_be_bytes());
    tcp.write_all(&req).await?;

    let mut reply_hdr = [0u8; 4];
    tcp.read_exact(&mut reply_hdr).await?;
    if reply_hdr[0] != 0x05 || reply_hdr[1] != 0x00 {
        bail!("SOCKS5 CONNECT failed with reply code {}", reply_hdr[1]);
    }
    match reply_hdr[3] {
        0x01 => {
            let mut skip = [0u8; 6];
            tcp.read_exact(&mut skip).await?;
        }
        0x04 => {
            let mut skip = [0u8; 18];
            tcp.read_exact(&mut skip).await?;
        }
        0x03 => {
            let mut dlen = [0u8; 1];
            tcp.read_exact(&mut dlen).await?;
            let mut skip = vec![0u8; dlen[0] as usize + 2];
            tcp.read_exact(&mut skip).await?;
        }
        other => bail!("invalid SOCKS5 reply ATYP={other}"),
    }

    Ok(TunnelStream::Tcp(tcp))
}

fn percent_decode_basic(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(val) = u8::from_str_radix(
                std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or(""),
                16,
            )
        {
            out.push(val);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Key for single-slot pre-warmed WS transport tunnel (pure TCP + Proxy + TLS ALPN=http/1.1,
/// zero application HTTP bytes sent, zero server `ws_ingress_lease` consumed).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct WsTransportKey {
    pub upstream: String,
    pub route_id: String,
}

struct PrewarmedSlot {
    stream: WsStream,
    created_at: Instant,
}

struct PoolInner {
    generation: u64,
    slots: HashMap<WsTransportKey, PrewarmedSlot>,
    last_attempt: HashMap<WsTransportKey, Instant>,
    inflight: HashMap<WsTransportKey, bool>,
}

/// Single-slot per-route pre-warmed TLS 1.3 (`ALPN=http/1.1`) transport pool for WebSocket cold-start acceleration.
pub struct WsTransportPool {
    inner: Mutex<PoolInner>,
    ttl: Duration,
    debounce: Duration,
}

impl Default for WsTransportPool {
    fn default() -> Self {
        Self::new(WS_PREWARM_TTL, WS_PREWARM_DEBOUNCE)
    }
}

impl WsTransportPool {
    pub fn new(ttl: Duration, debounce: Duration) -> Self {
        Self {
            inner: Mutex::new(PoolInner {
                generation: 0,
                slots: HashMap::new(),
                last_attempt: HashMap::new(),
                inflight: HashMap::new(),
            }),
            ttl,
            debounce,
        }
    }

    pub fn take_fresh(&self, key: &WsTransportKey) -> Option<WsStream> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let slot = guard.slots.remove(key)?;
        if slot.created_at.elapsed() <= self.ttl {
            // Clear debounce after a real hot-slot consumption so Replenish-on-Take can immediately
            // refill one fresh standby tunnel (failures still respect WS_PREWARM_DEBOUNCE).
            guard.last_attempt.remove(key);
            Some(slot.stream)
        } else {
            let mut expired = slot.stream;
            tokio::spawn(async move {
                let _ = expired.shutdown().await;
            });
            None
        }
    }

    pub fn active_slot_count(&self) -> usize {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.slots.len()
    }

    /// Asynchronously pre-warm a single clean TCP+Proxy+TLS(`http/1.1`) stream for `(upstream, route_id)`.
    /// No-ops if a fresh slot already exists, a dial is in flight, or debounce window has not elapsed.
    pub fn maybe_spawn_prewarm(
        self: &Arc<Self>,
        upstream: String,
        route_id: String,
        proxy_url: Option<String>,
        tls_ctx: SharedTlsContext,
    ) {
        let key = WsTransportKey {
            upstream: upstream.clone(),
            route_id,
        };
        let now = Instant::now();
        let gen_at_start = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = guard.slots.get(&key)
                && existing.created_at.elapsed() < self.ttl
            {
                return;
            }
            if guard.inflight.get(&key).copied().unwrap_or(false) {
                return;
            }
            if let Some(last) = guard.last_attempt.get(&key)
                && now.saturating_duration_since(*last) < self.debounce
            {
                return;
            }
            guard.last_attempt.insert(key.clone(), now);
            guard.inflight.insert(key.clone(), true);
            guard.generation
        };

        let pool = Arc::clone(self);
        tokio::spawn(async move {
            let dialed =
                dial_ws_transport(&upstream, proxy_url.as_deref(), &tls_ctx, WS_TUNNEL_CONNECT_TIMEOUT)
                    .await;
            let mut evicted: Vec<WsStream> = Vec::new();
            {
                let mut guard = pool.inner.lock().unwrap_or_else(|e| e.into_inner());
                guard.inflight.remove(&key);
                if let Ok(stream) = dialed {
                    if guard.generation != gen_at_start {
                        // Pool was invalidated (route switch or sleep/wake) while dial was in flight -> discard!
                        evicted.push(stream);
                    } else {
                        while guard.slots.len() >= WS_PREWARM_MAX_SLOTS
                            && !guard.slots.contains_key(&key)
                        {
                            if let Some(oldest_k) = guard
                                .slots
                                .iter()
                                .min_by_key(|(_, v)| v.created_at)
                                .map(|(k, _)| k.clone())
                                && let Some(old) = guard.slots.remove(&oldest_k)
                            {
                                evicted.push(old.stream);
                            } else {
                                break;
                            }
                        }
                        if let Some(prev) = guard.slots.insert(
                            key,
                            PrewarmedSlot {
                                stream,
                                created_at: Instant::now(),
                            },
                        ) {
                            evicted.push(prev.stream);
                        }
                    }
                }
            }
            for mut s in evicted {
                let _ = s.shutdown().await;
            }
        });
    }

    /// Actively sweep and gracefully `shutdown()` expired slots (invoked on 5s maintenance tick).
    pub async fn sweep_expired(&self) -> usize {
        let expired: Vec<WsStream> = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let mut to_remove = Vec::new();
            for (k, v) in &guard.slots {
                if v.created_at.elapsed() > self.ttl {
                    to_remove.push(k.clone());
                }
            }
            let mut streams = Vec::with_capacity(to_remove.len());
            for k in to_remove {
                if let Some(slot) = guard.slots.remove(&k) {
                    streams.push(slot.stream);
                }
            }
            streams
        };
        let count = expired.len();
        for mut s in expired {
            let _ = s.shutdown().await;
        }
        count
    }

    /// Immediately clear and `shutdown()` all pre-warmed slots (on route switch or sleep/wake).
    /// Bumps generation fence and resets debounce so in-flight dials from the prior epoch are discarded.
    pub async fn clear_all(&self) {
        let streams: Vec<WsStream> = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.generation = guard.generation.wrapping_add(1);
            guard.last_attempt.clear();
            guard.slots.drain().map(|(_, v)| v.stream).collect()
        };
        for mut s in streams {
            let _ = s.shutdown().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn test_http_connect_preserves_preread_leftover_bytes() {
        let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = proxy_listener.local_addr().unwrap();

        let srv = tokio::spawn(async move {
            let (mut sock, _) = proxy_listener.accept().await.unwrap();
            let mut req_buf = [0u8; 512];
            let n = sock.read(&mut req_buf).await.unwrap();
            let req = std::str::from_utf8(&req_buf[..n]).unwrap();
            assert!(req.starts_with("CONNECT target.example:443 HTTP/1.1\r\n"));
            // Coalesce CONNECT 200 header + early payload bytes in ONE TCP write!
            sock.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\nEARLY_TLS_HELLO")
                .await
                .unwrap();
            let mut echo = [0u8; 4];
            sock.read_exact(&mut echo).await.unwrap();
            assert_eq!(&echo, b"PING");
            sock.write_all(b"PONG").await.unwrap();
        });

        let proxy_url = Url::parse(&format!("http://{proxy_addr}")).unwrap();
        let mut tunnel = connect_http_proxy(&proxy_url, "target.example", 443, None, PER_ADDR_TCP_TIMEOUT)
            .await
            .unwrap();
        let mut first = [0u8; 15];
        tunnel.read_exact(&mut first).await.unwrap();
        assert_eq!(&first, b"EARLY_TLS_HELLO");
        tunnel.write_all(b"PING").await.unwrap();
        let mut pong = [0u8; 4];
        tunnel.read_exact(&mut pong).await.unwrap();
        assert_eq!(&pong, b"PONG");
        srv.await.unwrap();
    }

    #[tokio::test]
    async fn test_socks5h_domain_tunnel_and_auth() {
        let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = proxy_listener.local_addr().unwrap();

        let srv = tokio::spawn(async move {
            let (mut sock, _) = proxy_listener.accept().await.unwrap();
            let mut greet = [0u8; 4];
            sock.read_exact(&mut greet).await.unwrap();
            assert_eq!(greet, [0x05, 0x02, 0x00, 0x02]);
            sock.write_all(&[0x05, 0x02]).await.unwrap();

            // RFC 1929 username/password auth
            let mut auth_hdr = [0u8; 2];
            sock.read_exact(&mut auth_hdr).await.unwrap();
            let mut u = vec![0u8; auth_hdr[1] as usize];
            sock.read_exact(&mut u).await.unwrap();
            let mut plen = [0u8; 1];
            sock.read_exact(&mut plen).await.unwrap();
            let mut p = vec![0u8; plen[0] as usize];
            sock.read_exact(&mut p).await.unwrap();
            assert_eq!(u, b"bob");
            assert_eq!(p, b"pw!");
            sock.write_all(&[0x01, 0x00]).await.unwrap();

            // CONNECT with ATYP=0x03 domain name
            let mut hdr = [0u8; 5];
            sock.read_exact(&mut hdr).await.unwrap();
            assert_eq!(&hdr[..4], &[0x05, 0x01, 0x00, 0x03]);
            let mut dom = vec![0u8; hdr[4] as usize];
            sock.read_exact(&mut dom).await.unwrap();
            assert_eq!(dom, b"api.example.com");
            let mut port = [0u8; 2];
            sock.read_exact(&mut port).await.unwrap();
            assert_eq!(u16::from_be_bytes(port), 443);

            sock.write_all(&[0x05, 0x00, 0x00, 0x01, 127, 0, 0, 1, 0x10, 0x00])
                .await
                .unwrap();
            sock.write_all(b"OK_TUNNEL").await.unwrap();
        });

        let proxy_url = Url::parse(&format!("socks5h://bob:pw%21@{proxy_addr}")).unwrap();
        let mut tunnel = connect_socks5_proxy(&proxy_url, "api.example.com", 443, PER_ADDR_TCP_TIMEOUT)
            .await
            .unwrap();
        let mut out = [0u8; 9];
        tunnel.read_exact(&mut out).await.unwrap();
        assert_eq!(&out, b"OK_TUNNEL");
        srv.await.unwrap();
    }

    #[tokio::test]
    async fn test_ws_transport_pool_prewarm_take_and_sweep_expired() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let _accept = tokio::spawn(async move {
            loop {
                if let Ok((_s, _)) = listener.accept().await {
                    tokio::time::sleep(Duration::from_secs(10)).await;
                }
            }
        });

        let pool = Arc::new(WsTransportPool::new(
            Duration::from_millis(80),
            Duration::from_millis(10),
        ));
        let tls = SharedTlsContext::load_native().unwrap();
        let upstream = format!("http://{addr}");
        pool.maybe_spawn_prewarm(upstream.clone(), "r1".into(), None, tls.clone());

        // Poll deterministically up to 1s for slot population
        let deadline = Instant::now() + Duration::from_secs(1);
        while pool.active_slot_count() == 0 && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(pool.active_slot_count(), 1);

        let key = WsTransportKey {
            upstream: upstream.clone(),
            route_id: "r1".into(),
        };
        assert!(pool.take_fresh(&key).is_some());
        assert_eq!(pool.active_slot_count(), 0);

        // Prewarm again and let TTL expire -> active sweep must reclaim it
        tokio::time::sleep(Duration::from_millis(15)).await;
        pool.maybe_spawn_prewarm(upstream, "r1".into(), None, tls);
        let deadline2 = Instant::now() + Duration::from_secs(1);
        while pool.active_slot_count() == 0 && Instant::now() < deadline2 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(pool.active_slot_count(), 1);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(pool.sweep_expired().await, 1);
        assert_eq!(pool.active_slot_count(), 0);
    }
}
