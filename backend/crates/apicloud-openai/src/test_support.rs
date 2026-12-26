use apicloud_core::domain::{
    AccountAuthType, AccountSnapshot, CodexModelsManifestConfig, GroupSnapshot, ModelAllowlist,
    ProxySnapshot,
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use rust_decimal::Decimal;
use std::collections::HashMap;
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// Zero-dependency deterministic PRNG (SplitMix64) for SQLite-style fuzzing and chunk splitting.
#[derive(Debug, Clone)]
pub struct DetRng {
    state: u64,
}

impl DetRng {
    pub fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    pub fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    pub fn next_usize(&mut self, bound: usize) -> usize {
        if bound == 0 {
            return 0;
        }
        (self.next_u64() as usize) % bound
    }

    pub fn range(&mut self, lo: usize, hi_inclusive: usize) -> usize {
        if hi_inclusive <= lo {
            return lo;
        }
        lo + self.next_usize(hi_inclusive - lo + 1)
    }

    pub fn next_bool(&mut self) -> bool {
        (self.next_u64() & 1) == 1
    }

    pub fn random_bytes(&mut self, len: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(len);
        for _ in 0..len {
            out.push((self.next_u64() & 0xff) as u8);
        }
        out
    }

    pub fn split_chunks<'a>(&mut self, data: &'a [u8], max_chunk: usize) -> Vec<&'a [u8]> {
        let mut out = Vec::new();
        let mut pos = 0usize;
        while pos < data.len() {
            let n = self.range(1, max_chunk.max(1)).min(data.len() - pos);
            out.push(&data[pos..pos + n]);
            pos += n;
        }
        out
    }
}

/// Pure-Rust zero-dependency RFC 3174 SHA-1 implementation for RFC 6455 WebSocket handshake accept keys.
pub fn sha1_digest(input: &[u8]) -> [u8; 20] {
    let mut h0: u32 = 0x6745_2301;
    let mut h1: u32 = 0xefcd_ab89;
    let mut h2: u32 = 0x98ba_dcfe;
    let mut h3: u32 = 0x1032_5476;
    let mut h4: u32 = 0xc3d2_e1f0;

    let bit_len = (input.len() as u64) * 8;
    let mut msg = input.to_vec();
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for block in msg.as_chunks::<64>().0 {
        let mut w = [0u32; 80];
        for (i, c) in block.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*c);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h0, h1, h2, h3, h4);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5a82_7999u32),
                20..=39 => (b ^ c ^ d, 0x6ed9_eba1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8f1b_bcdc_u32),
                _ => (b ^ c ^ d, 0xca62_c1d6u32),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }

    let mut out = [0u8; 20];
    for (i, h) in [h0, h1, h2, h3, h4].iter().enumerate() {
        out[i * 4..(i + 1) * 4].copy_from_slice(&h.to_be_bytes());
    }
    out
}

pub fn ws_accept_key(sec_websocket_key: &str) -> String {
    let mut combined = String::with_capacity(sec_websocket_key.len() + 36);
    combined.push_str(sec_websocket_key.trim());
    combined.push_str("258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
    STANDARD.encode(sha1_digest(combined.as_bytes()))
}

#[derive(Debug, Clone)]
pub struct CapturedHttpRequest {
    #[allow(dead_code)]
    pub method: String,
    pub path: String,
    pub headers: HashMap<String, String>,
    pub body: Vec<u8>,
}

pub enum MockHttpAction {
    /// Normal HTTP/1.1 response with Content-Length.
    Respond {
        status: u16,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    },
    /// Write raw bytes directly to TCP socket and immediately close (for malformed/truncated streams).
    RawAndClose(Vec<u8>),
    /// Immediately drop TCP connection without writing anything.
    DropConnection,
    /// Accept connection and hold open without replying until cancelled (for timeout tests).
    HangForever,
    /// Write response headers + first partial chunk, then hold open forever (for body-read timeout tests).
    HeadersThenHang {
        status: u16,
        headers: Vec<(String, String)>,
        declared_content_length: usize,
        initial_chunk: Vec<u8>,
    },
}

async fn read_http_request(stream: &mut TcpStream) -> Option<CapturedHttpRequest> {
    let mut buf = Vec::with_capacity(2048);
    let mut tmp = [0u8; 2048];
    let header_end = loop {
        let n = stream.read(&mut tmp).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        if buf.len() > 256 * 1024 {
            return None;
        }
    };
    let head_str = String::from_utf8_lossy(&buf[..header_end]);
    let mut lines = head_str.split("\r\n");
    let req_line = lines.next()?;
    let mut parts = req_line.split_whitespace();
    let method = parts.next()?.to_string();
    let path = parts.next()?.to_string();
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    let content_len = headers
        .get("content-length")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = buf[header_end + 4..].to_vec();
    while body.len() < content_len {
        let n = stream.read(&mut tmp).await.ok()?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&tmp[..n]);
    }
    body.truncate(content_len);
    Some(CapturedHttpRequest {
        method,
        path,
        headers,
        body,
    })
}

