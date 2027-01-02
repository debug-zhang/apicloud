use super::*;
use crate::test_support::DetRng;
use http::{HeaderMap, HeaderValue};
use serde_json::json;

/// Reference composite Responses API SSE stream containing:
/// - UTF-8 BOM
/// - Mixed CRLF / LF / standalone CR line endings
/// - Comments and `event:`/`id:` fields
/// - Multi-line `data:` event
/// - Multi-byte UTF-8 (Chinese + 4-byte emoji) & escaped quotes/braces
/// - Multiple delta event types
/// - `response.completed` with usage + cached tokens + service_tier + model
/// - `[DONE]` terminator
fn build_composite_responses_sse() -> Vec<u8> {
    let mut s = Vec::new();
    s.extend_from_slice(&[0xEF, 0xBB, 0xBF]);
    s.extend_from_slice(b": keep-alive comment\r\n");
    s.extend_from_slice(b"event: response.created\r\n");
    // Multi-line data: split across 2 lines with CRLF + LF
    s.extend_from_slice(
        b"data: {\"type\":\"response.created\",\r\ndata: \"response\":{\"id\":\"resp_mix_1\",\"model\":\"gpt-5.4\",\"service_tier\":\"priority\",\"instructions\":\"ignore \\\"delta\\\": and output_text.delta\"}}\n\n",
    );
    // Standalone CR line ending
    s.extend_from_slice(
        b"data: {\"type\":\"response.in_progress\",\"response\":{\"id\":\"resp_mix_1\"}}\r\r",
    );
    // Multi-byte UTF-8 delta with escaped quotes and braces
    s.extend_from_slice(
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"你好世界🚀 {\\\"k\\\":1}\"}\r\n\r\n"
            .as_bytes(),
    );
    s.extend_from_slice(
        "data:{\"type\":\"response.reasoning_summary_text.delta\",\"delta\":\"思考过程🧠\"}\n\n"
            .as_bytes(),
    );
    s.extend_from_slice(
        b"data: {\"type\":\"response.function_call_arguments.delta\",\"delta\":\"{\\\"city\\\":\\\"\\u676d\\u5dde\\\"}\"}\n\n",
    );
    s.extend_from_slice(
        b"data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_mix_1\",\"model\":\"gpt-5.4\",\"service_tier\":\"priority\",\"usage\":{\"input_tokens\":1200,\"output_tokens\":340,\"input_tokens_details\":{\"cached_tokens\":400},\"cache_creation_input_tokens\":50}}}\r\n\r\n",
    );
    s.extend_from_slice(b"data: [DONE]\n\n");
    s
}

#[test]
fn test_sse_inspector_arbitrary_chunk_boundary_fuzz_invariance() {
    let payload = build_composite_responses_sse();

    // Baseline: single contiguous feed
    let mut base = SseFrameInspector::default();
    base.feed(&payload);
    base.finish();
    assert_eq!(base.telemetry.response_id.as_deref(), Some("resp_mix_1"));
    assert_eq!(base.telemetry.upstream_model.as_deref(), Some("gpt-5.4"));
    assert_eq!(base.telemetry.upstream_service_tier.as_deref(), Some("priority"));
    assert!(base.telemetry.completed);
    assert!(base.saw_semantic_output);
    assert_eq!(base.telemetry.usage.input_tokens, 800);
    assert_eq!(base.telemetry.usage.cache_read_tokens, 400);
    assert_eq!(base.telemetry.usage.cache_creation_tokens, 50);
    assert_eq!(base.telemetry.usage.output_tokens, 340);

    // Fixed stride chunking INCLUDING the leading 3-byte UTF-8 BOM + empty leading chunk regression!
    // Verifies 1-byte / 2-byte splits across \xEF\xBB\xBF never drop the first SSE event.
    for stride in [1usize, 2, 3, 4, 5, 7, 13, 31] {
        let mut insp = SseFrameInspector::new();
        insp.feed(b""); // leading empty chunk must not disable BOM stripping
        for ch in payload.chunks(stride) {
            insp.feed(ch);
        }
        insp.finish();
        assert_eq!(insp.telemetry.response_id, base.telemetry.response_id, "stride={stride}");
        assert_eq!(insp.telemetry.upstream_model, base.telemetry.upstream_model, "stride={stride}");
        assert_eq!(
            insp.telemetry.upstream_service_tier, base.telemetry.upstream_service_tier,
            "stride={stride}"
        );
        assert_eq!(insp.telemetry.completed, base.telemetry.completed, "stride={stride}");
        assert_eq!(insp.telemetry.usage.input_tokens, base.telemetry.usage.input_tokens, "stride={stride}");
        assert_eq!(insp.telemetry.usage.output_tokens, base.telemetry.usage.output_tokens, "stride={stride}");
        assert_eq!(
            insp.telemetry.usage.cache_read_tokens, base.telemetry.usage.cache_read_tokens,
            "stride={stride}"
        );
        assert_eq!(
            insp.telemetry.streamed_output_bytes, base.telemetry.streamed_output_bytes,
            "stride={stride}"
        );
    }

    // 200 deterministic random chunk split fuzz runs across BOM, multi-byte UTF-8, and CRLF boundaries
    let mut rng = DetRng::new(0x55E0_F022_1234_5678);
    for run in 0..200 {
        let mut insp = SseFrameInspector::new();
        if run % 2 == 0 {
            insp.feed(b"");
        }
        for ch in rng.split_chunks(&payload, 29) {
            insp.feed(ch);
        }
        insp.finish();
        assert_eq!(insp.telemetry.response_id, base.telemetry.response_id, "run={run}");
        assert_eq!(insp.telemetry.usage.input_tokens, base.telemetry.usage.input_tokens, "run={run}");
        assert_eq!(insp.telemetry.usage.output_tokens, base.telemetry.usage.output_tokens, "run={run}");
        assert_eq!(
            insp.telemetry.usage.cache_read_tokens, base.telemetry.usage.cache_read_tokens,
            "run={run}"
        );
        assert!(insp.telemetry.completed, "run={run}");
    }

    // Single-line BOM split across 1-byte chunks with EOF (no trailing newline)
    let single_bom = b"\xEF\xBB\xBFdata: {\"type\":\"response.created\",\"response\":{\"id\":\"bom_1b\"}}";
    let mut bom1 = SseFrameInspector::new();
    bom1.feed(b"");
    for ch in single_bom.chunks(1) {
        bom1.feed(ch);
    }
    bom1.finish();
    assert_eq!(bom1.telemetry.response_id.as_deref(), Some("bom_1b"));
}

#[test]
fn test_sse_inspector_all_event_types_chat_chunks_and_error_classifications() {
    // 1. All 8 Responses delta types + content_part.added + delta carrying embedded usage
    for ev_type in [
        "response.output_text.delta",
        "response.function_call_arguments.delta",
        "response.reasoning_summary_text.delta",
        "response.reasoning_text.delta",
        "response.refusal.delta",
        "response.audio.delta",
        "response.audio_transcript.delta",
        "response.code_interpreter_call_code.delta",
    ] {
        let mut insp = SseFrameInspector::new();
        let line = format!("data: {{\"type\":\"{ev_type}\",\"delta\":\"abc123\"}}\n\n");
        insp.feed(line.as_bytes());
        assert!(insp.saw_semantic_output, "ev_type={ev_type}");
        assert!(insp.telemetry.streamed_output_bytes >= 6);
    }

    // content_part.added without usage/error fast-return vs with usage fallthrough
    let mut cp = SseFrameInspector::new();
    cp.feed(b"data: {\"type\":\"response.content_part.added\",\"part\":{\"type\":\"output_text\"}}\n\n");
    assert!(cp.saw_semantic_output);
    cp.feed(b"data: {\"type\":\"response.content_part.added\",\"usage\":{\"input_tokens\":50,\"output_tokens\":10}}\n\n");
    assert_eq!(cp.telemetry.usage.input_tokens, 50);

    // Unknown event type skipped on fast-path unless containing usage/error
    let mut unk = SseFrameInspector::new();
    unk.feed(b"data: {\"type\":\"response.custom_ping\",\"seq\":1}\n\n");
    assert!(!unk.saw_semantic_output);
    unk.feed(b"data: {\"type\":\"response.custom_usage\",\"model\":\"gpt-4.1\",\"service_tier\":\"default\",\"usage\":{\"input_tokens\":77,\"output_tokens\":11}}\n\n");
    assert_eq!(unk.telemetry.upstream_model.as_deref(), Some("gpt-4.1"));
    assert_eq!(unk.telemetry.upstream_service_tier.as_deref(), Some("default"));
    assert_eq!(unk.telemetry.usage.input_tokens, 77);

    // 2. Non-Responses Chat Completions SSE chunks (no top-level "type")
    let mut chat = SseFrameInspector::new();
    chat.feed(
        b"data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"model\":\"gpt-4o\",\"choices\":[{\"delta\":{\"content\":\"Hello world!\"}}]}\n\n",
    );
    assert!(chat.saw_semantic_output);
    assert_eq!(chat.telemetry.streamed_output_bytes, 12);
    chat.feed(
        b"data: {\"id\":\"chatcmpl-1\",\"model\":\"gpt-4o\",\"service_tier\":\"default\",\"choices\":[],\"usage\":{\"prompt_tokens\":200,\"completion_tokens\":30,\"prompt_tokens_details\":{\"cached_tokens\":50}}}\n\n",
    );
    chat.feed(b"data: [DONE]\n\n");
    chat.finish();
    assert_eq!(chat.telemetry.upstream_model.as_deref(), Some("gpt-4o"));
    assert_eq!(chat.telemetry.upstream_service_tier.as_deref(), Some("default"));
    assert_eq!(chat.telemetry.usage.input_tokens, 150);
    assert_eq!(chat.telemetry.usage.cache_read_tokens, 50);
    assert_eq!(chat.telemetry.usage.output_tokens, 30);

    // 3. Terminal event variants: response.done / response.incomplete (with reason) / response.cancelled / response.canceled
    for (ev, expect_inc, reason) in [
        ("response.done", false, None),
        ("response.incomplete", true, Some("max_output_tokens")),
        ("response.cancelled", false, None),
        ("response.canceled", false, None),
    ] {
        let mut insp = SseFrameInspector::new();
        let line = format!(
            "data: {{\"type\":\"{ev}\",\"response\":{{\"id\":\"r_{ev}\",\"model\":\"gpt-5.4\",\"service_tier\":\"flex\",\"incomplete_details\":{{\"reason\":\"max_output_tokens\"}},\"usage\":{{\"input_tokens\":10,\"output_tokens\":2}}}}}}\n\n"
        );
        insp.feed(line.as_bytes());
        assert!(insp.telemetry.completed);
        assert_eq!(insp.telemetry.incomplete, expect_inc);
        assert_eq!(insp.telemetry.incomplete_reason.as_deref(), reason);
        assert!(insp.telemetry.completed_payload.is_some());
    }

    // 4. Error event classifications: rate limit, capacity shed, overload, invalid_encrypted_content, fallback message
    for (body, exp_rl, exp_cs, exp_ol, exp_enc, exp_ra) in [
        (
            r#"{"type":"error","error":{"code":"usage_limit_reached","message":"quota full","retry_after":65}}"#,
            true,
            false,
            false,
            false,
            Some(65),
        ),
        (
            r#"{"type":"response.failed","response":{"error":{"code":"insufficient_quota","message":"no quota"}}}"#,
            true,
            false,
            false,
            false,
            None,
        ),
        (
            r#"{"type":"error","error":{"code":"rate_limit_exceeded","message":"too fast","retry_after":12}}"#,
            true,
            false,
            false,
            false,
            Some(12),
        ),
        (
            r#"{"type":"error","error":{"message":"Upstream reports usage_limit_reached now"}}"#,
            true,
            false,
            false,
            false,
            None,
        ),
        (
            r#"{"type":"error","error":{"code":"slow_down","message":"busy","retry_after":20}}"#,
            false,
            true,
            false,
            false,
            Some(20),
        ),
        (
            r#"{"type":"error","error":{"code":"policy_capacity_unavailable","message":"busy","retry_after":15}}"#,
            false,
            true,
            false,
            false,
            Some(15),
        ),
        (
            r#"{"type":"error","error":{"type":"overloaded_error","message":"busy","retry_after":12}}"#,
            false,
            true,
            false,
            false,
            Some(12),
        ),
        (
            r#"{"type":"error","error":{"message":"Model is currently at capacity"}}"#,
            false,
            false,
            true,
            false,
            None,
        ),
        (
            r#"{"type":"response.failed","response":{"error":{"code":"invalid_encrypted_content","message":"cannot decrypt"}}}"#,
            false,
            false,
            false,
            true,
            None,
        ),
        (
            r#"{"type":"error","message":"invalid_encrypted_content in payload"}"#,
            false,
            false,
            false,
            true,
            None,
        ),
        (
            r#"{"type":"error"}"#,
            false,
            false,
            false,
            false,
            None,
        ),
    ] {
        let mut insp = SseFrameInspector::new();
        insp.feed(format!("data: {body}\n\n").as_bytes());
        assert!(insp.telemetry.failed, "body={body}");
        assert_eq!(insp.telemetry.in_stream_rate_limit, exp_rl, "body={body}");
        assert_eq!(insp.telemetry.in_stream_capacity_shed, exp_cs, "body={body}");
        assert_eq!(insp.telemetry.in_stream_overload, exp_ol, "body={body}");
        assert_eq!(insp.telemetry.invalid_encrypted_content, exp_enc, "body={body}");
        assert_eq!(insp.telemetry.retry_after_seconds, exp_ra, "body={body}");
        assert!(insp.telemetry.error_message.is_some());
    }
}

