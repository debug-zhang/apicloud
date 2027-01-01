use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use hmac::{Hmac, KeyInit, Mac};
use http::{HeaderMap, HeaderValue, header};
use moka::sync::Cache;
use rand::Rng;
use sha2::Sha256;

type HmacSha256 = Hmac<Sha256>;

pub const MODELS_CACHE_MAX_ENTRIES: u64 = 32;
pub const MODELS_CACHE_MAX_BYTES: u64 = 8 * 1024 * 1024;
pub const MAX_403_INSPECT_BYTES: usize = 8 * 1024;

/// Exact 8 real permission/status revocation `403` error codes emitted by
/// `backend/crates/apicloud-server/src/auth.rs:484-542`.
/// Explicitly excludes client-gate codes (`CLIENT_NOT_ALLOWED`, `CODEX_CLI_ONLY`) and
/// feature-toggle codes (`ALPHA_SEARCH_DISABLED`, `IMAGE_GENERATION_DISABLED`).
pub const REVOCATION_403_CODES: &[&str] = &[
    "USER_INACTIVE",
    "IP_BLOCKED",
    "IP_NOT_ALLOWED",
    "API_KEY_INACTIVE",
    "API_KEY_EXPIRED",
    "GROUP_DISABLED",
    "TEAM_INACTIVE",
    "GROUP_NOT_PERMITTED",
];

pub fn is_cacheable_models_path(path: &str) -> bool {
    matches!(path, "/v1/models" | "/models" | "/backend-api/codex/models")
}

pub fn is_revocation_403_code(code: &str) -> bool {
    REVOCATION_403_CODES.contains(&code)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CredentialExtraction {
    Valid(String),
    Missing,
    Conflicting,
}

/// Strictly extract API key credential for `/models` cache read/write, mirroring
/// `backend/crates/apicloud-server/src/auth.rs:431-449`:
/// - Does NOT trim leading whitespace on `Authorization` and ONLY accepts exact `"Bearer "` or
///   `"bearer "` prefixes (never `"BEARER "` or malformed headers that the server would reject with 401).
/// - Any non-Bearer `Authorization` alongside `x-api-key`, or multiple conflicting headers,
///   returns `Conflicting` (forcing conservative cache bypass).
pub fn extract_credential(headers: &HeaderMap) -> CredentialExtraction {
    let mut bearer_vals: Vec<String> = Vec::new();
    for val in headers.get_all(header::AUTHORIZATION) {
        let Ok(s) = val.to_str() else {
            return CredentialExtraction::Conflicting;
        };
        if let Some(rest) = s.strip_prefix("Bearer ").or_else(|| s.strip_prefix("bearer ")) {
            let tok = rest.trim();
            if tok.is_empty() {
                return CredentialExtraction::Conflicting;
            }
            if !bearer_vals.iter().any(|x| x == tok) {
                bearer_vals.push(tok.to_string());
            }
        } else {
            return CredentialExtraction::Conflicting;
        }
    }
    if bearer_vals.len() > 1 {
        return CredentialExtraction::Conflicting;
    }

    let mut xkey_vals: Vec<String> = Vec::new();
    for val in headers.get_all("x-api-key") {
        let Ok(s) = val.to_str() else {
            return CredentialExtraction::Conflicting;
        };
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return CredentialExtraction::Conflicting;
        }
        if !xkey_vals.iter().any(|x| x == trimmed) {
            xkey_vals.push(trimmed.to_string());
        }
    }
    if xkey_vals.len() > 1 {
        return CredentialExtraction::Conflicting;
    }

    match (bearer_vals.pop(), xkey_vals.pop()) {
        (Some(b), Some(x)) if b != x => CredentialExtraction::Conflicting,
        (Some(b), _) => CredentialExtraction::Valid(b),
        (None, Some(x)) => CredentialExtraction::Valid(x),
        (None, None) => CredentialExtraction::Missing,
    }
}

/// Extract ALL candidate API key tokens from `Authorization` and `x-api-key` headers for
/// cross-endpoint `401`/permission-`403` cache eviction. Even if a request carried a non-Bearer
/// `Authorization: Basic ...` alongside `x-api-key: sk-valid` (which the server falls back to),
/// `sk-valid` will still be evicted cleanly.
pub fn extract_all_eviction_candidates(headers: &HeaderMap) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for val in headers.get_all(header::AUTHORIZATION) {
        if let Ok(s) = val.to_str() {
            let trimmed = s.trim();
            if trimmed
                .as_bytes()
                .get(..7)
                .is_some_and(|p| p.eq_ignore_ascii_case(b"bearer "))
            {
                let tok = trimmed.get(7..).unwrap_or("").trim();
                if !tok.is_empty() && !out.iter().any(|x| x == tok) {
                    out.push(tok.to_string());
                }
            }
        }
    }
    for val in headers.get_all("x-api-key") {
        if let Ok(s) = val.to_str() {
            let tok = s.trim();
            if !tok.is_empty() && !out.iter().any(|x| x == tok) {
                out.push(tok.to_string());
            }
        }
    }
    out
}

/// Mirror `gateway_routes.rs:1594-1645` MITNC / Anthropic bypass check across ALL header instances
/// using lossy UTF-8 decoding so duplicate or obs-text headers can never bypass client gate via cache.
pub fn is_anthropic_or_claude_bypass(headers: &HeaderMap) -> bool {
    if headers.contains_key("anthropic-version") || headers.contains_key("anthropic-beta") {
        return true;
    }
    for val in headers
        .get_all(header::USER_AGENT)
        .iter()
        .chain(headers.get_all("originator").iter())
    {
        let lossy = String::from_utf8_lossy(val.as_bytes()).to_ascii_lowercase();
        if contains_anthropic_or_claude(&lossy) {
            return true;
        }
    }
    false
}

fn contains_anthropic_or_claude(lower: &str) -> bool {
    if lower.contains("anthropic") {
        return true;
    }
    // Word-boundary match for `claude` matching `apicloud-core::client_gate`
    let bytes = lower.as_bytes();
    let needle = b"claude";
    let mut start = 0;
    while let Some(rel) = lower[start..].find("claude") {
        let idx = start + rel;
        let left_ok = idx == 0 || !bytes[idx - 1].is_ascii_alphanumeric();
        let right = idx + needle.len();
        let right_ok = right >= bytes.len() || !bytes[right].is_ascii_alphanumeric();
        if left_ok && right_ok {
            return true;
        }
        start = idx + 1;
    }
    false
}

