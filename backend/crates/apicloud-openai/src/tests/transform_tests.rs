use super::*;
use crate::fingerprint::{
    CODEX_FINGERPRINT_MODE_KEY, CODEX_FINGERPRINT_SEED_KEY, generate_fingerprint_seed,
    resolve_codex_fingerprint_ids,
};
use crate::test_support::{DetRng, mk_test_account};
use apicloud_core::domain::AccountAuthType;
use http::{HeaderMap, HeaderValue};
use serde_json::{Value, json};

#[test]
fn test_parse_unique_json_object_and_ingress_meta_all_branches() {
    // 1. Valid request with /reasoning/effort taking precedence over top-level reasoning_effort
    let body = br#"{
        "model": "  gpt-5.4  ",
        "stream": true,
        "previous_response_id": "resp_prev_1",
        "prompt_cache_key": "pck_1",
        "reasoning": { "effort": "high" },
        "reasoning_effort": "low",
        "service_tier": "priority"
    }"#;
    let (val, meta) = parse_and_validate_ingress(body).unwrap();
    assert!(val.is_object());
    assert_eq!(meta.model, "gpt-5.4");
    assert!(meta.stream);
    assert_eq!(meta.previous_response_id.as_deref(), Some("resp_prev_1"));
    assert_eq!(meta.prompt_cache_key.as_deref(), Some("pck_1"));
    assert_eq!(meta.reasoning_effort.as_deref(), Some("high"));
    assert_eq!(meta.service_tier.as_deref(), Some("priority"));

    // 2. Fallback to top-level reasoning_effort & default stream=false
    let body2 = br#"{"model":"gpt-4.1","reasoning_effort":"medium"}"#;
    let (_, meta2) = parse_and_validate_ingress(body2).unwrap();
    assert!(!meta2.stream);
    assert_eq!(meta2.reasoning_effort.as_deref(), Some("medium"));

    // 2b. Numeric positive integer reasoning.effort / reasoning_effort supported; 0/negative/float ignored
    let (_, num_nested) =
        parse_and_validate_ingress(br#"{"model":"gpt-5.4","reasoning":{"effort":4}}"#).unwrap();
    assert_eq!(num_nested.reasoning_effort.as_deref(), Some("4"));
    let (_, num_top) =
        parse_and_validate_ingress(br#"{"model":"gpt-5.4","reasoning_effort":2}"#).unwrap();
    assert_eq!(num_top.reasoning_effort.as_deref(), Some("2"));
    for ignored in [
        br#"{"model":"gpt-5.4","reasoning":{"effort":0}}"# as &[u8],
        br#"{"model":"gpt-5.4","reasoning":{"effort":-1}}"#,
        br#"{"model":"gpt-5.4","reasoning":{"effort":1.5}}"#,
        br#"{"model":"gpt-5.4","reasoning_effort":0}"#,
    ] {
        let (_, m) = parse_and_validate_ingress(ignored).unwrap();
        assert_eq!(m.reasoning_effort, None, "payload={:?}", std::str::from_utf8(ignored));
    }

    // 3. F-046 / R2-004 / R2-031 / R2-243: Duplicate top-level key rejected with DUPLICATE_JSON_KEY (sanitized message)
    let dup = br#"{"model":"gpt-5.4-mini","model":"forbidden-model"}"#;
    let err = parse_and_validate_ingress(dup).unwrap_err();
    match err {
        AppError::Api {
            status,
            code,
            message,
            ..
        } => {
            assert_eq!(status, 400);
            assert_eq!(code, "DUPLICATE_JSON_KEY");
            assert_eq!(message, "Invalid JSON body: duplicate top-level key");
            assert!(!message.contains("at line"));
        }
        other => panic!("expected DUPLICATE_JSON_KEY, got {other:?}"),
    }

    // 4. Malformed JSON and non-object top-level values rejected with INVALID_JSON (sanitized message)
    for bad in [
        b"{broken" as &[u8],
        b"123",
        b"[]",
        b"\"hello\"",
        b"null",
        b"true",
        b"",
    ] {
        let err = parse_unique_json_object(bad).unwrap_err();
        match err {
            AppError::Api {
                status,
                code,
                message,
                ..
            } => {
                assert_eq!(status, 400);
                assert_eq!(code, "INVALID_JSON");
                assert_eq!(message, "Malformed JSON body: expected a valid JSON object");
                assert!(!message.contains("at line"));
            }
            other => panic!("expected INVALID_JSON for {:?}, got {other:?}", bad),
        }
    }

    // 5. R2-041: NUL bytes rejected in every metadata field
    for payload in [
        r#"{"model":"gpt-5.4\u0000evil"}"#,
        r#"{"model":"gpt-5.4","previous_response_id":"resp_\u00001"}"#,
        r#"{"model":"gpt-5.4","prompt_cache_key":"k\u00001"}"#,
        r#"{"model":"gpt-5.4","reasoning":{"effort":"high\u0000"}}"#,
        r#"{"model":"gpt-5.4","reasoning_effort":"low\u0000"}"#,
        r#"{"model":"gpt-5.4","service_tier":"flex\u0000"}"#,
    ] {
        let err = parse_and_validate_ingress(payload.as_bytes()).unwrap_err();
        match err {
            AppError::Api { status, code, .. } => {
                assert_eq!(status, 400);
                assert_eq!(code, "INVALID_INPUT");
            }
            other => panic!("expected INVALID_INPUT for {payload}, got {other:?}"),
        }
    }
}

#[test]
fn test_transform_for_codex_oauth_full_branch_matrix() {
    // 1. Non-object body rejected
    assert!(
        transform_for_codex_oauth(json!([1, 2]), "gpt-5.4", false, None, None, false, None)
            .is_err()
    );

    // 2. Strips all 15 unsupported fields, coerces system -> developer, preserves additional_tools,
    //    applies force_tier, handles reasoning/include & non-array include, and strips spark image_generation
    let raw = json!({
        "model": "orig-model",
        "instructions": "   ",
        "input": [
            { "type": "message", "role": "system", "content": [{"type": "input_text", "text": "sys"}] },
            { "type": "additional_tools", "tools": [{"type": "function", "name": "f1"}] }
        ],
        "tools": [
            { "type": "image_generation" },
            { "type": "function", "name": "keep_me" }
        ],
        "parallel_tool_calls": true,
        "reasoning": { "effort": "high" },
        "include": "not-an-array",
        "max_output_tokens": 100,
        "max_completion_tokens": 100,
        "max_tool_calls": 5,
        "temperature": 0.7,
        "top_p": 0.9,
        "frequency_penalty": 0.1,
        "presence_penalty": 0.2,
        "user": "u1",
        "metadata": { "k": "v" },
        "prompt_cache_retention": "24h",
        "prompt_cache_breakpoint": 1,
        "safety_identifier": "sid",
        "stream_options": { "include_usage": true },
        "truncation": "auto",
        "stop_sequences": ["END"]
    });
    let bytes = transform_for_codex_oauth(
        raw,
        "gpt-5.3-codex-spark",
        false,
        Some("priority"),
        Some("derived-key"),
        false,
        None,
    )
    .unwrap();
    let v: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(v["model"], "gpt-5.3-codex-spark");
    assert_eq!(v["store"], false);
    assert_eq!(v["stream"], true);
    assert_eq!(v["service_tier"], "priority");
    assert_eq!(v["instructions"], CODEX_DEFAULTS.default_instructions);
    assert_eq!(v["input"][0]["role"], "developer");
    assert_eq!(v["parallel_tool_calls"], true); // kept because tools/additional_tools present
    assert_eq!(v["include"], json!(["reasoning.encrypted_content"]));
    assert_eq!(v["prompt_cache_key"], "derived-key");
    // image_generation stripped on spark model while function tool kept
    let tools = v["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0]["name"], "keep_me");
    for stripped in [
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
        assert!(v.get(stripped).is_none(), "field {stripped} must be removed");
    }

    // 3. responses_lite forces parallel_tool_calls=false; existing include entry not duplicated;
    //    non-spark keeps image_generation; existing instructions & prompt_cache_key preserved;
    //    fingerprint_ids applied when not compact
    let seed = generate_fingerprint_seed();
    let acc = mk_test_account(
        1,
        AccountAuthType::Oauth,
        json!({}),
        json!({
            CODEX_FINGERPRINT_MODE_KEY: "full",
            CODEX_FINGERPRINT_SEED_KEY: seed,
        }),
    );
    let fp = resolve_codex_fingerprint_ids(&acc, &HeaderMap::new(), "off").unwrap();
    let raw2 = json!({
        "model": "gpt-5.4",
        "instructions": "Keep custom instructions",
        "input": "plain string input",
        "tools": [{ "type": "image_generation" }],
        "parallel_tool_calls": true,
        "reasoning": { "effort": "medium" },
        "include": ["reasoning.encrypted_content", "message.output_text.logprobs"],
        "prompt_cache_key": "explicit-key"
    });
    let out2 = transform_for_codex_oauth(
        raw2,
        "gpt-5.4",
        false,
        None,
        Some("ignored-derived"),
        true,
        Some(&fp),
    )
    .unwrap();
    let v2: Value = serde_json::from_slice(&out2).unwrap();
    assert_eq!(v2["instructions"], "Keep custom instructions");
    assert_eq!(v2["parallel_tool_calls"], false); // responses_lite
    assert_eq!(v2["tools"].as_array().unwrap().len(), 1); // non-spark keeps image_generation
    assert_eq!(v2["include"].as_array().unwrap().len(), 2); // no duplicate
    assert_eq!(v2["input"][0]["content"][0]["text"], "plain string input");
    assert_eq!(
        v2["client_metadata"]["x-codex-installation-id"],
        fp.installation_id
    );
    assert_eq!(v2["prompt_cache_key"], fp.session_id.as_deref().unwrap());

    // 4. Compact mode removes store/stream/parallel_tool_calls/client_metadata, skips fingerprint body,
    //    removes null/blank instructions, preserves non-empty instructions
    let compact_blank = json!({
        "model": "gpt-5.4",
        "store": true,
        "stream": true,
        "parallel_tool_calls": true,
        "client_metadata": { "x": 1 },
        "instructions": "   ",
        "input": []
    });
    let cb = transform_for_codex_oauth(
        compact_blank,
        "gpt-5.4",
        true,
        None,
        Some(""),
        false,
        Some(&fp),
    )
    .unwrap();
    let cv: Value = serde_json::from_slice(&cb).unwrap();
    assert!(cv.get("store").is_none());
    assert!(cv.get("stream").is_none());
    assert!(cv.get("parallel_tool_calls").is_none());
    assert!(cv.get("client_metadata").is_none());
    assert!(cv.get("instructions").is_none());
    assert!(cv.get("prompt_cache_key").is_none());

    let compact_keep = json!({
        "model": "gpt-5.4",
        "instructions": "Summarize concisely",
        "stream_options": { "reasoning_summary_delivery": "sequential_cutoff" },
        "input": []
    });
    let ck = transform_for_codex_oauth(compact_keep, "gpt-5.4", true, None, None, false, None)
        .unwrap();
    let ckv: Value = serde_json::from_slice(&ck).unwrap();
    assert_eq!(ckv["instructions"], "Summarize concisely");
    assert!(ckv.get("stream_options").is_none());

    // 5. stream_options whitelist retains only non-empty `reasoning_summary_delivery` on non-compact requests
    let so_keep = json!({
        "model": "gpt-5.4",
        "input": "hi",
        "stream_options": {
            "reasoning_summary_delivery": "sequential_cutoff",
            "include_usage": true,
            "extra_field": "drop_me"
        }
    });
    let so_bytes =
        transform_for_codex_oauth(so_keep, "gpt-5.4", false, None, None, false, None).unwrap();
    let so_v: Value = serde_json::from_slice(&so_bytes).unwrap();
    assert_eq!(
        so_v["stream_options"],
        json!({ "reasoning_summary_delivery": "sequential_cutoff" })
    );

    // Blank / non-string `reasoning_summary_delivery` removes `stream_options` completely
    for bad_so in [
        json!({ "reasoning_summary_delivery": "   " }),
        json!({ "reasoning_summary_delivery": "" }),
        json!({ "reasoning_summary_delivery": 123 }),
        json!("not-an-object"),
    ] {
        let req = json!({ "model": "gpt-5.4", "input": "hi", "stream_options": bad_so });
        let out = transform_for_codex_oauth(req, "gpt-5.4", false, None, None, false, None).unwrap();
        let v: Value = serde_json::from_slice(&out).unwrap();
        assert!(v.get("stream_options").is_none(), "bad_so={bad_so}");
    }
}

#[test]
fn test_strip_invalid_encrypted_content_recursive_and_selective() {
    // Invalid JSON returns 400 INVALID_JSON
    assert!(strip_invalid_encrypted_content(b"{bad").is_err());

    let payload = json!({
        "model": "gpt-5.4",
        "previous_response_id": "resp_old_acc",
        "nested": {
            "encrypted_content": "enc_nested",
            "id": "rs_nested"
        },
        "input": [
            "raw-non-object-entry",
            { "type": "reasoning", "id": "rs_hollow1", "encrypted_content": "enc1" },
            { "type": "reasoning", "id": "rs_hollow2", "summary": [], "content": [] },
            { "type": "reasoning", "id": "rs_keep_summary", "encrypted_content": "enc2", "summary": [{"type": "summary_text", "text": "thought"}] },
            { "type": "reasoning", "id": "rs_keep_content", "content": [{"type": "reasoning_text", "text": "step"}] },
            { "type": "message", "id": "msg_123", "role": "assistant", "content": [] },
            { "type": "function_call", "id": "fc_456", "name": "f", "arguments": "{}" },
            { "type": "custom", "id": "rs_789" },
            { "type": "custom", "id": "keep_custom_id" }
        ]
    });
    let (stripped_bytes, removed) =
        strip_invalid_encrypted_content(&serde_json::to_vec(&payload).unwrap()).unwrap();
    assert!(removed >= 6, "removed={removed}");
    let v: Value = serde_json::from_slice(&stripped_bytes).unwrap();
    assert!(v.get("previous_response_id").is_none());
    assert!(v["nested"].get("encrypted_content").is_none());
    assert!(v["nested"].get("id").is_none());

    let arr = v["input"].as_array().unwrap();
    // 2 hollow reasoning items removed out of 9 -> 7 remain
    assert_eq!(arr.len(), 7);
    assert_eq!(arr[0], "raw-non-object-entry");
    assert!(arr[1].get("id").is_none()); // rs_keep_summary id removed
    assert!(arr[1].get("encrypted_content").is_none());
    assert!(arr[2].get("id").is_none()); // rs_keep_content id removed
    assert!(arr[3].get("id").is_none()); // msg_123 removed
    assert!(arr[4].get("id").is_none()); // fc_456 removed
    assert!(arr[5].get("id").is_none()); // rs_789 removed
    assert_eq!(arr[6]["id"], "keep_custom_id"); // non-OpenAI prefix preserved
}

#[test]
fn test_strip_compaction_summary_and_all_item_ids_preserving_call_id() {
    let mut input = vec![
        json!({ "type": "compaction", "encrypted_content": "enc_c1" }),
        json!({ "type": "context_compaction", "encrypted_content": "enc_c2" }),
        json!({ "type": "compaction_summary", "summary": "old summary without encrypted_content" }),
        json!({ "type": "compaction", "note": "plain without encrypted_content kept" }),
    ];
    let item_types = [
        "message",
        "function_call",
        "function_call_output",
        "custom_tool_call",
        "custom_tool_call_output",
        "local_shell_call",
        "local_shell_call_output",
        "computer_call",
        "computer_call_output",
        "web_search_call",
        "file_search_call",
        "code_interpreter_call",
        "image_generation_call",
        "mcp_call",
        "mcp_approval_request",
        "mcp_approval_response",
        "mcp_list_tools",
    ];
    for (idx, ty) in item_types.iter().enumerate() {
        input.push(json!({
            "type": ty,
            "id": format!("custom_opaque_{idx}"),
            "call_id": format!("call_keep_{idx}")
        }));
    }

    let mut payload = json!({ "model": "gpt-5.4", "input": input });
    let removed = strip_invalid_encrypted_content_in_value(&mut payload);
    assert_eq!(
        removed,
        3 + item_types.len(),
        "must drop 3 compaction items and count all stripped item ids"
    );

    let arr = payload["input"].as_array().unwrap();
    assert_eq!(arr.len(), 1 + item_types.len());
    assert_eq!(arr[0]["type"], "compaction");
    for (idx, ty) in item_types.iter().enumerate() {
        let item = &arr[1 + idx];
        assert_eq!(item["type"], *ty);
        assert!(item.get("id").is_none(), "item type {ty} must have `id` stripped");
        assert_eq!(
            item["call_id"],
            format!("call_keep_{idx}"),
            "item type {ty} must strictly preserve `call_id`"
        );
    }
}

#[test]
fn test_chat_completions_to_responses_all_roles_nulls_tools_and_params() {
    // Non-object rejected
    assert!(chat_completions_to_responses(&json!(123)).is_err());

    let req = json!({
        "model": "gpt-5.4",
        "stream": true,
        "reasoning_effort": "high",
        "service_tier": "priority",
        "prompt_cache_key": "ck-1",
        "tool_choice": "auto",
        "parallel_tool_calls": true,
        "temperature": 0.4,
        "top_p": null,
        "stream_options": { "include_usage": true },
        "max_tokens": 512,
        "response_format": { "type": "json_object" },
        "messages": [
            { "role": "system", "content": "Sys string" },
            { "role": "developer", "content": [{ "type": "text", "text": "Dev part 1" }, { "type": "text", "text": "Dev part 2" }] },
            { "role": "system", "content": [{ "type": "non_text" }] },
            { "role": "system", "content": null },
            {
                "role": "user",
                "content": [
                    { "type": "text", "text": "Look at this" },
                    { "type": "image_url", "image_url": { "url": "https://img/a.png", "detail": "low" } },
                    { "type": "image_url", "image_url": { "url": "https://img/b.png" } },
                    { "type": "unknown_part", "foo": "bar" }
                ]
            },
            { "role": "user", "content": "Simple user string" },
            {
                "role": "assistant",
                "content": [
                    { "type": "text", "text": "Checking..." },
                    { "type": "refusal", "refusal": "partial refusal" },
                    // F-071 regression: assistant image_url MUST NOT convert to input_image
                    { "type": "image_url", "image_url": { "url": "https://img/no.png" } }
                ],
                "refusal": "top refusal",
                "tool_calls": [
                    { "id": "call_1", "type": "function", "function": { "name": "search", "arguments": "{\"q\":\"rust\"}" } },
                    { "id": "call_2", "type": "function", "function": { "name": "obj_args", "arguments": { "k": 1 } } },
                    { "type": "function", "function": { "name": "null_args", "arguments": null } },
                    { "id": "call_skip", "type": "function", "function": { "name": "", "arguments": "{}" } }
                ]
            },
            {
                "role": "assistant",
                "content": null,
                "tool_calls": [
                    { "id": "call_only", "type": "function", "function": { "name": "ping", "arguments": "{}" } }
                ]
            },
            { "role": "tool", "tool_call_id": "call_1", "content": "ok-text" },
            { "role": "tool", "tool_call_id": "call_2", "content": null },
            { "role": "tool", "content": { "result": 42 } }
        ],
        "tools": [
            {
                "type": "function",
                "function": {
                    "name": "search",
                    "description": "Web search",
                    "parameters": { "type": "object", "properties": { "q": { "type": "string" } } },
                    "strict": true
                }
            },
            {
                "type": "function",
                "function": {
                    "name": "null_fields",
                    "description": null,
                    "parameters": null
                }
            },
            { "type": "not_function" }
        ]
    });

    let out = chat_completions_to_responses(&req).unwrap();
    assert_eq!(out["model"], "gpt-5.4");
    assert_eq!(out["stream"], true);
    assert_eq!(out["reasoning"]["effort"], "high");
    assert_eq!(out["service_tier"], "priority");
    assert_eq!(out["prompt_cache_key"], "ck-1");
    assert_eq!(out["tool_choice"], "auto");
    assert_eq!(out["parallel_tool_calls"], true);
    assert_eq!(out["temperature"], 0.4);
    assert!(out.get("top_p").is_none()); // null skipped
    assert_eq!(out["max_output_tokens"], 512);
    assert_eq!(out["text"]["format"]["type"], "json_object");
    assert_eq!(out["instructions"], "Sys string\n\nDev part 1\nDev part 2");

    let input = out["input"].as_array().unwrap();
    // User multimodal message
    assert_eq!(input[0]["role"], "user");
    let u0_parts = input[0]["content"].as_array().unwrap();
    assert_eq!(u0_parts.len(), 3);
    assert_eq!(u0_parts[0]["type"], "input_text");
    assert_eq!(u0_parts[1]["type"], "input_image");
    assert_eq!(u0_parts[1]["detail"], "low");
    assert!(u0_parts[2].get("detail").is_none());

    // Assistant message preserves text + block refusal + top refusal, drops image_url (F-071, R2-231)
    let asst_msg = &input[2];
    assert_eq!(asst_msg["role"], "assistant");
    let a_parts = asst_msg["content"].as_array().unwrap();
    assert_eq!(a_parts.len(), 3);
    assert_eq!(a_parts[0]["type"], "output_text");
    assert_eq!(a_parts[1]["type"], "refusal");
    assert_eq!(a_parts[1]["refusal"], "partial refusal");
    assert_eq!(a_parts[2]["type"], "refusal");
    assert_eq!(a_parts[2]["refusal"], "top refusal");

    // Tool calls mapped (3 valid + 1 from tool-only assistant; empty name skipped)
    let fcalls: Vec<&Value> = input
        .iter()
        .filter(|i| i["type"] == "function_call")
        .collect();
    assert_eq!(fcalls.len(), 4);
    assert_eq!(fcalls[0]["call_id"], "call_1");
    assert_eq!(fcalls[1]["arguments"], "{\"k\":1}");
    assert_eq!(fcalls[2]["call_id"], "call_0");
    assert_eq!(fcalls[2]["arguments"], "{}");
    assert_eq!(fcalls[3]["call_id"], "call_only");

    // Tool outputs (R2-231: null content -> empty string "", NOT "null")
    let fouts: Vec<&Value> = input
        .iter()
        .filter(|i| i["type"] == "function_call_output")
        .collect();
    assert_eq!(fouts.len(), 3);
    assert_eq!(fouts[0]["output"], "ok-text");
    assert_eq!(fouts[1]["output"], "");
    assert_eq!(fouts[2]["call_id"], "fc_0");
    assert_eq!(fouts[2]["output"], "{\"result\":42}");

    // Tools mapped cleanly (R2-059 strict, R2-231 null description/parameters)
    let tools = out["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 2);
    assert_eq!(tools[0]["strict"], true);
    assert!(tools[1].get("description").is_none());
    assert_eq!(tools[1]["parameters"]["type"], "object");

    // max_completion_tokens takes precedence over max_tokens
    let max_pref = chat_completions_to_responses(&json!({
        "model": "gpt-5.4",
        "max_completion_tokens": 128,
        "max_tokens": 999,
        "messages": []
    }))
    .unwrap();
    assert_eq!(max_pref["max_output_tokens"], 128);
}

#[test]
fn test_responses_json_to_chat_completion_all_outputs_and_finish_reasons() {
    // 1. Full message + refusal + reasoning + tool_calls -> finish_reason="tool_calls"
    let resp_tools = json!({
        "id": "resp_full",
        "status": "completed",
        "output": [
            {
                "type": "reasoning",
                "summary": [{ "text": "step 1" }, { "text": "step 2" }]
            },
            {
                "type": "message",
                "content": [
                    { "type": "output_text", "text": "Hello " },
                    { "type": "output_text", "text": "world" },
                    { "type": "refusal", "refusal": "careful" }
                ]
            },
            {
                "type": "function_call",
                "call_id": "call_xyz",
                "name": "run_cmd",
                "arguments": "{\"x\":1}"
            },
            { "type": "other_unknown_item" }
        ],
        "usage": {
            "input_tokens": 100,
            "output_tokens": 40,
            "input_tokens_details": { "cached_tokens": 60 },
            "output_tokens_details": { "reasoning_tokens": 15 }
        }
    });
    let cc = responses_json_to_chat_completion(&resp_tools, "gpt-5.4");
    assert_eq!(cc["id"], "resp_full");
    assert_eq!(cc["object"], "chat.completion");
    assert_eq!(cc["model"], "gpt-5.4");
    assert_eq!(cc["choices"][0]["finish_reason"], "tool_calls");
    assert_eq!(cc["choices"][0]["message"]["content"], "Hello world");
    assert_eq!(cc["choices"][0]["message"]["refusal"], "careful");
    assert_eq!(
        cc["choices"][0]["message"]["reasoning_content"],
        "step 1\nstep 2"
    );
    assert_eq!(cc["choices"][0]["message"]["tool_calls"][0]["id"], "call_xyz");
    assert_eq!(cc["usage"]["prompt_tokens"], 100);
    assert_eq!(cc["usage"]["completion_tokens"], 40);
    assert_eq!(cc["usage"]["total_tokens"], 140);
    assert_eq!(cc["usage"]["prompt_tokens_details"]["cached_tokens"], 60);
    assert_eq!(cc["usage"]["completion_tokens_details"]["reasoning_tokens"], 15);

    // 2. F-047 / R2-059: status="incomplete" -> "length" vs "content_filter" (never "stop")
    let inc_len = responses_json_to_chat_completion(
        &json!({
            "status": "incomplete",
            "incomplete_details": { "reason": "max_output_tokens" },
            "output": []
        }),
        "gpt-5.4",
    );
    assert_eq!(inc_len["id"], "chatcmpl-apicloud");
    assert_eq!(inc_len["choices"][0]["finish_reason"], "length");

    let inc_cf = responses_json_to_chat_completion(
        &json!({
            "id": "resp_cf",
            "status": "incomplete",
            "incomplete_details": { "reason": "content_filter" },
            "output": []
        }),
        "gpt-5.4",
    );
    assert_eq!(inc_cf["choices"][0]["finish_reason"], "content_filter");

    // 3. Normal completed text + malformed non-array content/summary items -> finish_reason="stop"
    let done = responses_json_to_chat_completion(
        &json!({
            "id": "resp_ok",
            "status": "completed",
            "output": [
                { "type": "message", "content": "not-an-array" },
                { "type": "reasoning", "summary": "not-an-array" },
                { "type": "reasoning", "summary": [{ "no_text": 1 }] }
            ]
        }),
        "gpt-5.4",
    );
    assert_eq!(done["choices"][0]["finish_reason"], "stop");
}

#[test]
fn test_estimate_input_tokens_safe_all_media_and_scalar_branches() {
    let val = json!({
        "model": "gpt-5.4",
        "num": 42,
        "flag": true,
        "empty": null,
        "input": [
            { "type": "input_image", "detail": "low", "image_url": "https://x/1.png" },
            { "type": "image_url", "image_url": { "url": "https://x/2.png", "detail": "low" } },
            { "type": "input_image", "detail": "high", "image_url": "https://x/3.png" },
            { "type": "input_file", "file_data": "A".repeat(100_000) },
            { "type": "input_audio", "data": "B".repeat(100_000) },
            format!("data:audio/wav;base64,{}", "C".repeat(100_000)),
            format!("data:application/pdf;base64,{}", "D".repeat(100_000)),
            format!("DATA:IMAGE/PNG;BASE64,{}", "E".repeat(100_000))
        ]
    });
    let est = estimate_input_tokens_safe(&val);
    // Expected media tokens: 85 + 85 + 765 + 1000 + 1000 + 1000 + 1000 + 765 = 5700 + small text overhead
    assert!(
        (5700..5900).contains(&est),
        "unexpected multimodal token estimate: {est}"
    );
}

#[tokio::test]
async fn test_compress_zstd_sync_and_async_offload_roundtrip() {
    // Small payload (< 64 KiB) hits inline path
    let small = Bytes::from_static(b"hello apicloud zstd compression test");
    let c_small = compress_zstd_async(small.clone()).await.unwrap();
    let d_small = zstd::stream::decode_all(&c_small[..]).unwrap();
    assert_eq!(d_small, &small[..]);

    // Large payload (>= 64 KiB) hits tokio::task::spawn_blocking path (R2-216)
    let large = Bytes::from(vec![b'Z'; 96 * 1024]);
    let c_large = compress_zstd_async(large.clone()).await.unwrap();
    assert!(c_large.len() < large.len());
    let d_large = zstd::stream::decode_all(&c_large[..]).unwrap();
    assert_eq!(d_large, &large[..]);
}

#[tokio::test]
async fn test_compress_zstd_boundaries_high_entropy_magic_and_corrupt_decode() {
    const ZSTD_MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];

    // Empty payload roundtrip + valid zstd frame magic
    let empty_compressed = compress_zstd_async(Bytes::new()).await.unwrap();
    assert!(empty_compressed.starts_with(&ZSTD_MAGIC));
    assert_eq!(zstd::stream::decode_all(&empty_compressed[..]).unwrap(), b"");

    // Exact 64 KiB offload threshold boundaries (inline vs spawn_blocking)
    for size in [65_535usize, 65_536, 65_537] {
        let payload = Bytes::from(
            (0..size)
                .map(|i| ((i * 31 + 17) & 0xff) as u8)
                .collect::<Vec<_>>(),
        );
        let compressed = compress_zstd_async(payload.clone()).await.unwrap();
        assert!(
            compressed.starts_with(&ZSTD_MAGIC),
            "missing zstd magic at size={size}"
        );
        let decoded = zstd::stream::decode_all(&compressed[..]).unwrap();
        assert_eq!(decoded, &payload[..], "roundtrip mismatch at size={size}");
    }

    // High-entropy incompressible payload above 64 KiB threshold
    let mut rng = DetRng::new(0x257D_0014_C0DE_BEEF);
    let high_entropy = Bytes::from(rng.random_bytes(70 * 1024));
    let compressed_hi = compress_zstd_async(high_entropy.clone()).await.unwrap();
    assert!(compressed_hi.starts_with(&ZSTD_MAGIC));
    assert_eq!(
        zstd::stream::decode_all(&compressed_hi[..]).unwrap(),
        &high_entropy[..]
    );

    // Corrupt / truncated frames fail cleanly without panic
    assert!(zstd::stream::decode_all(&b"not-a-zstd-frame"[..]).is_err());
    assert!(zstd::stream::decode_all(&compressed_hi[..8]).is_err());
}

#[test]
fn test_parse_unique_json_object_rejects_excessive_top_level_keys() {
    let mut parts_256 = Vec::with_capacity(256);
    for i in 0..256 {
        parts_256.push(format!("\"k{i}\":{i}"));
    }
    let body_256 = format!("{{{}}}", parts_256.join(","));
    let parsed = parse_unique_json_object(body_256.as_bytes()).expect("256 keys should succeed");
    assert_eq!(parsed.as_object().map(|m| m.len()), Some(256));

    let mut parts_257 = parts_256;
    parts_257.push("\"k256\":256".to_string());
    let body_257 = format!("{{{}}}", parts_257.join(","));
    let err = parse_unique_json_object(body_257.as_bytes()).unwrap_err();
    assert_eq!(err.status_code(), 400);
    assert!(err.to_string().contains("too many top-level JSON keys"));
}

#[test]
fn test_derive_session_hash_precedence_and_determinism() {
    let empty = HeaderMap::new();
    assert_eq!(derive_session_hash(&empty, None), None);
    assert_eq!(derive_session_hash(&empty, Some("   ")), None);

    let from_pck = derive_session_hash(&empty, Some("  my-pck  ")).unwrap();
    assert_eq!(from_pck.len(), 32);
    assert_eq!(from_pck, derive_session_hash(&empty, Some("my-pck")).unwrap());

    // Priority order: session-id > session_id > conversation_id > x-session-affinity > x-session-id > x-conversation-id > pck
    let mut h = HeaderMap::new();
    h.insert("x-conversation-id", HeaderValue::from_static("   ")); // blank skipped
    assert_eq!(derive_session_hash(&h, Some("my-pck")).as_deref(), Some(from_pck.as_str()));

    let mut prev = from_pck;
    for name in [
        "x-conversation-id",
        "x-session-id",
        "x-session-affinity",
        "conversation_id",
        "session_id",
        "session-id",
    ] {
        h.insert(name, HeaderValue::from_str(&format!("val-{name}")).unwrap());
        let next = derive_session_hash(&h, Some("my-pck")).unwrap();
        assert_eq!(next.len(), 32);
        assert_ne!(next, prev, "higher priority header {name} must override");
        prev = next;
    }
}

#[test]
fn test_deterministic_fuzz_transform_malformed_json_type_boundaries() {
    let mut rng = DetRng::new(0x5151_7E01_CAFE_BEEF);
    let weird_values = [
        json!(null),
        json!(true),
        json!(false),
        json!(0),
        json!(-999999999999i64),
        json!(12.345),
        json!(""),
        json!("   "),
        json!("中文🚀🔥"),
        json!([]),
        json!([null, 1, "x", {}]),
        json!({}),
        json!({"effort": 123, "type": null}),
    ];

    for iter in 0..200 {
        let mut obj = serde_json::Map::new();
        for key in [
            "model",
            "stream",
            "input",
            "messages",
            "tools",
            "reasoning",
            "reasoning_effort",
            "include",
            "instructions",
            "parallel_tool_calls",
            "prompt_cache_key",
            "previous_response_id",
            "service_tier",
            "response_format",
            "max_tokens",
            "max_completion_tokens",
        ] {
            if rng.next_bool() {
                let pick = &weird_values[rng.next_usize(weird_values.len())];
                obj.insert(key.to_string(), pick.clone());
            }
        }
        let val = Value::Object(obj);
        let raw = serde_json::to_vec(&val).unwrap();

        // Verify strong structural & safety invariants across all transform entry points
        let (parsed_val, meta) = parse_and_validate_ingress(&raw)
            .expect("unique valid JSON object without NUL bytes must parse");
        assert!(parsed_val.is_object());
        assert!(!meta.model.contains('\0'));

        let is_compact = iter % 3 == 0;
        let transformed = transform_for_codex_oauth(
            val.clone(),
            "gpt-5.4",
            is_compact,
            if iter % 5 == 0 { Some("priority") } else { None },
            Some("fuzz-ck"),
            iter % 4 == 0,
            None,
        )
        .expect("object input transform must succeed");
        let tv: Value = serde_json::from_slice(&transformed).expect("output must be valid JSON");
        assert_eq!(tv["model"], "gpt-5.4");
        if is_compact {
            assert!(tv.get("store").is_none());
            assert!(tv.get("stream").is_none());
        } else {
            assert_eq!(tv["store"], false);
            assert_eq!(tv["stream"], true);
        }

        let resp_req = chat_completions_to_responses(&val).expect("object chat req must convert");
        assert!(resp_req["input"].is_array());

        let chat_resp = responses_json_to_chat_completion(&val, "gpt-5.4");
        assert_eq!(chat_resp["object"], "chat.completion");
        assert!(matches!(
            chat_resp["choices"][0]["finish_reason"].as_str(),
            Some("stop" | "length" | "content_filter" | "tool_calls")
        ));

        let (stripped, _) = strip_invalid_encrypted_content(&raw)
            .expect("valid JSON must strip cleanly");
        assert!(serde_json::from_slice::<Value>(&stripped).is_ok());

        let est = estimate_input_tokens_safe(&val);
        assert!(est >= 0);
    }
}

#[test]
fn test_strip_invalid_encrypted_content_drops_encrypted_compaction_items() {
    let payload = json!({
        "model": "gpt-5.4",
        "input": [
            { "type": "compaction", "id": "cmp_1", "encrypted_content": "enc_cmp_1" },
            { "type": "context_compaction", "id": "cmp_2", "encrypted_content": "enc_cmp_2" },
            { "type": "compaction", "id": "cmp_plain", "summary": "keep non-encrypted" },
            { "type": "message", "role": "user", "content": [{ "type": "input_text", "text": "hello" }] }
        ]
    });
    let (stripped_bytes, removed) =
        strip_invalid_encrypted_content(&serde_json::to_vec(&payload).unwrap()).unwrap();
    assert_eq!(removed, 2, "must drop both encrypted compaction items cleanly");
    let v: Value = serde_json::from_slice(&stripped_bytes).unwrap();
    let arr = v["input"].as_array().unwrap();
    assert_eq!(arr.len(), 2);
    assert_eq!(arr[0]["id"], "cmp_plain");
    assert_eq!(arr[1]["role"], "user");
}

#[test]
fn test_has_unstrippable_account_bound_reference_matrix() {
    // Clean request without references -> false
    assert!(!has_unstrippable_account_bound_reference(&json!({
        "model": "gpt-5.4",
        "input": [{ "type": "message", "role": "user", "content": "hi" }]
    })));

    // Empty / null / whitespace values -> false
    assert!(!has_unstrippable_account_bound_reference(&json!({
        "previous_response_id": "",
        "conversation": null,
        "file_id": "   ",
        "file_ids": [],
        "vector_store_ids": ["", "   "],
        "container_id": null,
        "container": "   "
    })));

    // Tool JSON Schema `parameters` object mentioning reference property names MUST be ignored
    assert!(!has_unstrippable_account_bound_reference(&json!({
        "model": "gpt-5.4",
        "tools": [{
            "type": "function",
            "name": "read_file",
            "parameters": {
                "type": "object",
                "file_id": "schema-example",
                "properties": {
                    "file_id": { "type": "string", "description": "File ID" },
                    "conversation": { "type": "string" },
                    "previous_response_id": { "type": "string" },
                    "container": "inline-schema"
                }
            }
        }],
        "text": {
            "format": {
                "type": "json_schema",
                "name": "file_result",
                "schema": {
                    "type": "object",
                    "properties": {
                        "file_id": { "type": "string" }
                    },
                    "$defs": {
                        "ref_item": {
                            "type": "object",
                            "properties": { "container_id": { "type": "string" } }
                        }
                    }
                }
            }
        },
        "input": "call tool"
    })));

    // Null/empty `previous_response_id` & `encrypted_content` must report removed == 0
    let mut null_payload = json!({
        "previous_response_id": null,
        "input": [{ "type": "reasoning", "encrypted_content": "   ", "summary": [{ "type": "summary_text", "text": "ok" }] }]
    });
    assert_eq!(strip_invalid_encrypted_content_in_value(&mut null_payload), 0);

    // `container` as object without nested references -> false; with non-empty `file_ids` -> true
    assert!(!has_unstrippable_account_bound_reference(&json!({
        "container": { "type": "auto", "file_ids": [] }
    })));
    assert!(has_unstrippable_account_bound_reference(&json!({
        "container": { "type": "auto", "file_ids": ["file_nested_1"] }
    })));

    // Every unstrippable reference form MUST return true
    for positive in [
        json!({ "previous_response_id": "resp_123" }),
        json!({ "conversation": "conv_123" }),
        json!({ "conversation": { "id": "conv_obj" } }),
        json!({ "input": [{ "type": "item_reference", "id": "msg_abc" }] }),
        json!({ "input": [{ "type": "input_file", "file_id": "file_123" }] }),
        json!({ "file_ids": ["file_1"] }),
        json!({ "vector_store_ids": ["vs_1"] }),
        json!({ "container_id": "cntr_1" }),
        json!({ "container": "cntr_str" }),
    ] {
        assert!(
            has_unstrippable_account_bound_reference(&positive),
            "expected unstrippable reference detected for {positive}"
        );
    }

    // Stripping only an account-bound item `id` (no encrypted_content/compaction) increments removed count
    // while strictly preserving `call_id`.
    let mut fc_only = json!({
        "input": [{ "type": "function_call", "id": "fc_bound_1", "call_id": "call_keep_1", "name": "ls" }]
    });
    assert_eq!(strip_invalid_encrypted_content_in_value(&mut fc_only), 1);
    assert!(fc_only["input"][0].get("id").is_none());
    assert_eq!(fc_only["input"][0]["call_id"], "call_keep_1");
}
