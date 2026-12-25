use apicloud_core::error::{AppError, AppResult};
use bytes::Bytes;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::catalog::CODEX_DEFAULTS;
use crate::fingerprint::{CodexFingerprintIds, apply_fingerprint_body};

/// Extracted ingress metadata from a single parse of an OpenAI request body.
#[derive(Debug, Clone, Default)]
pub struct IngressRequestMeta {
    pub model: String,
    pub stream: bool,
    pub previous_response_id: Option<String>,
    pub prompt_cache_key: Option<String>,
    pub reasoning_effort: Option<String>,
    pub service_tier: Option<String>,
}

use serde::de::{self, Deserialize, Deserializer, MapAccess, Visitor};
use std::fmt;

/// Strict top-level JSON object deserializer that rejects duplicate keys (F-046).
struct UniqueTopLevelObject(Map<String, Value>);

impl<'de> Deserialize<'de> for UniqueTopLevelObject {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct UniqueMapVisitor;
        impl<'de> Visitor<'de> for UniqueMapVisitor {
            type Value = UniqueTopLevelObject;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON object with unique top-level keys")
            }

            fn visit_map<A>(self, mut access: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut map = Map::new();
                while let Some((k, v)) = access.next_entry::<String, Value>()? {
                    if map.contains_key(&k) {
                        return Err(de::Error::custom(format!("duplicate top-level key '{k}'")));
                    }
                    map.insert(k, v);
                }
                Ok(UniqueTopLevelObject(map))
            }
        }
        deserializer.deserialize_map(UniqueMapVisitor)
    }
}

/// Parse JSON body once and reject conflicting duplicate top-level keys (F-046).
pub fn parse_and_validate_ingress(body: &[u8]) -> AppResult<(Value, IngressRequestMeta)> {
    let UniqueTopLevelObject(obj_map) = serde_json::from_slice::<UniqueTopLevelObject>(body)
        .map_err(|e| {
            let msg = e.to_string();
            if msg.contains("duplicate top-level key") {
                AppError::bad_request("DUPLICATE_JSON_KEY", format!("Invalid JSON body: {msg}"))
            } else {
                AppError::bad_request("INVALID_JSON", format!("Malformed JSON body: {msg}"))
            }
        })?;
    let val = Value::Object(obj_map);
    let obj = val
        .as_object()
        .ok_or_else(|| AppError::bad_request("INVALID_REQUEST", "Request body must be a JSON object"))?;

    let meta = IngressRequestMeta {
        model: obj
            .get("model")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string(),
        stream: obj.get("stream").and_then(|v| v.as_bool()).unwrap_or(false),
        previous_response_id: obj
            .get("previous_response_id")
            .and_then(|v| v.as_str())
            .map(ToString::to_string),
        prompt_cache_key: obj
            .get("prompt_cache_key")
            .and_then(|v| v.as_str())
            .map(ToString::to_string),
        reasoning_effort: val
            .pointer("/reasoning/effort")
            .and_then(|v| v.as_str())
            .or_else(|| obj.get("reasoning_effort").and_then(|v| v.as_str()))
            .map(ToString::to_string),
        service_tier: obj
            .get("service_tier")
            .and_then(|v| v.as_str())
            .map(ToString::to_string),
    };

    Ok((val, meta))
}

