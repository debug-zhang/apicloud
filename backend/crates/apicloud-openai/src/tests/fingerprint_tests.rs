use super::*;
use crate::test_support::mk_test_account;
use apicloud_core::domain::AccountAuthType;
use http::{HeaderMap, HeaderValue};
use serde_json::{Map, Value, json};
use std::collections::HashSet;

#[test]
fn test_fingerprint_mode_parse_as_str_and_requires_seed() {
    for (raw, expected, s, req) in [
        (Some("off"), Some(CodexFingerprintMode::Off), "off", false),
        (Some("  device  "), Some(CodexFingerprintMode::Device), "device", true),
        (Some("session"), Some(CodexFingerprintMode::Session), "session", true),
        (Some("full"), Some(CodexFingerprintMode::Full), "full", true),
    ] {
        let parsed = CodexFingerprintMode::parse(raw);
        assert_eq!(parsed, expected);
        let m = parsed.unwrap();
        assert_eq!(m.as_str(), s);
        assert_eq!(m.requires_seed(), req);
    }

    for invalid in [None, Some(""), Some("   "), Some("OFF"), Some("FULL"), Some("strict")] {
        assert_eq!(CodexFingerprintMode::parse(invalid), None);
    }
}

#[test]
fn test_uuid_and_device_id_validation_and_seed_generation() {
    let mut seeds = HashSet::new();
    for _ in 0..64 {
        let s = generate_fingerprint_seed();
        assert_eq!(validate_canonical_uuid(&s), Some(s.clone()));
        assert!(seeds.insert(s), "random UUIDv4 seed must not collide");
    }

    // Valid UUID with surrounding spaces is trimmed & accepted
    let sample = generate_fingerprint_seed();
    assert_eq!(validate_canonical_uuid(&format!("  {sample}  ")), Some(sample.clone()));

    // Invalid UUID forms rejected
    assert_eq!(
        validate_canonical_uuid("00000000-0000-0000-0000-000000000000"),
        None
    ); // nil UUID
    assert_eq!(validate_canonical_uuid(&sample.to_uppercase()), None); // non-canonical uppercase
    assert_eq!(validate_canonical_uuid(&sample.replace('-', "")), None); // missing hyphens
    assert_eq!(validate_canonical_uuid("not-a-uuid"), None);
    assert_eq!(validate_canonical_uuid(""), None);

    // R2-232: safe device id validation
    assert_eq!(
        validate_safe_device_id("  dev-01_a.b:c  "),
        Some("dev-01_a.b:c".into())
    );
    let max_len = "a".repeat(128);
    assert_eq!(validate_safe_device_id(&max_len), Some(max_len));
    assert_eq!(validate_safe_device_id(&"a".repeat(129)), None);
    for bad in [
        "",
        "   ",
        "bad\r\nX-Inject: 1",
        "bad\nline",
        "bad\0nul",
        "has space",
        "中文设备",
        "semi;colon",
    ] {
        assert_eq!(validate_safe_device_id(bad), None, "must reject {bad:?}");
    }
}

#[test]
fn test_ensure_seed_in_extra_idempotent_and_repairs_bad_seeds() {
    let valid_seed = generate_fingerprint_seed();
    let mut extra = Map::new();
    extra.insert(
        CODEX_FINGERPRINT_SEED_KEY.into(),
        Value::String(format!("  {valid_seed} ")),
    );
    // Existing valid seed -> returns None and normalizes stored value
    assert!(ensure_seed_in_extra(&mut extra).is_none());
    assert_eq!(extra[CODEX_FINGERPRINT_SEED_KEY], valid_seed);

    // Missing / malformed / nil / non-string -> generates fresh valid seed and returns Some
    for bad_val in [
        None,
        Some(Value::Null),
        Some(Value::from(12345)),
        Some(Value::String("00000000-0000-0000-0000-000000000000".into())),
        Some(Value::String("not-valid".into())),
    ] {
        let mut m = Map::new();
        if let Some(v) = bad_val {
            m.insert(CODEX_FINGERPRINT_SEED_KEY.into(), v);
        }
        let created = ensure_seed_in_extra(&mut m).expect("must create fresh seed");
        assert!(validate_canonical_uuid(&created).is_some());
        assert_eq!(m[CODEX_FINGERPRINT_SEED_KEY], created);
    }
}