#[test]
fn test_sse_inspector_oversized_line_salvages_usage_and_recovers() {
    // R2-036: Single line > 8 MiB (MAX_SSE_LINE_BYTES) with trailing usage containing escaped braces inside usage JSON
    let huge_prefix = "A".repeat(MAX_SSE_LINE_BYTES + 128 * 1024);
    let tail = r#"","usage":{"note":"escaped \"}\" brace","input_tokens":50000,"output_tokens":1200,"input_tokens_details":{"cached_tokens":10000}}}}"#;
    let mut line = Vec::with_capacity(huge_prefix.len() + 512);
    line.extend_from_slice(b"data: {\"type\":\"response.completed\",\"response\":{\"output\":\"");
    line.extend_from_slice(huge_prefix.as_bytes());
    line.extend_from_slice(tail.as_bytes());
    line.push(b'\n');

    // Path A: Oversized line terminated by newline (with subsequent normal event verifying clean recovery)
    let mut insp_nl = SseFrameInspector::new();
    // Feed in mixed large (>64 KiB) and small chunks to exercise both push_oversized_tail branches
    let split1 = MAX_SSE_LINE_BYTES + 1024;
    insp_nl.feed(&line[..split1]);
    insp_nl.feed(&line[split1..split1 + 70 * 1024]); // seg.len() >= TAIL_CAP
    insp_nl.feed(&line[split1 + 70 * 1024..]); // small tail triggering drain
    insp_nl.feed(b"data: {\"type\":\"response.created\",\"response\":{\"id\":\"after_huge\"}}\n\n");
    insp_nl.finish();
    assert!(insp_nl.telemetry.completed);
    assert!(insp_nl.saw_semantic_output);
    assert_eq!(insp_nl.telemetry.usage.input_tokens, 40_000);
    assert_eq!(insp_nl.telemetry.usage.cache_read_tokens, 10_000);
    assert_eq!(insp_nl.telemetry.usage.output_tokens, 1_200);
    assert_eq!(insp_nl.telemetry.response_id.as_deref(), Some("after_huge"));

    // Path B: Oversized line hitting EOF without trailing newline -> finish() salvages usage
    let mut insp_eof = SseFrameInspector::new();
    insp_eof.feed(&line[..line.len() - 1]); // strip trailing '\n'
    insp_eof.finish();
    assert!(insp_eof.telemetry.completed);
    assert_eq!(insp_eof.telemetry.usage.input_tokens, 40_000);
    assert_eq!(insp_eof.telemetry.usage.output_tokens, 1_200);
}

#[test]
fn test_sse_inspector_aborted_fallback_estimation_and_f070_regression() {
    // 1. Aborted mid-stream -> finish() estimates output_tokens & apply_fallback_input_tokens fills input
    let mut aborted = SseFrameInspector::new();
    aborted.feed(b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"1234567890\"}\n\n");
    aborted.finish();
    assert!(!aborted.telemetry.completed);
    assert_eq!(aborted.telemetry.usage.output_tokens, 3); // ceil(10 / 4.0) = 3
    aborted.apply_fallback_input_tokens(450);
    assert_eq!(aborted.telemetry.usage.input_tokens, 450);
    // Calling again does not overwrite existing input_tokens
    aborted.apply_fallback_input_tokens(999);
    assert_eq!(aborted.telemetry.usage.input_tokens, 450);

    // 2. F-070 regression: completed == true with genuine output_tokens == 0 MUST NOT be overwritten
    let mut completed_zero = SseFrameInspector::new();
    completed_zero.feed(b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"hello world\"}\n\n");
    completed_zero.feed(b"data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":100,\"output_tokens\":0}}}\n\n");
    completed_zero.finish();
    assert!(completed_zero.telemetry.completed);
    assert_eq!(completed_zero.telemetry.usage.output_tokens, 0);
    completed_zero.apply_fallback_input_tokens(999);
    assert_eq!(completed_zero.telemetry.usage.input_tokens, 100);
}

#[test]
fn test_extract_usage_embeddings_total_tokens_and_clamping() {
    // None & non-object are safe no-ops
    let mut u = TokenUsage::default();
    extract_usage_from_value(None, &mut u);
    extract_usage_from_value(Some(&json!("not-object")), &mut u);
    assert_eq!(u.input_tokens, 0);

    // R2-149: Embeddings usage with only total_tokens falls back to input_tokens
    let mut emb = TokenUsage::default();
    extract_usage_from_value(Some(&json!({"total_tokens": 512})), &mut emb);
    assert_eq!(emb.input_tokens, 512);
    assert_eq!(emb.output_tokens, 0);

    // R2-227 + signed saturating_sub regression:
    // Negative fields clamped to 0 and cached_tokens > input_tokens MUST clamp non_cached_input to 0 (never negative)
    let mut clamped = TokenUsage::default();
    extract_usage_from_value(
        Some(&json!({
            "input_tokens": 50,
            "output_tokens": -20,
            "input_tokens_details": { "cached_tokens": 200 },
            "cache_creation_input_tokens": -5
        })),
        &mut clamped,
    );
    assert_eq!(clamped.input_tokens, 0);
    assert_eq!(clamped.output_tokens, 0);
    assert_eq!(clamped.cache_read_tokens, 200);
    assert_eq!(clamped.cache_creation_tokens, 0);
    assert_eq!(clamped.total_tokens(), 200);
}

#[test]
fn test_extract_usage_cumulative_merge_preserves_nonzero_tokens() {
    let mut u = TokenUsage::default();
    // Initial non-zero usage frame
    extract_usage_from_value(
        Some(&json!({
            "input_tokens": 1000,
            "output_tokens": 150,
            "input_tokens_details": { "cached_tokens": 700 },
            "cache_creation_input_tokens": 40
        })),
        &mut u,
    );
    assert_eq!(u.input_tokens, 300);
    assert_eq!(u.cache_read_tokens, 700);
    assert_eq!(u.output_tokens, 150);
    assert_eq!(u.cache_creation_tokens, 40);

    // Trailing empty shell (e.g., response.incomplete / response.failed) MUST NOT wipe prior tokens
    extract_usage_from_value(
        Some(&json!({
            "input_tokens": 0,
            "output_tokens": 0,
            "input_tokens_details": { "cached_tokens": 0 },
            "cache_creation_input_tokens": 0
        })),
        &mut u,
    );
    assert_eq!(u.input_tokens, 300);
    assert_eq!(u.cache_read_tokens, 700);
    assert_eq!(u.output_tokens, 150);
    assert_eq!(u.cache_creation_tokens, 40);

    // Lower output/cache_create in subsequent frame must not regress via max()
    extract_usage_from_value(
        Some(&json!({
            "input_tokens": 0,
            "output_tokens": 20,
            "input_tokens_details": { "cached_tokens": 50 },
            "cache_creation_input_tokens": 10
        })),
        &mut u,
    );
    assert_eq!(u.input_tokens, 300);
    assert_eq!(u.cache_read_tokens, 700);
    assert_eq!(u.output_tokens, 150);
    assert_eq!(u.cache_creation_tokens, 40);

    // Higher output/cache_create updates monotonically
    extract_usage_from_value(
        Some(&json!({
            "input_tokens": 0,
            "output_tokens": 220,
            "cache_creation_input_tokens": 60
        })),
        &mut u,
    );
    assert_eq!(u.input_tokens, 300);
    assert_eq!(u.cache_read_tokens, 700);
    assert_eq!(u.output_tokens, 220);
    assert_eq!(u.cache_creation_tokens, 60);

    // Fresh TokenUsage with input==0 && cache_read>0 initializes cache_read safely
    let mut only_cached = TokenUsage::default();
    extract_usage_from_value(
        Some(&json!({
            "input_tokens": 0,
            "input_tokens_details": { "cached_tokens": 88 }
        })),
        &mut only_cached,
    );
    assert_eq!(only_cached.input_tokens, 0);
    assert_eq!(only_cached.cache_read_tokens, 88);
}

#[test]
fn test_sse_telemetry_done_sentinel_and_non_event_preview() {
    // 1. `data: [DONE]` sets saw_done_sentinel even without trailing blank line
    let mut done_insp = SseFrameInspector::new();
    done_insp.feed(b"data: {\"type\":\"response.created\",\"response\":{\"id\":\"r1\"}}\n\ndata: [DONE]\n");
    done_insp.finish();
    assert!(done_insp.telemetry.saw_done_sentinel);
    assert!(done_insp.telemetry.non_event_preview.is_empty());

    // 2. Plain text before any `data:` event populates char-safe preview (capped at 512 chars),
    //    ignoring SSE control lines (`event:`, `id:`, `retry:`, `:`)
    let mut txt_insp = SseFrameInspector::new();
    let long_utf8 = "上游异常🔥".repeat(120); // > 512 chars with multi-byte UTF-8
    let payload = format!(": keepalive\nevent: notice\nid: 1\nretry: 5000\n{long_utf8}\n");
    txt_insp.feed(payload.as_bytes());
    txt_insp.finish();
    assert!(!txt_insp.telemetry.saw_done_sentinel);
    assert_eq!(txt_insp.telemetry.staged_event_count, 0);
    assert_eq!(txt_insp.telemetry.non_event_preview.chars().count(), 512);
    assert!(txt_insp.telemetry.non_event_preview.starts_with("上游异常🔥"));
    assert!(
        txt_insp
            .telemetry
            .non_event_preview
            .is_char_boundary(txt_insp.telemetry.non_event_preview.len())
    );

    // 3. Text after a `data:` event does NOT overwrite/append non_event_preview
    let mut mixed_insp = SseFrameInspector::new();
    mixed_insp.feed(b"data: {\"type\":\"response.created\",\"response\":{\"id\":\"r2\"}}\n\ntrailing noise\n");
    mixed_insp.finish();
    assert!(mixed_insp.telemetry.non_event_preview.is_empty());
}

#[test]
fn test_first_output_stage_cap_and_commit() {
    let mut stage = FirstOutputStage::default();
    assert!(!stage.committed);
    assert_eq!(stage.buffered_bytes(), 0);

    assert!(stage.push(Bytes::from(vec![b'a'; 1024])));
    assert_eq!(stage.buffered_bytes(), 1024);

    // Pushing up to exact cap returns true; crossing cap returns false (R2-040)
    assert!(stage.push(Bytes::from(vec![b'b'; MAX_FIRST_OUTPUT_STAGE_BYTES - 1024])));
    assert!(!stage.push(Bytes::from_static(b"overflow")));
    assert_eq!(stage.buffered_bytes(), MAX_FIRST_OUTPUT_STAGE_BYTES + 8);

    let chunks = stage.take_all();
    assert_eq!(chunks.len(), 3);
    assert!(stage.committed);
    assert_eq!(stage.buffered_bytes(), 0);
}

