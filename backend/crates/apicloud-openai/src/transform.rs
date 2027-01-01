use apicloud_core::error::{AppError, AppResult};
use apicloud_core::validation::reject_nul_bytes;
use bytes::Bytes;
use serde::de::{self, Deserialize, Deserializer, MapAccess, Visitor};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::fmt;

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

/// Upper bound on distinct top-level keys accepted in a single JSON request body.
const MAX_TOP_LEVEL_JSON_KEYS: usize = 256;

/// Strict top-level JSON object deserializer that rejects duplicate keys (F-046, R2-004, R2-031, R2-243).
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
                    if map.len() >= MAX_TOP_LEVEL_JSON_KEYS {
                        return Err(de::Error::custom(format!(
                            "too many top-level JSON keys (max {MAX_TOP_LEVEL_JSON_KEYS})"
                        )));
                    }
                    map.insert(k, v);
                }
                Ok(UniqueTopLevelObject(map))
            }
        }
        deserializer.deserialize_map(UniqueMapVisitor)
    }
}

/// Parse a JSON object rejecting duplicate top-level keys (F-046, R2-004, R2-031, R2-120, R2-243).
pub fn parse_unique_json_object(body: &[u8]) -> AppResult<Value> {
    let UniqueTopLevelObject(obj_map) =
        serde_json::from_slice::<UniqueTopLevelObject>(body).map_err(|e| {
            let err_detail = e.to_string();
            if err_detail.contains("duplicate top-level key") {
                AppError::bad_request(
                    "DUPLICATE_JSON_KEY",
                    "Invalid JSON body: duplicate top-level key",
                )
            } else if err_detail.contains("too many top-level JSON keys") {
                AppError::bad_request(
                    "INVALID_JSON",
                    format!(
                        "Invalid JSON body: too many top-level JSON keys (max {MAX_TOP_LEVEL_JSON_KEYS})"
                    ),
                )
            } else {
                AppError::bad_request(
                    "INVALID_JSON",
                    "Malformed JSON body: expected a valid JSON object",
                )
            }
        })?;
    Ok(Value::Object(obj_map))
}

/// Parse JSON body once, reject conflicting duplicate top-level keys, and reject NUL bytes in metadata fields (R2-041).
pub fn parse_and_validate_ingress(body: &[u8]) -> AppResult<(Value, IngressRequestMeta)> {
    let val = parse_unique_json_object(body)?;
    let obj = val.as_object().ok_or_else(|| {
        AppError::bad_request("INVALID_REQUEST", "Request body must be a JSON object")
    })?;

    let model = obj
        .get("model")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let previous_response_id = obj
        .get("previous_response_id")
        .and_then(|v| v.as_str())
        .map(ToString::to_string);
    let prompt_cache_key = obj
        .get("prompt_cache_key")
        .and_then(|v| v.as_str())
        .map(ToString::to_string);
    let reasoning_effort = val
        .pointer("/reasoning/effort")
        .and_then(|v| {
            v.as_str()
                .map(ToString::to_string)
                .or_else(|| v.as_u64().filter(|&n| n > 0).map(|n| n.to_string()))
        })
        .or_else(|| {
            obj.get("reasoning_effort").and_then(|v| {
                v.as_str()
                    .map(ToString::to_string)
                    .or_else(|| v.as_u64().filter(|&n| n > 0).map(|n| n.to_string()))
            })
        });
    let service_tier = obj
        .get("service_tier")
        .and_then(|v| v.as_str())
        .map(ToString::to_string);

    // R2-041: Reject NUL bytes in metadata strings that are persisted into PostgreSQL TEXT columns.
    reject_nul_bytes("model", &model)?;
    if let Some(ref s) = previous_response_id {
        reject_nul_bytes("previous_response_id", s)?;
    }
    if let Some(ref s) = prompt_cache_key {
        reject_nul_bytes("prompt_cache_key", s)?;
    }
    if let Some(ref s) = reasoning_effort {
        reject_nul_bytes("reasoning_effort", s)?;
    }
    if let Some(ref s) = service_tier {
        reject_nul_bytes("service_tier", s)?;
    }

    let meta = IngressRequestMeta {
        model,
        stream: obj.get("stream").and_then(|v| v.as_bool()).unwrap_or(false),
        previous_response_id,
        prompt_cache_key,
        reasoning_effort,
        service_tier,
    };

    Ok((val, meta))
}

