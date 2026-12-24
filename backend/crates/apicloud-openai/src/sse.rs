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
    pub completed_payload: Option<Value>,
    pub in_stream_overload: bool,
    pub retry_after_seconds: Option<u64>,
    pub invalid_encrypted_content: bool,
    pub error_message: Option<String>,
}

/// Zero-copy `BytesMut` + `memchr` SSE line scanner.
/// Passes raw chunks untouched without per-line `String` allocations; inspects JSON
/// ONLY when lines carry lifecycle/terminal events (`response.created`, `response.completed`,
/// `response.failed`, `error`, or `"usage"`).
pub struct SseFrameInspector {
    buf: BytesMut,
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
            telemetry: SseTelemetry::default(),
            saw_semantic_output: false,
        }
    }

    pub fn feed(&mut self, chunk: &[u8]) {
        self.buf.extend_from_slice(chunk);
        while let Some(pos) = memchr(b'\n', &self.buf) {
            let line = self.buf.split_to(pos + 1);
            self.inspect_line(&line);
        }
    }

    pub fn finish(&mut self) {
        if !self.buf.is_empty() {
            let rem = self.buf.split();
            self.inspect_line(&rem);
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

        // Fast-path byte checks before parsing JSON
        if contains_subslice(payload, b"output_text.delta")
            || contains_subslice(payload, b"function_call_arguments.delta")
            || contains_subslice(payload, b"content_part.added")
            || contains_subslice(payload, b"\"delta\":")
        {
            self.saw_semantic_output = true;
            // Only parse JSON if this delta also happens to contain usage/error
            if !contains_subslice(payload, b"\"usage\"") && !contains_subslice(payload, b"\"error\"")
            {
                return;
            }
        }

        let interesting = contains_subslice(payload, b"response.created")
            || contains_subslice(payload, b"response.completed")
            || contains_subslice(payload, b"response.failed")
            || contains_subslice(payload, b"\"type\":\"error\"")
            || contains_subslice(payload, b"\"type\": \"error\"")
            || contains_subslice(payload, b"server_is_overloaded")
            || contains_subslice(payload, b"slow_down")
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
            "response.completed" => {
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
                let err_obj = val
                    .pointer("/response/error")
                    .or_else(|| val.get("error"))
                    .unwrap_or(&val);
                let code = err_obj.get("code").and_then(|v| v.as_str()).unwrap_or("");
                let msg = err_obj
                    .get("message")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Upstream stream error");
                self.telemetry.error_message = Some(msg.to_string());

                if code == "server_is_overloaded"
                    || code == "slow_down"
                    || code == "rate_limit_exceeded"
                    || msg.contains("server_is_overloaded")
                    || msg.contains("overloaded")
                {
                    self.telemetry.in_stream_overload = true;
                    self.telemetry.retry_after_seconds = err_obj
                        .get("retry_after")
                        .and_then(|v| v.as_u64().or_else(|| v.as_f64().map(|f| f.ceil() as u64)));
                }
                if code == "invalid_encrypted_content" || msg.contains("invalid_encrypted_content")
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
}