#[test]
fn test_parse_codex_ratelimit_headers_all_branches_and_edge_values() {
    let empty = HeaderMap::new();
    assert!(parse_codex_ratelimit_headers(&empty).is_none());

    // Primary + secondary with explicit window minutes, reset_after, clamping, and swapped windows
    let mut h = HeaderMap::new();
    h.insert("x-codex-primary-used-percent", HeaderValue::from_static("150.5")); // clamped to 100.0
    h.insert("x-codex-primary-reset-after-seconds", HeaderValue::from_static("999999999999")); // clamped
    h.insert("x-codex-primary-window-minutes", HeaderValue::from_static("10080")); // 7d window on primary
    h.insert("x-codex-secondary-used-percent", HeaderValue::from_static("-12.0")); // clamped to 0.0
    h.insert("x-codex-secondary-reset-after-seconds", HeaderValue::from_static("-50")); // clamped to 0
    h.insert("x-codex-secondary-window-minutes", HeaderValue::from_static("300")); // 5h window on secondary

    let patch = parse_codex_ratelimit_headers(&h).unwrap();
    assert_eq!(patch["codex_7d_used_percent"], 100.0);
    assert_eq!(patch["codex_7d_window_minutes"], 10080);
    assert!(patch["codex_7d_reset_at"].is_string());
    assert_eq!(patch["codex_5h_used_percent"], 0.0);
    assert!(patch["codex_5h_reset_at"].is_string());

    // Non-finite floats (NaN / inf) are ignored cleanly
    let mut nan_hdr = HeaderMap::new();
    nan_hdr.insert("x-codex-primary-used-percent", HeaderValue::from_static("NaN"));
    nan_hdr.insert("x-codex-secondary-used-percent", HeaderValue::from_static("inf"));
    assert!(parse_codex_ratelimit_headers(&nan_hdr).is_none());

    // `reset-at` Unix seconds takes precedence over `reset-after-seconds` when in valid range
    let now_ts = chrono::Utc::now().timestamp();
    let p_exact = now_ts + 3600;
    let s_exact = now_ts + 86_400 * 3;
    let mut reset_hdr = HeaderMap::new();
    reset_hdr.insert("x-codex-primary-used-percent", HeaderValue::from_static("10"));
    reset_hdr.insert(
        "x-codex-primary-reset-at",
        HeaderValue::from_str(&p_exact.to_string()).unwrap(),
    );
    reset_hdr.insert("x-codex-primary-reset-after-seconds", HeaderValue::from_static("10"));
    reset_hdr.insert("x-codex-secondary-used-percent", HeaderValue::from_static("20"));
    reset_hdr.insert(
        "x-codex-secondary-reset-at",
        HeaderValue::from_str(&s_exact.to_string()).unwrap(),
    );
    reset_hdr.insert("x-codex-credits-has-credits", HeaderValue::from_static("true"));
    reset_hdr.insert("x-codex-credits-unlimited", HeaderValue::from_static("false"));
    reset_hdr.insert("x-codex-credits-balance", HeaderValue::from_static("123.45"));

    let rpatch = parse_codex_ratelimit_headers(&reset_hdr).unwrap();
    let expected_5h = chrono::DateTime::from_timestamp(p_exact, 0).unwrap().to_rfc3339();
    let expected_7d = chrono::DateTime::from_timestamp(s_exact, 0).unwrap().to_rfc3339();
    assert_eq!(rpatch["codex_5h_reset_at"], expected_5h);
    assert_eq!(rpatch["codex_7d_reset_at"], expected_7d);
    assert_eq!(rpatch["codex_credits_has_credits"], true);
    assert_eq!(rpatch["codex_credits_unlimited"], false);
    assert_eq!(rpatch["codex_credits_balance"], 123.45);

    // Out-of-range `reset-at` falls back to `reset-after-seconds`
    let mut fallback_hdr = HeaderMap::new();
    fallback_hdr.insert("x-codex-primary-used-percent", HeaderValue::from_static("5"));
    fallback_hdr.insert("x-codex-primary-reset-at", HeaderValue::from_static("1"));
    fallback_hdr.insert("x-codex-primary-reset-after-seconds", HeaderValue::from_static("120"));
    let fb_patch = parse_codex_ratelimit_headers(&fallback_hdr).unwrap();
    let parsed_fb = chrono::DateTime::parse_from_rfc3339(fb_patch["codex_5h_reset_at"].as_str().unwrap())
        .unwrap()
        .timestamp();
    assert!((now_ts + 115..=now_ts + 130).contains(&parsed_fb));

    // Credits-only headers still return patch cleanly; invalid values ignored
    let mut credits_only = HeaderMap::new();
    credits_only.insert("x-codex-credits-has-credits", HeaderValue::from_static("TRUE"));
    credits_only.insert("x-codex-credits-unlimited", HeaderValue::from_static("maybe"));
    credits_only.insert("x-codex-credits-balance", HeaderValue::from_static("NaN"));
    let co_patch = parse_codex_ratelimit_headers(&credits_only).unwrap();
    assert_eq!(co_patch["codex_credits_has_credits"], true);
    assert!(co_patch.get("codex_credits_unlimited").is_none());
    assert!(co_patch.get("codex_credits_balance").is_none());
}

#[test]
fn test_parse_codex_ratelimit_headers_state_and_extra_families() {
    // 1. State-only headers (`x-codex-rate-limit-reached-type`, `x-codex-active-limit`) return Some with timestamp
    let mut state_only = HeaderMap::new();
    state_only.insert(
        "x-codex-rate-limit-reached-type",
        HeaderValue::from_static("  primary_window-v2  "),
    );
    state_only.insert(
        "x-codex-active-limit",
        HeaderValue::from_static("codex_bengalfox"),
    );
    let sp = parse_codex_ratelimit_headers(&state_only).expect("state headers must return Some");
    assert!(sp["codex_usage_updated_at"].is_string());
    assert_eq!(sp["codex_rate_limit_reached_type"], "primary_window-v2");
    assert_eq!(sp["codex_active_limit"], "codex_bengalfox");
    assert!(sp.get("codex_extra_limits").is_none());

    // 2. Reject invalid chars / empty / over-length (>64) state tokens
    for bad in ["", "   ", "bad space", "bad/slash", "bad;semi", "中文"] {
        let mut h = HeaderMap::new();
        if let Ok(v) = HeaderValue::from_str(bad) {
            h.insert("x-codex-rate-limit-reached-type", v.clone());
            h.insert("x-codex-active-limit", v);
            assert!(
                parse_codex_ratelimit_headers(&h).is_none(),
                "must reject invalid token {bad:?}"
            );
        }
    }
    let mut over64 = HeaderMap::new();
    let too_long = "a".repeat(65);
    over64.insert(
        "x-codex-rate-limit-reached-type",
        HeaderValue::from_str(&too_long).unwrap(),
    );
    over64.insert(
        "x-codex-active-limit",
        HeaderValue::from_str(&too_long).unwrap(),
    );
    assert!(parse_codex_ratelimit_headers(&over64).is_none());

    // Boundary: exact length 64 is accepted
    let mut exact64 = HeaderMap::new();
    let ok64 = "b".repeat(64);
    exact64.insert(
        "x-codex-active-limit",
        HeaderValue::from_str(&ok64).unwrap(),
    );
    let ep = parse_codex_ratelimit_headers(&exact64).unwrap();
    assert_eq!(ep["codex_active_limit"], ok64);

    // 3. Multi-family dynamic parsing, skipping standard x-codex-primary/secondary, clamping, NaN/Inf filtering
    let mut multi = HeaderMap::new();
    multi.insert("x-codex-primary-used-percent", HeaderValue::from_static("10"));
    multi.insert("x-codex-secondary-used-percent", HeaderValue::from_static("20"));
    multi.insert(
        "x-codex-secondary-primary-used-percent",
        HeaderValue::from_static("120.5"),
    );
    multi.insert(
        "x-codex-secondary-secondary-used-percent",
        HeaderValue::from_static("-3.5"),
    );
    multi.insert(
        "x-codex-secondary-primary-reset-at",
        HeaderValue::from_static("1700000000"),
    );
    multi.insert(
        "x-codex-secondary-secondary-reset-at",
        HeaderValue::from_static("1700003600"),
    );
    multi.insert(
        "x-codex-bengalfox-primary-used-percent",
        HeaderValue::from_static("42.25"),
    );
    multi.insert(
        "x-codex-bengalfox-primary-reset-after-seconds",
        HeaderValue::from_static("300"),
    );
    multi.insert(
        "x-codex-bengalfox-secondary-reset-after-seconds",
        HeaderValue::from_static("7200"),
    );
    multi.insert(
        "x-codex-bengalfox-primary-window-minutes",
        HeaderValue::from_static("60"),
    );
    multi.insert(
        "x-codex-bengalfox-secondary-window-minutes",
        HeaderValue::from_static("10080"),
    );
    // NaN/Inf-only family must be ignored cleanly
    multi.insert("x-ghost-primary-used-percent", HeaderValue::from_static("NaN"));
    multi.insert("x-ghost-secondary-used-percent", HeaderValue::from_static("inf"));
    // Invalid family name (contains underscore is valid; length > 48 is invalid)
    let long_fam = format!("x-{}-primary-used-percent", "f".repeat(49));
    multi.insert(
        http::header::HeaderName::from_bytes(long_fam.as_bytes()).unwrap(),
        HeaderValue::from_static("50"),
    );
    // Underscore inside family name is valid
    multi.insert("x-codex_alt-primary-used-percent", HeaderValue::from_static("33.0"));
    // Non-ASCII/invalid chars cannot form HeaderName, test invalid dot char in family name
    multi.insert("x-bad.fam-primary-used-percent", HeaderValue::from_static("50"));

    let mp = parse_codex_ratelimit_headers(&multi).unwrap();
    assert_eq!(mp["codex_5h_used_percent"], 10.0);
    assert_eq!(mp["codex_7d_used_percent"], 20.0);
    let extra = mp["codex_extra_limits"].as_object().unwrap();
    assert!(!extra.contains_key("codex"));
    assert!(!extra.contains_key("ghost"));
    assert!(!extra.contains_key("bad.fam"));
    assert!(!extra.contains_key(&"f".repeat(49)));
    assert_eq!(extra["codex-secondary"]["primary_used_percent"], 100.0);
    assert_eq!(extra["codex-secondary"]["secondary_used_percent"], 0.0);
    assert_eq!(extra["codex-secondary"]["primary_reset_at"], 1700000000);
    assert_eq!(extra["codex-secondary"]["secondary_reset_at"], 1700003600);
    assert_eq!(extra["codex-bengalfox"]["primary_used_percent"], 42.25);
    assert_eq!(extra["codex-bengalfox"]["primary_reset_after_seconds"], 300);
    assert_eq!(extra["codex-bengalfox"]["secondary_reset_after_seconds"], 7200);
    assert_eq!(extra["codex-bengalfox"]["primary_window_minutes"], 60);
    assert_eq!(extra["codex-bengalfox"]["secondary_window_minutes"], 10080);
    assert_eq!(extra["codex_alt"]["primary_used_percent"], 33.0);

    // 4. Extra-only header (no standard x-codex-primary/secondary/credits) returns Some with updated_at
    let mut extra_only = HeaderMap::new();
    extra_only.insert(
        "x-codex-bengalfox-primary-used-percent",
        HeaderValue::from_static("55.5"),
    );
    let xo = parse_codex_ratelimit_headers(&extra_only).unwrap();
    assert!(xo["codex_usage_updated_at"].is_string());
    assert_eq!(xo["codex_extra_limits"]["codex-bengalfox"]["primary_used_percent"], 55.5);

    // 5. 8-family deterministic sorted truncation cap
    let mut cap = HeaderMap::new();
    for i in (0..12).rev() {
        let name = format!("x-fam-{i:02}-primary-used-percent");
        cap.insert(
            http::header::HeaderName::from_bytes(name.as_bytes()).unwrap(),
            HeaderValue::from_str(&format!("{i}")).unwrap(),
        );
    }
    let cp = parse_codex_ratelimit_headers(&cap).unwrap();
    let cap_obj = cp["codex_extra_limits"].as_object().unwrap();
    assert_eq!(cap_obj.len(), 8);
    let mut keys: Vec<&str> = cap_obj.keys().map(String::as_str).collect();
    keys.sort();
    assert_eq!(
        keys,
        vec![
            "fam-00", "fam-01", "fam-02", "fam-03", "fam-04", "fam-05", "fam-06", "fam-07"
        ]
    );
}

