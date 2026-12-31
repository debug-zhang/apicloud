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

    // --- Rule 2: AccountDeactivated (401/403 structured error.code / error.type ONLY; all 24 codes) ---
    let all_24_codes = [
        "account_deactivated",
        "deactivated_account",
        "account_disabled",
        "disabled_account",
        "account_suspended",
        "suspended_account",
        "workspace_deactivated",
        "deactivated_workspace",
        "workspace_disabled",
        "disabled_workspace",
        "workspace_suspended",
        "suspended_workspace",
        "organization_deactivated",
        "deactivated_organization",
        "organization_disabled",
        "disabled_organization",
        "organization_suspended",
        "suspended_organization",
        "org_deactivated",
        "deactivated_org",
        "org_disabled",
        "disabled_org",
        "org_suspended",
        "suspended_org",
    ];
    assert_eq!(all_24_codes.len(), 24);
    for code in all_24_codes {
        let upper = code.to_ascii_uppercase();
        for status in [401u16, 403u16] {
            for body in [
                format!(r#"{{"error":{{"code":"{code}","message":"x"}}}}"#),
                format!(r#"{{"error":{{"type":"{upper}","message":"x"}}}}"#),
            ] {
                assert!(
                    matches!(
                        classify_upstream_error(status, &empty, &body),
                        UpstreamErrorAction::AccountDeactivated { .. }
                    ),
                    "expected AccountDeactivated for status={status}, code={code}, body={body}"
                );
            }
        }
    }
    // Regression: free-text error.message echoing user prompt containing `account_deactivated`
    // MUST NEVER trigger AccountDeactivated!
    for msg in [
        "User prompt echoed: account_deactivated",
        "This account has been deactivated",
        "Error: deactivated_workspace detected",
        "Organization has been deactivated",
    ] {
        let body = format!(r#"{{"error":{{"code":"permission_denied","message":"{msg}"}}}}"#);
        assert!(
            matches!(
                classify_upstream_error(403, &empty, &body),
                UpstreamErrorAction::ForbiddenAccount { cooldown_secs: 300, .. }
            ),
            "403 free-text err_msg must NOT trigger AccountDeactivated: {msg}"
        );
        assert!(
            matches!(
                classify_upstream_error(401, &empty, &body),
                UpstreamErrorAction::OAuthTokenInvalid { .. }
            ),
            "401 free-text err_msg must NOT trigger AccountDeactivated: {msg}"
        );
    }
    assert!(matches!(
        classify_upstream_error(401, &empty, "account_deactivated"),
        UpstreamErrorAction::OAuthTokenInvalid { .. }
    ));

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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BodyPatternKind {
    InvalidEncryptedContent,
    AccountBoundHistoryPrefix,
    AccountDeactivatedWithCfRay,
    IpNotAuthorized,
    CfHtmlWithDeactivatedAndIp,
    CfJsonExplicitWaf,
    CapacitySlowDown,
    CapacityServerOverloaded,
    CapacityModelAtCapacity,
    CapacityPolicyUnavailable,
    QuotaRateLimitExceeded,
    QuotaInsufficientQuota,
    Json403ContentPolicy,
    EngineOverloaded,
    ClientPolicyEchoingCapacityWord,
    PlainTextGeneric,
}

impl BodyPatternKind {
    fn is_capacity_shed(self) -> bool {
        matches!(
            self,
            Self::CapacitySlowDown
                | Self::CapacityServerOverloaded
                | Self::CapacityModelAtCapacity
                | Self::CapacityPolicyUnavailable
        )
    }

    fn is_structured_quota(self) -> bool {
        matches!(
            self,
            Self::QuotaRateLimitExceeded | Self::QuotaInsufficientQuota
        )
    }
}

#[test]
fn test_classify_upstream_error_640_cartesian_priority_matrix_and_7_invariants() {
    let statuses: [u16; 10] = [400, 401, 403, 404, 408, 422, 429, 500, 503, 524];
    let content_types: [Option<(&str, &str)>; 4] = [
        None,
        Some(("application/json; charset=utf-8", "APPLICATION/JSON; CHARSET=UTF-8")),
        Some(("text/html; charset=utf-8", "TEXT/HTML; CHARSET=UTF-8")),
        Some(("text/plain; charset=utf-8", "TEXT/PLAIN; CHARSET=UTF-8")),
    ];
    // (kind, canonical_body, mixed_case_body) — JSON keys stay lowercase while code/type/message/HTML vary in case.
    let body_patterns: [(BodyPatternKind, &str, &str); 16] = [
        (
            BodyPatternKind::InvalidEncryptedContent,
            r#"{"error":{"code":"invalid_encrypted_content","message":"cannot verify"}}"#,
            r#"{"error":{"code":"Invalid_Encrypted_Content","message":"CANNOT VERIFY"}}"#,
        ),
        (
            BodyPatternKind::AccountBoundHistoryPrefix,
            r#"{"error":{"code":"invalid_request_error","message":"This request contains account-bound history or file references from another account."}}"#,
            r#"{"error":{"code":"INVALID_REQUEST_ERROR","message":"THIS REQUEST CONTAINS ACCOUNT-BOUND HISTORY OR FILE REFERENCES FROM ANOTHER ACCOUNT."}}"#,
        ),
        (
            BodyPatternKind::AccountDeactivatedWithCfRay,
            r#"{"error":{"code":"account_deactivated","message":"Account deactivated (cf-ray: 8a1b2c3d-SJC)"}}"#,
            r#"{"error":{"code":"ACCOUNT_DEACTIVATED","message":"ACCOUNT DEACTIVATED (CF-RAY: 8A1B2C3D-SJC)"}}"#,
        ),
        (
            BodyPatternKind::IpNotAuthorized,
            r#"{"error":{"code":"unsupported_country_region_territory","message":"Your IP is not authorized"}}"#,
            r#"{"error":{"code":"UNSUPPORTED_COUNTRY_REGION_TERRITORY","message":"YOUR IP IS NOT AUTHORIZED"}}"#,
        ),
        (
            BodyPatternKind::CfHtmlWithDeactivatedAndIp,
            "<!DOCTYPE html><html><body>Just a moment... account_deactivated, your IP is not authorized (cf-ray: 1122-NRT)</body></html>",
            "<!doctype HTML><HTML><BODY>JUST A MOMENT... ACCOUNT_DEACTIVATED, YOUR IP IS NOT AUTHORIZED (CF-RAY: 1122-NRT)</BODY></HTML>",
        ),
        (
            BodyPatternKind::CfJsonExplicitWaf,
            r#"{"error":{"code":"browser_signature_banned","message":"error code: 1010"}}"#,
            r#"{"error":{"code":"BROWSER_SIGNATURE_BANNED","message":"ERROR CODE: 1010"}}"#,
        ),
        (
            BodyPatternKind::CapacitySlowDown,
            r#"{"error":{"code":"slow_down","message":"please slow down","retry_after":15}}"#,
            r#"{"error":{"code":"SlOw_DoWn","message":"PLEASE SLOW DOWN","retry_after":15}}"#,
        ),
        (
            BodyPatternKind::CapacityServerOverloaded,
            r#"{"error":{"code":"server_is_overloaded","type":"overloaded_error","message":"busy","retry_after":20}}"#,
            r#"{"error":{"code":"SERVER_IS_OVERLOADED","type":"OVERLOADED_ERROR","message":"BUSY","retry_after":20}}"#,
        ),
        (
            BodyPatternKind::CapacityModelAtCapacity,
            r#"{"error":{"code":"model_at_capacity","message":"at capacity","retry_after":10}}"#,
            r#"{"error":{"code":"Model_At_Capacity","message":"AT CAPACITY","retry_after":10}}"#,
        ),
        (
            BodyPatternKind::CapacityPolicyUnavailable,
            r#"{"error":{"code":"policy_capacity_unavailable","message":"unavailable","retry_after":12}}"#,
            r#"{"error":{"code":"POLICY_CAPACITY_UNAVAILABLE","message":"UNAVAILABLE","retry_after":12}}"#,
        ),
        (
            BodyPatternKind::QuotaRateLimitExceeded,
            r#"{"error":{"code":"rate_limit_exceeded","type":"rate_limit_error","message":"usage_limit_reached","retry_after":45}}"#,
            r#"{"error":{"code":"RATE_LIMIT_EXCEEDED","type":"RATE_LIMIT_ERROR","message":"USAGE_LIMIT_REACHED","retry_after":45}}"#,
        ),
        (
            BodyPatternKind::QuotaInsufficientQuota,
            r#"{"error":{"code":"insufficient_quota","type":"insufficient_quota","message":"quota exhausted"}}"#,
            r#"{"error":{"code":"INSUFFICIENT_QUOTA","type":"INSUFFICIENT_QUOTA","message":"QUOTA EXHAUSTED"}}"#,
        ),
        (
            BodyPatternKind::Json403ContentPolicy,
            r#"{"error":{"code":"cyber_policy","message":"blocked by cyber policy"}}"#,
            r#"{"error":{"code":"CYBER_POLICY","message":"BLOCKED BY CYBER POLICY"}}"#,
        ),
        (
            BodyPatternKind::EngineOverloaded,
            r#"{"error":{"code":"engine_overloaded_error","type":"server_error","message":"engine overloaded","retry_after":8}}"#,
            r#"{"error":{"code":"ENGINE_OVERLOADED_ERROR","type":"SERVER_ERROR","message":"ENGINE OVERLOADED","retry_after":8}}"#,
        ),
        (
            BodyPatternKind::ClientPolicyEchoingCapacityWord,
            r#"{"error":{"type":"invalid_request_error","code":"context_length_exceeded","message":"Unknown param: server_is_overloaded"}}"#,
            r#"{"error":{"type":"INVALID_REQUEST_ERROR","code":"CONTEXT_LENGTH_EXCEEDED","message":"UNKNOWN PARAM: SERVER_IS_OVERLOADED"}}"#,
        ),
        (
            BodyPatternKind::PlainTextGeneric,
            "upstream service generic error",
            "UPSTREAM SERVICE GENERIC ERROR",
        ),
    ];

    let mut total_cells = 0usize;
    for &status in &statuses {
        for &ct in &content_types {
            let is_html_ct = ct.is_some_and(|(lower, _)| lower.starts_with("text/html"));
            let mut hdrs = HeaderMap::new();
            let mut mixed_hdrs = HeaderMap::new();
            if let Some((ct_lower, ct_upper)) = ct {
                hdrs.insert(header::CONTENT_TYPE, HeaderValue::from_static(ct_lower));
                mixed_hdrs.insert(header::CONTENT_TYPE, HeaderValue::from_static(ct_upper));
            }

            for &(kind, body, mixed_body) in &body_patterns {
                total_cells += 1;
                let action = classify_upstream_error(status, &hdrs, body);
                let mixed_action = classify_upstream_error(status, &mixed_hdrs, mixed_body);

                // Invariant 7: Mixed-case Content-Type & body codes/messages MUST produce the exact same action variant.
                assert_eq!(
                    std::mem::discriminant(&action),
                    std::mem::discriminant(&mixed_action),
                    "Invariant 7 (case equivalence) violated for status={status}, ct={ct:?}, kind={kind:?}: canon={action:?}, mixed={mixed_action:?}"
                );

                match status {
                    // Invariant 1: HTTP 400 NEVER cools down, disables, or penalizes an account.
                    400 => {
                        if matches!(
                            kind,
                            BodyPatternKind::InvalidEncryptedContent
                                | BodyPatternKind::AccountBoundHistoryPrefix
                        ) {
                            assert_eq!(
                                action,
                                UpstreamErrorAction::InvalidEncryptedContent,
                                "400 invalid_encrypted_content / account-bound mismatch: ct={ct:?}, kind={kind:?}"
                            );
                        } else {
                            assert_eq!(
                                action,
                                UpstreamErrorAction::ClientOrPolicyError,
                                "Invariant 1 (400 never penalizes) violated for ct={ct:?}, kind={kind:?}: got {action:?}"
                            );
                        }
                    }

                    // Invariant 4 (401): Structured deactivation > IP restriction > OAuthTokenInvalid.
                    401 => match kind {
                        BodyPatternKind::AccountDeactivatedWithCfRay => {
                            assert!(
                                matches!(action, UpstreamErrorAction::AccountDeactivated { .. }),
                                "401 deactivation mismatch: ct={ct:?}, kind={kind:?}, got {action:?}"
                            );
                        }
                        BodyPatternKind::IpNotAuthorized
                        | BodyPatternKind::CfHtmlWithDeactivatedAndIp => {
                            assert!(
                                matches!(action, UpstreamErrorAction::IpNotAuthorized { cooldown_secs: 600, .. }),
                                "401 IP restriction mismatch: ct={ct:?}, kind={kind:?}, got {action:?}"
                            );
                        }
                        _ => {
                            assert!(
                                matches!(action, UpstreamErrorAction::OAuthTokenInvalid { .. }),
                                "401 OAuthTokenInvalid mismatch: ct={ct:?}, kind={kind:?}, got {action:?}"
                            );
                        }
                    },

                    // Invariant 3 & 4 (403): HTML/WAF 403 > JSON Deactivation (even with cf-ray!) > IP > CapacityShed > Quota > ForbiddenAccount.
                    403 => {
                        if is_html_ct
                            || matches!(
                                kind,
                                BodyPatternKind::CfHtmlWithDeactivatedAndIp
                                    | BodyPatternKind::CfJsonExplicitWaf
                            )
                        {
                            assert_eq!(
                                action,
                                UpstreamErrorAction::CloudflareHtml403 { cooldown_secs: 60 },
                                "Invariant 3 (HTML/explicit WAF 403) violated: ct={ct:?}, kind={kind:?}, got {action:?}"
                            );
                        } else if kind == BodyPatternKind::AccountDeactivatedWithCfRay {
                            assert!(
                                matches!(action, UpstreamErrorAction::AccountDeactivated { .. }),
                                "Invariant 3 (JSON 403 account_deactivated + cf-ray must NOT map to CloudflareHtml403) violated: ct={ct:?}, got {action:?}"
                            );
                        } else if kind == BodyPatternKind::IpNotAuthorized {
                            assert!(
                                matches!(action, UpstreamErrorAction::IpNotAuthorized { cooldown_secs: 600, .. }),
                                "403 IP mismatch: ct={ct:?}, got {action:?}"
                            );
                        } else if kind.is_capacity_shed() {
                            assert!(
                                matches!(action, UpstreamErrorAction::CapacityShed { .. }),
                                "403 CapacityShed mismatch: ct={ct:?}, kind={kind:?}, got {action:?}"
                            );
                        } else if kind.is_structured_quota() {
                            assert!(
                                matches!(action, UpstreamErrorAction::UsageLimitOrQuota { .. }),
                                "403 structured quota mismatch: ct={ct:?}, kind={kind:?}, got {action:?}"
                            );
                        } else if kind == BodyPatternKind::Json403ContentPolicy {
                            assert_eq!(
                                action,
                                UpstreamErrorAction::ClientOrPolicyError,
                                "403 structured JSON policy rejection must be ClientOrPolicyError: ct={ct:?}"
                            );
                        } else {
                            assert!(
                                matches!(action, UpstreamErrorAction::ForbiddenAccount { cooldown_secs: 300, .. }),
                                "403 remaining non-HTML mismatch: ct={ct:?}, kind={kind:?}, got {action:?}"
                            );
                        }
                    }

                    // Invariant 2: HTTP 429 + structured capacity-shed code/type ALWAYS maps to CapacityShed BEFORE UsageLimitOrQuota.
                    429 => {
                        if kind.is_capacity_shed() {
                            assert!(
                                matches!(action, UpstreamErrorAction::CapacityShed { retry_after_secs: Some(_) }),
                                "Invariant 2 (429 + capacity shed priority) violated: ct={ct:?}, kind={kind:?}, got {action:?}"
                            );
                        } else {
                            assert!(
                                matches!(action, UpstreamErrorAction::UsageLimitOrQuota { .. }),
                                "429 non-capacity must remain UsageLimitOrQuota: ct={ct:?}, kind={kind:?}, got {action:?}"
                            );
                        }
                    }

                    // Invariant 5: 5xx/524 precedence: CapacityShed > UsageLimitOrQuota > ServerOverloaded (never ClientOrPolicyError).
                    500 | 503 | 524 => {
                        if kind.is_capacity_shed() {
                            assert!(
                                matches!(action, UpstreamErrorAction::CapacityShed { .. }),
                                "Invariant 5 (5xx CapacityShed priority) violated: status={status}, ct={ct:?}, kind={kind:?}, got {action:?}"
                            );
                        } else if kind.is_structured_quota() {
                            assert!(
                                matches!(action, UpstreamErrorAction::UsageLimitOrQuota { .. }),
                                "Invariant 5 (5xx structured quota priority) violated: status={status}, ct={ct:?}, kind={kind:?}, got {action:?}"
                            );
                        } else {
                            assert!(
                                matches!(action, UpstreamErrorAction::ServerOverloaded { .. }),
                                "Invariant 5 (5xx fallback ServerOverloaded) violated: status={status}, ct={ct:?}, kind={kind:?}, got {action:?}"
                            );
                        }
                    }

                    // Invariant 6: Client 4xx ({404, 408, 422}) only escalate on structured CapacityShed / EngineOverloaded, never on quota/deactivation/plain text.
                    404 | 408 | 422 => {
                        if kind.is_capacity_shed() {
                            assert!(
                                matches!(action, UpstreamErrorAction::CapacityShed { .. }),
                                "Invariant 6 ({status} structured CapacityShed) violated: ct={ct:?}, kind={kind:?}, got {action:?}"
                            );
                        } else if kind == BodyPatternKind::EngineOverloaded {
                            assert!(
                                matches!(action, UpstreamErrorAction::ServerOverloaded { .. }),
                                "Invariant 6 ({status} structured EngineOverloaded) violated: ct={ct:?}, got {action:?}"
                            );
                        } else {
                            assert_eq!(
                                action,
                                UpstreamErrorAction::ClientOrPolicyError,
                                "Invariant 6 ({status} zero account penalty) violated: ct={ct:?}, kind={kind:?}, got {action:?}"
                            );
                        }
                    }

                    other => unreachable!("unexpected status {other}"),
                }
            }
        }
    }

    assert_eq!(total_cells, 640, "Cartesian product must cover 10 x 4 x 16 = 640 cells");
}

#[test]
fn test_wave1_account_bound_prefix_and_json_403_policy_rejections() {
    let empty = HeaderMap::new();
    let mut json_hdrs = HeaderMap::new();
    json_hdrs.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    let mut html_hdrs = HeaderMap::new();
    html_hdrs.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );

    // 1. Exact prefix match on HTTP 400 (sub2api #9708) -> InvalidEncryptedContent
    for body in [
        r#"{"error":{"code":"invalid_request_error","message":"This request contains account-bound history or file references from another account."}}"#,
        r#"{"error":{"message":"   this request contains account-bound history or file references   "}}"#,
        "This request contains account-bound history or file references",
    ] {
        assert_eq!(
            classify_upstream_error(400, &json_hdrs, body),
            UpstreamErrorAction::InvalidEncryptedContent,
            "expected InvalidEncryptedContent for body={body}"
        );
    }

    // Negative: substring appearing mid-message (e.g. echoing user text) MUST stay ClientOrPolicyError
    for non_prefix in [
        r#"{"error":{"type":"invalid_request_error","message":"User quoted: this request contains account-bound history or file references"}}"#,
        r#"{"error":{"type":"invalid_request_error","message":"Unknown mention of account-bound history in prompt"}}"#,
        "prefix: this request contains account-bound history or file references",
    ] {
        assert_eq!(
            classify_upstream_error(400, &json_hdrs, non_prefix),
            UpstreamErrorAction::ClientOrPolicyError,
            "mid-message quote must NOT trigger InvalidEncryptedContent: {non_prefix}"
        );
    }

    // Non-400 status with account-bound prefix does NOT map to InvalidEncryptedContent
    assert!(matches!(
        classify_upstream_error(
            403,
            &json_hdrs,
            r#"{"error":{"message":"This request contains account-bound history or file references"}}"#
        ),
        UpstreamErrorAction::ForbiddenAccount { cooldown_secs: 300, .. }
    ));

    // 2. Structured JSON 403 content safety / policy / model_not_found -> ClientOrPolicyError (sub2api #9755, codex #67964)
    for code in [
        "content_policy_violation",
        "cyber_policy",
        "bio_policy",
        "misalignment_policy_violation",
        "inference_hook_denied",
        "model_not_found",
    ] {
        let upper = code.to_ascii_uppercase();
        for body in [
            format!(r#"{{"error":{{"code":"{code}","message":"blocked"}}}}"#),
            format!(r#"{{"error":{{"code":"{upper}","message":"blocked"}}}}"#),
            format!(r#"{{"error":{{"type":"{code}","message":"blocked"}}}}"#),
            format!(r#"{{"response":{{"error":{{"type":"{upper}","message":"blocked"}}}}}}"#),
        ] {
            for hdrs in [&empty, &json_hdrs] {
                assert_eq!(
                    classify_upstream_error(403, hdrs, &body),
                    UpstreamErrorAction::ClientOrPolicyError,
                    "structured JSON 403 policy code must map to ClientOrPolicyError: code={code}, body={body}"
                );
            }
        }
    }

    // 3. Priority preservation: Rule 0 HTML 403 and Rule 2 AccountDeactivated beat Rule 6b
    assert_eq!(
        classify_upstream_error(
            403,
            &html_hdrs,
            r#"{"error":{"code":"content_policy_violation","message":"html wrapper"}}"#
        ),
        UpstreamErrorAction::CloudflareHtml403 { cooldown_secs: 60 }
    );
    assert!(matches!(
        classify_upstream_error(
            403,
            &json_hdrs,
            r#"{"error":{"code":"account_deactivated","type":"content_policy_violation","message":"deactivated"}}"#
        ),
        UpstreamErrorAction::AccountDeactivated { .. }
    ));

    // 4. Non-JSON 403 mentioning policy code stays ForbiddenAccount (requires structured JSON)
    assert!(matches!(
        classify_upstream_error(403, &empty, "plain text content_policy_violation"),
        UpstreamErrorAction::ForbiddenAccount { cooldown_secs: 300, .. }
    ));

    // 5. Account-level access gates MUST remain Rule 7 ForbiddenAccount
    for gate_body in [
        r#"{"error":{"code":"daybreak_red_strong_session_required","message":"strong session required"}}"#,
        r#"{"error":{"code":"access_program_not_enabled","message":"program disabled"}}"#,
        r#"{"error":{"code":"invalid_workspace_selected","message":"bad workspace"}}"#,
        r#"{"error":{"code":"codex_workspace_access_denied","message":"workspace denied"}}"#,
        r#"{"error":{"code":"request_authorization_denied","message":"auth denied"}}"#,
        r#"{"error":{"code":"org_access_denied","message":"organization lacks access"}}"#,
        r#"{"error":{"type":"permission_error","message":"forbidden"}}"#,
    ] {
        assert!(
            matches!(
                classify_upstream_error(403, &json_hdrs, gate_body),
                UpstreamErrorAction::ForbiddenAccount { cooldown_secs: 300, .. }
            ),
            "account access gate 403 must stay ForbiddenAccount: {gate_body}"
        );
    }
}

#[test]
fn test_x_error_json_decoding_and_codex_cfbdbdc_error_codes() {
    let payload_nested = r#"{"error":{"code":"  FLEX_Unavailable  "}}"#;
    let payload_top = r#"{"code":"Route_Rate_Limit_Exceeded"}"#;

    for (raw, expected) in [
        (STANDARD.encode(payload_nested), Some("flex_unavailable")),
        (STANDARD_NO_PAD.encode(payload_nested), Some("flex_unavailable")),
        (URL_SAFE.encode(payload_top), Some("route_rate_limit_exceeded")),
        (URL_SAFE_NO_PAD.encode(payload_top), Some("route_rate_limit_exceeded")),
        (String::new(), None),
        ("!!!not-base64!!!".to_string(), None),
        (STANDARD.encode(b"{not-json"), None),
        (STANDARD.encode(br#"{"error":{"code":"   "}}"#), None),
        (STANDARD.encode(br#"{"foo":"bar"}"#), None),
        ("A".repeat(MAX_X_ERROR_JSON_HEADER_BYTES + 1), None),
    ] {
        let mut h = HeaderMap::new();
        h.insert("x-error-json", HeaderValue::from_str(&raw).unwrap());
        assert_eq!(extract_x_error_json_code(&h).as_deref(), expected, "raw len={}", raw.len());
    }

    // Header absent -> None
    assert_eq!(extract_x_error_json_code(&HeaderMap::new()), None);

    // classify_upstream_error falls back to x-error-json when body lacks err_code,
    // while body err_code still takes priority.
    let mut x_flex = HeaderMap::new();
    x_flex.insert(
        "x-error-json",
        HeaderValue::from_str(&URL_SAFE_NO_PAD.encode(payload_nested)).unwrap(),
    );
    assert_eq!(
        classify_upstream_error(429, &x_flex, r#"{"error":{"message":"capacity"}}"#),
        UpstreamErrorAction::CapacityShed { retry_after_secs: None }
    );
    assert_eq!(
        classify_upstream_error(429, &x_flex, r#"{"error":{"code":"rate_limit_exceeded"}}"#),
        UpstreamErrorAction::UsageLimitOrQuota { retry_after_secs: None }
    );

    // HTML 403 Rule 0 still protects against false deactivation even if x-error-json says account_deactivated
    let mut html_deact = HeaderMap::new();
    html_deact.insert(header::CONTENT_TYPE, HeaderValue::from_static("text/html"));
    html_deact.insert(
        "x-error-json",
        HeaderValue::from_str(&STANDARD.encode(br#"{"error":{"code":"account_deactivated"}}"#))
            .unwrap(),
    );
    assert_eq!(
        classify_upstream_error(403, &html_deact, "<html>Just a moment</html>"),
        UpstreamErrorAction::CloudflareHtml403 { cooldown_secs: 60 }
    );

    // x-error-json supplying structured account_deactivated on JSON 403 with empty err_code works
    let mut json_deact = HeaderMap::new();
    json_deact.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
    json_deact.insert(
        "x-error-json",
        HeaderValue::from_str(&STANDARD.encode(br#"{"error":{"code":"account_deactivated"}}"#))
            .unwrap(),
    );
    assert!(matches!(
        classify_upstream_error(403, &json_deact, r#"{"error":{"message":"denied"}}"#),
        UpstreamErrorAction::AccountDeactivated { .. }
    ));

    // flex_unavailable -> Rule 5 CapacityShed (never HTTP 400)
    let empty = HeaderMap::new();
    assert_eq!(
        classify_upstream_error(503, &empty, r#"{"error":{"code":"flex_unavailable"}}"#),
        UpstreamErrorAction::CapacityShed { retry_after_secs: None }
    );
    assert_eq!(
        classify_upstream_error(429, &empty, r#"{"error":{"code":"flex_unavailable"}}"#),
        UpstreamErrorAction::CapacityShed { retry_after_secs: None }
    );
    assert_eq!(
        classify_upstream_error(400, &empty, r#"{"error":{"code":"flex_unavailable"}}"#),
        UpstreamErrorAction::ClientOrPolicyError
    );

    // 5 new structured quota codes -> Rule 6 UsageLimitOrQuota (403/429/5xx, never HTTP 400)
    for quota_code in [
        "route_rate_limit_exceeded",
        "spend_limit_reached",
        "credit_balance_exhausted",
        "organization_usage_limit_exceeded",
        "usage_not_included",
    ] {
        let body = format!(r#"{{"error":{{"code":"{quota_code}","message":"limit"}}}}"#);
        for status in [403u16, 429, 500] {
            assert_eq!(
                classify_upstream_error(status, &empty, &body),
                UpstreamErrorAction::UsageLimitOrQuota { retry_after_secs: None },
                "status={status} quota_code={quota_code}"
            );
        }
        assert_eq!(
            classify_upstream_error(400, &empty, &body),
            UpstreamErrorAction::ClientOrPolicyError,
            "400 must never penalize for {quota_code}"
        );
    }
}

#[test]
fn test_tiered_spend_limit_codes_and_extract_subreason() {
    let empty = HeaderMap::new();

    // 1. 3 tiered spend limit codes -> Rule 6 UsageLimitOrQuota (403/429/5xx, never HTTP 400)
    for code in [
        "api_key_spend_limit_exceeded",
        "project_spend_limit_exceeded",
        "organization_spend_limit_exceeded",
    ] {
        let body = format!(r#"{{"error":{{"code":"{code}","message":"spend limit hit"}}}}"#);
        for status in [403u16, 429, 500, 503] {
            assert_eq!(
                classify_upstream_error(status, &empty, &body),
                UpstreamErrorAction::UsageLimitOrQuota { retry_after_secs: None },
                "status={status} code={code}"
            );
        }
        assert_eq!(
            classify_upstream_error(400, &empty, &body),
            UpstreamErrorAction::ClientOrPolicyError,
            "HTTP 400 must never penalize for {code}"
        );
    }

    // 2. extract_upstream_error_subreason: normal, priority, missing, invalid JSON, multibyte truncation
    assert_eq!(
        extract_upstream_error_subreason(r#"{"error":{"subreason":"  workspace_quota_cap  "}}"#)
            .as_deref(),
        Some("workspace_quota_cap")
    );
    assert_eq!(
        extract_upstream_error_subreason(
            r#"{"response":{"error":{"subreason":"nested_reason"}},"error":{"subreason":"outer_reason"}}"#
        )
        .as_deref(),
        Some("nested_reason")
    );
    for none_case in [
        "",
        "not json at all",
        r#"{"error":{}}"#,
        r#"{"error":{"subreason":""}}"#,
        r#"{"error":{"subreason":"   "}}"#,
        r#"{"error":{"subreason":123}}"#,
        r#"{"response":{"error":{"subreason":null}}}"#,
    ] {
        assert_eq!(
            extract_upstream_error_subreason(none_case),
            None,
            "expected None for {none_case:?}"
        );
    }
    let long_mb = "超".repeat(80);
    let body_mb = format!(r#"{{"response":{{"error":{{"subreason":"{long_mb}"}}}}}}"#);
    let extracted = extract_upstream_error_subreason(&body_mb).expect("must extract multibyte subreason");
    assert_eq!(extracted.chars().count(), 64);
    assert_eq!(extracted, "超".repeat(64));
}