/// Transform a `/v1/responses` JSON payload for `chatgpt.com/backend-api/codex/responses` (OAuth).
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
        return Err(AppError::bad_request(
            "INVALID_REQUEST",
            "Body must be JSON object",
        ));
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
        "truncation",
        "stop_sequences",
    ] {
        obj.remove(key);
    }

    // Preserve only `reasoning_summary_delivery` inside `stream_options` for non-compact Codex calls;
    // strip `include_usage` and all other non-Codex fields, and remove `stream_options` on `/compact`.
    if is_compact {
        obj.remove("stream_options");
    } else if let Some(so) = obj.get("stream_options") {
        let kept = so
            .as_object()
            .and_then(|m| m.get("reasoning_summary_delivery"))
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .map(ToString::to_string);
        if let Some(delivery) = kept {
            let mut whitelist = Map::new();
            whitelist.insert(
                "reasoning_summary_delivery".to_string(),
                Value::String(delivery),
            );
            obj.insert("stream_options".to_string(), Value::Object(whitelist));
        } else {
            obj.remove("stream_options");
        }
    }

    // R2-119: Skip injecting bulky default Codex `instructions` on `/compact` requests.
    if is_compact {
        if obj
            .get("instructions")
            .is_some_and(|v| v.is_null() || v.as_str().is_some_and(|s| s.trim().is_empty()))
        {
            obj.remove("instructions");
        }
    } else {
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

    // Normalize `parallel_tool_calls`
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

    // R2-231: Treat explicit `"reasoning": null` as absent and `"include": null` as empty array.
    if obj.get("reasoning").is_some_and(Value::is_null) {
        obj.remove("reasoning");
    }
    if obj.get("include").is_some_and(Value::is_null) {
        obj.remove("include");
    }
    if obj.get("reasoning").is_some_and(Value::is_object) {
        let include = obj
            .entry("include".to_string())
            .or_insert_with(|| Value::Array(Vec::new()));
        if !include.is_array() {
            *include = Value::Array(Vec::new());
        }
        if let Some(arr) = include.as_array_mut() {
            let has_enc = arr
                .iter()
                .any(|v| v.as_str() == Some("reasoning.encrypted_content"));
            if !has_enc {
                arr.push(Value::String("reasoning.encrypted_content".to_string()));
            }
        }
    }

    // Strip image_generation tool on gpt-5.3-codex-spark
    if upstream_model.contains("spark")
        && let Some(tools) = obj.get_mut("tools").and_then(|v| v.as_array_mut())
    {
        tools.retain(|t| t.get("type").and_then(|v| v.as_str()) != Some("image_generation"));
    }

    // R2-231: Treat `"prompt_cache_key": null` as absent so derived cache key is populated.
    if obj.get("prompt_cache_key").is_some_and(Value::is_null) {
        obj.remove("prompt_cache_key");
    }
    if !obj.contains_key("prompt_cache_key")
        && let Some(ck) = derived_cache_key
        && !ck.is_empty()
    {
        obj.insert("prompt_cache_key".to_string(), Value::String(ck.to_string()));
    }

    if !is_compact
        && let Some(fp) = fingerprint_ids
    {
        apply_fingerprint_body(&mut val, fp);
    }

    let bytes = serde_json::to_vec(&val)
        .map_err(|e| AppError::Internal(anyhow::anyhow!("Serialize codex body: {e}")))?;
    Ok(Bytes::from(bytes))
}