pub struct MockServerHandle {
    pub addr: SocketAddr,
    task: tokio::task::JoinHandle<()>,
}

impl MockServerHandle {
    pub fn http_url(&self, path: &str) -> String {
        format!("http://{}{}", self.addr, path)
    }

    pub fn ws_url(&self, path: &str) -> String {
        format!("ws://{}{}", self.addr, path)
    }
}

impl Drop for MockServerHandle {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub async fn spawn_mock_http_server<F>(handler: F) -> MockServerHandle
where
    F: Fn(CapturedHttpRequest) -> MockHttpAction + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mock http");
    let addr = listener.local_addr().expect("mock http local_addr");
    let handler = Arc::new(handler);
    let task = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let h = handler.clone();
            tokio::spawn(async move {
                let Some(req) = read_http_request(&mut stream).await else {
                    return;
                };
                match h(req) {
                    MockHttpAction::Respond {
                        status,
                        headers,
                        body,
                    } => {
                        let mut resp = format!(
                            "HTTP/1.1 {status} OK\r\nContent-Length: {}\r\nConnection: close\r\n",
                            body.len()
                        );
                        for (k, v) in headers {
                            resp.push_str(&format!("{k}: {v}\r\n"));
                        }
                        resp.push_str("\r\n");
                        let _ = stream.write_all(resp.as_bytes()).await;
                        let _ = stream.write_all(&body).await;
                        let _ = stream.shutdown().await;
                    }
                    MockHttpAction::RawAndClose(raw) => {
                        let _ = stream.write_all(&raw).await;
                        let _ = stream.shutdown().await;
                    }
                    MockHttpAction::DropConnection => {
                        drop(stream);
                    }
                    MockHttpAction::HangForever => {
                        std::future::pending::<()>().await;
                    }
                    MockHttpAction::HeadersThenHang {
                        status,
                        headers,
                        declared_content_length,
                        initial_chunk,
                    } => {
                        let mut resp = format!(
                            "HTTP/1.1 {status} OK\r\nContent-Length: {declared_content_length}\r\n"
                        );
                        for (k, v) in headers {
                            resp.push_str(&format!("{k}: {v}\r\n"));
                        }
                        resp.push_str("\r\n");
                        let _ = stream.write_all(resp.as_bytes()).await;
                        if !initial_chunk.is_empty() {
                            let _ = stream.write_all(&initial_chunk).await;
                        }
                        let _ = stream.flush().await;
                        std::future::pending::<()>().await;
                    }
                }
            });
        }
    });
    MockServerHandle { addr, task }
}

/// Minimal RFC 6455 server-side frame representation for deterministic Mock WebSocket tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawWsFrame {
    pub fin: bool,
    pub opcode: u8,
    pub payload: Vec<u8>,
}

impl RawWsFrame {
    pub fn text(s: &str) -> Self {
        Self {
            fin: true,
            opcode: 0x1,
            payload: s.as_bytes().to_vec(),
        }
    }

    pub fn binary(b: Vec<u8>) -> Self {
        Self {
            fin: true,
            opcode: 0x2,
            payload: b,
        }
    }

    pub fn close(code: u16, reason: &str) -> Self {
        let mut p = Vec::with_capacity(2 + reason.len());
        p.extend_from_slice(&code.to_be_bytes());
        p.extend_from_slice(reason.as_bytes());
        Self {
            fin: true,
            opcode: 0x8,
            payload: p,
        }
    }

