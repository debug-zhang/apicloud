use crate::upstream_error::extract_retry_after_from_json;
use apicloud_core::billing::TokenUsage;
use bytes::{Buf, Bytes, BytesMut};
use chrono::TimeDelta;
use serde_json::Value;

/// Single source of truth for true semantic content/tool delta event types shared by SSE and WS.
pub fn is_semantic_delta_event_type(ev_type: &str) -> bool {
    matches!(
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
    )
}

/// Single source of truth for OpenAI `response.metadata` safety-buffering events shared by SSE and WS.
pub fn is_safety_buffering_metadata_event(val: &Value) -> bool {
    let meta_type = val
        .pointer("/metadata/type")
        .and_then(Value::as_str)
        .unwrap_or("");
    let has_non_empty_top = val.get("safety_buffering").is_some_and(|v| match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::String(s) => !s.trim().is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
        Value::Number(_) => true,
    });
    matches!(meta_type, "safety_buffering" | "safety_buffering_released") || has_non_empty_top
}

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
    pub in_stream_capacity_shed: bool,
    pub in_stream_overload: bool,
    pub in_stream_rate_limit: bool,
    pub saw_safety_buffering: bool,
    /// True once upstream emits post-creation progress lifecycle frames (`response.in_progress`
    /// or `response.output_item.added`), enabling fast progressive staging commit
    /// after a short fault-observation grace window without blocking pre-output failover.
    pub saw_progress_lifecycle: bool,
    pub retry_after_seconds: Option<u64>,
    pub invalid_encrypted_content: bool,
    pub error_message: Option<String>,
    pub failed_error_code: Option<String>,
    pub failed_error_type: Option<String>,
    /// Deduplicated SSE event `type` names seen in this stream (capped at 10).
    pub seen_event_types: Vec<String>,
    /// Count of parsed event frames inspected in this stream.
    pub staged_event_count: u32,
    /// Accumulated streamed output bytes for fallback output token estimation if upstream drops before terminal usage.
    pub streamed_output_bytes: usize,
    /// True when the upstream SSE stream emitted a `data: [DONE]` sentinel.
    pub saw_done_sentinel: bool,
    /// Preview of non-SSE plain text received before any `data:` event (char-safe, max 512 chars).
    pub non_event_preview: String,
}

const MAX_SSE_LINE_BYTES: usize = 8 * 1024 * 1024; // 8 MiB per-line cap (R2-036)
const MAX_SSE_EVENT_BYTES: usize = 8 * 1024 * 1024; // 8 MiB multi-line data buffer cap
pub const MAX_FIRST_OUTPUT_STAGE_BYTES: usize = 4 * 1024 * 1024; // 4 MiB staging cap (R2-040)

/// Active non-delta progress event types indicating upstream substantive work has started
/// (commit stream / `saw_semantic_output = true`), shared across SSE and WebSocket channels.
pub const ACTIVE_PROGRESS_EVENT_TYPES: &[&str] = &[
    "response.content_part.added",
    "response.reasoning_summary_part.added",
    "response.web_search_call.in_progress",
    "response.file_search_call.in_progress",
    "response.image_generation_call.partial_image",
    "response.compaction.compacting",
    "response.compaction.completed",
    "response.compaction.done",
    "response.code_interpreter_call.in_progress",
    "response.code_interpreter_call.interpreting",
    "response.mcp_call.in_progress",
];

/// Returns `true` when `ev_type` is a recognized active non-delta progress event.
pub fn is_active_progress_event_type(ev_type: &str) -> bool {
    ACTIVE_PROGRESS_EVENT_TYPES.contains(&ev_type)
}