/// Recursively strip `encrypted_content`, encrypted `compaction`/`context_compaction` items,
/// hollow `reasoning` items, and cross-account item IDs when retrying after cross-account
/// `invalid_encrypted_content` error (R2-206).
pub fn strip_invalid_encrypted_content_in_value(val: &mut Value) -> usize {
    fn walk(node: &mut Value, removed: &mut usize) {
        match node {
            Value::Object(map) => {
                if let Some(prev) = map.remove("previous_response_id")
                    && !prev.is_null()
                    && !prev.as_str().is_some_and(|s| s.trim().is_empty())
                {
                    *removed += 1;
                }
                // Drop encrypted compaction items and `compaction_summary` wholesale before recursing
                // so no empty shell or account-bound compaction state remains.
                if let Some(Value::Array(arr)) = map.get_mut("input") {
                    let before = arr.len();
                    arr.retain(|item| {
                        let Some(io) = item.as_object() else {
                            return true;
                        };
                        let item_type = io.get("type").and_then(|v| v.as_str());
                        let is_compaction = matches!(
                            item_type,
                            Some("compaction" | "context_compaction" | "compaction_summary")
                        );
                        !(is_compaction
                            && (io.contains_key("encrypted_content")
                                || item_type == Some("compaction_summary")))
                    });
                    *removed += before.saturating_sub(arr.len());
                }
                if let Some(enc) = map.remove("encrypted_content") {
                    if !enc.is_null() && !enc.as_str().is_some_and(|s| s.trim().is_empty()) {
                        *removed += 1;
                    }
                    // Also remove account-bound item id on reasoning/encrypted items
                    map.remove("id");
                }
                for child in map.values_mut() {
                    walk(child, removed);
                }
                // Filter out hollow reasoning items left with empty summary/content after stripping
                if let Some(Value::Array(arr)) = map.get_mut("input") {
                    let before = arr.len();
                    arr.retain_mut(|item| {
                        let Some(io) = item.as_object_mut() else {
                            return true;
                        };
                        let item_type = io.get("type").and_then(|v| v.as_str());
                        if item_type == Some("reasoning") {
                            let has_summary = io
                                .get("summary")
                                .and_then(|v| v.as_array())
                                .is_some_and(|a| !a.is_empty());
                            let has_content = io
                                .get("content")
                                .and_then(|v| v.as_array())
                                .is_some_and(|a| !a.is_empty());
                            if !has_summary && !has_content {
                                return false;
                            }
                            io.remove("id");
                        } else if matches!(
                            item_type,
                            Some(
                                "message"
                                    | "function_call"
                                    | "function_call_output"
                                    | "custom_tool_call"
                                    | "custom_tool_call_output"
                                    | "local_shell_call"
                                    | "local_shell_call_output"
                                    | "computer_call"
                                    | "computer_call_output"
                                    | "web_search_call"
                                    | "file_search_call"
                                    | "code_interpreter_call"
                                    | "image_generation_call"
                                    | "mcp_call"
                                    | "mcp_approval_request"
                                    | "mcp_approval_response"
                                    | "mcp_list_tools"
                            )
                        ) {
                            // Strip account-bound item `id` while strictly preserving `call_id`.
                            if io.remove("id").is_some() {
                                *removed += 1;
                            }
                        } else if let Some(id_str) = io.get("id").and_then(|v| v.as_str())
                            && (id_str.starts_with("rs_")
                                || id_str.starts_with("msg_")
                                || id_str.starts_with("fc_"))
                            && io.remove("id").is_some()
                        {
                            *removed += 1;
                        }
                        true
                    });
                    *removed += before.saturating_sub(arr.len());
                }
            }
            Value::Array(arr) => {
                for item in arr.iter_mut() {
                    walk(item, removed);
                }
            }
            _ => {}
        }
    }
    let mut removed = 0usize;
    walk(val, &mut removed);
    removed
}

/// Returns `true` when the request payload retains unstrippable cross-account dependencies
/// (`previous_response_id`, `conversation`, `type == "item_reference"`, or non-empty
/// `file_id`/`file_ids`/`vector_store_ids`/`container_id`/non-empty string `container`).
/// Skips `"parameters"` tool JSON Schema objects to avoid false positives on schema property names.
pub fn has_unstrippable_account_bound_reference(val: &Value) -> bool {
    fn is_non_empty_ref(v: &Value) -> bool {
        match v {
            Value::String(s) => !s.trim().is_empty(),
            Value::Array(arr) => arr.iter().any(is_non_empty_ref),
            Value::Null => false,
            Value::Bool(b) => *b,
            Value::Number(_) => true,
            Value::Object(m) => !m.is_empty(),
        }
    }

    fn walk(node: &Value) -> bool {
        match node {
            Value::Object(map) => {
                if map.get("type").and_then(Value::as_str) == Some("item_reference") {
                    return true;
                }
                for key in [
                    "previous_response_id",
                    "conversation",
                    "file_id",
                    "file_ids",
                    "vector_store_ids",
                    "container_id",
                ] {
                    if map.get(key).is_some_and(is_non_empty_ref) {
                        return true;
                    }
                }
                if matches!(map.get("container"), Some(Value::String(s)) if !s.trim().is_empty()) {
                    return true;
                }
                for (k, child) in map {
                    if matches!(k.as_str(), "parameters" | "schema" | "$defs" | "definitions")
                        && child.is_object()
                    {
                        continue;
                    }
                    if walk(child) {
                        return true;
                    }
                }
                false
            }
            Value::Array(arr) => arr.iter().any(walk),
            _ => false,
        }
    }

    walk(val)
}