    pub fn ping(b: Vec<u8>) -> Self {
        Self {
            fin: true,
            opcode: 0x9,
            payload: b,
        }
    }

    pub fn pong(b: Vec<u8>) -> Self {
        Self {
            fin: true,
            opcode: 0xA,
            payload: b,
        }
    }

    /// Encode server-to-client unmasked RFC 6455 frame.
    pub fn encode_server(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.payload.len() + 10);
        let b0 = (if self.fin { 0x80 } else { 0 }) | (self.opcode & 0x0f);
        out.push(b0);
        let len = self.payload.len();
        if len < 126 {
            out.push(len as u8);
        } else if len <= 65535 {
            out.push(126);
            out.extend_from_slice(&(len as u16).to_be_bytes());
        } else {
            out.push(127);
            out.extend_from_slice(&(len as u64).to_be_bytes());
        }
        out.extend_from_slice(&self.payload);
        out
    }
}

/// Read one RFC 6455 frame from client (supports masked and unmasked frames).
pub async fn read_ws_frame(stream: &mut TcpStream) -> Option<RawWsFrame> {
    let mut hdr = [0u8; 2];
    stream.read_exact(&mut hdr).await.ok()?;
    let fin = (hdr[0] & 0x80) != 0;
    let opcode = hdr[0] & 0x0f;
    let masked = (hdr[1] & 0x80) != 0;
    let len_code = hdr[1] & 0x7f;
    let payload_len: usize = if len_code < 126 {
        len_code as usize
    } else if len_code == 126 {
        let mut b = [0u8; 2];
        stream.read_exact(&mut b).await.ok()?;
        u16::from_be_bytes(b) as usize
    } else {
        let mut b = [0u8; 8];
        stream.read_exact(&mut b).await.ok()?;
        u64::from_be_bytes(b) as usize
    };
    let mask_key = if masked {
        let mut m = [0u8; 4];
        stream.read_exact(&mut m).await.ok()?;
        Some(m)
    } else {
        None
    };
    let mut payload = vec![0u8; payload_len];
    if payload_len > 0 {
        stream.read_exact(&mut payload).await.ok()?;
    }
    if let Some(m) = mask_key {
        for (i, b) in payload.iter_mut().enumerate() {
            *b ^= m[i % 4];
        }
    }
    Some(RawWsFrame {
        fin,
        opcode,
        payload,
    })
}

pub async fn write_ws_frame(stream: &mut TcpStream, frame: &RawWsFrame) -> std::io::Result<()> {
    stream.write_all(&frame.encode_server()).await?;
    stream.flush().await
}

pub type MockWsSessionFn =
    Box<dyn FnOnce(TcpStream, CapturedHttpRequest) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send>;

pub enum MockWsHandshakeAction {
    /// Complete RFC 6455 101 Switching Protocols and invoke custom frame session handler.
    Accept(MockWsSessionFn),
    /// Reject handshake with custom HTTP status, headers, and body.
    RejectHttp {
        status: u16,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    },
    /// Send a malformed 101 response (bad Sec-WebSocket-Accept) to exercise upgrade-failure error branch.
    BadAcceptKey,
    /// Accept TCP and never send handshake response (for dial timeout tests).
    HangHandshake,
    /// Immediately drop TCP connection during handshake.
    DropImmediately,
}

