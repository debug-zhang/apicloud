use super::*;
use chrono::TimeDelta;
use http::{HeaderMap, HeaderValue, header};
use serde_json::json;

#[test]
fn test_clamp_positive_retry_after_bounds_and_non_finite() {
    assert_eq!(clamp_positive_retry_after(f64::NAN), None);
    assert_eq!(clamp_positive_retry_after(f64::INFINITY), None);
    assert_eq!(clamp_positive_retry_after(f64::NEG_INFINITY), None);
    assert_eq!(clamp_positive_retry_after(-10.5), None);
    assert_eq!(clamp_positive_retry_after(0.0), None);
    assert_eq!(clamp_positive_retry_after(0.0001), Some(1));
    assert_eq!(clamp_positive_retry_after(1.2), Some(2));
    assert_eq!(clamp_positive_retry_after(60.0), Some(60));
    assert_eq!(clamp_positive_retry_after(MAX_RETRY_AFTER_SECS as f64), Some(MAX_RETRY_AFTER_SECS));
    assert_eq!(clamp_positive_retry_after(1e12), Some(MAX_RETRY_AFTER_SECS));
}

#[test]
fn test_parse_retry_after_header_seconds_rfc2822_and_imf_fixdate() {
    assert_eq!(parse_retry_after_header_value(""), None);
    assert_eq!(parse_retry_after_header_value("   "), None);
    assert_eq!(parse_retry_after_header_value("0"), None);
    assert_eq!(parse_retry_after_header_value("-5.5"), None);
    assert_eq!(parse_retry_after_header_value("42"), Some(42));
    assert_eq!(parse_retry_after_header_value(" 12.1 "), Some(13));
    assert_eq!(parse_retry_after_header_value("999999999"), Some(MAX_RETRY_AFTER_SECS));
    assert_eq!(parse_retry_after_header_value("not-a-date"), None);

    // RFC 2822 future timestamp
    let future_rfc2822 = (Utc::now() + TimeDelta::seconds(120)).to_rfc2822();
    let parsed_future = parse_retry_after_header_value(&future_rfc2822).unwrap();
    assert!((110..=125).contains(&parsed_future), "got {parsed_future}");

    // RFC 2822 far-future timestamp capped at MAX_RETRY_AFTER_SECS
    let far_future = (Utc::now() + TimeDelta::days(10)).to_rfc2822();
    assert_eq!(parse_retry_after_header_value(&far_future), Some(MAX_RETRY_AFTER_SECS));

    // RFC 2822 past timestamp -> None
    let past_rfc2822 = (Utc::now() - TimeDelta::seconds(30)).to_rfc2822();
    assert_eq!(parse_retry_after_header_value(&past_rfc2822), None);

    // Standard RFC 9110 IMF-fixdate ("Wed, 21 Oct 2015 07:28:00 GMT") parsed via RFC 2822
    let std_gmt = (Utc::now() + TimeDelta::seconds(180))
        .format("%a, %d %b %Y %H:%M:%S GMT")
        .to_string();
    let parsed_std = parse_retry_after_header_value(&std_gmt).unwrap();
    assert!((170..=185).contains(&parsed_std), "got {parsed_std}");

    // Fallback NaiveDateTime ("%a, %d %b %Y %H:%M:%S GMT") branch:
    // RFC 2822 strictly requires 2-digit seconds, while chrono `%S` also accepts 1-digit seconds.
    let base_future = Utc::now() + TimeDelta::seconds(200);
    let secs_to_5 = (65 - base_future.format("%S").to_string().parse::<i64>().unwrap()) % 60;
    let future_dt = base_future + TimeDelta::seconds(secs_to_5);
    let imf_future = format!("{}5 GMT", future_dt.format("%a, %d %b %Y %H:%M:"));
    assert!(DateTime::parse_from_rfc2822(&imf_future).is_err());
    let parsed_imf = parse_retry_after_header_value(&imf_future).unwrap();
    assert!((180..=270).contains(&parsed_imf), "got {parsed_imf}");

    // Past fallback NaiveDateTime -> None
    let base_past = Utc::now() - TimeDelta::seconds(200);
    let past_secs_to_5 = (65 - base_past.format("%S").to_string().parse::<i64>().unwrap()) % 60;
    let past_dt = base_past - TimeDelta::seconds(60 - past_secs_to_5);
    let imf_past = format!("{}5 GMT", past_dt.format("%a, %d %b %Y %H:%M:"));
    assert!(DateTime::parse_from_rfc2822(&imf_past).is_err());
    assert_eq!(parse_retry_after_header_value(&imf_past), None);
}