pub fn canonical_accept_encoding(headers: &HeaderMap) -> String {
    let mut parts: Vec<String> = Vec::new();
    for val in headers.get_all(header::ACCEPT_ENCODING) {
        let s = String::from_utf8_lossy(val.as_bytes()).trim().to_string();
        if !s.is_empty() {
            parts.push(s);
        }
    }
    parts.join(", ")
}

/// Inspect up to `8 KiB` of an upstream `403` response body (decompressing a separate memory copy
/// when `Content-Encoding` is `gzip` or `zstd`) to determine whether `error.code` is one of the 8
/// real permission/status revocation codes in `auth.rs:484-542`.
pub fn inspect_403_body_for_revocation(
    content_encoding: Option<&str>,
    raw_prefix: &[u8],
) -> bool {
    if raw_prefix.is_empty() {
        return false;
    }
    let enc = content_encoding
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    let decoded_buf: Vec<u8>;
    let json_slice: &[u8] = match enc.as_str() {
        "" | "identity" => raw_prefix,
        "gzip" | "x-gzip" => {
            let mut dec = flate2::read::MultiGzDecoder::new(raw_prefix);
            decoded_buf = read_bounded_prefix_tolerating_truncation(&mut dec, MAX_403_INSPECT_BYTES);
            if decoded_buf.is_empty() {
                return false;
            }
            &decoded_buf
        }
        "zstd" => {
            let Ok(mut dec) = zstd::stream::read::Decoder::new(raw_prefix) else {
                return false;
            };
            let _ = dec.window_log_max(20);
            decoded_buf = read_bounded_prefix_tolerating_truncation(&mut dec, MAX_403_INSPECT_BYTES);
            if decoded_buf.is_empty() {
                return false;
            }
            &decoded_buf
        }
        _ => return false,
    };

    if let Ok(val) = serde_json::from_slice::<serde_json::Value>(json_slice) {
        return val
            .get("error")
            .and_then(|e| e.get("code"))
            .and_then(|c| c.as_str())
            .is_some_and(is_revocation_403_code);
    }

    // Fallback when a valid > 8 KiB JSON error body was truncated at MAX_403_INSPECT_BYTES:
    // strictly inspect top-level `"error": { ... "code": "<CODE>" ... }` tracking strings & brace depth.
    extract_truncated_json_error_code(json_slice).is_some_and(is_revocation_403_code)
}

/// Read up to `limit` decompressed bytes from a potentially truncated compressed prefix.
/// When the upstream compressed body exceeded 8 KiB, the tail encounters `UnexpectedEof` or
/// codec truncation error — keep whatever valid decompressed prefix was produced so far.
fn read_bounded_prefix_tolerating_truncation<R: Read>(reader: &mut R, limit: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(limit.min(4096));
    let mut chunk = [0u8; 1024];
    while out.len() < limit {
        let want = (limit - out.len()).min(chunk.len());
        match reader.read(&mut chunk[..want]) {
            Ok(0) => break,
            Ok(n) => out.extend_from_slice(&chunk[..n]),
            Err(_) => break,
        }
    }
    out
}

/// Strict stateful JSON prefix scanner for truncated `> 8 KiB` 403 bodies:
/// - Tracks JSON string literals, backslash escapes, and `{}` / `[]` nesting depth
/// - Matches ONLY top-level key `"error"` whose value is a JSON object `{ ... }`
/// - Matches ONLY direct child key `"code"` (object depth == 1 inside `"error"`) whose value is
///   an UPPER_SNAKE_CASE string `<= 64` bytes (never confused by strings or sibling objects).
fn extract_truncated_json_error_code(slice: &[u8]) -> Option<&str> {
    let mut i = 0;
    skip_json_ws(slice, &mut i);
    if *slice.get(i)? != b'{' {
        return None;
    }
    i += 1;

    // Scan top-level object members
    loop {
        skip_json_ws(slice, &mut i);
        if i >= slice.len() || slice[i] == b'}' {
            return None;
        }
        let key = parse_json_simple_string(slice, &mut i)?;
        skip_json_ws(slice, &mut i);
        if *slice.get(i)? != b':' {
            return None;
        }
        i += 1;
        skip_json_ws(slice, &mut i);
        if key == "error" {
            if *slice.get(i)? != b'{' {
                return None;
            }
            return scan_error_object_for_code(slice, i + 1);
        }
        skip_json_value(slice, &mut i)?;
        skip_json_ws(slice, &mut i);
        match slice.get(i) {
            Some(b',') => i += 1,
            _ => return None,
        }
    }
}

fn scan_error_object_for_code(slice: &[u8], mut i: usize) -> Option<&str> {
    loop {
        skip_json_ws(slice, &mut i);
        if i >= slice.len() || slice[i] == b'}' {
            return None;
        }
        let key = parse_json_simple_string(slice, &mut i)?;
        skip_json_ws(slice, &mut i);
        if *slice.get(i)? != b':' {
            return None;
        }
        i += 1;
        skip_json_ws(slice, &mut i);
        if key == "code" {
            let code = parse_json_simple_string(slice, &mut i)?;
            if !code.is_empty()
                && code.len() <= 64
                && code
                    .bytes()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
            {
                return Some(code);
            }
            return None;
        }
        skip_json_value(slice, &mut i)?;
        skip_json_ws(slice, &mut i);
        match slice.get(i) {
            Some(b',') => i += 1,
            _ => return None,
        }
    }
}

fn skip_json_ws(slice: &[u8], i: &mut usize) {
    while *i < slice.len() && matches!(slice[*i], b' ' | b'\t' | b'\r' | b'\n') {
        *i += 1;
    }
}

