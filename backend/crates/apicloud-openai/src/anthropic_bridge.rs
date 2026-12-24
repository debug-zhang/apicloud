use apicloud_core::error::{AppError, AppResult};
use serde_json::{Map, Value};

/// Convert an Anthropic Messages API request (`POST /v1/messages`) into OpenAI Responses API JSON.
/// Supports Claude Code clients targeting OpenAI accounts when `group.allow_messages_dispatch = true`.
pub fn anthropic_messages_to_openai_responses(
    body: &Value,
    model_override: Option<&str>,
    anthropic_beta: Option<&str>,
) -> AppResult<Value> {
    let obj = body
        .as_object()
        .ok_or_else(|| AppError::bad_request("INVALID_REQUEST", "Body must be JSON object"))?;

    let req_model = model_override
        .or_else(|| obj.get("model").and_then(|v| v.as_str()))
        .unwrap_or("gpt-6.3-astra");

    let mut out = Map::new();
    out.insert("model".into(), Value::String(req_model.to_string()));
    out.insert(
        "stream".into(),
        Value::Bool(obj.get("stream").and_then(|v| v.as_bool()).unwrap_or(false)),
    );

    if let Some(beta) = anthropic_beta
        && beta.contains("fast") {
            out.insert("service_tier".into(), Value::String("priority".into()));
        }

    // System prompt -> instructions
    if let Some(sys) = obj.get("system") {
        let sys_text = match sys {
            Value::String(s) => s.clone(),
            Value::Array(arr) => arr
                .iter()
                .filter_map(|b| b.get("text").and_then(|t| t.as_str()))
                .collect::<Vec<_>>()
                .join("\n\n"),
            _ => String::new(),
        };
        if !sys_text.is_empty() {
            out.insert("instructions".into(), Value::String(sys_text));
        }
    }

    // Thinking budget -> reasoning effort
    if let Some(thinking) = obj.get("thinking").and_then(|v| v.as_object())
        && thinking.get("type").and_then(|v| v.as_str()) == Some("enabled") {
            let budget = thinking
                .get("budget_tokens")
                .and_then(|v| v.as_i64())
                .unwrap_or(8000);
            let effort = if budget >= 24_000 {
                "xhigh"
            } else if budget >= 10_000 {
                "high"
            } else if budget >= 4_000 {
                "medium"
            } else {
                "low"
            };
            out.insert("reasoning".into(), serde_json::json!({ "effort": effort }));
        }

    // Messages -> input items
    let mut input = Vec::new();
    if let Some(msgs) = obj.get("messages").and_then(|v| v.as_array()) {
        for msg in msgs {
            let role = msg.get("role").and_then(|v| v.as_str()).unwrap_or("user");
            let text_type = if role == "assistant" {
                "output_text"
            } else {
                "input_text"
            };
            match msg.get("content") {
                Some(Value::String(s)) => {
                    input.push(serde_json::json!({
                        "type": "message",
                        "role": role,
                        "content": [{ "type": text_type, "text": s }]
                    }));
                }
                Some(Value::Array(blocks)) => {
                    let mut parts = Vec::new();
                    for b in blocks {
                        match b.get("type").and_then(|v| v.as_str()) {
                            Some("text") => {
                                parts.push(serde_json::json!({
                                    "type": text_type,
                                    "text": b.get("text").and_then(|v| v.as_str()).unwrap_or("")
                                }));
                            }
                            Some("tool_use") => {
                                if !parts.is_empty() {
                                    input.push(serde_json::json!({
                                        "type": "message",
                                        "role": role,
                                        "content": std::mem::take(&mut parts)
                                    }));
                                }
                                let args = b
                                    .get("input")
                                    .map(|v| v.to_string())
                                    .unwrap_or_else(|| "{}".into());
                                input.push(serde_json::json!({
                                    "type": "function_call",
                                    "call_id": b.get("id").and_then(|v| v.as_str()).unwrap_or("call_0"),
                                    "name": b.get("name").and_then(|v| v.as_str()).unwrap_or(""),
                                    "arguments": args
                                }));
                            }
                            Some("tool_result") => {
                                if !parts.is_empty() {
                                    input.push(serde_json::json!({
                                        "type": "message",
                                        "role": role,
                                        "content": std::mem::take(&mut parts)
                                    }));
                                }
                                let content_str = match b.get("content") {
                                    Some(Value::String(s)) => s.clone(),
                                    Some(other) => other.to_string(),
                                    None => String::new(),
                                };
                                input.push(serde_json::json!({
                                    "type": "function_call_output",
                                    "call_id": b.get("tool_use_id").and_then(|v| v.as_str()).unwrap_or("call_0"),
                                    "output": content_str
                                }));
                            }
                            _ => {}
                        }
                    }
                    if !parts.is_empty() {
                        input.push(serde_json::json!({
                            "type": "message",
                            "role": role,
                            "content": parts
                        }));
                    }
                }
                _ => {}
            }
        }
    }
    out.insert("input".into(), Value::Array(input));

    // Tools -> OpenAI Responses function tools
    if let Some(tools) = obj.get("tools").and_then(|v| v.as_array()) {
        let mapped: Vec<Value> = tools
            .iter()
            .filter_map(|t| {
                Some(serde_json::json!({
                    "type": "function",
                    "name": t.get("name")?.as_str()?,
                    "description": t.get("description").cloned().unwrap_or(Value::String(String::new())),
                    "parameters": t.get("input_schema").cloned().unwrap_or_else(|| serde_json::json!({"type":"object","properties":{}}))
                }))
            })
            .collect();
        if !mapped.is_empty() {
            out.insert("tools".into(), Value::Array(mapped));
        }
    }

    Ok(Value::Object(out))
}

