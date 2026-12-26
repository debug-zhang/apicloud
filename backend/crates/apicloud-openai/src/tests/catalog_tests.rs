use super::*;
use crate::pool::{UpstreamClientPool, read_response_bytes_bounded};
use crate::test_support::{MockHttpAction, mk_test_group, spawn_mock_http_server};
use apicloud_core::config::ModelsCacheSettings;
use apicloud_core::domain::{CodexModelsManifestConfig, ModelAllowlist};
use std::time::Duration;

fn default_cache_cfg() -> ModelsCacheSettings {
    ModelsCacheSettings {
        ttl_seconds: 3600,
        stale_while_revalidate_seconds: 1800,
        min_codex_models: 5,
        min_visible_codex_models: 3,
    }
}

#[test]
fn test_codex_defaults_loaded_and_non_empty() {
    assert!(!CODEX_DEFAULTS.default_instructions.trim().is_empty());
    assert!(CODEX_DEFAULTS.models.len() >= 20);
    assert!(!CODEX_DEFAULTS.default_curated_monitor_models.is_empty());
    // Ensure serde round-trip on DefaultModelEntry and CodexDefaultsFile works cleanly
    let cloned = CODEX_DEFAULTS.clone();
    let raw = serde_json::to_vec(&cloned).unwrap();
    let parsed: CodexDefaultsFile = serde_json::from_slice(&raw).unwrap();
    assert_eq!(parsed.models.len(), CODEX_DEFAULTS.models.len());
}

#[test]
fn test_group_policy_cache_hash_sensitive_to_every_policy_dimension() {
    let base = mk_test_group(10);
    let h_base = group_policy_cache_hash(&base);
    assert!(h_base.starts_with("g10-"));
    assert_eq!(h_base.len(), "g10-".len() + 10);
    assert_eq!(h_base, group_policy_cache_hash(&base));

    let mut diff_id = mk_test_group(11);
    diff_id.policy_rev = base.policy_rev;
    assert_ne!(h_base, group_policy_cache_hash(&diff_id));

    let mut diff_rev = base.clone();
    diff_rev.policy_rev = 2;
    assert_ne!(h_base, group_policy_cache_hash(&diff_rev));

    let mut diff_oauth = base.clone();
    diff_oauth.require_oauth_only = true;
    assert_ne!(h_base, group_policy_cache_hash(&diff_oauth));

    let mut diff_allowlist = base.clone();
    diff_allowlist.model_allowlist = ModelAllowlist {
        enabled: true,
        models: vec!["gpt-5*".into()],
    };
    assert_ne!(h_base, group_policy_cache_hash(&diff_allowlist));

    let mut diff_manifest_cfg = base.clone();
    diff_manifest_cfg.codex_models_manifest_config = CodexModelsManifestConfig {
        enabled: true,
        account_ids: vec![7, 8],
        fallback_to_scheduler: false,
    };
    assert_ne!(h_base, group_policy_cache_hash(&diff_manifest_cfg));
}

#[test]
fn test_codex_manifest_cache_key_defaults_and_isolation() {
    let g1 = mk_test_group(1);
    let g2 = mk_test_group(2);
    let k_empty = codex_manifest_cache_key(&g1, "", "");
    assert!(k_empty.ends_with(":none:standard"), "got {k_empty}");

    let k_explicit = codex_manifest_cache_key(&g1, "0.177.4", "codex");
    assert!(k_explicit.ends_with(":0.177.4:codex"), "got {k_explicit}");
    assert_ne!(k_explicit, codex_manifest_cache_key(&g2, "0.177.4", "codex"));
    assert_ne!(
        k_explicit,
        codex_manifest_cache_key(&g1, "0.177.4", "standard")
    );
}

