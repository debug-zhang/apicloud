use crate::upstream_error::extract_retry_after_from_json;
use apicloud_core::billing::TokenUsage;
use bytes::{Buf, Bytes, BytesMut};
use memchr::memchr;
use serde_json::Value;

#[derive(Debug, Clone, Default)]
pub struct SseTelemetry {
    pub response_id: Option<String>,
    pub upstream_model: Option<String>,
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

const MAX_SSE_LINE_BYTES: usize = 2 * 1024 * 1024; // 2 MiB per-line OOM guard (F-069)

/// Zero-copy `BytesMut` + `memchr` SSE line scanner.
/// Passes raw chunks untouched without per-line `String` allocations; inspects JSON
/// ONLY when lines carry lifecycle/terminal events (`response.created`, `response.completed`,
/// `response.failed`, `error`, or `"usage"`).
pub struct SseFrameInspector {
    buf: BytesMut,
    discarding_oversized_line: bool,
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
            buf: BytesMut::with_capacity(4096),
            discarding_oversized_line: false,
            telemetry: SseTelemetry::default(),
            saw_semantic_output: false,
        }
    }

    pub fn feed(&mut self, chunk: &[u8]) {
        let mut slice = chunk;
        while !slice.is_empty() {
            if self.discarding_oversized_line {
                if let Some(pos) = memchr(b'\n', slice) {
                    self.discarding_oversized_line = false;
                    slice = &slice[pos + 1..];
                } else {
                    return;
                }
            }
            if let Some(pos) = memchr(b'\n', slice) {
                let seg = &slice[..=pos];
                if self.buf.len() + seg.len() <= MAX_SSE_LINE_BYTES {
                    self.buf.extend_from_slice(seg);
                    let line = self.buf.split();
                    self.inspect_line(&line);
                } else {
                    self.buf.clear();
                }
                slice = &slice[pos + 1..];
            } else {
                if self.buf.len() + slice.len() > MAX_SSE_LINE_BYTES {
                    self.buf.clear();
                    self.discarding_oversized_line = true;
                } else {
                    self.buf.extend_from_slice(slice);
                }
                return;
            }
        }
    }

    pub fn finish(&mut self) {
        if !self.discarding_oversized_line && !self.buf.is_empty() {
            let rem = self.buf.split();
            self.inspect_line(&rem);
        }
        // Fallback output-token estimate ONLY when upstream aborted before terminal completion usage (GW-08 / #7241)
        if !self.telemetry.completed
            && self.telemetry.usage.output_tokens == 0
            && self.telemetry.streamed_output_bytes > 0
        {
            self.telemetry.usage.output_tokens =
                ((self.telemetry.streamed_output_bytes as f64) / 4.0).ceil() as i64;
        }
    }

    fn inspect_line(&mut self, raw_line: &[u8]) {
        let mut line = raw_line;
        while line.ends_with(b"\n") || line.ends_with(b"\r") {
            line = &line[..line.len() - 1];
        }
        let Some(data) = line.strip_prefix(b"data:") else {
            return;
        };
        let payload = trim_ascii_start(data);
        if payload.is_empty() || payload == b"[DONE]" {
            return;
        }

        // Fast-path byte checks before parsing JSON (include reasoning & refusal deltas for accurate FRT #8658)
        let is_delta_payload = contains_subslice(payload, b"output_text.delta")
            || contains_subslice(payload, b"function_call_arguments.delta")
            || contains_subslice(payload, b"reasoning_summary_text.delta")
            || contains_subslice(payload, b"reasoning_text.delta")
            || contains_subslice(payload, b"refusal.delta")
            || contains_subslice(payload, b"\"delta\":");
        if is_delta_payload || contains_subslice(payload, b"content_part.added") {
            self.saw_semantic_output = true;
            // Only estimate fallback output bytes from actual delta frames (not content_part.added metadata) (CR-B-08).
            if is_delta_payload {
                let delta_bytes = serde_json::from_slice::<Value>(payload)
                    .ok()
                    .and_then(|v| v.get("delta").and_then(|d| d.as_str()).map(|s| s.len()))
                    .unwrap_or_else(|| payload.len().saturating_sub(80))
                    .min(4096);
                self.telemetry.streamed_output_bytes = self
                    .telemetry
                    .streamed_output_bytes
                    .saturating_add(delta_bytes);
            }
            // Only parse JSON if this delta also happens to contain usage/error
            if !contains_subslice(payload, b"\"usage\"") && !contains_subslice(payload, b"\"error\"")
            {
                return;
            }
        }

        let interesting = contains_subslice(payload, b"response.created")
            || contains_subslice(payload, b"response.completed")
            || contains_subslice(payload, b"response.done")
            || contains_subslice(payload, b"response.incomplete")
            || contains_subslice(payload, b"response.cancelled")
            || contains_subslice(payload, b"response.canceled")
            || contains_subslice(payload, b"response.failed")
            || contains_subslice(payload, b"\"type\":\"error\"")
            || contains_subslice(payload, b"\"type\": \"error\"")
            || contains_subslice(payload, b"server_is_overloaded")
            || contains_subslice(payload, b"model_at_capacity")
            || contains_subslice(payload, b"slow_down")
            || contains_subslice(payload, b"usage_limit_reached")
            || contains_subslice(payload, b"insufficient_quota")
            || contains_subslice(payload, b"rate_limit_exceeded")
            || contains_subslice(payload, b"invalid_encrypted_content")
            || contains_subslice(payload, b"\"usage\"");

        if !interesting {
            return;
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
            }
            "response.completed" | "response.done" | "response.incomplete" | "response.cancelled" | "response.canceled" => {
                if ev_type == "response.incomplete" {
                    self.telemetry.incomplete = true;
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
                    extract_usage_from_value(resp.get("usage"), &mut self.telemetry.usage);
                    self.telemetry.completed_payload = Some(resp.clone());
                }
            }
            "response.failed" | "error" => {
                self.telemetry.failed = true;
                // Settle upstream usage even when a generation fails mid-way (new-api d59561fd)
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
                if code == "invalid_encrypted_content" || lower_msg.contains("invalid_encrypted_content")
                {
                    self.telemetry.invalid_encrypted_content = true;
                }
            }
            _ => {
                // Standard Chat Completions chunk with usage
                if let Some(u) = val.get("usage") {
                    extract_usage_from_value(Some(u), &mut self.telemetry.usage);
                }
            }
        }
    }
}