fn parse_json_simple_string<'a>(slice: &'a [u8], i: &mut usize) -> Option<&'a str> {
    if *slice.get(*i)? != b'"' {
        return None;
    }
    *i += 1;
    let start = *i;
    while *i < slice.len() {
        let b = slice[*i];
        if b == b'\\' {
            // Skip escaped string content cleanly; caller wanting raw key/code returns empty/None if needed
            *i = (*i + 2).min(slice.len());
            continue;
        }
        if b == b'"' {
            let raw = std::str::from_utf8(&slice[start..*i]).ok()?;
            *i += 1;
            return Some(raw);
        }
        *i += 1;
    }
    None
}

fn skip_json_string(slice: &[u8], i: &mut usize) -> Option<()> {
    if *slice.get(*i)? != b'"' {
        return None;
    }
    *i += 1;
    while *i < slice.len() {
        let b = slice[*i];
        if b == b'\\' {
            *i += 2;
            continue;
        }
        if b == b'"' {
            *i += 1;
            return Some(());
        }
        *i += 1;
    }
    None
}

fn skip_json_value(slice: &[u8], i: &mut usize) -> Option<()> {
    skip_json_ws(slice, i);
    let b = *slice.get(*i)?;
    match b {
        b'"' => skip_json_string(slice, i),
        b'{' | b'[' => {
            let mut depth = 0usize;
            while *i < slice.len() {
                match slice[*i] {
                    b'"' => skip_json_string(slice, i)?,
                    b'{' | b'[' => {
                        depth += 1;
                        *i += 1;
                    }
                    b'}' | b']' => {
                        depth = depth.saturating_sub(1);
                        *i += 1;
                        if depth == 0 {
                            return Some(());
                        }
                    }
                    _ => *i += 1,
                }
            }
            None
        }
        _ => {
            while *i < slice.len()
                && !matches!(
                    slice[*i],
                    b',' | b'}' | b']' | b' ' | b'\t' | b'\r' | b'\n'
                )
            {
                *i += 1;
            }
            Some(())
        }
    }
}

/// RFC 9110 §13.1.2 `If-None-Match` comparison across all header instances (weak comparison).
pub fn if_none_match_matches(headers: &HeaderMap, cached_etag: &str) -> bool {
    let target = strip_weak_etag_prefix(cached_etag.trim());
    if target.is_empty() {
        return false;
    }
    for val in headers.get_all(header::IF_NONE_MATCH) {
        let Ok(raw) = val.to_str() else {
            continue;
        };
        for item in raw.split(',') {
            let cand = item.trim();
            if cand == "*" {
                return true;
            }
            if strip_weak_etag_prefix(cand) == target {
                return true;
            }
        }
    }
    false
}

fn strip_weak_etag_prefix(s: &str) -> &str {
    s.strip_prefix("W/").unwrap_or(s).trim()
}

/// Strict RFC 9110 §12.4.2 `qvalue` parser (`0..=1000`, mirroring backend `gateway_routes.rs`).
/// Accepts `0`, `0.[0-9]{0,3}`, `1`, `1.0{0,3}`; rejects `NaN`, non-digits, negatives, and `> 1`.
fn parse_rfc9110_qvalue(raw: &str) -> Option<u16> {
    let b = raw.as_bytes();
    if b.is_empty() || b.len() > 5 {
        return None;
    }
    match b[0] {
        b'1' => {
            if b.len() == 1 {
                return Some(1000);
            }
            if b[1] != b'.' || b[2..].iter().any(|&c| c != b'0') {
                return None;
            }
            Some(1000)
        }
        b'0' => {
            if b.len() == 1 {
                return Some(0);
            }
            if b[1] != b'.' {
                return None;
            }
            let frac = &b[2..];
            if frac.iter().any(|c| !c.is_ascii_digit()) {
                return None;
            }
            let mut mult = 100u16;
            let mut acc = 0u16;
            for &d in frac {
                acc += u16::from(d - b'0') * mult;
                mult /= 10;
            }
            Some(acc)
        }
        _ => None,
    }
}