/// Transform a `/v1/responses` JSON payload for `chatgpt.com/backend-api/codex/responses` (OAuth).
/// Handles:
/// - Forces `store: false`, `stream: true` (or deletes both for `/compact`)
/// - Strips unsupported Codex OAuth fields (`max_output_tokens`, `temperature`, `top_p`, etc.)
/// - Injects clean-room default Codex `instructions` if missing/empty (prevents cold-start 400)
/// - Converts string `input` to message list, promotes `system` -> `developer`
/// - Ensures `include: ["reasoning.encrypted_content"]` when `reasoning` is present
/// - Strips `image_generation` tool on Spark models
pub fn transform_for_codex_oauth(
    mut val: Value,
    upstream_model: &str,
    is_compact: bool,
    force_tier: Option<&str>,
    derived_cache_key: Option<&str>,
    responses_lite: bool,
    fingerprint_ids: Option<&CodexFingerprintIds>,
) -> AppResult<Bytes> {
    let Some(obj) = val.as_object_mut() else {
        return Err(AppError::bad_request("INVALID_REQUEST", "Body must be JSON object"));
    };

    obj.insert("model".to_string(), Value::String(upstream_model.to_string()));

    if is_compact {
        obj.remove("store");
        obj.remove("stream");
        obj.remove("parallel_tool_calls");
        // `/v1/responses/compact` rejects `client_metadata` with 400 Unknown parameter (#4461)
        obj.remove("client_metadata");
    } else {
        obj.insert("store".to_string(), Value::Bool(false));
        obj.insert("stream".to_string(), Value::Bool(true));
    }

    if let Some(tier) = force_tier {
        obj.insert("service_tier".to_string(), Value::String(tier.to_string()));
    }

    // Strip fields rejected by chatgpt.com/backend-api/codex/responses
    for key in [
        "max_output_tokens",
        "max_completion_tokens",
        "max_tool_calls",
        "temperature",
        "top_p",
        "frequency_penalty",
        "presence_penalty",
        "user",
        "metadata",
        "prompt_cache_retention",
        "prompt_cache_breakpoint",
        "safety_identifier",
        "stream_options",
        "truncation",
        "stop_sequences",
    ] {
        obj.remove(key);
    }

    // Guarantee non-empty `instructions` (Codex OAuth upstream rejects missing instructions with 400)
    let needs_instructions = obj
        .get("instructions")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().is_empty())
        .unwrap_or(true);
    if needs_instructions {
        obj.insert(
            "instructions".to_string(),
            Value::String(CODEX_DEFAULTS.default_instructions.clone()),
        );
    }

    // Coerce string `input` -> list of user message object; convert role="system" -> role="developer"
    let mut has_additional_tools = false;
    if let Some(inp) = obj.get_mut("input") {
        if let Some(s) = inp.as_str().map(ToString::to_string) {
            *inp = serde_json::json!([{
                "type": "message",
                "role": "user",
                "content": [{ "type": "input_text", "text": s }]
            }]);
        } else if let Some(arr) = inp.as_array_mut() {
            for item in arr.iter_mut() {
                if let Some(m) = item.as_object_mut() {
                    if m.get("role").and_then(|r| r.as_str()) == Some("system") {
                        m.insert("role".to_string(), Value::String("developer".to_string()));
                    }
                    if m.get("type").and_then(|t| t.as_str()) == Some("additional_tools")
                        && m.get("tools")
                            .and_then(|t| t.as_array())
                            .is_some_and(|a| !a.is_empty())
                    {
                        has_additional_tools = true;
                    }
                }
            }
        }
    }

    // Normalize `parallel_tool_calls` (prevents #6147 upstream 400):
    // - `X-OpenAI-Internal-Codex-Responses-Lite` requires `parallel_tool_calls: false`.
    // - When neither `tools` nor non-empty `additional_tools` are present, strip `parallel_tool_calls: true`.
    if !is_compact {
        let has_tools = obj
            .get("tools")
            .and_then(|t| t.as_array())
            .is_some_and(|a| !a.is_empty())
            || has_additional_tools;
        if responses_lite {
            obj.insert("parallel_tool_calls".to_string(), Value::Bool(false));
        } else if !has_tools
            && obj
                .get("parallel_tool_calls")
                .and_then(|v| v.as_bool())
                == Some(true)
        {
            obj.remove("parallel_tool_calls");
        }
    }

    // Ensure reasoning.encrypted_content in include when reasoning is specified
    if obj.contains_key("reasoning") {
        let include = obj
            .entry("include".to_string())
            .or_insert_with(|| Value::Array(Vec::new()));
        if let Some(arr) = include.as_array_mut() {
            let has_enc = arr
                .iter()
                .any(|v| v.as_str() == Some("reasoning.encrypted_content"));
            if !has_enc {
                arr.push(Value::String("reasoning.encrypted_content".to_string()));
            }
        }
    }

    // Strip image_generation tool on gpt-5.3-codex-spark (upstream 400s on it)
    if upstream_model.contains("spark")
        && let Some(tools) = obj.get_mut("tools").and_then(|v| v.as_array_mut())
    {
        tools.retain(|t| t.get("type").and_then(|v| v.as_str()) != Some("image_generation"));
    }

    // Derive stable prompt_cache_key when missing
    if !obj.contains_key("prompt_cache_key")
        && let Some(ck) = derived_cache_key
        && !ck.is_empty()
    {
        obj.insert("prompt_cache_key".to_string(), Value::String(ck.to_string()));
    }

    // Apply converged Codex fingerprint identity to `client_metadata` + matching `prompt_cache_key`
    // (Skip body `client_metadata` on `/compact`, which rejects it with 400 #4461)
    if !is_compact
        && let Some(fp) = fingerprint_ids
    {
        apply_fingerprint_body(&mut val, fp);
    }

    let bytes = serde_json::to_vec(&val)
        .map_err(|e| AppError::Internal(anyhow::anyhow!("Serialize codex body: {e}")))?;
    Ok(Bytes::from(bytes))
}

