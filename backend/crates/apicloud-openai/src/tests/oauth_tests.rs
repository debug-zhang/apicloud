use super::*;
use crate::pool::UpstreamClientPool;
use crate::test_support::{MockHttpAction, mk_test_proxy, spawn_mock_http_server};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::json;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

fn make_jwt(payload: &serde_json::Value, add_padding: bool) -> String {
    let hdr = URL_SAFE_NO_PAD.encode(br#"{"alg":"RS256","typ":"JWT"}"#);
    let mut body = URL_SAFE_NO_PAD.encode(serde_json::to_vec(payload).unwrap());
    if add_padding {
        while !body.len().is_multiple_of(4) {
            body.push('=');
        }
    }
    format!("{hdr}.{body}.sig")
}

#[test]
fn test_debug_redaction_and_clamp_expires_in() {
    let pkce = PkceAuthChallenge {
        auth_url: "https://auth.openai.com/oauth/authorize?state=SECRET_STATE".into(),
        state: "SECRET_STATE_VALUE".into(),
        code_verifier: "SECRET_VERIFIER_VALUE".into(),
        redirect_uri: OPENAI_OAUTH_DEFAULT_REDIRECT_URI.into(),
    };
    let dbg_pkce = format!("{pkce:?}");
    assert!(!dbg_pkce.contains("SECRET_STATE_VALUE"));
    assert!(!dbg_pkce.contains("SECRET_VERIFIER_VALUE"));
    assert!(dbg_pkce.contains("<redacted>"));

    let tok = OAuthTokenResponse {
        access_token: "sk-secret-access".into(),
        refresh_token: Some("rt-secret-refresh".into()),
        id_token: Some("eyJ-secret-id".into()),
        expires_in: Some(3600),
        token_type: Some("Bearer".into()),
    };
    let dbg_tok = format!("{tok:?}");
    assert!(!dbg_tok.contains("sk-secret-access"));
    assert!(!dbg_tok.contains("rt-secret-refresh"));
    assert!(!dbg_tok.contains("eyJ-secret-id"));
    assert!(dbg_tok.contains("<redacted>"));

    assert_eq!(clamp_oauth_expires_in(None), 3600);
    assert_eq!(clamp_oauth_expires_in(Some(59)), 60);
    assert_eq!(clamp_oauth_expires_in(Some(7200)), 7200);
    assert_eq!(clamp_oauth_expires_in(Some(i64::MIN)), 60);
}

#[test]
fn test_generate_pkce_auth_url_verifier_challenge_and_redirect_variants() {
    let p1 = generate_pkce_auth_url(None);
    let p2 = generate_pkce_auth_url(Some("   "));
    let p3 = generate_pkce_auth_url(Some("https://panel.example.com/cb?a=1&b=2"));

    assert_eq!(p1.redirect_uri, OPENAI_OAUTH_DEFAULT_REDIRECT_URI);
    assert_eq!(p2.redirect_uri, OPENAI_OAUTH_DEFAULT_REDIRECT_URI);
    assert_eq!(p3.redirect_uri, "https://panel.example.com/cb?a=1&b=2");
    assert_ne!(p1.state, p2.state);
    assert_ne!(p1.code_verifier, p2.code_verifier);

    for p in [&p1, &p3] {
        let parsed = url::Url::parse(&p.auth_url).unwrap();
        assert_eq!(parsed.origin().ascii_serialization(), "https://auth.openai.com");
        let qs: HashMap<String, String> = parsed.query_pairs().into_owned().collect();
        assert_eq!(qs.get("response_type").map(String::as_str), Some("code"));
        assert_eq!(qs.get("client_id").map(String::as_str), Some(OPENAI_OAUTH_CLIENT_ID));
        assert_eq!(qs.get("redirect_uri").map(String::as_str), Some(p.redirect_uri.as_str()));
        assert_eq!(
            qs.get("scope").map(String::as_str),
            Some("openid profile email offline_access api.connectors.read api.connectors.invoke")
        );
        assert_eq!(qs.get("code_challenge_method").map(String::as_str), Some("S256"));
        assert_eq!(qs.get("state").map(String::as_str), Some(p.state.as_str()));
        assert_eq!(qs.get("id_token_add_organizations").map(String::as_str), Some("true"));
        assert_eq!(qs.get("codex_cli_simplified_flow").map(String::as_str), Some("true"));
        assert_eq!(qs.get("originator").map(String::as_str), Some("codex_cli_rs"));

        // Verify RFC 7636 S256 challenge matches verifier
        let expected_challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(p.code_verifier.as_bytes()));
        assert_eq!(
            qs.get("code_challenge").map(String::as_str),
            Some(expected_challenge.as_str())
        );
    }
}

#[test]
fn test_pkce_entropy_uniqueness_and_rfc7636_length() {
    let mut states = std::collections::HashSet::with_capacity(64);
    let mut verifiers = std::collections::HashSet::with_capacity(64);
    for _ in 0..64 {
        let p = generate_pkce_auth_url(None);
        assert!(
            (43..=128).contains(&p.code_verifier.len()),
            "PKCE code_verifier length out of RFC 7636 range: {}",
            p.code_verifier.len()
        );
        assert!(
            p.code_verifier
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~'))
        );
        assert!(!p.state.is_empty());
        assert!(states.insert(p.state), "OAuth state must be unique");
        assert!(
            verifiers.insert(p.code_verifier),
            "PKCE verifier must be unique"
        );
    }
}