/// Decide client-facing target encoding from client `Accept-Encoding` (RFC 9110 §12.5.3).
/// Mirrors backend `negotiate_precompressed_encoding` integer `0..=1000` `qvalue` semantics:
/// - Rejects malformed `q` values (e.g. `q=NaN`, `q=abc`) rather than treating them as acceptable
/// - Respects explicit `identity` preference (e.g. `identity;q=1.0, gzip;q=0.1` -> `Identity`)
/// - Merges duplicate codings by max `qvalue`
pub fn plan_models_client_encoding(headers: &HeaderMap) -> ModelsTranscodeTarget {
    let mut q_br: Option<u16> = None;
    let mut q_zstd: Option<u16> = None;
    let mut q_gzip: Option<u16> = None;
    let mut q_identity: Option<u16> = None;
    let mut q_star: Option<u16> = None;
    let merge_q = |slot: &mut Option<u16>, q: u16| {
        *slot = Some(slot.map_or(q, |prev| prev.max(q)));
    };

    for val in headers.get_all(header::ACCEPT_ENCODING) {
        let Ok(raw) = val.to_str() else {
            return ModelsTranscodeTarget::Passthrough;
        };
        for item in raw.split(',') {
            let mut parts = item.split(';');
            let coding = parts.next().unwrap_or("").trim().to_ascii_lowercase();
            if coding.is_empty() {
                continue;
            }
            let mut q: u16 = 1000;
            let mut valid = true;
            for param in parts {
                let p = param.trim();
                if p.is_empty() {
                    continue;
                }
                if let Some((k, v)) = p.split_once('=')
                    && k.trim().eq_ignore_ascii_case("q")
                {
                    match parse_rfc9110_qvalue(v.trim()) {
                        Some(parsed) => q = parsed,
                        None => valid = false,
                    }
                }
            }
            if !valid {
                continue;
            }
            match coding.as_str() {
                "br" => merge_q(&mut q_br, q),
                "zstd" => merge_q(&mut q_zstd, q),
                "gzip" | "x-gzip" => merge_q(&mut q_gzip, q),
                "identity" => merge_q(&mut q_identity, q),
                "*" => merge_q(&mut q_star, q),
                _ => {}
            }
        }
    }

    let eff = |specific: Option<u16>| specific.or(q_star).unwrap_or(0);
    let eff_br = eff(q_br);
    let eff_zstd = eff(q_zstd);
    let eff_gzip = eff(q_gzip);
    let eff_best_modern = eff_br.max(eff_zstd);
    let best_compressed = eff_best_modern.max(eff_gzip);
    let allows_identity = q_identity.or(q_star).unwrap_or(1000) > 0;

    if best_compressed == 0 {
        return if allows_identity {
            ModelsTranscodeTarget::Identity
        } else {
            // Client explicitly rejected `identity` (e.g. `deflate, identity;q=0` or `*;q=0`):
            // pass original Accept-Encoding through to upstream verbatim instead of forcing plain text.
            ModelsTranscodeTarget::Passthrough
        };
    }
    if let Some(id_q) = q_identity.or(q_star)
        && id_q > best_compressed
    {
        return ModelsTranscodeTarget::Identity;
    }
    if eff_best_modern > 0 && eff_best_modern >= eff_gzip {
        ModelsTranscodeTarget::Passthrough
    } else if eff_gzip > 0 {
        ModelsTranscodeTarget::Gzip
    } else {
        ModelsTranscodeTarget::Identity
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ModelsCacheKey {
    pub upstream: String,
    pub route_id: String,
    pub topology_epoch: u64,
    pub auth_hmac: [u8; 32],
    pub client_identity_hmac: [u8; 32],
    pub path_and_query: String,
    pub accept_encoding_canonical: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelsTranscodeTarget {
    /// Client already accepts `br` or `zstd` (or wildcard `*` with modern coding preferred): pass through verbatim.
    Passthrough,
    /// Client accepts `gzip` (not `zstd`/`br`): negotiate `Accept-Encoding: zstd, gzip` upstream (~50 KB
    /// instead of CF's inflated ~186 KB gzip) and transcode `zstd -> gzip` locally.
    Gzip,
    /// Client accepts identity only: negotiate `Accept-Encoding: zstd, gzip` upstream and decompress
    /// `zstd`/`gzip` locally to identity.
    Identity,
}

#[derive(Debug, Clone)]
pub struct CachedModelsEntry {
    pub body: Bytes,
    pub content_type: Option<HeaderValue>,
    pub content_encoding: Option<HeaderValue>,
    /// ETag exposed to local clients (matches `body` representation; derived locally if transcoded).
    pub etag: Option<HeaderValue>,
    /// Original ETag returned by upstream for `upstream_accept_encoding` (used on background SWR 304).
    pub upstream_etag: Option<HeaderValue>,
    /// Exact `Accept-Encoding` sent upstream when fetching this entry (used on background SWR 304).
    pub upstream_accept_encoding: Option<HeaderValue>,
    /// Persisted transcode target matching `upstream_accept_encoding` for this cache slot so
    /// background SWR refreshes (even when triggered by an `If-None-Match` hit) transcode consistently.
    pub transcode_target: ModelsTranscodeTarget,
    pub x_models_etag: Option<HeaderValue>,
    pub vary: Option<HeaderValue>,
    pub cache_control: Option<HeaderValue>,
    pub cached_at: Instant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheFreshness {
    Fresh,
    StaleNeedsRefresh,
}

pub enum ColdFlightSlot {
    Leader(ColdFlightGuard),
    Waiter(tokio::sync::watch::Receiver<bool>),
}

pub struct ColdFlightGuard {
    cache: Arc<ModelsCache>,
    key: ModelsCacheKey,
    tx: tokio::sync::watch::Sender<bool>,
}

impl Drop for ColdFlightGuard {
    fn drop(&mut self) {
        {
            let mut map = self
                .cache
                .inflight_cold
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            map.remove(&self.key);
        }
        // State-bearing watch signal eliminates Notify::notify_waiters() lost-wakeup races.
        let _ = self.tx.send(true);
    }
}

pub struct ModelsCache {
    boot_key: [u8; 32],
    cache: Cache<ModelsCacheKey, Arc<CachedModelsEntry>>,
    /// Serializes slow-path mutations (`insert`, `touch_cached_at`, `evict_by_auth_hmac`,
    /// `invalidate_all`, `sync_epoch`) while keeping the hot `get()` path 100% lock-free.
    /// Eliminates `auth_index` orphan-entry races and `eviction_listener` re-entrancy deadlocks.
    op_lock: Mutex<()>,
    inflight_swr: Mutex<HashSet<ModelsCacheKey>>,
    inflight_cold: Mutex<HashMap<ModelsCacheKey, tokio::sync::watch::Receiver<bool>>>,
    soft_ttl_ms: AtomicU64,
    hard_ttl_ms: AtomicU64,
    observed_epoch: AtomicU64,
}

impl ModelsCache {
    pub fn new(soft_ttl: Duration, hard_ttl: Duration) -> Self {
        let mut boot_key = [0u8; 32];
        rand::rng().fill_bytes(&mut boot_key);
        let cache = Cache::builder()
            .max_capacity(MODELS_CACHE_MAX_BYTES)
            .weigher(|_k: &ModelsCacheKey, v: &Arc<CachedModelsEntry>| -> u32 {
                // Enforce both byte budget (< 8 MiB) and entry count (<= 32 via minimum weight)
                let min_per_entry = (MODELS_CACHE_MAX_BYTES / MODELS_CACHE_MAX_ENTRIES) as usize;
                v.body.len().max(min_per_entry).min(u32::MAX as usize) as u32
            })
            .build();
        let soft_ms = soft_ttl.as_millis().min(u64::MAX as u128) as u64;
        let hard_ms = hard_ttl.max(soft_ttl).as_millis().min(u64::MAX as u128) as u64;
        Self {
            boot_key,
            cache,
            op_lock: Mutex::new(()),
            inflight_swr: Mutex::new(HashSet::new()),
            inflight_cold: Mutex::new(HashMap::new()),
            soft_ttl_ms: AtomicU64::new(soft_ms),
            hard_ttl_ms: AtomicU64::new(hard_ms),
            observed_epoch: AtomicU64::new(0),
        }
    }

    /// Reclaim zombie entries from prior `topology_epoch`s (e.g. after sleep/wake Wi-Fi change)
    /// without coupling `RouteManager` back to `ModelsCache` and without deleting concurrently
    /// inserted entries belonging to `>= current_epoch`.
    pub fn sync_epoch(&self, current_epoch: u64) {
        if self.observed_epoch.load(Ordering::Acquire) >= current_epoch {
            return;
        }
        let _guard = self.op_lock.lock().unwrap_or_else(|e| e.into_inner());
        let prev = self.observed_epoch.load(Ordering::Acquire);
        if current_epoch <= prev {
            return;
        }
        self.observed_epoch.store(current_epoch, Ordering::Release);
        if prev != 0 {
            self.cache.run_pending_tasks();
            let stale_keys: Vec<ModelsCacheKey> = self
                .cache
                .iter()
                .filter_map(|(k, _)| (k.topology_epoch < current_epoch).then(|| (*k).clone()))
                .collect();
            for k in stale_keys {
                self.cache.invalidate(&k);
            }
            self.cache.run_pending_tasks();
        }
    }

    /// Hot-update soft/hard TTLs (e.g. via `apicloud-edge reload` or `SIGHUP`) without dropping cache entries.
    pub fn update_ttls(&self, soft_ttl: Duration, hard_ttl: Duration) {
        let soft_ms = soft_ttl.as_millis().min(u64::MAX as u128) as u64;
        let hard_ms = hard_ttl.max(soft_ttl).as_millis().min(u64::MAX as u128) as u64;
        self.soft_ttl_ms.store(soft_ms, Ordering::Relaxed);
        self.hard_ttl_ms.store(hard_ms, Ordering::Relaxed);
    }

    pub fn ttl_pair(&self) -> (Duration, Duration) {
        (
            Duration::from_millis(self.soft_ttl_ms.load(Ordering::Relaxed)),
            Duration::from_millis(self.hard_ttl_ms.load(Ordering::Relaxed)),
        )
    }

    pub fn acquire_cold_flight(self: &Arc<Self>, key: &ModelsCacheKey) -> ColdFlightSlot {
        let mut map = self.inflight_cold.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing_rx) = map.get(key) {
            return ColdFlightSlot::Waiter(existing_rx.clone());
        }
        let (tx, rx) = tokio::sync::watch::channel(false);
        map.insert(key.clone(), rx);
        ColdFlightSlot::Leader(ColdFlightGuard {
            cache: Arc::clone(self),
            key: key.clone(),
            tx,
        })
    }

    pub fn extract_all_eviction_auth_hmacs(&self, headers: &HeaderMap) -> Vec<[u8; 32]> {
        extract_all_eviction_candidates(headers)
            .into_iter()
            .map(|c| self.auth_hmac(&c))
            .collect()
    }

    pub fn evict_all_hmacs(&self, hmacs: &[[u8; 32]]) -> usize {
        let mut total = 0;
        for h in hmacs {
            total += self.evict_by_auth_hmac(h);
        }
        total
    }

    pub fn auth_hmac(&self, credential: &str) -> [u8; 32] {
        let mut mac = HmacSha256::new_from_slice(&self.boot_key).expect("HMAC accepts 32-byte key");
        mac.update(b"auth:");
        mac.update(credential.as_bytes());
        mac.finalize().into_bytes().into()
    }

    pub fn auth_hmac_from_headers(&self, headers: &HeaderMap) -> Option<[u8; 32]> {
        match extract_credential(headers) {
            CredentialExtraction::Valid(cred) => Some(self.auth_hmac(&cred)),
            CredentialExtraction::Missing | CredentialExtraction::Conflicting => None,
        }
    }

    pub fn client_identity_hmac(&self, headers: &HeaderMap) -> [u8; 32] {
        let mut mac = HmacSha256::new_from_slice(&self.boot_key).expect("HMAC accepts 32-byte key");
        for (tag, name) in [
            (b"ua:" as &[u8], header::USER_AGENT.as_str()),
            (b"orig:", "originator"),
            (b"slang:", "x-stainless-lang"),
        ] {
            mac.update(tag);
            for val in headers.get_all(name) {
                let bytes = val.as_bytes();
                mac.update(&(bytes.len() as u32).to_be_bytes());
                mac.update(bytes);
            }
            mac.update(&[0xFF]);
        }
        mac.finalize().into_bytes().into()
    }

    pub fn build_key(
        &self,
        upstream: &str,
        route_id: &str,
        topology_epoch: u64,
        path_and_query: &str,
        headers: &HeaderMap,
    ) -> Option<ModelsCacheKey> {
        self.sync_epoch(topology_epoch);
        if is_anthropic_or_claude_bypass(headers) {
            return None;
        }
        let auth_hmac = self.auth_hmac_from_headers(headers)?;
        let client_identity_hmac = self.client_identity_hmac(headers);
        let accept_encoding_canonical = match plan_models_client_encoding(headers) {
            ModelsTranscodeTarget::Gzip => "@gzip".to_string(),
            ModelsTranscodeTarget::Identity => "@identity".to_string(),
            ModelsTranscodeTarget::Passthrough => {
                canonical_accept_encoding(headers).to_ascii_lowercase()
            }
        };
        Some(ModelsCacheKey {
            upstream: upstream.to_string(),
            route_id: route_id.to_string(),
            topology_epoch,
            auth_hmac,
            client_identity_hmac,
            path_and_query: path_and_query.to_string(),
            accept_encoding_canonical,
        })
    }

    pub fn get(&self, key: &ModelsCacheKey) -> Option<(Arc<CachedModelsEntry>, CacheFreshness)> {
        let entry = self.cache.get(key)?;
        let age = entry.cached_at.elapsed();
        let (soft_ttl, hard_ttl) = self.ttl_pair();
        if age > hard_ttl {
            self.cache.invalidate(key);
            return None;
        }
        let freshness = if age <= soft_ttl {
            CacheFreshness::Fresh
        } else {
            CacheFreshness::StaleNeedsRefresh
        };
        Some((entry, freshness))
    }

    pub fn insert(&self, key: ModelsCacheKey, entry: CachedModelsEntry) {
        if entry.body.len() as u64 > MODELS_CACHE_MAX_BYTES / 2 {
            return;
        }
        let _guard = self.op_lock.lock().unwrap_or_else(|e| e.into_inner());
        if key.topology_epoch < self.observed_epoch.load(Ordering::Acquire) {
            return;
        }
        self.cache.insert(key, Arc::new(entry));
    }

    pub fn touch_cached_at(&self, key: &ModelsCacheKey) {
        let _guard = self.op_lock.lock().unwrap_or_else(|e| e.into_inner());
        if key.topology_epoch < self.observed_epoch.load(Ordering::Acquire) {
            return;
        }
        if let Some(existing) = self.cache.get(key) {
            let mut updated = (*existing).clone();
            updated.cached_at = Instant::now();
            self.cache.insert(key.clone(), Arc::new(updated));
        }
    }

    pub fn try_begin_swr_refresh(&self, key: &ModelsCacheKey) -> bool {
        let mut inflight = self.inflight_swr.lock().unwrap_or_else(|e| e.into_inner());
        inflight.insert(key.clone())
    }

    pub fn finish_swr_refresh(&self, key: &ModelsCacheKey) {
        let mut inflight = self.inflight_swr.lock().unwrap_or_else(|e| e.into_inner());
        inflight.remove(key);
    }

    pub fn evict_by_auth_hmac(&self, auth_hmac: &[u8; 32]) -> usize {
        let _guard = self.op_lock.lock().unwrap_or_else(|e| e.into_inner());
        self.cache.run_pending_tasks();
        // Cache capacity is bounded at <= 32 entries, so scanning moka directly under `op_lock`
        // takes < 1 us and guarantees zero orphan entries can ever escape 401/403 revocation!
        let keys: Vec<ModelsCacheKey> = self
            .cache
            .iter()
            .filter_map(|(k, _)| (k.auth_hmac == *auth_hmac).then(|| (*k).clone()))
            .collect();
        let count = keys.len();
        for k in keys {
            self.cache.invalidate(&k);
        }
        if count > 0 {
            self.cache.run_pending_tasks();
        }
        count
    }

    pub fn invalidate_all(&self) {
        let _guard = self.op_lock.lock().unwrap_or_else(|e| e.into_inner());
        self.cache.invalidate_all();
        self.cache.run_pending_tasks();
    }

    pub fn entry_count(&self) -> u64 {
        self.cache.run_pending_tasks();
        self.cache.entry_count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn test_models_path_whitelist_and_credential_precedence() {
        assert!(is_cacheable_models_path("/v1/models"));
        assert!(is_cacheable_models_path("/models"));
        assert!(is_cacheable_models_path("/backend-api/codex/models"));
        assert!(!is_cacheable_models_path("/v1/models/gpt-5.4"));
        assert!(!is_cacheable_models_path("/models/gpt-5.4"));

        let mut h = HeaderMap::new();
        h.insert("x-api-key", HeaderValue::from_static("sk-xkey"));
        assert_eq!(
            extract_credential(&h),
            CredentialExtraction::Valid("sk-xkey".into())
        );

        // Matching Bearer + x-api-key -> Valid; conflicting -> Conflicting (cache bypass)
        h.insert(header::AUTHORIZATION, HeaderValue::from_static("Bearer sk-xkey"));
        assert_eq!(
            extract_credential(&h),
            CredentialExtraction::Valid("sk-xkey".into())
        );
        h.insert(header::AUTHORIZATION, HeaderValue::from_static("Bearer sk-other"));
        assert_eq!(extract_credential(&h), CredentialExtraction::Conflicting);

        // Empty Bearer token, uppercase `BEARER `, or leading space MUST NOT match strict cache key
        let mut empty_b = HeaderMap::new();
        empty_b.insert(header::AUTHORIZATION, HeaderValue::from_static("Bearer   "));
        empty_b.insert("x-api-key", HeaderValue::from_static("sk-xkey"));
        assert_eq!(extract_credential(&empty_b), CredentialExtraction::Conflicting);

        let mut upper_b = HeaderMap::new();
        upper_b.insert(header::AUTHORIZATION, HeaderValue::from_static("BEARER sk-valid"));
        assert_eq!(extract_credential(&upper_b), CredentialExtraction::Conflicting);

        let mut leading_ws = HeaderMap::new();
        leading_ws.insert(header::AUTHORIZATION, HeaderValue::from_static(" Bearer sk-valid"));
        assert_eq!(extract_credential(&leading_ws), CredentialExtraction::Conflicting);

        // Non-Bearer Authorization + valid x-api-key -> bypass cache key (Conflicting),
        // BUT eviction candidates MUST still include `sk-valid` so 401/403 evicts its cached entries!
        let mut mixed = HeaderMap::new();
        mixed.insert(header::AUTHORIZATION, HeaderValue::from_static("Basic dXNlcjpwYXNz"));
        mixed.insert("x-api-key", HeaderValue::from_static("sk-valid"));
        assert_eq!(extract_credential(&mixed), CredentialExtraction::Conflicting);
        assert_eq!(extract_all_eviction_candidates(&mixed), vec!["sk-valid"]);
    }

    #[test]
    fn test_mitnc_duplicate_ua_and_client_identity_isolation() {
        let cache = ModelsCache::new(Duration::from_secs(300), Duration::from_secs(1800));

        // Duplicate User-Agent where 2nd header is claude-code -> MUST bypass!
        let mut hostile = HeaderMap::new();
        hostile.insert(header::AUTHORIZATION, HeaderValue::from_static("Bearer sk-1"));
        hostile.append(header::USER_AGENT, HeaderValue::from_static("codex_cli_rs/0.180.0"));
        hostile.append(header::USER_AGENT, HeaderValue::from_static("claude-code/1.0"));
        assert!(is_anthropic_or_claude_bypass(&hostile));
        assert!(cache.build_key("https://api.example", "r1", 1, "/v1/models", &hostile).is_none());

        // Different clients with same API key get distinct client_identity_hmac
        let mut h_codex = HeaderMap::new();
        h_codex.insert(header::AUTHORIZATION, HeaderValue::from_static("Bearer sk-1"));
        h_codex.insert(header::USER_AGENT, HeaderValue::from_static("codex_cli_rs/0.180.0"));
        let mut h_sdk = HeaderMap::new();
        h_sdk.insert(header::AUTHORIZATION, HeaderValue::from_static("Bearer sk-1"));
        h_sdk.insert(header::USER_AGENT, HeaderValue::from_static("OpenAI/Python 1.90.0"));

        let k1 = cache.build_key("https://api.example", "r1", 1, "/v1/models", &h_codex).unwrap();
        let k2 = cache.build_key("https://api.example", "r1", 1, "/v1/models", &h_sdk).unwrap();
        assert_eq!(k1.auth_hmac, k2.auth_hmac);
        assert_ne!(k1.client_identity_hmac, k2.client_identity_hmac);

        // Route & topology epoch isolation prevents cross-exit-IP ip_whitelist cache leaks
        let k_other_route = cache.build_key("https://api.example", "r2", 1, "/v1/models", &h_codex).unwrap();
        let k_next_epoch = cache.build_key("https://api.example", "r1", 2, "/v1/models", &h_codex).unwrap();
        assert_ne!(k1, k_other_route);
        assert_ne!(k1, k_next_epoch);

        // `Accept-Encoding: *` -> Passthrough; gzip variants normalize into shared `@gzip` slot
        let mut h_star = h_codex.clone();
        h_star.insert(header::ACCEPT_ENCODING, HeaderValue::from_static("*"));
        assert_eq!(plan_models_client_encoding(&h_star), ModelsTranscodeTarget::Passthrough);

        let mut h_star_no_zb = h_codex.clone();
        h_star_no_zb.insert(header::ACCEPT_ENCODING, HeaderValue::from_static("zstd;q=0, br;q=0, *"));
        assert_eq!(plan_models_client_encoding(&h_star_no_zb), ModelsTranscodeTarget::Gzip);

        // RFC 9110 strict qvalue edge cases: malformed q, spaced `q = 0`, explicit identity preference, duplicate max q
        for bad_ae in ["gzip;q=NaN", "gzip;q=abc", "gzip;q = 0", "gzip;q=1.5", "identity;q=1.0, gzip;q=0.1"] {
            let mut h_bad = h_codex.clone();
            h_bad.insert(header::ACCEPT_ENCODING, HeaderValue::from_static(bad_ae));
            assert_eq!(
                plan_models_client_encoding(&h_bad),
                ModelsTranscodeTarget::Identity,
                "expected Identity for Accept-Encoding: {bad_ae}"
            );
        }
        let mut h_dup_q = h_codex.clone();
        h_dup_q.insert(header::ACCEPT_ENCODING, HeaderValue::from_static("gzip;q=0, gzip;q=0.5"));
        assert_eq!(plan_models_client_encoding(&h_dup_q), ModelsTranscodeTarget::Gzip);
        let mut h_gz_over_zstd = h_codex.clone();
        h_gz_over_zstd.insert(header::ACCEPT_ENCODING, HeaderValue::from_static("zstd;q=0.1, gzip;q=0.9"));
        assert_eq!(plan_models_client_encoding(&h_gz_over_zstd), ModelsTranscodeTarget::Gzip);

        // Explicit rejection of `identity` (`identity;q=0` or `*;q=0`) MUST Passthrough instead of forcing plain text
        for reject_id in ["deflate, identity;q=0", "*;q=0", "identity;q=0"] {
            let mut h_rej = h_codex.clone();
            h_rej.insert(header::ACCEPT_ENCODING, HeaderValue::from_static(reject_id));
            assert_eq!(
                plan_models_client_encoding(&h_rej),
                ModelsTranscodeTarget::Passthrough,
                "expected Passthrough when client explicitly forbids identity: {reject_id}"
            );
        }

        let mut h_gz1 = h_codex.clone();
        h_gz1.insert(header::ACCEPT_ENCODING, HeaderValue::from_static("gzip"));
        let mut h_gz2 = h_codex.clone();
        h_gz2.insert(header::ACCEPT_ENCODING, HeaderValue::from_static("GZIP, deflate"));
        assert_eq!(
            cache.build_key("https://api.example", "r1", 1, "/v1/models", &h_gz1).unwrap(),
            cache.build_key("https://api.example", "r1", 1, "/v1/models", &h_gz2).unwrap(),
            "gzip encoding variants should coalesce onto the same @gzip cache slot"
        );
    }

    #[test]
    fn test_inspect_403_revocation_plain_gzip_zstd_and_exclusions() {
        for code in REVOCATION_403_CODES {
            let body = format!(r#"{{"error":{{"code":"{code}","message":"denied"}}}}"#);
            assert!(inspect_403_body_for_revocation(None, body.as_bytes()), "{code}");

            // gzip-compressed 403
            let mut gz = Vec::new();
            {
                let mut enc = flate2::write::GzEncoder::new(&mut gz, flate2::Compression::fast());
                enc.write_all(body.as_bytes()).unwrap();
                enc.finish().unwrap();
            }
            assert!(inspect_403_body_for_revocation(Some("gzip"), &gz), "gzip {code}");

            // zstd-compressed 403
            let zs = zstd::bulk::compress(body.as_bytes(), 1).unwrap();
            assert!(inspect_403_body_for_revocation(Some("zstd"), &zs), "zstd {code}");
        }

        // Non-revocation 403s must NOT evict cache
        for non_evict in [
            "CLIENT_NOT_ALLOWED",
            "CODEX_CLI_ONLY",
            "ALPHA_SEARCH_DISABLED",
            "IMAGE_GENERATION_DISABLED",
        ] {
            let body = format!(r#"{{"error":{{"code":"{non_evict}"}}}}"#);
            assert!(!inspect_403_body_for_revocation(None, body.as_bytes()));
        }
        assert!(!inspect_403_body_for_revocation(None, b"<html>403 Forbidden</html>"));

        // High-entropy > 8 KiB compressed gzip & zstd streams truncated at MAX_403_INSPECT_BYTES
        // MUST still decompress their prefix and detect the revocation code!
        let mut rng_pad = String::with_capacity(24_000);
        let mut seed: u64 = 0x1234_5678_9abc_def0;
        for _ in 0..24_000 {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            let ch = (b'A' + ((seed >> 32) % 26) as u8) as char;
            rng_pad.push(ch);
        }
        let huge_revocation = format!(
            r#"{{"error":{{"code":"API_KEY_EXPIRED","message":"{rng_pad}"}}}}"#
        );
        let mut huge_gz = Vec::new();
        {
            let mut enc = flate2::write::GzEncoder::new(&mut huge_gz, flate2::Compression::fast());
            enc.write_all(huge_revocation.as_bytes()).unwrap();
            enc.finish().unwrap();
        }
        assert!(huge_gz.len() > MAX_403_INSPECT_BYTES, "compressed payload must exceed 8 KiB");
        assert!(inspect_403_body_for_revocation(
            Some("gzip"),
            &huge_gz[..MAX_403_INSPECT_BYTES]
        ));

        // Multi-block streaming zstd > 8 KiB truncated at MAX_403_INSPECT_BYTES (triggers UnexpectedEof
        // after yielding the first block, verifying we keep already-decompressed bytes instead of discarding).
        let mut huge_zstd = Vec::new();
        {
            let mut enc = zstd::stream::write::Encoder::new(&mut huge_zstd, 1).unwrap();
            enc.write_all(br#"{"error":{"code":"API_KEY_EXPIRED","message":""#).unwrap();
            enc.flush().unwrap();
            enc.write_all(rng_pad.as_bytes()).unwrap();
            enc.write_all(br#""}}"#).unwrap();
            enc.finish().unwrap();
        }
        assert!(huge_zstd.len() > MAX_403_INSPECT_BYTES, "zstd payload must exceed 8 KiB");
        assert!(inspect_403_body_for_revocation(
            Some("zstd"),
            &huge_zstd[..MAX_403_INSPECT_BYTES]
        ));

        // Stateful truncated JSON scanner MUST NOT be fooled by string literals or sibling objects
        assert!(!inspect_403_body_for_revocation(
            None,
            br#"{"note":"\"error\":{\"code\":\"API_KEY_INACTIVE\"}","other":"#
        ));
        assert!(!inspect_403_body_for_revocation(
            None,
            br#"{"error":{"message":"ok"},"sibling":{"code":"API_KEY_INACTIVE","tail":"#
        ));
        assert!(!inspect_403_body_for_revocation(
            None,
            br#"{"error":{"nested":{"code":"API_KEY_INACTIVE"},"tail":"#
        ));
    }

    #[test]
    fn test_if_none_match_and_auth_eviction() {
        let mut h = HeaderMap::new();
        h.append(header::IF_NONE_MATCH, HeaderValue::from_static(r#""aaa", W/"bbb""#));
        assert!(if_none_match_matches(&h, r#""bbb""#));
        assert!(!if_none_match_matches(&h, r#""ccc""#));

        let cache = ModelsCache::new(Duration::from_secs(300), Duration::from_secs(1800));
        let mut req_h = HeaderMap::new();
        req_h.insert("x-api-key", HeaderValue::from_static("sk-evict-me"));
        req_h.insert(header::USER_AGENT, HeaderValue::from_static("codex_cli_rs/0.180.0"));
        let key = cache
            .build_key("https://api.example", "r1", 1, "/v1/models", &req_h)
            .unwrap();
        let auth_hmac = key.auth_hmac;
        cache.insert(
            key.clone(),
            CachedModelsEntry {
                body: Bytes::from_static(b"{}"),
                content_type: None,
                content_encoding: None,
                etag: Some(HeaderValue::from_static(r#""etag-1""#)),
                upstream_etag: Some(HeaderValue::from_static(r#""etag-1""#)),
                upstream_accept_encoding: None,
                transcode_target: ModelsTranscodeTarget::Passthrough,
                x_models_etag: None,
                vary: None,
                cache_control: None,
                cached_at: Instant::now(),
            },
        );
        assert!(cache.get(&key).is_some());
        assert_eq!(cache.evict_by_auth_hmac(&auth_hmac), 1);
        assert!(cache.get(&key).is_none());

        // `invalidate_all()` clears both moka cache and auth_index
        cache.insert(
            key.clone(),
            CachedModelsEntry {
                body: Bytes::from_static(b"{}"),
                content_type: None,
                content_encoding: None,
                etag: None,
                upstream_etag: None,
                upstream_accept_encoding: None,
                transcode_target: ModelsTranscodeTarget::Passthrough,
                x_models_etag: None,
                vary: None,
                cache_control: None,
                cached_at: Instant::now(),
            },
        );
        assert_eq!(cache.entry_count(), 1);
        cache.invalidate_all();
        assert_eq!(cache.entry_count(), 0);
        assert_eq!(cache.evict_by_auth_hmac(&auth_hmac), 0);

        // M1 regression: `sync_epoch` selectively removes ONLY `< current_epoch` entries without
        // wiping concurrently inserted `>= current_epoch` entries, and rejects stale-epoch inserts.
        let mk_entry = || CachedModelsEntry {
            body: Bytes::from_static(b"{}"),
            content_type: None,
            content_encoding: None,
            etag: None,
            upstream_etag: None,
            upstream_accept_encoding: None,
            transcode_target: ModelsTranscodeTarget::Passthrough,
            x_models_etag: None,
            vary: None,
            cache_control: None,
            cached_at: Instant::now(),
        };
        let k_e1 = cache
            .build_key("https://api.example", "r1", 1, "/v1/models", &req_h)
            .unwrap();
        let mut k_e2 = k_e1.clone();
        k_e2.topology_epoch = 2;
        cache.insert(k_e1.clone(), mk_entry());
        cache.insert(k_e2.clone(), mk_entry()); // simulates concurrent insert for epoch 2 before sync_epoch(2)
        assert_eq!(cache.entry_count(), 2);

        cache.sync_epoch(2);
        assert!(cache.get(&k_e1).is_none(), "epoch 1 zombie entry must be reclaimed");
        assert!(cache.get(&k_e2).is_some(), "epoch 2 live entry must survive sync_epoch(2)");
        assert_eq!(cache.entry_count(), 1);

        // Late insert for stale epoch 1 must be ignored
        cache.insert(k_e1.clone(), mk_entry());
        assert!(cache.get(&k_e1).is_none());
        assert_eq!(cache.entry_count(), 1);
        assert_eq!(cache.evict_by_auth_hmac(&auth_hmac), 1);
        assert_eq!(cache.entry_count(), 0);
    }
}
