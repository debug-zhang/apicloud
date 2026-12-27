use crate::upstream_error::extract_retry_after_from_json;
use apicloud_core::billing::TokenUsage;
use bytes::{Buf, Bytes, BytesMut};
use chrono::TimeDelta;
use serde_json::Value;

#[derive(Debug, Clone, Default)]
pub struct SseTelemetry {
    pub response_id: Option<String>,
    pub upstream_model: Option<String>,
    pub upstream_service_tier: Option<String>,
    pub incomplete_reason: Option<String>,
    pub usage: TokenUsage,
    pub completed: bool,
    pub incomplete: bool,
    pub failed: bool,
    pub completed_payload: Option<Value>,
    pub in_stream_overload: bool,
    pub in_stream_rate_limit: bool,
    pub retry_after_seconds: Option<u64>,
    pub invalid_encrypted_content: bool,
    pub error_message: Option<String>,
    /// Accumulated streamed output bytes for fallback output token estimation if upstream drops before terminal usage.
    pub streamed_output_bytes: usize,
}

const MAX_SSE_LINE_BYTES: usize = 8 * 1024 * 1024; // 8 MiB per-line cap (R2-036)
const MAX_SSE_EVENT_BYTES: usize = 8 * 1024 * 1024; // 8 MiB multi-line data buffer cap
pub const MAX_FIRST_OUTPUT_STAGE_BYTES: usize = 4 * 1024 * 1024; // 4 MiB staging cap (R2-040)

/// WHATWG EventSource-compliant streaming SSE inspector (R2-036, R2-037, R2-123):
/// - Strips leading UTF-8 BOM
/// - Handles `\r\n`, `\n`, and standalone `\r` line endings
/// - Accumulates multi-line `data:` blocks and dispatches on blank lines (and EOF)
/// - Uses lightweight exact `"type"` extraction for delta frames without full DOM allocation per delta
/// - Salvages `"usage"` tail snippets even if a single `response.completed` line exceeds 8 MiB
pub struct SseFrameInspector {
    line_buf: BytesMut,
    event_data: BytesMut,
    discarding_oversized_line: bool,
    oversized_tail: Vec<u8>,
    saw_first_line: bool,
    pending_cr: bool,
    pub telemetry: SseTelemetry,
    pub saw_semantic_output: bool,
}

impl Default for SseFrameInspector {
    fn default() -> Self {
        Self::new()
    }
}

impl SseFrameInspector {
    pub fn new() -> Self {
        Self {
            line_buf: BytesMut::with_capacity(4096),
            event_data: BytesMut::with_capacity(4096),
            discarding_oversized_line: false,
            oversized_tail: Vec::new(),
            saw_first_line: false,
            pending_cr: false,
            telemetry: SseTelemetry::default(),
            saw_semantic_output: false,
        }
    }

    pub fn feed(&mut self, chunk: &[u8]) {
        let mut i = 0;
        while i < chunk.len() {
            let b = chunk[i];
            if self.pending_cr {
                self.pending_cr = false;
                if b == b'\n' {
                    i += 1;
                    continue;
                }
            }
            if b == b'\n' || b == b'\r' {
                if b == b'\r' {
                    self.pending_cr = true;
                }
                self.finish_line();
                i += 1;
                continue;
            }

            // Bulk scan until next \r or \n
            let start = i;
            while i < chunk.len() && chunk[i] != b'\n' && chunk[i] != b'\r' {
                i += 1;
            }
            let seg = &chunk[start..i];
            if self.discarding_oversized_line {
                // Keep rolling last 64 KiB to salvage trailing `"usage":{...}` on huge completed frames (R2-036)
                self.push_oversized_tail(seg);
            } else if self.line_buf.len().saturating_add(seg.len()) <= MAX_SSE_LINE_BYTES {
                self.line_buf.extend_from_slice(seg);
            } else {
                self.oversized_tail.clear();
                let take_from_line = self.line_buf.len().saturating_sub(32 * 1024);
                self.oversized_tail
                    .extend_from_slice(&self.line_buf[take_from_line..]);
                self.line_buf.clear();
                self.push_oversized_tail(seg);
                self.discarding_oversized_line = true;
            }
        }
    }

    fn push_oversized_tail(&mut self, seg: &[u8]) {
        const TAIL_CAP: usize = 64 * 1024;
        if seg.len() >= TAIL_CAP {
            self.oversized_tail.clear();
            self.oversized_tail
                .extend_from_slice(&seg[seg.len() - TAIL_CAP..]);
        } else {
            self.oversized_tail.extend_from_slice(seg);
            if self.oversized_tail.len() > TAIL_CAP {
                let excess = self.oversized_tail.len() - TAIL_CAP;
                self.oversized_tail.drain(..excess);
            }
        }
    }

    fn finish_line(&mut self) {
        if self.discarding_oversized_line {
            self.saw_first_line = true;
            // Attempt to salvage `"usage":{...}` from the oversized line tail (R2-036)
            self.salvage_oversized_usage();
            self.oversized_tail.clear();
            self.discarding_oversized_line = false;
            return;
        }
        let line_owned = self.line_buf.split();
        let line: &[u8] = if !self.saw_first_line {
            self.saw_first_line = true;
            // R2-123: Strip leading UTF-8 BOM on the first line so empty leading chunks or
            // 1-2 byte splits across the 3-byte BOM sequence never drop the first SSE event.
            line_owned
                .strip_prefix(&[0xEF, 0xBB, 0xBF])
                .unwrap_or(&line_owned)
        } else {
            &line_owned
        };
        if line.is_empty() {
            // Blank line dispatches accumulated multi-line `data:` event
            self.dispatch_event();
            return;
        }
        if let Some(rest) = line.strip_prefix(b"data:") {
            // WHATWG EventSource: strip single optional leading ASCII space after `data:`
            let data = rest.strip_prefix(b" ").unwrap_or(rest);
            if !self.event_data.is_empty() && self.event_data.len() < MAX_SSE_EVENT_BYTES {
                self.event_data.extend_from_slice(b"\n");
            }
            if self.event_data.len().saturating_add(data.len()) <= MAX_SSE_EVENT_BYTES {
                self.event_data.extend_from_slice(data);
            }
            // Fast dispatch when a single complete JSON object line is received (common OpenAI SSE case)
            // without waiting for a trailing blank line in case upstream omits `\n\n` before EOF.
            let trimmed = trim_ascii_start(&self.event_data);
            if trimmed.starts_with(b"{") && trimmed.ends_with(b"}") && trimmed.len() >= 2 {
                // Only inspect immediately if it parses as a standalone JSON event; otherwise wait for blank line.
                if looks_like_complete_json_object(trimmed) {
                    self.dispatch_event();
                }
            }
        }
    }