pub fn extract_usage_from_value(usage_val: Option<&Value>, out: &mut TokenUsage) {
    let Some(u) = usage_val.and_then(|v| v.as_object()) else {
        return;
    };
    let input = u
        .get("input_tokens")
        .or_else(|| u.get("prompt_tokens"))
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let output = u
        .get("output_tokens")
        .or_else(|| u.get("completion_tokens"))
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let cache_read = u
        .get("input_tokens_details")
        .or_else(|| u.get("prompt_tokens_details"))
        .and_then(|d| d.get("cached_tokens"))
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let cache_create = u
        .get("cache_creation_input_tokens")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);

    // OpenAI reports `input_tokens` inclusive of `cached_tokens`; separate non-cached input cleanly
    let non_cached_input = input.saturating_sub(cache_read).max(0);
    out.input_tokens = non_cached_input;
    out.output_tokens = output.max(0);
    out.cache_read_tokens = cache_read.max(0);
    out.cache_creation_tokens = cache_create.max(0);
}

/// First-Output Staging buffer: holds pre-output SSE chunks (`response.created`, `response.in_progress`)
/// until first semantic delta arrives. If `server_is_overloaded` fires before first output,
/// the buffer is simply discarded and the gateway fails over cleanly with zero client error!
#[derive(Default)]
pub struct FirstOutputStage {
    chunks: Vec<Bytes>,
    buffered_bytes: usize,
    pub committed: bool,
}