/// Strip `encrypted_content` from reasoning items (and optionally incompatible `previous_response_id`)
/// when retrying after cross-account `invalid_encrypted_content` error. Returns `(new_body, removed_count)`.
pub fn strip_invalid_encrypted_content(body: &[u8]) -> AppResult<(Bytes, usize)> {
    let mut val: Value = serde_json::from_slice(body)
        .map_err(|e| AppError::bad_request("INVALID_JSON", e.to_string()))?;
    let mut removed = 0usize;
    if let Some(obj) = val.as_object_mut() {
        if obj.remove("previous_response_id").is_some() {
            removed += 1;
        }
        if let Some(arr) = obj.get_mut("input").and_then(|v| v.as_array_mut()) {
            for item in arr.iter_mut() {
                if let Some(item_obj) = item.as_object_mut()
                    && item_obj.remove("encrypted_content").is_some()
                {
                    removed += 1;
                }
            }
        }
    }
    let out = serde_json::to_vec(&val)
        .map_err(|e| AppError::Internal(anyhow::anyhow!("Serialize stripped body: {e}")))?;
    Ok((Bytes::from(out), removed))
}

/// Convert OpenAI Chat Completions request (`/v1/chat/completions`) -> OpenAI Responses API body.
pub fn chat_completions_to_responses(val: &Value) -> AppResult<Value> {
    let obj = val
        .as_object()
        .ok_or_else(|| AppError::bad_request("INVALID_REQUEST", "Body must be JSON object"))?;

    let mut out = Map::new();
    if let Some(m) = obj.get("model") {
        out.insert("model".into(), m.clone());
    }
    if let Some(s) = obj.get("stream") {
        out.insert("stream".into(), s.clone());
    }
    if let Some(effort) = obj.get("reasoning_effort").and_then(|v| v.as_str()) {
        out.insert("reasoning".into(), serde_json::json!({ "effort": effort }));
    }

    let mut instructions = Vec::new();
    let mut input_items = Vec::new();

    if let Some(msgs) = obj.get("messages").and_then(|v| v.as_array()) {
        for msg in msgs {
            let role = msg.get("role").and_then(|v| v.as_str()).unwrap_or("user");
            let content = msg.get("content");
            if role == "system" || role == "developer" {
                match content {
                    Some(Value::String(text)) => instructions.push(text.to_string()),
                    Some(Value::Array(arr)) => {
                        let joined: String = arr
                            .iter()
                            .filter_map(|p| p.get("text").and_then(|v| v.as_str()))
                            .collect::<Vec<_>>()
                            .join("\n");
                        if !joined.is_empty() {
                            instructions.push(joined);
                        }
                    }
                    _ => {}
                }
                continue;
            }
            if role == "tool" {
                let call_id = msg
                    .get("tool_call_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("fc_0");
                let output_str = content
                    .and_then(|c| c.as_str())
                    .map(ToString::to_string)
                    .unwrap_or_else(|| content.map(|c| c.to_string()).unwrap_or_default());
                input_items.push(serde_json::json!({
                    "type": "function_call_output",
                    "call_id": call_id,
                    "output": output_str
                }));
                continue;
            }
            let mapped_role = if role == "assistant" { "assistant" } else { "user" };
            let text_type = if role == "assistant" {
                "output_text"
            } else {
                "input_text"
            };
            let parts = match content {
                Some(Value::String(s)) => serde_json::json!([{ "type": text_type, "text": s }]),
                Some(Value::Array(arr)) => {
                    let mapped: Vec<Value> = arr
                        .iter()
                        .filter_map(|p| {
                            let pt = p.get("type").and_then(|v| v.as_str())?;
                            if pt == "text" {
                                Some(serde_json::json!({
                                    "type": text_type,
                                    "text": p.get("text").and_then(|v| v.as_str()).unwrap_or("")
                                }))
                            } else if pt == "image_url" && role != "assistant" {
                                // F-071: only user messages accept input_image in Responses API
                                let url = p.pointer("/image_url/url").and_then(|v| v.as_str())?;
                                let mut img_obj = serde_json::Map::new();
                                img_obj.insert("type".into(), Value::String("input_image".into()));
                                img_obj.insert("image_url".into(), Value::String(url.to_string()));
                                // Preserve optional image_url.detail ("low" | "high" | "auto") (#7854)
                                if let Some(detail) =
                                    p.pointer("/image_url/detail").and_then(|v| v.as_str())
                                {
                                    img_obj.insert("detail".into(), Value::String(detail.to_string()));
                                }
                                Some(Value::Object(img_obj))
                            } else {
                                None
                            }
                        })
                        .collect();
                    Value::Array(mapped)
                }
                _ => serde_json::json!([]),
            };
            let has_text = match &parts {
                Value::Array(arr) => !arr.is_empty(),
                _ => false,
            };
            if has_text || role != "assistant" {
                input_items.push(serde_json::json!({
                    "type": "message",
                    "role": mapped_role,
                    "content": parts
                }));
            }
            if role == "assistant"
                && let Some(tcs) = msg.get("tool_calls").and_then(|v| v.as_array())
            {
                for tc in tcs {
                    let call_id = tc.get("id").and_then(|v| v.as_str()).unwrap_or("call_0");
                    let name = tc
                        .pointer("/function/name")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    let arguments = match tc.pointer("/function/arguments") {
                        Some(Value::String(s)) => s.clone(),
                        Some(other) if !other.is_null() => other.to_string(),
                        _ => "{}".to_string(),
                    };
                    if !name.is_empty() {
                        input_items.push(serde_json::json!({
                            "type": "function_call",
                            "call_id": call_id,
                            "name": name,
                            "arguments": arguments
                        }));
                    }
                }
            }
        }
    }

    if !instructions.is_empty() {
        out.insert(
            "instructions".into(),
            Value::String(instructions.join("\n\n")),
        );
    }
    out.insert("input".into(), Value::Array(input_items));

    if let Some(tools) = obj.get("tools").and_then(|v| v.as_array()) {
        let mapped: Vec<Value> = tools
            .iter()
            .filter_map(|t| {
                let func = t.get("function")?;
                Some(serde_json::json!({
                    "type": "function",
                    "name": func.get("name")?.as_str()?,
                    "description": func.get("description").cloned().unwrap_or(Value::String(String::new())),
                    "parameters": func.get("parameters").cloned().unwrap_or_else(|| serde_json::json!({"type":"object","properties":{}})),
                }))
            })
            .collect();
        if !mapped.is_empty() {
            out.insert("tools".into(), Value::Array(mapped));
        }
    }

    Ok(Value::Object(out))
}

/// Convert a non-streaming Responses API JSON response into OpenAI Chat Completions format.
pub fn responses_json_to_chat_completion(resp: &Value, requested_model: &str) -> Value {
    let id = resp
        .get("id")
        .and_then(|v| v.as_str())
        .unwrap_or("chatcmpl-apicloud");
    let mut text_parts = Vec::new();
    let mut tool_calls = Vec::new();

    if let Some(outputs) = resp.get("output").and_then(|v| v.as_array()) {
        for item in outputs {
            match item.get("type").and_then(|v| v.as_str()) {
                Some("message") => {
                    if let Some(contents) = item.get("content").and_then(|v| v.as_array()) {
                        for c in contents {
                            if let Some(t) = c.get("text").and_then(|v| v.as_str()) {
                                text_parts.push(t);
                            }
                        }
                    }
                }
                Some("function_call") => {
                    tool_calls.push(serde_json::json!({
                        "id": item.get("call_id").and_then(|v| v.as_str()).unwrap_or("call_0"),
                        "type": "function",
                        "function": {
                            "name": item.get("name").and_then(|v| v.as_str()).unwrap_or(""),
                            "arguments": item.get("arguments").and_then(|v| v.as_str()).unwrap_or("{}")
                        }
                    }));
                }
                _ => {}
            }
        }
    }

    let has_tool_calls = !tool_calls.is_empty();
    let mut message = serde_json::json!({
        "role": "assistant",
        "content": text_parts.join("")
    });
    if has_tool_calls {
        message["tool_calls"] = Value::Array(tool_calls);
    }

    let prompt_tokens = resp
        .pointer("/usage/input_tokens")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let completion_tokens = resp
        .pointer("/usage/output_tokens")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let cached_tokens = resp
        .pointer("/usage/input_tokens_details/cached_tokens")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);

    let finish_reason = if has_tool_calls {
        "tool_calls"
    } else if resp.get("status").and_then(|v| v.as_str()) == Some("incomplete") {
        "length"
    } else {
        "stop"
    };

    serde_json::json!({
        "id": id,
        "object": "chat.completion",
        "created": chrono::Utc::now().timestamp(),
        "model": requested_model,
        "choices": [{
            "index": 0,
            "message": message,
            "finish_reason": finish_reason
        }],
        "usage": {
            "prompt_tokens": prompt_tokens,
            "completion_tokens": completion_tokens,
            "total_tokens": prompt_tokens + completion_tokens,
            "prompt_tokens_details": {
                "cached_tokens": cached_tokens
            }
        }
    })
}