#[test]
fn test_effective_fingerprint_mode_auth_types_and_precedence() {
    // Apikey always Off even if extra or global_default specifies full
    let apikey_acc = mk_test_account(
        1,
        AccountAuthType::Apikey,
        json!({}),
        json!({ CODEX_FINGERPRINT_MODE_KEY: "full" }),
    );
    assert_eq!(
        effective_fingerprint_mode(&apikey_acc, "full"),
        CodexFingerprintMode::Off
    );

    // OAuth-like auth types respect account override -> global default -> Off
    for auth_type in [
        AccountAuthType::Oauth,
        AccountAuthType::CodexPat,
        AccountAuthType::SetupToken,
    ] {
        let acc_override = mk_test_account(
            2,
            auth_type,
            json!({}),
            json!({ CODEX_FINGERPRINT_MODE_KEY: "device" }),
        );
        assert_eq!(
            effective_fingerprint_mode(&acc_override, "full"),
            CodexFingerprintMode::Device
        );

        let acc_inherit = mk_test_account(3, auth_type, json!({}), json!({}));
        assert_eq!(
            effective_fingerprint_mode(&acc_inherit, "session"),
            CodexFingerprintMode::Session
        );
        assert_eq!(
            effective_fingerprint_mode(&acc_inherit, "unknown"),
            CodexFingerprintMode::Off
        );
    }
}

#[test]
fn test_extract_client_session_id_priority_and_trimming() {
    let mut h = HeaderMap::new();
    assert_eq!(extract_client_session_id(&h), None);

    h.insert("conversation_id", HeaderValue::from_static("  conv-1  "));
    assert_eq!(extract_client_session_id(&h).as_deref(), Some("conv-1"));

    h.insert("session_id", HeaderValue::from_static("   ")); // blank skipped
    assert_eq!(extract_client_session_id(&h).as_deref(), Some("conv-1"));

    h.insert("session_id", HeaderValue::from_static("sess-under"));
    assert_eq!(extract_client_session_id(&h).as_deref(), Some("sess-under"));

    h.insert("session-id", HeaderValue::from_static("sess-hyphen"));
    assert_eq!(extract_client_session_id(&h).as_deref(), Some("sess-hyphen"));
}