/// Convert OpenAI Responses JSON into Anthropic Messages API response format.
pub fn openai_responses_to_anthropic_message(resp: &Value, requested_model: &str) -> Value {
    let id = resp
        .get("id")
        .and_then(|v| v.as_str())
        .unwrap_or("msg_apicloud");
    let mut content = Vec::new();
    let mut has_tool_use = false;

    if let Some(outputs) = resp.get("output").and_then(|v| v.as_array()) {
        for item in outputs {
            match item.get("type").and_then(|v| v.as_str()) {
                Some("message") => {
                    if let Some(parts) = item.get("content").and_then(|v| v.as_array()) {
                        for p in parts {
                            if let Some(t) = p.get("text").and_then(|v| v.as_str()) {
                                content.push(serde_json::json!({ "type": "text", "text": t }));
                            }
                        }
                    }
                }
                Some("function_call") => {
                    has_tool_use = true;
                    let input_val: Value = item
                        .get("arguments")
                        .and_then(|v| v.as_str())
                        .and_then(|s| serde_json::from_str(s).ok())
                        .unwrap_or_else(|| serde_json::json!({}));
                    content.push(serde_json::json!({
                        "type": "tool_use",
                        "id": item.get("call_id").and_then(|v| v.as_str()).unwrap_or("toolu_0"),
                        "name": item.get("name").and_then(|v| v.as_str()).unwrap_or(""),
                        "input": input_val
                    }));
                }
                _ => {}
            }
        }
    }

    let input_tokens = resp
        .pointer("/usage/input_tokens")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let cache_read = resp
        .pointer("/usage/input_tokens_details/cached_tokens")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let output_tokens = resp
        .pointer("/usage/output_tokens")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);

    serde_json::json!({
        "id": id,
        "type": "message",
        "role": "assistant",
        "model": requested_model,
        "content": content,
        "stop_reason": if has_tool_use { "tool_use" } else { "end_turn" },
        "stop_sequence": Value::Null,
        "usage": {
            "input_tokens": input_tokens.saturating_sub(cache_read),
            "cache_read_input_tokens": cache_read,
            "cache_creation_input_tokens": 0,
            "output_tokens": output_tokens
        }
    })
}

/// Fast approximate token counter for `POST /v1/messages/count_tokens`.
pub fn estimate_anthropic_input_tokens(body: &Value) -> i64 {
    let serialized = body.to_string();
    ((serialized.len() as f64) / 3.8).ceil() as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_anthropic_to_openai_roundtrip() {
        let req = serde_json::json!({
            "model": "claude-sonnet-4-5",
            "system": "Be concise",
            "messages": [{"role": "user", "content": "Say hi"}]
        });
        let oa = anthropic_messages_to_openai_responses(&req, Some("gpt-6.3-astra"), Some("fast-2026")).unwrap();
        assert_eq!(oa["model"], "gpt-6.3-astra");
        assert_eq!(oa["service_tier"], "priority");
        assert_eq!(oa["instructions"], "Be concise");

        let resp = serde_json::json!({
            "id": "resp_x",
            "output": [{"type": "message", "content": [{"type": "output_text", "text": "Hi!"}]}],
            "usage": {"input_tokens": 100, "output_tokens": 5, "input_tokens_details": {"cached_tokens": 60}}
        });
        let anth = openai_responses_to_anthropic_message(&resp, "claude-sonnet-4-5");
        assert_eq!(anth["content"][0]["text"], "Hi!");
        assert_eq!(anth["usage"]["input_tokens"], 40);
        assert_eq!(anth["usage"]["cache_read_input_tokens"], 60);
    }
}