    fn dispatch_event(&mut self) {
        if self.event_data.is_empty() {
            return;
        }
        let payload = self.event_data.split();
        self.inspect_payload(&payload);
    }

    fn salvage_oversized_usage(&mut self) {
        let hay = &self.oversized_tail;
        if let Some(pos) = rfind_subslice(hay, b"\"usage\"") {
            let after = &hay[pos + 7..];
            if let Some(brace) = after.iter().position(|&b| b == b'{') {
                let mut depth = 0usize;
                let mut in_str = false;
                let mut escaped = false;
                let slice = &after[brace..];
                for (idx, &ch) in slice.iter().enumerate() {
                    if in_str {
                        if escaped {
                            escaped = false;
                        } else if ch == b'\\' {
                            escaped = true;
                        } else if ch == b'"' {
                            in_str = false;
                        }
                    } else if ch == b'"' {
                        in_str = true;
                    } else if ch == b'{' {
                        depth += 1;
                    } else if ch == b'}' {
                        depth = depth.saturating_sub(1);
                        if depth == 0 {
                            if let Ok(u) = serde_json::from_slice::<Value>(&slice[..=idx]) {
                                extract_usage_from_value(Some(&u), &mut self.telemetry.usage);
                                self.telemetry.completed = true;
                                self.saw_semantic_output = true;
                            }
                            break;
                        }
                    }
                }
            }
        }
    }

    pub fn finish(&mut self) {
        if self.discarding_oversized_line {
            self.salvage_oversized_usage();
            self.oversized_tail.clear();
            self.discarding_oversized_line = false;
        } else if !self.line_buf.is_empty() {
            self.finish_line();
        }
        self.dispatch_event();
        // Fallback output-token estimate ONLY when upstream aborted before terminal completion usage
        if !self.telemetry.completed
            && self.telemetry.usage.output_tokens == 0
            && self.telemetry.streamed_output_bytes > 0
        {
            self.telemetry.usage.output_tokens =
                ((self.telemetry.streamed_output_bytes as f64) / 4.0).ceil() as i64;
        }
    }

    /// Fallback input token estimate when upstream never sent terminal usage (R2-034).
    pub fn apply_fallback_input_tokens(&mut self, estimated_input_tokens: i64) {
        if !self.telemetry.completed
            && self.telemetry.usage.input_tokens == 0
            && self.telemetry.usage.cache_read_tokens == 0
            && estimated_input_tokens > 0
        {
            self.telemetry.usage.input_tokens = estimated_input_tokens;
        }
    }