impl FirstOutputStage {
    pub fn push(&mut self, chunk: Bytes) {
        self.buffered_bytes += chunk.len();
        self.chunks.push(chunk);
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

/// Extract Codex 5h/7d rate-limit headers from upstream response headers into JSON patch for `accounts.extra`.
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

    for (used, reset_after, win_min) in [(p_used, p_reset, p_win), (s_used, s_reset, s_win)] {
        if let Some(u) = used {
            let mins = win_min.unwrap_or(300);
            let reset_ts = reset_after
                .map(|s| (now + chrono::Duration::seconds(s)).to_rfc3339());
            if mins <= 360 {
                map.insert("codex_5h_used_percent".into(), serde_json::json!(u));
                if let Some(r) = reset_ts {
                    map.insert("codex_5h_reset_at".into(), Value::String(r));
                }
            } else {
                map.insert("codex_7d_used_percent".into(), serde_json::json!(u));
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
    headers.get(name)?.to_str().ok()?.trim().parse().ok()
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

/// Incremental Responses API SSE -> OpenAI Chat Completions SSE (`chat.completion.chunk`) translator.
/// Handles text deltas, function/tool call deltas, finish_reason (`stop` / `tool_calls` / `length`),
/// usage telemetry, and trailing `data: [DONE]\n\n`.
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
    discarding_oversized_line: bool,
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
            discarding_oversized_line: false,
        }
    }

    pub fn feed(&mut self, chunk: &[u8]) -> Vec<Bytes> {
        let mut out = Vec::new();
        for &b in chunk {
            if b == b'\n' {
                if !self.discarding_oversized_line
                    && let Some(bytes) = self.process_line()
                {
                    out.extend(bytes);
                }
                self.line_buf.clear();
                self.discarding_oversized_line = false;
            } else if b != b'\r' && !self.discarding_oversized_line {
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

    pub fn finish(&mut self) -> Vec<Bytes> {
        let mut out = Vec::new();
        if !self.discarding_oversized_line && !self.line_buf.is_empty() {
            if let Some(bytes) = self.process_line() {
                out.extend(bytes);
            }
            self.line_buf.clear();
        }
        if self.sent_role && !self.sent_finish {
            let finish_reason = if self.has_tool_calls {
                "tool_calls"
            } else {
                "stop"
            };
            self.sent_finish = true;
            out.push(self.format_chunk(serde_json::json!({}), Some(finish_reason), None));
        }
        if !self.sent_done {
            self.sent_done = true;
            out.push(Bytes::from_static(b"data: [DONE]\n\n"));
        }
        out
    }

    fn format_chunk(&self, delta: Value, finish_reason: Option<&str>, usage: Option<Value>) -> Bytes {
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

    fn process_line(&mut self) -> Option<Vec<Bytes>> {
        let trimmed = trim_ascii_start(&self.line_buf);
        if !trimmed.starts_with(b"data:") {
            return None;
        }
        let payload = trim_ascii_start(&trimmed[5..]);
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
                    frames.push(self.format_chunk(serde_json::json!({ "role": "assistant", "content": "" }), None, None));
                }
            }
            "response.output_text.delta" => {
                if !self.sent_role {
                    self.sent_role = true;
                    frames.push(self.format_chunk(serde_json::json!({ "role": "assistant" }), None, None));
                }
                if let Some(delta) = val.get("delta").and_then(|v| v.as_str()) {
                    frames.push(self.format_chunk(serde_json::json!({ "content": delta }), None, None));
                }
            }
            "response.refusal.delta" => {
                if !self.sent_role {
                    self.sent_role = true;
                    frames.push(self.format_chunk(serde_json::json!({ "role": "assistant" }), None, None));
                }
                if let Some(delta) = val.get("delta").and_then(|v| v.as_str()) {
                    frames.push(self.format_chunk(serde_json::json!({ "refusal": delta }), None, None));
                }
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                if !self.sent_role {
                    self.sent_role = true;
                    frames.push(self.format_chunk(serde_json::json!({ "role": "assistant" }), None, None));
                }
                if let Some(delta) = val.get("delta").and_then(|v| v.as_str()) {
                    frames.push(self.format_chunk(serde_json::json!({ "reasoning_content": delta }), None, None));
                }
            }
            "response.output_item.added" => {
                if let Some(item) = val.get("item")
                    && item.get("type").and_then(|v| v.as_str()) == Some("function_call")
                {
                    if !self.sent_role {
                        self.sent_role = true;
                        frames.push(self.format_chunk(serde_json::json!({ "role": "assistant" }), None, None));
                    }
                    self.has_tool_calls = true;
                    let idx = self.next_tool_index;
                    self.next_tool_index += 1;
                    if let Some(item_id) = item.get("id").and_then(|v| v.as_str()) {
                        self.item_to_tool_index.insert(item_id.to_string(), idx);
                    }
                    let call_id = item.get("call_id").and_then(|v| v.as_str()).unwrap_or("call_0");
                    let name = item.get("name").and_then(|v| v.as_str()).unwrap_or("");
                    frames.push(self.format_chunk(
                        serde_json::json!({
                            "tool_calls": [{
                                "index": idx,
                                "id": call_id,
                                "type": "function",
                                "function": { "name": name, "arguments": "" }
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
            "response.completed" | "response.done" | "response.incomplete" | "response.cancelled" | "response.canceled" => {
                let finish_reason = if self.has_tool_calls {
                    "tool_calls"
                } else if ev_type == "response.incomplete" {
                    "length"
                } else {
                    "stop"
                };
                let usage = val.pointer("/response/usage").map(|u| {
                    let pt = u.get("input_tokens").and_then(|v| v.as_i64()).unwrap_or(0);
                    let ct = u.get("output_tokens").and_then(|v| v.as_i64()).unwrap_or(0);
                    let cached = u.pointer("/input_tokens_details/cached_tokens").and_then(|v| v.as_i64()).unwrap_or(0);
                    serde_json::json!({
                        "prompt_tokens": pt,
                        "completion_tokens": ct,
                        "total_tokens": pt + ct,
                        "prompt_tokens_details": { "cached_tokens": cached }
                    })
                });
                self.sent_finish = true;
                frames.push(self.format_chunk(serde_json::json!({}), Some(finish_reason), usage));
                if !self.sent_done {
                    self.sent_done = true;
                    frames.push(Bytes::from_static(b"data: [DONE]\n\n"));
                }
            }
            "response.failed" | "error" => {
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
                if !self.sent_done {
                    self.sent_done = true;
                    frames.push(Bytes::from_static(b"data: [DONE]\n\n"));
                }
            }
            _ => {}
        }

        if frames.is_empty() { None } else { Some(frames) }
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
    fn test_responses_to_chat_sse_translator_text_and_tools() {
        let mut tr = ResponsesToChatSseTranslator::new("gpt-6.3-astra".into());
        let mut chunks = Vec::new();
        chunks.extend(tr.feed(b"data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_chat_1\"}}\n\n"));
        chunks.extend(tr.feed(b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"Hi\"}\n\n"));
        chunks.extend(tr.feed(b"data: {\"type\":\"response.output_item.added\",\"item\":{\"id\":\"fc_1\",\"type\":\"function_call\",\"call_id\":\"call_abc\",\"name\":\"get_weather\"}}\n\n"));
        chunks.extend(tr.feed(b"data: {\"type\":\"response.function_call_arguments.delta\",\"item_id\":\"fc_1\",\"delta\":\"{\\\"city\\\":\\\"HZ\\\"}\"}\n\n"));
        chunks.extend(tr.feed(b"data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":10,\"output_tokens\":5}}}\n\n"));
        chunks.extend(tr.finish());

        let combined: String = chunks.iter().map(|b| String::from_utf8_lossy(b).into_owned()).collect();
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
}