#[test]
fn test_parse_json_seconds_and_ms_all_value_types() {
    assert_eq!(parse_json_seconds_value(&json!(0)), None);
    assert_eq!(parse_json_seconds_value(&json!(15)), Some(15));
    assert_eq!(parse_json_seconds_value(&json!(u64::MAX)), Some(MAX_RETRY_AFTER_SECS));
    assert_eq!(parse_json_seconds_value(&json!(1.2)), Some(2));
    assert_eq!(parse_json_seconds_value(&json!(-5.0)), None);
    assert_eq!(parse_json_seconds_value(&json!("33")), Some(33));
    assert_eq!(parse_json_seconds_value(&json!("bad")), None);
    assert_eq!(parse_json_seconds_value(&json!(true)), None);
    assert_eq!(parse_json_seconds_value(&json!(null)), None);

    assert_eq!(parse_json_ms_value(&json!(0)), None);
    assert_eq!(parse_json_ms_value(&json!(1)), Some(1));
    assert_eq!(parse_json_ms_value(&json!(2500)), Some(3));
    assert_eq!(parse_json_ms_value(&json!(u64::MAX)), Some(MAX_RETRY_AFTER_SECS));
    assert_eq!(parse_json_ms_value(&json!(1500.2)), Some(2));
    assert_eq!(parse_json_ms_value(&json!(-100.0)), None);
    assert_eq!(parse_json_ms_value(&json!("3200")), Some(4));
    assert_eq!(parse_json_ms_value(&json!("0")), None);
    assert_eq!(parse_json_ms_value(&json!("nope")), None);
    assert_eq!(parse_json_ms_value(&json!(false)), None);
}