/// Estimate input tokens safely without counting raw Base64 data URIs as text tokens (#7148).
/// Images are counted using OpenAI's standard vision token budget (85 for `low`, 765 otherwise).
pub fn estimate_input_tokens_safe(val: &Value) -> i64 {
    fn walk(v: &Value, text_bytes: &mut usize, image_tokens: &mut i64) {
        match v {
            Value::String(s) => {
                if s.starts_with("data:image/") && s.contains(";base64,") {
                    *image_tokens += 765;
                } else {
                    *text_bytes += s.len();
                }
            }
            Value::Array(arr) => {
                for item in arr {
                    walk(item, text_bytes, image_tokens);
                }
            }
            Value::Object(map) => {
                let kind = map.get("type").and_then(|t| t.as_str());
                if matches!(kind, Some("input_image" | "image_url")) {
                    let detail = map
                        .get("detail")
                        .and_then(|d| d.as_str())
                        .or_else(|| {
                            map.get("image_url")
                                .and_then(|u| u.get("detail"))
                                .and_then(|d| d.as_str())
                        });
                    *image_tokens += if detail == Some("low") { 85 } else { 765 };
                    return;
                }
                for (k, child) in map {
                    *text_bytes += k.len() + 2;
                    walk(child, text_bytes, image_tokens);
                }
            }
            Value::Number(_) | Value::Bool(_) => *text_bytes += 4,
            Value::Null => {}
        }
    }
    let mut text_bytes = 0usize;
    let mut image_tokens = 0i64;
    walk(val, &mut text_bytes, &mut image_tokens);
    (((text_bytes as f64) / 3.8).ceil() as i64) + image_tokens
}