    fn inspect_payload(&mut self, raw_payload: &[u8]) {
        let payload = trim_ascii_start(raw_payload);
        if payload.is_empty() || payload == b"[DONE]" {
            return;
        }

        // R2-037 / BE-02: Inspect exact top-level `"type"` string without building a full Value DOM on every delta frame.
        // Only true content/tool-call delta & active output progress events mark `saw_semantic_output = true`;
        // lifecycle events (`response.created`, `response.in_progress`, empty reasoning placeholders) remain
        // pre-commit so in-stream rate-limit / overload failover stays intact.
        if let Some(ev_type) = extract_json_string_field_fast(payload, b"\"type\"") {
            let is_delta_type = matches!(
                ev_type,
                "response.output_text.delta"
                    | "response.function_call_arguments.delta"
                    | "response.custom_tool_call_input.delta"
                    | "response.mcp_call_arguments.delta"
                    | "response.reasoning_summary_text.delta"
                    | "response.reasoning_text.delta"
                    | "response.refusal.delta"
                    | "response.audio.delta"
                    | "response.audio_transcript.delta"
                    | "response.code_interpreter_call_code.delta"
            );
            if is_delta_type {
                self.saw_semantic_output = true;
                let delta_bytes = extract_json_string_field_len_fast(payload, b"\"delta\"")
                    .unwrap_or_else(|| payload.len().saturating_sub(80))
                    .min(16 * 1024);
                self.telemetry.streamed_output_bytes = self
                    .telemetry
                    .streamed_output_bytes
                    .saturating_add(delta_bytes);
                if !contains_subslice(payload, b"\"usage\"")
                    && !contains_subslice(payload, b"\"error\"")
                {
                    return;
                }
            } else if matches!(
                ev_type,
                "response.content_part.added"
                    | "response.reasoning_summary_part.added"
                    | "response.web_search_call.in_progress"
                    | "response.file_search_call.in_progress"
                    | "response.image_generation_call.partial_image"
            ) {
                self.saw_semantic_output = true;
                if !contains_subslice(payload, b"\"usage\"")
                    && !contains_subslice(payload, b"\"error\"")
                {
                    return;
                }
            } else if !matches!(
                ev_type,
                "response.created"
                    | "response.completed"
                    | "response.done"
                    | "response.incomplete"
                    | "response.cancelled"
                    | "response.canceled"
                    | "response.failed"
                    | "error"
            ) && !contains_subslice(payload, b"\"usage\"")
                && !contains_subslice(payload, b"\"error\"")
            {
                return;
            }
        } else {
            // Non-Responses (e.g. standard Chat Completions chunk) fast-path
            if contains_subslice(payload, b"\"delta\"") {
                self.saw_semantic_output = true;
                if let Some(n) = extract_json_string_field_len_fast(payload, b"\"content\"") {
                    self.telemetry.streamed_output_bytes =
                        self.telemetry.streamed_output_bytes.saturating_add(n);
                }
            }
            if !contains_subslice(payload, b"\"usage\"") && !contains_subslice(payload, b"\"error\"")
            {
                return;
            }
        }

        let Ok(val) = serde_json::from_slice::<Value>(payload) else {
            return;
        };

        let ev_type = val.get("type").and_then(|v| v.as_str()).unwrap_or("");
        match ev_type {
            "response.created" => {
                if let Some(id) = val.pointer("/response/id").and_then(|v| v.as_str()) {
                    self.telemetry.response_id = Some(id.to_string());
                }
                if let Some(m) = val.pointer("/response/model").and_then(|v| v.as_str()) {
                    self.telemetry.upstream_model = Some(m.to_string());
                }
                if let Some(t) = val
                    .pointer("/response/service_tier")
                    .and_then(|v| v.as_str())
                {
                    self.telemetry.upstream_service_tier = Some(t.to_string());
                }
            }
            "response.completed"
            | "response.done"
            | "response.incomplete"
            | "response.cancelled"
            | "response.canceled" => {
                if ev_type == "response.incomplete" {
                    self.telemetry.incomplete = true;
                    self.telemetry.incomplete_reason = val
                        .pointer("/response/incomplete_details/reason")
                        .and_then(|v| v.as_str())
                        .map(ToString::to_string);
                }
                self.telemetry.completed = true;
                self.saw_semantic_output = true;
                if let Some(resp) = val.get("response") {
                    if let Some(id) = resp.get("id").and_then(|v| v.as_str()) {
                        self.telemetry.response_id = Some(id.to_string());
                    }
                    if let Some(m) = resp.get("model").and_then(|v| v.as_str()) {
                        self.telemetry.upstream_model = Some(m.to_string());
                    }
                    if let Some(t) = resp.get("service_tier").and_then(|v| v.as_str()) {
                        self.telemetry.upstream_service_tier = Some(t.to_string());
                    }
                    extract_usage_from_value(resp.get("usage"), &mut self.telemetry.usage);
                    self.telemetry.completed_payload = Some(resp.clone());
                }
            }
            "response.failed" | "error" => {
                self.telemetry.failed = true;
                if let Some(u) = val.pointer("/response/usage").or_else(|| val.get("usage")) {
                    extract_usage_from_value(Some(u), &mut self.telemetry.usage);
                }
                let err_obj = val
                    .pointer("/response/error")
                    .or_else(|| val.get("error"))
                    .unwrap_or(&val);
                let code = err_obj.get("code").and_then(|v| v.as_str()).unwrap_or("");
                let msg = err_obj
                    .get("message")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Upstream stream error");
                let lower_msg = msg.to_ascii_lowercase();
                self.telemetry.error_message = Some(msg.to_string());

                if code == "usage_limit_reached"
                    || code == "insufficient_quota"
                    || code == "rate_limit_exceeded"
                    || lower_msg.contains("usage_limit_reached")
                    || lower_msg.contains("insufficient_quota")
                {
                    self.telemetry.in_stream_rate_limit = true;
                    self.telemetry.retry_after_seconds = extract_retry_after_from_json(&val);
                } else if code == "server_is_overloaded"
                    || code == "model_at_capacity"
                    || code == "slow_down"
                    || lower_msg.contains("server_is_overloaded")
                    || lower_msg.contains("model_at_capacity")
                    || lower_msg.contains("currently overloaded")
                    || lower_msg.contains("overloaded")
                    || lower_msg.contains("at capacity")
                {
                    self.telemetry.in_stream_overload = true;
                    self.telemetry.retry_after_seconds = extract_retry_after_from_json(&val);
                }
                if code == "invalid_encrypted_content"
                    || lower_msg.contains("invalid_encrypted_content")
                {
                    self.telemetry.invalid_encrypted_content = true;
                }
            }
            _ => {
                if let Some(u) = val.get("usage") {
                    extract_usage_from_value(Some(u), &mut self.telemetry.usage);
                }
                if let Some(m) = val.get("model").and_then(|v| v.as_str())
                    && self.telemetry.upstream_model.is_none()
                {
                    self.telemetry.upstream_model = Some(m.to_string());
                }
                if let Some(t) = val.get("service_tier").and_then(|v| v.as_str())
                    && self.telemetry.upstream_service_tier.is_none()
                {
                    self.telemetry.upstream_service_tier = Some(t.to_string());
                }
            }
        }
    }
}

pub fn extract_usage_from_value(usage_val: Option<&Value>, out: &mut TokenUsage) {
    let Some(u) = usage_val.and_then(|v| v.as_object()) else {
        return;
    };
    // R2-227: Clamp all token fields non-negative BEFORE subtracting cached_tokens so negative cached_tokens
    // can never inflate input_tokens.
    let mut input = u
        .get("input_tokens")
        .or_else(|| u.get("prompt_tokens"))
        .and_then(|v| v.as_i64())
        .unwrap_or(0)
        .max(0);
    let output = u
        .get("output_tokens")
        .or_else(|| u.get("completion_tokens"))
        .and_then(|v| v.as_i64())
        .unwrap_or(0)
        .max(0);
    // R2-149: Embeddings responses sometimes return only `total_tokens` without `prompt_tokens`.
    if input == 0
        && output == 0
        && let Some(total) = u.get("total_tokens").and_then(|v| v.as_i64())
        && total > 0
    {
        input = total;
    }
    let cache_read = u
        .get("input_tokens_details")
        .or_else(|| u.get("prompt_tokens_details"))
        .and_then(|d| d.get("cached_tokens"))
        .and_then(|v| v.as_i64())
        .unwrap_or(0)
        .max(0);
    let cache_create = u
        .get("cache_creation_input_tokens")
        .and_then(|v| v.as_i64())
        .unwrap_or(0)
        .max(0);

    let non_cached_input = input.saturating_sub(cache_read).max(0);
    out.input_tokens = non_cached_input;
    out.output_tokens = output;
    out.cache_read_tokens = cache_read;
    out.cache_creation_tokens = cache_create;
}