pub fn strip_invalid_encrypted_content(body: &[u8]) -> AppResult<(Bytes, usize)> {
    let mut val: Value = serde_json::from_slice(body)
        .map_err(|_| AppError::bad_request("INVALID_JSON", "Invalid JSON request body"))?;
    let removed = strip_invalid_encrypted_content_in_value(&mut val);
    let out = serde_json::to_vec(&val)
        .map_err(|e| AppError::Internal(anyhow::anyhow!("Serialize stripped body: {e}")))?;
    Ok((Bytes::from(out), removed))
}

/// Convert OpenAI Chat Completions request (`/v1/chat/completions`) -> OpenAI Responses API body (R2-059, R2-231).
pub fn chat_completions_to_responses(val: &Value) -> AppResult<Value> {
    let obj = val.as_object().ok_or_else(|| {
        AppError::bad_request("INVALID_REQUEST", "Body must be JSON object")
    })?;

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
    // R2-059: Forward additional standard Chat Completions parameters cleanly.
    for (src, dst) in [
        ("service_tier", "service_tier"),
        ("prompt_cache_key", "prompt_cache_key"),
        ("tool_choice", "tool_choice"),
        ("parallel_tool_calls", "parallel_tool_calls"),
        ("temperature", "temperature"),
        ("top_p", "top_p"),
        ("stream_options", "stream_options"),
    ] {
        if let Some(v) = obj.get(src)
            && !v.is_null()
        {
            out.insert(dst.into(), v.clone());
        }
    }
    if let Some(max_tok) = obj
        .get("max_completion_tokens")
        .or_else(|| obj.get("max_tokens"))
        .filter(|v| !v.is_null())
    {
        out.insert("max_output_tokens".into(), max_tok.clone());
    }
    if let Some(rf) = obj.get("response_format").filter(|v| v.is_object()) {
        out.insert("text".into(), serde_json::json!({ "format": rf }));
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
                // R2-231: Treat `tool.content: null` as empty string instead of literal `"null"`.
                let output_str = match content {
                    Some(Value::String(s)) => s.clone(),
                    Some(Value::Null) | None => String::new(),
                    Some(other) => other.to_string(),
                };
                input_items.push(serde_json::json!({
                    "type": "function_call_output",
                    "call_id": call_id,
                    "output": output_str
                }));
                continue;
            }
            let mapped_role = if role == "assistant" {
                "assistant"
            } else {
                "user"
            };
            let text_type = if role == "assistant" {
                "output_text"
            } else {
                "input_text"
            };
            let mut parts_vec: Vec<Value> = match content {
                Some(Value::String(s)) => vec![serde_json::json!({ "type": text_type, "text": s })],
                Some(Value::Array(arr)) => arr
                    .iter()
                    .filter_map(|p| {
                        let pt = p.get("type").and_then(|v| v.as_str())?;
                        if pt == "text" {
                            Some(serde_json::json!({
                                "type": text_type,
                                "text": p.get("text").and_then(|v| v.as_str()).unwrap_or("")
                            }))
                        } else if pt == "refusal" && role == "assistant" {
                            // R2-231: Preserve assistant refusal content blocks.
                            Some(serde_json::json!({
                                "type": "refusal",
                                "refusal": p.get("refusal").and_then(|v| v.as_str()).unwrap_or("")
                            }))
                        } else if pt == "image_url" && role != "assistant" {
                            let url = p.pointer("/image_url/url").and_then(|v| v.as_str())?;
                            let mut img_obj = Map::new();
                            img_obj.insert("type".into(), Value::String("input_image".into()));
                            img_obj.insert("image_url".into(), Value::String(url.to_string()));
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
                    .collect(),
                _ => Vec::new(),
            };
            // R2-231: Also preserve top-level `assistant.refusal` string field.
            if role == "assistant"
                && let Some(refusal) = msg.get("refusal").and_then(|v| v.as_str())
                && !refusal.is_empty()
            {
                parts_vec.push(serde_json::json!({
                    "type": "refusal",
                    "refusal": refusal
                }));
            }
            if !parts_vec.is_empty() || role != "assistant" {
                input_items.push(serde_json::json!({
                    "type": "message",
                    "role": mapped_role,
                    "content": parts_vec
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
                let name = func.get("name")?.as_str()?;
                // R2-231: Handle explicit `description: null` and `parameters: null` safely; forward `strict` (R2-059).
                let mut tool_obj = Map::new();
                tool_obj.insert("type".into(), Value::String("function".into()));
                tool_obj.insert("name".into(), Value::String(name.to_string()));
                if let Some(desc) = func.get("description").and_then(|v| v.as_str()) {
                    tool_obj.insert("description".into(), Value::String(desc.to_string()));
                }
                let params = func
                    .get("parameters")
                    .filter(|v| v.is_object())
                    .cloned()
                    .unwrap_or_else(|| serde_json::json!({"type":"object","properties":{}}));
                tool_obj.insert("parameters".into(), params);
                if let Some(strict) = func.get("strict").and_then(|v| v.as_bool()) {
                    tool_obj.insert("strict".into(), Value::Bool(strict));
                }
                Some(Value::Object(tool_obj))
            })
            .collect();
        if !mapped.is_empty() {
            out.insert("tools".into(), Value::Array(mapped));
        }
    }

    Ok(Value::Object(out))
}

/// Convert a non-streaming Responses API JSON response into OpenAI Chat Completions format (R2-059).
pub fn responses_json_to_chat_completion(resp: &Value, requested_model: &str) -> Value {
    let id = resp
        .get("id")
        .and_then(|v| v.as_str())
        .unwrap_or("chatcmpl-apicloud");
    let mut text_parts = Vec::new();
    let mut refusal_parts = Vec::new();
    let mut reasoning_parts = Vec::new();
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
                            if let Some(r) = c.get("refusal").and_then(|v| v.as_str()) {
                                refusal_parts.push(r);
                            }
                        }
                    }
                }
                Some("reasoning") => {
                    if let Some(summary) = item.get("summary").and_then(|v| v.as_array()) {
                        for s in summary {
                            if let Some(t) = s.get("text").and_then(|v| v.as_str()) {
                                reasoning_parts.push(t);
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
    if !refusal_parts.is_empty() {
        message["refusal"] = Value::String(refusal_parts.join(""));
    }
    if !reasoning_parts.is_empty() {
        message["reasoning_content"] = Value::String(reasoning_parts.join("\n"));
    }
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
    let reasoning_tokens = resp
        .pointer("/usage/output_tokens_details/reasoning_tokens")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);

    let finish_reason = if has_tool_calls {
        "tool_calls"
    } else if resp.get("status").and_then(|v| v.as_str()) == Some("incomplete") {
        if resp
            .pointer("/incomplete_details/reason")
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
            },
            "completion_tokens_details": {
                "reasoning_tokens": reasoning_tokens
            }
        }
    })
}

/// Estimate input tokens safely without counting raw Base64 data URIs or multimodal payloads as text tokens (R2-120).
pub fn estimate_input_tokens_safe(val: &Value) -> i64 {
    fn is_base64_data_uri(s: &str, prefix: &str) -> bool {
        let head: String = s.chars().take(64).collect();
        let lower = head.to_ascii_lowercase();
        lower.starts_with(prefix) && lower.contains(";base64,")
    }
    fn walk(v: &Value, text_bytes: &mut usize, media_tokens: &mut i64) {
        match v {
            Value::String(s) => {
                if is_base64_data_uri(s, "data:image/") {
                    *media_tokens += 765;
                } else if is_base64_data_uri(s, "data:application/pdf")
                    || is_base64_data_uri(s, "data:audio/")
                {
                    *media_tokens += 1_000;
                } else {
                    *text_bytes += s.len();
                }
            }
            Value::Array(arr) => {
                for item in arr {
                    walk(item, text_bytes, media_tokens);
                }
            }
            Value::Object(map) => {
                let kind = map.get("type").and_then(|t| t.as_str());
                if matches!(kind, Some("input_image" | "image_url")) {
                    let detail = map.get("detail").and_then(|d| d.as_str()).or_else(|| {
                        map.get("image_url")
                            .and_then(|u| u.get("detail"))
                            .and_then(|d| d.as_str())
                    });
                    *media_tokens += if detail == Some("low") { 85 } else { 765 };
                    return;
                }
                // R2-120: Exempt standard multimodal Base64 fields (input_file / input_audio) from raw len/3.8 inflation.
                if matches!(kind, Some("input_file" | "input_audio")) {
                    *media_tokens += 1_000;
                    return;
                }
                for (k, child) in map {
                    *text_bytes += k.len() + 2;
                    walk(child, text_bytes, media_tokens);
                }
            }
            Value::Number(_) | Value::Bool(_) => *text_bytes += 4,
            Value::Null => {}
        }
    }
    let mut text_bytes = 0usize;
    let mut media_tokens = 0i64;
    walk(val, &mut text_bytes, &mut media_tokens);
    (((text_bytes as f64) / 3.8).ceil() as i64) + media_tokens
}

/// Optional zstd level-1 body compression for `chatgpt.com/backend-api/codex/responses`
/// (fast CPU path with near-identical JSON compression ratio for low-latency gateway hops).
pub fn compress_zstd(data: &[u8]) -> AppResult<Bytes> {
    let out = zstd::stream::encode_all(data, 1)
        .map_err(|e| AppError::Internal(anyhow::anyhow!("zstd encode failed: {e}")))?;
    Ok(Bytes::from(out))
}

/// Async zstd compression that offloads payloads >= 64 KiB to Tokio's blocking pool (R2-216).
pub async fn compress_zstd_async(data: Bytes) -> AppResult<Bytes> {
    if data.len() < 64 * 1024 {
        return compress_zstd(&data);
    }
    tokio::task::spawn_blocking(move || compress_zstd(&data))
        .await
        .map_err(|e| AppError::Internal(anyhow::anyhow!("zstd blocking join failed: {e}")))?
}

/// Derive a deterministic 16-byte hex session hash from Codex headers or `prompt_cache_key`.
pub fn derive_session_hash(
    headers: &http::HeaderMap,
    prompt_cache_key: Option<&str>,
) -> Option<String> {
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
        let out = transform_for_codex_oauth(
            raw,
            "gpt-6.3-astra",
            false,
            None,
            Some("k1"),
            false,
            None,
        )
        .unwrap();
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
    fn test_null_handling_and_compact_instructions() {
        let raw = serde_json::json!({
            "model": "gpt-5.4",
            "input": "hi",
            "reasoning": null,
            "include": null,
            "prompt_cache_key": null
        });
        let out = transform_for_codex_oauth(raw, "gpt-5.4", false, None, Some("ck"), false, None)
            .unwrap();
        let v: Value = serde_json::from_slice(&out).unwrap();
        assert!(v.get("reasoning").is_none());
        assert!(v.get("include").is_none());
        assert_eq!(v["prompt_cache_key"], "ck");

        let compact = serde_json::json!({
            "model": "gpt-5.4",
            "input": "summarize"
        });
        let cout = transform_for_codex_oauth(compact, "gpt-5.4", true, None, None, false, None)
            .unwrap();
        let cv: Value = serde_json::from_slice(&cout).unwrap();
        assert!(cv.get("instructions").is_none());
    }

    #[test]
    fn test_strip_encrypted_content_removes_hollow_reasoning_items() {
        let raw = serde_json::json!({
            "model": "gpt-6.3-astra",
            "input": [
                { "type": "reasoning", "id": "rs_123", "encrypted_content": "abc123" },
                { "type": "message", "role": "user", "content": "hi" }
            ]
        });
        let (stripped, count) =
            strip_invalid_encrypted_content(&serde_json::to_vec(&raw).unwrap()).unwrap();
        assert!(count >= 2);
        let v: Value = serde_json::from_slice(&stripped).unwrap();
        assert_eq!(v["input"].as_array().unwrap().len(), 1);

        // Malformed JSON returns sanitized constant message without raw serde parse detail
        match strip_invalid_encrypted_content(b"{bad").unwrap_err() {
            AppError::Api {
                status,
                code,
                message,
                ..
            } => {
                assert_eq!(status, 400);
                assert_eq!(code, "INVALID_JSON");
                assert_eq!(message, "Invalid JSON request body");
            }
            other => panic!("expected sanitized INVALID_JSON, got {other:?}"),
        }
    }

    #[test]
    fn test_estimate_input_tokens_exempts_uppercase_data_uri_and_input_file() {
        let huge = format!("DATA:IMAGE/PNG;BASE64,{}", "A".repeat(200_000));
        let pdf = serde_json::json!({
            "input": [
                { "type": "input_text", "text": "read" },
                { "type": "input_file", "file_data": format!("data:application/pdf;base64,{}", "B".repeat(200_000)) },
                { "type": "input_text", "text": huge }
            ]
        });
        let est = estimate_input_tokens_safe(&pdf);
        assert!(est < 3000, "Multimodal Base64 must not inflate tokens: {est}");
    }
}

#[cfg(test)]
#[path = "tests/transform_tests.rs"]
mod exhaustive_tests;