#[test]
fn test_parse_id_token_claims_all_validation_and_malformed_paths() {
    // 1. Valid JWT with trailing slash on iss, string aud, padding '=' (R2-124), and full auth claims
    let valid_jwt = make_jwt(
        &json!({
            "iss": "https://auth.openai.com/",
            "aud": OPENAI_OAUTH_CLIENT_ID,
            "exp": 1_900_000_000i64,
            "email": "alice@example.com",
            "https://api.openai.com/auth": {
                "chatgpt_account_id": "acc_123",
                "chatgpt_user_id": "usr_456",
                "chatgpt_plan_type": "pro"
            }
        }),
        true,
    );
    let claims = parse_id_token_claims(&valid_jwt);
    assert_eq!(claims.email.as_deref(), Some("alice@example.com"));
    assert_eq!(claims.chatgpt_account_id.as_deref(), Some("acc_123"));
    assert_eq!(claims.chatgpt_user_id.as_deref(), Some("usr_456"));
    assert_eq!(claims.plan_type.as_deref(), Some("pro"));
    assert_eq!(claims.iss.as_deref(), Some("https://auth.openai.com/"));
    assert!(claims.aud_valid);
    assert_eq!(claims.exp, Some(1_900_000_000));

    // 2. Valid JWT with array `aud` containing OPENAI_OAUTH_CLIENT_ID
    let arr_aud = make_jwt(
        &json!({
            "iss": "https://auth.openai.com",
            "aud": ["other_client", OPENAI_OAUTH_CLIENT_ID],
            "email": "bob@example.com"
        }),
        false,
    );
    let c2 = parse_id_token_claims(&arr_aud);
    assert_eq!(c2.email.as_deref(), Some("bob@example.com"));
    assert!(c2.aud_valid);

    // 3. Valid JWT omitting optional `iss` and `aud`
    let minimal = make_jwt(&json!({ "email": "min@example.com" }), false);
    let c3 = parse_id_token_claims(&minimal);
    assert_eq!(c3.email.as_deref(), Some("min@example.com"));
    assert!(c3.aud_valid);

    // 4. R2-219: Reject untrusted issuer, mismatched aud string/array/number, bad base64, bad JSON, missing dots
    for bad in [
        "no-dots-token".to_string(),
        "a.!!!not_base64!!!.c".to_string(),
        format!("a.{}.c", URL_SAFE_NO_PAD.encode(b"{not-json")),
        make_jwt(&json!({"iss": "https://evil.example.com", "email": "x@x.com"}), false),
        make_jwt(&json!({"iss": "https://auth.openai.com", "aud": "wrong_client", "email": "x@x.com"}), false),
        make_jwt(&json!({"aud": ["wrong_a", "wrong_b"], "email": "x@x.com"}), false),
        make_jwt(&json!({"aud": 12345, "email": "x@x.com"}), false),
    ] {
        let parsed = parse_id_token_claims(&bad);
        assert!(parsed.email.is_none(), "expected empty default claims for {bad}");
        assert!(!parsed.aud_valid);
    }
}