#[test]
fn test_low_level_scanner_helpers_edge_cases() {
    assert!(!contains_subslice(b"abc", b""));
    assert!(!contains_subslice(b"ab", b"abc"));
    assert!(contains_subslice(b"hello", b"ell"));
    assert_eq!(rfind_subslice(b"abc", b""), None);
    assert_eq!(rfind_subslice(b"ab", b"abc"), None);
    assert_eq!(rfind_subslice(b"a_x_b_x_c", b"_x_"), Some(5));

    assert!(looks_like_complete_json_object(br#"{"a":"\"}\""}"#));
    assert!(!looks_like_complete_json_object(b"}{"));
    assert!(!looks_like_complete_json_object(br#"{"a":"unterminated"#));
    assert!(!looks_like_complete_json_object(br#"{"a":{"b":1}"#));

    // Nested "type" at depth 2 must NOT match top-level extractor (R2-037)
    let nested = br#"{"outer":{"type":"fake"},"type":"real"}"#;
    assert_eq!(extract_json_string_field_fast(nested, b"\"type\""), Some("real"));
    let escaped = br#"{"msg":"a\\\"b","type" : "ok\"val"}"#;
    assert_eq!(extract_json_string_field_fast(escaped, b"\"type\""), Some("ok\\\"val"));
    assert_eq!(extract_json_string_field_fast(br#"{"type":123}"#, b"\"type\""), None);
    assert_eq!(extract_json_string_field_fast(br#"{"type":"unterminated"#, b"\"type\""), None);

    // Leading spaces after data: exercise trim_ascii_start advance loop; non-string delta exercises fallback byte len
    let mut insp_ws = SseFrameInspector::new();
    insp_ws.feed(b"data:     {\"type\":\"response.output_text.delta\",\"delta\":null,\"padding\":\"1234567890123456789012345678901234567890\"}\n\n");
    assert!(insp_ws.saw_semantic_output);
    assert!(insp_ws.telemetry.streamed_output_bytes > 0);

    assert_eq!(
        extract_json_string_field_len_fast(br#"{"delta" : "a\"bc"}"#, b"\"delta\""),
        Some(5)
    );
    assert_eq!(extract_json_string_field_len_fast(br#"{"delta":123}"#, b"\"delta\""), None);
    assert_eq!(extract_json_string_field_len_fast(br#"{"delta" "x"}"#, b"\"delta\""), None);
    assert_eq!(
        extract_json_string_field_len_fast(br#"{"delta":"unclosed"#, b"\"delta\""),
        None
    );
}

#[test]
fn test_responses_to_chat_sse_translator_full_matrix_and_chunk_fuzz() {
    // 1. Direct deltas without preceding response.created auto-emit role chunk for every delta kind
    for (event_line, expected_key) in [
        (r#"{"type":"response.output_text.delta","delta":"hello"}"#, "\"content\":\"hello\""),
        (r#"{"type":"response.refusal.delta","delta":"nope"}"#, "\"refusal\":\"nope\""),
        (r#"{"type":"response.reasoning_summary_text.delta","delta":"hmm"}"#, "\"reasoning_content\":\"hmm\""),
        (r#"{"type":"response.reasoning_text.delta","delta":"deep"}"#, "\"reasoning_content\":\"deep\""),
    ] {
        let mut tr = ResponsesToChatSseTranslator::new("gpt-5.4".into());
        let mut out = tr.feed(format!("data: {event_line}\n\n").as_bytes());
        out.extend(tr.finish());
        let s: String = out.iter().map(|b| String::from_utf8_lossy(b).into_owned()).collect();
        assert!(s.contains("\"role\":\"assistant\""), "missing role for {event_line}");
        assert!(s.contains(expected_key), "missing {expected_key} in {s}");
        assert!(s.contains("\"finish_reason\":\"stop\""));
        assert!(s.contains("data: [DONE]\n\n"));
    }

    // 2. Tool calls with inline arguments (R2-059), multiple tools, non-function item ignored, finish() -> tool_calls
    let mut tr_tool = ResponsesToChatSseTranslator::new("gpt-5.4".into());
    let mut out_t = Vec::new();
    out_t.extend(tr_tool.feed(b"\xEF\xBB\xBFdata: {\"type\":\"response.output_item.added\",\"item\":{\"type\":\"message\"}}\r\n\r\n"));
    out_t.extend(tr_tool.feed(b"data: {\"type\":\"response.output_item.added\",\"item\":{\"id\":\"fc_a\",\"type\":\"function_call\",\"call_id\":\"c1\",\"name\":\"fn1\",\"arguments\":\"{\\\"a\\\":1}\"}}\r"));
    out_t.extend(tr_tool.feed(b"data: {\"type\":\"response.function_call_arguments.delta\",\"delta\":\"extra\"}\n\n"));
    out_t.extend(tr_tool.finish());
    let st: String = out_t.iter().map(|b| String::from_utf8_lossy(b).into_owned()).collect();
    assert!(st.contains("\"arguments\":\"{\\\"a\\\":1}\""));
    assert!(st.contains("\"arguments\":\"extra\""));
    assert!(st.contains("\"finish_reason\":\"tool_calls\""));
    assert!(st.contains("data: [DONE]\n\n"));

    // 3. response.incomplete (content_filter vs length) + duplicate terminal frames deduplicated (R2-059)
    let mut tr_inc = ResponsesToChatSseTranslator::new("gpt-5.4".into());
    let mut out_i = Vec::new();
    out_i.extend(tr_inc.feed(b"data: {\"type\":\"response.incomplete\",\"response\":{\"incomplete_details\":{\"reason\":\"content_filter\"},\"usage\":{\"input_tokens\":5,\"output_tokens\":2,\"input_tokens_details\":{\"cached_tokens\":1},\"output_tokens_details\":{\"reasoning_tokens\":1}}}}\n\n"));
    out_i.extend(tr_inc.feed(b"data: {\"type\":\"response.completed\",\"response\":{}}\n\n"));
    out_i.extend(tr_inc.finish());
    let si: String = out_i.iter().map(|b| String::from_utf8_lossy(b).into_owned()).collect();
    assert!(si.contains("\"finish_reason\":\"content_filter\""));
    assert_eq!(si.matches("data: [DONE]\n\n").count(), 1);
    assert_eq!(si.matches("\"finish_reason\":").count(), 1);

    let mut tr_len = ResponsesToChatSseTranslator::new("gpt-5.4".into());
    let out_l = tr_len.feed(b"data: {\"type\":\"response.incomplete\",\"response\":{\"incomplete_details\":{\"reason\":\"max_output_tokens\"}}}\n\n");
    let sl: String = out_l.iter().map(|b| String::from_utf8_lossy(b).into_owned()).collect();
    assert!(sl.contains("\"finish_reason\":\"length\""));

    // 4. response.failed / error events (with & without error body)
    for err_evt in [
        b"data: {\"type\":\"error\",\"error\":{\"code\":\"rate_limit\",\"message\":\"slow\"}}\n\n" as &[u8],
        b"data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"message\":\"boom\"}}}\n\n",
        b"data: {\"type\":\"response.failed\"}\n\n",
    ] {
        let mut tr_e = ResponsesToChatSseTranslator::new("gpt-5.4".into());
        let mut out_e = tr_e.feed(err_evt);
        out_e.extend(tr_e.finish());
        let se: String = out_e.iter().map(|b| String::from_utf8_lossy(b).into_owned()).collect();
        assert!(se.contains("\"error\":"));
        assert_eq!(se.matches("data: [DONE]\n\n").count(), 1);
    }

    // 5. R2-059: finish_aborted() NEVER fabricates finish_reason="stop", emits UPSTREAM_STREAM_INTERRUPTED
    let mut tr_ab = ResponsesToChatSseTranslator::new("gpt-5.4".into());
    let mut out_ab = tr_ab.feed(b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"partial\"}\n\n");
    out_ab.extend(tr_ab.finish_aborted());
    let sab: String = out_ab.iter().map(|b| String::from_utf8_lossy(b).into_owned()).collect();
    assert!(!sab.contains("\"finish_reason\":\"stop\""));
    assert!(sab.contains("UPSTREAM_STREAM_INTERRUPTED"));
    assert!(sab.contains("data: [DONE]\n\n"));

    // 6. Oversized line (> 8 MiB) in translator safely discarded without panic, followed by valid event
    let mut tr_big = ResponsesToChatSseTranslator::new("gpt-5.4".into());
    let mut big_line = vec![b'X'; MAX_SSE_LINE_BYTES + 1024];
    big_line.push(b'\n');
    assert!(tr_big.feed(&big_line).is_empty());
    let after = tr_big.feed(b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}\n\n");
    let sa: String = after.iter().map(|b| String::from_utf8_lossy(b).into_owned()).collect();
    assert!(sa.contains("\"content\":\"ok\""));

    // 7. Arbitrary 1/2/3-byte and random chunk split Fuzz invariance (INCLUDING BOM splits) for ResponsesToChatSseTranslator
    let stream_data = build_composite_responses_sse();
    let extract_payloads = |chunks: Vec<Bytes>| -> Vec<String> {
        chunks
            .into_iter()
            .map(|b| {
                let s = String::from_utf8_lossy(&b).into_owned();
                if let Some(rest) = s.strip_prefix("data: ")
                    && let Ok(mut v) = serde_json::from_str::<Value>(rest.trim())
                {
                    v["created"] = json!(0);
                    return v.to_string();
                }
                s
            })
            .collect()
    };

    let mut base_tr = ResponsesToChatSseTranslator::new("gpt-5.4".into());
    let mut base_out = base_tr.feed(&stream_data);
    base_out.extend(base_tr.finish());
    let base_norm = extract_payloads(base_out);

    for stride in [1usize, 2, 3, 7] {
        let mut tr = ResponsesToChatSseTranslator::new("gpt-5.4".into());
        let mut out = tr.feed(b"");
        for ch in stream_data.chunks(stride) {
            out.extend(tr.feed(ch));
        }
        out.extend(tr.finish());
        assert_eq!(extract_payloads(out), base_norm, "translator stride={stride}");
    }

    let mut rng = DetRng::new(0x72A1_51A7_0001);
    for run in 0..100 {
        let mut tr = ResponsesToChatSseTranslator::new("gpt-5.4".into());
        let mut out = Vec::new();
        for ch in rng.split_chunks(&stream_data, 23) {
            out.extend(tr.feed(ch));
        }
        out.extend(tr.finish());
        assert_eq!(extract_payloads(out), base_norm, "translator fuzz run={run}");
    }

    // 8. Exercise already-sent-role branches, duplicate errors, EOF without trailing newline, and multi-line EOF
    let mut tr_seq = ResponsesToChatSseTranslator::new("gpt-5.4".into());
    let mut out_seq = Vec::new();
    out_seq.extend(tr_seq.feed(b"data: {\"type\":\"response.created\",\"response\":{\"id\":\"r_seq\"}}\n\n"));
    out_seq.extend(tr_seq.feed(b"data: {\"type\":\"response.created\",\"response\":{\"id\":\"r_seq\"}}\n\n"));
    out_seq.extend(tr_seq.feed(b"data: {\"type\":\"response.output_text.delta\"}\n\n"));
    out_seq.extend(tr_seq.feed(b"data: {\"type\":\"response.refusal.delta\",\"delta\":\"r1\"}\n\n"));
    out_seq.extend(tr_seq.feed(b"data: {\"type\":\"response.refusal.delta\"}\n\n"));
    out_seq.extend(tr_seq.feed(b"data: {\"type\":\"response.reasoning_text.delta\",\"delta\":\"t1\"}\n\n"));
    out_seq.extend(tr_seq.feed(b"data: {\"type\":\"response.reasoning_text.delta\"}\n\n"));
    out_seq.extend(tr_seq.feed(b"data: {\"type\":\"response.output_item.added\",\"item\":{\"type\":\"function_call\",\"name\":\"f\"}}\n\n"));
    out_seq.extend(tr_seq.feed(b"data: {\"type\":\"response.function_call_arguments.delta\"}\n\n"));
    out_seq.extend(tr_seq.feed(b"data: {\"type\":\"error\",\"error\":{\"message\":\"e1\"}}\n\n"));
    out_seq.extend(tr_seq.feed(b"data: {\"type\":\"error\",\"error\":{\"message\":\"e2\"}}\n\n"));
    out_seq.extend(tr_seq.finish_aborted());
    let s_seq: String = out_seq.iter().map(|b| String::from_utf8_lossy(b).into_owned()).collect();
    assert_eq!(s_seq.matches("\"role\":\"assistant\"").count(), 1);
    assert_eq!(s_seq.matches("data: [DONE]\n\n").count(), 1);

    // No-trailing-newline single line flush in finish()
    let mut tr_eof1 = ResponsesToChatSseTranslator::new("gpt-5.4".into());
    assert!(tr_eof1.feed(b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"no_nl\"}").is_empty());
    let eof1_out = tr_eof1.finish();
    let s_eof1: String = eof1_out.iter().map(|b| String::from_utf8_lossy(b).into_owned()).collect();
    assert!(s_eof1.contains("\"content\":\"no_nl\""));

    // Buffered event_data flush via dispatch_event() inside finish()
    let mut tr_eof3 = ResponsesToChatSseTranslator::new("gpt-5.4".into());
    // Trailing whitespace breaks fast-dispatch ends_with(b"}") so event_data stays buffered until finish()
    assert!(tr_eof3.feed(b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"ws_eof\"}   \n").is_empty());
    let eof3_out = tr_eof3.finish();
    let s_eof3: String = eof3_out.iter().map(|b| String::from_utf8_lossy(b).into_owned()).collect();
    assert!(s_eof3.contains("\"content\":\"ws_eof\""));
}

#[test]
fn test_deterministic_fuzz_malformed_sse_bytes_never_panic() {
    let mut rng = DetRng::new(0x00BA_D55E_F022);
    let fragments: [&[u8]; 10] = [
        b"data: {",
        b"\"type\":\"response.output_text.delta\"",
        b"\"delta\":\"\xF0\x9F\x9A\x80\"",
        b"\r\n",
        b"\r",
        b"\n\n",
        b"data: [DONE]",
        b"data: not-json-at-all",
        b"\xFF\xFE\x00\x80",
        b"event: error\ndata: {\"type\":\"error\",",
    ];
    for _ in 0..150 {
        let mut raw = Vec::new();
        let count = rng.range(1, 20);
        for _ in 0..count {
            if rng.next_bool() {
                raw.extend_from_slice(fragments[rng.next_usize(fragments.len())]);
            } else {
                let n = rng.range(1, 32);
                raw.extend_from_slice(&rng.random_bytes(n));
            }
        }
        let mut insp = SseFrameInspector::new();
        let mut tr = ResponsesToChatSseTranslator::new("gpt-5.4".into());
        let mut translated_chunks = Vec::new();
        for ch in rng.split_chunks(&raw, 7) {
            insp.feed(ch);
            translated_chunks.extend(tr.feed(ch));
        }
        insp.finish();
        translated_chunks.extend(tr.finish());

        // Strong protocol & accounting invariants across all malformed fuzz inputs
        assert!(insp.telemetry.usage.input_tokens >= 0);
        assert!(insp.telemetry.usage.output_tokens >= 0);
        assert!(insp.telemetry.usage.cache_read_tokens >= 0);
        assert!(insp.telemetry.usage.cache_creation_tokens >= 0);
        assert!(insp.telemetry.usage.total_tokens() >= 0);

        assert!(!translated_chunks.is_empty());
        assert_eq!(translated_chunks.last().unwrap().as_ref(), b"data: [DONE]\n\n");
        for chunk in &translated_chunks {
            let s = std::str::from_utf8(chunk)
                .expect("translator output chunk must always be valid UTF-8");
            assert!(s.starts_with("data: "), "missing SSE data prefix: {s:?}");
            assert!(s.ends_with("\n\n"), "missing SSE double-newline suffix: {s:?}");
            let inner = &s["data: ".len()..s.len() - 2];
            if inner != "[DONE]" {
                assert!(
                    serde_json::from_str::<Value>(inner).is_ok(),
                    "translator emitted invalid JSON frame: {inner}"
                );
            }
        }
    }
}

#[test]
fn test_responses_event_semantic_output_and_pre_commit_failover_matrix() {
    // Table-driven classification across all Responses API lifecycle, progress, delta, and terminal events.
    // Asserts exact (saw_semantic_output, pre_commit_failover_preserved).
    let cases: &[(&str, &str, bool, bool)] = &[
        (
            "response.created",
            r#"{"type":"response.created","response":{"id":"r1"}}"#,
            false,
            true,
        ),
        (
            "response.in_progress",
            r#"{"type":"response.in_progress","response":{"id":"r1"}}"#,
            false,
            true,
        ),
        (
            "response.output_item.added",
            r#"{"type":"response.output_item.added","item":{"id":"msg_1","type":"message"}}"#,
            false,
            true,
        ),
        (
            "response.output_text.delta",
            r#"{"type":"response.output_text.delta","delta":"hello"}"#,
            true,
            false,
        ),
        (
            "response.custom_tool_call_input.delta",
            r#"{"type":"response.custom_tool_call_input.delta","delta":"{\"q\":1}"}"#,
            true,
            false,
        ),
        (
            "response.mcp_call_arguments.delta",
            r#"{"type":"response.mcp_call_arguments.delta","delta":"{\"a\":2}"}"#,
            true,
            false,
        ),
        (
            "response.reasoning_summary_part.added",
            r#"{"type":"response.reasoning_summary_part.added","part":{"type":"summary_text","text":""}}"#,
            true,
            false,
        ),
        (
            "response.web_search_call.in_progress",
            r#"{"type":"response.web_search_call.in_progress","item_id":"ws_1"}"#,
            true,
            false,
        ),
        (
            "response.file_search_call.in_progress",
            r#"{"type":"response.file_search_call.in_progress","item_id":"fs_1"}"#,
            true,
            false,
        ),
        (
            "response.image_generation_call.partial_image",
            r#"{"type":"response.image_generation_call.partial_image","partial_image_index":0}"#,
            true,
            false,
        ),
        (
            "response.completed",
            r#"{"type":"response.completed","response":{"id":"r1","usage":{"input_tokens":10,"output_tokens":5}}}"#,
            true,
            false,
        ),
        (
            "response.failed",
            r#"{"type":"response.failed","response":{"error":{"code":"server_is_overloaded","message":"busy"}}}"#,
            false,
            true,
        ),
        (
            "error",
            r#"{"type":"error","error":{"code":"usage_limit_reached","message":"quota full"}}"#,
            false,
            true,
        ),
    ];

    assert_eq!(cases.len(), 13);
    for &(label, payload, exp_semantic, exp_pre_commit_failover) in cases {
        let mut insp = SseFrameInspector::new();
        insp.feed(format!("data: {payload}\n\n").as_bytes());
        let pre_commit_failover_preserved = !insp.saw_semantic_output;
        assert_eq!(
            (insp.saw_semantic_output, pre_commit_failover_preserved),
            (exp_semantic, exp_pre_commit_failover),
            "event={label} payload={payload}"
        );

        // Verify that non-committed events truly preserve failover if followed immediately by an error
        if exp_pre_commit_failover && label != "response.failed" && label != "error" {
            insp.feed(b"data: {\"type\":\"error\",\"error\":{\"code\":\"rate_limit_exceeded\",\"message\":\"429\"}}\n\n");
            assert!(insp.telemetry.failed, "event={label}");
            assert!(insp.telemetry.in_stream_rate_limit, "event={label}");
            assert!(!insp.saw_semantic_output, "event={label} must stay pre-commit on rate-limit error");
        }
    }
}

#[test]
fn test_sse_seen_event_types_dedup_cap_and_multibyte_truncation() {
    let mut insp = SseFrameInspector::new();
    for i in 0..15 {
        let line = format!("data: {{\"type\":\"custom.event.{i}\"}}\n\n");
        insp.feed(line.as_bytes());
    }
    // Duplicate type does not grow list
    insp.feed(b"data: {\"type\":\"custom.event.0\"}\n\n");
    assert_eq!(insp.telemetry.staged_event_count, 16);
    assert_eq!(insp.telemetry.seen_event_types.len(), 10);
    assert_eq!(insp.telemetry.seen_event_types[0], "custom.event.0");

    // Multi-byte UTF-8 event type > 64 chars truncates on char boundary
    let mut insp_mb = SseFrameInspector::new();
    let long_type = "中🚀".repeat(50);
    insp_mb.feed(format!("data: {{\"type\":\"{long_type}\"}}\n\n").as_bytes());
    assert_eq!(insp_mb.telemetry.seen_event_types.len(), 1);
    assert_eq!(insp_mb.telemetry.seen_event_types[0].chars().count(), 64);
    assert_eq!(insp_mb.telemetry.staged_event_count, 1);
}

#[test]
fn test_rewrite_capacity_shed_json_and_sse_chunk() {
    // 1. Unmatched chunk returns None (zero-copy passthrough)
    let normal = b"event: response.created\r\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"r1\"}}\r\n\r\n";
    assert!(rewrite_capacity_shed_sse_chunk(normal).is_none());
    assert!(rewrite_capacity_shed_sse_chunk(b"data: [DONE]\n\n").is_none());
    assert!(rewrite_capacity_shed_sse_chunk(b": keep-alive\n").is_none());

    // 2. Non-capacity error stays untouched
    let auth_err = b"data: {\"type\":\"error\",\"error\":{\"code\":\"rate_limit_exceeded\",\"retry_after\":30}}\n\n";
    assert!(rewrite_capacity_shed_sse_chunk(auth_err).is_none());

    // 3. Rewrites error.code, error.type (if overloaded_error), strips retry hints and headers, preserves line endings
    let mixed = concat!(
        "event: error\r\n",
        "data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"code\":\"policy_capacity_unavailable\",\"type\":\"overloaded_error\",\"message\":\"busy\",\"retry_after\":60,\"resets_in_seconds\":120,\"resets_at\":9999999999,\"headers\":{\"Retry-After\":\"60\",\"retry-after-ms\":\"60000\",\"x-keep\":\"1\"}}}}\r\n",
        "\r\n",
        "data:{\"type\":\"error\",\"error\":{\"code\":\"slow_down\",\"retry_after\":10}}\n",
        "data: [DONE]\n"
    );
    let rewritten = rewrite_capacity_shed_sse_chunk(mixed.as_bytes()).expect("must rewrite");
    let text = std::str::from_utf8(&rewritten).unwrap();
    assert!(text.starts_with("event: error\r\n"));
    assert!(text.contains("\r\n\r\n"));
    assert!(text.ends_with("data: [DONE]\n"));

    let lines: Vec<&str> = text.split('\n').collect();
    let v1: Value = serde_json::from_str(lines[1].trim_end_matches('\r').strip_prefix("data: ").unwrap()).unwrap();
    let e1 = v1.pointer("/response/error").unwrap();
    assert_eq!(e1["code"], "server_error");
    assert_eq!(e1["type"], "server_error");
    assert!(e1.get("retry_after").is_none());
    assert!(e1.get("resets_in_seconds").is_none());
    assert!(e1.get("resets_at").is_none());
    assert!(e1["headers"].get("Retry-After").is_none());
    assert!(e1["headers"].get("retry-after-ms").is_none());
    assert_eq!(e1["headers"]["x-keep"], "1");

    let v2: Value = serde_json::from_str(lines[3].strip_prefix("data:").unwrap()).unwrap();
    let e2 = v2.get("error").unwrap();
    assert_eq!(e2["code"], "server_error");
    assert!(e2.get("retry_after").is_none());

    // 4. Direct JSON rewrite for type == overloaded_error without code
    let mut val = json!({"type":"error","error":{"type":"overloaded_error","retry_after":5}});
    assert!(rewrite_capacity_shed_json_event(&mut val));
    assert_eq!(val["error"]["code"], "server_error");
    assert_eq!(val["error"]["type"], "server_error");
    assert!(val["error"].get("retry_after").is_none());

    // 5. Flat top-level error event without nested `error` object
    let mut flat = json!({"type":"error","code":"server_is_overloaded","retry_after":12});
    assert!(rewrite_capacity_shed_json_event(&mut flat));
    assert_eq!(flat["code"], "server_error");
    assert!(flat.get("retry_after").is_none());
}

#[test]
fn test_sse_capacity_shed_rewriter_split_chunks_multiline_and_boundary() {
    let mut rw = SseCapacityShedRewriter::new();
    assert!(rw.is_at_boundary());

    // 1. Cross-chunk split JSON event: boundary stays false until \n\n arrives
    let out1 = rw.push(b"event: error\ndata: {\"type\":\"error\",");
    assert!(out1.is_empty());
    assert!(!rw.is_at_boundary());

    let out2 = rw.push(
        b"\"error\":{\"code\":\"server_is_overloaded\",\"type\":\"overloaded_error\",\"retry_after\":45}}\n\n",
    );
    assert!(rw.is_at_boundary());
    assert_eq!(out2.len(), 1);
    let s2 = std::str::from_utf8(&out2[0]).unwrap();
    assert!(s2.starts_with("event: error\n"));
    assert!(s2.contains("\"server_error\""));
    assert!(!s2.contains("server_is_overloaded"));
    assert!(!s2.contains("overloaded_error"));
    assert!(!s2.contains("retry_after"));

    // 2. Multi-line `data:` JSON event + CRLF line endings
    let multiline = concat!(
        "event: response.failed\r\n",
        "data: {\"type\":\"response.failed\",\r\n",
        "data: \"response\":{\"error\":{\"code\":\"slow_down\",\"resets_in_seconds\":30}}}\r\n",
        "\r\n"
    );
    let out3 = rw.push(multiline.as_bytes());
    assert!(rw.is_at_boundary());
    assert_eq!(out3.len(), 1);
    let s3 = std::str::from_utf8(&out3[0]).unwrap();
    assert!(s3.starts_with("event: response.failed\r\n"));
    assert!(s3.ends_with("\r\n\r\n"));
    assert!(s3.contains("\"server_error\""));
    assert!(!s3.contains("slow_down"));
    assert!(!s3.contains("resets_in_seconds"));
    assert_eq!(s3.matches("data:").count(), 1);

    // 3. Same chunk containing semantic delta + server_is_overloaded error event
    let combo = concat!(
        "event: response.output_text.delta\n",
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}\n\n",
        "event: error\n",
        "data: {\"type\":\"error\",\"error\":{\"code\":\"server_is_overloaded\",\"retry_after\":99}}\n\n"
    );
    let out4 = rw.push(combo.as_bytes());
    assert!(rw.is_at_boundary());
    assert_eq!(out4.len(), 2);
    assert!(std::str::from_utf8(&out4[0]).unwrap().contains("\"delta\":\"hi\""));
    let s4_err = std::str::from_utf8(&out4[1]).unwrap();
    assert!(s4_err.contains("\"server_error\""));
    assert!(!s4_err.contains("server_is_overloaded"));
    assert!(!s4_err.contains("retry_after"));

    // 4. EOF unterminated trailing frame flushed & rewritten via finish()
    let out5 = rw.push(b"data: {\"type\":\"error\",\"error\":{\"code\":\"model_at_capacity\",\"retry_after\":10}}");
    assert!(out5.is_empty());
    assert!(!rw.is_at_boundary());
    let tail = rw.finish().expect("finish must flush trailing event");
    assert!(rw.is_at_boundary());
    let s_tail = std::str::from_utf8(&tail).unwrap();
    assert!(s_tail.contains("\"server_error\""));
    assert!(!s_tail.contains("model_at_capacity"));
    assert!(!s_tail.contains("retry_after"));

    // 5. Oversized incomplete event (>256 KiB) flushes raw without OOM and clears boundary until \n\n
    let big = format!("data: {}", "x".repeat(MAX_CAPACITY_SHED_REWRITE_BUFFER_BYTES + 32));
    let out6 = rw.push(big.as_bytes());
    assert_eq!(out6.len(), 1);
    assert!(!rw.is_at_boundary());
    let out7 = rw.push(b"tail\n\n");
    assert_eq!(out7.len(), 1);
    assert!(rw.is_at_boundary());

    // 6. Passthrough cross-chunk CRLFCRLF boundary split (`\r\n` + `\r\n`) followed by server_is_overloaded
    let big_crlf = format!(
        "data: {}\r\n",
        "y".repeat(MAX_CAPACITY_SHED_REWRITE_BUFFER_BYTES + 32)
    );
    let out8 = rw.push(big_crlf.as_bytes());
    assert_eq!(out8.len(), 1);
    assert!(!rw.is_at_boundary());
    let out9 = rw.push(
        b"\r\nevent: error\r\ndata: {\"type\":\"error\",\"error\":{\"code\":\"server_is_overloaded\",\"retry_after\":33}}\r\n\r\n",
    );
    assert!(rw.is_at_boundary());
    assert_eq!(out9.len(), 2);
    assert_eq!(&out9[0][..], b"\r\n");
    let s9 = std::str::from_utf8(&out9[1]).unwrap();
    assert!(s9.contains("\"server_error\""));
    assert!(!s9.contains("server_is_overloaded"));
    assert!(!s9.contains("retry_after"));
}

#[test]
fn test_sse_inspector_compaction_and_active_progress_events_and_lowercase_failed_codes() {
    // LIVE P0-1: All 6 newly added active progress events mark saw_semantic_output = true
    for ev_type in [
        "response.compaction.compacting",
        "response.compaction.completed",
        "response.compaction.done",
        "response.code_interpreter_call.in_progress",
        "response.code_interpreter_call.interpreting",
        "response.mcp_call.in_progress",
    ] {
        let mut insp = SseFrameInspector::new();
        insp.feed(b"data: {\"type\":\"response.created\",\"response\":{\"id\":\"r_cmp\"}}\n\n");
        insp.feed(b"data: {\"type\":\"response.in_progress\",\"response\":{\"id\":\"r_cmp\"}}\n\n");
        assert!(!insp.saw_semantic_output, "pre-progress must remain false for {ev_type}");
        insp.feed(format!("data: {{\"type\":\"{ev_type}\",\"item_id\":\"it_1\"}}\n\n").as_bytes());
        assert!(insp.saw_semantic_output, "active progress must commit stream: {ev_type}");
    }

    // Active progress event with attached usage still falls through to extract usage
    let mut cmp_usage = SseFrameInspector::new();
    cmp_usage.feed(
        b"data: {\"type\":\"response.compaction.completed\",\"usage\":{\"input_tokens\":1000,\"output_tokens\":25}}\n\n",
    );
    assert!(cmp_usage.saw_semantic_output);
    assert_eq!(cmp_usage.telemetry.usage.input_tokens, 1000);
    assert_eq!(cmp_usage.telemetry.usage.output_tokens, 25);

    // LIVE P1-2: `failed_error_code` / `failed_error_type` normalized lowercase, plus case-insensitive CapacityShed
    let mut ctx_fail = SseFrameInspector::new();
    ctx_fail.feed(
        b"data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"type\":\"Invalid_Request_Error\",\"code\":\"Context_Length_Exceeded\",\"message\":\"Your input exceeds the context window\"}}}\n\n",
    );
    assert!(ctx_fail.telemetry.failed);
    assert_eq!(
        ctx_fail.telemetry.failed_error_code.as_deref(),
        Some("context_length_exceeded")
    );
    assert_eq!(
        ctx_fail.telemetry.failed_error_type.as_deref(),
        Some("invalid_request_error")
    );
    assert!(!ctx_fail.telemetry.in_stream_capacity_shed);
    assert!(!ctx_fail.telemetry.in_stream_overload);

    // Uppercase capacity shed code & type are normalized and detected
    let mut cap_upper = SseFrameInspector::new();
    cap_upper.feed(
        b"data: {\"type\":\"error\",\"error\":{\"type\":\"OVERLOADED_ERROR\",\"code\":\"SERVER_IS_OVERLOADED\",\"message\":\"busy\",\"retry_after\":18}}\n\n",
    );
    assert!(cap_upper.telemetry.failed);
    assert!(cap_upper.telemetry.in_stream_capacity_shed);
    assert_eq!(
        cap_upper.telemetry.failed_error_code.as_deref(),
        Some("server_is_overloaded")
    );
    assert_eq!(
        cap_upper.telemetry.failed_error_type.as_deref(),
        Some("overloaded_error")
    );
    assert_eq!(cap_upper.telemetry.retry_after_seconds, Some(18));

    // Flat top-level error without nested `error` object records `code` but does NOT pollute `failed_error_type` with `"error"`
    let mut flat_err = SseFrameInspector::new();
    flat_err.feed(b"data: {\"type\":\"error\",\"code\":\"SLOW_DOWN\",\"message\":\"slow\"}\n\n");
    assert!(flat_err.telemetry.in_stream_capacity_shed);
    assert_eq!(flat_err.telemetry.failed_error_code.as_deref(), Some("slow_down"));
    assert_eq!(flat_err.telemetry.failed_error_type, None);
}

#[test]
fn test_sse_capacity_shed_rewriter_hot_path_coalescing_cr_cr_downstream_boundary_and_passthrough_3byte() {
    // 1. Hot-path coalescing: consecutive unrewritten delta events collapse into a single Bytes slice
    let mut rw = SseCapacityShedRewriter::new();
    let multi_deltas = concat!(
        "event: response.output_text.delta\n",
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"a\"}\n\n",
        "event: response.output_text.delta\n",
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"b\"}\n\n",
        "event: response.output_text.delta\n",
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"c\"}\n\n"
    );
    let coalesced = rw.push(multi_deltas.as_bytes());
    assert_eq!(coalesced.len(), 1, "consecutive unrewritten events must coalesce into 1 Bytes");
    assert_eq!(coalesced[0].as_ref(), multi_deltas.as_bytes());
    assert!(rw.is_at_boundary());
    assert!(rw.is_downstream_at_boundary());

    // Mixed run: 2 normal deltas + 1 uppercase capacity shed + 2 normal deltas => 3 slices
    let mixed_runs = concat!(
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"1\"}\n\n",
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"2\"}\n\n",
        "data: {\"type\":\"error\",\"error\":{\"code\":\"SLOW_DOWN\",\"retry_after\":7}}\n\n",
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"3\"}\n\n",
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"4\"}\n\n"
    );
    let mixed_out = rw.push(mixed_runs.as_bytes());
    assert_eq!(mixed_out.len(), 3);
    assert!(std::str::from_utf8(&mixed_out[0]).unwrap().contains("\"delta\":\"2\""));
    let err_s = std::str::from_utf8(&mixed_out[1]).unwrap();
    assert!(err_s.contains("\"server_error\""));
    assert!(!err_s.contains("SLOW_DOWN"));
    assert!(!err_s.contains("retry_after"));
    assert!(std::str::from_utf8(&mixed_out[2]).unwrap().contains("\"delta\":\"4\""));

    // 2. WHATWG standalone `\r\r` and `\r\r\n` boundaries + `\r` line endings inside rewritten event
    let cr_event = b"event: error\rdata: {\"type\":\"error\",\"error\":{\"code\":\"model_at_capacity\",\"retry_after\":9}}\r\r";
    let cr_out = rw.push(cr_event);
    assert_eq!(cr_out.len(), 1);
    assert!(rw.is_at_boundary());
    let cr_s = std::str::from_utf8(&cr_out[0]).unwrap();
    assert!(cr_s.starts_with("event: error\r"));
    assert!(cr_s.ends_with("\r\r"));
    assert!(cr_s.contains("\"server_error\""));
    assert!(!cr_s.contains("model_at_capacity"));

    // Mixed LF+CR (`\n\r` + non-`\n`) and CRLF+CR (`\r\n\r` + non-`\n`) boundaries must split cleanly
    // so adjacent events are never merged and CapacityShed frames remain rewritten.
    let lf_cr_combo = concat!(
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}\n\r",
        "data: {\"type\":\"error\",\"error\":{\"code\":\"server_is_overloaded\",\"retry_after\":11}}\r\n\r",
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"tail\"}\n\n"
    );
    let lf_cr_out = rw.push(lf_cr_combo.as_bytes());
    assert!(rw.is_at_boundary());
    assert_eq!(lf_cr_out.len(), 3);
    assert!(std::str::from_utf8(&lf_cr_out[0]).unwrap().ends_with("\n\r"));
    let lf_cr_err = std::str::from_utf8(&lf_cr_out[1]).unwrap();
    assert!(lf_cr_err.contains("\"server_error\""));
    assert!(!lf_cr_err.contains("server_is_overloaded"));
    assert!(!lf_cr_err.contains("retry_after"));
    assert!(lf_cr_err.ends_with("\r\n\r"));
    assert!(std::str::from_utf8(&lf_cr_out[2]).unwrap().contains("\"delta\":\"tail\""));

    // Split `\n\r` + non-`\n` across chunks: trailing `\n\r` waits for next byte, then splits cleanly
    let split_lf_cr1 = rw.push(b"data: {\"type\":\"error\",\"error\":{\"code\":\"slow_down\",\"retry_after\":4}}\n\r");
    assert!(split_lf_cr1.is_empty());
    assert!(rw.is_downstream_at_boundary());
    let split_lf_cr2 = rw.push(b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"after\"}\n\n");
    assert_eq!(split_lf_cr2.len(), 2);
    assert!(std::str::from_utf8(&split_lf_cr2[0]).unwrap().contains("\"server_error\""));
    assert!(std::str::from_utf8(&split_lf_cr2[0]).unwrap().ends_with("\n\r"));
    assert!(std::str::from_utf8(&split_lf_cr2[1]).unwrap().contains("\"delta\":\"after\""));
    assert!(rw.is_at_boundary());

    // Split `\r\n\r` + `\n` across chunks must NOT tear CRLFCRLF prematurely
    let p1 = rw.push(b"data: {\"type\":\"error\",\"error\":{\"code\":\"slow_down\"}}\r\n\r");
    assert!(p1.is_empty());
    assert!(!rw.is_at_boundary());
    assert!(rw.is_downstream_at_boundary());
    let p2 = rw.push(b"\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"next\"}\r\n\r\n");
    assert_eq!(p2.len(), 2);
    assert!(std::str::from_utf8(&p2[0]).unwrap().contains("\"server_error\""));
    assert!(std::str::from_utf8(&p2[0]).unwrap().ends_with("\r\n\r\n"));
    assert!(std::str::from_utf8(&p2[1]).unwrap().contains("\"delta\":\"next\""));
    assert!(rw.is_at_boundary());

    // 3. CODE P0-3: `is_downstream_at_boundary()` stays true when `buf` holds partial frame or `: ping\n`
    let mut rw_ka = SseCapacityShedRewriter::new();
    assert!(rw_ka.is_at_boundary());
    assert!(rw_ka.is_downstream_at_boundary());

    // Single-line comment buffered (nothing flushed downstream) -> downstream is still at boundary!
    assert!(rw_ka.push(b": ping\n").is_empty());
    assert!(!rw_ka.is_at_boundary());
    assert!(rw_ka.is_downstream_at_boundary());

    // Partial event buffered -> downstream still at boundary
    assert!(rw_ka.push(b"event: response.created\n").is_empty());
    assert!(!rw_ka.is_at_boundary());
    assert!(rw_ka.is_downstream_at_boundary());

    // Completing the event flushes it cleanly
    let done = rw_ka.push(b"data: {\"type\":\"response.created\"}\n\n");
    assert_eq!(done.len(), 1);
    assert!(rw_ka.is_at_boundary());
    assert!(rw_ka.is_downstream_at_boundary());

    // Complete event + trailing partial frame -> complete flushed at boundary, partial buffered
    let partial_combo = rw_ka.push(
        b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}\n\ndata: {\"type\":\"half",
    );
    assert_eq!(partial_combo.len(), 1);
    assert!(!rw_ka.is_at_boundary());
    assert!(rw_ka.is_downstream_at_boundary());
    let _ = rw_ka.finish();

    // 4. Oversized >256 KiB passthrough across 3-byte `\r\n\r` + `\n` split boundary
    let mut rw_pt = SseCapacityShedRewriter::new();
    // First buffer small prefix, then overflow with >256 KiB ending in `\r\n\r`
    assert!(rw_pt.push(b"data: ").is_empty());
    assert!(rw_pt.is_downstream_at_boundary());
    let huge_body = format!("{}\r\n\r", "z".repeat(MAX_CAPACITY_SHED_REWRITE_BUFFER_BYTES + 16));
    let pt1 = rw_pt.push(huge_body.as_bytes());
    assert!(!pt1.is_empty());
    assert!(!rw_pt.is_at_boundary());
    assert!(
        !rw_pt.is_downstream_at_boundary(),
        "passthrough must forbid keepalive injection mid-frame"
    );

    // Next chunk starts with `\n` completing the 4-byte `\r\n\r\n` boundary, followed by capacity shed
    let pt2 = rw_pt.push(
        b"\ndata: {\"type\":\"error\",\"error\":{\"code\":\"policy_capacity_unavailable\",\"retry_after\":22}}\n\n",
    );
    assert!(rw_pt.is_at_boundary());
    assert!(rw_pt.is_downstream_at_boundary());
    assert_eq!(pt2.len(), 2);
    assert_eq!(pt2[0].as_ref(), b"\n");
    let pt2_s = std::str::from_utf8(&pt2[1]).unwrap();
    assert!(pt2_s.contains("\"server_error\""));
    assert!(!pt2_s.contains("policy_capacity_unavailable"));
    assert!(!pt2_s.contains("retry_after"));

    // Oversized passthrough ending in `\r` recovered by leading `\r`
    let huge_cr = format!("data: {}\r", "k".repeat(MAX_CAPACITY_SHED_REWRITE_BUFFER_BYTES + 8));
    let pt_cr1 = rw_pt.push(huge_cr.as_bytes());
    assert_eq!(pt_cr1.len(), 1);
    assert!(!rw_pt.is_downstream_at_boundary());
    let pt_cr2 = rw_pt.push(
        b"\rdata: {\"type\":\"error\",\"error\":{\"code\":\"server_is_overloaded\",\"retry_after\":5}}\n\n",
    );
    assert!(rw_pt.is_at_boundary());
    assert!(rw_pt.is_downstream_at_boundary());
    assert_eq!(pt_cr2.len(), 2);
    assert_eq!(pt_cr2[0].as_ref(), b"\r");
    assert!(std::str::from_utf8(&pt_cr2[1]).unwrap().contains("\"server_error\""));

    // Oversized passthrough ending in `\n\r` followed by non-`\n` next chunk recovers cleanly (`end == 0`)
    let huge_lf_cr = format!("data: {}\n\r", "m".repeat(MAX_CAPACITY_SHED_REWRITE_BUFFER_BYTES + 8));
    let pt_lf_cr1 = rw_pt.push(huge_lf_cr.as_bytes());
    assert_eq!(pt_lf_cr1.len(), 1);
    assert!(!rw_pt.is_downstream_at_boundary());
    let pt_lf_cr2 = rw_pt.push(
        b"data: {\"type\":\"error\",\"error\":{\"code\":\"slow_down\",\"retry_after\":3}}\n\n",
    );
    assert!(rw_pt.is_at_boundary());
    assert!(rw_pt.is_downstream_at_boundary());
    assert_eq!(pt_lf_cr2.len(), 1);
    let pt_lf_cr2_s = std::str::from_utf8(&pt_lf_cr2[0]).unwrap();
    assert!(pt_lf_cr2_s.contains("\"server_error\""));
    assert!(!pt_lf_cr2_s.contains("slow_down"));
    assert!(!pt_lf_cr2_s.contains("retry_after"));

    // Fast helper edge checks
    assert!(!contains_subslice_ascii_case_insensitive(b"abc", b""));
    assert!(!contains_subslice_ascii_case_insensitive(b"ab", b"abc"));
    assert!(contains_subslice_ascii_case_insensitive(b"xxSLOW_DOWNyy", b"slow_down"));
}

#[test]
fn test_active_progress_event_types_shared_single_source_of_truth() {
    assert_eq!(ACTIVE_PROGRESS_EVENT_TYPES.len(), 11);
    for &ev_type in ACTIVE_PROGRESS_EVENT_TYPES {
        assert!(
            is_active_progress_event_type(ev_type),
            "expected active progress event: {ev_type}"
        );
        let mut insp = SseFrameInspector::new();
        insp.feed(format!("data: {{\"type\":\"{ev_type}\",\"item_id\":\"it_1\"}}\n\n").as_bytes());
        assert!(
            insp.saw_semantic_output,
            "SseFrameInspector must commit stream for active progress event {ev_type}"
        );
    }

    // Lifecycle / terminal / delta / unknown types are NOT in ACTIVE_PROGRESS_EVENT_TYPES
    for non_progress in [
        "response.created",
        "response.in_progress",
        "response.output_item.added",
        "response.output_text.delta",
        "response.completed",
        "response.failed",
        "error",
        "",
    ] {
        assert!(
            !is_active_progress_event_type(non_progress),
            "must NOT classify {non_progress} as active progress"
        );
    }
}

#[test]
fn test_in_stream_capacity_shed_and_rewrite_parity_plus_rate_limit_types() {
    // 1. Every structured frame that sets `in_stream_capacity_shed == true` MUST be rewritten by
    //    `rewrite_capacity_shed_json_event` AND `rewrite_capacity_shed_sse_event` to `server_error`
    //    with all retry hints (`retry_after`, `resets_in_seconds`, `resets_at`, retry headers) stripped.
    let capacity_shed_frames = [
        // Standard codes across nested `/error`, `/response/error`, and flat error shapes
        r#"{"type":"error","error":{"code":"server_is_overloaded","message":"busy","retry_after":45,"resets_in_seconds":90,"resets_at":1999999999,"headers":{"Retry-After":"45","retry-after-ms":"45000","x-keep":"ok"}}}"#,
        r#"{"type":"response.failed","response":{"error":{"code":"model_at_capacity","message":"at cap","retry_after":30,"resets_in_seconds":60,"resets_at":1999999999}}}"#,
        r#"{"type":"error","error":{"code":"slow_down","type":"rate_limit_error","message":"slow","retry_after":12,"resets_in_seconds":24,"resets_at":1999999999}}"#,
        r#"{"type":"response.failed","response":{"error":{"code":"policy_capacity_unavailable","retry_after":18,"resets_at":1999999999}}}"#,
        // Mixed-case & surrounding whitespace normalization parity
        r#"{"type":"error","error":{"code":"  SLOW_DOWN  ","message":"trimmed","retry_after":22,"resets_in_seconds":44}}"#,
        r#"{"type":"response.failed","response":{"error":{"type":"  OVERLOADED_ERROR ","message":"busy","retry_after":15,"resets_at":1999999999}}}"#,
        // Flat top-level error object
        r#"{"type":"error","code":"SERVER_IS_OVERLOADED","retry_after":9,"resets_in_seconds":18,"resets_at":1999999999}"#,
        // Message-only capacity-shed triggers (previously diverged between inspector and rewriter!)
        r#"{"type":"error","error":{"message":"Upstream reported server_is_overloaded transiently","retry_after":33,"resets_in_seconds":66,"resets_at":1999999999}}"#,
        r#"{"type":"response.failed","response":{"error":{"message":"Upstream MODEL_AT_CAPACITY right now","retry_after":19,"resets_at":1999999999}}}"#,
    ];

    for raw in capacity_shed_frames {
        let mut insp = SseFrameInspector::new();
        let sse_event = format!("event: error\ndata: {raw}\n\n");
        insp.feed(sse_event.as_bytes());
        assert!(insp.telemetry.failed, "raw={raw}");
        assert!(
            insp.telemetry.in_stream_capacity_shed,
            "inspector must flag in_stream_capacity_shed for raw={raw}"
        );
        assert!(!insp.telemetry.in_stream_rate_limit, "raw={raw}");
        assert!(!insp.telemetry.in_stream_overload, "raw={raw}");

        // Direct JSON rewrite parity
        let mut val: Value = serde_json::from_str(raw).unwrap();
        assert!(
            rewrite_capacity_shed_json_event(&mut val),
            "rewrite_capacity_shed_json_event MUST rewrite every in_stream_capacity_shed frame: raw={raw}"
        );
        let err_obj = val
            .pointer("/response/error")
            .or_else(|| val.get("error"))
            .filter(|v| v.is_object())
            .unwrap_or(&val);
        assert_eq!(err_obj["code"], "server_error", "raw={raw}");
        assert!(err_obj.get("retry_after").is_none(), "raw={raw}");
        assert!(err_obj.get("resets_in_seconds").is_none(), "raw={raw}");
        assert!(err_obj.get("resets_at").is_none(), "raw={raw}");
        if let Some(hdrs) = err_obj.get("headers").and_then(Value::as_object) {
            assert!(
                !hdrs.keys().any(|k| k.eq_ignore_ascii_case("retry-after")
                    || k.eq_ignore_ascii_case("retry-after-ms")),
                "retry headers must be stripped: raw={raw}"
            );
            assert_eq!(hdrs.get("x-keep").and_then(Value::as_str), Some("ok"));
        }
        if err_obj.get("type").and_then(Value::as_str).is_some() && val.get("type") != Some(err_obj) {
            let t = err_obj.get("type").and_then(Value::as_str).unwrap();
            assert_ne!(t.to_ascii_lowercase(), "overloaded_error", "raw={raw}");
            assert_ne!(t.to_ascii_lowercase(), "rate_limit_error", "raw={raw}");
        }

        // SSE event rewrite parity (including ASCII fast-screen)
        let rewritten_bytes = rewrite_capacity_shed_sse_event(sse_event.as_bytes())
            .unwrap_or_else(|| panic!("rewrite_capacity_shed_sse_event MUST rewrite raw={raw}"));
        let rewritten_str = std::str::from_utf8(&rewritten_bytes).unwrap();
        assert!(rewritten_str.contains("\"server_error\""), "raw={raw}");
        assert!(!rewritten_str.contains("retry_after"), "raw={raw}");
        assert!(!rewritten_str.contains("resets_in_seconds"), "raw={raw}");
        assert!(!rewritten_str.contains("resets_at"), "raw={raw}");
        assert!(!rewritten_str.contains("retry-after-ms"), "raw={raw}");
    }

    // 2. Rate-limit via `err_type == "rate_limit_error" | "insufficient_quota"` (plus quota code
    //    precedence over message text) MUST flag `in_stream_rate_limit == true`,
    //    `in_stream_capacity_shed == false`, and NOT be rewritten by `rewrite_capacity_shed_json_event`.
    let rate_limit_frames = [
        r#"{"type":"error","error":{"type":"rate_limit_error","message":"Too many requests","retry_after":60}}"#,
        r#"{"type":"response.failed","response":{"error":{"type":"RATE_LIMIT_ERROR","message":"slow down please","retry_after":40}}}"#,
        r#"{"type":"error","error":{"type":"insufficient_quota","message":"Quota exceeded","retry_after":120}}"#,
        r#"{"type":"response.failed","response":{"error":{"type":"  INSUFFICIENT_QUOTA ","message":"No quota left"}}}"#,
        r#"{"type":"error","error":{"type":"usage_limit_reached","message":"Limit reached","retry_after":300}}"#,
        // Explicit quota code wins over diagnostic text mentioning server_is_overloaded
        r#"{"type":"error","error":{"code":"usage_limit_reached","message":"server_is_overloaded diagnostic","retry_after":90}}"#,
    ];

    for raw in rate_limit_frames {
        let mut insp = SseFrameInspector::new();
        let sse_event = format!("data: {raw}\n\n");
        insp.feed(sse_event.as_bytes());
        assert!(insp.telemetry.failed, "raw={raw}");
        assert!(
            insp.telemetry.in_stream_rate_limit,
            "inspector must flag in_stream_rate_limit for raw={raw}"
        );
        assert!(
            !insp.telemetry.in_stream_capacity_shed,
            "rate limit frame must NOT flag in_stream_capacity_shed: raw={raw}"
        );
        let mut val: Value = serde_json::from_str(raw).unwrap();
        assert!(
            !rewrite_capacity_shed_json_event(&mut val),
            "rate limit frame must NOT be rewritten as capacity shed: raw={raw}"
        );
        assert!(
            rewrite_capacity_shed_sse_event(sse_event.as_bytes()).is_none(),
            "rate limit SSE frame must NOT be rewritten: raw={raw}"
        );
    }
}

#[test]
fn test_sse_inspector_response_metadata_safety_buffering() {
    // 1. metadata.type == "safety_buffering" / "safety_buffering_released" sets saw_safety_buffering
    //    without marking saw_semantic_output (does not commit stream or pollute TTFT).
    for payload in [
        r#"{"type":"response.metadata","metadata":{"type":"safety_buffering"}}"#,
        r#"{"type":"response.metadata","metadata":{"type":"safety_buffering_released"}}"#,
        r#"{"type":"response.metadata","safety_buffering":true}"#,
        r#"{"type":"response.metadata","safety_buffering":{"active":true}}"#,
        r#"{"type":"response.metadata","safety_buffering":"pending"}"#,
    ] {
        let mut insp = SseFrameInspector::new();
        insp.feed(format!("data: {payload}\n\n").as_bytes());
        assert!(
            insp.telemetry.saw_safety_buffering,
            "expected saw_safety_buffering=true for {payload}"
        );
        assert!(
            !insp.saw_semantic_output,
            "response.metadata must NOT mark saw_semantic_output for {payload}"
        );
    }

    // 2. Ordinary response.metadata (and empty/false/null/non-matching) leaves both flags false
    for payload in [
        r#"{"type":"response.metadata","metadata":{"type":"trace","id":"t1"}}"#,
        r#"{"type":"response.metadata","safety_buffering":false}"#,
        r#"{"type":"response.metadata","safety_buffering":""}"#,
        r#"{"type":"response.metadata","safety_buffering":null}"#,
        r#"{"type":"response.metadata","safety_buffering":{}}"#,
        r#"{"type":"response.metadata","safety_buffering":[]}"#,
        r#"{"type":"response.metadata","metadata":{"type":"other","note":"safety_buffering"}}"#,
    ] {
        let mut insp = SseFrameInspector::new();
        insp.feed(format!("data: {payload}\n\n").as_bytes());
        assert!(
            !insp.telemetry.saw_safety_buffering,
            "expected saw_safety_buffering=false for {payload}"
        );
        assert!(
            !insp.saw_semantic_output,
            "response.metadata must NOT mark saw_semantic_output for {payload}"
        );
        assert_eq!(
            insp.telemetry.staged_event_count, 0,
            "response.metadata must NOT inflate staged_event_count for {payload}"
        );
    }

    // 3. New Codex events: `codex.response.metadata`, `codex.rate_limits`, `responsesapi.websocket_timing`
    let mut insp_new = SseFrameInspector::new();
    insp_new.feed(
        concat!(
            "data: {\"type\":\"codex.response.metadata\",\"safety_buffering\":true}\n\n",
            "data: {\"type\":\"codex.rate_limits\",\"rate_limits\":{\"primary\":{\"used_percent\":12.0}}}\n\n",
            "data: {\"type\":\"responsesapi.websocket_timing\",\"timing_metrics\":{}}\n\n"
        )
        .as_bytes(),
    );
    assert!(insp_new.telemetry.saw_safety_buffering);
    assert!(!insp_new.saw_semantic_output);
    assert_eq!(
        insp_new.telemetry.staged_event_count, 0,
        "codex metadata/rate_limits/timing events must not inflate staged_event_count"
    );
}

#[test]
fn test_extract_usage_preserves_cache_and_input_on_regressed_frames() {
    let mut u = TokenUsage::default();
    extract_usage_from_value(
        Some(&json!({"input_tokens": 1000, "input_tokens_details": {"cached_tokens": 700}, "output_tokens": 10})),
        &mut u,
    );
    assert_eq!((u.input_tokens, u.cache_read_tokens, u.output_tokens), (300, 700, 10));

    // Same total input without cached_tokens keeps prior cache_read_tokens
    extract_usage_from_value(Some(&json!({"input_tokens": 1000, "output_tokens": 12})), &mut u);
    assert_eq!((u.input_tokens, u.cache_read_tokens, u.output_tokens), (300, 700, 12));

    // Smaller input_tokens frame does not regress prior (300, 700)
    extract_usage_from_value(Some(&json!({"input_tokens": 100, "output_tokens": 15})), &mut u);
    assert_eq!((u.input_tokens, u.cache_read_tokens, u.output_tokens), (300, 700, 15));

    // Larger total input updates to the new breakdown
    extract_usage_from_value(
        Some(&json!({"input_tokens": 1200, "input_tokens_details": {"cached_tokens": 800}, "output_tokens": 20})),
        &mut u,
    );
    assert_eq!((u.input_tokens, u.cache_read_tokens, u.output_tokens), (400, 800, 20));
}

#[test]
fn test_non_event_preview_bounds_huge_multibyte_line_cleanly() {
    let mut insp = SseFrameInspector::new();
    // 60000 3-byte UTF-8 chars (180 KiB) on a single non-SSE line
    let huge = format!("{}\n", "中".repeat(60_000));
    insp.feed(huge.as_bytes());
    insp.finish();
    assert_eq!(insp.telemetry.non_event_preview.chars().count(), 512);
    assert!(insp.telemetry.non_event_preview.chars().all(|c| c == '中'));
}

#[test]
fn test_progressive_lifecycle_and_output_item_done_commit() {
    // 1. response.in_progress + response.output_item.added mark saw_progress_lifecycle=true
    //    while keeping saw_semantic_output=false so fast pre-commit failover still catches instant faults.
    let mut insp = SseFrameInspector::new();
    insp.feed(b"data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_p1\"}}\n\n");
    assert!(!insp.telemetry.saw_progress_lifecycle);
    assert!(!insp.saw_semantic_output);

    insp.feed(b"data: {\"type\":\"response.in_progress\",\"response\":{\"id\":\"resp_p1\"}}\n\n");
    assert!(insp.telemetry.saw_progress_lifecycle);
    assert!(!insp.saw_semantic_output);

    insp.feed(b"data: {\"type\":\"response.output_item.added\",\"item\":{\"id\":\"rs_1\",\"type\":\"reasoning\",\"summary\":[]}}\n\n");
    assert!(insp.telemetry.saw_progress_lifecycle);
    assert!(!insp.saw_semantic_output);

    // 2. response.output_item.done immediately commits semantic output
    insp.feed(b"data: {\"type\":\"response.output_item.done\",\"item\":{\"id\":\"rs_1\",\"type\":\"reasoning\"}}\n\n");
    assert!(insp.saw_semantic_output);

    // 3. Message output_item.added also marks saw_progress_lifecycle while preserving immediate failover
    let mut msg_insp = SseFrameInspector::new();
    msg_insp.feed(b"data: {\"type\":\"response.output_item.added\",\"item\":{\"id\":\"msg_1\",\"type\":\"message\"}}\n\n");
    assert!(msg_insp.telemetry.saw_progress_lifecycle);
    assert!(!msg_insp.saw_semantic_output);
}