/// First-Output Staging buffer with hard byte cap (`MAX_FIRST_OUTPUT_STAGE_BYTES`, R2-040).
#[derive(Default)]
pub struct FirstOutputStage {
    chunks: Vec<Bytes>,
    buffered_bytes: usize,
    pub committed: bool,
}

impl FirstOutputStage {
    /// Push a chunk into staging. Returns `false` if pushing would exceed the 4 MiB safety cap
    /// (caller should still include the chunk after flushing staged chunks to the client).
    pub fn push(&mut self, chunk: Bytes) -> bool {
        let next = self.buffered_bytes.saturating_add(chunk.len());
        self.buffered_bytes = next;
        self.chunks.push(chunk);
        next <= MAX_FIRST_OUTPUT_STAGE_BYTES
    }

    pub fn take_all(&mut self) -> Vec<Bytes> {
        self.committed = true;
        self.buffered_bytes = 0;
        std::mem::take(&mut self.chunks)
    }

    pub fn buffered_bytes(&self) -> usize {
        self.buffered_bytes
    }
}

/// Extract Codex 5h/7d rate-limit headers into JSON patch for `accounts.extra` (R2-033).
pub fn parse_codex_ratelimit_headers(headers: &http::HeaderMap) -> Option<Value> {
    let p_used = header_f64(headers, "x-codex-primary-used-percent");
    let p_reset = header_i64(headers, "x-codex-primary-reset-after-seconds");
    let p_win = header_i64(headers, "x-codex-primary-window-minutes");
    let s_used = header_f64(headers, "x-codex-secondary-used-percent");
    let s_reset = header_i64(headers, "x-codex-secondary-reset-after-seconds");
    let s_win = header_i64(headers, "x-codex-secondary-window-minutes");

    if p_used.is_none() && s_used.is_none() {
        return None;
    }

    let now = chrono::Utc::now();
    let mut map = serde_json::Map::new();
    map.insert(
        "codex_usage_updated_at".into(),
        Value::String(now.to_rfc3339()),
    );

    // R2-033: Primary window defaults to 5h (300m), secondary window defaults to 7d (10080m)
    // when `window-minutes` header is omitted; filter NaN/Inf and clamp reset_after safely.
    for (idx, (used, reset_after, win_min)) in [(p_used, p_reset, p_win), (s_used, s_reset, s_win)]
        .into_iter()
        .enumerate()
    {
        if let Some(u) = used {
            let clamped_u = u.clamp(0.0, 100.0);
            let default_mins = if idx == 0 { 300 } else { 10_080 };
            let mins = win_min
                .map(|m| m.clamp(1, 60 * 24 * 365))
                .unwrap_or(default_mins);
            let reset_ts = reset_after
                .and_then(|s| TimeDelta::try_seconds(s.clamp(0, 86_400 * 365)))
                .map(|d| (now + d).to_rfc3339());
            if mins <= 360 {
                map.insert("codex_5h_used_percent".into(), serde_json::json!(clamped_u));
                if let Some(r) = reset_ts {
                    map.insert("codex_5h_reset_at".into(), Value::String(r));
                }
            } else {
                map.insert("codex_7d_used_percent".into(), serde_json::json!(clamped_u));
                map.insert("codex_7d_window_minutes".into(), serde_json::json!(mins));
                if let Some(r) = reset_ts {
                    map.insert("codex_7d_reset_at".into(), Value::String(r));
                }
            }
        }
    }

    Some(Value::Object(map))
}

fn header_f64(headers: &http::HeaderMap, name: &str) -> Option<f64> {
    let f: f64 = headers.get(name)?.to_str().ok()?.trim().parse().ok()?;
    f.is_finite().then_some(f)
}

fn header_i64(headers: &http::HeaderMap, name: &str) -> Option<i64> {
    headers.get(name)?.to_str().ok()?.trim().parse().ok()
}

fn trim_ascii_start(mut b: &[u8]) -> &[u8] {
    while !b.is_empty() && b[0].is_ascii_whitespace() {
        b.advance(1);
    }
    b
}

fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() || haystack.len() < needle.len() {
        return false;
    }
    haystack.windows(needle.len()).any(|w| w == needle)
}

fn rfind_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).rposition(|w| w == needle)
}

fn looks_like_complete_json_object(s: &[u8]) -> bool {
    let mut depth = 0i32;
    let mut in_str = false;
    let mut escaped = false;
    for &b in s {
        if in_str {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_str = false;
            }
        } else if b == b'"' {
            in_str = true;
        } else if b == b'{' {
            depth += 1;
        } else if b == b'}' {
            depth -= 1;
            if depth < 0 {
                return false;
            }
        }
    }
    depth == 0 && !in_str
}