/// WHATWG EventSource-compliant streaming SSE inspector (R2-036, R2-037, R2-123):
/// - Strips leading UTF-8 BOM
/// - Handles `\r\n`, `\n`, and standalone `\r` line endings
/// - Accumulates multi-line `data:` blocks and dispatches on blank lines (and EOF)
/// - Uses lightweight exact `"type"` extraction for delta frames without full DOM allocation per delta
/// - Salvages `"usage"` tail snippets even if a single `response.completed` line exceeds 8 MiB
pub struct SseFrameInspector {
    line_buf: Vec<u8>,
    event_data: Vec<u8>,
    discarding_oversized_line: bool,
    oversized_tail: Vec<u8>,
    saw_first_line: bool,
    saw_any_data_line: bool,
    pending_cr: bool,
    non_event_preview_chars: usize,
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
            line_buf: Vec::with_capacity(4096),
            event_data: Vec::with_capacity(4096),
            discarding_oversized_line: false,
            oversized_tail: Vec::new(),
            saw_first_line: false,
            saw_any_data_line: false,
            pending_cr: false,
            non_event_preview_chars: 0,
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
        let should_dispatch = {
            let line: &[u8] = if !self.saw_first_line {
                self.saw_first_line = true;
                // R2-123: Strip leading UTF-8 BOM on the first line so empty leading chunks or
                // 1-2 byte splits across the 3-byte BOM sequence never drop the first SSE event.
                self.line_buf
                    .strip_prefix(&[0xEF, 0xBB, 0xBF])
                    .unwrap_or(&self.line_buf)
            } else {
                &self.line_buf
            };
            if line.is_empty() {
                // Blank line dispatches accumulated multi-line `data:` event
                true
            } else if let Some(rest) = line.strip_prefix(b"data:") {
                self.saw_any_data_line = true;
                // WHATWG EventSource: strip single optional leading ASCII space after `data:`
                let data = rest.strip_prefix(b" ").unwrap_or(rest);
                if !self.event_data.is_empty() && self.event_data.len() < MAX_SSE_EVENT_BYTES {
                    self.event_data.push(b'\n');
                }
                if self.event_data.len().saturating_add(data.len()) <= MAX_SSE_EVENT_BYTES {
                    self.event_data.extend_from_slice(data);
                }
                // Fast dispatch when a single complete JSON object line or `[DONE]` sentinel is received
                // without waiting for a trailing blank line in case upstream omits `\n\n` before EOF.
                let trimmed = trim_ascii_start(&self.event_data);
                trimmed == b"[DONE]"
                    || (trimmed.starts_with(b"{")
                        && trimmed.ends_with(b"}")
                        && trimmed.len() >= 2
                        && looks_like_complete_json_object(trimmed))
            } else {
                // Capture bounded plain-text preview only for non-SSE streams before any `data:` event.
                if !self.saw_any_data_line
                    && self.telemetry.staged_event_count == 0
                    && !line.starts_with(b"event:")
                    && !line.starts_with(b"id:")
                    && !line.starts_with(b"retry:")
                    && !line.starts_with(b":")
                {
                    let existing_chars = self.non_event_preview_chars;
                    if existing_chars < 512 {
                        let rem_budget = 512 - existing_chars;
                        let trimmed_bytes = line.trim_ascii();
                        if !trimmed_bytes.is_empty() {
                            // Bound UTF-8 decoding to at most `rem * 4` bytes and back off to a
                            // valid UTF-8 character boundary so huge non-SSE lines never decode
                            // megabytes or emit trailing replacement characters.
                            let max_bytes = rem_budget.saturating_mul(4);
                            let slice = if trimmed_bytes.len() > max_bytes {
                                let mut end = max_bytes;
                                // Back off over UTF-8 continuation bytes so truncation never splits a char.
                                while end > 0 && (trimmed_bytes[end] & 0b1100_0000) == 0b1000_0000 {
                                    end -= 1;
                                }
                                &trimmed_bytes[..end]
                            } else {
                                trimmed_bytes
                            };
                            let text = String::from_utf8_lossy(slice);
                            let trimmed = text.trim();
                            if !trimmed.is_empty() {
                                let mut rem = rem_budget;
                                if !self.telemetry.non_event_preview.is_empty() && rem > 1 {
                                    self.telemetry.non_event_preview.push(' ');
                                    self.non_event_preview_chars += 1;
                                    rem -= 1;
                                }
                                for ch in trimmed.chars().take(rem) {
                                    self.telemetry.non_event_preview.push(ch);
                                    self.non_event_preview_chars += 1;
                                }
                            }
                        }
                    }
                }
                false
            }
        };
        self.line_buf.clear();
        if should_dispatch {
            self.dispatch_event();
        }
    }

    fn dispatch_event(&mut self) {
        if self.event_data.is_empty() {
            return;
        }
        Self::inspect_payload_into(
            &mut self.telemetry,
            &mut self.saw_semantic_output,
            &self.event_data,
        );
        self.event_data.clear();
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

    fn record_event_type_into(telemetry: &mut SseTelemetry, ev_type: &str) {
        if telemetry.seen_event_types.len() >= 10 || ev_type.is_empty() {
            return;
        }
        // Char-safe zero-allocation prefix slice before checking deduplication.
        let truncated = match ev_type.char_indices().nth(64) {
            Some((byte_idx, _)) => &ev_type[..byte_idx],
            None => ev_type,
        };
        if !telemetry.seen_event_types.iter().any(|t| t == truncated) {
            telemetry.seen_event_types.push(truncated.to_string());
        }
    }

    fn inspect_payload_into(
        telemetry: &mut SseTelemetry,
        saw_semantic_output: &mut bool,
        raw_payload: &[u8],
    ) {
        let payload = trim_ascii_start(raw_payload);
        if payload == b"[DONE]" {
            telemetry.saw_done_sentinel = true;
            return;
        }
        if payload.is_empty() {
            return;
        }

        let mut frame_counted = false;

        // R2-037 / BE-02: Inspect exact top-level `"type"` string without building a full Value DOM on every delta frame.
        // Only true content/tool-call delta & active output progress events mark `saw_semantic_output = true`;
        // lifecycle events (`response.created`, `response.in_progress`, empty reasoning placeholders) remain
        // pre-commit so in-stream rate-limit / overload failover stays intact.
        if let Some(ev_type) = extract_json_string_field_fast(payload, b"\"type\"") {
            Self::record_event_type_into(telemetry, ev_type);
            let is_non_semantic_meta = matches!(
                ev_type,
                "response.metadata"
                    | "codex.response.metadata"
                    | "codex.rate_limits"
                    | "responsesapi.websocket_timing"
            );
            if !is_non_semantic_meta {
                telemetry.staged_event_count = telemetry.staged_event_count.saturating_add(1);
            }
            frame_counted = true;
            let is_delta_type = is_semantic_delta_event_type(ev_type);
            if is_delta_type {
                *saw_semantic_output = true;
                let delta_bytes = extract_json_string_field_len_fast(payload, b"\"delta\"")
                    .unwrap_or_else(|| payload.len().saturating_sub(80))
                    .min(16 * 1024);
                telemetry.streamed_output_bytes = telemetry
                    .streamed_output_bytes
                    .saturating_add(delta_bytes);
                if !contains_subslice(payload, b"\"usage\"")
                    && !contains_subslice(payload, b"\"error\"")
                {
                    return;
                }
            } else if is_active_progress_event_type(ev_type) || ev_type == "response.output_item.done"
            {
                *saw_semantic_output = true;
                if !contains_subslice(payload, b"\"usage\"")
                    && !contains_subslice(payload, b"\"error\"")
                {
                    return;
                }
            } else if ev_type == "response.in_progress" || ev_type == "response.output_item.added" {
                telemetry.saw_progress_lifecycle = true;
                if !contains_subslice(payload, b"\"usage\"")
                    && !contains_subslice(payload, b"\"error\"")
                {
                    return;
                }
            } else if matches!(ev_type, "codex.rate_limits" | "responsesapi.websocket_timing")
                || (matches!(ev_type, "response.metadata" | "codex.response.metadata")
                    && !contains_subslice(payload, b"safety_buffering"))
                || (!matches!(
                    ev_type,
                    "response.created"
                        | "response.completed"
                        | "response.done"
                        | "response.incomplete"
                        | "response.cancelled"
                        | "response.canceled"
                        | "response.failed"
                        | "error"
                        | "response.metadata"
                        | "codex.response.metadata"
                ) && !contains_subslice(payload, b"\"usage\"")
                    && !contains_subslice(payload, b"\"error\""))
            {
                return;
            }
        } else {
            // Non-Responses (e.g. standard Chat Completions chunk) fast-path
            if contains_subslice(payload, b"\"delta\"") {
                *saw_semantic_output = true;
                if let Some(n) = extract_json_string_field_len_fast(payload, b"\"content\"") {
                    telemetry.streamed_output_bytes =
                        telemetry.streamed_output_bytes.saturating_add(n);
                }
            }
            if !contains_subslice(payload, b"\"usage\"") && !contains_subslice(payload, b"\"error\"")
            {
                if payload.starts_with(b"{") && looks_like_complete_json_object(payload) {
                    telemetry.staged_event_count =
                        telemetry.staged_event_count.saturating_add(1);
                }
                return;
            }
        }

        let Ok(val) = serde_json::from_slice::<Value>(payload) else {
            return;
        };
        if !frame_counted {
            telemetry.staged_event_count = telemetry.staged_event_count.saturating_add(1);
        }

        let ev_type = val.get("type").and_then(|v| v.as_str()).unwrap_or("");
        match ev_type {
            "response.metadata" | "codex.response.metadata" => {
                if is_safety_buffering_metadata_event(&val) {
                    telemetry.saw_safety_buffering = true;
                }
            }
            "response.created" => {
                if let Some(id) = val.pointer("/response/id").and_then(|v| v.as_str()) {
                    telemetry.response_id = Some(id.to_string());
                }
                if let Some(m) = val.pointer("/response/model").and_then(|v| v.as_str()) {
                    telemetry.upstream_model = Some(m.to_string());
                }
                if let Some(t) = val
                    .pointer("/response/service_tier")
                    .and_then(|v| v.as_str())
                {
                    telemetry.upstream_service_tier = Some(t.to_string());
                }
            }
            "response.completed"
            | "response.done"
            | "response.incomplete"
            | "response.cancelled"
            | "response.canceled" => {
                if ev_type == "response.incomplete" {
                    telemetry.incomplete = true;
                    telemetry.incomplete_reason = val
                        .pointer("/response/incomplete_details/reason")
                        .and_then(|v| v.as_str())
                        .map(ToString::to_string);
                }
                telemetry.completed = true;
                *saw_semantic_output = true;
                if let Some(resp) = val.get("response") {
                    if let Some(id) = resp.get("id").and_then(|v| v.as_str()) {
                        telemetry.response_id = Some(id.to_string());
                    }
                    if let Some(m) = resp.get("model").and_then(|v| v.as_str()) {
                        telemetry.upstream_model = Some(m.to_string());
                    }
                    if let Some(t) = resp.get("service_tier").and_then(|v| v.as_str()) {
                        telemetry.upstream_service_tier = Some(t.to_string());
                    }
                    extract_usage_from_value(resp.get("usage"), &mut telemetry.usage);
                    telemetry.completed_payload = Some(resp.clone());
                }
            }
            "response.failed" | "error" => {
                telemetry.failed = true;
                if let Some(u) = val.pointer("/response/usage").or_else(|| val.get("usage")) {
                    extract_usage_from_value(Some(u), &mut telemetry.usage);
                }
                let loc = locate_error_event_object(&val).unwrap_or(ErrorObjectLocation::Root);
                let (err_obj, is_nested) = match loc {
                    ErrorObjectLocation::ResponseError => {
                        (val.pointer("/response/error").unwrap_or(&val), true)
                    }
                    ErrorObjectLocation::NestedError => (val.get("error").unwrap_or(&val), true),
                    ErrorObjectLocation::Root => (&val, false),
                };
                let code = err_obj
                    .get("code")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase();
                let err_type = if is_nested {
                    err_obj
                        .get("type")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .trim()
                        .to_ascii_lowercase()
                } else {
                    String::new()
                };
                if !code.is_empty() {
                    telemetry.failed_error_code = Some(code.clone());
                }
                if !err_type.is_empty() {
                    telemetry.failed_error_type = Some(err_type.clone());
                }
                let msg = err_obj
                    .get("message")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Upstream stream error");
                let lower_msg = msg.to_ascii_lowercase();
                telemetry.error_message = Some(msg.to_string());

                match classify_in_stream_error_kind(&code, &err_type, &lower_msg) {
                    InStreamErrorKind::RateLimit => {
                        telemetry.in_stream_rate_limit = true;
                        telemetry.retry_after_seconds = extract_retry_after_from_json(&val);
                    }
                    InStreamErrorKind::CapacityShed => {
                        telemetry.in_stream_capacity_shed = true;
                        telemetry.retry_after_seconds = extract_retry_after_from_json(&val);
                    }
                    InStreamErrorKind::Overload => {
                        telemetry.in_stream_overload = true;
                        telemetry.retry_after_seconds = extract_retry_after_from_json(&val);
                    }
                    InStreamErrorKind::Other => {}
                }
                if crate::upstream_error::is_invalid_encrypted_or_account_bound_error(
                    &code,
                    &err_type,
                    msg,
                    true,
                ) || lower_msg.contains("invalid_encrypted_content")
                {
                    telemetry.invalid_encrypted_content = true;
                }
            }
            _ => {
                if let Some(u) = val.get("usage") {
                    extract_usage_from_value(Some(u), &mut telemetry.usage);
                }
                if let Some(m) = val.get("model").and_then(|v| v.as_str())
                    && telemetry.upstream_model.is_none()
                {
                    telemetry.upstream_model = Some(m.to_string());
                }
                if let Some(t) = val.get("service_tier").and_then(|v| v.as_str())
                    && telemetry.upstream_service_tier.is_none()
                {
                    telemetry.upstream_service_tier = Some(t.to_string());
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ErrorObjectLocation {
    ResponseError,
    NestedError,
    Root,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InStreamErrorKind {
    RateLimit,
    CapacityShed,
    Overload,
    Other,
}

fn locate_error_event_object(val: &Value) -> Option<ErrorObjectLocation> {
    if !matches!(
        val.get("type").and_then(Value::as_str),
        Some("response.failed" | "error")
    ) {
        return None;
    }
    if val
        .pointer("/response/error")
        .is_some_and(Value::is_object)
    {
        Some(ErrorObjectLocation::ResponseError)
    } else if val.get("error").is_some_and(Value::is_object) {
        Some(ErrorObjectLocation::NestedError)
    } else if val.is_object() {
        Some(ErrorObjectLocation::Root)
    } else {
        None
    }
}

fn classify_in_stream_error_kind(
    code: &str,
    err_type: &str,
    lower_msg: &str,
) -> InStreamErrorKind {
    if matches!(
        code,
        "server_is_overloaded"
            | "model_at_capacity"
            | "slow_down"
            | "policy_capacity_unavailable"
    ) || err_type == "overloaded_error"
    {
        InStreamErrorKind::CapacityShed
    } else if matches!(
        code,
        "usage_limit_reached" | "insufficient_quota" | "rate_limit_exceeded"
    ) || matches!(
        err_type,
        "rate_limit_error" | "insufficient_quota" | "usage_limit_reached"
    ) || lower_msg.contains("usage_limit_reached")
        || lower_msg.contains("insufficient_quota")
    {
        InStreamErrorKind::RateLimit
    } else if lower_msg.contains("server_is_overloaded")
        || lower_msg.contains("model_at_capacity")
    {
        InStreamErrorKind::CapacityShed
    } else if lower_msg.contains("currently overloaded")
        || lower_msg.contains("overloaded")
        || lower_msg.contains("at capacity")
    {
        InStreamErrorKind::Overload
    } else {
        InStreamErrorKind::Other
    }
}

/// Rewrite upstream capacity-shed JSON error frames (`response.failed` / `error`) to generic
/// `server_error` and strip retry hint fields so clients do not inherit account-specific backoff.
/// Uses the exact same `classify_in_stream_error_kind` predicate as `SseFrameInspector` so every
/// frame with `in_stream_capacity_shed == true` is guaranteed to be rewritten.
pub fn rewrite_capacity_shed_json_event(val: &mut Value) -> bool {
    let Some(loc) = locate_error_event_object(val) else {
        return false;
    };
    let is_nested = !matches!(loc, ErrorObjectLocation::Root);
    let err_val = match loc {
        ErrorObjectLocation::ResponseError => val.pointer_mut("/response/error"),
        ErrorObjectLocation::NestedError => val.get_mut("error"),
        ErrorObjectLocation::Root => Some(val),
    };
    let Some(err_map) = err_val.and_then(Value::as_object_mut) else {
        return false;
    };
    let code = err_map
        .get("code")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let err_type = if is_nested {
        err_map
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase()
    } else {
        String::new()
    };
    let lower_msg = err_map
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();

    if classify_in_stream_error_kind(&code, &err_type, &lower_msg)
        != InStreamErrorKind::CapacityShed
    {
        return false;
    }
    err_map.insert("code".to_string(), Value::String("server_error".to_string()));
    if is_nested && matches!(err_type.as_str(), "overloaded_error" | "rate_limit_error") {
        err_map.insert("type".to_string(), Value::String("server_error".to_string()));
    }
    for key in ["retry_after", "resets_in_seconds", "resets_at"] {
        err_map.remove(key);
    }
    if let Some(headers_map) = err_map.get_mut("headers").and_then(Value::as_object_mut) {
        headers_map.retain(|k, _| {
            !k.eq_ignore_ascii_case("retry-after") && !k.eq_ignore_ascii_case("retry-after-ms")
        });
    }
    true
}

pub const MAX_CAPACITY_SHED_REWRITE_BUFFER_BYTES: usize = 256 * 1024; // 256 KiB

fn contains_subslice_ascii_case_insensitive(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() || haystack.len() < needle.len() {
        return false;
    }
    haystack
        .windows(needle.len())
        .any(|w| w.eq_ignore_ascii_case(needle))
}

pub(crate) fn may_contain_capacity_shed_marker(bytes: &[u8]) -> bool {
    contains_subslice_ascii_case_insensitive(bytes, b"server_is_overloaded")
        || contains_subslice_ascii_case_insensitive(bytes, b"model_at_capacity")
        || contains_subslice_ascii_case_insensitive(bytes, b"slow_down")
        || contains_subslice_ascii_case_insensitive(bytes, b"policy_capacity_unavailable")
        || contains_subslice_ascii_case_insensitive(bytes, b"overloaded_error")
}

/// Returns the exclusive end offset of the first WHATWG-compliant SSE event boundary
/// (`\n\n`, `\r\n\r\n`, `\r\n\n`, `\n\r\n`, `\n\r` followed by non-`\n`, `\r\n\r` followed
/// by non-`\n`, `\r\r`, or `\r\r\n`).
fn find_sse_event_boundary(data: &[u8]) -> Option<usize> {
    let mut i = 0;
    while i < data.len() {
        if data[i] == b'\n' {
            if i + 1 < data.len() && data[i + 1] == b'\n' {
                return Some(i + 2);
            }
            if i + 2 < data.len() && data[i + 1] == b'\r' {
                return Some(if data[i + 2] == b'\n' { i + 3 } else { i + 2 });
            }
        } else if data[i] == b'\r' {
            // CRLF (`\r\n`) is handled at the following `\n` so a split `\r\n\r` + `\n`
            // is never torn before the trailing `\n` arrives.
            if i + 1 < data.len() && data[i + 1] == b'\r' {
                if i + 2 < data.len() && data[i + 2] == b'\n' {
                    return Some(i + 3);
                }
                return Some(i + 2);
            }
        }
        i += 1;
    }
    None
}

/// Rewrite a complete SSE event block (possibly containing multi-line `data:` fields) when it
/// carries a capacity-shed error JSON payload. Preserves non-`data:` lines and original line endings.
/// Returns `None` with zero heap allocation on the hot path when no capacity-shed marker is present.
pub fn rewrite_capacity_shed_sse_event(event: &[u8]) -> Option<Bytes> {
    if !contains_subslice(event, b"data:") || !may_contain_capacity_shed_marker(event) {
        return None;
    }
    let mut lines: Vec<(&[u8], &[u8])> = Vec::new();
    let mut pos = 0usize;
    while pos < event.len() {
        let line_start = pos;
        let mut cur = pos;
        while cur < event.len() && event[cur] != b'\n' && event[cur] != b'\r' {
            cur += 1;
        }
        let (line_end, ending): (usize, &[u8]) = if cur < event.len() {
            if event[cur] == b'\r' {
                if cur + 1 < event.len() && event[cur + 1] == b'\n' {
                    pos = cur + 2;
                    (cur, b"\r\n")
                } else {
                    pos = cur + 1;
                    (cur, b"\r")
                }
            } else {
                pos = cur + 1;
                (cur, b"\n")
            }
        } else {
            pos = event.len();
            (event.len(), b"")
        };
        lines.push((&event[line_start..line_end], ending));
    }

    let mut first_data_idx: Option<usize> = None;
    let mut first_data_prefix: &[u8] = b"data: ";
    let mut first_data_ending: &[u8] = b"\n";
    let mut joined = Vec::new();

    for (idx, (line, ending)) in lines.iter().enumerate() {
        if let Some(rest) = line.strip_prefix(b"data:") {
            let (prefix, data): (&[u8], &[u8]) = if let Some(after_sp) = rest.strip_prefix(b" ") {
                (b"data: ", after_sp)
            } else {
                (b"data:", rest)
            };
            if first_data_idx.is_none() {
                first_data_idx = Some(idx);
                first_data_prefix = prefix;
                first_data_ending = ending;
            } else {
                joined.push(b'\n');
            }
            joined.extend_from_slice(data);
        }
    }

    let first_idx = first_data_idx?;
    let trimmed = trim_ascii_start(&joined);
    if !trimmed.starts_with(b"{") {
        return None;
    }
    let mut val = serde_json::from_slice::<Value>(trimmed).ok()?;
    if !rewrite_capacity_shed_json_event(&mut val) {
        return None;
    }
    let encoded = serde_json::to_vec(&val).ok()?;

    let mut out = BytesMut::with_capacity(event.len().min(encoded.len() + 128) + 64);
    for (idx, (line, ending)) in lines.iter().enumerate() {
        if idx == first_idx {
            out.extend_from_slice(first_data_prefix);
            out.extend_from_slice(&encoded);
            out.extend_from_slice(first_data_ending);
        } else if line.starts_with(b"data:") {
            continue;
        } else {
            out.extend_from_slice(line);
            out.extend_from_slice(ending);
        }
    }
    Some(out.freeze())
}

/// Stateful SSE event-boundary rewriter that buffers incomplete events across chunks (up to
/// `MAX_CAPACITY_SHED_REWRITE_BUFFER_BYTES`), supports multi-line `data:` JSON payloads, and
/// tracks whether the downstream stream currently sits at a clean SSE event boundary so keepalive
/// comments are never injected mid-frame.
#[derive(Debug)]
pub struct SseCapacityShedRewriter {
    buf: BytesMut,
    passthrough_until_boundary: bool,
    last_flushed_at_boundary: bool,
    tail: [u8; 3],
    tail_len: u8,
}

impl Default for SseCapacityShedRewriter {
    fn default() -> Self {
        Self::new()
    }
}

/// Given the trailing bytes of an SSE payload whose terminal `response.completed` event has
/// already been parsed, return the minimal blank-line terminator needed to close the event
/// (matching `\n\n`, `\r\n\r\n`, and `\r\r` boundaries without mixing CRLF/LF).
pub fn missing_sse_event_terminator(bytes: &[u8]) -> Option<&'static [u8]> {
    if bytes.ends_with(b"\n\n") || bytes.ends_with(b"\r\n\r\n") || bytes.ends_with(b"\r\r") {
        return None;
    }
    if bytes.ends_with(b"\r\n") {
        Some(b"\r\n")
    } else if bytes.ends_with(b"\n") {
        Some(b"\n")
    } else if bytes.ends_with(b"\r") {
        Some(b"\r")
    } else {
        Some(b"\n\n")
    }
}

impl SseCapacityShedRewriter {
    pub fn new() -> Self {
        Self {
            buf: BytesMut::new(),
            passthrough_until_boundary: false,
            last_flushed_at_boundary: true,
            tail: [0u8; 3],
            tail_len: 0,
        }
    }

    fn update_tail(&mut self, bytes: &[u8]) {
        if bytes.len() >= 3 {
            self.tail.copy_from_slice(&bytes[bytes.len() - 3..]);
            self.tail_len = 3;
        } else {
            let cur = self.tail_len as usize;
            let combined_len = cur + bytes.len();
            if combined_len <= 3 {
                self.tail[cur..combined_len].copy_from_slice(bytes);
                self.tail_len = combined_len as u8;
            } else {
                let keep = 3 - bytes.len();
                self.tail.copy_within(cur - keep..cur, 0);
                self.tail[keep..3].copy_from_slice(bytes);
                self.tail_len = 3;
            }
        }
    }

    /// Returns `true` only when no partial event is buffered and the last emitted chunk ended on
    /// a complete SSE event boundary (`\n\n`, `\r\n\r\n`, or `\r\r`).
    pub fn is_at_boundary(&self) -> bool {
        self.buf.is_empty() && !self.passthrough_until_boundary && self.last_flushed_at_boundary
    }

    /// Returns `true` when the byte stream already flushed downstream sits at a clean SSE event
    /// boundary, even if `self.buf` currently holds an unflushed partial event or single-line
    /// comment (e.g. `: ping\n`).
    ///
    /// Because bytes inside `self.buf` have not been written to the downstream client yet,
    /// injecting `: keepalive\n\n` while `!self.passthrough_until_boundary && self.last_flushed_at_boundary`
    /// places the keepalive strictly before `self.buf` and never tears an SSE frame.
    pub fn is_downstream_at_boundary(&self) -> bool {
        !self.passthrough_until_boundary && self.last_flushed_at_boundary
    }

    /// When a stream ends right after `response.completed` while sitting mid-event (e.g. a split
    /// single `\n` before EOF), return the minimal blank-line terminator to close the SSE event.
    pub fn completed_event_terminator(&self) -> Option<&'static [u8]> {
        if self.is_downstream_at_boundary() {
            return None;
        }
        missing_sse_event_terminator(&self.tail[..self.tail_len as usize])
    }

    pub fn push(&mut self, chunk: &[u8]) -> Vec<Bytes> {
        if chunk.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::new();
        let mut rest = chunk;

        while !rest.is_empty() {
            if self.passthrough_until_boundary {
                let tl = self.tail_len as usize;
                let mut probe = [0u8; 7];
                let take = rest.len().min(4);
                probe[..tl].copy_from_slice(&self.tail[..tl]);
                probe[tl..tl + take].copy_from_slice(&rest[..take]);
                let boundary_end = find_sse_event_boundary(&probe[..tl + take])
                    .filter(|&end| end >= tl)
                    .map(|end| end - tl)
                    .or_else(|| find_sse_event_boundary(rest));
                if let Some(end) = boundary_end {
                    if end > 0 {
                        out.push(Bytes::copy_from_slice(&rest[..end]));
                    }
                    rest = &rest[end..];
                    self.passthrough_until_boundary = false;
                    self.last_flushed_at_boundary = true;
                    self.tail_len = 0;
                } else {
                    self.update_tail(rest);
                    out.push(Bytes::copy_from_slice(rest));
                    self.last_flushed_at_boundary = false;
                    break;
                }
                continue;
            }

            if self.buf.is_empty() {
                // Coalesce consecutive unrewritten complete events into a single Bytes slice
                // to avoid N-fold copies and downstream channel sends on delta-heavy chunks.
                let mut raw_start: Option<usize> = None;
                let mut cursor = 0usize;
                while cursor < rest.len() {
                    let slice = &rest[cursor..];
                    if let Some(rel_end) = find_sse_event_boundary(slice) {
                        let event_end = cursor + rel_end;
                        let event = &rest[cursor..event_end];
                        if let Some(rewritten) = rewrite_capacity_shed_sse_event(event) {
                            if let Some(start) = raw_start.take() {
                                out.push(Bytes::copy_from_slice(&rest[start..cursor]));
                            }
                            out.push(rewritten);
                        } else if raw_start.is_none() {
                            raw_start = Some(cursor);
                        }
                        cursor = event_end;
                        self.last_flushed_at_boundary = true;
                    } else {
                        break;
                    }
                }
                if let Some(start) = raw_start {
                    out.push(Bytes::copy_from_slice(&rest[start..cursor]));
                }
                rest = &rest[cursor..];
                if rest.is_empty() {
                    break;
                }
                if rest.len() > MAX_CAPACITY_SHED_REWRITE_BUFFER_BYTES {
                    self.tail_len = 0;
                    self.update_tail(rest);
                    out.push(Bytes::copy_from_slice(rest));
                    self.passthrough_until_boundary = true;
                    self.last_flushed_at_boundary = false;
                    break;
                } else {
                    self.buf.extend_from_slice(rest);
                    break;
                }
            } else {
                // Probe across the 3-byte tail of `self.buf` + head of `rest` before scanning `rest`,
                // copying only the closing prefix into `self.buf` so trailing events stay zero-recopy.
                let prev_tail_len = self.buf.len().min(3);
                let take = rest.len().min(4);
                let mut probe = [0u8; 7];
                probe[..prev_tail_len]
                    .copy_from_slice(&self.buf[self.buf.len() - prev_tail_len..]);
                probe[prev_tail_len..prev_tail_len + take].copy_from_slice(&rest[..take]);
                let end_in_rest = find_sse_event_boundary(&probe[..prev_tail_len + take])
                    .filter(|&end| end >= prev_tail_len)
                    .map(|end| end - prev_tail_len)
                    .or_else(|| find_sse_event_boundary(rest));

                if let Some(end) = end_in_rest {
                    if end > 0 {
                        self.buf.extend_from_slice(&rest[..end]);
                    }
                    let event = self.buf.split().freeze();
                    let emitted = rewrite_capacity_shed_sse_event(&event).unwrap_or(event);
                    out.push(emitted);
                    self.last_flushed_at_boundary = true;
                    rest = &rest[end..];
                } else if self.buf.len().saturating_add(rest.len())
                    > MAX_CAPACITY_SHED_REWRITE_BUFFER_BYTES
                {
                    let raw = self.buf.split().freeze();
                    self.tail_len = 0;
                    self.update_tail(&raw);
                    self.update_tail(rest);
                    if !raw.is_empty() {
                        out.push(raw);
                    }
                    out.push(Bytes::copy_from_slice(rest));
                    self.passthrough_until_boundary = true;
                    self.last_flushed_at_boundary = false;
                    break;
                } else {
                    self.buf.extend_from_slice(rest);
                    break;
                }
            }
        }
        out
    }

    /// Flush any remaining buffered trailing event bytes at EOF (attempting rewrite if complete JSON).
    pub fn finish(&mut self) -> Option<Bytes> {
        if self.buf.is_empty() {
            return None;
        }
        let raw = self.buf.split().freeze();
        self.passthrough_until_boundary = false;
        self.last_flushed_at_boundary = true;
        self.tail_len = 0;
        Some(rewrite_capacity_shed_sse_event(&raw).unwrap_or(raw))
    }
}

/// Rewrite any capacity-shed `data:` lines inside an SSE chunk while preserving untouched lines
/// and original line endings (`\n` / `\r\n`). Returns `None` for zero-copy passthrough when no line matches.
#[cfg(test)]
pub fn rewrite_capacity_shed_sse_chunk(chunk: &[u8]) -> Option<Bytes> {
    if !contains_subslice(chunk, b"data:") {
        return None;
    }
    let mut out: Option<BytesMut> = None;
    let mut pos = 0usize;
    while pos < chunk.len() {
        let line_start = pos;
        let rel_nl = chunk[pos..].iter().position(|&b| b == b'\n');
        let (line_end, ending): (usize, &[u8]) = match rel_nl {
            Some(off) => {
                let nl_pos = pos + off;
                pos = nl_pos + 1;
                if nl_pos > line_start && chunk[nl_pos - 1] == b'\r' {
                    (nl_pos - 1, b"\r\n")
                } else {
                    (nl_pos, b"\n")
                }
            }
            None => {
                pos = chunk.len();
                (chunk.len(), b"")
            }
        };
        let line = &chunk[line_start..line_end];
        let mut rewritten: Option<Vec<u8>> = None;
        if let Some(rest) = line.strip_prefix(b"data:") {
            let (prefix, data): (&[u8], &[u8]) = if let Some(after_sp) = rest.strip_prefix(b" ") {
                (b"data: ", after_sp)
            } else {
                (b"data:", rest)
            };
            let trimmed = trim_ascii_start(data);
            if trimmed.starts_with(b"{")
                && let Ok(mut val) = serde_json::from_slice::<Value>(trimmed)
                && rewrite_capacity_shed_json_event(&mut val)
                && let Ok(encoded) = serde_json::to_vec(&val)
            {
                let mut line_out = Vec::with_capacity(prefix.len() + encoded.len() + ending.len());
                line_out.extend_from_slice(prefix);
                line_out.extend_from_slice(&encoded);
                line_out.extend_from_slice(ending);
                rewritten = Some(line_out);
            }
        }
        if let Some(new_line) = rewritten {
            let buf = out.get_or_insert_with(|| {
                let mut b = BytesMut::with_capacity(chunk.len());
                b.extend_from_slice(&chunk[..line_start]);
                b
            });
            buf.extend_from_slice(&new_line);
        } else if let Some(buf) = out.as_mut() {
            buf.extend_from_slice(line);
            buf.extend_from_slice(ending);
        }
    }
    out.map(BytesMut::freeze)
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

    // Preserve prior non-zero usage so trailing empty or regressed `response.incomplete` /
    // `response.failed` shells never wipe out previously observed input or cached token counts.
    let existing_input_total = out.input_tokens.saturating_add(out.cache_read_tokens);
    if input > existing_input_total {
        out.input_tokens = input.saturating_sub(cache_read).max(0);
        out.cache_read_tokens = cache_read;
    } else if input > 0 && input == existing_input_total {
        let eff_cache = out.cache_read_tokens.max(cache_read);
        out.input_tokens = input.saturating_sub(eff_cache).max(0);
        out.cache_read_tokens = eff_cache;
    } else if cache_read > 0 && existing_input_total == 0 {
        out.input_tokens = 0;
        out.cache_read_tokens = cache_read;
    }
    out.output_tokens = out.output_tokens.max(output);
    out.cache_creation_tokens = out.cache_creation_tokens.max(cache_create);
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

const MAX_EXTRA_LIMIT_FAMILIES: usize = 8;
const MAX_LIMIT_FAMILY_NAME_LEN: usize = 48;
const MAX_LIMIT_HEADER_TOKEN_LEN: usize = 64;

/// Extract Codex 5h/7d rate-limit, credits, limit-state, and dynamic extra limit-family headers
/// into a JSON patch for `accounts.extra` (R2-033).
pub fn parse_codex_ratelimit_headers(headers: &http::HeaderMap) -> Option<Value> {
    let p_used = header_f64(headers, "x-codex-primary-used-percent");
    let p_reset_at = header_i64(headers, "x-codex-primary-reset-at");
    let p_reset = header_i64(headers, "x-codex-primary-reset-after-seconds");
    let p_win = header_i64(headers, "x-codex-primary-window-minutes");
    let s_used = header_f64(headers, "x-codex-secondary-used-percent");
    let s_reset_at = header_i64(headers, "x-codex-secondary-reset-at");
    let s_reset = header_i64(headers, "x-codex-secondary-reset-after-seconds");
    let s_win = header_i64(headers, "x-codex-secondary-window-minutes");

    let credits_has = header_bool(headers, "x-codex-credits-has-credits");
    let credits_unlimited = header_bool(headers, "x-codex-credits-unlimited");
    let credits_balance = header_f64(headers, "x-codex-credits-balance");

    let reached_type = header_safe_token(
        headers,
        "x-codex-rate-limit-reached-type",
        MAX_LIMIT_HEADER_TOKEN_LEN,
    );
    let active_limit = header_safe_token(
        headers,
        "x-codex-active-limit",
        MAX_LIMIT_HEADER_TOKEN_LEN,
    );
    let extra_limits = parse_extra_limit_families(headers);

    if p_used.is_none()
        && s_used.is_none()
        && credits_has.is_none()
        && credits_unlimited.is_none()
        && credits_balance.is_none()
        && reached_type.is_none()
        && active_limit.is_none()
        && extra_limits.is_empty()
    {
        return None;
    }

    let now = chrono::Utc::now();
    let now_ts = now.timestamp();
    let min_reset_at = now_ts.saturating_sub(86_400);
    let max_reset_at = now_ts.saturating_add(86_400 * 365);
    let mut map = serde_json::Map::new();
    map.insert(
        "codex_usage_updated_at".into(),
        Value::String(now.to_rfc3339()),
    );

    // R2-033: Primary window defaults to 5h (300m), secondary window defaults to 7d (10080m)
    // when `window-minutes` header is omitted; filter NaN/Inf, prefer valid `reset-at` Unix seconds,
    // and fall back to clamped `reset-after-seconds`.
    for (idx, (used, reset_at, reset_after, win_min)) in [
        (p_used, p_reset_at, p_reset, p_win),
        (s_used, s_reset_at, s_reset, s_win),
    ]
    .into_iter()
    .enumerate()
    {
        if let Some(u) = used {
            let clamped_u = u.clamp(0.0, 100.0);
            let default_mins = if idx == 0 { 300 } else { 10_080 };
            let mins = win_min
                .map(|m| m.clamp(1, 60 * 24 * 365))
                .unwrap_or(default_mins);
            let reset_ts = reset_at
                .filter(|&ts| ts >= min_reset_at && ts <= max_reset_at)
                .and_then(|ts| chrono::DateTime::from_timestamp(ts, 0))
                .map(|dt| dt.to_rfc3339())
                .or_else(|| {
                    reset_after
                        .and_then(|s| TimeDelta::try_seconds(s.clamp(0, 86_400 * 365)))
                        .map(|d| (now + d).to_rfc3339())
                });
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

    if let Some(v) = credits_has {
        map.insert("codex_credits_has_credits".into(), Value::Bool(v));
    }
    if let Some(v) = credits_unlimited {
        map.insert("codex_credits_unlimited".into(), Value::Bool(v));
    }
    if let Some(v) = credits_balance {
        map.insert("codex_credits_balance".into(), serde_json::json!(v));
    }
    if let Some(v) = reached_type {
        map.insert("codex_rate_limit_reached_type".into(), Value::String(v));
    }
    if let Some(v) = active_limit {
        map.insert("codex_active_limit".into(), Value::String(v));
    }
    if !extra_limits.is_empty() {
        let mut extra_obj = serde_json::Map::new();
        for (family, fields) in extra_limits.into_iter().take(MAX_EXTRA_LIMIT_FAMILIES) {
            extra_obj.insert(family, Value::Object(fields));
        }
        map.insert("codex_extra_limits".into(), Value::Object(extra_obj));
    }

    Some(Value::Object(map))
}

fn is_valid_limit_token(s: &str, max_len: usize) -> bool {
    !s.is_empty()
        && s.len() <= max_len
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn header_safe_token(headers: &http::HeaderMap, name: &str, max_len: usize) -> Option<String> {
    let s = headers.get(name)?.to_str().ok()?.trim();
    is_valid_limit_token(s, max_len).then(|| s.to_string())
}

fn parse_extra_limit_families(
    headers: &http::HeaderMap,
) -> std::collections::BTreeMap<String, serde_json::Map<String, Value>> {
    const SUFFIX_SPECS: &[(&str, &str, bool)] = &[
        ("-primary-used-percent", "primary_used_percent", true),
        ("-secondary-used-percent", "secondary_used_percent", true),
        ("-primary-reset-at", "primary_reset_at", false),
        ("-secondary-reset-at", "secondary_reset_at", false),
        (
            "-primary-reset-after-seconds",
            "primary_reset_after_seconds",
            false,
        ),
        (
            "-secondary-reset-after-seconds",
            "secondary_reset_after_seconds",
            false,
        ),
        ("-primary-window-minutes", "primary_window_minutes", false),
        (
            "-secondary-window-minutes",
            "secondary_window_minutes",
            false,
        ),
    ];

    let mut families: std::collections::BTreeMap<String, serde_json::Map<String, Value>> =
        std::collections::BTreeMap::new();

    for (name, raw_val) in headers.iter() {
        let Some(after_prefix) = name.as_str().strip_prefix("x-") else {
            continue;
        };
        let Some((family, field_key, is_percent)) = SUFFIX_SPECS.iter().find_map(|&(suf, key, pct)| {
            after_prefix
                .strip_suffix(suf)
                .map(|fam| (fam, key, pct))
        }) else {
            continue;
        };
        // Skip standard x-codex-primary-* / x-codex-secondary-* headers.
        if family == "codex" || !is_valid_limit_token(family, MAX_LIMIT_FAMILY_NAME_LEN) {
            continue;
        }
        let Ok(raw_str) = raw_val.to_str() else {
            continue;
        };
        let trimmed = raw_str.trim();
        let parsed = if is_percent {
            trimmed
                .parse::<f64>()
                .ok()
                .filter(|f| f.is_finite())
                .map(|f| serde_json::json!(f.clamp(0.0, 100.0)))
        } else {
            trimmed.parse::<i64>().ok().map(|n| serde_json::json!(n))
        };
        let Some(val) = parsed else {
            continue;
        };
        families
            .entry(family.to_string())
            .or_default()
            .entry(field_key.to_string())
            .or_insert(val);
    }

    families
}

fn header_bool(headers: &http::HeaderMap, name: &str) -> Option<bool> {
    let s = headers.get(name)?.to_str().ok()?.trim();
    if s.eq_ignore_ascii_case("true") {
        Some(true)
    } else if s.eq_ignore_ascii_case("false") {
        Some(false)
    } else {
        None
    }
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
        assert!(insp.telemetry.in_stream_capacity_shed);
        assert!(!insp.telemetry.in_stream_overload);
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
        assert!(insp.telemetry.in_stream_capacity_shed);
        assert!(!insp.telemetry.in_stream_overload);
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
        assert!(cap.telemetry.in_stream_capacity_shed);
        assert!(!cap.telemetry.in_stream_overload);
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
        assert!(insp.telemetry.in_stream_capacity_shed);
        assert!(!insp.telemetry.in_stream_overload);
    }
}

#[cfg(test)]
#[path = "tests/sse_tests.rs"]
mod exhaustive_tests;