#[test]
fn test_extract_retry_after_precedence_headers_and_json_variants() {
    // 1. Retry-After header takes priority over retry-after-ms and body
    let mut hdrs = HeaderMap::new();
    hdrs.insert(header::RETRY_AFTER, HeaderValue::from_static("19"));
    hdrs.insert("retry-after-ms", HeaderValue::from_static("50000"));
    assert_eq!(
        extract_retry_after_seconds(Some(&hdrs), r#"{"error":{"retry_after":99}}"#),
        Some(19)
    );

    // 2. retry-after-ms header when Retry-After absent or invalid/0
    let mut ms_hdrs = HeaderMap::new();
    ms_hdrs.insert(header::RETRY_AFTER, HeaderValue::from_static("0"));
    ms_hdrs.insert("retry-after-ms", HeaderValue::from_static("2400"));
    assert_eq!(extract_retry_after_seconds(Some(&ms_hdrs), ""), Some(3));

    // 3. Body fallback when headers is None
    assert_eq!(
        extract_retry_after_seconds(None, r#"{"response":{"error":{"resets_in_seconds":"45"}}}"#),
        Some(45)
    );
    assert_eq!(
        extract_retry_after_seconds(None, r#"{"error":{"headers":{"retry-after-ms":"1500"}}}"#),
        Some(2)
    );
    assert_eq!(
        extract_retry_after_seconds(None, r#"{"error":{"headers":{"retry-after":"27"}}}"#),
        Some(27)
    );

    // 4. resets_at future vs past vs capped
    let future_ts = Utc::now().timestamp() + 90;
    let body_future = json!({"resets_at": future_ts}).to_string();
    let delta = extract_retry_after_seconds(None, &body_future).unwrap();
    assert!((85..=95).contains(&delta), "got {delta}");

    let past_ts = Utc::now().timestamp() - 90;
    assert_eq!(
        extract_retry_after_seconds(None, &json!({"resets_at": past_ts}).to_string()),
        None
    );

    let far_ts = Utc::now().timestamp() + 500_000;
    assert_eq!(
        extract_retry_after_seconds(None, &json!({"resets_at": far_ts}).to_string()),
        Some(MAX_RETRY_AFTER_SECS)
    );

    // 5. Non-JSON body returns None
    assert_eq!(extract_retry_after_seconds(None, "plain error text"), None);
}

#[test]
fn test_classify_upstream_error_full_status_code_matrix() {
    let empty = HeaderMap::new();

    // --- Rule 0: Cloudflare / WAF HTML 403 (R2-250 priority before account/IP text rules) ---
    for (ct, body) in [
        (Some("text/html; charset=utf-8"), "plain body account_deactivated"),
        (None, "<!DOCTYPE html><html>your ip is not authorized</html>"),
        (None, "<html><body>Attention Required</body></html>"),
        (None, "Just a moment... checking browser"),
        (None, "Access denied cf-ray: 1234567890-SJC"),
        (None, "error code: 1010"),
        (None, r#"{"error":{"code":"browser_signature_banned"}}"#),
        (None, "Request blocked by Cloudflare security policy"),
    ] {
        let mut h = HeaderMap::new();
        if let Some(v) = ct {
            h.insert(header::CONTENT_TYPE, HeaderValue::from_str(v).unwrap());
        }
        assert_eq!(
            classify_upstream_error(403, &h, body),
            UpstreamErrorAction::CloudflareHtml403 { cooldown_secs: 60 },
            "HTML 403 must always map to CloudflareHtml403: ct={ct:?}, body={body}"
        );
    }

    // --- Rule 1: InvalidEncryptedContent (400 structured only, R2-039) ---
    assert_eq!(
        classify_upstream_error(
            400,
            &empty,
            r#"{"error":{"code":"invalid_encrypted_content","message":"bad"}}"#
        ),
        UpstreamErrorAction::InvalidEncryptedContent
    );
    assert_eq!(
        classify_upstream_error(
            400,
            &empty,
            r#"{"response":{"error":{"type":"invalid_encrypted_content","message":"bad"}}}"#
        ),
        UpstreamErrorAction::InvalidEncryptedContent
    );
    assert_eq!(
        classify_upstream_error(
            400,
            &empty,
            r#"{"error":{"message":"The encrypted content could not be verified for this account"}}"#
        ),
        UpstreamErrorAction::InvalidEncryptedContent
    );
    // Unstructured 400 plain text echoing message must NOT trigger InvalidEncryptedContent
    assert_eq!(
        classify_upstream_error(400, &empty, "encrypted content could not be verified"),
        UpstreamErrorAction::ClientOrPolicyError
    );

    // --- Rule 2: AccountDeactivated (401/403) ---
    for (status, body) in [
        (401, r#"{"error":{"code":"account_deactivated","message":"x"}}"#),
        (403, r#"{"error":{"message":"This account has been deactivated"}}"#),
        (401, r#"{"error":{"message":"Account is deactivated"}}"#),
        (403, r#"{"error":{"message":"Your account has been suspended"}}"#),
        (403, r#"{"error":{"message":"Organization has been deactivated"}}"#),
        (401, "account_deactivated"),
        (403, r#"{"error":{"code":"deactivated_workspace","message":"ws gone"}}"#),
        (403, r#"{"error":{"code":"workspace_deactivated","message":"ws gone"}}"#),
        (401, r#"{"error":{"code":"account_suspended","message":"suspended"}}"#),
        (403, r#"{"error":{"code":"organization_suspended","message":"org suspended"}}"#),
        (403, r#"{"error":{"code":"org_deactivated","message":"org off"}}"#),
        (403, r#"{"error":{"message":"Error: deactivated_workspace detected"}}"#),
    ] {
        assert!(
            matches!(
                classify_upstream_error(status, &empty, body),
                UpstreamErrorAction::AccountDeactivated { .. }
            ),
            "expected AccountDeactivated for status={status}, body={body}"
        );
    }

    // --- Rule 3: IpNotAuthorized (401/403) ---
    for (status, body) in [
        (403, r#"{"error":{"code":"unsupported_country_region_territory","message":"geo"}}"#),
        (401, r#"{"error":{"message":"Your IP is not authorized"}}"#),
        (403, r#"{"error":{"message":"unsupported_country error"}}"#),
        (403, r#"{"error":{"message":"Country, region, or territory not supported"}}"#),
        (403, r#"{"error":{"message":"Access denied from your IP"}}"#),
    ] {
        assert!(
            matches!(
                classify_upstream_error(status, &empty, body),
                UpstreamErrorAction::IpNotAuthorized { cooldown_secs: 600, .. }
            ),
            "expected IpNotAuthorized for status={status}, body={body}"
        );
    }

    // --- Rule 4: OAuthTokenInvalid (401) ---
    assert!(matches!(
        classify_upstream_error(401, &empty, r#"{"error":{"message":"Invalid token"}}"#),
        UpstreamErrorAction::OAuthTokenInvalid { missing_scope: false, .. }
    ));
    assert!(matches!(
        classify_upstream_error(401, &empty, r#"{"error":{"message":"Missing scope: model.request"}}"#),
        UpstreamErrorAction::OAuthTokenInvalid { missing_scope: true, .. }
    ));
    assert!(matches!(
        classify_upstream_error(401, &empty, r#"{"error":{"message":"Insufficient permissions"}}"#),
        UpstreamErrorAction::OAuthTokenInvalid { missing_scope: true, .. }
    ));

    // --- Rule 5: UsageLimitOrQuota (429, or 403/5xx structured, or 5xx msg; NEVER 400: F-048/R2-250) ---
    let mut h429 = HeaderMap::new();
    h429.insert(header::RETRY_AFTER, HeaderValue::from_static("77"));
    assert_eq!(
        classify_upstream_error(429, &h429, r#"{"error":{"code":"rate_limit_exceeded"}}"#),
        UpstreamErrorAction::UsageLimitOrQuota { retry_after_secs: Some(77) }
    );
    assert_eq!(
        classify_upstream_error(403, &empty, r#"{"error":{"code":"usage_limit_reached"}}"#),
        UpstreamErrorAction::UsageLimitOrQuota { retry_after_secs: None }
    );
    assert_eq!(
        classify_upstream_error(500, &empty, r#"{"error":{"type":"insufficient_quota"}}"#),
        UpstreamErrorAction::UsageLimitOrQuota { retry_after_secs: None }
    );
    assert_eq!(
        classify_upstream_error(502, &empty, r#"{"error":{"type":"rate_limit_error"}}"#),
        UpstreamErrorAction::UsageLimitOrQuota { retry_after_secs: None }
    );
    assert_eq!(
        classify_upstream_error(503, &empty, "plain text insufficient_quota happened"),
        UpstreamErrorAction::UsageLimitOrQuota { retry_after_secs: None }
    );
    // F-048 & R2-250 regression: HTTP 400 with quota code or text must NOT trigger UsageLimitOrQuota!
    assert_eq!(
        classify_upstream_error(
            400,
            &empty,
            r#"{"error":{"code":"insufficient_quota","message":"usage_limit_reached"}}"#
        ),
        UpstreamErrorAction::ClientOrPolicyError
    );

    // --- Rule 6: Remaining non-HTML JSON 403 -> ForbiddenAccount (R2-250) ---
    assert!(matches!(
        classify_upstream_error(
            403,
            &empty,
            r#"{"error":{"code":"model_not_allowed","message":"Organization lacks access"}}"#
        ),
        UpstreamErrorAction::ForbiddenAccount { cooldown_secs: 300, .. }
    ));

    // --- Rule 7a: CapacityShed (non-400 structured capacity codes -> no account cooldown / no EWMA) ---
    for body in [
        r#"{"error":{"code":"server_is_overloaded","retry_after":12}}"#,
        r#"{"error":{"code":"model_at_capacity","retry_after":12}}"#,
        r#"{"error":{"code":"slow_down","retry_after":12}}"#,
        r#"{"error":{"code":"policy_capacity_unavailable","retry_after":12}}"#,
        r#"{"error":{"type":"overloaded_error","retry_after":12}}"#,
    ] {
        assert_eq!(
            classify_upstream_error(503, &empty, body),
            UpstreamErrorAction::CapacityShed { retry_after_secs: Some(12) },
            "body={body}"
        );
        assert_eq!(
            classify_upstream_error(408, &empty, body),
            UpstreamErrorAction::CapacityShed { retry_after_secs: Some(12) },
            "body={body}"
        );
        // HTTP 400 echoing even structured capacity code must NOT trigger CapacityShed
        assert_eq!(
            classify_upstream_error(400, &empty, body),
            UpstreamErrorAction::ClientOrPolicyError,
            "400 must stay ClientOrPolicyError for body={body}"
        );
    }

    // --- Rule 7b: ServerOverloaded (500/502/503/504 + Cloudflare 520..=530 + engine/server_error codes, R2-039) ---
    for status in [500u16, 502, 503, 504, 520, 521, 522, 523, 524, 525, 526, 527, 528, 529, 530] {
        assert_eq!(
            classify_upstream_error(status, &empty, "upstream transient error"),
            UpstreamErrorAction::ServerOverloaded { retry_after_secs: None },
            "status {status} must classify as ServerOverloaded"
        );
    }
    for body in [
        r#"{"error":{"code":"engine_overloaded_error","retry_after":12}}"#,
        r#"{"error":{"type":"server_error","retry_after":12}}"#,
    ] {
        assert_eq!(
            classify_upstream_error(408, &empty, body),
            UpstreamErrorAction::ServerOverloaded { retry_after_secs: Some(12) }
        );
    }
    // R2-039 regression: 400 echoing overload words in message must NOT penalize account
    for word in [
        "server_is_overloaded",
        "model_at_capacity",
        "slow_down",
        "policy_capacity_unavailable",
    ] {
        let body = format!(
            r#"{{"error":{{"type":"invalid_request_error","message":"Unknown param: '{word}'"}}}}"#
        );
        assert_eq!(
            classify_upstream_error(400, &empty, &body),
            UpstreamErrorAction::ClientOrPolicyError
        );
    }

    // --- Rule 8: ClientOrPolicyError across remaining 4xx codes ---
    for status in [400u16, 402, 404, 408, 413, 422] {
        assert_eq!(
            classify_upstream_error(
                status,
                &empty,
                r#"{"error":{"type":"invalid_request_error","code":"context_length_exceeded","message":"too long"}}"#
            ),
            UpstreamErrorAction::ClientOrPolicyError,
            "status {status} should map to ClientOrPolicyError"
        );
    }
}

#[test]
fn test_multibyte_utf8_snippet_truncation_is_char_safe() {
    let empty = HeaderMap::new();
    // 250 multi-byte Chinese & emoji characters (3-4 bytes each)
    let mut body = String::from(r#"{"error":{"message":"访问被拒绝🚫"#);
    for _ in 0..250 {
        body.push_str("中🔥");
    }
    body.push_str(r#""}}"#);

    let act = classify_upstream_error(403, &empty, &body);
    match act {
        UpstreamErrorAction::ForbiddenAccount { snippet, .. } => {
            assert_eq!(snippet.chars().count(), 200);
            assert!(snippet.is_char_boundary(snippet.len()));
        }
        other => panic!("expected ForbiddenAccount, got {other:?}"),
    }
}

#[test]
fn test_p1_5_429_capacity_shed_precedence_and_json_403_cf_ray_hardening() {
    let empty = HeaderMap::new();
    let mut json_hdrs = HeaderMap::new();
    json_hdrs.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );

    // 1. HTTP 429 with structured capacity-shed code/type MUST classify as CapacityShed (NOT UsageLimitOrQuota)
    for body in [
        r#"{"error":{"code":"slow_down","message":"please slow down","retry_after":15}}"#,
        r#"{"error":{"code":"server_is_overloaded","retry_after":20}}"#,
        r#"{"error":{"code":"model_at_capacity","retry_after":10}}"#,
        r#"{"error":{"code":"policy_capacity_unavailable","retry_after":12}}"#,
        r#"{"error":{"type":"overloaded_error","message":"overloaded","retry_after":8}}"#,
    ] {
        assert!(
            matches!(
                classify_upstream_error(429, &json_hdrs, body),
                UpstreamErrorAction::CapacityShed { retry_after_secs: Some(_) }
            ),
            "429 capacity shed must NOT fall into UsageLimitOrQuota: {body}"
        );
    }
    // Ordinary HTTP 429 quota/rate-limit still maps to UsageLimitOrQuota
    assert_eq!(
        classify_upstream_error(
            429,
            &json_hdrs,
            r#"{"error":{"code":"rate_limit_exceeded","retry_after":45}}"#
        ),
        UpstreamErrorAction::UsageLimitOrQuota {
            retry_after_secs: Some(45)
        }
    );

    // 2. JSON 403 `account_deactivated` mentioning diagnostic "cf-ray" MUST NOT bypass permanent deactivation
    let deactivated_with_cfray = r#"{"error":{"code":"account_deactivated","message":"Account deactivated (cf-ray: 8a1b2c3d4e-SJC)"}}"#;
    for hdrs in [&json_hdrs, &empty] {
        assert!(
            matches!(
                classify_upstream_error(403, hdrs, deactivated_with_cfray),
                UpstreamErrorAction::AccountDeactivated { .. }
            ),
            "JSON 403 account_deactivated with cf-ray text must remain AccountDeactivated"
        );
    }

    // JSON 403 with non-deactivation code + cf-ray text maps to ForbiddenAccount (not CloudflareHtml403)
    assert!(matches!(
        classify_upstream_error(
            403,
            &json_hdrs,
            r#"{"error":{"code":"org_permission_denied","message":"denied, cf-ray: 112233-SIN"}}"#
        ),
        UpstreamErrorAction::ForbiddenAccount { cooldown_secs: 300, .. }
    ));

    // 3. JSON 403 explicitly citing CF error code 1010 or browser_signature_banned stays exempt as CloudflareHtml403
    for body in [
        r#"{"error":{"code":"browser_signature_banned","message":"blocked"}}"#,
        r#"{"error":{"message":"Access denied: error code: 1010"}}"#,
    ] {
        assert_eq!(
            classify_upstream_error(403, &json_hdrs, body),
            UpstreamErrorAction::CloudflareHtml403 { cooldown_secs: 60 },
            "explicit WAF exemption must hold on JSON 403: {body}"
        );
    }

    // 4. Malformed JSON with application/json header containing HTML/cf-ray falls back to CloudflareHtml403
    assert_eq!(
        classify_upstream_error(
            403,
            &json_hdrs,
            "<!DOCTYPE html><html>Just a moment cf-ray: 998877-NRT</html>"
        ),
        UpstreamErrorAction::CloudflareHtml403 { cooldown_secs: 60 }
    );
}