/// Fast zero-allocation extractor for a simple top-level JSON string field (e.g. `"type":"..."`)
/// without constructing a full `serde_json::Value` DOM (R2-037).
fn extract_json_string_field_fast<'a>(payload: &'a [u8], key: &[u8]) -> Option<&'a str> {
    // Only match at JSON depth == 1 (top-level object) so nested prompt text cannot spoof `"type"`!
    let mut depth = 0i32;
    let mut in_str = false;
    let mut escaped = false;
    let mut i = 0;
    while i < payload.len() {
        let b = payload[i];
        if in_str {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_str = false;
            }
            i += 1;
            continue;
        }
        match b {
            b'{' | b'[' => {
                depth += 1;
                i += 1;
            }
            b'}' | b']' => {
                depth -= 1;
                i += 1;
            }
            b'"' if depth == 1 && payload[i..].starts_with(key) => {
                let mut j = i + key.len();
                while j < payload.len() && payload[j].is_ascii_whitespace() {
                    j += 1;
                }
                if j < payload.len() && payload[j] == b':' {
                    j += 1;
                    while j < payload.len() && payload[j].is_ascii_whitespace() {
                        j += 1;
                    }
                    if j < payload.len() && payload[j] == b'"' {
                        let start = j + 1;
                        let mut k = start;
                        let mut esc = false;
                        while k < payload.len() {
                            if esc {
                                esc = false;
                            } else if payload[k] == b'\\' {
                                esc = true;
                            } else if payload[k] == b'"' {
                                return std::str::from_utf8(&payload[start..k]).ok();
                            }
                            k += 1;
                        }
                    }
                }
                in_str = true;
                i += 1;
            }
            b'"' => {
                in_str = true;
                i += 1;
            }
            _ => i += 1,
        }
    }
    None
}

/// Fast byte-length estimator for a JSON string field like `"delta":"..."` without allocating a DOM (R2-037).
fn extract_json_string_field_len_fast(payload: &[u8], key: &[u8]) -> Option<usize> {
    let pos = payload.windows(key.len()).position(|w| w == key)?;
    let mut j = pos + key.len();
    while j < payload.len() && payload[j].is_ascii_whitespace() {
        j += 1;
    }
    if j >= payload.len() || payload[j] != b':' {
        return None;
    }
    j += 1;
    while j < payload.len() && payload[j].is_ascii_whitespace() {
        j += 1;
    }
    if j >= payload.len() || payload[j] != b'"' {
        return None;
    }
    let start = j + 1;
    let mut k = start;
    let mut esc = false;
    while k < payload.len() {
        if esc {
            esc = false;
        } else if payload[k] == b'\\' {
            esc = true;
        } else if payload[k] == b'"' {
            return Some(k - start);
        }
        k += 1;
    }
    None
}

/// Incremental Responses API SSE -> OpenAI Chat Completions SSE (`chat.completion.chunk`) translator (R2-059, R2-123).
pub struct ResponsesToChatSseTranslator {
    model: String,
    id: String,
    created: i64,
    sent_role: bool,
    sent_finish: bool,
    sent_done: bool,
    has_tool_calls: bool,
    next_tool_index: usize,
    item_to_tool_index: std::collections::HashMap<String, usize>,
    line_buf: Vec<u8>,
    event_data: Vec<u8>,
    discarding_oversized_line: bool,
    saw_first_line: bool,
    pending_cr: bool,
}

impl ResponsesToChatSseTranslator {
    pub fn new(requested_model: String) -> Self {
        Self {
            model: requested_model,
            id: format!("chatcmpl-{}", chrono::Utc::now().timestamp_millis()),
            created: chrono::Utc::now().timestamp(),
            sent_role: false,
            sent_finish: false,
            sent_done: false,
            has_tool_calls: false,
            next_tool_index: 0,
            item_to_tool_index: std::collections::HashMap::new(),
            line_buf: Vec::with_capacity(2048),
            event_data: Vec::with_capacity(2048),
            discarding_oversized_line: false,
            saw_first_line: false,
            pending_cr: false,
        }
    }

    pub fn feed(&mut self, chunk: &[u8]) -> Vec<Bytes> {
        let mut out = Vec::new();
        for &b in chunk {
            if self.pending_cr {
                self.pending_cr = false;
                if b == b'\n' {
                    continue;
                }
            }
            if b == b'\n' || b == b'\r' {
                if b == b'\r' {
                    self.pending_cr = true;
                }
                if let Some(bytes) = self.finish_line() {
                    out.extend(bytes);
                }
            } else if !self.discarding_oversized_line {
                if self.line_buf.len() < MAX_SSE_LINE_BYTES {
                    self.line_buf.push(b);
                } else {
                    self.line_buf.clear();
                    self.discarding_oversized_line = true;
                }
            }
        }
        out
    }

    fn finish_line(&mut self) -> Option<Vec<Bytes>> {
        if self.discarding_oversized_line {
            self.saw_first_line = true;
            self.discarding_oversized_line = false;
            return None;
        }
        let line_owned = std::mem::take(&mut self.line_buf);
        let line: &[u8] = if !self.saw_first_line {
            self.saw_first_line = true;
            // R2-123: Strip leading UTF-8 BOM on the first line so arbitrary chunk splits across BOM succeed.
            line_owned
                .strip_prefix(&[0xEF, 0xBB, 0xBF])
                .unwrap_or(&line_owned)
        } else {
            &line_owned
        };
        if line.is_empty() {
            return self.dispatch_event();
        }
        if let Some(rest) = line.strip_prefix(b"data:") {
            let data = rest.strip_prefix(b" ").unwrap_or(rest);
            if !self.event_data.is_empty() && self.event_data.len() < MAX_SSE_EVENT_BYTES {
                self.event_data.push(b'\n');
            }
            if self.event_data.len().saturating_add(data.len()) <= MAX_SSE_EVENT_BYTES {
                self.event_data.extend_from_slice(data);
            }
            let trimmed = trim_ascii_start(&self.event_data);
            if trimmed.starts_with(b"{")
                && trimmed.ends_with(b"}")
                && looks_like_complete_json_object(trimmed)
            {
                return self.dispatch_event();
            }
        }
        None
    }

    fn dispatch_event(&mut self) -> Option<Vec<Bytes>> {
        if self.event_data.is_empty() {
            return None;
        }
        let payload = std::mem::take(&mut self.event_data);
        self.process_payload(&payload)
    }

    /// Finish cleanly on normal upstream EOF.
    pub fn finish(&mut self) -> Vec<Bytes> {
        self.finish_with_status(true)
    }