/// Optional zstd level-3 body compression for `chatgpt.com/backend-api/codex/responses`.
pub fn compress_zstd(data: &[u8]) -> AppResult<Bytes> {
    let out = zstd::stream::encode_all(data, 3)
        .map_err(|e| AppError::Internal(anyhow::anyhow!("zstd encode failed: {e}")))?;
    Ok(Bytes::from(out))
}

/// Derive a deterministic 16-byte hex session hash from Codex headers or `prompt_cache_key`.
pub fn derive_session_hash(headers: &http::HeaderMap, prompt_cache_key: Option<&str>) -> Option<String> {
    let candidates = [
        "session-id",
        "session_id",
        "conversation_id",
        "x-session-affinity",
        "x-session-id",
        "x-conversation-id",
    ];
    for name in candidates {
        if let Some(v) = headers.get(name).and_then(|h| h.to_str().ok()) {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                return Some(sha256_short(trimmed));
            }
        }
    }
    if let Some(pck) = prompt_cache_key {
        let trimmed = pck.trim();
        if !trimmed.is_empty() {
            return Some(sha256_short(trimmed));
        }
    }
    None
}

fn sha256_short(s: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(s.as_bytes());
    let d = hasher.finalize();
    let mut out = String::with_capacity(32);
    for &b in &d[..16] {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_codex_transform_injects_instructions_and_strips_unsupported() {
        let raw = serde_json::json!({
            "model": "gpt-6.3-astra",
            "input": "hello world",
            "temperature": 0.5,
            "max_output_tokens": 1024,
            "parallel_tool_calls": true,
            "reasoning": { "effort": "high" }
        });
        let out = transform_for_codex_oauth(raw, "gpt-6.3-astra", false, None, Some("k1"), false, None).unwrap();
        let v: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(v["store"], false);
        assert_eq!(v["stream"], true);
        assert!(v.get("temperature").is_none());
        assert!(v.get("max_output_tokens").is_none());
        assert!(v.get("parallel_tool_calls").is_none());
        assert!(!v["instructions"].as_str().unwrap().is_empty());
        assert_eq!(v["include"][0], "reasoning.encrypted_content");
        assert_eq!(v["prompt_cache_key"], "k1");
    }

    #[test]
    fn test_codex_transform_responses_lite_forces_parallel_tool_calls_false() {
        let raw = serde_json::json!({
            "model": "gpt-6.3-astra",
            "input": "hi",
            "tools": [{ "type": "function", "name": "shell" }],
            "parallel_tool_calls": true
        });
        let out = transform_for_codex_oauth(raw, "gpt-6.3-astra", false, None, None, true, None).unwrap();
        let v: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(v["parallel_tool_calls"], false);
    }

    #[test]
    fn test_compact_strips_client_metadata_and_image_detail_and_base64_estimation() {
        let raw_compact = serde_json::json!({
            "model": "gpt-6.3-astra",
            "input": "summarize",
            "client_metadata": { "session_id": "s1" }
        });
        let out = transform_for_codex_oauth(raw_compact, "gpt-6.3-astra", true, None, None, false, None).unwrap();
        let v: Value = serde_json::from_slice(&out).unwrap();
        assert!(v.get("client_metadata").is_none());

        let chat = serde_json::json!({
            "model": "gpt-6.3-astra",
            "messages": [{
                "role": "user",
                "content": [{
                    "type": "image_url",
                    "image_url": { "url": "data:image/png;base64,AAAA", "detail": "low" }
                }]
            }]
        });
        let resp_req = chat_completions_to_responses(&chat).unwrap();
        assert_eq!(resp_req["input"][0]["content"][0]["detail"], "low");

        let huge_b64 = format!("data:image/png;base64,{}", "A".repeat(200_000));
        let req_with_b64 = serde_json::json!({
            "input": [{
                "type": "message",
                "role": "user",
                "content": [
                    { "type": "input_text", "text": "describe this" },
                    { "type": "input_image", "image_url": huge_b64, "detail": "low" }
                ]
            }]
        });
        let est = estimate_input_tokens_safe(&req_with_b64);
        assert!(est < 500, "Base64 payload must NOT inflate text tokens, got {est}");
    }

    #[test]
    fn test_strip_encrypted_content_for_cross_account_retry() {
        let raw = serde_json::json!({
            "model": "gpt-6.3-astra",
            "input": [
                { "type": "reasoning", "encrypted_content": "abc123" },
                { "type": "message", "role": "user", "content": "hi" }
            ]
        });
        let (stripped, count) =
            strip_invalid_encrypted_content(&serde_json::to_vec(&raw).unwrap()).unwrap();
        assert_eq!(count, 1);
        let v: Value = serde_json::from_slice(&stripped).unwrap();
        assert!(v["input"][0].get("encrypted_content").is_none());
    }
}