#[test]
fn test_resolve_fingerprint_ids_all_modes_fallback_and_isolation() {
    let seed_a = generate_fingerprint_seed();
    let seed_b = generate_fingerprint_seed();
    let empty_hdrs = HeaderMap::new();

    // 1. No seed and no chatgpt IDs -> None (skips convergence safely and emits warn!)
    let bare = mk_test_account(1, AccountAuthType::Oauth, json!({}), json!({}));
    tracing::subscriber::with_default(crate::test_support::EnabledTracingSubscriber, || {
        assert!(resolve_codex_fingerprint_ids(&bare, &empty_hdrs, "full").is_none());
    });

    // 2. Fallback seed from chatgpt_user_id / chatgpt_account_id is deterministic
    let fallback_acc = mk_test_account(
        2,
        AccountAuthType::Oauth,
        json!({ "chatgpt_user_id": "u_123", "chatgpt_account_id": "a_456" }),
        json!({ CODEX_FINGERPRINT_MODE_KEY: "device" }),
    );
    let f1 = resolve_codex_fingerprint_ids(&fallback_acc, &empty_hdrs, "off").unwrap();
    let f2 = resolve_codex_fingerprint_ids(&fallback_acc, &empty_hdrs, "off").unwrap();
    assert_eq!(f1.installation_id, f2.installation_id);
    assert_eq!(f1.mode, CodexFingerprintMode::Device);
    assert!(f1.session_id.is_none());
    assert!(f1.thread_id.is_none());
    assert!(f1.turn_id.is_none());
    assert!(f1.window_id.is_none());

    // 3. Valid custom codex_device_id overrides derived installation_id
    let custom_dev = mk_test_account(
        3,
        AccountAuthType::Oauth,
        json!({}),
        json!({
            CODEX_FINGERPRINT_MODE_KEY: "device",
            CODEX_FINGERPRINT_SEED_KEY: seed_a,
            CODEX_DEVICE_ID_KEY: "custom-dev_01.prod:9"
        }),
    );
    let cid = resolve_codex_fingerprint_ids(&custom_dev, &empty_hdrs, "off").unwrap();
    assert_eq!(cid.installation_id, "custom-dev_01.prod:9");

    // 4. Session mode: without client session header -> thread_id == session_id;
    //    with distinct client session headers -> thread_id varies per client session while session_id stays account-scoped
    let acc_sess = mk_test_account(
        4,
        AccountAuthType::Oauth,
        json!({}),
        json!({
            CODEX_FINGERPRINT_MODE_KEY: "session",
            CODEX_FINGERPRINT_SEED_KEY: seed_a,
        }),
    );
    let s_none = resolve_codex_fingerprint_ids(&acc_sess, &empty_hdrs, "off").unwrap();
    assert_eq!(s_none.thread_id, s_none.session_id);
    assert_eq!(
        s_none.window_id.as_deref(),
        Some(format!("{}:0", s_none.thread_id.as_deref().unwrap()).as_str())
    );
    assert!(s_none.turn_id.is_some());

    let mut h_c1 = HeaderMap::new();
    h_c1.insert("session-id", HeaderValue::from_static("client-1"));
    let mut h_c2 = HeaderMap::new();
    h_c2.insert("session-id", HeaderValue::from_static("client-2"));
    let s_c1 = resolve_codex_fingerprint_ids(&acc_sess, &h_c1, "off").unwrap();
    let s_c2 = resolve_codex_fingerprint_ids(&acc_sess, &h_c2, "off").unwrap();
    assert_eq!(s_c1.session_id, s_c2.session_id);
    assert_eq!(s_c1.installation_id, s_c2.installation_id);
    assert_ne!(s_c1.thread_id, s_c2.thread_id);
    assert_ne!(s_c1.thread_id, s_c1.session_id);

    // 5. Full mode: completely converges thread_id == session_id regardless of client header
    let acc_full = mk_test_account(
        5,
        AccountAuthType::Oauth,
        json!({}),
        json!({
            CODEX_FINGERPRINT_MODE_KEY: "full",
            CODEX_FINGERPRINT_SEED_KEY: seed_a,
        }),
    );
    let full_c1 = resolve_codex_fingerprint_ids(&acc_full, &h_c1, "off").unwrap();
    let full_c2 = resolve_codex_fingerprint_ids(&acc_full, &h_c2, "off").unwrap();
    assert_eq!(full_c1.session_id, full_c1.thread_id);
    assert_eq!(full_c1.thread_id, full_c2.thread_id);
    assert_eq!(full_c1.window_id, full_c2.window_id);

    // 6. Account isolation across distinct seeds
    let acc_other = mk_test_account(
        6,
        AccountAuthType::Oauth,
        json!({}),
        json!({
            CODEX_FINGERPRINT_MODE_KEY: "full",
            CODEX_FINGERPRINT_SEED_KEY: seed_b,
        }),
    );
    let other_ids = resolve_codex_fingerprint_ids(&acc_other, &h_c1, "off").unwrap();
    assert_ne!(full_c1.installation_id, other_ids.installation_id);
    assert_ne!(full_c1.session_id, other_ids.session_id);
}