    /// Finish on abnormal upstream disconnect/error without fabricating `finish_reason: "stop"` (R2-059).
    pub fn finish_aborted(&mut self) -> Vec<Bytes> {
        self.finish_with_status(false)
    }

    fn finish_with_status(&mut self, normal_eof: bool) -> Vec<Bytes> {
        let mut out = Vec::new();
        if !self.discarding_oversized_line && !self.line_buf.is_empty()
            && let Some(bytes) = self.finish_line()
        {
            out.extend(bytes);
        }
        if let Some(bytes) = self.dispatch_event() {
            out.extend(bytes);
        }
        if normal_eof {
            if self.sent_role && !self.sent_finish {
                let finish_reason = if self.has_tool_calls {
                    "tool_calls"
                } else {
                    "stop"
                };
                self.sent_finish = true;
                out.push(self.format_chunk(serde_json::json!({}), Some(finish_reason), None));
            }
        } else if !self.sent_finish {
            self.sent_finish = true;
            out.push(Bytes::from(format!(
                "data: {}\n\n",
                serde_json::json!({
                    "error": {
                        "type": "upstream_error",
                        "code": "UPSTREAM_STREAM_INTERRUPTED",
                        "message": "Upstream stream closed unexpectedly before completion"
                    }
                })
            )));
        }
        if !self.sent_done {
            self.sent_done = true;
            out.push(Bytes::from_static(b"data: [DONE]\n\n"));
        }
        out
    }

    fn format_chunk(
        &self,
        delta: Value,
        finish_reason: Option<&str>,
        usage: Option<Value>,
    ) -> Bytes {
        let mut obj = serde_json::json!({
            "id": self.id,
            "object": "chat.completion.chunk",
            "created": self.created,
            "model": self.model,
            "choices": [{
                "index": 0,
                "delta": delta,
                "finish_reason": finish_reason
            }]
        });
        if let Some(u) = usage {
            obj["usage"] = u;
        }
        Bytes::from(format!("data: {}\n\n", obj))
    }