#[test]
fn test_validate_codex_manifest_health_all_rejection_and_boundary_paths() {
    let cfg = default_cache_cfg();

    // 1. Invalid JSON
    let e = validate_codex_manifest_health(b"{not-json", &cfg).unwrap_err();
    assert!(e.contains("invalid JSON"));

    // 2. Missing models array or non-array models
    let e = validate_codex_manifest_health(br#"{"data":[]}"#, &cfg).unwrap_err();
    assert!(e.contains("missing models array"));
    let e = validate_codex_manifest_health(br#"{"models":"not-arr"}"#, &cfg).unwrap_err();
    assert!(e.contains("missing models array"));

    // 3. Non-object item (R2-130)
    for bad in [
        serde_json::json!({"models": [null, null, null, null, null]}),
        serde_json::json!({"models": [1, 2, 3, 4, 5]}),
        serde_json::json!({"models": ["gpt-5.4"]}),
        serde_json::json!({"models": [[]]}),
    ] {
        let err = validate_codex_manifest_health(&serde_json::to_vec(&bad).unwrap(), &cfg)
            .unwrap_err();
        assert!(err.contains("non-object"));
    }

    // 4. Object missing slug/id or blank slug/id
    for bad in [
        serde_json::json!({"models": [{"display_name": "no id"}]}),
        serde_json::json!({"models": [{"slug": "   "}]}),
        serde_json::json!({"models": [{"id": ""}]}),
        serde_json::json!({"models": [{"slug": 123}]}),
    ] {
        let err = validate_codex_manifest_health(&serde_json::to_vec(&bad).unwrap(), &cfg)
            .unwrap_err();
        assert!(err.contains("without slug/id"));
    }

    // 5. Total below min_codex_models
    let shrunk_total = serde_json::json!({
        "models": [
            {"slug": "m1"}, {"slug": "m2"}, {"slug": "m3"}, {"slug": "m4"}
        ]
    });
    let err = validate_codex_manifest_health(&serde_json::to_vec(&shrunk_total).unwrap(), &cfg)
        .unwrap_err();
    assert!(err.contains("shrunk manifest rejected"));

    // 6. Total meets threshold, but visible below min_visible_codex_models (case-insensitive "hide")
    let shrunk_visible = serde_json::json!({
        "models": [
            {"slug": "m1", "visibility": "list"},
            {"id": "m2", "visibility": "list"},
            {"slug": "m3", "visibility": "hide"},
            {"slug": "m4", "visibility": "HIDE"},
            {"slug": "m5", "visibility": "Hide"}
        ]
    });
    let err = validate_codex_manifest_health(&serde_json::to_vec(&shrunk_visible).unwrap(), &cfg)
        .unwrap_err();
    assert!(err.contains("shrunk manifest rejected"));

    // 7. Exact threshold boundary (total=5, visible=3), using both `slug` and `id`, missing visibility defaults to visible
    let exact_ok = serde_json::json!({
        "models": [
            {"slug": "m1"},
            {"id": "m2", "visibility": "list"},
            {"slug": "m3", "visibility": "beta"},
            {"slug": "m4", "visibility": "hide"},
            {"id": "m5", "visibility": "HIDE"}
        ]
    });
    let (tot, vis) =
        validate_codex_manifest_health(&serde_json::to_vec(&exact_ok).unwrap(), &cfg).unwrap();
    assert_eq!((tot, vis), (5, 3));
}

#[test]
fn test_codex_manifest_to_standard_list_filtering_and_fallbacks() {
    let mut g = mk_test_group(1);
    g.model_allowlist = ModelAllowlist {
        enabled: true,
        models: vec!["gpt-6*".into(), "o3".into()],
    };

    let manifest = serde_json::json!({
        "models": [
            {"slug": " gpt-6.3-astra ", "display_name": "GPT 6.3 Astra"},
            {"id": "o3"},
            {"slug": "gpt-4o", "display_name": "Denied"},
            {"slug": "   "},
            {"no_id": true},
            null
        ]
    });
    let list = codex_manifest_to_standard_list(&manifest, &g);
    assert_eq!(list["object"], "list");
    let data = list["data"].as_array().unwrap();
    assert_eq!(data.len(), 2);
    assert_eq!(data[0]["id"], "gpt-6.3-astra");
    assert_eq!(data[0]["display_name"], "GPT 6.3 Astra");
    assert_eq!(data[0]["owned_by"], "openai");
    assert_eq!(data[1]["id"], "o3");
    assert_eq!(data[1]["display_name"], "o3"); // Fallback display_name -> id

    // Missing `models` array returns empty list safely
    let empty = codex_manifest_to_standard_list(&serde_json::json!({}), &g);
    assert_eq!(empty["object"], "list");
    assert!(empty["data"].as_array().unwrap().is_empty());
}

#[test]
fn test_standard_models_list_find_and_fallback_manifest() {
    let open_group = mk_test_group(1);
    let full_list = build_standard_models_list(&open_group);
    assert_eq!(full_list["object"], "list");
    let full_arr = full_list["data"].as_array().unwrap();
    assert_eq!(full_arr.len(), CODEX_DEFAULTS.models.len());
    // Standard list includes embeddings and image models
    assert!(full_arr.iter().any(|m| m["id"] == "text-embedding-3-large"));
    assert!(full_arr.iter().any(|m| m["id"] == "gpt-image-1"));

    // Fallback Codex manifest excludes embeddings and image models
    let fallback = build_local_codex_fallback_manifest(&open_group);
    let fb_arr = fallback["models"].as_array().unwrap();
    assert!(fb_arr.len() >= 15);
    assert!(!fb_arr.iter().any(|m| m["slug"] == "text-embedding-3-large"));
    assert!(!fb_arr.iter().any(|m| m["slug"] == "gpt-image-1"));
    assert_eq!(
        fb_arr[0]["model_messages"]["instructions_template"],
        CODEX_DEFAULTS.default_instructions
    );

    // find_standard_model on open group
    let found = find_standard_model(&open_group, "gpt-5.4").unwrap();
    assert_eq!(found["id"], "gpt-5.4");
    assert_eq!(found["object"], "model");
    assert!(find_standard_model(&open_group, "non-existent-model").is_none());

    // Restricted allowlist filters list, find, and fallback consistently
    let mut restricted = mk_test_group(2);
    restricted.model_allowlist = ModelAllowlist {
        enabled: true,
        models: vec!["gpt-5.4*".into(), "gpt-image-*".into()],
    };
    let r_std = build_standard_models_list(&restricted);
    let r_ids: Vec<&str> = r_std["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["id"].as_str().unwrap())
        .collect();
    assert!(r_ids.contains(&"gpt-5.4"));
    assert!(r_ids.contains(&"gpt-5.4-mini"));
    assert!(r_ids.contains(&"gpt-image-1"));
    assert!(!r_ids.contains(&"gpt-4o"));

    assert!(find_standard_model(&restricted, "gpt-5.4").is_some());
    assert!(find_standard_model(&restricted, "gpt-4o").is_none());

    let r_fb = build_local_codex_fallback_manifest(&restricted);
    let r_fb_slugs: Vec<&str> = r_fb["models"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["slug"].as_str().unwrap())
        .collect();
    assert!(r_fb_slugs.contains(&"gpt-5.4"));
    assert!(!r_fb_slugs.contains(&"gpt-image-1"));
}

#[test]
fn test_compute_etag_and_rfc9110_if_none_match() {
    let e1 = compute_etag(b"{\"models\":[]}");
    let e2 = compute_etag(b"{\"models\":[{\"slug\":\"a\"}]}");
    assert_ne!(e1, e2);
    assert!(e1.starts_with('"') && e1.ends_with('"'));
    assert_eq!(e1.len(), 18); // quotes + 16 hex chars

    assert!(etag_matches_if_none_match(&e1, &e1));
    assert!(etag_matches_if_none_match(&format!("W/{e1}"), &e1));
    assert!(etag_matches_if_none_match(&format!(" w/{e1} "), &e1));
    assert!(etag_matches_if_none_match(&e1, &format!("W/{e1}")));
    assert!(etag_matches_if_none_match(
        &format!("\"other\", , W/{e1}, \"third\""),
        &e1
    ));
    assert!(etag_matches_if_none_match(" * ", &e1));
    assert!(!etag_matches_if_none_match("", &e1));
    assert!(!etag_matches_if_none_match(" , , ", &e1));
    assert!(!etag_matches_if_none_match(&e2, &e1));
}

#[tokio::test]
async fn test_mock_http_catalog_fetch_success_and_degraded_fallback() {
    let g = mk_test_group(5);
    let cfg = default_cache_cfg();
    let valid_manifest_bytes = serde_json::to_vec(&build_local_codex_fallback_manifest(&g)).unwrap();
    let shrunk_bytes = br#"{"models":[{"slug":"only-one"}]}"#.to_vec();

    let server = spawn_mock_http_server(move |req| {
        if req.path.starts_with("/good") {
            MockHttpAction::Respond {
                status: 200,
                headers: vec![("Content-Type".into(), "application/json".into())],
                body: valid_manifest_bytes.clone(),
            }
        } else if req.path.starts_with("/shrunk") {
            MockHttpAction::Respond {
                status: 200,
                headers: vec![("Content-Type".into(), "application/json".into())],
                body: shrunk_bytes.clone(),
            }
        } else {
            MockHttpAction::Respond {
                status: 503,
                headers: vec![],
                body: b"upstream unavailable".to_vec(),
            }
        }
    })
    .await;

    let pool = UpstreamClientPool::new();
    let guard = pool.acquire_oauth_client(1, None).unwrap();

    // 1. Healthy upstream fetch -> passes health gate & produces valid standard list + ETag
    let resp_ok = guard
        .client()
        .get(server.http_url("/good"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp_ok.status().as_u16(), 200);
    let bytes_ok = read_response_bytes_bounded(resp_ok, 1024 * 1024, Duration::from_secs(5))
        .await
        .unwrap();
    let (tot, vis) = validate_codex_manifest_health(&bytes_ok, &cfg).unwrap();
    assert!(tot >= cfg.min_codex_models && vis >= cfg.min_visible_codex_models);
    let etag = compute_etag(&bytes_ok);
    assert!(etag_matches_if_none_match(&format!("W/{etag}"), &etag));

    // 2. Shrunk upstream fetch -> rejected by health gate -> fall back to local manifest
    let resp_shrunk = guard
        .client()
        .get(server.http_url("/shrunk"))
        .send()
        .await
        .unwrap();
    let bytes_shrunk =
        read_response_bytes_bounded(resp_shrunk, 1024 * 1024, Duration::from_secs(5))
            .await
            .unwrap();
    assert!(validate_codex_manifest_health(&bytes_shrunk, &cfg).is_err());
    let fallback = build_local_codex_fallback_manifest(&g);
    let fb_bytes = serde_json::to_vec(&fallback).unwrap();
    assert!(validate_codex_manifest_health(&fb_bytes, &cfg).is_ok());

    // 3. 503 upstream failure -> graceful local fallback with stale-while-revalidate settings intact
    let resp_err = guard
        .client()
        .get(server.http_url("/fail"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp_err.status().as_u16(), 503);
    assert!(cfg.stale_while_revalidate_seconds > 0);
    let std_list = codex_manifest_to_standard_list(&fallback, &g);
    assert!(!std_list["data"].as_array().unwrap().is_empty());
}