#[test]
fn test_three_channel_http_ws_body_convergence_and_edge_cases() {
    let seed = generate_fingerprint_seed();
    let acc = mk_test_account(
        9,
        AccountAuthType::Oauth,
        json!({}),
        json!({
            CODEX_FINGERPRINT_MODE_KEY: "full",
            CODEX_FINGERPRINT_SEED_KEY: seed,
        }),
    );
    let mut inbound = HeaderMap::new();
    inbound.insert("session-id", HeaderValue::from_static("member-raw-session"));
    let ids = resolve_codex_fingerprint_ids(&acc, &inbound, "off").unwrap();

    // Channel 1: HTTP headers (including duplicate x-codex-turn-metadata & hyphen session-id)
    let mut http_hdrs = vec![
        ("session-id".into(), "member-raw-session".into()),
        ("conversation_id".into(), "member-raw-conv".into()),
        ("X-Codex-Turn-Metadata".into(), "not-json-at-all".into()),
        (
            "x-codex-turn-metadata".into(),
            r#"{"installation_id":"leak","request_kind":"user_turn","custom":"keep"}"#.into(),
        ),
    ];
    apply_fingerprint_headers(&mut http_hdrs, &ids);

    // Channel 2: WS headers (without hyphen session-id or conversation_id -> must NOT invent them: R2-232)
    let mut ws_hdrs = vec![(
        "x-codex-turn-metadata".into(),
        r#"{"installation_id":"leak","custom":"keep"}"#.into(),
    )];
    apply_fingerprint_headers(&mut ws_hdrs, &ids);

    // Channel 3: Request JSON body (`client_metadata` initially non-object to exercise overwrite)
    let mut body = json!({
        "model": "gpt-5.4",
        "prompt_cache_key": "member-sticky",
        "client_metadata": "corrupted-non-object"
    });
    apply_fingerprint_body(&mut body, &ids);

    let find_hdr = |list: &[(String, String)], key: &str| -> Option<String> {
        list.iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, v)| v.clone())
    };

    // Strict 3-channel equality
    let http_inst = find_hdr(&http_hdrs, "x-codex-installation-id").unwrap();
    let ws_inst = find_hdr(&ws_hdrs, "x-codex-installation-id").unwrap();
    let body_inst = body["client_metadata"]["x-codex-installation-id"]
        .as_str()
        .unwrap();
    assert_eq!(http_inst, ws_inst);
    assert_eq!(ws_inst, body_inst);

    let http_sid = find_hdr(&http_hdrs, "session_id").unwrap();
    let ws_sid = find_hdr(&ws_hdrs, "session_id").unwrap();
    let body_sid = body["client_metadata"]["session_id"].as_str().unwrap();
    assert_eq!(http_sid, ws_sid);
    assert_eq!(ws_sid, body_sid);
    assert_eq!(body["prompt_cache_key"], body_sid);

    let http_tid = find_hdr(&http_hdrs, "thread-id").unwrap();
    let ws_tid = find_hdr(&ws_hdrs, "thread-id").unwrap();
    let body_tid = body["client_metadata"]["thread_id"].as_str().unwrap();
    assert_eq!(http_tid, ws_tid);
    assert_eq!(ws_tid, body_tid);
    assert_eq!(find_hdr(&http_hdrs, "x-client-request-id").unwrap(), http_tid);

    let http_win = find_hdr(&http_hdrs, "x-codex-window-id").unwrap();
    let ws_win = find_hdr(&ws_hdrs, "x-codex-window-id").unwrap();
    let body_win = body["client_metadata"]["x-codex-window-id"]
        .as_str()
        .unwrap();
    assert_eq!(http_win, ws_win);
    assert_eq!(ws_win, body_win);

    // R2-232: HTTP had session-id & conversation_id -> converged; WS did not -> absent
    assert_eq!(find_hdr(&http_hdrs, "session-id").as_deref(), Some(http_sid.as_str()));
    assert_eq!(find_hdr(&http_hdrs, "conversation_id").as_deref(), Some(http_sid.as_str()));
    assert!(find_hdr(&ws_hdrs, "session-id").is_none());
    assert!(find_hdr(&ws_hdrs, "conversation_id").is_none());

    // R2-232: Duplicate x-codex-turn-metadata deduplicated to exactly 1 header
    let tm_count = http_hdrs
        .iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case("x-codex-turn-metadata"))
        .count();
    assert_eq!(tm_count, 1);
    let tm_json: Value =
        serde_json::from_str(&find_hdr(&http_hdrs, "x-codex-turn-metadata").unwrap()).unwrap();
    assert_eq!(tm_json["installation_id"], ids.installation_id);
    assert_eq!(tm_json["session_id"], ids.session_id.as_deref().unwrap());
    assert_eq!(tm_json["thread_id"], ids.thread_id.as_deref().unwrap());
    assert_eq!(tm_json["turn_id"], ids.turn_id.as_deref().unwrap());
    assert_eq!(tm_json["window_id"], ids.window_id.as_deref().unwrap());
    assert_eq!(tm_json["turn_started_at_unix_ms"], ids.turn_started_at_unix_ms);
    assert_eq!(tm_json["request_kind"], "user_turn");
    assert!(tm_json.get("custom").is_none(), "non-allowlisted key must be stripped in Full mode");

    // Non-object root value in apply_fingerprint_body is a safe no-op
    let mut non_obj = json!([1, 2, 3]);
    apply_fingerprint_body(&mut non_obj, &ids);
    assert_eq!(non_obj, json!([1, 2, 3]));
}