#[test]
fn test_permanent_refresh_rejection_and_error_sanitization_all_branches() {
    // All 9 structured permanent codes (both string and nested object forms)
    for code in [
        "invalid_grant",
        "invalid_token",
        "invalid_request",
        "unauthorized_client",
        "access_denied",
        "account_deactivated",
        "refresh_token_reused",
        "refresh_token_expired",
        "refresh_token_invalidated",
    ] {
        assert!(is_permanent_oauth_refresh_rejection(
            http::StatusCode::BAD_REQUEST,
            &format!(r#"{{"error":"{code}"}}"#)
        ));
        assert!(is_permanent_oauth_refresh_rejection(
            http::StatusCode::FORBIDDEN,
            &format!(r#"{{"error":{{"code":"{code}"}}}}"#)
        ));
    }

    // Plain-text fallback matches and 401 temporarily exemption
    assert!(is_permanent_oauth_refresh_rejection(
        http::StatusCode::BAD_REQUEST,
        "plain refresh_token_reused error"
    ));
    assert!(is_permanent_oauth_refresh_rejection(
        http::StatusCode::UNAUTHORIZED,
        "unauthorized"
    ));
    assert!(!is_permanent_oauth_refresh_rejection(
        http::StatusCode::UNAUTHORIZED,
        "Service temporarily unavailable"
    ));
    assert!(!is_permanent_oauth_refresh_rejection(
        http::StatusCode::BAD_REQUEST,
        r#"{"error":"other_transient"}"#
    ));
    assert!(!is_permanent_oauth_refresh_rejection(
        http::StatusCode::INTERNAL_SERVER_ERROR,
        r#"{"error":"invalid_grant"}"#
    ));

    // sanitize_oauth_error branches: code+desc, code only, desc only, nested /error/message, plain fallback
    assert_eq!(
        sanitize_oauth_error(r#"{"error":"invalid_grant","error_description":"code expired"}"#),
        "invalid_grant: code expired"
    );
    assert_eq!(
        sanitize_oauth_error(r#"{"error":{"code":"err_x","message":"nested msg"}}"#),
        "err_x: nested msg"
    );
    assert_eq!(sanitize_oauth_error(r#"{"error":"only_code"}"#), "only_code");
    assert_eq!(
        sanitize_oauth_error(r#"{"error_description":"only_desc"}"#),
        "only_desc"
    );
    assert_eq!(
        sanitize_oauth_error(r#"{"foo":"bar"}"#),
        "upstream rejected request"
    );
    assert_eq!(
        sanitize_oauth_error("<html>raw server stack trace</html>"),
        "upstream rejected request"
    );
}

#[tokio::test]
async fn test_mock_oauth_http_server_exchange_and_refresh_all_fault_injections() {
    let last_req = Arc::new(Mutex::new(None::<(String, String)>));
    let last_req_srv = last_req.clone();

    let valid_id_token = make_jwt(
        &json!({
            "iss": "https://auth.openai.com",
            "aud": OPENAI_OAUTH_CLIENT_ID,
            "exp": Utc::now().timestamp() + 3600,
            "email": "ok@example.com"
        }),
        false,
    );
    let expired_id_token = make_jwt(
        &json!({
            "iss": "https://auth.openai.com",
            "aud": OPENAI_OAUTH_CLIENT_ID,
            "exp": Utc::now().timestamp() - 600,
            "email": "old@example.com"
        }),
        false,
    );
    let oversized_body = vec![b'A'; OAUTH_MAX_BODY_BYTES + 4096];

    let server = spawn_mock_http_server(move |req| {
        *last_req_srv.lock().unwrap() = Some((
            req.path.clone(),
            String::from_utf8_lossy(&req.body).into_owned(),
        ));
        match req.path.as_str() {
            "/ok" => MockHttpAction::Respond {
                status: 200,
                headers: vec![("Content-Type".into(), "application/json".into())],
                body: json!({
                    "access_token": "at_fresh",
                    "refresh_token": "rt_fresh",
                    "id_token": valid_id_token,
                    "expires_in": 3600,
                    "token_type": "Bearer"
                })
                .to_string()
                .into_bytes(),
            },
            "/expired-idt" => MockHttpAction::Respond {
                status: 200,
                headers: vec![("Content-Type".into(), "application/json".into())],
                body: json!({
                    "access_token": "at_old",
                    "id_token": expired_id_token,
                    "expires_in": 3600
                })
                .to_string()
                .into_bytes(),
            },
            "/400" => MockHttpAction::Respond {
                status: 400,
                headers: vec![],
                body: br#"{"error":"invalid_grant","error_description":"bad code"}"#.to_vec(),
            },
            "/401" => MockHttpAction::Respond {
                status: 401,
                headers: vec![],
                body: br#"{"error":"invalid_token"}"#.to_vec(),
            },
            "/429" => MockHttpAction::Respond {
                status: 429,
                headers: vec![],
                body: br#"{"error":"rate_limit_exceeded"}"#.to_vec(),
            },
            "/500" => MockHttpAction::Respond {
                status: 500,
                headers: vec![],
                body: b"internal server error".to_vec(),
            },
            "/bad-json" => MockHttpAction::Respond {
                status: 200,
                headers: vec![],
                body: b"{not valid json".to_vec(),
            },
            "/oversized" => MockHttpAction::Respond {
                status: 200,
                headers: vec![],
                body: oversized_body.clone(),
            },
            "/drop" => MockHttpAction::DropConnection,
            "/hang" => MockHttpAction::HangForever,
            _ => MockHttpAction::Respond {
                status: 404,
                headers: vec![],
                body: b"{}".to_vec(),
            },
        }
    })
    .await;

    let pool = UpstreamClientPool::new();
    let short_timeout = Duration::from_millis(120);

    // --- exchange_oauth_code_at ---
    let tok = exchange_oauth_code_at(
        &pool,
        1,
        None,
        "code_xyz",
        "verifier_123",
        OPENAI_OAUTH_DEFAULT_REDIRECT_URI,
        &server.http_url("/ok"),
        Duration::from_secs(5),
    )
    .await
    .unwrap();
    assert_eq!(tok.access_token, "at_fresh");
    assert_eq!(tok.refresh_token.as_deref(), Some("rt_fresh"));
    let (_, sent_form) = last_req.lock().unwrap().clone().unwrap();
    assert!(sent_form.contains("grant_type=authorization_code"));
    assert!(sent_form.contains("code=code_xyz"));
    assert!(sent_form.contains("code_verifier=verifier_123"));

    // Expired id_token rejected (R2-219)
    let err = exchange_oauth_code_at(
        &pool,
        1,
        None,
        "c",
        "v",
        OPENAI_OAUTH_DEFAULT_REDIRECT_URI,
        &server.http_url("/expired-idt"),
        Duration::from_secs(5),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, AppError::Api { ref code, status: 400, .. } if code == "OAUTH_ID_TOKEN_EXPIRED"));

    // 400 / 401 / 429 / 500 -> OAUTH_EXCHANGE_FAILED
    for path in ["/400", "/401", "/429", "/500"] {
        let err = exchange_oauth_code_at(
            &pool,
            1,
            None,
            "c",
            "v",
            OPENAI_OAUTH_DEFAULT_REDIRECT_URI,
            &server.http_url(path),
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, AppError::Api { ref code, status: 400, .. } if code == "OAUTH_EXCHANGE_FAILED"),
            "path={path} got {err:?}"
        );
    }

    // Malformed JSON -> AppError::Internal
    let err = exchange_oauth_code_at(
        &pool,
        1,
        None,
        "c",
        "v",
        OPENAI_OAUTH_DEFAULT_REDIRECT_URI,
        &server.http_url("/bad-json"),
        Duration::from_secs(5),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, AppError::Internal(_)));

    // Oversized body -> UPSTREAM_BODY_TOO_LARGE (R2-121)
    let err = exchange_oauth_code_at(
        &pool,
        1,
        None,
        "c",
        "v",
        OPENAI_OAUTH_DEFAULT_REDIRECT_URI,
        &server.http_url("/oversized"),
        Duration::from_secs(5),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, AppError::Api { ref code, .. } if code == "UPSTREAM_BODY_TOO_LARGE"));

    // Connection drop -> OAUTH_EXCHANGE_TRANSPORT_ERROR
    let err = exchange_oauth_code_at(
        &pool,
        1,
        None,
        "c",
        "v",
        OPENAI_OAUTH_DEFAULT_REDIRECT_URI,
        &server.http_url("/drop"),
        Duration::from_secs(5),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, AppError::Api { ref code, status: 503, .. } if code == "OAUTH_EXCHANGE_TRANSPORT_ERROR"));

    // Hang -> OAUTH_EXCHANGE_TIMEOUT
    let err = exchange_oauth_code_at(
        &pool,
        1,
        None,
        "c",
        "v",
        OPENAI_OAUTH_DEFAULT_REDIRECT_URI,
        &server.http_url("/hang"),
        short_timeout,
    )
    .await
    .unwrap_err();
    assert!(matches!(err, AppError::Api { ref code, status: 504, .. } if code == "OAUTH_EXCHANGE_TIMEOUT"));

    // --- refresh_oauth_token_at ---
    let refreshed = refresh_oauth_token_at(
        &pool,
        2,
        None,
        "rt_old",
        &server.http_url("/ok"),
        Duration::from_secs(5),
    )
    .await
    .unwrap();
    assert_eq!(refreshed.access_token, "at_fresh");
    let (_, sent_json) = last_req.lock().unwrap().clone().unwrap();
    let sent_v: serde_json::Value = serde_json::from_str(&sent_json).unwrap();
    assert_eq!(sent_v["grant_type"], "refresh_token");
    assert_eq!(sent_v["scope"], "openid profile email offline_access");

    // Permanent 400 invalid_grant & 401 -> 401 OAUTH_REFRESH_REJECTED
    for path in ["/400", "/401"] {
        let err = refresh_oauth_token_at(
            &pool,
            2,
            None,
            "rt",
            &server.http_url(path),
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, AppError::Api { ref code, status: 401, .. } if code == "OAUTH_REFRESH_REJECTED"),
            "path={path} got {err:?}"
        );
    }

    // Transient 429 / 500 / drop / oversized / timeout -> 503 OAUTH_REFRESH_TRANSIENT (R2-124)
    for (path, to) in [
        ("/429", Duration::from_secs(5)),
        ("/500", Duration::from_secs(5)),
        ("/drop", Duration::from_secs(5)),
        ("/oversized", Duration::from_secs(5)),
        ("/hang", short_timeout),
    ] {
        let err = refresh_oauth_token_at(&pool, 2, None, "rt", &server.http_url(path), to)
            .await
            .unwrap_err();
        assert!(
            matches!(err, AppError::Api { ref code, status: 503, .. } if code == "OAUTH_REFRESH_TRANSIENT"),
            "path={path} got {err:?}"
        );
    }

    // Malformed JSON on refresh -> AppError::Internal
    let err = refresh_oauth_token_at(
        &pool,
        2,
        None,
        "rt",
        &server.http_url("/bad-json"),
        Duration::from_secs(5),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, AppError::Internal(_)));
}

#[tokio::test]
async fn test_mock_oauth_wham_usage_and_subscription_expiry_all_branches() {
    let captured_path = Arc::new(Mutex::new(String::new()));
    let captured_hdr = Arc::new(Mutex::new(None::<String>));
    let cp_srv = captured_path.clone();
    let ch_srv = captured_hdr.clone();

    let server = spawn_mock_http_server(move |req| {
        *cp_srv.lock().unwrap() = req.path.clone();
        *ch_srv.lock().unwrap() = req.headers.get("chatgpt-account-id").cloned();
        let path_only = req.path.split('?').next().unwrap_or("");
        match path_only {
            "/wham-full" => MockHttpAction::Respond {
                status: 200,
                headers: vec![],
                body: json!({
                    "plan_type": "pro",
                    "credits": { "balance": "123.45" },
                    "rate_limit": {
                        "primary_window": {
                            "used_percent": 120.5,
                            "limit_window_seconds": 18000,
                            "reset_at": 1_900_000_000i64
                        },
                        "secondary_window": {
                            "used_percent": 37.25,
                            "limit_window_seconds": 604800,
                            "reset_after_seconds": i64::MAX
                        }
                    }
                })
                .to_string()
                .into_bytes(),
            },
            "/wham-swapped" => MockHttpAction::Respond {
                status: 200,
                headers: vec![],
                body: json!({
                    "plan_type": "plus",
                    "credits": { "balance": 99.0 },
                    "rate_limit": {
                        "primary_window": {
                            "used_percent": 40.0
                        },
                        "secondary_window": {
                            "used_percent": 80.0
                        }
                    }
                })
                .to_string()
                .into_bytes(),
            },
            "/wham-500" => MockHttpAction::Respond {
                status: 500,
                headers: vec![],
                body: br#"{"error":"server_down"}"#.to_vec(),
            },
            "/wham-bad-json" => MockHttpAction::Respond {
                status: 200,
                headers: vec![],
                body: b"not-json".to_vec(),
            },
            "/sub-ok" => MockHttpAction::Respond {
                status: 200,
                headers: vec![],
                body: json!({
                    "plan_type": "team",
                    "active_until": "2027-01-15T00:00:00Z"
                })
                .to_string()
                .into_bytes(),
            },
            "/sub-404" => MockHttpAction::Respond {
                status: 404,
                headers: vec![],
                body: b"not found".to_vec(),
            },
            "/drop" => MockHttpAction::DropConnection,
            "/hang" => MockHttpAction::HangForever,
            _ => MockHttpAction::Respond {
                status: 404,
                headers: vec![],
                body: b"{}".to_vec(),
            },
        }
    })
    .await;

    let pool = UpstreamClientPool::new();
    let short_to = Duration::from_millis(120);

    // 1. wham/usage full payload with chatgpt-account-id header & R2-237 clamping
    let snap = fetch_wham_usage_at(
        &pool,
        3,
        None,
        "tok_1",
        Some("acct_ws_1"),
        &server.http_url("/wham-full"),
        Duration::from_secs(5),
    )
    .await
    .unwrap();
    assert_eq!(captured_hdr.lock().unwrap().as_deref(), Some("acct_ws_1"));
    assert_eq!(snap.plan_type.as_deref(), Some("pro"));
    assert_eq!(snap.credits_balance, Some(123.45));
    assert_eq!(snap.five_hour_used_percent, Some(100.0)); // clamped
    assert!(snap.five_hour_reset_at.is_some());
    assert_eq!(snap.seven_day_used_percent, Some(37.25));
    assert_eq!(snap.seven_day_window_minutes, Some(10_080));
    assert!(snap.seven_day_reset_at.is_some());

    // 2. wham/usage missing limit_window_seconds defaults idx=0 -> 5h, idx=1 -> 7d
    let snap2 = fetch_wham_usage_at(
        &pool,
        3,
        None,
        "tok_1",
        None,
        &server.http_url("/wham-swapped"),
        Duration::from_secs(5),
    )
    .await
    .unwrap();
    assert!(captured_hdr.lock().unwrap().is_none());
    assert_eq!(snap2.five_hour_used_percent, Some(40.0));
    assert_eq!(snap2.seven_day_used_percent, Some(80.0));

    // 3. wham error paths: 500, bad JSON, drop, timeout
    assert!(matches!(
        fetch_wham_usage_at(&pool, 3, None, "t", None, &server.http_url("/wham-500"), Duration::from_secs(5)).await.unwrap_err(),
        AppError::Api { ref code, .. } if code == "WHAM_USAGE_HTTP_ERROR"
    ));
    assert!(matches!(
        fetch_wham_usage_at(&pool, 3, None, "t", None, &server.http_url("/wham-bad-json"), Duration::from_secs(5)).await.unwrap_err(),
        AppError::Internal(_)
    ));
    assert!(matches!(
        fetch_wham_usage_at(&pool, 3, None, "t", None, &server.http_url("/drop"), Duration::from_secs(5)).await.unwrap_err(),
        AppError::Api { ref code, .. } if code == "WHAM_USAGE_TRANSPORT_ERROR"
    ));
    assert!(matches!(
        fetch_wham_usage_at(&pool, 3, None, "t", None, &server.http_url("/hang"), short_to).await.unwrap_err(),
        AppError::Api { ref code, .. } if code == "WHAM_USAGE_TIMEOUT"
    ));

    // 4. fetch_subscription_expiry_at: percent-encoding account_id (R2-124), 404 graceful None, drop, timeout
    let (plan, exp) = fetch_subscription_expiry_at(
        &pool,
        4,
        None,
        "tok_sub",
        Some("acc&inject=1 space"),
        &server.http_url("/sub-ok"),
        Duration::from_secs(5),
    )
    .await
    .unwrap();
    assert_eq!(plan.as_deref(), Some("team"));
    assert!(exp.is_some());
    assert!(
        captured_path
            .lock()
            .unwrap()
            .contains("account_id=acc%26inject%3D1+space")
    );

    let (p_none, e_none) = fetch_subscription_expiry_at(
        &pool,
        4,
        None,
        "tok_sub",
        Some(""),
        &server.http_url("/sub-404"),
        Duration::from_secs(5),
    )
    .await
    .unwrap();
    assert!(p_none.is_none() && e_none.is_none());

    assert!(matches!(
        fetch_subscription_expiry_at(&pool, 4, None, "t", None, &server.http_url("/drop"), Duration::from_secs(5)).await.unwrap_err(),
        AppError::Api { ref code, .. } if code == "SUBSCRIPTIONS_TRANSPORT_ERROR"
    ));
    assert!(matches!(
        fetch_subscription_expiry_at(&pool, 4, None, "t", None, &server.http_url("/hang"), short_to).await.unwrap_err(),
        AppError::Api { ref code, .. } if code == "SUBSCRIPTIONS_TIMEOUT"
    ));

    // 5. Public wrapper functions exercised via invalid proxy (zero external network traffic)
    let bad_proxy = mk_test_proxy(99, "http", "bad host\r\n", -1, None, None);
    assert!(exchange_oauth_code(&pool, 9, Some(&bad_proxy), "c", "v", "http://x").await.is_err());
    assert!(refresh_oauth_token(&pool, 9, Some(&bad_proxy), "rt").await.is_err());
    assert!(fetch_wham_usage(&pool, 9, Some(&bad_proxy), "at", None).await.is_err());
    assert!(fetch_subscription_expiry(&pool, 9, Some(&bad_proxy), "at", None).await.is_err());
    assert!(fetch_wham_reset_credits(&pool, 9, Some(&bad_proxy), "at", None).await.is_err());
    assert!(
        consume_wham_reset_credit(&pool, 9, Some(&bad_proxy), "at", None, Some("rc_1"), "req_1")
            .await
            .is_err()
    );
}

#[tokio::test]
async fn wham_reset_credits_query_and_consume_cover_all_paths() {
    let seen_consume_body: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let seen_consume_body_srv = seen_consume_body.clone();
    let future_early = (Utc::now() + TimeDelta::days(3)).timestamp();
    let future_late_ms = (Utc::now() + TimeDelta::days(10)).timestamp_millis();
    let past_ts = (Utc::now() - TimeDelta::days(1)).timestamp();

    let server = spawn_mock_http_server(move |req| {
        let path_only = req.path.split('?').next().unwrap_or("");
        match path_only {
            "/rc-ok" => MockHttpAction::Respond {
                status: 200,
                headers: vec![],
                body: json!({
                    "available_count": 2,
                    "credits": [
                        { "id": "rc_expired", "status": "available", "expires_at": past_ts },
                        { "credit_id": "rc_consumed", "status": "consumed", "expires_at": future_early },
                        { "credit_id": "rc_late", "status": "available", "granted_at": future_early, "expires_at": future_late_ms },
                        { "id": "rc_early", "status": "available", "expires_at": future_early }
                    ]
                })
                .to_string()
                .into_bytes(),
            },
            "/rc-401" => MockHttpAction::Respond {
                status: 401,
                headers: vec![],
                body: br#"{"error":"unauthorized"}"#.to_vec(),
            },
            "/rc-500" => MockHttpAction::Respond {
                status: 500,
                headers: vec![],
                body: br#"{"error":"server_error"}"#.to_vec(),
            },
            "/rc-bad-json" => MockHttpAction::Respond {
                status: 200,
                headers: vec![],
                body: b"not-json".to_vec(),
            },
            "/consume-ok" => {
                *seen_consume_body_srv.lock().unwrap() =
                    Some(String::from_utf8_lossy(&req.body).to_string());
                MockHttpAction::Respond {
                    status: 200,
                    headers: vec![],
                    body: br#"{"code":"reset","windows_reset":2}"#.to_vec(),
                }
            }
            "/consume-401" => MockHttpAction::Respond {
                status: 401,
                headers: vec![],
                body: br#"{"error":"unauthorized"}"#.to_vec(),
            },
            "/consume-500" => MockHttpAction::Respond {
                status: 500,
                headers: vec![],
                body: br#"{"error":"consume_failed"}"#.to_vec(),
            },
            "/drop" => MockHttpAction::DropConnection,
            "/hang" => MockHttpAction::HangForever,
            _ => MockHttpAction::Respond {
                status: 404,
                headers: vec![],
                body: b"{}".to_vec(),
            },
        }
    })
    .await;

    let pool = UpstreamClientPool::new();
    let short_to = Duration::from_millis(120);

    // Query: filters expired & consumed, sorts earliest expiration first
    let snap = fetch_wham_reset_credits_at(
        &pool,
        11,
        None,
        "at",
        Some("acct_rc_1"),
        &server.http_url("/rc-ok"),
        Duration::from_secs(5),
    )
    .await
    .unwrap();
    assert_eq!(snap.available_count, 2);
    assert_eq!(snap.credits.len(), 2);
    assert_eq!(snap.credits[0].credit_id, "rc_early");
    assert_eq!(snap.credits[1].credit_id, "rc_late");
    assert_eq!(snap.next_expires_at, snap.credits[0].expires_at);

    // Query errors: 401 -> 503 WHAM_RESET_CREDITS_UNAUTHORIZED (ErrorPhase::Upstream), 500, bad json, transport drop, timeout
    assert!(matches!(
        fetch_wham_reset_credits_at(&pool, 11, None, "at", None, &server.http_url("/rc-401"), Duration::from_secs(5)).await.unwrap_err(),
        AppError::Api { status: 503, ref code, .. } if code == "WHAM_RESET_CREDITS_UNAUTHORIZED"
    ));
    assert!(matches!(
        fetch_wham_reset_credits_at(&pool, 11, None, "at", None, &server.http_url("/rc-500"), Duration::from_secs(5)).await.unwrap_err(),
        AppError::Api { status: 503, ref code, .. } if code == "WHAM_RESET_CREDITS_HTTP_ERROR"
    ));
    assert!(matches!(
        fetch_wham_reset_credits_at(&pool, 11, None, "at", None, &server.http_url("/rc-bad-json"), Duration::from_secs(5)).await.unwrap_err(),
        AppError::Internal(_)
    ));
    assert!(matches!(
        fetch_wham_reset_credits_at(&pool, 11, None, "at", None, &server.http_url("/drop"), Duration::from_secs(5)).await.unwrap_err(),
        AppError::Api { ref code, .. } if code == "WHAM_RESET_CREDITS_TRANSPORT_ERROR"
    ));
    assert!(matches!(
        fetch_wham_reset_credits_at(&pool, 11, None, "at", None, &server.http_url("/hang"), short_to).await.unwrap_err(),
        AppError::Api { ref code, .. } if code == "WHAM_RESET_CREDITS_TIMEOUT"
    ));

    // Consume happy path with credit_id and without credit_id
    let res = consume_wham_reset_credit_at(
        &pool,
        11,
        None,
        "at",
        Some("acct_rc_1"),
        Some("rc_early"),
        "redeem-uuid-1",
        &server.http_url("/consume-ok"),
        Duration::from_secs(5),
    )
    .await
    .unwrap();
    assert_eq!(res.credit_id, "rc_early");
    assert_eq!(res.redeem_request_id, "redeem-uuid-1");
    assert_eq!(res.code.as_deref(), Some("reset"));
    assert_eq!(res.windows_reset, Some(2));
    let sent = seen_consume_body.lock().unwrap().clone().unwrap();
    assert!(sent.contains("\"credit_id\":\"rc_early\""));
    assert!(sent.contains("\"redeem_request_id\":\"redeem-uuid-1\""));

    let res_no_id = consume_wham_reset_credit_at(
        &pool,
        11,
        None,
        "at",
        None,
        None,
        "redeem-uuid-2",
        &server.http_url("/consume-ok"),
        Duration::from_secs(5),
    )
    .await
    .unwrap();
    assert_eq!(res_no_id.credit_id, "");
    let sent2 = seen_consume_body.lock().unwrap().clone().unwrap();
    assert!(!sent2.contains("credit_id"));

    // Consume errors: 401 -> 503 WHAM_RESET_CONSUME_UNAUTHORIZED (ErrorPhase::Upstream), 500, drop, timeout
    assert!(matches!(
        consume_wham_reset_credit_at(&pool, 11, None, "at", None, Some("rc"), "r1", &server.http_url("/consume-401"), Duration::from_secs(5)).await.unwrap_err(),
        AppError::Api { status: 503, ref code, .. } if code == "WHAM_RESET_CONSUME_UNAUTHORIZED"
    ));
    assert!(matches!(
        consume_wham_reset_credit_at(&pool, 11, None, "at", None, Some("rc"), "r1", &server.http_url("/consume-500"), Duration::from_secs(5)).await.unwrap_err(),
        AppError::Api { status: 503, ref code, .. } if code == "WHAM_RESET_CONSUME_HTTP_ERROR"
    ));
    assert!(matches!(
        consume_wham_reset_credit_at(&pool, 11, None, "at", None, Some("rc"), "r1", &server.http_url("/drop"), Duration::from_secs(5)).await.unwrap_err(),
        AppError::Api { ref code, .. } if code == "WHAM_RESET_CONSUME_TRANSPORT_ERROR"
    ));
    assert!(matches!(
        consume_wham_reset_credit_at(&pool, 11, None, "at", None, Some("rc"), "r1", &server.http_url("/hang"), short_to).await.unwrap_err(),
        AppError::Api { ref code, .. } if code == "WHAM_RESET_CONSUME_TIMEOUT"
    ));

    // M5 + n6: generic `count` does not override filtered `credits` array, and non-positive / float-string timestamps handled safely
    assert!(parse_upstream_timestamp(Some(&json!(0))).is_none());
    assert!(parse_upstream_timestamp(Some(&json!(-10))).is_none());
    assert!(parse_upstream_timestamp(Some(&json!("0"))).is_none());
    assert!(parse_upstream_timestamp(Some(&json!("1790000000.5"))).is_some());

    let edge_server = spawn_mock_http_server(|req| {
        let p = req.path.split('?').next().unwrap_or("");
        match p {
            "/rc-generic-count" => MockHttpAction::Respond {
                status: 200,
                headers: vec![],
                body: json!({
                    "count": 3,
                    "credits": [
                        { "credit_id": "c1", "status": "consumed", "expires_at": "0" },
                        { "credit_id": "c2", "status": "expired", "expires_at": -5 }
                    ]
                })
                .to_string()
                .into_bytes(),
            },
            "/rc-count-only" => MockHttpAction::Respond {
                status: 200,
                headers: vec![],
                body: json!({ "count": 4 }).to_string().into_bytes(),
            },
            _ => MockHttpAction::Respond {
                status: 404,
                headers: vec![],
                body: b"{}".to_vec(),
            },
        }
    })
    .await;
    let snap_gen = fetch_wham_reset_credits_at(
        &pool,
        12,
        None,
        "at",
        None,
        &edge_server.http_url("/rc-generic-count"),
        Duration::from_secs(5),
    )
    .await
    .unwrap();
    assert_eq!(snap_gen.available_count, 0);
    assert!(snap_gen.credits.is_empty());

    let snap_cnt = fetch_wham_reset_credits_at(
        &pool,
        12,
        None,
        "at",
        None,
        &edge_server.http_url("/rc-count-only"),
        Duration::from_secs(5),
    )
    .await
    .unwrap();
    assert_eq!(snap_cnt.available_count, 4);
}

#[tokio::test]
async fn test_wham_with_policy_propagates_custom_codex_client_headers_across_all_4_endpoints() {
    let captured: Arc<Mutex<HashMap<String, HashMap<String, String>>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let captured_srv = captured.clone();

    let server = spawn_mock_http_server(move |req| {
        let path = req.path.split('?').next().unwrap_or("").to_string();
        captured_srv
            .lock()
            .unwrap()
            .insert(path.clone(), req.headers.clone());
        match path.as_str() {
            "/usage" => MockHttpAction::Respond {
                status: 200,
                headers: vec![],
                body: json!({"plan_type": "pro"}).to_string().into_bytes(),
            },
            "/credits" => MockHttpAction::Respond {
                status: 200,
                headers: vec![],
                body: json!({"available_count": 1, "credits": []})
                    .to_string()
                    .into_bytes(),
            },
            "/consume" => MockHttpAction::Respond {
                status: 200,
                headers: vec![],
                body: json!({"code": "reset", "windows_reset": 1})
                    .to_string()
                    .into_bytes(),
            },
            "/sub" => MockHttpAction::Respond {
                status: 200,
                headers: vec![],
                body: json!({"plan_type": "plus"}).to_string().into_bytes(),
            },
            _ => MockHttpAction::Respond {
                status: 404,
                headers: vec![],
                body: b"{}".to_vec(),
            },
        }
    })
    .await;

    let pool = UpstreamClientPool::new();
    let to = Duration::from_secs(5);
    let custom_policy = CodexClientPolicy {
        canonical_client_version: "0.242.0".into(),
        canonical_originator: "codex_cli_custom".into(),
        ..Default::default()
    };

    let _ = fetch_wham_usage_at_with_policy(
        &pool,
        31,
        None,
        "dummy-tok",
        Some("cid_31"),
        &server.http_url("/usage"),
        to,
        Some(&custom_policy),
    )
    .await
    .unwrap();
    let _ = fetch_wham_reset_credits_at_with_policy(
        &pool,
        31,
        None,
        "dummy-tok",
        Some("cid_31"),
        &server.http_url("/credits"),
        to,
        Some(&custom_policy),
    )
    .await
    .unwrap();
    let _ = consume_wham_reset_credit_at_with_policy(
        &pool,
        31,
        None,
        "dummy-tok",
        Some("cid_31"),
        Some("rc_31"),
        "redeem-31",
        &server.http_url("/consume"),
        to,
        Some(&custom_policy),
    )
    .await
    .unwrap();
    let (plan, _) = fetch_subscription_expiry_at_with_policy(
        &pool,
        31,
        None,
        "dummy-tok",
        Some("cid_31"),
        &server.http_url("/sub"),
        to,
        Some(&custom_policy),
    )
    .await
    .unwrap();
    assert_eq!(plan.as_deref(), Some("plus"));

    let expected_ua = "codex_cli_custom/0.242.0 (Ubuntu 22.04; x86_64) xterm-256color";
    {
        let cap = captured.lock().unwrap();
        for path in ["/usage", "/credits", "/consume", "/sub"] {
            let hdrs = cap
                .get(path)
                .unwrap_or_else(|| panic!("missing captured headers for {path}"));
            assert_eq!(
                hdrs.get("version").map(String::as_str),
                Some("0.242.0"),
                "path={path}"
            );
            assert_eq!(
                hdrs.get("originator").map(String::as_str),
                Some("codex_cli_custom"),
                "path={path}"
            );
            assert_eq!(
                hdrs.get("user-agent").map(String::as_str),
                Some(expected_ua),
                "path={path}"
            );
        }
    }

    // Exercise public non-`_at` `*_with_policy` wrappers via invalid proxy (zero external traffic)
    let bad_proxy = mk_test_proxy(98, "http", "bad host\r\n", -1, None, None);
    assert!(
        fetch_wham_usage_with_policy(&pool, 32, Some(&bad_proxy), "t", None, Some(&custom_policy))
            .await
            .is_err()
    );
    assert!(
        fetch_wham_reset_credits_with_policy(
            &pool,
            32,
            Some(&bad_proxy),
            "t",
            None,
            Some(&custom_policy),
        )
        .await
        .is_err()
    );
    assert!(
        consume_wham_reset_credit_with_policy(
            &pool,
            32,
            Some(&bad_proxy),
            "t",
            None,
            Some("rc_1"),
            "req_1",
            Some(&custom_policy),
        )
        .await
        .is_err()
    );
    assert!(
        fetch_subscription_expiry_with_policy(
            &pool,
            32,
            Some(&bad_proxy),
            "t",
            None,
            Some(&custom_policy),
        )
        .await
        .is_err()
    );
}

#[tokio::test]
async fn test_oauth_and_wham_profile_headers_refresh_reason_and_infra_cookies() {
    assert_eq!(OAuthRefreshReason::ProactiveExpiry.as_str(), "proactive_expiry");
    assert_eq!(
        OAuthRefreshReason::UnauthorizedRecovery.as_str(),
        "unauthorized_recovery"
    );
    assert_eq!(OAuthRefreshReason::Scheduled.as_str(), "scheduled");
    assert_eq!(OAuthRefreshReason::Forced.as_str(), "forced");

    // PKCE originator customization & blank fallback
    let pkce_custom = generate_pkce_auth_url_with_originator(None, Some("  my_codex_origin  "));
    let parsed_c = url::Url::parse(&pkce_custom.auth_url).unwrap();
    let qs_c: HashMap<String, String> = parsed_c.query_pairs().into_owned().collect();
    assert_eq!(qs_c.get("originator").map(String::as_str), Some("my_codex_origin"));
    let pkce_blank = generate_pkce_auth_url_with_originator(None, Some("   "));
    let parsed_b = url::Url::parse(&pkce_blank.auth_url).unwrap();
    let qs_b: HashMap<String, String> = parsed_b.query_pairs().into_owned().collect();
    assert_eq!(qs_b.get("originator").map(String::as_str), Some("codex_cli_rs"));

    // Profile-aware header helper: valid profile vs invalid fallback
    let policy = CodexClientPolicy {
        canonical_client_version: "0.300.0".into(),
        canonical_originator: "codex_cli_rs".into(),
        ..Default::default()
    };
    let custom_os = "(Mac OS 15.3.0; arm64) Ghostty";
    let h_prof = build_codex_oauth_client_headers_for_profile(Some(&policy), Some(custom_os));
    assert_eq!(
        h_prof[2],
        ("User-Agent", format!("codex_cli_rs/0.300.0 {custom_os}"))
    );
    let h_bad_prof =
        build_codex_oauth_client_headers_for_profile(Some(&policy), Some("bad\r\nprofile"));
    assert_eq!(
        h_bad_prof[2],
        (
            "User-Agent",
            format!("codex_cli_rs/0.300.0 {DEFAULT_CODEX_OS_PROFILE}")
        )
    );

    let captured_hdrs: Arc<Mutex<HashMap<String, HashMap<String, String>>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let captured_bodies: Arc<Mutex<HashMap<String, String>>> = Arc::new(Mutex::new(HashMap::new()));
    let ch_srv = captured_hdrs.clone();
    let cb_srv = captured_bodies.clone();

    let server = spawn_mock_http_server(move |req| {
        let path = req.path.split('?').next().unwrap_or("").to_string();
        ch_srv.lock().unwrap().insert(path.clone(), req.headers.clone());
        cb_srv
            .lock()
            .unwrap()
            .insert(path.clone(), String::from_utf8_lossy(&req.body).into_owned());
        match path.as_str() {
            "/oauth-exchange" | "/oauth-refresh" => MockHttpAction::Respond {
                status: 200,
                headers: vec![("Content-Type".into(), "application/json".into())],
                body: json!({
                    "access_token": "at_p",
                    "refresh_token": "rt_p",
                    "expires_in": 3600
                })
                .to_string()
                .into_bytes(),
            },
            "/wham-usage" => MockHttpAction::Respond {
                status: 200,
                headers: vec![
                    ("Set-Cookie".into(), "__cf_bm=bm_val_1; Max-Age=300".into()),
                    ("Set-Cookie".into(), "session_secret=NEVER_STORE; Max-Age=300".into()),
                ],
                body: json!({"plan_type": "pro"}).to_string().into_bytes(),
            },
            "/wham-credits" => MockHttpAction::Respond {
                status: 200,
                headers: vec![("Set-Cookie".into(), "__oailb=lb_val_1; Max-Age=300".into())],
                body: json!({"available_count": 0, "credits": []})
                    .to_string()
                    .into_bytes(),
            },
            "/wham-consume" => MockHttpAction::Respond {
                status: 200,
                headers: vec![],
                body: json!({"code": "ok", "windows_reset": 1})
                    .to_string()
                    .into_bytes(),
            },
            "/wham-sub" => MockHttpAction::Respond {
                status: 200,
                headers: vec![],
                body: json!({"plan_type": "team"}).to_string().into_bytes(),
            },
            _ => MockHttpAction::Respond {
                status: 404,
                headers: vec![],
                body: b"{}".to_vec(),
            },
        }
    })
    .await;

    let pool = UpstreamClientPool::new();
    let to = Duration::from_secs(5);
    let expected_ua = format!("codex_cli_rs/0.300.0 {custom_os}");

    // 1. OAuth exchange & refresh send matching UA/originator/version/Accept and refresh_reason
    let _ = exchange_oauth_code_at_with_policy(
        &pool,
        41,
        None,
        "code_1",
        "verifier_1",
        OPENAI_OAUTH_DEFAULT_REDIRECT_URI,
        &server.http_url("/oauth-exchange"),
        to,
        Some(&policy),
        Some(custom_os),
    )
    .await
    .unwrap();
    let _ = refresh_oauth_token_at_with_policy(
        &pool,
        41,
        None,
        "rt_1",
        &server.http_url("/oauth-refresh"),
        to,
        Some(&policy),
        Some(custom_os),
        OAuthRefreshReason::ProactiveExpiry,
    )
    .await
    .unwrap();

    // 2. WHAM endpoints propagate os_profile AND record/replay allowlisted infra cookies
    let _ = fetch_wham_usage_at_with_profile(
        &pool,
        41,
        None,
        "at",
        Some("cid"),
        &server.http_url("/wham-usage"),
        to,
        Some(&policy),
        Some(custom_os),
    )
    .await
    .unwrap();
    let _ = fetch_wham_reset_credits_at_with_profile(
        &pool,
        41,
        None,
        "at",
        Some("cid"),
        &server.http_url("/wham-credits"),
        to,
        Some(&policy),
        Some(custom_os),
    )
    .await
    .unwrap();
    let _ = consume_wham_reset_credit_at_with_profile(
        &pool,
        41,
        None,
        "at",
        Some("cid"),
        Some("rc_1"),
        "req-41",
        &server.http_url("/wham-consume"),
        to,
        Some(&policy),
        Some(custom_os),
    )
    .await
    .unwrap();
    let (plan, _) = fetch_subscription_expiry_at_with_profile(
        &pool,
        41,
        None,
        "at",
        Some("cid"),
        &server.http_url("/wham-sub"),
        to,
        Some(&policy),
        Some(custom_os),
    )
    .await
    .unwrap();
    assert_eq!(plan.as_deref(), Some("team"));

    {
        let cap = captured_hdrs.lock().unwrap();
        for path in [
            "/oauth-exchange",
            "/oauth-refresh",
            "/wham-usage",
            "/wham-credits",
            "/wham-consume",
            "/wham-sub",
        ] {
            let h = cap.get(path).unwrap();
            assert_eq!(h.get("version").map(String::as_str), Some("0.300.0"), "path={path}");
            assert_eq!(
                h.get("originator").map(String::as_str),
                Some("codex_cli_rs"),
                "path={path}"
            );
            assert_eq!(
                h.get("user-agent").map(String::as_str),
                Some(expected_ua.as_str()),
                "path={path}"
            );
            assert_eq!(
                h.get("accept").map(String::as_str),
                Some("application/json"),
                "path={path}"
            );
        }
        assert_eq!(
            cap["/wham-credits"].get("cookie").map(String::as_str),
            Some("__cf_bm=bm_val_1")
        );
        assert_eq!(
            cap["/wham-consume"].get("cookie").map(String::as_str),
            Some("__cf_bm=bm_val_1; __oailb=lb_val_1")
        );
        assert_eq!(
            cap["/wham-sub"].get("cookie").map(String::as_str),
            Some("__cf_bm=bm_val_1; __oailb=lb_val_1")
        );
        // Ensure forbidden session cookie was never replayed
        assert!(!cap["/wham-sub"]["cookie"].contains("session_secret"));
    }
    {
        let body_json: serde_json::Value =
            serde_json::from_str(&captured_bodies.lock().unwrap()["/oauth-refresh"]).unwrap();
        assert_eq!(body_json["refresh_reason"], "proactive_expiry");
        assert_eq!(body_json["grant_type"], "refresh_token");
        assert_eq!(body_json["scope"], "openid profile email offline_access");
    }

    // Exercise public non-`_at` wrappers with invalid proxy (no external network traffic)
    let bad_proxy = mk_test_proxy(97, "http", "bad host\r\n", -1, None, None);
    assert!(
        exchange_oauth_code_with_policy(
            &pool,
            42,
            Some(&bad_proxy),
            "c",
            "v",
            OPENAI_OAUTH_DEFAULT_REDIRECT_URI,
            Some(&policy),
            Some(custom_os),
        )
        .await
        .is_err()
    );
    assert!(
        refresh_oauth_token_with_policy(
            &pool,
            42,
            Some(&bad_proxy),
            "rt",
            Some(&policy),
            Some(custom_os),
            OAuthRefreshReason::Scheduled,
        )
        .await
        .is_err()
    );
    assert!(
        fetch_wham_usage_with_profile(&pool, 42, Some(&bad_proxy), "t", None, Some(&policy), Some(custom_os))
            .await
            .is_err()
    );
    assert!(
        fetch_wham_reset_credits_with_profile(&pool, 42, Some(&bad_proxy), "t", None, Some(&policy), Some(custom_os))
            .await
            .is_err()
    );
    assert!(
        consume_wham_reset_credit_with_profile(
            &pool,
            42,
            Some(&bad_proxy),
            "t",
            None,
            Some("rc_1"),
            "req_1",
            Some(&policy),
            Some(custom_os),
        )
        .await
        .is_err()
    );
    assert!(
        fetch_subscription_expiry_with_profile(
            &pool,
            42,
            Some(&bad_proxy),
            "t",
            None,
            Some(&policy),
            Some(custom_os),
        )
        .await
        .is_err()
    );
}