    fn process_payload(&mut self, raw_payload: &[u8]) -> Option<Vec<Bytes>> {
        let payload = trim_ascii_start(raw_payload);
        if payload.is_empty() || payload == b"[DONE]" {
            return None;
        }
        let val: Value = serde_json::from_slice(payload).ok()?;
        let ev_type = val.get("type").and_then(|v| v.as_str()).unwrap_or("");
        let mut frames = Vec::new();

        match ev_type {
            "response.created" => {
                if let Some(rid) = val.pointer("/response/id").and_then(|v| v.as_str()) {
                    self.id = rid.to_string();
                }
                if !self.sent_role {
                    self.sent_role = true;
                    frames.push(self.format_chunk(
                        serde_json::json!({ "role": "assistant", "content": "" }),
                        None,
                        None,
                    ));
                }
            }
            "response.output_text.delta" => {
                if !self.sent_role {
                    self.sent_role = true;
                    frames.push(self.format_chunk(
                        serde_json::json!({ "role": "assistant" }),
                        None,
                        None,
                    ));
                }
                if let Some(delta) = val.get("delta").and_then(|v| v.as_str()) {
                    frames.push(self.format_chunk(
                        serde_json::json!({ "content": delta }),
                        None,
                        None,
                    ));
                }
            }
            "response.refusal.delta" => {
                if !self.sent_role {
                    self.sent_role = true;
                    frames.push(self.format_chunk(
                        serde_json::json!({ "role": "assistant" }),
                        None,
                        None,
                    ));
                }
                if let Some(delta) = val.get("delta").and_then(|v| v.as_str()) {
                    frames.push(self.format_chunk(
                        serde_json::json!({ "refusal": delta }),
                        None,
                        None,
                    ));
                }
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                if !self.sent_role {
                    self.sent_role = true;
                    frames.push(self.format_chunk(
                        serde_json::json!({ "role": "assistant" }),
                        None,
                        None,
                    ));
                }
                if let Some(delta) = val.get("delta").and_then(|v| v.as_str()) {
                    frames.push(self.format_chunk(
                        serde_json::json!({ "reasoning_content": delta }),
                        None,
                        None,
                    ));
                }
            }
            "response.output_item.added" => {
                if let Some(item) = val.get("item")
                    && item.get("type").and_then(|v| v.as_str()) == Some("function_call")
                {
                    if !self.sent_role {
                        self.sent_role = true;
                        frames.push(self.format_chunk(
                            serde_json::json!({ "role": "assistant" }),
                            None,
                            None,
                        ));
                    }
                    self.has_tool_calls = true;
                    let idx = self.next_tool_index;
                    self.next_tool_index += 1;
                    if let Some(item_id) = item.get("id").and_then(|v| v.as_str()) {
                        self.item_to_tool_index.insert(item_id.to_string(), idx);
                    }
                    let call_id = item
                        .get("call_id")
                        .and_then(|v| v.as_str())
                        .unwrap_or("call_0");
                    let name = item.get("name").and_then(|v| v.as_str()).unwrap_or("");
                    // R2-059: Preserve inline arguments if present on output_item.added!
                    let inline_args = item
                        .get("arguments")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    frames.push(self.format_chunk(
                        serde_json::json!({
                            "tool_calls": [{
                                "index": idx,
                                "id": call_id,
                                "type": "function",
                                "function": { "name": name, "arguments": inline_args }
                            }]
                        }),
                        None,
                        None,
                    ));
                }
            }
            "response.function_call_arguments.delta" => {
                let idx = val
                    .get("item_id")
                    .and_then(|v| v.as_str())
                    .and_then(|id| self.item_to_tool_index.get(id).copied())
                    .unwrap_or_else(|| self.next_tool_index.saturating_sub(1));
                if let Some(delta) = val.get("delta").and_then(|v| v.as_str()) {
                    frames.push(self.format_chunk(
                        serde_json::json!({
                            "tool_calls": [{
                                "index": idx,
                                "function": { "arguments": delta }
                            }]
                        }),
                        None,
                        None,
                    ));
                }
            }
            "response.completed"
            | "response.done"
            | "response.incomplete"
            | "response.cancelled"
            | "response.canceled" => {
                // R2-059: Deduplicate terminal finish frames
                if !self.sent_finish {
                    let finish_reason = if self.has_tool_calls {
                        "tool_calls"
                    } else if ev_type == "response.incomplete" {
                        if val
                            .pointer("/response/incomplete_details/reason")
                            .and_then(|v| v.as_str())
                            == Some("content_filter")
                        {
                            "content_filter"
                        } else {
                            "length"
                        }
                    } else {
                        "stop"
                    };
                    let usage = val.pointer("/response/usage").map(|u| {
                        let pt = u.get("input_tokens").and_then(|v| v.as_i64()).unwrap_or(0);
                        let ct = u.get("output_tokens").and_then(|v| v.as_i64()).unwrap_or(0);
                        let cached = u
                            .pointer("/input_tokens_details/cached_tokens")
                            .and_then(|v| v.as_i64())
                            .unwrap_or(0);
                        let reasoning = u
                            .pointer("/output_tokens_details/reasoning_tokens")
                            .and_then(|v| v.as_i64())
                            .unwrap_or(0);
                        serde_json::json!({
                            "prompt_tokens": pt,
                            "completion_tokens": ct,
                            "total_tokens": pt + ct,
                            "prompt_tokens_details": { "cached_tokens": cached },
                            "completion_tokens_details": { "reasoning_tokens": reasoning }
                        })
                    });
                    self.sent_finish = true;
                    frames.push(self.format_chunk(serde_json::json!({}), Some(finish_reason), usage));
                }
                if !self.sent_done {
                    self.sent_done = true;
                    frames.push(Bytes::from_static(b"data: [DONE]\n\n"));
                }
            }
            "response.failed" | "error" => {
                if !self.sent_finish {
                    self.sent_finish = true;
                    let err_obj = val
                        .get("error")
                        .or_else(|| val.pointer("/response/error"))
                        .cloned()
                        .unwrap_or_else(|| {
                            serde_json::json!({
                                "type": "upstream_error",
                                "message": "Upstream stream failed"
                            })
                        });
                    frames.push(Bytes::from(format!(
                        "data: {}\n\n",
                        serde_json::json!({ "error": err_obj })
                    )));
                }
                if !self.sent_done {
                    self.sent_done = true;
                    frames.push(Bytes::from_static(b"data: [DONE]\n\n"));
                }
            }
            _ => {}
        }

        if frames.is_empty() {
            None
        } else {
            Some(frames)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sse_inspector_detects_in_stream_overload_before_first_output() {
        let mut insp = SseFrameInspector::new();
        insp.feed(b"event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_1\",\"model\":\"gpt-6.3-astra\"}}\n\n");
        assert!(!insp.saw_semantic_output);
        insp.feed(b"event: error\ndata: {\"type\":\"error\",\"error\":{\"code\":\"server_is_overloaded\",\"message\":\"Our servers are currently overloaded\",\"retry_after\":305}}\n\n");
        assert!(!insp.saw_semantic_output);
        assert!(insp.telemetry.in_stream_overload);
        assert_eq!(insp.telemetry.retry_after_seconds, Some(305));
    }

    #[test]
    fn test_sse_inspector_does_not_misclassify_created_containing_delta_text() {
        // R2-037: prompt echoed inside response.created containing "delta": must NOT hide response_id
        let mut insp = SseFrameInspector::new();
        insp.feed(b"data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_keep\",\"model\":\"gpt-5.4\",\"instructions\":\"mention output_text.delta and \\\"delta\\\": here\"}}\n\n");
        assert!(!insp.saw_semantic_output);
        assert_eq!(insp.telemetry.response_id.as_deref(), Some("resp_keep"));
    }

    #[test]
    fn test_sse_inspector_handles_bom_multiline_and_eof_without_newline() {
        // R2-123: UTF-8 BOM + multi-line data: + trailing EOF without \n
        let mut insp = SseFrameInspector::new();
        insp.feed(b"\xEF\xBB\xBFdata: {\"type\":\"response.created\",\ndata: \"response\":{\"id\":\"resp_bom\"}}\n\ndata: {\"type\":\"error\",\"error\":{\"code\":\"server_is_overloaded\",\"message\":\"overloaded\"}}");
        insp.finish();
        assert_eq!(insp.telemetry.response_id.as_deref(), Some("resp_bom"));
        assert!(insp.telemetry.in_stream_overload);
    }

    #[test]
    fn test_sse_inspector_extracts_completed_usage() {
        let mut insp = SseFrameInspector::new();
        insp.feed(b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"Hello\"}\n\n");
        assert!(insp.saw_semantic_output);
        insp.feed(b"data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_2\",\"usage\":{\"input_tokens\":1000,\"output_tokens\":250,\"input_tokens_details\":{\"cached_tokens\":800}}}}\n\n");
        assert!(insp.telemetry.completed);
        assert_eq!(insp.telemetry.usage.input_tokens, 200);
        assert_eq!(insp.telemetry.usage.cache_read_tokens, 800);
        assert_eq!(insp.telemetry.usage.output_tokens, 250);
    }

    #[test]
    fn test_negative_cached_tokens_cannot_inflate_input_tokens() {
        let mut u = TokenUsage::default();
        let v = serde_json::json!({
            "input_tokens": 100,
            "output_tokens": 20,
            "input_tokens_details": { "cached_tokens": -500 }
        });
        extract_usage_from_value(Some(&v), &mut u);
        assert_eq!(u.input_tokens, 100);
        assert_eq!(u.cache_read_tokens, 0);
    }

    #[test]
    fn test_codex_ratelimit_headers_secondary_defaults_to_7d() {
        let mut h = http::HeaderMap::new();
        h.insert("x-codex-primary-used-percent", "12.5".parse().unwrap());
        h.insert("x-codex-secondary-used-percent", "45.0".parse().unwrap());
        let patch = parse_codex_ratelimit_headers(&h).unwrap();
        assert_eq!(patch["codex_5h_used_percent"], 12.5);
        assert_eq!(patch["codex_7d_used_percent"], 45.0);
        assert_eq!(patch["codex_7d_window_minutes"], 10_080);
    }

    #[test]
    fn test_responses_to_chat_sse_translator_text_and_tools() {
        let mut tr = ResponsesToChatSseTranslator::new("gpt-6.3-astra".into());
        let mut chunks = Vec::new();
        chunks.extend(tr.feed(b"data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_chat_1\"}}\n\n"));
        chunks.extend(tr.feed(b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"Hi\"}\n\n"));
        chunks.extend(tr.feed(b"data: {\"type\":\"response.output_item.added\",\"item\":{\"id\":\"fc_1\",\"type\":\"function_call\",\"call_id\":\"call_abc\",\"name\":\"get_weather\"}}\n\n"));
        chunks.extend(tr.feed(b"data: {\"type\":\"response.function_call_arguments.delta\",\"item_id\":\"fc_1\",\"delta\":\"{\\\"city\\\":\\\"HZ\\\"}\"}\n\n"));
        chunks.extend(tr.feed(b"data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":10,\"output_tokens\":5}}}\n\n"));
        chunks.extend(tr.finish());

        let combined: String = chunks
            .iter()
            .map(|b| String::from_utf8_lossy(b).into_owned())
            .collect();
        assert!(combined.contains("\"object\":\"chat.completion.chunk\""));
        assert!(combined.contains("\"content\":\"Hi\""));
        assert!(combined.contains("\"name\":\"get_weather\""));
        assert!(combined.contains("\"finish_reason\":\"tool_calls\""));
        assert!(combined.contains("data: [DONE]\n\n"));
    }

    #[test]
    fn test_sse_inspector_bills_incomplete_and_failed_with_usage_and_detects_capacity() {
        let mut inc = SseFrameInspector::new();
        inc.feed(b"data: {\"type\":\"response.incomplete\",\"response\":{\"id\":\"resp_inc\",\"usage\":{\"input_tokens\":500,\"output_tokens\":128}}}\n\n");
        inc.finish();
        assert!(inc.telemetry.incomplete);
        assert_eq!(inc.telemetry.usage.input_tokens, 500);
        assert_eq!(inc.telemetry.usage.output_tokens, 128);

        let mut cap = SseFrameInspector::new();
        cap.feed(b"data: {\"type\":\"response.failed\",\"response\":{\"id\":\"resp_cap\",\"usage\":{\"input_tokens\":300,\"output_tokens\":20},\"error\":{\"code\":\"model_at_capacity\",\"message\":\"Model at capacity\"}}}\n\n");
        cap.finish();
        assert!(cap.telemetry.failed);
        assert!(cap.telemetry.in_stream_overload);
        assert_eq!(cap.telemetry.usage.input_tokens, 300);
        assert_eq!(cap.telemetry.usage.output_tokens, 20);
    }

    #[test]
    fn test_sse_inspector_be02_semantic_tool_events_and_precommit_failover_guard() {
        // 1. All 6 newly recognized semantic output / tool delta events mark saw_semantic_output = true
        for (ev, expect_bytes) in [
            (
                r#"{"type":"response.custom_tool_call_input.delta","delta":"*** Begin Patch\n"}"#,
                true,
            ),
            (
                r#"{"type":"response.mcp_call_arguments.delta","delta":"{\"q\":\"rust\"}"}"#,
                true,
            ),
            (
                r#"{"type":"response.reasoning_summary_part.added","part":{"type":"summary_text","text":""}}"#,
                false,
            ),
            (
                r#"{"type":"response.web_search_call.in_progress","item_id":"ws_1"}"#,
                false,
            ),
            (
                r#"{"type":"response.file_search_call.in_progress","item_id":"fs_1"}"#,
                false,
            ),
            (
                r#"{"type":"response.image_generation_call.partial_image","partial_image_b64":"AAAA"}"#,
                false,
            ),
        ] {
            let mut insp = SseFrameInspector::new();
            insp.feed(format!("data: {ev}\n\n").as_bytes());
            assert!(
                insp.saw_semantic_output,
                "BE-02: event must mark saw_semantic_output=true: {ev}"
            );
            if expect_bytes {
                assert!(
                    insp.telemetry.streamed_output_bytes > 0,
                    "BE-02: delta event must accumulate streamed_output_bytes: {ev}"
                );
            }
        }

        // 2. Lifecycle & empty reasoning placeholders MUST stay saw_semantic_output = false
        //    so pre-commit in-stream rate-limit / overload failover continues to work!
        let mut insp = SseFrameInspector::new();
        insp.feed(b"data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_guard\"}}\n\n");
        insp.feed(b"data: {\"type\":\"response.in_progress\",\"response\":{\"id\":\"resp_guard\",\"status\":\"in_progress\"}}\n\n");
        insp.feed(b"data: {\"type\":\"response.output_item.added\",\"item\":{\"id\":\"rs_1\",\"type\":\"reasoning\",\"summary\":[]}}\n\n");
        assert!(
            !insp.saw_semantic_output,
            "BE-02: created/in_progress/empty reasoning placeholder must NOT commit stream before failover"
        );
        insp.feed(b"data: {\"type\":\"error\",\"error\":{\"code\":\"server_is_overloaded\",\"message\":\"overloaded\"}}\n\n");
        assert!(!insp.saw_semantic_output);
        assert!(insp.telemetry.in_stream_overload);
    }
}

#[cfg(test)]
#[path = "tests/sse_tests.rs"]
mod exhaustive_tests;