pub async fn spawn_mock_ws_server<F>(handler: F) -> MockServerHandle
where
    F: Fn(CapturedHttpRequest) -> MockWsHandshakeAction + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mock ws");
    let addr = listener.local_addr().expect("mock ws local_addr");
    let handler = Arc::new(handler);
    let task = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let h = handler.clone();
            tokio::spawn(async move {
                let Some(req) = read_http_request(&mut stream).await else {
                    return;
                };
                let ws_key = req
                    .headers
                    .get("sec-websocket-key")
                    .cloned()
                    .unwrap_or_default();
                match h(req.clone()) {
                    MockWsHandshakeAction::Accept(session_fn) => {
                        let accept = ws_accept_key(&ws_key);
                        let resp = format!(
                            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
                        );
                        if stream.write_all(resp.as_bytes()).await.is_ok()
                            && stream.flush().await.is_ok()
                        {
                            session_fn(stream, req).await;
                        }
                    }
                    MockWsHandshakeAction::RejectHttp {
                        status,
                        headers,
                        body,
                    } => {
                        let mut resp = format!(
                            "HTTP/1.1 {status} Rejected\r\nContent-Length: {}\r\nConnection: close\r\n",
                            body.len()
                        );
                        for (k, v) in headers {
                            resp.push_str(&format!("{k}: {v}\r\n"));
                        }
                        resp.push_str("\r\n");
                        let _ = stream.write_all(resp.as_bytes()).await;
                        let _ = stream.write_all(&body).await;
                        let _ = stream.shutdown().await;
                    }
                    MockWsHandshakeAction::BadAcceptKey => {
                        let resp = "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: INVALID_ACCEPT_KEY==\r\n\r\n";
                        let _ = stream.write_all(resp.as_bytes()).await;
                        let _ = stream.shutdown().await;
                    }
                    MockWsHandshakeAction::HangHandshake => {
                        std::future::pending::<()>().await;
                    }
                    MockWsHandshakeAction::DropImmediately => {
                        drop(stream);
                    }
                }
            });
        }
    });
    MockServerHandle { addr, task }
}

pub fn mk_test_group(id: i64) -> GroupSnapshot {
    GroupSnapshot {
        id,
        name: format!("group-{id}"),
        status: "active".into(),
        rate_multiplier: Decimal::ONE,
        peak_rate_enabled: false,
        peak_start: None,
        peak_end: None,
        peak_rate_multiplier: Decimal::ONE,
        rpm_limit: None,
        long_context_pricing_enabled: true,
        model_allowlist: ModelAllowlist::default(),
        codex_models_manifest_config: CodexModelsManifestConfig::default(),
        model_pricing_overrides: serde_json::json!({}),
        allow_image_generation: false,
        image_price_1k: Decimal::ZERO,
        image_price_2k: Decimal::ZERO,
        image_price_4k: Decimal::ZERO,
        allow_alpha_search: false,
        web_search_price_per_call: Decimal::ZERO,
        allow_messages_dispatch: false,
        messages_dispatch_model_config: serde_json::json!({}),
        force_openai_fast: false,
        force_openai_ultrafast: false,
        free_openai_fast: false,
        max_reasoning_effort: None,
        max_reasoning_effort_over_limit: "downgrade".into(),
        reasoning_effort_mappings: serde_json::json!({}),
        require_oauth_only: false,
        policy_rev: 1,
    }
}

pub fn mk_test_account(
    id: i64,
    auth_type: AccountAuthType,
    credentials: serde_json::Value,
    extra: serde_json::Value,
) -> AccountSnapshot {
    AccountSnapshot {
        id,
        name: format!("acc-{id}"),
        auth_type,
        status: "active".into(),
        error_message: None,
        credentials,
        extra,
        proxy_id: None,
        priority: 1,
        concurrency: 5,
        load_factor: Decimal::ONE,
        rate_multiplier: Decimal::ONE,
        schedulable: true,
        expires_at: None,
        auto_pause_on_expired: true,
        rate_limit_reset_at: None,
        overload_until: None,
        temp_unschedulable_until: None,
        temp_unschedulable_reason: None,
        parent_account_id: None,
        quota_dimension: "global".into(),
        group_ids: vec![1],
        credential_error: None,
    }
}

/// Minimal zero-dependency `tracing::Subscriber` that reports `enabled() == true`
/// so `warn!`/`debug!` formatting paths execute during unit tests without pulling tracing-subscriber.
pub struct EnabledTracingSubscriber;

impl tracing::Subscriber for EnabledTracingSubscriber {
    fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

    fn event(&self, _event: &tracing::Event<'_>) {}

    fn enter(&self, _span: &tracing::span::Id) {}

    fn exit(&self, _span: &tracing::span::Id) {}
}

pub fn mk_test_proxy(
    id: i64,
    protocol: &str,
    host: &str,
    port: i32,
    username: Option<&str>,
    password_plain: Option<&str>,
) -> ProxySnapshot {
    ProxySnapshot {
        id,
        name: format!("proxy-{id}"),
        protocol: protocol.into(),
        host: host.into(),
        port,
        username: username.map(ToString::to_string),
        password_plain: password_plain.map(ToString::to_string),
        status: "active".into(),
        fallback_mode: "none".into(),
        backup_proxy_id: None,
    }
}