#[test]
fn test_device_mode_does_not_overwrite_session_or_prompt_cache_key() {
    let seed = generate_fingerprint_seed();
    let acc = mk_test_account(
        10,
        AccountAuthType::Oauth,
        json!({}),
        json!({
            CODEX_FINGERPRINT_MODE_KEY: "device",
            CODEX_FINGERPRINT_SEED_KEY: seed,
        }),
    );
    let ids = resolve_codex_fingerprint_ids(&acc, &HeaderMap::new(), "off").unwrap();

    let mut hdrs = vec![
        ("session_id".into(), "keep-sess".into()),
        ("x-codex-turn-metadata".into(), "corrupt-json".into()),
    ];
    apply_fingerprint_headers(&mut hdrs, &ids);
    assert!(hdrs.iter().any(|(k, v)| k == "session_id" && v == "keep-sess"));
    assert!(!hdrs.iter().any(|(k, _)| k == "x-codex-window-id"));
    let tm_val: Value = serde_json::from_str(
        &hdrs
            .iter()
            .find(|(k, _)| k == "x-codex-turn-metadata")
            .unwrap()
            .1,
    )
    .unwrap();
    assert_eq!(tm_val["installation_id"], ids.installation_id);
    assert!(tm_val.get("session_id").is_none());

    let mut body = json!({
        "prompt_cache_key": "keep-cache-key",
        "client_metadata": {
            "x-codex-turn-metadata": "{}"
        }
    });
    apply_fingerprint_body(&mut body, &ids);
    assert_eq!(body["prompt_cache_key"], "keep-cache-key");
    assert_eq!(
        body["client_metadata"]["x-codex-installation-id"],
        ids.installation_id
    );
    assert!(body["client_metadata"].get("session_id").is_none());
}

#[test]
fn test_session_mode_with_absent_optional_ids_handles_none_branches_safely() {
    let sparse = CodexFingerprintIds {
        account_id: 99,
        mode: CodexFingerprintMode::Session,
        installation_id: "inst-only".into(),
        session_id: None,
        thread_id: None,
        turn_id: None,
        window_id: None,
        turn_started_at_unix_ms: 1_700_000_000_000,
    };

    let mut hdrs = vec![("x-codex-turn-metadata".into(), "{}".into())];
    apply_fingerprint_headers(&mut hdrs, &sparse);
    assert!(hdrs.iter().any(|(k, v)| k == "x-codex-installation-id" && v == "inst-only"));
    assert!(!hdrs.iter().any(|(k, _)| k == "session_id"));

    let mut body = json!({ "model": "gpt-5.4", "request_country": "US" });
    apply_fingerprint_body(&mut body, &sparse);
    assert_eq!(body["client_metadata"]["x-codex-installation-id"], "inst-only");
    assert!(body.get("prompt_cache_key").is_none());
    assert!(body.get("request_country").is_none());
    assert!(body["client_metadata"].get("x-codex-turn-metadata").is_none());
}

#[test]
fn test_request_country_stripped_in_session_and_full_but_kept_in_device() {
    let seed = generate_fingerprint_seed();
    let hdrs = HeaderMap::new();

    for mode in ["session", "full"] {
        let acc = mk_test_account(
            30,
            AccountAuthType::Oauth,
            json!({}),
            json!({
                CODEX_FINGERPRINT_MODE_KEY: mode,
                CODEX_FINGERPRINT_SEED_KEY: seed,
            }),
        );
        let ids = resolve_codex_fingerprint_ids(&acc, &hdrs, "off").unwrap();
        let mut body = json!({
            "model": "gpt-5.4",
            "request_country": "JP"
        });
        apply_fingerprint_body(&mut body, &ids);
        assert!(
            body.get("request_country").is_none(),
            "request_country must be stripped in {mode} mode"
        );
    }

    let dev_acc = mk_test_account(
        31,
        AccountAuthType::Oauth,
        json!({}),
        json!({
            CODEX_FINGERPRINT_MODE_KEY: "device",
            CODEX_FINGERPRINT_SEED_KEY: seed,
        }),
    );
    let dev_ids = resolve_codex_fingerprint_ids(&dev_acc, &hdrs, "off").unwrap();
    let mut dev_body = json!({
        "model": "gpt-5.4",
        "request_country": "JP"
    });
    apply_fingerprint_body(&mut dev_body, &dev_ids);
    assert_eq!(
        dev_body.get("request_country").and_then(Value::as_str),
        Some("JP"),
        "request_country must be retained in device mode"
    );
}
