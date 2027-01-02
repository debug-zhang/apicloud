use apicloud_core::billing::{TokenUsage, calculate_token_cost, evaluate_peak_multiplier};
use apicloud_core::client_gate::{
    InboundClientKind, enforce_account_codex_only, enforce_gateway_client_allowlist,
    is_valid_stainless_lang,
};
use apicloud_core::config::{CodexClientPolicy, QuotaAutoPauseDefaults};
use apicloud_core::domain::{
    AccountSnapshot, ApiKeyAuthSnapshot, OpsErrorLogEvent, ProxySnapshot, UsageSettlementEvent,
};
use apicloud_core::error::{AppError, ErrorCategory, ErrorPhase};
use apicloud_core::validation::{
    business_day_midnight_epoch, business_week_monday_midnight_epoch, decimal_usd_to_micros,
    effective_calendar_usage, effective_rolling_5h_usage, local_day_start_epoch, reject_nul_bytes,
    safe_pagination,
};
use apicloud_db::repos::{
    set_account_error, set_account_overload, set_account_rate_limited,
    set_account_temp_unschedulable, update_account_codex_extra,
};
use apicloud_openai::catalog::{
    build_local_codex_fallback_manifest, build_standard_models_list, codex_manifest_cache_key,
    codex_manifest_to_standard_list, compute_etag, etag_matches_if_none_match,
    find_standard_model, group_policy_cache_hash, validate_codex_manifest_health,
};
use apicloud_openai::fingerprint::{
    CodexFingerprintIds, apply_fingerprint_body, apply_fingerprint_headers,
    effective_fingerprint_mode, resolve_account_os_profile, resolve_codex_fingerprint_ids,
};
use apicloud_openai::oauth::build_codex_oauth_client_headers_for_profile;
use apicloud_openai::pool::{proxy_config_fingerprint, read_response_bytes_bounded_tracked};
use apicloud_openai::sse::{
    FirstOutputStage, MAX_FIRST_OUTPUT_STAGE_BYTES, ResponsesToChatSseTranslator,
    SseCapacityShedRewriter, SseFrameInspector, extract_usage_from_value,
    is_active_progress_event_type, is_safety_buffering_metadata_event,
    is_semantic_delta_event_type, missing_sse_event_terminator, parse_codex_ratelimit_headers,
};
use apicloud_openai::transform::{
    chat_completions_to_responses, compress_zstd_async, derive_session_hash,
    estimate_input_tokens_safe, has_unstrippable_account_bound_reference,
    parse_and_validate_ingress, parse_unique_json_object, responses_json_to_chat_completion,
    strip_invalid_encrypted_content_in_value, transform_for_codex_oauth,
};
use apicloud_openai::upstream_error::{
    DETERMINISTIC_CONTENT_POLICY_CODES, UpstreamErrorAction, classify_upstream_error,
    extract_retry_after_from_json, is_deterministic_content_policy_code,
    is_invalid_encrypted_or_account_bound_error,
};
use apicloud_openai::ws::{
    UPSTREAM_WS_MAX_FRAME_SIZE, UPSTREAM_WS_MAX_MESSAGE_SIZE, UPSTREAM_WS_MAX_WRITE_BUFFER_SIZE,
    UpstreamWsPool, WsCheckoutAffinity, compute_handshake_compat_key,
    compute_outbound_handshake_compat_key, rewrite_capacity_shed_ws_frame, ws_close_with_timeout,
};
use apicloud_redis::cache::QuotaEntityKey;
use apicloud_redis::lua::{
    AdmitOutcome, AdmitParams, SettleParams, admit_request, settle_request,
};
use apicloud_redis::state::{
    acquire_ws_ingress_lease, check_ip_rate_limit, clear_sticky_session, get_models_manifest_cache,
    get_sticky_session, invalidate_models_manifest_l2, parse_response_owner, refresh_request_slots,
    refresh_ws_ingress_lease, release_account_concurrency_slot, release_ws_ingress_lease,
    rollback_rpm_counters, set_models_manifest_cache, set_response_owner,
};
use apicloud_scheduler::scheduler::{
    ScheduleRequest, ScheduledAccount, resolve_active_proxy_fail_closed,
};
use axum::Json;
use axum::body::Body;
use axum::extract::ws::{Message as AxumWsMsg, WebSocket as AxumWebSocket, WebSocketUpgrade};
use axum::extract::{OriginalUri, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use chrono::{Datelike, Duration, NaiveDate, Utc};
use dashmap::DashMap;
use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::{Arc, LazyLock};
use std::time::Instant;
use tokio::sync::Mutex;
use tracing::{debug, info, warn};
use uuid::Uuid;
use wreq::ws::message::Message as WreqWsMsg;

use crate::auth::{
    OptionalPeerAddr, authenticate_api_key, extract_api_key_from_headers,
    extract_real_ip_with_peer,
};
use crate::http_error::{ApiResult, AppPath, AppQuery, GatewayBytes, HttpError};
use crate::routes::public_routes::build_key_usage_payload;
use crate::state::{AppState, OAuthRefreshOutcome};

const CHATGPT_CODEX_RESPONSES_URL: &str = "https://chatgpt.com/backend-api/codex/responses";
const CHATGPT_CODEX_COMPACT_URL: &str = "https://chatgpt.com/backend-api/codex/responses/compact";
const CHATGPT_CODEX_WS_URL: &str = "wss://chatgpt.com/backend-api/codex/responses";
const CHATGPT_CODEX_MODELS_URL: &str = "https://chatgpt.com/backend-api/codex/models";
const CHATGPT_ALPHA_SEARCH_URL: &str = "https://chatgpt.com/backend-api/codex/alpha/search";

const MAX_NON_STREAM_RESPONSE_BYTES: usize = 32 * 1024 * 1024; // 32 MiB (R2-121)
const MAX_ERROR_BODY_BYTES: usize = 256 * 1024; // 256 KiB (R2-121)
const MAX_MODELS_MANIFEST_BYTES: usize = 2 * 1024 * 1024; // 2 MiB (R2-121)
const WS_WRITE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
const CLIENT_DISCONNECT_DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);
const SSE_POST_COMPLETE_DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(100);
const SSE_POST_COMPLETE_DRAIN_MAX_BYTES: usize = 512;
const AUTO_ZSTD_MIN_BYTES: usize = 16 * 1024;
const SSE_PROGRESS_COMMIT_GRACE: std::time::Duration = std::time::Duration::from_millis(1200);
const PRECOMPRESS_MIN_BYTES: usize = 1024;

const SAFE_CODEX_RESPONSE_HEADERS: &[&str] = &[
    "x-codex-turn-state",
    "x-codex-websocket-max-message-bytes",
    "x-models-etag",
    "x-model-etag",
    "x-reasoning-included",
    "openai-model",
    "x-openai-model",
];

fn build_session_cookie_affinity_scope(api_key_id: i64, sticky_hash: Option<&str>) -> String {
    if let Some(sh) = sticky_hash.map(str::trim).filter(|s| !s.is_empty()) {
        format!("k{api_key_id}:s{sh}")
    } else {
        format!("k{api_key_id}")
    }
}

fn infer_client_version_from_headers(headers: &HeaderMap, canonical_fallback: &str) -> String {
    if let Some(raw_ver) = headers
        .get("version")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return sanitize_codex_client_version(Some(raw_ver), canonical_fallback);
    }
    if let Some(ua) = headers.get(header::USER_AGENT).and_then(|v| v.to_str().ok())
        && let Some(first_tok) = ua.split_whitespace().next()
        && let Some((_, ver)) = first_tok.split_once('/')
    {
        return sanitize_codex_client_version(Some(ver), canonical_fallback);
    }
    sanitize_codex_client_version(None, canonical_fallback)
}

fn extract_l1_models_etag_and_len(raw_entry: &(String, String)) -> (String, usize) {
    if let Some(env) = decode_models_cache_envelope(&raw_entry.1) {
        (env.etag, env.body.len())
    } else {
        (raw_entry.0.clone(), raw_entry.1.len())
    }
}

/// Resolve the exact `ETag` string that this gateway served (or would serve) on `GET /models`
/// for this `(api_key_id, group_policy_hash)` so downstream `x-models-etag` matches `cached == etag`
/// without triggering 1:1 full `/models` refetches on every turn.
fn resolve_downstream_codex_models_etag(
    state: &AppState,
    snap: &ApiKeyAuthSnapshot,
    inbound_headers: &HeaderMap,
    codex_cfg: &CodexClientPolicy,
) -> Option<String> {
    let policy_hash = group_policy_cache_hash(&snap.group);
    if let Some(served) = state
        .last_served_models_etag
        .get(&(snap.api_key_id, policy_hash))
        && let Some(l1_entry) = state.models_l1.get(&served.cache_key)
        && extract_l1_models_etag_and_len(&l1_entry).0 == served.raw_etag
    {
        return Some(served.served_rep_etag);
    }

    // Fallback when this node hasn't recorded a prior `/models` response for this key:
    // only rewrite when `models_l1` has a matching manifest AND the inbound request carries
    // an explicit `Accept-Encoding` header so representation encoding is unambiguous.
    if !inbound_headers.contains_key(header::ACCEPT_ENCODING) {
        return None;
    }
    let req_ver = infer_client_version_from_headers(
        inbound_headers,
        &canonical_codex_client_version(codex_cfg),
    );
    let fallback_key = codex_manifest_cache_key(&snap.group, &req_ver, "codex");
    // `codex-rs` queries `GET /models` with `client_version_to_whole()` (e.g. `0.181.0`) while
    // sending full prerelease strings (`0.181.0-alpha.34`) on `/v1/responses`; fall back to the
    // stripped whole version when the prerelease key is absent from `models_l1`.
    let l1_entry = state.models_l1.get(&fallback_key).or_else(|| {
        let (whole_ver, _) = req_ver.split_once('-')?;
        if whole_ver.is_empty() {
            return None;
        }
        let whole_key = codex_manifest_cache_key(&snap.group, whole_ver, "codex");
        state.models_l1.get(&whole_key)
    })?;
    let (l1_etag, body_len) = extract_l1_models_etag_and_len(&l1_entry);
    let enc = if body_len >= PRECOMPRESS_MIN_BYTES {
        negotiate_precompressed_encoding(inbound_headers)
    } else {
        None
    };
    Some(representation_etag(&l1_etag, enc))
}

fn align_downstream_codex_models_etag_headers(
    state: &AppState,
    snap: &ApiKeyAuthSnapshot,
    inbound_headers: &HeaderMap,
    dst: &mut HeaderMap,
) {
    // Only rewrite catalog-level plural `x-models-etag` (`EtagHint::Catalog`); preserve standalone
    // per-model singular `x-model-etag` (`EtagHint::Model`) untouched.
    if !dst.contains_key("x-models-etag") {
        return;
    }
    let settings = state.settings.load();
    if let Some(aligned) =
        resolve_downstream_codex_models_etag(state, snap, inbound_headers, &settings.codex_client)
        && let Ok(hv) = HeaderValue::from_str(&aligned)
    {
        dst.insert(header::HeaderName::from_static("x-models-etag"), hv);
        dst.remove("x-model-etag");
    }
}

const MAX_WS_LIMIT_FAMILY_NAME_LEN: usize = 48;

fn is_valid_ws_limit_token(s: &str, max_len: usize) -> bool {
    !s.is_empty()
        && s.len() <= max_len
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn parse_ws_rate_limit_reset_epoch(
    val: Option<&Value>,
    min_reset_at: i64,
    max_reset_at: i64,
) -> Option<i64> {
    let v = val?;
    let epoch = if let Some(ts) = v.as_i64() {
        Some(ts)
    } else if let Some(f) = v.as_f64()
        && f.is_finite()
    {
        Some(f.round() as i64)
    } else if let Some(s) = v.as_str() {
        let trimmed = s.trim();
        trimmed.parse::<i64>().ok().or_else(|| {
            chrono::DateTime::parse_from_rfc3339(trimmed)
                .ok()
                .map(|dt| dt.timestamp())
        })
    } else {
        None
    }?;
    (epoch >= min_reset_at && epoch <= max_reset_at).then_some(epoch)
}

/// Extract an `accounts.extra` JSON delta patch from an upstream WS `"codex.rate_limits"` event
/// (matching `codex-rs/codex-api/src/rate_limits.rs` and HTTP `parse_codex_ratelimit_headers`:
/// singular `reset_at` bounded to `[now - 1d, now + 365d]`, `metered_limit_name` -> `limit_name`
/// -> `limit_id` validated against ASCII `[a-z0-9_-]{1,48}`, primary window routing by
/// `window_minutes <= 360`, `credits.balance` string/number, and delta-only `codex_extra_limits`
/// with `i64` Unix epoch `primary_reset_at`/`secondary_reset_at` so stale in-memory snapshots
/// never roll back sibling families persisted by PG second-level JSONB merge).
fn extract_codex_quota_patch_from_ws_rate_limits(
    ev: &Value,
    now_utc: chrono::DateTime<Utc>,
) -> Option<Value> {
    if ev.get("type").and_then(Value::as_str) != Some("codex.rate_limits") {
        return None;
    }
    let explicit_family = ev
        .get("metered_limit_name")
        .or_else(|| ev.get("limit_name"))
        .or_else(|| ev.get("limit_id"))
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());

    let (is_primary_family, validated_sub_family) = match explicit_family {
        None => (true, None),
        Some(f) if f == "codex" => (true, None),
        Some(f) => {
            if !is_valid_ws_limit_token(&f, MAX_WS_LIMIT_FAMILY_NAME_LEN) {
                return None;
            }
            (false, Some(f))
        }
    };

    let now_ts = now_utc.timestamp();
    let min_reset_at = now_ts.saturating_sub(86_400);
    let max_reset_at = now_ts.saturating_add(86_400 * 365);

    let parse_window = |w: Option<&Value>| -> (Option<f64>, Option<i64>, Option<i64>) {
        let Some(obj) = w.and_then(Value::as_object) else {
            return (None, None, None);
        };
        let used = obj
            .get("used_percent")
            .and_then(|v| {
                v.as_f64()
                    .or_else(|| v.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
            })
            .filter(|f| f.is_finite())
            .map(|f| f.clamp(0.0, 100.0));
        let reset = parse_ws_rate_limit_reset_epoch(
            obj.get("reset_at").or_else(|| obj.get("resets_at")),
            min_reset_at,
            max_reset_at,
        );
        let mins = obj
            .get("window_minutes")
            .and_then(Value::as_i64)
            .map(|m| m.clamp(1, 60 * 24 * 365));
        (used, reset, mins)
    };

    let rl = ev.get("rate_limits");
    let (p_used, p_reset, p_mins) = parse_window(rl.and_then(|r| r.get("primary")));
    let (s_used, s_reset, s_mins) = parse_window(rl.and_then(|r| r.get("secondary")));

    let mut patch = serde_json::Map::new();
    let now_rfc = now_utc.to_rfc3339();

    if is_primary_family {
        for (idx, (used, reset_epoch, win_min)) in [
            (p_used, p_reset, p_mins),
            (s_used, s_reset, s_mins),
        ]
        .into_iter()
        .enumerate()
        {
            if used.is_none() && reset_epoch.is_none() {
                continue;
            }
            let default_mins = if idx == 0 { 300 } else { 10_080 };
            let mins = win_min.unwrap_or(default_mins);
            let reset_rfc = reset_epoch
                .and_then(|ts| chrono::DateTime::from_timestamp(ts, 0))
                .map(|dt| dt.to_rfc3339());
            if mins <= 360 {
                if let Some(u) = used {
                    patch.insert("codex_5h_used_percent".into(), json!(u));
                }
                if let Some(r) = reset_rfc {
                    patch.insert("codex_5h_reset_at".into(), json!(r));
                }
            } else {
                if let Some(u) = used {
                    patch.insert("codex_7d_used_percent".into(), json!(u));
                }
                patch.insert("codex_7d_window_minutes".into(), json!(mins));
                if let Some(r) = reset_rfc {
                    patch.insert("codex_7d_reset_at".into(), json!(r));
                }
            }
        }
        if let Some(credits) = ev.get("credits").and_then(Value::as_object) {
            if let Some(has_c) = credits.get("has_credits").and_then(Value::as_bool) {
                patch.insert("codex_credits_has_credits".into(), json!(has_c));
            }
            if let Some(unlim) = credits.get("unlimited").and_then(Value::as_bool) {
                patch.insert("codex_credits_unlimited".into(), json!(unlim));
            }
            if let Some(bal_val) = credits.get("balance")
                && let Some(bal) = bal_val
                    .as_f64()
                    .or_else(|| bal_val.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
                && bal.is_finite()
            {
                patch.insert("codex_credits_balance".into(), json!(bal));
            }
        }
        if let Some(plan) = ev
            .get("plan_type")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty() && s.len() <= 32)
        {
            patch.insert("plan_type".into(), json!(plan));
        }
        if !patch.is_empty() {
            patch.insert("codex_usage_updated_at".into(), json!(now_rfc));
        }
    } else if let Some(family) = validated_sub_family
        && (p_used.is_some() || s_used.is_some() || p_reset.is_some() || s_reset.is_some())
    {
        let mut fam_obj = serde_json::Map::new();
        if let Some(u) = p_used {
            fam_obj.insert("primary_used_percent".into(), json!(u));
        }
        if let Some(r) = p_reset {
            fam_obj.insert("primary_reset_at".into(), json!(r));
        }
        if let Some(m) = p_mins {
            fam_obj.insert("primary_window_minutes".into(), json!(m));
        }
        if let Some(u) = s_used {
            fam_obj.insert("secondary_used_percent".into(), json!(u));
        }
        if let Some(r) = s_reset {
            fam_obj.insert("secondary_reset_at".into(), json!(r));
        }
        if let Some(m) = s_mins {
            fam_obj.insert("secondary_window_minutes".into(), json!(m));
        }
        let mut extra_obj = serde_json::Map::new();
        extra_obj.insert(family, Value::Object(fam_obj));
        patch.insert("codex_extra_limits".into(), Value::Object(extra_obj));
        patch.insert("codex_usage_updated_at".into(), json!(now_rfc));
    }

    if patch.is_empty() {
        None
    } else {
        Some(Value::Object(patch))
    }
}

fn merge_ws_rate_limits_patch(
    acc_patch: &mut Option<serde_json::Map<String, Value>>,
    ev: &Value,
    now_utc: chrono::DateTime<Utc>,
) {
    let Some(Value::Object(next_patch)) =
        extract_codex_quota_patch_from_ws_rate_limits(ev, now_utc)
    else {
        return;
    };

    let target = acc_patch.get_or_insert_with(serde_json::Map::new);
    for (k, v) in next_patch {
        if k == "codex_extra_limits"
            && let Value::Object(new_fams) = v
        {
            let mut fam_map: std::collections::BTreeMap<String, Value> = target
                .get("codex_extra_limits")
                .and_then(Value::as_object)
                .map(|obj| obj.iter().map(|(fk, fv)| (fk.clone(), fv.clone())).collect())
                .unwrap_or_default();
            for (fk, fv) in new_fams {
                fam_map.insert(fk, fv);
            }
            while fam_map.len() > 8 {
                if let Some(last_key) = fam_map.keys().next_back().cloned() {
                    fam_map.remove(&last_key);
                } else {
                    break;
                }
            }
            let extra_obj: serde_json::Map<String, Value> = fam_map.into_iter().collect();
            target.insert("codex_extra_limits".into(), Value::Object(extra_obj));
        } else {
            target.insert(k, v);
        }
    }
}

fn persist_codex_quota_patch_async_if_allowed(
    state: &AppState,
    acc: &AccountSnapshot,
    quota_cfg: &QuotaAutoPauseDefaults,
    patch: Value,
) {
    let now_utc = Utc::now();
    let decision = should_persist_codex_quota_patch(&acc.extra, &patch, quota_cfg, now_utc);
    let should_broadcast = decision != QuotaPersistDecision::PersistQuiet;
    if allow_codex_quota_persist_for_patch(
        &state.node_id,
        acc.id,
        &acc.extra,
        &patch,
        decision,
        now_utc,
        Instant::now(),
    ) {
        let st_patch = state.clone();
        let aid = acc.id;
        tokio::spawn(async move {
            if update_account_codex_extra(&st_patch.db, aid, patch, None)
                .await
                .is_ok()
                && should_broadcast
            {
                st_patch.trigger_scheduler_reload_and_broadcast();
            }
        });
    }
}

/// Process a WS `"response.metadata"` / `"codex.response.metadata"` frame case-insensitively:
/// records `x-codex-turn-state` provenance, feeds catalog-level plural `x-models-etag` into
/// passive refresh, and rewrites the downstream JSON `headers` with the gateway's exact
/// served `ETag` when available (preserving standalone per-model `x-model-etag` untouched).
/// Returns `true` if `ev` was mutated and must be re-serialized.
#[allow(clippy::too_many_arguments)]
fn process_and_rewrite_ws_metadata_headers(
    state: &AppState,
    snap: &ApiKeyAuthSnapshot,
    acc_id: i64,
    client_kind: InboundClientKind,
    inbound_headers: &HeaderMap,
    turn_sticky_hash: Option<&str>,
    ev: &mut Value,
) -> bool {
    let Some(hdr_obj) = ev.get_mut("headers").and_then(Value::as_object_mut) else {
        return false;
    };
    let mut saw_turn_state = false;
    let mut observed_models_etag: Option<String> = None;
    let mut etag_keys: Vec<String> = Vec::new();

    for (k, v) in hdr_obj.iter() {
        let val_str = v.as_str().map(str::trim).filter(|s| !s.is_empty());
        if k.eq_ignore_ascii_case("x-codex-turn-state") && val_str.is_some() {
            saw_turn_state = true;
        } else if k.eq_ignore_ascii_case("x-models-etag") {
            etag_keys.push(k.clone());
            if let Some(s) = val_str {
                observed_models_etag = Some(s.to_string());
            }
        } else if k.eq_ignore_ascii_case("x-model-etag") {
            etag_keys.push(k.clone());
        }
    }

    if saw_turn_state {
        record_turn_state_provenance(state, snap.api_key_id, turn_sticky_hash, acc_id);
    }

    let mut mutated = false;
    if let Some(raw_etag) = observed_models_etag {
        let mut synthetic_up = HeaderMap::new();
        if let Ok(hv) = HeaderValue::from_str(&raw_etag) {
            synthetic_up.insert(header::HeaderName::from_static("x-models-etag"), hv);
            observe_codex_models_etag_hint(
                state,
                &snap.group,
                client_kind,
                inbound_headers,
                &synthetic_up,
            );
        }
        let settings = state.settings.load();
        if let Some(aligned) = resolve_downstream_codex_models_etag(
            state,
            snap,
            inbound_headers,
            &settings.codex_client,
        ) {
            for k in &etag_keys {
                hdr_obj.remove(k);
            }
            hdr_obj.insert("x-models-etag".into(), Value::String(aligned));
            mutated = true;
        }
    }
    mutated
}

fn forward_safe_codex_response_headers(src: &HeaderMap, dst: &mut HeaderMap) {
    for &name in SAFE_CODEX_RESPONSE_HEADERS {
        if let Some(val) = src
            .get_all(name)
            .iter()
            .find(|v| !v.as_bytes().iter().all(|b| b.is_ascii_whitespace()))
        {
            dst.insert(header::HeaderName::from_static(name), val.clone());
        }
    }
}

fn compute_failover_wall_budget(first_output_timeout_seconds: u64) -> std::time::Duration {
    std::time::Duration::from_secs(
        first_output_timeout_seconds
            .max(5)
            .saturating_add(45)
            .clamp(90, 120),
    )
}

fn should_commit_sse_on_stage_timeout(
    use_slow_reasoning_commit: bool,
    saw_safety_buffering: bool,
    saw_progress_commit: bool,
    attempt: usize,
    staged_event_count: u32,
    first_output_timeout_switches: u32,
) -> bool {
    let hop2_already_started =
        attempt > 0 && staged_event_count > 0 && first_output_timeout_switches >= 1;
    use_slow_reasoning_commit
        || saw_safety_buffering
        || saw_progress_commit
        || hop2_already_started
}

fn try_strip_encrypted_for_retry(working_val: &mut Value, err_lower: &str) -> bool {
    if err_lower.contains("account-bound history")
        && has_unstrippable_account_bound_reference(working_val)
    {
        return false;
    }
    let mut candidate = working_val.clone();
    let removed = strip_invalid_encrypted_content_in_value(&mut candidate);
    if candidate
        .get("input")
        .and_then(Value::as_array)
        .is_some_and(|a| a.is_empty())
    {
        return false;
    }
    if removed > 0 && !has_unstrippable_account_bound_reference(&candidate) {
        *working_val = candidate;
        return true;
    }
    false
}

fn should_retry_zstd_uncompressed(
    use_zstd: bool,
    zstd_fallback_retried: bool,
    attempt: usize,
    status: u16,
    err_lower: &str,
) -> bool {
    use_zstd
        && !zstd_fallback_retried
        && attempt + 1 < 4
        && (status == 415
            || (status == 400
                && (err_lower.contains("zstd")
                    || err_lower.contains("content-encoding")
                    || err_lower.contains("content encoding")
                    || err_lower.contains("unsupported encoding")
                    || err_lower.contains("decompress")
                    || err_lower.contains("invalid_json")
                    || err_lower.contains("invalid json")
                    || err_lower.contains("malformed json")
                    || err_lower.contains("could not parse"))))
}

/// Pre-buffer middleware rejecting unauthenticated, forbidden, or over-budget POST payloads
/// BEFORE Axum buffers large bodies into heap memory (R2-004).
pub async fn gateway_pre_auth_middleware(
    State(state): State<AppState>,
    OptionalPeerAddr(peer): OptionalPeerAddr,
    req: Request,
    next: Next,
) -> Response {
    let path = req.uri().path();
    // Exempt intentionally blocked Anthropic endpoints and silent Codex telemetry endpoint
    if matches!(
        path,
        "/v1/messages"
            | "/messages"
            | "/v1/messages/count_tokens"
            | "/messages/count_tokens"
            | "/v1/analytics/codex/turn-costs"
    ) {
        return next.run(req).await;
    }

    let settings = state.settings.load();
    if let Err(e) = check_inbound_client_gate(req.headers(), &settings.codex_client) {
        return HttpError(e).into_response();
    }

    if let Err(e) = authenticate_gateway_key(&state, req.headers(), peer, true).await {
        return HttpError(e).into_response();
    }

    if *req.method() == Method::POST {
        if let Err(e) = parse_inbound_content_encoding(req.headers()) {
            return HttpError(e).into_response();
        }
        if let Some(cl) = req
            .headers()
            .get(header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<usize>().ok())
            && cl > state.cfg.max_body_size_bytes
        {
            return HttpError(AppError::payload_too_large(
                "PAYLOAD_TOO_LARGE",
                "Request body exceeds maximum allowed size",
            ))
            .into_response();
        }
    }

    next.run(req).await
}

/// Sanitize a URL for safe debug logging by stripping any embedded userinfo and query parameters (R2-202).
fn redact_url_for_log(raw: &str) -> String {
    if let Ok(mut u) = url::Url::parse(raw) {
        let _ = u.set_username("");
        let _ = u.set_password(None);
        u.set_query(None);
        u.set_fragment(None);
        u.to_string()
    } else {
        "<invalid-url>".to_string()
    }
}

/// Convert an HTTP/HTTPS upstream `base_url` to a WS/WSS responses endpoint cleanly using `url::Url` (R2-241).
fn build_apikey_ws_url(base_url: &str) -> Result<String, AppError> {
    let mut parsed = url::Url::parse(base_url.trim()).map_err(|_| {
        AppError::service_unavailable(
            ErrorPhase::Upstream,
            "INVALID_UPSTREAM_BASE_URL",
            "Configured upstream base_url is invalid",
            Some(10),
        )
    })?;
    let ws_scheme = match parsed.scheme().to_ascii_lowercase().as_str() {
        "https" | "wss" => "wss",
        "http" | "ws" => "ws",
        _ => {
            return Err(AppError::service_unavailable(
                ErrorPhase::Upstream,
                "INVALID_UPSTREAM_BASE_URL",
                "Unsupported upstream base_url scheme",
                Some(10),
            ));
        }
    };
    let _ = parsed.set_scheme(ws_scheme);
    parsed.set_query(None);
    parsed.set_fragment(None);
    let path = parsed.path().trim_end_matches('/');
    let next_path = if path.ends_with("/v1") {
        format!("{path}/responses")
    } else {
        format!("{path}/v1/responses")
    };
    parsed.set_path(&next_path);
    Ok(parsed.to_string())
}

/// Map sanitized upstream 4xx responses to semantic `ErrorCategory` so Codex CLI receives
/// actionable error messages (`context_length_exceeded`, `content_policy`, etc.) (R2-220).
fn classify_client_4xx_category(status: u16, raw_body: &str) -> ErrorCategory {
    if status >= 500 {
        return ErrorCategory::Upstream5xx;
    }
    if status == 404 {
        return ErrorCategory::NotFound;
    }
    let lower = raw_body.to_ascii_lowercase();
    if lower.contains("context_length_exceeded")
        || lower.contains("context_too_large")
        || lower.contains("maximum context length")
        || lower.contains("context window")
    {
        return ErrorCategory::ContextLimit;
    }
    if lower.contains("content_policy")
        || lower.contains("usage policy")
        || lower.contains("safety")
        || lower.contains("flagged")
        || DETERMINISTIC_CONTENT_POLICY_CODES
            .iter()
            .any(|code| lower.contains(code))
    {
        return ErrorCategory::ContentPolicy;
    }
    if lower.contains("model_not_found")
        || lower.contains("does not exist")
        || lower.contains("unsupported model")
    {
        return ErrorCategory::ModelUnsupported;
    }
    ErrorCategory::InvalidRequest
}

/// Classify post-commit in-stream `response.failed` / `error` client 4xx faults
/// (e.g., `context_length_exceeded`, `content_policy_violation`, `invalid_request_error`)
/// so they are logged as HTTP 400 non-SLA client errors without penalizing account EWMA or sticky sessions.
fn classify_in_stream_client_4xx(
    code: Option<&str>,
    err_type: Option<&str>,
    msg: Option<&str>,
) -> Option<ErrorCategory> {
    let code_l = code.map(str::trim).unwrap_or("").to_ascii_lowercase();
    let type_l = err_type.map(str::trim).unwrap_or("").to_ascii_lowercase();
    let msg_s = msg.map(str::trim).unwrap_or("");

    if matches!(
        code_l.as_str(),
        "server_error"
            | "internal_error"
            | "upstream_error"
            | "server_is_overloaded"
            | "model_at_capacity"
            | "slow_down"
            | "policy_capacity_unavailable"
            | "rate_limit_exceeded"
            | "usage_limit_reached"
            | "insufficient_quota"
    ) {
        return None;
    }

    if is_deterministic_content_policy_code(&code_l)
        || is_deterministic_content_policy_code(&type_l)
    {
        return Some(ErrorCategory::ContentPolicy);
    }
    if is_invalid_encrypted_or_account_bound_error(&code_l, &type_l, msg_s, true) {
        return Some(ErrorCategory::InvalidRequest);
    }
    match code_l.as_str() {
        "context_length_exceeded" | "context_too_large" => return Some(ErrorCategory::ContextLimit),
        "model_not_found" => return Some(ErrorCategory::ModelUnsupported),
        "invalid_request_error"
        | "invalid_prompt"
        | "budget_reached"
        | "audio_too_large"
        | "audio_too_short"
        | "invalid_audio"
        | "invalid_audio_data"
        | "invalid_audio_format"
        | "missing_audio_sample_rate"
        | "invalid_image"
        | "invalid_image_format"
        | "unsupported_value"
        | "missing_required_parameter"
        | "invalid_value" => {
            let combined = format!("{code_l} {msg_s}");
            return Some(classify_client_4xx_category(400, &combined));
        }
        _ => {}
    }

    if type_l == "invalid_request_error" {
        let combined = format!("{code_l} {msg_s}");
        return Some(classify_client_4xx_category(400, &combined));
    }

    if !msg_s.is_empty() {
        match classify_client_4xx_category(400, msg_s) {
            ErrorCategory::ContextLimit => return Some(ErrorCategory::ContextLimit),
            ErrorCategory::ContentPolicy => return Some(ErrorCategory::ContentPolicy),
            _ => {}
        }
    }

    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QuotaPersistDecision {
    Skip,
    PersistQuiet,
    PersistDebounced,
    PersistImmediate,
}

fn parse_json_f64(val: Option<&Value>) -> Option<f64> {
    val.and_then(|v| {
        v.as_f64()
            .or_else(|| v.as_i64().map(|n| n as f64))
            .or_else(|| v.as_str().and_then(|s| s.parse::<f64>().ok()))
    })
    .filter(|n| n.is_finite())
}

fn parse_json_rfc3339(val: Option<&Value>) -> Option<chrono::DateTime<Utc>> {
    val.and_then(|v| v.as_str())
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.with_timezone(&Utc))
}

fn quota_reset_at_changed(
    old_val: Option<&Value>,
    new_val: Option<&Value>,
    old_used: Option<f64>,
    new_used: Option<f64>,
    now: chrono::DateTime<Utc>,
) -> bool {
    let Some(new_str) = new_val.and_then(|v| v.as_str()).filter(|s| !s.is_empty()) else {
        return false;
    };
    let parsed_new = chrono::DateTime::parse_from_rfc3339(new_str)
        .ok()
        .map(|dt| dt.with_timezone(&Utc));
    // Upstream sends `used=0.0, reset-after=0` when a window is idle, making `reset_at` drift
    // forward with `now` on every request; suppress spurious reset-change reloads in that state.
    if old_used.unwrap_or(0.0) <= 0.0
        && new_used.unwrap_or(0.0) <= 0.0
        && parsed_new.is_some_and(|new_dt| new_dt <= now + Duration::seconds(60))
    {
        return false;
    }
    let Some(old_str) = old_val.and_then(|v| v.as_str()).filter(|s| !s.is_empty()) else {
        return true;
    };
    match (
        chrono::DateTime::parse_from_rfc3339(old_str).ok(),
        parsed_new,
    ) {
        // Upstream sends relative reset-after-seconds, so repeated samples within the same window
        // naturally jitter by ~1-2s; treat > 30s shift as a genuine window reset/change.
        (Some(old_dt), Some(new_dt)) => {
            (new_dt - old_dt.with_timezone(&Utc)).num_seconds().abs() > 30
        }
        _ => old_str != new_str,
    }
}

/// Throttle `x-codex-*` quota header persistence & cluster snapshot reloads so unchanged headers
/// do not trigger per-request PG writes and Pub/Sub reload storms (LIVE P1-1 / P1-4).
fn should_persist_codex_quota_patch(
    acc_extra: &Value,
    patch: &Value,
    defaults: &QuotaAutoPauseDefaults,
    now: chrono::DateTime<Utc>,
) -> QuotaPersistDecision {
    let old_5h = parse_json_f64(acc_extra.get("codex_5h_used_percent"));
    let new_5h = parse_json_f64(patch.get("codex_5h_used_percent"));
    let old_7d = parse_json_f64(acc_extra.get("codex_7d_used_percent"));
    let new_7d = parse_json_f64(patch.get("codex_7d_used_percent"));

    let thr_5h_raw = parse_json_f64(acc_extra.get("auto_pause_5h_threshold"))
        .unwrap_or(defaults.default_threshold_5h);
    let thr_7d_raw = parse_json_f64(acc_extra.get("auto_pause_7d_threshold"))
        .unwrap_or(defaults.default_threshold_7d);
    let eff_thr_5h = if thr_5h_raw > 0.0 {
        thr_5h_raw.min(100.0)
    } else {
        100.0
    };
    let eff_thr_7d = if thr_7d_raw > 0.0 {
        thr_7d_raw.min(100.0)
    } else {
        100.0
    };

    let crossed_5h = match (old_5h, new_5h) {
        (Some(o), Some(n)) => {
            (o < eff_thr_5h && n >= eff_thr_5h) || (o >= eff_thr_5h && n < eff_thr_5h)
        }
        (None, Some(n)) => n >= eff_thr_5h,
        _ => false,
    };
    let crossed_7d = match (old_7d, new_7d) {
        (Some(o), Some(n)) => {
            (o < eff_thr_7d && n >= eff_thr_7d) || (o >= eff_thr_7d && n < eff_thr_7d)
        }
        (None, Some(n)) => n >= eff_thr_7d,
        _ => false,
    };
    if crossed_5h || crossed_7d {
        return QuotaPersistDecision::PersistImmediate;
    }

    let first_sample =
        (old_5h.is_none() && new_5h.is_some()) || (old_7d.is_none() && new_7d.is_some());
    let delta_5h = old_5h
        .zip(new_5h)
        .is_some_and(|(o, n)| (n - o).abs() >= 1.0);
    let delta_7d = old_7d
        .zip(new_7d)
        .is_some_and(|(o, n)| (n - o).abs() >= 1.0);
    let reset_changed = quota_reset_at_changed(
        acc_extra.get("codex_5h_reset_at"),
        patch.get("codex_5h_reset_at"),
        old_5h,
        new_5h,
        now,
    ) || quota_reset_at_changed(
        acc_extra.get("codex_7d_reset_at"),
        patch.get("codex_7d_reset_at"),
        old_7d,
        new_7d,
        now,
    );
    let near_threshold = new_5h.is_some_and(|n| n >= eff_thr_5h - 1.0)
        || (new_5h.is_some() && old_5h.is_some_and(|o| o >= eff_thr_5h - 1.0))
        || new_7d.is_some_and(|n| n >= eff_thr_7d - 1.0)
        || (new_7d.is_some() && old_7d.is_some_and(|o| o >= eff_thr_7d - 1.0));
    let stale_refresh_due = is_codex_quota_stale_refresh_due(acc_extra, now);
    let extra_changed = (patch.get("codex_rate_limit_reached_type").is_some()
        && patch.get("codex_rate_limit_reached_type")
            != acc_extra.get("codex_rate_limit_reached_type"))
        || (patch.get("codex_active_limit").is_some()
            && patch.get("codex_active_limit") != acc_extra.get("codex_active_limit"))
        || extra_limits_patch_changed(acc_extra, patch, now)
        || (patch.get("plan_type").is_some()
            && patch.get("plan_type") != acc_extra.get("plan_type"));

    if first_sample || delta_5h || delta_7d || reset_changed || near_threshold {
        QuotaPersistDecision::PersistDebounced
    } else if stale_refresh_due || extra_changed {
        QuotaPersistDecision::PersistQuiet
    } else {
        QuotaPersistDecision::Skip
    }
}

fn is_codex_quota_stale_refresh_due(acc_extra: &Value, now: chrono::DateTime<Utc>) -> bool {
    let last_updated = parse_json_rfc3339(
        acc_extra
            .get("codex_usage_updated_at")
            .or_else(|| acc_extra.get("codex_quota_updated_at")),
    );
    last_updated
        .map(|ts| (now - ts).num_seconds() >= 300)
        .unwrap_or(true)
}

const MAX_MODELS_ETAG_HINTS: usize = 256;
const MODELS_ETAG_REFRESH_COOLDOWN: std::time::Duration = std::time::Duration::from_secs(60);
static MODELS_ETAG_HINT_STATE: LazyLock<DashMap<(String, String), (String, Instant)>> =
    LazyLock::new(DashMap::new);

fn evaluate_models_etag_hint(
    node_id: &str,
    canonical_ver: &str,
    observed_etag: &str,
    now: Instant,
) -> bool {
    let trimmed = observed_etag.trim();
    if trimmed.is_empty()
        || trimmed.len() > 256
        || trimmed.bytes().any(|b| b.is_ascii_control())
    {
        return false;
    }
    let key = (node_id.to_string(), canonical_ver.to_string());
    if !MODELS_ETAG_HINT_STATE.contains_key(&key)
        && MODELS_ETAG_HINT_STATE.len() >= MAX_MODELS_ETAG_HINTS
    {
        MODELS_ETAG_HINT_STATE
            .retain(|_, (_, ts)| now.saturating_duration_since(*ts) < MODELS_ETAG_REFRESH_COOLDOWN);
        if MODELS_ETAG_HINT_STATE.len() >= MAX_MODELS_ETAG_HINTS
            && let Some(oldest_key) = MODELS_ETAG_HINT_STATE
                .iter()
                .min_by_key(|entry| entry.value().1)
                .map(|entry| entry.key().clone())
        {
            MODELS_ETAG_HINT_STATE.remove(&oldest_key);
        }
    }
    let mut should_refresh = false;
    MODELS_ETAG_HINT_STATE
        .entry(key)
        .and_modify(|(stored_etag, last_refresh)| {
            if stored_etag != trimmed
                && now.saturating_duration_since(*last_refresh) >= MODELS_ETAG_REFRESH_COOLDOWN
            {
                *stored_etag = trimmed.to_string();
                *last_refresh = now;
                should_refresh = true;
            }
        })
        .or_insert_with(|| {
            should_refresh = false;
            (
                trimmed.to_string(),
                now.checked_sub(MODELS_ETAG_REFRESH_COOLDOWN).unwrap_or(now),
            )
        });
    should_refresh
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GatewayErrorLogKind {
    TerminalSla,
    UpstreamFailoverHop,
    LocalRateLimit,
    ClientCancelled,
    TerminalNonSlaClient,
}

struct PreResponseCancelAuditGuard {
    state: AppState,
    req_id: String,
    snap: Arc<ApiKeyAuthSnapshot>,
    model: Option<String>,
    endpoint: &'static str,
    started: Instant,
    client_ip: String,
    headers: HeaderMap,
    account_id: Option<i64>,
    proxy_id: Option<i64>,
    armed: bool,
}

impl PreResponseCancelAuditGuard {
    fn set_target(&mut self, account_id: Option<i64>, proxy_id: Option<i64>) {
        self.account_id = account_id;
        self.proxy_id = proxy_id;
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for PreResponseCancelAuditGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let err = AppError::Api {
            status: 499,
            code: "CLIENT_DISCONNECTED".into(),
            error_type: "client_error".into(),
            message: "Client disconnected before response headers were sent".into(),
            phase: ErrorPhase::Client,
            category: ErrorCategory::ClientCancelled,
            retry_after: None,
        };
        record_gateway_error_inner(
            &self.state,
            &self.req_id,
            &self.snap,
            self.account_id,
            self.proxy_id,
            self.model.as_deref(),
            self.endpoint,
            &err,
            None,
            self.started,
            &self.client_ip,
            &self.headers,
            false,
            GatewayErrorLogKind::ClientCancelled,
        );
    }
}

static CODEX_QUOTA_PERSIST_DEBOUNCE: LazyLock<DashMap<(String, i64), Instant>> =
    LazyLock::new(DashMap::new);

const CODEX_EXTRA_LIMITS_LAST_DIGEST_MAX_ENTRIES: usize = 2048;

#[derive(Default, Clone)]
struct ExtraQuietPersistState {
    /// Snapshot baseline timestamp (`codex_usage_updated_at` / `codex_quota_updated_at`) when this
    /// entry was recorded; any scheduler snapshot reload invalidates stale quiet-persist entries.
    snapshot_updated_at: Option<String>,
    reached_type: Option<Value>,
    active_limit: Option<Value>,
    plan_type: Option<Value>,
    extra_limits: std::collections::BTreeMap<String, Value>,
}

fn snapshot_extra_updated_marker(acc_extra: &Value) -> Option<String> {
    acc_extra
        .get("codex_usage_updated_at")
        .or_else(|| acc_extra.get("codex_quota_updated_at"))
        .and_then(Value::as_str)
        .map(ToString::to_string)
}

static CODEX_EXTRA_LIMITS_LAST_DIGEST: LazyLock<DashMap<(String, i64), ExtraQuietPersistState>> =
    LazyLock::new(DashMap::new);

/// Normalize a single `codex_extra_limits` model-family entry for change detection and dedup:
/// - ignores relative countdown `*_reset_after_seconds` (which decrements every second),
/// - suppresses idle `used <= 0` reset-timestamp drift near `now`, and
/// - quantizes `primary_reset_at`/`secondary_reset_at` to 60s buckets so ±1-2s upstream jitter
///   does not defeat quiet-persistence deduplication.
fn normalize_extra_limit_family_for_dedup(val: &Value, now_utc: chrono::DateTime<Utc>) -> Value {
    let Some(obj) = val.as_object() else {
        return val.clone();
    };
    let mut out = serde_json::Map::new();
    let now_ts = now_utc.timestamp();

    let parse_reset_epoch = |v: Option<&Value>| -> Option<i64> {
        let v = v?;
        if let Some(ts) = v.as_i64() {
            return Some(ts);
        }
        if let Some(f) = v.as_f64()
            && f.is_finite()
        {
            return Some(f.round() as i64);
        }
        if let Some(s) = v.as_str() {
            let trimmed = s.trim();
            return trimmed.parse::<i64>().ok().or_else(|| {
                chrono::DateTime::parse_from_rfc3339(trimmed)
                    .ok()
                    .map(|dt| dt.timestamp())
            });
        }
        None
    };

    for (used_k, win_k, reset_k) in [
        (
            "primary_used_percent",
            "primary_window_minutes",
            "primary_reset_at",
        ),
        (
            "secondary_used_percent",
            "secondary_window_minutes",
            "secondary_reset_at",
        ),
    ] {
        let used = parse_json_f64(obj.get(used_k));
        if let Some(u) = used {
            out.insert(used_k.into(), json!(u));
        }
        if let Some(m) = obj.get(win_k).and_then(Value::as_i64) {
            out.insert(win_k.into(), json!(m));
        }
        if let Some(ts) = parse_reset_epoch(obj.get(reset_k)) {
            let idle_drift = used.unwrap_or(0.0) <= 0.0 && ts <= now_ts.saturating_add(60);
            if !idle_drift {
                out.insert(reset_k.into(), json!(ts.div_euclid(60)));
            }
        }
    }

    Value::Object(out)
}

fn extra_limits_patch_changed(
    acc_extra: &Value,
    patch: &Value,
    now_utc: chrono::DateTime<Utc>,
) -> bool {
    let Some(patch_fams) = patch.get("codex_extra_limits").and_then(Value::as_object) else {
        return false;
    };
    let acc_fams = acc_extra
        .get("codex_extra_limits")
        .and_then(Value::as_object);
    patch_fams.iter().any(|(fam, p_val)| {
        let norm_p = normalize_extra_limit_family_for_dedup(p_val, now_utc);
        let norm_a = acc_fams
            .and_then(|m| m.get(fam))
            .map(|a_val| normalize_extra_limit_family_for_dedup(a_val, now_utc));
        norm_a.as_ref() != Some(&norm_p)
    })
}

fn patch_has_extended_quiet_keys(patch: &Value) -> bool {
    const EXTRA_KEYS: [&str; 4] = [
        "codex_rate_limit_reached_type",
        "codex_active_limit",
        "codex_extra_limits",
        "plan_type",
    ];
    EXTRA_KEYS.iter().any(|k| patch.get(*k).is_some())
}

fn patch_matches_cached_extra_state(
    cached: &ExtraQuietPersistState,
    acc_extra: &Value,
    patch: &Value,
    now_utc: chrono::DateTime<Utc>,
) -> bool {
    // If the in-memory scheduler snapshot has reloaded since this quiet entry was cached
    // (e.g., another node or WHAM updated DB), treat the cached entry as stale.
    if cached.snapshot_updated_at != snapshot_extra_updated_marker(acc_extra) {
        return false;
    }
    if let Some(v) = patch.get("codex_rate_limit_reached_type") {
        let eff = cached
            .reached_type
            .as_ref()
            .or_else(|| acc_extra.get("codex_rate_limit_reached_type"));
        if eff != Some(v) {
            return false;
        }
    }
    if let Some(v) = patch.get("codex_active_limit") {
        let eff = cached
            .active_limit
            .as_ref()
            .or_else(|| acc_extra.get("codex_active_limit"));
        if eff != Some(v) {
            return false;
        }
    }
    if let Some(v) = patch.get("plan_type") {
        let eff = cached
            .plan_type
            .as_ref()
            .or_else(|| acc_extra.get("plan_type"));
        if eff != Some(v) {
            return false;
        }
    }
    if let Some(patch_fams) = patch.get("codex_extra_limits").and_then(Value::as_object) {
        let acc_fams = acc_extra
            .get("codex_extra_limits")
            .and_then(Value::as_object);
        for (fam, p_val) in patch_fams {
            let norm_p = normalize_extra_limit_family_for_dedup(p_val, now_utc);
            let eff_matches = if let Some(c_val) = cached.extra_limits.get(fam) {
                *c_val == norm_p
            } else {
                acc_fams
                    .and_then(|m| m.get(fam))
                    .is_some_and(|a_val| {
                        normalize_extra_limit_family_for_dedup(a_val, now_utc) == norm_p
                    })
            };
            if !eff_matches {
                return false;
            }
        }
    }
    true
}

fn merge_cached_extra_state(
    node_id: &str,
    account_id: i64,
    acc_extra: &Value,
    patch: &Value,
    now_utc: chrono::DateTime<Utc>,
) {
    let key = (node_id.to_string(), account_id);
    if !CODEX_EXTRA_LIMITS_LAST_DIGEST.contains_key(&key)
        && CODEX_EXTRA_LIMITS_LAST_DIGEST.len() >= CODEX_EXTRA_LIMITS_LAST_DIGEST_MAX_ENTRIES
    {
        CODEX_EXTRA_LIMITS_LAST_DIGEST.clear();
    }
    let snap_marker = snapshot_extra_updated_marker(acc_extra);
    let mut entry = CODEX_EXTRA_LIMITS_LAST_DIGEST.entry(key).or_default();
    if entry.snapshot_updated_at != snap_marker {
        *entry = ExtraQuietPersistState {
            snapshot_updated_at: snap_marker,
            ..Default::default()
        };
    }
    if let Some(v) = patch.get("codex_rate_limit_reached_type") {
        entry.reached_type = Some(v.clone());
    }
    if let Some(v) = patch.get("codex_active_limit") {
        entry.active_limit = Some(v.clone());
    }
    if let Some(v) = patch.get("plan_type") {
        entry.plan_type = Some(v.clone());
    }
    if let Some(patch_fams) = patch.get("codex_extra_limits").and_then(Value::as_object) {
        for (fam, p_val) in patch_fams {
            entry.extra_limits.insert(
                fam.clone(),
                normalize_extra_limit_family_for_dedup(p_val, now_utc),
            );
        }
        while entry.extra_limits.len() > 8 {
            if let Some(last_key) = entry.extra_limits.keys().next_back().cloned() {
                entry.extra_limits.remove(&last_key);
            } else {
                break;
            }
        }
    }
}

fn allow_codex_quota_persist_for_patch(
    node_id: &str,
    account_id: i64,
    acc_extra: &Value,
    patch: &Value,
    decision: QuotaPersistDecision,
    now_utc: chrono::DateTime<Utc>,
    now_inst: Instant,
) -> bool {
    if decision == QuotaPersistDecision::Skip {
        return false;
    }
    let has_extended = patch_has_extended_quiet_keys(patch);
    // When `PersistQuiet` is triggered solely by extended metadata headers/WS events (snapshot
    // not yet reloaded and not due for the 300s stale refresh), skip repeat PG writes if every
    // extended field in this patch already matches this node's persisted state (normalized for
    // reset_at jitter and immune to mixed HTTP/WS partial key sets).
    if decision == QuotaPersistDecision::PersistQuiet
        && !is_codex_quota_stale_refresh_due(acc_extra, now_utc)
        && has_extended
        && CODEX_EXTRA_LIMITS_LAST_DIGEST
            .get(&(node_id.to_string(), account_id))
            .is_some_and(|cached| patch_matches_cached_extra_state(&cached, acc_extra, patch, now_utc))
    {
        return false;
    }
    if !allow_codex_quota_persist_debounce(node_id, account_id, decision, now_inst) {
        return false;
    }
    if has_extended {
        merge_cached_extra_state(node_id, account_id, acc_extra, patch, now_utc);
    }
    true
}

static LOCAL_429_LOG_DEBOUNCE: LazyLock<DashMap<(String, i64, String), Instant>> =
    LazyLock::new(DashMap::new);

const LOCAL_429_DEBOUNCE_WINDOW: std::time::Duration = std::time::Duration::from_secs(10);
const LOCAL_429_DEBOUNCE_MAX_ENTRIES: usize = 4096;

/// Bounded per-(node_id, api_key_id) cooldown deadline map preventing rapid connect/disconnect
/// loops or quota-exhausted keys from amplifying speculative upstream WS handshakes.
static WS_PREDIAL_DEBOUNCE: LazyLock<DashMap<(String, i64), Instant>> =
    LazyLock::new(DashMap::new);
const WS_PREDIAL_DEBOUNCE_WINDOW: std::time::Duration = std::time::Duration::from_secs(3);
const WS_PREDIAL_ADMISSION_BACKOFF: std::time::Duration = std::time::Duration::from_secs(30);
const WS_PREDIAL_DEBOUNCE_MAX_ENTRIES: usize = 4096;
const WS_PREDIAL_STICKY_LOOKUP_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(80);
const WS_PREDIAL_DIAL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
const WS_PREDIAL_OK_HANDOFF_TTL: std::time::Duration = std::time::Duration::from_secs(5);

fn prune_ws_predial_debounce_if_full(key: &(String, i64), now_inst: Instant) {
    if !WS_PREDIAL_DEBOUNCE.contains_key(key)
        && WS_PREDIAL_DEBOUNCE.len() >= WS_PREDIAL_DEBOUNCE_MAX_ENTRIES
    {
        WS_PREDIAL_DEBOUNCE.retain(|_, until| *until > now_inst);
        if WS_PREDIAL_DEBOUNCE.len() >= WS_PREDIAL_DEBOUNCE_MAX_ENTRIES
            && let Some(oldest_key) = WS_PREDIAL_DEBOUNCE
                .iter()
                .min_by_key(|entry| *entry.value())
                .map(|entry| entry.key().clone())
        {
            WS_PREDIAL_DEBOUNCE.remove(&oldest_key);
        }
    }
}

fn allow_ws_predial_debounce(node_id: &str, api_key_id: i64, now_inst: Instant) -> bool {
    let key = (node_id.to_string(), api_key_id);
    prune_ws_predial_debounce_if_full(&key, now_inst);
    match WS_PREDIAL_DEBOUNCE.entry(key) {
        dashmap::mapref::entry::Entry::Occupied(mut occ) => {
            if now_inst < *occ.get() {
                false
            } else {
                *occ.get_mut() = now_inst + WS_PREDIAL_DEBOUNCE_WINDOW;
                true
            }
        }
        dashmap::mapref::entry::Entry::Vacant(vac) => {
            vac.insert(now_inst + WS_PREDIAL_DEBOUNCE_WINDOW);
            true
        }
    }
}

fn record_ws_predial_admission_backoff(node_id: &str, api_key_id: i64, now_inst: Instant) {
    let key = (node_id.to_string(), api_key_id);
    prune_ws_predial_debounce_if_full(&key, now_inst);
    let backoff_until = now_inst + WS_PREDIAL_ADMISSION_BACKOFF;
    WS_PREDIAL_DEBOUNCE
        .entry(key)
        .and_modify(|until| {
            if *until < backoff_until {
                *until = backoff_until;
            }
        })
        .or_insert(backoff_until);
}

fn api_key_has_zero_quota_block(snap: &ApiKeyAuthSnapshot) -> bool {
    [
        snap.key_quota_limit,
        snap.key_rate_limit_5h,
        snap.key_rate_limit_1d,
        snap.key_rate_limit_7d,
        snap.user_quota_limit_5h,
        snap.user_quota_limit_1d,
        snap.user_quota_limit_7d,
        snap.user_quota_limit_total,
    ]
    .into_iter()
    .flatten()
    .any(|limit| limit <= rust_decimal::Decimal::ZERO)
}

fn allow_local_429_log_debounce(
    node_id: &str,
    api_key_id: i64,
    code: &str,
    now_inst: Instant,
) -> bool {
    let key = (node_id.to_string(), api_key_id, code.to_string());
    if !LOCAL_429_LOG_DEBOUNCE.contains_key(&key)
        && LOCAL_429_LOG_DEBOUNCE.len() >= LOCAL_429_DEBOUNCE_MAX_ENTRIES
    {
        LOCAL_429_LOG_DEBOUNCE
            .retain(|_, ts| now_inst.saturating_duration_since(*ts) < LOCAL_429_DEBOUNCE_WINDOW);
        if LOCAL_429_LOG_DEBOUNCE.len() >= LOCAL_429_DEBOUNCE_MAX_ENTRIES
            && let Some(oldest_key) = LOCAL_429_LOG_DEBOUNCE
                .iter()
                .min_by_key(|entry| *entry.value())
                .map(|entry| entry.key().clone())
        {
            LOCAL_429_LOG_DEBOUNCE.remove(&oldest_key);
        }
    }
    let mut allowed = false;
    LOCAL_429_LOG_DEBOUNCE
        .entry(key)
        .and_modify(|last| {
            if now_inst.saturating_duration_since(*last) >= LOCAL_429_DEBOUNCE_WINDOW {
                *last = now_inst;
                allowed = true;
            }
        })
        .or_insert_with(|| {
            allowed = true;
            now_inst
        });
    allowed
}

#[allow(clippy::too_many_arguments)]
fn record_local_429_if_needed(
    state: &AppState,
    req_id: &str,
    snap: &ApiKeyAuthSnapshot,
    model: Option<&str>,
    endpoint: &str,
    err: &AppError,
    started: Instant,
    client_ip: &str,
    headers: &HeaderMap,
) {
    if err.status_code() != 429 {
        return;
    }
    let code = match err {
        AppError::Api { code, .. } => code.as_str(),
        _ => "RATE_LIMITED",
    };
    if allow_local_429_log_debounce(&state.node_id, snap.api_key_id, code, Instant::now()) {
        record_gateway_error_inner(
            state,
            req_id,
            snap,
            None,
            None,
            model,
            endpoint,
            err,
            None,
            started,
            client_ip,
            headers,
            false,
            GatewayErrorLogKind::LocalRateLimit,
        );
    }
}

fn sanitize_non_event_preview(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    apicloud_openai::pool::redact_transport_error_for_log(trimmed)
        .chars()
        .take(200)
        .collect()
}

fn record_turn_state_provenance(
    state: &AppState,
    api_key_id: i64,
    sticky_hash: Option<&str>,
    account_id: i64,
) {
    if let Some(sid) = sticky_hash {
        state
            .caches
            .turn_state_provenance
            .insert((api_key_id, sid.to_string()), account_id);
    }
}

fn allow_codex_quota_persist_debounce(
    node_id: &str,
    account_id: i64,
    decision: QuotaPersistDecision,
    now_inst: Instant,
) -> bool {
    match decision {
        QuotaPersistDecision::Skip => return false,
        QuotaPersistDecision::PersistImmediate => {
            CODEX_QUOTA_PERSIST_DEBOUNCE.insert((node_id.to_string(), account_id), now_inst);
            return true;
        }
        QuotaPersistDecision::PersistQuiet | QuotaPersistDecision::PersistDebounced => {}
    }
    if CODEX_QUOTA_PERSIST_DEBOUNCE.len() > 4096 {
        CODEX_QUOTA_PERSIST_DEBOUNCE.retain(|_, ts| {
            now_inst.saturating_duration_since(*ts) < std::time::Duration::from_secs(60)
        });
    }
    let mut allowed = false;
    CODEX_QUOTA_PERSIST_DEBOUNCE
        .entry((node_id.to_string(), account_id))
        .and_modify(|last| {
            if now_inst.saturating_duration_since(*last) >= std::time::Duration::from_secs(5) {
                *last = now_inst;
                allowed = true;
            }
        })
        .or_insert_with(|| {
            allowed = true;
            now_inst
        });
    allowed
}

/// RAII guard guaranteeing WS ingress lease is ALWAYS released on handshake cancel/panic (R2-005, R2-204).
struct WsIngressLeaseGuard {
    state: AppState,
    api_key_id: i64,
    user_id: i64,
    conn_id: String,
    released: bool,
}

impl WsIngressLeaseGuard {
    fn new(state: AppState, user_id: i64, api_key_id: i64, conn_id: String) -> Self {
        Self {
            state,
            api_key_id,
            user_id,
            conn_id,
            released: false,
        }
    }

    async fn release(mut self) {
        self.released = true;
        let _ = release_ws_ingress_lease(
            &self.state.redis,
            self.user_id,
            self.api_key_id,
            &self.conn_id,
        )
        .await;
    }
}

impl Drop for WsIngressLeaseGuard {
    fn drop(&mut self) {
        if !self.released {
            let redis = self.state.redis.clone();
            let uid = self.user_id;
            let kid = self.api_key_id;
            let cid = self.conn_id.clone();
            tokio::spawn(async move {
                let _ = release_ws_ingress_lease(&redis, uid, kid, &cid).await;
            });
        }
    }
}

/// RAII guard guaranteeing Redis concurrency slots & inflight reservations are ALWAYS settled
/// even if the request handler errors, cancels, or the client disconnects mid-flight.
struct AdmissionGuard {
    state: AppState,
    params: SettleParams,
    admitted_at: chrono::DateTime<Utc>,
    admitted_min_bucket: i64,
    user_rpm_limit: i32,
    group_rpm_limit: i32,
    settled: bool,
}

impl AdmissionGuard {
    fn new(
        state: AppState,
        params: SettleParams,
        admitted_at: chrono::DateTime<Utc>,
        user_rpm_limit: i32,
        group_rpm_limit: i32,
    ) -> Self {
        let admitted_min_bucket = admitted_at.timestamp() / 60;
        Self {
            state,
            params,
            admitted_at,
            admitted_min_bucket,
            user_rpm_limit,
            group_rpm_limit,
            settled: false,
        }
    }

    fn set_account_from_scheduled(&mut self, scheduled: &mut ScheduledAccount) {
        if let Some(mut slot_guard) = scheduled.slot_guard.take() {
            slot_guard.disarm();
        }
        self.params.account_id = Some(scheduled.account.id);
    }

    fn skip_sticky_update(&mut self) {
        self.params.sticky_session_hash = None;
    }

    async fn refresh_slots(&self) {
        let now_sec = Utc::now().timestamp();
        if let Err(e) = refresh_request_slots(
            &self.state.redis,
            self.params.user_id,
            self.params.api_key_id,
            self.params.account_id,
            &self.params.req_id,
            now_sec,
            900,
        )
        .await
        {
            warn!(req_id = %self.params.req_id, error = %e, "Failed to refresh request slot TTL");
        }
    }

    /// Roll back RPM counters when admission passed but scheduling failed before upstream dispatch (R2-239).
    async fn rollback_rpm_on_pre_dispatch_failure(&self) {
        let _ = rollback_rpm_counters(
            &self.state.redis,
            self.params.user_id,
            self.params.group_id,
            self.admitted_min_bucket,
            self.user_rpm_limit > 0,
            self.group_rpm_limit > 0,
        )
        .await;
    }

    async fn release_current_account(&mut self) {
        if let Some(prev_aid) = self.params.account_id {
            if let Err(e) = release_account_concurrency_slot(
                &self.state.redis,
                prev_aid,
                &self.params.req_id,
            )
            .await
            {
                warn!(
                    req_id = %self.params.req_id,
                    account_id = prev_aid,
                    error = %e,
                    "Failed to release upstream account concurrency slot; scheduling async retry"
                );
                // R2-204: Retry slot release asynchronously on transient Redis error so slot does not leak 900s.
                let redis = self.state.redis.clone();
                let rid = self.params.req_id.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                    let _ = release_account_concurrency_slot(&redis, prev_aid, &rid).await;
                });
            }
            self.params.account_id = None;
        }
    }

    /// Cancel-safe atomic settlement (R2-186): runs Redis settlement + PG batcher enqueue inside a
    /// detached task so outer handler cancellation can NEVER split Redis deduction from PG persistence!
    async fn settle_now_with_usage(
        mut self,
        cost_micros: i64,
        usage_event: Option<UsageSettlementEvent>,
    ) {
        self.settled = true;
        let state = self.state.clone();
        let mut params = self.params.clone();
        let admitted_at = self.admitted_at;
        let handle = state.bg_tasks.spawn(async move {
            let now = Utc::now();
            params.now_sec = now.timestamp();
            params.today_midnight_tz_sec = business_day_midnight_epoch(now, state.cfg.timezone);
            params.week_monday_midnight_tz_sec =
                business_week_monday_midnight_epoch(now, state.cfg.timezone);
            params.actual_cost_micros = cost_micros;

            let u_lock = state
                .caches
                .quota_lock(QuotaEntityKey::User(params.user_id));
            let k_lock = state
                .caches
                .quota_lock(QuotaEntityKey::ApiKey(params.api_key_id));
            let _u_read = u_lock.read().await;
            let _k_read = k_lock.read().await;
            if let Err(e) = settle_request(&state.redis, &params).await {
                warn!(
                    req_id = %params.req_id,
                    user_id = params.user_id,
                    api_key_id = params.api_key_id,
                    error = %e,
                    "Failed to settle request in Redis"
                );
            }
            if let Some(mut ev) = usage_event {
                ev.admitted_at = Some(admitted_at);
                ev.settled_at = now;
                ev.today_midnight_epoch = params.today_midnight_tz_sec;
                ev.week_monday_midnight_epoch = params.week_monday_midnight_tz_sec;
                state.batcher.enqueue_usage(ev).await;
            }
        });
        let _ = handle.await;
    }

    async fn settle_now(self, cost_micros: i64) {
        self.settle_now_with_usage(cost_micros, None).await;
    }

    /// Cancel-safe atomic partial-cost settlement for post-commit failed SSE/WS/non-stream requests
    /// (BE-05, CR Major-2): executes Redis settlement and bounded-retry PG `users -> api_keys`
    /// cumulative total update inside the SAME `bg_tasks.spawn` task and SAME `u_lock.read()` +
    /// `k_lock.read()` critical section using a single shared timestamp & calendar window snapshot,
    /// without writing `usage_logs` or success rollup counts.
    async fn settle_now_with_partial_pg_cost(
        mut self,
        cost_micros: i64,
        actual_cost: rust_decimal::Decimal,
    ) {
        self.settled = true;
        let state = self.state.clone();
        let mut params = self.params.clone();
        let admitted_at = self.admitted_at;
        let handle = state.bg_tasks.spawn(async move {
            let u_lock = state
                .caches
                .quota_lock(QuotaEntityKey::User(params.user_id));
            let k_lock = state
                .caches
                .quota_lock(QuotaEntityKey::ApiKey(params.api_key_id));
            let _u_read = u_lock.read().await;
            let _k_read = k_lock.read().await;

            let now = Utc::now();
            params.now_sec = now.timestamp();
            params.today_midnight_tz_sec = business_day_midnight_epoch(now, state.cfg.timezone);
            params.week_monday_midnight_tz_sec =
                business_week_monday_midnight_epoch(now, state.cfg.timezone);
            params.actual_cost_micros = cost_micros;

            if let Err(e) = settle_request(&state.redis, &params).await {
                warn!(
                    req_id = %params.req_id,
                    user_id = params.user_id,
                    api_key_id = params.api_key_id,
                    error = %e,
                    "Failed to settle partial failed-stream request in Redis"
                );
            }

            if cost_micros <= 0 || actual_cost <= rust_decimal::Decimal::ZERO {
                return;
            }

            let midnight_dt =
                chrono::DateTime::from_timestamp(params.today_midnight_tz_sec, 0).unwrap_or(now);
            let week_monday_dt =
                chrono::DateTime::from_timestamp(params.week_monday_midnight_tz_sec, 0)
                    .unwrap_or(midnight_dt);

            let mut last_err: Option<sqlx::Error> = None;
            for attempt in 0..3u32 {
                let res: Result<(), sqlx::Error> = async {
                    let mut tx = state.db.begin().await?;
                    sqlx::query(
                        r#"
                        UPDATE users SET
                            window_5h_start = CASE
                                WHEN $6 < quota_reset_at OR $3 <= 0 THEN window_5h_start
                                WHEN window_5h_start IS NULL OR $2 >= window_5h_start + interval '5 hours' THEN $2
                                ELSE window_5h_start
                            END,
                            usage_5h = CASE
                                WHEN $6 < quota_reset_at OR $3 <= 0 THEN usage_5h
                                WHEN window_5h_start IS NULL OR $2 >= window_5h_start + interval '5 hours' THEN $3
                                WHEN $2 >= window_5h_start - interval '300 seconds' THEN usage_5h + $3
                                ELSE usage_5h
                            END,
                            window_1d_start = CASE
                                WHEN $6 < quota_reset_at OR $3 <= 0 THEN window_1d_start
                                WHEN window_1d_start IS NULL OR window_1d_start < $4 THEN $4
                                ELSE window_1d_start
                            END,
                            usage_1d = CASE
                                WHEN $6 < quota_reset_at OR $3 <= 0 THEN usage_1d
                                WHEN window_1d_start IS NULL OR window_1d_start < $4 THEN $3
                                ELSE usage_1d + $3
                            END,
                            window_7d_start = CASE
                                WHEN $6 < quota_reset_at OR $3 <= 0 THEN window_7d_start
                                WHEN window_7d_start IS NULL OR window_7d_start < $5 THEN $5
                                ELSE window_7d_start
                            END,
                            usage_7d = CASE
                                WHEN $6 < quota_reset_at OR $3 <= 0 THEN usage_7d
                                WHEN window_7d_start IS NULL OR window_7d_start < $5 THEN $3
                                ELSE usage_7d + $3
                            END,
                            usage_total = CASE
                                WHEN $6 < quota_reset_at THEN usage_total
                                ELSE usage_total + $3
                            END,
                            last_active_at = GREATEST(COALESCE(last_active_at, $2), $2),
                            updated_at = now()
                        WHERE id = $1
                        "#,
                    )
                    .bind(params.user_id)
                    .bind(now)
                    .bind(actual_cost)
                    .bind(midnight_dt)
                    .bind(week_monday_dt)
                    .bind(admitted_at)
                    .execute(&mut *tx)
                    .await?;

                    sqlx::query(
                        r#"
                        UPDATE api_keys SET
                            window_5h_start = CASE
                                WHEN $6 < quota_reset_at OR $3 <= 0 THEN window_5h_start
                                WHEN window_5h_start IS NULL OR $2 >= window_5h_start + interval '5 hours' THEN $2
                                ELSE window_5h_start
                            END,
                            usage_5h = CASE
                                WHEN $6 < quota_reset_at OR $3 <= 0 THEN usage_5h
                                WHEN window_5h_start IS NULL OR $2 >= window_5h_start + interval '5 hours' THEN $3
                                WHEN $2 >= window_5h_start - interval '300 seconds' THEN usage_5h + $3
                                ELSE usage_5h
                            END,
                            window_1d_start = CASE
                                WHEN $6 < quota_reset_at OR $3 <= 0 THEN window_1d_start
                                WHEN window_1d_start IS NULL OR window_1d_start < $4 THEN $4
                                ELSE window_1d_start
                            END,
                            usage_1d = CASE
                                WHEN $6 < quota_reset_at OR $3 <= 0 THEN usage_1d
                                WHEN window_1d_start IS NULL OR window_1d_start < $4 THEN $3
                                ELSE usage_1d + $3
                            END,
                            window_7d_start = CASE
                                WHEN $6 < quota_reset_at OR $3 <= 0 THEN window_7d_start
                                WHEN window_7d_start IS NULL OR window_7d_start < $5 THEN $5
                                ELSE window_7d_start
                            END,
                            usage_7d = CASE
                                WHEN $6 < quota_reset_at OR $3 <= 0 THEN usage_7d
                                WHEN window_7d_start IS NULL OR window_7d_start < $5 THEN $3
                                ELSE usage_7d + $3
                            END,
                            quota_used = CASE
                                WHEN $6 < quota_reset_at THEN quota_used
                                ELSE quota_used + $3
                            END,
                            last_used_at = GREATEST(COALESCE(last_used_at, $2), $2),
                            updated_at = now()
                        WHERE id = $1
                        "#,
                    )
                    .bind(params.api_key_id)
                    .bind(now)
                    .bind(actual_cost)
                    .bind(midnight_dt)
                    .bind(week_monday_dt)
                    .bind(admitted_at)
                    .execute(&mut *tx)
                    .await?;

                    tx.commit().await?;
                    Ok(())
                }
                .await;

                match res {
                    Ok(()) => {
                        last_err = None;
                        break;
                    }
                    Err(e) => {
                        let deterministic = matches!(
                            &e,
                            sqlx::Error::Database(db_err)
                                if db_err
                                    .code()
                                    .is_some_and(|c| c.starts_with("22") || c.starts_with("23"))
                        );
                        last_err = Some(e);
                        if deterministic || attempt + 1 >= 3 {
                            break;
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(
                            50 * (attempt as u64 + 1),
                        ))
                        .await;
                    }
                }
            }

            if let Some(e) = last_err {
                warn!(
                    req_id = %params.req_id,
                    user_id = params.user_id,
                    api_key_id = params.api_key_id,
                    cost_micros,
                    error = %e,
                    "Failed to persist partial failed-stream cost to PostgreSQL cumulative totals after retries"
                );
            }
        });
        let _ = handle.await;
    }
}

impl Drop for AdmissionGuard {
    fn drop(&mut self) {
        if !self.settled {
            let state = self.state.clone();
            let mut params = self.params.clone();
            let now = Utc::now();
            params.now_sec = now.timestamp();
            params.today_midnight_tz_sec = business_day_midnight_epoch(now, state.cfg.timezone);
            params.week_monday_midnight_tz_sec =
                business_week_monday_midnight_epoch(now, state.cfg.timezone);
            params.actual_cost_micros = 0;
            params.sticky_session_hash = None;
            state.bg_tasks.spawn(async move {
                let u_lock = state
                    .caches
                    .quota_lock(QuotaEntityKey::User(params.user_id));
                let k_lock = state
                    .caches
                    .quota_lock(QuotaEntityKey::ApiKey(params.api_key_id));
                let _u_read = u_lock.read().await;
                let _k_read = k_lock.read().await;
                if let Err(e) = settle_request(&state.redis, &params).await {
                    warn!(
                        req_id = %params.req_id,
                        error = %e,
                        "Failed to settle request on AdmissionGuard drop"
                    );
                }
            });
        }
    }
}

async fn authenticate_gateway_key(
    state: &AppState,
    headers: &HeaderMap,
    peer: Option<SocketAddr>,
    enforce_active: bool,
) -> Result<(Arc<ApiKeyAuthSnapshot>, String), AppError> {
    let client_ip = extract_real_ip_with_peer(headers, state.cfg.trust_proxy_headers, peer);
    let raw_key = extract_api_key_from_headers(headers).ok_or_else(|| {
        AppError::unauthorized(
            "API_KEY_REQUIRED",
            "API key is required in Authorization (Bearer) or x-api-key header",
        )
    })?;
    let snap = authenticate_api_key(state, &raw_key, &client_ip, enforce_active).await?;
    Ok((snap, client_ip))
}

/// Estimate conservative admission pre-reservation cost in micro-USD based on actual prompt size & model card (R2-032).
fn estimate_admission_cost_micros(
    state: &AppState,
    snap: &ApiKeyAuthSnapshot,
    model: &str,
    estimated_input_tokens: i64,
    service_tier: Option<&str>,
) -> i64 {
    let card = state
        .pricing
        .resolve_with_group_overrides(model, &snap.group.model_pricing_overrides);
    let usage = TokenUsage {
        input_tokens: estimated_input_tokens.max(100),
        output_tokens: 256, // modest expected minimum completion
        cache_read_tokens: 0,
        cache_creation_tokens: 0,
    };
    let bd = calculate_token_cost(
        &card,
        &usage,
        &snap.group,
        rust_decimal::Decimal::ONE,
        true,
        service_tier,
        Utc::now(),
        state.cfg.timezone,
    );
    // Clamp between $0.0001 and $0.50 so normal users aren't blocked by over-reservation while low-quota abuse is stopped
    decimal_usd_to_micros(bd.actual_cost)
        .unwrap_or(10_000)
        .clamp(10_000, 50_000_000)
}

async fn admit_with_rehydration(
    state: &AppState,
    snap: &ApiKeyAuthSnapshot,
    req_id: &str,
    est_cost_micros: i64,
    sticky_hash: Option<String>,
    prev_resp_id: Option<String>,
) -> Result<(AdmissionGuard, Option<i64>, Option<i64>), AppError> {
    let now = Utc::now();
    let now_sec = now.timestamp();
    let midnight = business_day_midnight_epoch(now, state.cfg.timezone);
    let week_monday = business_week_monday_midnight_epoch(now, state.cfg.timezone);
    let settings = state.settings.load();
    let user_rpm_limit = snap.user_rpm_limit.unwrap_or(-1);
    let group_rpm_limit = snap.group.rpm_limit.unwrap_or(-1);

    let params = AdmitParams {
        user_id: snap.user_id,
        api_key_id: snap.api_key_id,
        group_id: snap.group.id,
        req_id: req_id.to_string(),
        user_concurrency_limit: snap.user_concurrency_limit,
        slot_ttl_sec: 900,
        user_rpm_limit,
        group_rpm_limit,
        est_cost_micros: est_cost_micros.max(0),
        inflight_ttl_sec: 900,
        now_sec,
        today_midnight_tz_sec: midnight,
        week_monday_midnight_tz_sec: week_monday,
        sticky_session_hash: sticky_hash.clone(),
        previous_response_id: prev_resp_id.clone(),
    };

    for attempt in 0..2 {
        match admit_request(&state.redis, &params).await? {
            AdmitOutcome::Allowed {
                sticky_account_id,
                response_owner_raw,
            } => {
                let resp_acc_id = response_owner_raw
                    .as_deref()
                    .and_then(parse_response_owner)
                    .and_then(|(aid, uid, kid)| {
                        if uid == snap.user_id && kid == snap.api_key_id {
                            Some(aid)
                        } else {
                            None
                        }
                    });
                let guard = AdmissionGuard::new(
                    state.clone(),
                    SettleParams {
                        user_id: snap.user_id,
                        api_key_id: snap.api_key_id,
                        group_id: snap.group.id,
                        req_id: req_id.to_string(),
                        actual_cost_micros: 0,
                        now_sec,
                        admitted_at_sec: now_sec,
                        today_midnight_tz_sec: midnight,
                        week_monday_midnight_tz_sec: week_monday,
                        account_id: None,
                        sticky_session_hash: sticky_hash,
                        sticky_ttl_sec: settings.scheduler.sticky_session_ttl_seconds,
                        expected_prev_sticky_account: sticky_account_id,
                    },
                    now,
                    user_rpm_limit,
                    group_rpm_limit,
                );
                return Ok((guard, sticky_account_id, resp_acc_id));
            }
            AdmitOutcome::CacheMiss { which } if attempt == 0 => {
                state
                    .hydrate_missing_quota(&which, snap.user_id, snap.api_key_id)
                    .await?;
            }
            AdmitOutcome::CacheMiss { .. } => {
                return Err(AppError::Redis(
                    "Quota cache hydration failed after retry".into(),
                ));
            }
            AdmitOutcome::Rejected { code, detail } => {
                if code.contains("CONCURRENCY") || code.contains("RPM") {
                    warn!(
                        req_id = %req_id,
                        user_id = snap.user_id,
                        api_key_id = snap.api_key_id,
                        group_id = snap.group.id,
                        code = %code,
                        detail = %detail,
                        "Redis Lua admission rejected request"
                    );
                    return Err(AppError::rate_limited(
                        code,
                        "Concurrency or RPM limit exceeded",
                        Some(2),
                    ));
                }
                debug!(
                    req_id = %req_id,
                    user_id = snap.user_id,
                    api_key_id = snap.api_key_id,
                    group_id = snap.group.id,
                    code = %code,
                    detail = %detail,
                    "Redis Lua admission rejected request"
                );
                return Err(AppError::quota_exceeded(
                    code,
                    "Quota limit exceeded or not allocated (0 USD); contact your administrator",
                ));
            }
        }
    }
    Err(AppError::Internal(anyhow::anyhow!(
        "Unreachable admission loop end"
    )))
}

fn check_inbound_client_gate(
    headers: &HeaderMap,
    policy: &apicloud_core::config::CodexClientPolicy,
) -> Result<InboundClientKind, AppError> {
    // BE-11: Unconditionally reject requests carrying Anthropic protocol headers even if UA is spoofed.
    if headers.contains_key("anthropic-version") || headers.contains_key("anthropic-beta") {
        debug!(
            has_anthropic_version = headers.contains_key("anthropic-version"),
            has_anthropic_beta = headers.contains_key("anthropic-beta"),
            enforce_allowed = policy.enforce_allowed_clients,
            "Inbound client unconditionally rejected by Anthropic protocol header guard"
        );
        return Err(AppError::forbidden(
            "CLIENT_NOT_ALLOWED",
            "Anthropic / Claude protocol headers are prohibited under MITNC-1.0",
        ));
    }

    // Inspect ALL User-Agent & originator header instances lossily (handling obs-text bytes and
    // duplicate headers) so Anthropic/Claude clients can never bypass rejection.
    for val in headers
        .get_all(header::USER_AGENT)
        .iter()
        .chain(headers.get_all("originator").iter())
    {
        let lossy = String::from_utf8_lossy(val.as_bytes());
        if apicloud_core::client_gate::is_anthropic_claude_ua(Some(lossy.as_ref())) {
            debug!(
                header_value = %lossy,
                enforce_allowed = policy.enforce_allowed_clients,
                "Inbound client unconditionally rejected by Anthropic/Claude guard"
            );
            return Err(AppError::forbidden(
                "CLIENT_NOT_ALLOWED",
                "Anthropic / Claude clients are prohibited under MITNC-1.0",
            ));
        }
    }

    let ua = headers.get(header::USER_AGENT).and_then(|v| v.to_str().ok());
    let originator = headers.get("originator").and_then(|v| v.to_str().ok());
    let stainless_lang = headers
        .get("x-stainless-lang")
        .and_then(|v| v.to_str().ok());
    let has_stainless_lang = is_valid_stainless_lang(stainless_lang);
    let res = enforce_gateway_client_allowlist(ua, originator, has_stainless_lang, policy);
    if let Err(ref e) = res {
        debug!(
            ua = ua.unwrap_or(""),
            originator = originator.unwrap_or(""),
            has_stainless_lang,
            enforce_allowed = policy.enforce_allowed_clients,
            enforce_codex_only = policy.enforce_codex_cli_only,
            err = %e,
            "Inbound client rejected by client gate"
        );
    }
    res
}

fn check_codex_client_gate(
    client_kind: InboundClientKind,
    account: &AccountSnapshot,
    policy: &apicloud_core::config::CodexClientPolicy,
) -> Result<(), AppError> {
    enforce_account_codex_only(client_kind, account, policy)
}

fn with_no_store_headers(mut resp: Response) -> Response {
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    resp
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InboundContentEncoding {
    Identity,
    Zstd,
    Gzip,
}

/// Parse RFC 9110 `Content-Encoding` across ALL header lines.
/// Allows at most one non-identity coding (`zstd`, `gzip`, `x-gzip`) to prevent stacked
/// compression amplification attacks.
fn parse_inbound_content_encoding(headers: &HeaderMap) -> Result<InboundContentEncoding, AppError> {
    let mut coding: Option<InboundContentEncoding> = None;
    for raw_val in headers.get_all(header::CONTENT_ENCODING) {
        let Ok(s) = raw_val.to_str() else {
            return Err(AppError::bad_request(
                "INVALID_CONTENT_ENCODING",
                "Invalid Content-Encoding header",
            ));
        };
        if s.bytes().any(|b| b < 0x20 && b != b'\t' || b == 0x7f) {
            return Err(AppError::bad_request(
                "INVALID_CONTENT_ENCODING",
                "Invalid Content-Encoding header",
            ));
        }
        for token in s.split(',') {
            let trimmed = token.trim();
            if trimmed.is_empty() {
                continue;
            }
            let lower = trimmed.to_ascii_lowercase();
            let parsed = match lower.as_str() {
                "identity" => continue,
                "zstd" => InboundContentEncoding::Zstd,
                "gzip" | "x-gzip" => InboundContentEncoding::Gzip,
                _ => {
                    return Err(AppError::unsupported_media_type(
                        "UNSUPPORTED_CONTENT_ENCODING",
                        "Unsupported Content-Encoding; supported values: zstd, gzip, identity",
                    ));
                }
            };
            if coding.is_some() {
                return Err(AppError::unsupported_media_type(
                    "UNSUPPORTED_CONTENT_ENCODING",
                    "Stacked Content-Encoding is not supported",
                ));
            }
            coding = Some(parsed);
        }
    }
    Ok(coding.unwrap_or(InboundContentEncoding::Identity))
}

/// Maximum linear growth step above 4 MiB during streaming decompression so large payloads
/// (e.g., 128 MiB + 1 B) never trigger a 2x capacity spike (256 MiB) in heap or semaphore budget.
const DECOMPRESS_MAX_GROWTH_STEP_BYTES: usize = 4 * 1024 * 1024;
const ZSTD_MAGIC: u32 = 0xFD2F_B528;
const ZSTD_SKIPPABLE_MAGIC_LO: u32 = 0x184D_2A50;
const ZSTD_SKIPPABLE_MAGIC_HI: u32 = 0x184D_2A5F;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ZstdFrameHeaderInfo {
    window_bytes: u64,
    frame_content_size: Option<u64>,
}

/// Parse the first standard RFC 8878 Zstd frame header (skipping up to 16 skippable frames)
/// to inspect its declared sliding window size and optional `Frame_Content_Size` before
/// allocating libzstd C-heap decoder buffers.
fn inspect_zstd_first_frame_header(data: &[u8]) -> Result<ZstdFrameHeaderInfo, AppError> {
    let invalid = || AppError::bad_request("INVALID_CONTENT_ENCODING", "Invalid zstd request body");
    let mut off = 0usize;
    let mut skipped = 0usize;
    loop {
        if data.len().saturating_sub(off) < 4 {
            return Err(invalid());
        }
        let magic = u32::from_le_bytes([data[off], data[off + 1], data[off + 2], data[off + 3]]);
        off += 4;
        if (ZSTD_SKIPPABLE_MAGIC_LO..=ZSTD_SKIPPABLE_MAGIC_HI).contains(&magic) {
            skipped += 1;
            if skipped > 16 || data.len().saturating_sub(off) < 4 {
                return Err(invalid());
            }
            let frame_len =
                u32::from_le_bytes([data[off], data[off + 1], data[off + 2], data[off + 3]])
                    as usize;
            off = off.checked_add(4).and_then(|v| v.checked_add(frame_len)).ok_or_else(invalid)?;
            if off > data.len() {
                return Err(invalid());
            }
            continue;
        }
        if magic != ZSTD_MAGIC {
            return Err(invalid());
        }
        if off >= data.len() {
            return Err(invalid());
        }
        let fhd = data[off];
        off += 1;
        // RFC 8878 §3.1.1.1.1: Reserved bit (bit 3) MUST be 0
        if (fhd & 0x08) != 0 {
            return Err(invalid());
        }
        let fcs_flag = fhd >> 6;
        let single_segment = (fhd & 0x20) != 0;
        let dict_id_flag = fhd & 0x03;

        let mut window_bytes = 0u64;
        if !single_segment {
            if off >= data.len() {
                return Err(invalid());
            }
            let wd = data[off];
            off += 1;
            let exponent = (wd >> 3) as u32;
            let mantissa = (wd & 0x07) as u64;
            let window_base = 1u64.checked_shl(10 + exponent).ok_or_else(invalid)?;
            window_bytes = window_base
                .checked_add((window_base / 8).saturating_mul(mantissa))
                .ok_or_else(invalid)?;
        }

        let dict_id_len: usize = match dict_id_flag {
            0 => 0,
            1 => 1,
            2 => 2,
            3 => 4,
            _ => unreachable!(),
        };
        off = off.checked_add(dict_id_len).ok_or_else(invalid)?;
        if off > data.len() {
            return Err(invalid());
        }

        let fcs_len: usize = match fcs_flag {
            0 => usize::from(single_segment),
            1 => 2,
            2 => 4,
            3 => 8,
            _ => unreachable!(),
        };
        if data.len().saturating_sub(off) < fcs_len {
            return Err(invalid());
        }
        let frame_content_size = match fcs_len {
            0 => None,
            1 => Some(u64::from(data[off])),
            2 => Some(u64::from(u16::from_le_bytes([data[off], data[off + 1]])) + 256),
            4 => Some(u64::from(u32::from_le_bytes([
                data[off],
                data[off + 1],
                data[off + 2],
                data[off + 3],
            ]))),
            8 => Some(u64::from_le_bytes([
                data[off],
                data[off + 1],
                data[off + 2],
                data[off + 3],
                data[off + 4],
                data[off + 5],
                data[off + 6],
                data[off + 7],
            ])),
            _ => unreachable!(),
        };
        if single_segment {
            window_bytes = frame_content_size.ok_or_else(invalid)?;
        }
        return Ok(ZstdFrameHeaderInfo {
            window_bytes,
            frame_content_size,
        });
    }
}

fn read_bounded_decompressed(
    mut reader: impl std::io::Read,
    initial_cap: usize,
    max_decoded_bytes: usize,
    budget: &apicloud_core::budget::BodyMemoryBudget,
    invalid_msg: &'static str,
) -> Result<(Vec<u8>, apicloud_core::budget::BodyMemoryPermit), AppError> {
    let mut permit = budget.try_acquire(1)?;
    let init_cap = initial_cap.min(max_decoded_bytes).min(64 * 1024);
    let mut out = Vec::new();
    if init_cap > 0 && permit.try_grow(budget, init_cap).is_ok() {
        let _ = out.try_reserve_exact(init_cap);
    }
    let mut buf = [0u8; 16 * 1024];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let new_len = out.len().saturating_add(n);
                if new_len > max_decoded_bytes {
                    return Err(AppError::payload_too_large(
                        "PAYLOAD_TOO_LARGE",
                        "Decompressed request body exceeds maximum allowed size",
                    ));
                }
                if new_len > out.capacity() {
                    let doubled = out.capacity().saturating_mul(2);
                    let stepped = out.capacity().saturating_add(DECOMPRESS_MAX_GROWTH_STEP_BYTES);
                    let preferred_cap = doubled.min(stepped).max(new_len).min(max_decoded_bytes);
                    let target_cap = if preferred_cap > new_len
                        && permit.try_grow(budget, preferred_cap).is_ok()
                    {
                        preferred_cap
                    } else {
                        permit.try_grow(budget, new_len)?;
                        new_len
                    };
                    out.try_reserve_exact(target_cap - out.len()).map_err(|_| {
                        AppError::service_unavailable(
                            ErrorPhase::Internal,
                            "GATEWAY_MEMORY_BUDGET_EXHAUSTED",
                            "Gateway is temporarily busy processing large payloads, please retry shortly",
                            Some(2),
                        )
                    })?;
                } else {
                    permit.try_grow(budget, new_len)?;
                }
                out.extend_from_slice(&buf[..n]);
            }
            Err(_) => {
                return Err(AppError::bad_request(
                    "INVALID_CONTENT_ENCODING",
                    invalid_msg,
                ));
            }
        }
    }
    Ok((out, permit))
}

/// Strictly bounded streaming decompression defending against zip bombs, concurrent budget
/// amplification, and malicious zstd `windowLog` C-heap OOM claims.
/// Supports up to RFC 8878 standard `window_log_max = 27` (128 MiB, bounded by half the memory
/// budget), accounts the libzstd window inside `BodyMemoryBudget` while active, and shrinks both
/// heap `Vec` capacity and `BodyMemoryPermit` to exact `out.len()` once decompression completes.
fn decompress_inbound_bounded(
    encoding: InboundContentEncoding,
    compressed: Bytes,
    compressed_permit: Option<apicloud_core::budget::BodyMemoryPermit>,
    max_decoded_bytes: usize,
    budget: &apicloud_core::budget::BodyMemoryBudget,
) -> Result<(Bytes, apicloud_core::budget::BodyMemoryPermit), AppError> {
    if encoding == InboundContentEncoding::Identity {
        if compressed.len() > max_decoded_bytes {
            return Err(AppError::payload_too_large(
                "PAYLOAD_TOO_LARGE",
                "Request body exceeds maximum allowed size",
            ));
        }
        let permit = match compressed_permit {
            Some(p) => p,
            None => budget.try_acquire(compressed.len())?,
        };
        return Ok((compressed, permit));
    }
    if compressed.is_empty() {
        return Err(AppError::bad_request(
            "INVALID_CONTENT_ENCODING",
            "Empty compressed request body",
        ));
    }
    let initial_cap = compressed.len().saturating_mul(3);
    let (mut out, mut decoded_permit) = match encoding {
        InboundContentEncoding::Identity => unreachable!(),
        InboundContentEncoding::Zstd => {
            let hdr = inspect_zstd_first_frame_header(compressed.as_ref())?;
            if hdr
                .frame_content_size
                .is_some_and(|fcs| fcs > max_decoded_bytes as u64)
            {
                return Err(AppError::payload_too_large(
                    "PAYLOAD_TOO_LARGE",
                    "Decompressed request body exceeds maximum allowed size",
                ));
            }
            // Allow up to RFC 8878 default 27 (128 MiB) while never letting a single frame's
            // C-heap window exceed half of `BodyMemoryBudget`.
            let max_window_cap_bytes = (budget.max_kb() as usize)
                .saturating_mul(512)
                .clamp(128 * 1024, 128 * 1024 * 1024);
            let max_allowed_log = max_window_cap_bytes.ilog2().clamp(17, 27);
            let max_allowed_window = 1u64 << max_allowed_log;
            if hdr.window_bytes > max_allowed_window {
                return Err(AppError::payload_too_large(
                    "PAYLOAD_TOO_LARGE",
                    "Zstd compression window exceeds gateway memory limit",
                ));
            }
            let req_win = (hdr.window_bytes as usize).max(128 * 1024);
            let effective_log = (usize::BITS - req_win.saturating_sub(1).leading_zeros())
                .clamp(17, max_allowed_log);
            let window_reserved_bytes = 1usize << effective_log;
            let _window_permit = budget.try_acquire(window_reserved_bytes)?;

            let mut dec = zstd::stream::read::Decoder::with_buffer(compressed.as_ref()).map_err(
                |_| {
                    AppError::bad_request(
                        "INVALID_CONTENT_ENCODING",
                        "Failed to initialize zstd request decoder",
                    )
                },
            )?;
            // Lock libzstd decoder to the exact reserved window log so concatenated frames
            // cannot claim a larger C-heap window than accounted in `_window_permit`.
            dec.window_log_max(effective_log).map_err(|_| {
                AppError::bad_request("INVALID_CONTENT_ENCODING", "Invalid zstd request body")
            })?;
            read_bounded_decompressed(
                dec,
                initial_cap,
                max_decoded_bytes,
                budget,
                "Failed to decompress zstd request body",
            )?
            // `dec` and `_window_permit` drop here, releasing libzstd C-heap window & permits.
        }
        InboundContentEncoding::Gzip => {
            let dec = flate2::read::MultiGzDecoder::new(std::io::Cursor::new(compressed.as_ref()));
            read_bounded_decompressed(
                dec,
                initial_cap,
                max_decoded_bytes,
                budget,
                "Failed to decompress gzip request body",
            )?
        }
    };
    // Release the compressed input buffer & its permit immediately before shrinking the output.
    drop(compressed);
    drop(compressed_permit);
    if out.capacity().saturating_sub(out.len()) > 16 * 1024 {
        out.shrink_to_fit();
    }
    decoded_permit.shrink_to(out.len());
    Ok((Bytes::from(out), decoded_permit))
}

/// Decode optional inbound `Content-Encoding` (`zstd` / `gzip`) AFTER auth + client gate,
/// enforcing `max_body_size_bytes` and charging `BodyMemoryBudget` incrementally during streaming
/// decompression (including zstd C-heap window memory) before shrinking to exact `decoded.len()`.
async fn decode_inbound_request_body(
    state: &AppState,
    headers: &HeaderMap,
    raw_body: Bytes,
) -> Result<(Bytes, Option<apicloud_core::budget::BodyMemoryPermit>), AppError> {
    let max_decoded = state.cfg.max_body_size_bytes;
    let encoding = parse_inbound_content_encoding(headers)?;
    if encoding == InboundContentEncoding::Identity {
        if raw_body.len() > max_decoded {
            return Err(AppError::payload_too_large(
                "PAYLOAD_TOO_LARGE",
                "Request body exceeds maximum allowed size",
            ));
        }
        let permit = state.body_budget.try_acquire(raw_body.len())?;
        return Ok((raw_body, Some(permit)));
    }
    if raw_body.is_empty() {
        return Err(AppError::bad_request(
            "INVALID_CONTENT_ENCODING",
            "Empty compressed request body",
        ));
    }
    let compressed_permit = state.body_budget.try_acquire(raw_body.len())?;
    let budget = state.body_budget.clone();
    let (decoded, decoded_permit) = tokio::task::spawn_blocking(move || {
        decompress_inbound_bounded(
            encoding,
            raw_body,
            Some(compressed_permit),
            max_decoded,
            &budget,
        )
    })
    .await
    .map_err(|_| AppError::Internal(anyhow::anyhow!("Inbound decompression task failed")))??;
    Ok((decoded, Some(decoded_permit)))
}

// =============================================================================
// 1. POST /v1/responses, /responses, /backend-api/codex/responses, /compact, /input_tokens
// =============================================================================

pub async fn responses_http(
    State(state): State<AppState>,
    OptionalPeerAddr(peer): OptionalPeerAddr,
    headers: HeaderMap,
    GatewayBytes(body): GatewayBytes,
) -> ApiResult<Response> {
    handle_responses_inner(state, peer, headers, body, "/v1/responses", false, false).await
}

pub async fn responses_compact(
    State(state): State<AppState>,
    OptionalPeerAddr(peer): OptionalPeerAddr,
    headers: HeaderMap,
    GatewayBytes(body): GatewayBytes,
) -> ApiResult<Response> {
    handle_responses_inner(
        state,
        peer,
        headers,
        body,
        "/v1/responses/compact",
        true,
        false,
    )
    .await
}

pub async fn responses_input_tokens(
    State(state): State<AppState>,
    OptionalPeerAddr(peer): OptionalPeerAddr,
    headers: HeaderMap,
    GatewayBytes(body): GatewayBytes,
) -> ApiResult<Response> {
    let settings = state.settings.load();
    let _client_kind = check_inbound_client_gate(&headers, &settings.codex_client)?;
    let (snap, _ip) = authenticate_gateway_key(&state, &headers, peer, true).await?;
    // R2-120: Rate-limit input_tokens per API key and reject non-object / duplicate-key JSON.
    if !check_ip_rate_limit(
        &state.redis,
        "v1_input_tokens",
        &snap.api_key_id.to_string(),
        120,
        60,
    )
    .await?
    {
        return Err(
            AppError::rate_limited("INPUT_TOKENS_RATE_LIMITED", "Too many requests", Some(10))
                .into(),
        );
    }
    let (body, _body_permit) = decode_inbound_request_body(&state, &headers, body).await?;
    let val = parse_unique_json_object(&body)?;
    let approx = estimate_input_tokens_safe(&val);
    Ok(with_no_store_headers(
        Json(json!({
            "object": "response.input_tokens",
            "input_tokens": approx
        }))
        .into_response(),
    ))
}

/// Sanitize upstream error body before returning to callers (F-027) or logging (F-081).
fn sanitize_upstream_error_message(raw: &str, status: u16) -> String {
    if status >= 500 {
        return "Upstream AI service is temporarily unavailable. Please retry shortly.".to_string();
    }
    if let Ok(v) = serde_json::from_str::<Value>(raw) {
        let msg = v
            .pointer("/error/message")
            .or_else(|| v.pointer("/response/error/message"))
            .or_else(|| v.get("message"))
            .and_then(|m| m.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let Some(m) = msg {
            return m.chars().take(300).collect();
        }
    }
    "Upstream rejected the request parameters.".to_string()
}

/// Dispatch HTTP request with optional backup proxy failover when primary proxy transport fails (R2-063, BE-16).
#[allow(clippy::too_many_arguments)]
async fn send_upstream_with_ct_and_proxy_failover(
    state: &AppState,
    acc: &AccountSnapshot,
    is_oauth: bool,
    primary_proxy: Option<&ProxySnapshot>,
    backup_proxy: Option<&ProxySnapshot>,
    upstream_url: &str,
    bearer: &str,
    content_type: &str,
    extra_headers: &[(String, String)],
    send_bytes: Bytes,
    compressed_zstd: bool,
    timeout: std::time::Duration,
    affinity_scope: Option<&str>,
) -> Result<(wreq::Response, Option<i64>), (String, bool, Option<i64>)> {
    let mut proxies_to_try: Vec<(Option<&ProxySnapshot>, Option<i64>)> =
        vec![(primary_proxy, primary_proxy.map(|p| p.id))];
    if let Some(bp) = backup_proxy {
        proxies_to_try.push((Some(bp), Some(bp.id)));
    } else if primary_proxy.is_some_and(|p| p.fallback_mode == "direct") {
        if !is_oauth {
            proxies_to_try.push((None, None));
        } else {
            warn!(
                account_id = acc.id,
                proxy_id = ?primary_proxy.map(|p| p.id),
                "Blocked direct fallback for OAuth account to prevent origin IP exposure"
            );
        }
    }

    let mut last_err = ("Upstream transport error".to_string(), false, primary_proxy.map(|p| p.id));
    for (idx, (px, px_id)) in proxies_to_try.iter().enumerate() {
        let cg = match if is_oauth {
            state.http_pool.acquire_oauth_client(acc.id, *px)
        } else {
            state.http_pool.acquire_apikey_client(acc.id, *px)
        } {
            Ok(g) => g,
            Err(e) => {
                last_err = (e.to_string(), false, *px_id);
                if idx + 1 < proxies_to_try.len() {
                    warn!(
                        account_id = acc.id,
                        proxy_id = ?px_id,
                        error = %e,
                        "Primary proxy client build failed; attempting backup proxy/fallback"
                    );
                }
                continue;
            }
        };
        let mut rb = cg
            .client()
            .post(upstream_url)
            .header("Authorization", format!("Bearer {bearer}"))
            .header("Content-Type", content_type);
        for (hk, hv) in extra_headers {
            rb = rb.header(hk.as_str(), hv.as_str());
        }
        let has_explicit_cookie = extra_headers
            .iter()
            .any(|(hk, _)| hk.eq_ignore_ascii_case("cookie"));
        if is_oauth
            && !has_explicit_cookie
            && let Some(cookie_hdr) = state
                .http_pool
                .infra_cookie_header_for_request_with_affinity(
                    acc.id,
                    *px_id,
                    upstream_url,
                    affinity_scope,
                )
        {
            rb = rb.header("Cookie", cookie_hdr);
        }
        if compressed_zstd {
            rb = rb.header("Content-Encoding", "zstd");
        }
        let body_for_try = send_bytes.clone();
        match tokio::time::timeout(timeout, rb.body(body_for_try).send()).await {
            Ok(Ok(r)) => {
                if is_oauth {
                    state
                        .http_pool
                        .record_infra_cookies_from_response_with_affinity(
                            acc.id,
                            *px_id,
                            upstream_url,
                            r.headers(),
                            affinity_scope,
                        );
                }
                return Ok((r, *px_id));
            }
            Ok(Err(e)) => {
                let cooldowns = state.settings.load().cooldowns.clone();
                let (h2_recorded, err_str) = state.http_pool.handle_transport_error(
                    acc.id,
                    *px_id,
                    &e,
                    Some(&cooldowns),
                );
                last_err = (err_str.clone(), false, *px_id);
                if idx + 1 < proxies_to_try.len() {
                    warn!(
                        account_id = acc.id,
                        proxy_id = ?px_id,
                        h2_recorded,
                        error = %err_str,
                        "Primary proxy transport failed; attempting backup proxy/fallback"
                    );
                }
            }
            Err(_) => {
                last_err = ("Upstream request timed out".to_string(), true, *px_id);
                if idx + 1 < proxies_to_try.len() {
                    warn!(
                        account_id = acc.id,
                        proxy_id = ?px_id,
                        "Primary proxy request timed out; attempting backup proxy/fallback"
                    );
                }
            }
        }
    }
    Err(last_err)
}

#[allow(clippy::too_many_arguments)]
async fn send_upstream_with_proxy_failover(
    state: &AppState,
    acc: &AccountSnapshot,
    is_oauth: bool,
    primary_proxy: Option<&ProxySnapshot>,
    backup_proxy: Option<&ProxySnapshot>,
    upstream_url: &str,
    bearer: &str,
    extra_headers: &[(String, String)],
    send_bytes: Bytes,
    compressed_zstd: bool,
    timeout: std::time::Duration,
    affinity_scope: Option<&str>,
) -> Result<(wreq::Response, Option<i64>), (String, bool, Option<i64>)> {
    send_upstream_with_ct_and_proxy_failover(
        state,
        acc,
        is_oauth,
        primary_proxy,
        backup_proxy,
        upstream_url,
        bearer,
        "application/json",
        extra_headers,
        send_bytes,
        compressed_zstd,
        timeout,
        affinity_scope,
    )
    .await
}

fn is_high_reasoning_effort(effort: Option<&str>) -> bool {
    effort.map(str::trim).is_some_and(|e| {
        e.eq_ignore_ascii_case("high")
            || e.eq_ignore_ascii_case("xhigh")
            || e.eq_ignore_ascii_case("max")
            || e.eq_ignore_ascii_case("ultra")
            || e.eq_ignore_ascii_case("persistent")
    })
}

static TEST_STREAM_IDLE_TIMEOUT_MS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// Loopback integration-test guard to temporarily shorten the 300s post-output SSE/WS/non-stream
/// idle timeout without sleeping 5 minutes. Production always keeps `0` (disabled).
#[doc(hidden)]
pub struct ScopedStreamIdleTimeoutGuard(u64);

impl Drop for ScopedStreamIdleTimeoutGuard {
    fn drop(&mut self) {
        TEST_STREAM_IDLE_TIMEOUT_MS.store(self.0, std::sync::atomic::Ordering::SeqCst);
    }
}

#[doc(hidden)]
pub fn override_stream_idle_timeout_ms_for_tests(ms: u64) -> ScopedStreamIdleTimeoutGuard {
    let prev = TEST_STREAM_IDLE_TIMEOUT_MS.swap(ms, std::sync::atomic::Ordering::SeqCst);
    ScopedStreamIdleTimeoutGuard(prev)
}

fn effective_post_output_idle_timeout(default_timeout: std::time::Duration) -> std::time::Duration {
    let override_ms = TEST_STREAM_IDLE_TIMEOUT_MS.load(std::sync::atomic::Ordering::Relaxed);
    if override_ms > 0 {
        std::time::Duration::from_millis(override_ms)
    } else {
        default_timeout
    }
}

static TEST_SSE_LOOP_COUNTER_ENABLED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
static TEST_SSE_LOOP_ITERS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Scoped test guard that counts iterations of the post-commit SSE `tokio::select!` loop
/// to deterministically detect SIGTERM busy-spin regressions without `libc` dependencies.
#[doc(hidden)]
pub struct ScopedSseLoopCounterGuard {
    prev_enabled: bool,
}

impl ScopedSseLoopCounterGuard {
    pub fn count(&self) -> usize {
        TEST_SSE_LOOP_ITERS.load(std::sync::atomic::Ordering::SeqCst)
    }

    pub fn reset(&self) {
        TEST_SSE_LOOP_ITERS.store(0, std::sync::atomic::Ordering::SeqCst);
    }
}

impl Drop for ScopedSseLoopCounterGuard {
    fn drop(&mut self) {
        TEST_SSE_LOOP_COUNTER_ENABLED
            .store(self.prev_enabled, std::sync::atomic::Ordering::SeqCst);
    }
}

#[doc(hidden)]
pub fn start_sse_loop_counter_for_tests() -> ScopedSseLoopCounterGuard {
    TEST_SSE_LOOP_ITERS.store(0, std::sync::atomic::Ordering::SeqCst);
    let prev_enabled =
        TEST_SSE_LOOP_COUNTER_ENABLED.swap(true, std::sync::atomic::Ordering::SeqCst);
    ScopedSseLoopCounterGuard { prev_enabled }
}

/// Extract `(code_lower, err_type_lower, raw_message)` from a WebSocket `response.failed`/`error`
/// JSON frame, matching `apicloud_openai::sse::locate_error_event_object` semantics:
/// only object-typed `/response/error` or `/error` are treated as nested error objects;
/// when falling back to root `&ev`, `err_type` is left empty so top-level `"type": "error"`
/// never pollutes `turn_error_type`.
fn extract_ws_error_fields(ev: &Value) -> (String, String, String) {
    let (err_obj, is_nested) = if let Some(obj) = ev.pointer("/response/error").filter(|v| v.is_object()) {
        (obj, true)
    } else if let Some(obj) = ev.get("error").filter(|v| v.is_object()) {
        (obj, true)
    } else {
        (ev, false)
    };
    let code = err_obj
        .get("code")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let err_type = if is_nested {
        err_obj
            .get("type")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase()
    } else {
        String::new()
    };
    let msg_raw = err_obj
        .get("message")
        .and_then(|x| x.as_str())
        .unwrap_or("Upstream WebSocket error")
        .to_string();
    (code, err_type, msg_raw)
}

#[cfg(test)]
fn is_h2_protocol_error(err_str: &str) -> bool {
    apicloud_openai::pool::is_h2_protocol_error_message(err_str)
}

fn resolve_ws_openai_beta(inbound_headers: &HeaderMap) -> String {
    if let Some(val) = inbound_headers
        .get("openai-beta")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        && let Some(suffix) = val.strip_prefix("responses_websockets=")
        && !suffix.is_empty()
        && suffix.len() <= 32
        && suffix
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return val.to_string();
    }
    "responses_websockets=2026-02-06".to_string()
}

const CODEX_HTTP_PASSTHROUGH_HEADERS: &[&str] = &[
    "conversation_id",
    "session_id",
    "session-id",
    "thread-id",
    "x-client-request-id",
    "x-codex-beta-features",
    "x-codex-installation-id",
    "x-codex-turn-metadata",
    "x-codex-window-id",
    "x-codex-routing-hint",
    "x-codex-exclude",
    "x-codex-exclude-stream-fields",
    "x-codex-parent-thread-id",
    "x-codex-guardian",
    "x-openai-subagent",
    "x-openai-memgen-request",
    "x-oai-attestation",
    "x-responses-lite",
    "x-openai-internal-codex-responses-lite",
];

const CODEX_WS_PASSTHROUGH_HEADERS: &[&str] = &[
    "conversation_id",
    "session-id",
    "session_id",
    "thread-id",
    "x-client-request-id",
    "x-responsesapi-include-timing-metrics",
    "traceparent",
    "tracestate",
    "x-codex-beta-features",
    "x-codex-installation-id",
    "x-codex-turn-metadata",
    "x-codex-window-id",
    "x-codex-routing-hint",
    "x-codex-exclude",
    "x-codex-exclude-stream-fields",
    "x-codex-parent-thread-id",
    "x-codex-guardian",
    "x-openai-subagent",
    "x-openai-memgen-request",
    "x-oai-attestation",
    "x-responses-lite",
    "x-openai-internal-codex-responses-lite",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SseAbortReason {
    None,
    ClientDisconnected,
    FirstOutputTimeout,
    IdleTimeout,
    UpstreamReadError,
    EmptyStream,
}

/// Normalize SSE post-commit `IdleTimeout` after a clean terminal `response.completed` so a slow
/// upstream TCP close never downgrades an already-completed response into a 504 or EWMA timeout.
fn normalize_post_commit_sse_abort(
    abort_reason: SseAbortReason,
    completed: bool,
    is_in_stream_fault: bool,
) -> SseAbortReason {
    if completed
        && !is_in_stream_fault
        && matches!(
            abort_reason,
            SseAbortReason::IdleTimeout | SseAbortReason::UpstreamReadError
        )
    {
        SseAbortReason::None
    } else {
        abort_reason
    }
}

/// Returns `true` only when a post-commit timeout occurred BEFORE any terminal SSE event
/// (`response.completed` / `response.failed` / `error`), preserving the single-terminal-frame invariant.
fn should_emit_post_commit_sse_timeout_error_frame(
    abort_reason: SseAbortReason,
    completed: bool,
    failed: bool,
) -> bool {
    matches!(
        abort_reason,
        SseAbortReason::FirstOutputTimeout | SseAbortReason::IdleTimeout
    ) && !completed
        && !failed
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SseReadWaitKind {
    PostCompleteDrain,
    DisconnectDrain,
    FirstOutput,
    Idle,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SseStageExit {
    Ready,
    SlowReasoningCommit,
    ProgressiveCommit,
    InvalidEncryptedContent,
    InStreamRateLimit(Option<u64>),
    InStreamCapacityShed(Option<u64>),
    InStreamOverload(Option<u64>),
    ReadError,
    EmptyEof,
    FirstOutputTimeout,
}

impl SseStageExit {
    fn as_str(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::SlowReasoningCommit => "slow_reasoning_commit",
            Self::ProgressiveCommit => "progressive_commit",
            Self::InvalidEncryptedContent => "invalid_encrypted_content",
            Self::InStreamRateLimit(_) => "in_stream_rate_limit",
            Self::InStreamCapacityShed(_) => "in_stream_capacity_shed",
            Self::InStreamOverload(_) => "in_stream_overload",
            Self::ReadError => "read_error",
            Self::EmptyEof => "empty_eof",
            Self::FirstOutputTimeout => "first_output_timeout",
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_responses_inner(
    state: AppState,
    peer: Option<SocketAddr>,
    headers: HeaderMap,
    raw_body: Bytes,
    inbound_endpoint: &'static str,
    is_compact: bool,
    from_chat_completions: bool,
) -> ApiResult<Response> {
    let started = Instant::now();
    let req_id = format!("req_{}", Uuid::now_v7().simple());
    let settings = state.settings.load();
    let client_kind = check_inbound_client_gate(&headers, &settings.codex_client)?;
    let (snap, client_ip) = authenticate_gateway_key(&state, &headers, peer, true).await?;

    let (raw_body, mut body_permit) =
        decode_inbound_request_body(&state, &headers, raw_body).await?;

    // R2-004 / R2-059: For `/v1/chat/completions`, parse once with UniqueTopLevelObject AFTER auth+budget,
    // keep original Chat Completions body for native API Key passthrough, and convert to Responses for OAuth!
    let (original_chat_val, parsed_val, mut meta) = if from_chat_completions {
        let chat_val = parse_unique_json_object(&raw_body)?;
        let resp_val = chat_completions_to_responses(&chat_val)?;
        let resp_bytes = serde_json::to_vec(&resp_val)
            .map_err(|e| AppError::Internal(anyhow::anyhow!(e)))?;
        let (pv, m) = parse_and_validate_ingress(&resp_bytes)?;
        (Some(chat_val), pv, m)
    } else {
        let (pv, m) = parse_and_validate_ingress(&raw_body)?;
        (None, pv, m)
    };

    if meta.model.is_empty() {
        return Err(AppError::bad_request("MODEL_REQUIRED", "Field 'model' is required").into());
    }
    if !snap.group.model_allowlist.allows(&meta.model) {
        return Err(AppError::not_found(
            "MODEL_NOT_ALLOWED",
            format!("Model '{}' is not enabled in this group", meta.model),
        )
        .into());
    }

    let estimated_input_tokens = estimate_input_tokens_safe(&parsed_val);
    let est_cost_micros = estimate_admission_cost_micros(
        &state,
        &snap,
        &meta.model,
        estimated_input_tokens,
        meta.service_tier.as_deref(),
    );

    let sticky_hash = derive_session_hash(&headers, meta.prompt_cache_key.as_deref());
    debug!(
        req_id = %req_id,
        endpoint = inbound_endpoint,
        client_kind = ?client_kind,
        user_id = snap.user_id,
        api_key_id = snap.api_key_id,
        group_id = snap.group.id,
        model = %meta.model,
        stream = meta.stream,
        is_compact,
        body_bytes = raw_body.len(),
        est_cost_micros,
        has_sticky = sticky_hash.is_some(),
        has_prev_resp = meta.previous_response_id.is_some(),
        reasoning_effort = ?meta.reasoning_effort,
        service_tier = ?meta.service_tier,
        client_ip = %client_ip,
        "Gateway HTTP request admitted for routing"
    );

    let (mut guard, sticky_aid, mut resp_aid) = match admit_with_rehydration(
        &state,
        &snap,
        &req_id,
        est_cost_micros,
        sticky_hash.clone(),
        meta.previous_response_id.clone(),
    )
    .await
    {
        Ok(x) => x,
        Err(e) => {
            record_local_429_if_needed(
                &state,
                &req_id,
                &snap,
                Some(&meta.model),
                inbound_endpoint,
                &e,
                started,
                &client_ip,
                &headers,
            );
            return Err(e.into());
        }
    };

    let mut cancel_audit = PreResponseCancelAuditGuard {
        state: state.clone(),
        req_id: req_id.clone(),
        snap: snap.clone(),
        model: Some(meta.model.clone()),
        endpoint: inbound_endpoint,
        started,
        client_ip: client_ip.clone(),
        headers: headers.clone(),
        account_id: None,
        proxy_id: None,
        armed: true,
    };

    let mut excluded: HashSet<i64> = HashSet::new();
    let mut refreshed_oauth_accounts: HashSet<i64> = HashSet::new();
    let mut last_codex_gate_err: Option<AppError> = None;
    let mut working_val = parsed_val;
    let mut body_modified = false;
    let mut compact_fallback_used = false;
    let mut stripped_encrypted_once = false;
    let mut zstd_fallback_retried = false;
    let mut force_same_account_once: Option<i64> = None;
    let mut last_fail_account_id: Option<i64> = None;
    let mut last_fail_proxy_id: Option<i64> = None;
    let mut last_fail_status: Option<i32> = None;
    let mut max_retry_after: Option<u64> = None;
    let mut first_output_timeout_switches: u32 = 0;
    let mut last_attempt_was_timeout = false;
    let mut skip_retry_backoff_once = false;
    let mut dispatched_hops: u32 = 0;
    let mut empty_stream_hops: u32 = 0;
    let mut all_hops_capacity_shed = true;
    let failover_wall_budget =
        compute_failover_wall_budget(settings.codex_client.first_output_timeout_seconds);

    let is_codex_client = matches!(client_kind, InboundClientKind::CodexOfficial);

    for attempt in 0..4 {
        if attempt > 0 {
            if started.elapsed() >= failover_wall_budget {
                let budget_err = if dispatched_hops > 0 && all_hops_capacity_shed {
                    AppError::upstream_service_unavailable(
                        "UPSTREAM_CAPACITY_SHED",
                        "Upstream temporarily shed request capacity",
                        ErrorCategory::CapacityShed,
                        None,
                    )
                } else if dispatched_hops > 0 && empty_stream_hops == dispatched_hops {
                    AppError::bad_gateway(
                        "UPSTREAM_EMPTY_STREAM",
                        "Upstream returned empty SSE stream without any events",
                    )
                } else if last_attempt_was_timeout {
                    AppError::gateway_timeout(
                        "UPSTREAM_FIRST_OUTPUT_TIMEOUT",
                        "Upstream request timed out before response headers",
                    )
                } else {
                    AppError::service_unavailable(
                        ErrorPhase::Upstream,
                        "UPSTREAM_FAILOVER_BUDGET_EXCEEDED",
                        "Upstream failover wall-clock budget exceeded",
                        Some(max_retry_after.unwrap_or(5).clamp(1, 300)),
                    )
                };
                record_gateway_error(
                    &state,
                    &req_id,
                    &snap,
                    last_fail_account_id,
                    last_fail_proxy_id,
                    Some(&meta.model),
                    inbound_endpoint,
                    &budget_err,
                    last_fail_status,
                    started,
                    &client_ip,
                    &headers,
                );
                guard.settle_now(0).await;
                cancel_audit.disarm();
                return Err(budget_err.into());
            }
            if skip_retry_backoff_once {
                skip_retry_backoff_once = false;
            } else {
                tokio::time::sleep(std::time::Duration::from_millis(
                    150 * (attempt as u64).min(3),
                ))
                .await;
            }
        }
        guard.release_current_account().await;

        let sched_req = ScheduleRequest {
            req_id: req_id.clone(),
            group_id: snap.group.id,
            model: meta.model.clone(),
            require_oauth_only: snap.group.require_oauth_only,
            require_apikey_only: !is_codex_client && settings.codex_client.enforce_codex_cli_only,
            exclude_free_plan: false,
            exclude_codex_cli_only_oauth: !is_codex_client,
            sticky_account_id: sticky_aid,
            response_account_id: force_same_account_once.take().or(resp_aid),
            excluded_accounts: excluded.clone(),
        };

        let mut scheduled = match state
            .scheduler
            .select_and_acquire(&sched_req, &settings.scheduler, &settings.quota_auto_pause)
            .await
        {
            Ok(s) => s,
            Err(err) => {
                // R2-239: Roll back RPM counters when zero upstream dispatch occurred
                if attempt == 0 {
                    guard.rollback_rpm_on_pre_dispatch_failure().await;
                }
                let final_err = if let Some(gate_err) = last_codex_gate_err {
                    gate_err
                } else if attempt > 0 && dispatched_hops > 0 && all_hops_capacity_shed {
                    AppError::upstream_service_unavailable(
                        "UPSTREAM_CAPACITY_SHED",
                        "Upstream temporarily shed request capacity",
                        ErrorCategory::CapacityShed,
                        None,
                    )
                } else if attempt > 0 && dispatched_hops > 0 && empty_stream_hops == dispatched_hops {
                    AppError::bad_gateway(
                        "UPSTREAM_EMPTY_STREAM",
                        "Upstream returned empty SSE stream without any events",
                    )
                } else {
                    err
                };
                record_gateway_error(
                    &state,
                    &req_id,
                    &snap,
                    last_fail_account_id,
                    last_fail_proxy_id,
                    Some(&meta.model),
                    inbound_endpoint,
                    &final_err,
                    last_fail_status,
                    started,
                    &client_ip,
                    &headers,
                );
                guard.settle_now(0).await;
                cancel_audit.disarm();
                return Err(final_err.into());
            }
        };

        guard.set_account_from_scheduled(&mut scheduled);
        let acc = &scheduled.account;
        cancel_audit.set_target(Some(acc.id), acc.proxy_id);

        if let Err(err) = check_codex_client_gate(client_kind, acc, &settings.codex_client) {
            excluded.insert(acc.id);
            last_codex_gate_err = Some(err);
            continue;
        }

        let upstream_model = acc.map_model(&meta.model);
        let force_tier = if snap.group.force_openai_ultrafast {
            Some("ultrafast")
        } else if snap.group.force_openai_fast {
            Some("priority")
        } else {
            None
        };

        // R2-059: Native `/v1/chat/completions` passthrough for API Key accounts; Responses bridge for OAuth.
        let use_native_chat_passthrough =
            from_chat_completions && !acc.auth_type.is_codex_oauth_like();
        let convert_response_to_chat = from_chat_completions && !use_native_chat_passthrough;

        let prepared = if use_native_chat_passthrough {
            prepare_upstream_chat_passthrough(
                acc,
                original_chat_val.as_ref().unwrap_or(&working_val),
                &upstream_model,
                force_tier,
            )
        } else {
            prepare_upstream_responses_request(
                &state,
                acc,
                &working_val,
                &raw_body,
                body_modified,
                &upstream_model,
                is_compact,
                force_tier,
                &headers,
                sticky_hash.as_deref(),
                snap.api_key_id,
                &settings.codex_client,
            )
        };

        let (upstream_url, outbound_body, is_oauth, bearer, extra_headers) = match prepared {
            Ok(p) => p,
            Err(e) => {
                // Missing credentials or config error -> skip account and failover instead of aborting pool (R2-149)
                dispatched_hops = dispatched_hops.saturating_add(1);
                all_hops_capacity_shed = false;
                last_fail_account_id = Some(acc.id);
                last_fail_proxy_id = acc.proxy_id;
                record_gateway_retry_error(
                    &state,
                    &req_id,
                    &snap,
                    Some(acc.id),
                    acc.proxy_id,
                    Some(&meta.model),
                    inbound_endpoint,
                    &e,
                    None,
                    started,
                    &client_ip,
                    &headers,
                );
                excluded.insert(acc.id);
                continue;
            }
        };

        // Auto-compress >= 16 KiB ChatGPT OAuth request bodies with zstd (unless explicitly disabled
        // on the account or already retried uncompressed after upstream rejection).
        let raw_outbound_bytes = outbound_body.len();
        let explicit_zstd = acc
            .extra
            .get("codex_request_compression")
            .and_then(|v| v.as_bool());
        let want_zstd = !zstd_fallback_retried
            && is_oauth
            && !is_compact
            && match explicit_zstd {
                Some(v) => v,
                None => raw_outbound_bytes >= AUTO_ZSTD_MIN_BYTES && attempt + 1 < 4,
            };
        let (send_bytes, use_zstd) = if want_zstd {
            let compressed = match compress_zstd_async(outbound_body.clone()).await {
                Ok(c) => c,
                Err(e) => {
                    cancel_audit.disarm();
                    return Err(e.into());
                }
            };
            if compressed.len() < raw_outbound_bytes {
                (compressed, true)
            } else {
                (outbound_body, false)
            }
        } else {
            (outbound_body, false)
        };

        let is_high_reasoning = is_high_reasoning_effort(meta.reasoning_effort.as_deref())
            || upstream_model.contains("o3")
            || upstream_model.contains("o4")
            || upstream_model.contains("pro");
        let first_output_timeout = {
            let secs = if is_high_reasoning {
                settings
                    .codex_client
                    .high_reasoning_first_output_timeout_seconds
                    .max(10)
            } else {
                settings.codex_client.first_output_timeout_seconds.max(5)
            };
            std::time::Duration::from_secs(secs)
        };
        let hop_first_output_timeout = if attempt > 0 {
            let rem_budget = failover_wall_budget.saturating_sub(started.elapsed());
            first_output_timeout.min(rem_budget.max(std::time::Duration::from_secs(1)))
        } else {
            first_output_timeout
        };

        let attempt_started = Instant::now();
        debug!(
            req_id = %req_id,
            attempt = attempt + 1,
            account_id = acc.id,
            account_name = %acc.name,
            proxy_id = ?acc.proxy_id,
            via_sticky = scheduled.via_sticky,
            is_oauth,
            upstream_model = %upstream_model,
            upstream_url = %redact_url_for_log(&upstream_url),
            outbound_bytes = send_bytes.len(),
            raw_outbound_bytes,
            compressed_zstd = use_zstd,
            timeout_secs = hop_first_output_timeout.as_secs(),
            "Dispatching upstream HTTP request"
        );

        let session_cookie_scope =
            build_session_cookie_affinity_scope(snap.api_key_id, sticky_hash.as_deref());
        let (upstream_resp, used_proxy_id) = match send_upstream_with_proxy_failover(
            &state,
            acc,
            is_oauth,
            scheduled.proxy.as_deref(),
            scheduled.backup_proxy.as_deref(),
            &upstream_url,
            &bearer,
            &extra_headers,
            send_bytes,
            use_zstd,
            hop_first_output_timeout,
            Some(&session_cookie_scope),
        )
        .await
        {
            Ok(pair) => pair,
            Err((err_str, is_timeout, failed_px_id)) => {
                dispatched_hops = dispatched_hops.saturating_add(1);
                all_hops_capacity_shed = false;
                last_fail_account_id = Some(acc.id);
                last_fail_proxy_id = failed_px_id;
                if is_timeout {
                    let timeout_cnt = state.ewma.record_stream_timeout(acc.id);
                    state
                        .ewma
                        .record_model_transient_failure(acc.id, &upstream_model);
                    if timeout_cnt >= 3 {
                        let _ = set_account_temp_unschedulable(
                            &state.db,
                            acc.id,
                            Utc::now() + Duration::seconds(300),
                            "stream_timeout_threshold",
                        )
                        .await;
                    }
                    first_output_timeout_switches = first_output_timeout_switches.saturating_add(1);
                    last_attempt_was_timeout = true;
                    let hop_err = AppError::gateway_timeout(
                        "UPSTREAM_FIRST_OUTPUT_TIMEOUT",
                        "Upstream request timed out before response headers",
                    );
                    if first_output_timeout_switches > 1 {
                        record_gateway_error(
                            &state,
                            &req_id,
                            &snap,
                            Some(acc.id),
                            failed_px_id,
                            Some(&meta.model),
                            inbound_endpoint,
                            &hop_err,
                            None,
                            started,
                            &client_ip,
                            &headers,
                        );
                        if timeout_cnt >= 3 {
                            state.trigger_scheduler_reload_and_broadcast();
                        }
                        guard.settle_now(0).await;
                        cancel_audit.disarm();
                        return Err(hop_err.into());
                    }
                    record_gateway_retry_error(
                        &state,
                        &req_id,
                        &snap,
                        Some(acc.id),
                        failed_px_id,
                        Some(&meta.model),
                        inbound_endpoint,
                        &hop_err,
                        None,
                        started,
                        &client_ip,
                        &headers,
                    );
                    if timeout_cnt >= 3 {
                        state.trigger_scheduler_reload_and_broadcast();
                    }
                    excluded.insert(acc.id);
                    continue;
                } else {
                    last_attempt_was_timeout = false;
                    let is_proxy_auth =
                        err_str.contains("authentication") || err_str.contains("407");
                    let cd_secs = if is_proxy_auth {
                        settings.cooldowns.proxy_auth_cooldown_seconds
                    } else {
                        settings.cooldowns.reachability_cooldown_seconds
                    };
                    max_retry_after = Some(max_retry_after.unwrap_or(0).max(cd_secs));
                    warn!(
                        req_id = %req_id,
                        account_id = acc.id,
                        proxy_id = ?failed_px_id,
                        error = %err_str,
                        "Upstream transport error"
                    );
                    let _ = set_account_temp_unschedulable(
                        &state.db,
                        acc.id,
                        Utc::now() + Duration::seconds(cd_secs as i64),
                        &format!("transport: {}", err_str.chars().take(160).collect::<String>()),
                    )
                    .await;
                    state.ewma.record_error(acc.id);
                    state
                        .ewma
                        .record_model_transient_failure(acc.id, &upstream_model);
                    let hop_msg = if is_proxy_auth {
                        "Upstream proxy authentication failed"
                    } else {
                        "Upstream transport connection failed"
                    };
                    let hop_err = AppError::upstream_service_unavailable(
                        "UPSTREAM_TRANSPORT_ERROR",
                        hop_msg,
                        ErrorCategory::TransportOrStream,
                        Some(cd_secs),
                    );
                    record_gateway_retry_error(
                        &state,
                        &req_id,
                        &snap,
                        Some(acc.id),
                        failed_px_id,
                        Some(&meta.model),
                        inbound_endpoint,
                        &hop_err,
                        None,
                        started,
                        &client_ip,
                        &headers,
                    );
                }
                excluded.insert(acc.id);
                state.trigger_scheduler_reload_and_broadcast();
                continue;
            }
        };

        let up_status = upstream_resp.status();
        let up_headers = upstream_resp.headers().clone();
        cancel_audit.set_target(Some(acc.id), used_proxy_id);
        let header_latency_ms = attempt_started.elapsed().as_millis() as f64;
        let inferred_sse = up_status.is_success()
            && up_headers.get(header::CONTENT_TYPE).is_none()
            && is_oauth
            && !is_compact;

        debug!(
            req_id = %req_id,
            attempt = attempt + 1,
            account_id = acc.id,
            status = up_status.as_u16(),
            header_latency_ms = header_latency_ms as i64,
            content_type = up_headers
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or(""),
            inferred_sse,
            has_turn_state = up_headers.contains_key("x-codex-turn-state"),
            "Received upstream HTTP response headers"
        );

        // R2-033 / LIVE P1-1: Throttle Codex 5h/7d rate-limit header persistence & cluster snapshot
        // reloads so unchanged headers do not amplify into per-request PG writes and Pub/Sub storms.
        if let Some(patch) = parse_codex_ratelimit_headers(&up_headers) {
            let now_utc = Utc::now();
            let decision = should_persist_codex_quota_patch(
                &acc.extra,
                &patch,
                &settings.quota_auto_pause,
                now_utc,
            );
            let should_broadcast = decision != QuotaPersistDecision::PersistQuiet;
            if allow_codex_quota_persist_for_patch(
                &state.node_id,
                acc.id,
                &acc.extra,
                &patch,
                decision,
                now_utc,
                Instant::now(),
            ) {
                let st_patch = state.clone();
                let aid = acc.id;
                tokio::spawn(async move {
                    if update_account_codex_extra(&st_patch.db, aid, patch, None)
                        .await
                        .is_ok()
                        && should_broadcast
                    {
                        st_patch.trigger_scheduler_reload_and_broadcast();
                    }
                });
            }
        }

        if !up_status.is_success() {
            let code_u16 = up_status.as_u16();
            last_fail_account_id = Some(acc.id);
            last_fail_proxy_id = used_proxy_id;
            last_fail_status = Some(code_u16 as i32);

            // R2-121 / R2-122: Bounded error body read (256 KiB, 10s).
            let cooldowns = state.settings.load().cooldowns.clone();
            let err_bytes = read_response_bytes_bounded_tracked(
                upstream_resp,
                MAX_ERROR_BODY_BYTES,
                std::time::Duration::from_secs(10),
                &state.http_pool,
                acc.id,
                used_proxy_id,
                Some(&cooldowns),
            )
            .await
            .unwrap_or_default();
            let err_text = String::from_utf8_lossy(&err_bytes).to_string();
            let err_lower = err_text.to_ascii_lowercase();

            if should_retry_zstd_uncompressed(
                use_zstd,
                zstd_fallback_retried,
                attempt,
                code_u16,
                &err_lower,
            ) {
                debug!(
                    req_id = %req_id,
                    account_id = acc.id,
                    status = code_u16,
                    attempt = attempt + 1,
                    "Upstream rejected zstd-compressed request body; retrying once uncompressed"
                );
                zstd_fallback_retried = true;
                force_same_account_once = Some(acc.id);
                skip_retry_backoff_once = true;
                last_attempt_was_timeout = false;
                continue;
            }

            // R2-049 / R2-119: `/compact` fallback checks `fb != meta.model && allowlist.allows(&fb)` and sets `body_modified=true`.
            if is_compact
                && !compact_fallback_used
                && matches!(code_u16, 400 | 404)
                && (err_lower.contains("model")
                    || err_lower.contains("unsupported")
                    || err_lower.contains("not found")
                    || err_lower.contains("compact"))
                && let Some(obj) = working_val.as_object_mut()
            {
                let fb = settings.codex_client.compact_fallback_model.trim().to_string();
                if !fb.is_empty() && fb != meta.model && snap.group.model_allowlist.allows(&fb) {
                    obj.insert("model".into(), Value::String(fb.clone()));
                    meta.model = fb;
                    cancel_audit.model = Some(meta.model.clone());
                    compact_fallback_used = true;
                    body_modified = true;
                    skip_retry_backoff_once = true;
                    last_attempt_was_timeout = false;
                    continue;
                }
            }

            last_attempt_was_timeout = false;
            let action = classify_upstream_error(code_u16, &up_headers, &err_text);
            debug!(
                req_id = %req_id,
                attempt = attempt + 1,
                account_id = acc.id,
                status = code_u16,
                action = ?action,
                subreason = ?apicloud_openai::upstream_error::extract_upstream_error_subreason(&err_text),
                "Classified non-2xx upstream HTTP error"
            );
            match action {
                UpstreamErrorAction::InvalidEncryptedContent => {
                    if !stripped_encrypted_once
                        && try_strip_encrypted_for_retry(&mut working_val, &err_lower)
                    {
                        stripped_encrypted_once = true;
                        body_modified = true;
                        skip_retry_backoff_once = true;
                        // R2-206: Clear response_account_id so retry doesn't pin back to conflicting account.
                        resp_aid = None;
                        continue;
                    }
                }
                UpstreamErrorAction::AccountDeactivated { ref snippet } => {
                    dispatched_hops = dispatched_hops.saturating_add(1);
                    all_hops_capacity_shed = false;
                    let _ = set_account_error(
                        &state.db,
                        acc.id,
                        &format!("Account deactivated: {snippet}"),
                    )
                    .await;
                    let hop_err = retry_app_err_for_upstream_action(code_u16, &action, &err_text);
                    record_gateway_retry_error(
                        &state,
                        &req_id,
                        &snap,
                        Some(acc.id),
                        used_proxy_id,
                        Some(&meta.model),
                        inbound_endpoint,
                        &hop_err,
                        Some(code_u16 as i32),
                        started,
                        &client_ip,
                        &headers,
                    );
                    state.ewma.record_error(acc.id);
                    excluded.insert(acc.id);
                    state.trigger_scheduler_reload_and_broadcast();
                    continue;
                }
                UpstreamErrorAction::IpNotAuthorized {
                    cooldown_secs,
                    ref snippet,
                } => {
                    dispatched_hops = dispatched_hops.saturating_add(1);
                    all_hops_capacity_shed = false;
                    if let Some(pid) = used_proxy_id {
                        state
                            .ewma
                            .record_proxy_waf_cooldown(pid, cooldown_secs.min(180));
                    }
                    max_retry_after = Some(max_retry_after.unwrap_or(0).max(cooldown_secs));
                    let _ = set_account_temp_unschedulable(
                        &state.db,
                        acc.id,
                        Utc::now() + Duration::seconds(cooldown_secs as i64),
                        &format!("proxy_ip_rejected: {snippet}"),
                    )
                    .await;
                    let hop_err = retry_app_err_for_upstream_action(code_u16, &action, &err_text);
                    record_gateway_retry_error(
                        &state,
                        &req_id,
                        &snap,
                        Some(acc.id),
                        used_proxy_id,
                        Some(&meta.model),
                        inbound_endpoint,
                        &hop_err,
                        Some(code_u16 as i32),
                        started,
                        &client_ip,
                        &headers,
                    );
                    state.ewma.record_error(acc.id);
                    excluded.insert(acc.id);
                    state.trigger_scheduler_reload_and_broadcast();
                    continue;
                }
                UpstreamErrorAction::CloudflareHtml403 { cooldown_secs } => {
                    dispatched_hops = dispatched_hops.saturating_add(1);
                    all_hops_capacity_shed = false;
                    if let Some(pid) = used_proxy_id {
                        state
                            .ewma
                            .record_proxy_waf_cooldown(pid, cooldown_secs.min(180));
                    }
                    max_retry_after = Some(max_retry_after.unwrap_or(0).max(cooldown_secs));
                    let _ = set_account_temp_unschedulable(
                        &state.db,
                        acc.id,
                        Utc::now() + Duration::seconds(cooldown_secs as i64),
                        "cloudflare_html_403",
                    )
                    .await;
                    let hop_err = retry_app_err_for_upstream_action(code_u16, &action, &err_text);
                    record_gateway_retry_error(
                        &state,
                        &req_id,
                        &snap,
                        Some(acc.id),
                        used_proxy_id,
                        Some(&meta.model),
                        inbound_endpoint,
                        &hop_err,
                        Some(code_u16 as i32),
                        started,
                        &client_ip,
                        &headers,
                    );
                    excluded.insert(acc.id);
                    state.trigger_scheduler_reload_and_broadcast();
                    continue;
                }
                UpstreamErrorAction::ForbiddenAccount {
                    cooldown_secs,
                    ref snippet,
                } => {
                    dispatched_hops = dispatched_hops.saturating_add(1);
                    all_hops_capacity_shed = false;
                    let f403_cnt = state.ewma.record_forbidden_403(acc.id);
                    if f403_cnt >= 3 {
                        let _ = set_account_error(
                            &state.db,
                            acc.id,
                            &format!("Repeated 403 forbidden ({f403_cnt}x): {snippet}"),
                        )
                        .await;
                    } else {
                        max_retry_after = Some(max_retry_after.unwrap_or(0).max(cooldown_secs));
                        let _ = set_account_temp_unschedulable(
                            &state.db,
                            acc.id,
                            Utc::now() + Duration::seconds(cooldown_secs as i64),
                            &format!("forbidden_403: {snippet}"),
                        )
                        .await;
                    }
                    let hop_err = retry_app_err_for_upstream_action(code_u16, &action, &err_text);
                    record_gateway_retry_error(
                        &state,
                        &req_id,
                        &snap,
                        Some(acc.id),
                        used_proxy_id,
                        Some(&meta.model),
                        inbound_endpoint,
                        &hop_err,
                        Some(code_u16 as i32),
                        started,
                        &client_ip,
                        &headers,
                    );
                    state.ewma.record_error(acc.id);
                    excluded.insert(acc.id);
                    state.trigger_scheduler_reload_and_broadcast();
                    continue;
                }
                UpstreamErrorAction::OAuthTokenInvalid {
                    missing_scope,
                    ref snippet,
                } => {
                    if is_oauth && !missing_scope && refreshed_oauth_accounts.insert(acc.id) {
                        // R2-013 / R2-124 / R2-228: Detached refresh distinguishes permanent vs transient!
                        match state.refresh_and_persist_oauth_token(acc.id).await {
                            OAuthRefreshOutcome::Refreshed(_) => {
                                skip_retry_backoff_once = true;
                                continue;
                            }
                            OAuthRefreshOutcome::InProgressOrTransient(reason) => {
                                dispatched_hops = dispatched_hops.saturating_add(1);
                                all_hops_capacity_shed = false;
                                let _ = set_account_temp_unschedulable(
                                    &state.db,
                                    acc.id,
                                    Utc::now() + Duration::seconds(30),
                                    &format!("oauth_refresh_transient: {reason}"),
                                )
                                .await;
                                let hop_err =
                                    retry_app_err_for_upstream_action(code_u16, &action, &reason);
                                record_gateway_retry_error(
                                    &state,
                                    &req_id,
                                    &snap,
                                    Some(acc.id),
                                    used_proxy_id,
                                    Some(&meta.model),
                                    inbound_endpoint,
                                    &hop_err,
                                    Some(code_u16 as i32),
                                    started,
                                    &client_ip,
                                    &headers,
                                );
                                excluded.insert(acc.id);
                                state.trigger_scheduler_reload_and_broadcast();
                                continue;
                            }
                            OAuthRefreshOutcome::PermanentlyRejected(reason) => {
                                dispatched_hops = dispatched_hops.saturating_add(1);
                                all_hops_capacity_shed = false;
                                let _ = set_account_error(
                                    &state.db,
                                    acc.id,
                                    &format!("OAuth refresh rejected: {reason}"),
                                )
                                .await;
                                let hop_err =
                                    retry_app_err_for_upstream_action(code_u16, &action, &reason);
                                record_gateway_retry_error(
                                    &state,
                                    &req_id,
                                    &snap,
                                    Some(acc.id),
                                    used_proxy_id,
                                    Some(&meta.model),
                                    inbound_endpoint,
                                    &hop_err,
                                    Some(code_u16 as i32),
                                    started,
                                    &client_ip,
                                    &headers,
                                );
                                excluded.insert(acc.id);
                                state.trigger_scheduler_reload_and_broadcast();
                                continue;
                            }
                        }
                    }
                    dispatched_hops = dispatched_hops.saturating_add(1);
                    all_hops_capacity_shed = false;
                    let msg = if missing_scope {
                        format!("OAuth missing scope (re-authorize required): {snippet}")
                    } else {
                        format!("Upstream 401: {snippet}")
                    };
                    let _ = set_account_error(&state.db, acc.id, &msg).await;
                    let hop_err = retry_app_err_for_upstream_action(code_u16, &action, &msg);
                    record_gateway_retry_error(
                        &state,
                        &req_id,
                        &snap,
                        Some(acc.id),
                        used_proxy_id,
                        Some(&meta.model),
                        inbound_endpoint,
                        &hop_err,
                        Some(code_u16 as i32),
                        started,
                        &client_ip,
                        &headers,
                    );
                    state.trigger_scheduler_reload_and_broadcast();
                    excluded.insert(acc.id);
                    continue;
                }
                UpstreamErrorAction::UsageLimitOrQuota { retry_after_secs } => {
                    dispatched_hops = dispatched_hops.saturating_add(1);
                    all_hops_capacity_shed = false;
                    let ra = retry_after_secs
                        .unwrap_or(settings.cooldowns.rate_limit_429_default_seconds)
                        .min(settings.cooldowns.retry_after_max_seconds);
                    max_retry_after = Some(max_retry_after.unwrap_or(0).max(ra));
                    let _ = set_account_rate_limited(
                        &state.db,
                        acc.id,
                        Utc::now() + Duration::seconds(ra as i64),
                    )
                    .await;
                    let hop_err = retry_app_err_for_upstream_action(code_u16, &action, &err_text);
                    record_gateway_retry_error(
                        &state,
                        &req_id,
                        &snap,
                        Some(acc.id),
                        used_proxy_id,
                        Some(&meta.model),
                        inbound_endpoint,
                        &hop_err,
                        Some(code_u16 as i32),
                        started,
                        &client_ip,
                        &headers,
                    );
                    state.ewma.record_error(acc.id);
                    excluded.insert(acc.id);
                    state.trigger_scheduler_reload_and_broadcast();
                    continue;
                }
                UpstreamErrorAction::CapacityShed { .. } => {
                    dispatched_hops = dispatched_hops.saturating_add(1);
                    let hop_err = retry_app_err_for_upstream_action(code_u16, &action, &err_text);
                    record_gateway_retry_error(
                        &state,
                        &req_id,
                        &snap,
                        Some(acc.id),
                        used_proxy_id,
                        Some(&meta.model),
                        inbound_endpoint,
                        &hop_err,
                        Some(code_u16 as i32),
                        started,
                        &client_ip,
                        &headers,
                    );
                    excluded.insert(acc.id);
                    continue;
                }
                UpstreamErrorAction::ServerOverloaded { retry_after_secs } => {
                    dispatched_hops = dispatched_hops.saturating_add(1);
                    all_hops_capacity_shed = false;
                    let _ = state.ewma.record_overload(acc.id);
                    state
                        .ewma
                        .record_model_transient_failure(acc.id, &upstream_model);
                    let backoff = state.ewma.get(acc.id).overload_backoff_seconds(
                        settings.cooldowns.overload_529_default_seconds,
                        settings.cooldowns.retry_after_max_seconds,
                    );
                    let cd = retry_after_secs
                        .unwrap_or(backoff)
                        .max(backoff)
                        .min(settings.cooldowns.retry_after_max_seconds);
                    max_retry_after = Some(max_retry_after.unwrap_or(0).max(cd));
                    let _ = set_account_overload(
                        &state.db,
                        acc.id,
                        Utc::now() + Duration::seconds(cd as i64),
                    )
                    .await;
                    let hop_err = retry_app_err_for_upstream_action(code_u16, &action, &err_text);
                    record_gateway_retry_error(
                        &state,
                        &req_id,
                        &snap,
                        Some(acc.id),
                        used_proxy_id,
                        Some(&meta.model),
                        inbound_endpoint,
                        &hop_err,
                        Some(code_u16 as i32),
                        started,
                        &client_ip,
                        &headers,
                    );
                    excluded.insert(acc.id);
                    state.trigger_scheduler_reload_and_broadcast();
                    continue;
                }
                UpstreamErrorAction::ClientOrPolicyError => {}
            }

            let is_client_policy = matches!(
                action,
                UpstreamErrorAction::ClientOrPolicyError
                    | UpstreamErrorAction::InvalidEncryptedContent
            );
            if !is_client_policy && code_u16 >= 500 {
                state
                    .ewma
                    .record_model_transient_failure(acc.id, &upstream_model);
            }
            let safe_msg = sanitize_upstream_error_message(&err_text, code_u16);
            let category = classify_client_4xx_category(code_u16, &err_text);
            let app_err = AppError::Api {
                status: code_u16,
                code: "UPSTREAM_ERROR".into(),
                error_type: if is_client_policy {
                    "invalid_request_error".into()
                } else {
                    "upstream_error".into()
                },
                message: safe_msg,
                phase: if is_client_policy {
                    ErrorPhase::Client
                } else {
                    ErrorPhase::Upstream
                },
                category,
                retry_after: None,
            };
            record_gateway_error_inner(
                &state,
                &req_id,
                &snap,
                Some(acc.id),
                used_proxy_id,
                Some(&meta.model),
                inbound_endpoint,
                &app_err,
                Some(code_u16 as i32),
                started,
                &client_ip,
                &headers,
                !is_client_policy,
                if is_client_policy {
                    GatewayErrorLogKind::TerminalNonSlaClient
                } else {
                    GatewayErrorLogKind::TerminalSla
                },
            );
            guard.settle_now(0).await;
            cancel_audit.disarm();
            return Err(app_err.into());
        }

        // Release inbound body budget immediately once upstream accepted (2xx).
        drop(body_permit.take());

        observe_codex_models_etag_hint(
            &state,
            &snap.group,
            client_kind,
            &headers,
            &up_headers,
        );

        let is_sse_upstream = up_headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.contains("text/event-stream"))
            .unwrap_or(is_oauth && !is_compact);

        if is_sse_upstream && meta.stream {
            let mut stream = upstream_resp.bytes_stream();
            let mut inspector = SseFrameInspector::new();
            let mut stage = FirstOutputStage::default();
            let mut staged_chunks_count: usize = 0;
            let mut first_token_ms: Option<i32> = None;
            let mut attempt_first_frame_ms: Option<f64> = None;
            let mut safety_buffering_deadline_capped = false;
            let mut progress_commit_deadline_capped = false;
            let mut hop2_commit_deadline_capped = false;
            let mut stage_exit = SseStageExit::Ready;
            let mut stage_eof = false;
            let mut stage_is_pure_empty = false;

            let use_slow_reasoning_commit =
                is_high_reasoning && first_output_timeout >= std::time::Duration::from_secs(20);
            let stage_budget = if attempt > 0 {
                let rem_budget = failover_wall_budget.saturating_sub(started.elapsed());
                hop_first_output_timeout.min(rem_budget.max(std::time::Duration::from_secs(1)))
            } else {
                hop_first_output_timeout
            };
            let mut stage_deadline = if use_slow_reasoning_commit {
                Instant::now() + std::time::Duration::from_secs(15).min(stage_budget)
            } else {
                Instant::now() + stage_budget
            };
            loop {
                let remaining = stage_deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    let saw_progress_commit = inspector.telemetry.saw_progress_lifecycle
                        && inspector.telemetry.staged_event_count >= 2;
                    stage_exit = classify_sse_stage_timeout_exit(
                        use_slow_reasoning_commit,
                        inspector.telemetry.saw_safety_buffering,
                        saw_progress_commit,
                        progress_commit_deadline_capped,
                        attempt,
                        inspector.telemetry.staged_event_count,
                        first_output_timeout_switches,
                    );
                    if matches!(stage_exit, SseStageExit::SlowReasoningCommit)
                        && !use_slow_reasoning_commit
                    {
                        info!(
                            req_id = %req_id,
                            attempt = attempt + 1,
                            account_id = acc.id,
                            staged_events = inspector.telemetry.staged_event_count,
                            saw_safety_buffering = inspector.telemetry.saw_safety_buffering,
                            first_output_timeout_switches,
                            "Committing SSE 200 with keepalive instead of failing over or returning 504"
                        );
                    } else if matches!(stage_exit, SseStageExit::FirstOutputTimeout) {
                        warn!(account_id = acc.id, "Upstream SSE first-output timeout during staging");
                    }
                    break;
                }
                match tokio::time::timeout(remaining, stream.next()).await {
                    Ok(Some(Ok(chunk))) => {
                        inspector.feed(&chunk);
                        if attempt_first_frame_ms.is_none()
                            && (inspector.telemetry.staged_event_count > 0
                                || inspector.saw_semantic_output
                                || inspector.telemetry.completed)
                        {
                            attempt_first_frame_ms =
                                Some(attempt_started.elapsed().as_millis() as f64);
                        }
                        if inspector.telemetry.saw_progress_lifecycle
                            && inspector.telemetry.staged_event_count >= 2
                            && !progress_commit_deadline_capped
                        {
                            progress_commit_deadline_capped = true;
                            let cap = Instant::now() + SSE_PROGRESS_COMMIT_GRACE.min(stage_budget);
                            if cap < stage_deadline {
                                stage_deadline = cap;
                            }
                            debug!(
                                req_id = %req_id,
                                account_id = acc.id,
                                staged_events = inspector.telemetry.staged_event_count,
                                "Observed upstream progress lifecycle during SSE staging; capping stage deadline for fast progressive commit"
                            );
                        }
                        if inspector.telemetry.saw_safety_buffering
                            && !safety_buffering_deadline_capped
                        {
                            safety_buffering_deadline_capped = true;
                            let cap =
                                Instant::now() + std::time::Duration::from_secs(15).min(stage_budget);
                            if cap < stage_deadline {
                                stage_deadline = cap;
                            }
                            debug!(
                                req_id = %req_id,
                                account_id = acc.id,
                                "Observed safety_buffering event during SSE staging; capping stage deadline to commit keepalive"
                            );
                        }
                        if attempt > 0
                            && first_output_timeout_switches >= 1
                            && inspector.telemetry.staged_event_count > 0
                            && !hop2_commit_deadline_capped
                        {
                            hop2_commit_deadline_capped = true;
                            let cap =
                                Instant::now() + std::time::Duration::from_secs(15).min(stage_budget);
                            if cap < stage_deadline {
                                stage_deadline = cap;
                            }
                            debug!(
                                req_id = %req_id,
                                attempt = attempt + 1,
                                account_id = acc.id,
                                staged_events = inspector.telemetry.staged_event_count,
                                "Hop 2 received SSE progress event after prior timeout; capping stage deadline to commit keepalive"
                            );
                        }
                        if inspector.telemetry.invalid_encrypted_content
                            && !inspector.saw_semantic_output
                        {
                            let _ = stage.push(chunk);
                            staged_chunks_count = staged_chunks_count.saturating_add(1);
                            stage_exit = SseStageExit::InvalidEncryptedContent;
                            break;
                        }
                        if inspector.telemetry.in_stream_rate_limit
                            && !inspector.saw_semantic_output
                        {
                            stage_exit =
                                SseStageExit::InStreamRateLimit(inspector.telemetry.retry_after_seconds);
                            break;
                        }
                        if inspector.telemetry.in_stream_capacity_shed
                            && !inspector.saw_semantic_output
                        {
                            stage_exit = SseStageExit::InStreamCapacityShed(
                                inspector.telemetry.retry_after_seconds,
                            );
                            break;
                        }
                        if inspector.telemetry.in_stream_overload
                            && !inspector.saw_semantic_output
                        {
                            stage_exit =
                                SseStageExit::InStreamOverload(inspector.telemetry.retry_after_seconds);
                            break;
                        }
                        let within_stage_cap = stage.push(chunk);
                        staged_chunks_count = staged_chunks_count.saturating_add(1);
                        // R2-040: Break staging immediately on `telemetry.failed` or when 4 MiB stage cap is reached!
                        if inspector.saw_semantic_output
                            || inspector.telemetry.completed
                            || inspector.telemetry.failed
                            || !within_stage_cap
                        {
                            if inspector.saw_semantic_output || inspector.telemetry.completed {
                                first_token_ms = Some(started.elapsed().as_millis() as i32);
                            }
                            stage_exit = SseStageExit::Ready;
                            break;
                        }
                    }
                    Ok(Some(Err(e))) => {
                        let cooldowns = state.settings.load().cooldowns.clone();
                        let (h2_recorded, safe_err) = state.http_pool.handle_transport_error(
                            acc.id,
                            used_proxy_id,
                            &e,
                            Some(&cooldowns),
                        );
                        warn!(
                            account_id = acc.id,
                            proxy_id = ?used_proxy_id,
                            h2_recorded,
                            error = %safe_err,
                            "Upstream SSE read error during staging"
                        );
                        stage_exit = SseStageExit::ReadError;
                        break;
                    }
                    Ok(None) => {
                        stage_eof = true;
                        break;
                    }
                    Err(_) => {
                        let saw_progress_commit = inspector.telemetry.saw_progress_lifecycle
                            && inspector.telemetry.staged_event_count >= 2;
                        stage_exit = classify_sse_stage_timeout_exit(
                            use_slow_reasoning_commit,
                            inspector.telemetry.saw_safety_buffering,
                            saw_progress_commit,
                            progress_commit_deadline_capped,
                            attempt,
                            inspector.telemetry.staged_event_count,
                            first_output_timeout_switches,
                        );
                        if matches!(stage_exit, SseStageExit::SlowReasoningCommit)
                            && !use_slow_reasoning_commit
                        {
                            info!(
                                req_id = %req_id,
                                attempt = attempt + 1,
                                account_id = acc.id,
                                staged_events = inspector.telemetry.staged_event_count,
                                saw_safety_buffering = inspector.telemetry.saw_safety_buffering,
                                first_output_timeout_switches,
                                "Committing SSE 200 with keepalive instead of failing over or returning 504"
                            );
                        } else if matches!(stage_exit, SseStageExit::FirstOutputTimeout) {
                            warn!(account_id = acc.id, "Upstream SSE first-output timeout during staging");
                        }
                        break;
                    }
                }
            }

            // R2-040 / R2-123: Flush trailing unterminated SSE frame on early EOF before checking fault/empty stream!
            if stage_eof {
                inspector.finish();
                if inspector.telemetry.invalid_encrypted_content && !inspector.saw_semantic_output {
                    stage_exit = SseStageExit::InvalidEncryptedContent;
                } else if inspector.telemetry.in_stream_rate_limit && !inspector.saw_semantic_output
                {
                    stage_exit =
                        SseStageExit::InStreamRateLimit(inspector.telemetry.retry_after_seconds);
                } else if inspector.telemetry.in_stream_capacity_shed
                    && !inspector.saw_semantic_output
                {
                    stage_exit =
                        SseStageExit::InStreamCapacityShed(inspector.telemetry.retry_after_seconds);
                } else if inspector.telemetry.in_stream_overload && !inspector.saw_semantic_output {
                    stage_exit =
                        SseStageExit::InStreamOverload(inspector.telemetry.retry_after_seconds);
                } else if !inspector.saw_semantic_output
                    && !inspector.telemetry.completed
                    && !inspector.telemetry.failed
                {
                    // Empty SSE stream (or 200 non-SSE plain text) without output or completion
                    // -> treat as transient upstream failure and failover!
                    stage_is_pure_empty = inspector.telemetry.staged_event_count == 0
                        && !inspector.telemetry.saw_done_sentinel
                        && !inspector.saw_semantic_output;
                    if stage_is_pure_empty {
                        let safe_preview =
                            sanitize_non_event_preview(&inspector.telemetry.non_event_preview);
                        warn!(
                            req_id = %req_id,
                            account_id = acc.id,
                            preview = %safe_preview,
                            "Upstream HTTP 200 returned empty SSE stream or non-SSE body during staging"
                        );
                    } else {
                        warn!(account_id = acc.id, "Upstream SSE ended prematurely with empty output");
                    }
                    stage_exit = SseStageExit::EmptyEof;
                } else {
                    stage_exit = SseStageExit::Ready;
                }
            }

            info!(
                req_id = %req_id,
                account_id = acc.id,
                staged_chunks = staged_chunks_count,
                staged_bytes = stage.buffered_bytes(),
                staged_events = inspector.telemetry.staged_event_count,
                seen_event_types = ?inspector.telemetry.seen_event_types,
                elapsed_ms = attempt_started.elapsed().as_millis() as i64,
                exit_reason = stage_exit.as_str(),
                upstream_status = 200u16,
                "SSE staging exited"
            );

            match stage_exit {
                SseStageExit::InvalidEncryptedContent => {
                    last_attempt_was_timeout = false;
                    let stage_err_lower = inspector
                        .telemetry
                        .error_message
                        .as_deref()
                        .unwrap_or("")
                        .to_ascii_lowercase();
                    if !stripped_encrypted_once
                        && try_strip_encrypted_for_retry(&mut working_val, &stage_err_lower)
                    {
                        stripped_encrypted_once = true;
                        body_modified = true;
                        skip_retry_backoff_once = true;
                        resp_aid = None;
                        continue;
                    }
                }
                SseStageExit::InStreamRateLimit(retry_after_hint) => {
                    dispatched_hops = dispatched_hops.saturating_add(1);
                    all_hops_capacity_shed = false;
                    last_attempt_was_timeout = false;
                    let ra = retry_after_hint
                        .unwrap_or(settings.cooldowns.rate_limit_429_default_seconds)
                        .min(settings.cooldowns.retry_after_max_seconds);
                    max_retry_after = Some(max_retry_after.unwrap_or(0).max(ra));
                    last_fail_account_id = Some(acc.id);
                    last_fail_proxy_id = used_proxy_id;
                    last_fail_status = Some(200);
                    let hop_err = AppError::upstream_rate_limited(
                        "UPSTREAM_SSE_RATE_LIMITED",
                        "Upstream SSE stream reported rate limit during staging",
                        Some(ra),
                    );
                    record_gateway_retry_error(
                        &state,
                        &req_id,
                        &snap,
                        Some(acc.id),
                        used_proxy_id,
                        Some(&meta.model),
                        inbound_endpoint,
                        &hop_err,
                        Some(200),
                        started,
                        &client_ip,
                        &headers,
                    );
                    let _ = set_account_rate_limited(
                        &state.db,
                        acc.id,
                        Utc::now() + Duration::seconds(ra as i64),
                    )
                    .await;
                    state.ewma.record_error(acc.id);
                    excluded.insert(acc.id);
                    state.trigger_scheduler_reload_and_broadcast();
                    continue;
                }
                SseStageExit::InStreamCapacityShed(_) => {
                    dispatched_hops = dispatched_hops.saturating_add(1);
                    last_attempt_was_timeout = false;
                    last_fail_account_id = Some(acc.id);
                    last_fail_proxy_id = used_proxy_id;
                    last_fail_status = Some(200);
                    let hop_err = AppError::upstream_service_unavailable(
                        "UPSTREAM_SSE_CAPACITY_SHED",
                        "Upstream SSE stream shed capacity during staging",
                        ErrorCategory::CapacityShed,
                        None,
                    );
                    record_gateway_retry_error(
                        &state,
                        &req_id,
                        &snap,
                        Some(acc.id),
                        used_proxy_id,
                        Some(&meta.model),
                        inbound_endpoint,
                        &hop_err,
                        Some(200),
                        started,
                        &client_ip,
                        &headers,
                    );
                    excluded.insert(acc.id);
                    continue;
                }
                SseStageExit::FirstOutputTimeout => {
                    dispatched_hops = dispatched_hops.saturating_add(1);
                    all_hops_capacity_shed = false;
                    last_fail_account_id = Some(acc.id);
                    last_fail_proxy_id = used_proxy_id;
                    last_fail_status = Some(200);
                    let timeout_cnt = state.ewma.record_stream_timeout(acc.id);
                    state
                        .ewma
                        .record_model_transient_failure(acc.id, &upstream_model);
                    if timeout_cnt >= 3 {
                        let _ = set_account_temp_unschedulable(
                            &state.db,
                            acc.id,
                            Utc::now() + Duration::seconds(300),
                            "stream_timeout_threshold",
                        )
                        .await;
                    }
                    first_output_timeout_switches = first_output_timeout_switches.saturating_add(1);
                    last_attempt_was_timeout = true;
                    let hop_err = AppError::gateway_timeout(
                        "UPSTREAM_SSE_FIRST_OUTPUT_TIMEOUT",
                        "Upstream SSE stream timed out before first output",
                    );
                    if first_output_timeout_switches > 1 {
                        record_gateway_error(
                            &state,
                            &req_id,
                            &snap,
                            Some(acc.id),
                            used_proxy_id,
                            Some(&meta.model),
                            inbound_endpoint,
                            &hop_err,
                            Some(200),
                            started,
                            &client_ip,
                            &headers,
                        );
                        if timeout_cnt >= 3 {
                            state.trigger_scheduler_reload_and_broadcast();
                        }
                        guard.settle_now(0).await;
                        cancel_audit.disarm();
                        return Err(hop_err.into());
                    }
                    record_gateway_retry_error(
                        &state,
                        &req_id,
                        &snap,
                        Some(acc.id),
                        used_proxy_id,
                        Some(&meta.model),
                        inbound_endpoint,
                        &hop_err,
                        Some(200),
                        started,
                        &client_ip,
                        &headers,
                    );
                    if timeout_cnt >= 3 {
                        state.trigger_scheduler_reload_and_broadcast();
                    }
                    excluded.insert(acc.id);
                    continue;
                }
                SseStageExit::ReadError => {
                    dispatched_hops = dispatched_hops.saturating_add(1);
                    all_hops_capacity_shed = false;
                    last_attempt_was_timeout = false;
                    last_fail_account_id = Some(acc.id);
                    last_fail_proxy_id = used_proxy_id;
                    last_fail_status = Some(200);
                    let hop_err = AppError::upstream_service_unavailable(
                        "UPSTREAM_SSE_STAGE_READ_ERROR",
                        "Upstream SSE stream read error during staging",
                        ErrorCategory::TransportOrStream,
                        Some(30),
                    );
                    record_gateway_retry_error(
                        &state,
                        &req_id,
                        &snap,
                        Some(acc.id),
                        used_proxy_id,
                        Some(&meta.model),
                        inbound_endpoint,
                        &hop_err,
                        Some(200),
                        started,
                        &client_ip,
                        &headers,
                    );
                    state.ewma.record_error(acc.id);
                    state
                        .ewma
                        .record_model_transient_failure(acc.id, &upstream_model);
                    let _ = set_account_temp_unschedulable(
                        &state.db,
                        acc.id,
                        Utc::now() + Duration::seconds(30),
                        "sse_stage_read_error",
                    )
                    .await;
                    excluded.insert(acc.id);
                    state.trigger_scheduler_reload_and_broadcast();
                    continue;
                }
                SseStageExit::EmptyEof => {
                    dispatched_hops = dispatched_hops.saturating_add(1);
                    if stage_is_pure_empty {
                        empty_stream_hops = empty_stream_hops.saturating_add(1);
                    }
                    all_hops_capacity_shed = false;
                    last_attempt_was_timeout = false;
                    last_fail_account_id = Some(acc.id);
                    last_fail_proxy_id = used_proxy_id;
                    last_fail_status = Some(200);
                    let hop_err = if stage_is_pure_empty {
                        AppError::bad_gateway(
                            "UPSTREAM_EMPTY_STREAM",
                            "Upstream returned empty SSE stream without any events",
                        )
                    } else {
                        AppError::upstream_service_unavailable(
                            "UPSTREAM_SSE_EMPTY_EOF",
                            "Upstream SSE stream ended prematurely with empty output",
                            ErrorCategory::TransportOrStream,
                            Some(30),
                        )
                    };
                    record_gateway_retry_error(
                        &state,
                        &req_id,
                        &snap,
                        Some(acc.id),
                        used_proxy_id,
                        Some(&meta.model),
                        inbound_endpoint,
                        &hop_err,
                        Some(200),
                        started,
                        &client_ip,
                        &headers,
                    );
                    state.ewma.record_error(acc.id);
                    state
                        .ewma
                        .record_model_transient_failure(acc.id, &upstream_model);
                    let _ = set_account_temp_unschedulable(
                        &state.db,
                        acc.id,
                        Utc::now() + Duration::seconds(30),
                        "sse_stage_empty_eof",
                    )
                    .await;
                    excluded.insert(acc.id);
                    state.trigger_scheduler_reload_and_broadcast();
                    continue;
                }
                SseStageExit::InStreamOverload(retry_after_hint) => {
                    dispatched_hops = dispatched_hops.saturating_add(1);
                    all_hops_capacity_shed = false;
                    last_attempt_was_timeout = false;
                    let _ = state.ewma.record_overload(acc.id);
                    state
                        .ewma
                        .record_model_transient_failure(acc.id, &upstream_model);
                    let backoff = state.ewma.get(acc.id).overload_backoff_seconds(
                        settings.cooldowns.overload_529_default_seconds,
                        settings.cooldowns.retry_after_max_seconds,
                    );
                    let cd = retry_after_hint
                        .unwrap_or(backoff)
                        .max(backoff)
                        .min(settings.cooldowns.retry_after_max_seconds);
                    max_retry_after = Some(max_retry_after.unwrap_or(0).max(cd));
                    last_fail_account_id = Some(acc.id);
                    last_fail_proxy_id = used_proxy_id;
                    last_fail_status = Some(200);
                    let hop_err = AppError::service_unavailable(
                        ErrorPhase::Upstream,
                        "UPSTREAM_SSE_STAGING_FAILED",
                        "Upstream SSE stream overloaded or failed during staging",
                        Some(cd),
                    );
                    record_gateway_retry_error(
                        &state,
                        &req_id,
                        &snap,
                        Some(acc.id),
                        used_proxy_id,
                        Some(&meta.model),
                        inbound_endpoint,
                        &hop_err,
                        Some(200),
                        started,
                        &client_ip,
                        &headers,
                    );
                    let _ = set_account_overload(
                        &state.db,
                        acc.id,
                        Utc::now() + Duration::seconds(cd as i64),
                    )
                    .await;
                    excluded.insert(acc.id);
                    state.trigger_scheduler_reload_and_broadcast();
                    continue;
                }
                SseStageExit::Ready
                | SseStageExit::SlowReasoningCommit
                | SseStageExit::ProgressiveCommit => {}
            }

            if up_headers.contains_key("x-codex-turn-state") {
                record_turn_state_provenance(&state, snap.api_key_id, sticky_hash.as_deref(), acc.id);
            }

            let is_slow_reasoning_commit =
                matches!(stage_exit, SseStageExit::SlowReasoningCommit);
            let is_progressive_commit = matches!(stage_exit, SseStageExit::ProgressiveCommit);
            let hop2_already_started = attempt > 0
                && inspector.telemetry.staged_event_count > 0
                && first_output_timeout_switches >= 1;
            let staged_chunks = stage.take_all();
            let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(64);

            let state_bg = state.clone();
            let snap_bg = snap.clone();
            let acc_bg = acc.clone();
            let req_id_bg = req_id.clone();
            let meta_bg = meta.clone();
            let upstream_model_bg = upstream_model.clone();
            let inbound_ep_bg = inbound_endpoint.to_string();
            let up_url_bg = upstream_url.clone();
            let client_ip_bg = client_ip.clone();
            let hdrs_bg = headers.clone();
            let ua_bg = headers
                .get(header::USER_AGENT)
                .and_then(|v| v.to_str().ok())
                .map(ToString::to_string);
            let sticky_bg = sticky_hash.clone();
            let force_tier_bg = force_tier.map(ToString::to_string);
            let header_latency_ms_bg = header_latency_ms;
            let attempt_started_bg = attempt_started;
            let is_extended_keepalive_commit = inspector.telemetry.saw_safety_buffering
                || ((is_slow_reasoning_commit || is_progressive_commit) && hop2_already_started);
            let post_commit_first_output_timeout = if is_extended_keepalive_commit {
                first_output_timeout.max(std::time::Duration::from_secs(120))
            } else {
                first_output_timeout
            };
            let post_output_idle_timeout = effective_post_output_idle_timeout(if is_high_reasoning {
                first_output_timeout.max(std::time::Duration::from_secs(300))
            } else {
                std::time::Duration::from_secs(300)
            });

            // R2-044: Track SSE streaming/drain task in `bg_tasks` for graceful shutdown.
            state.bg_tasks.spawn(async move {
                let mut client_alive = true;
                let mut abort_reason = SseAbortReason::None;
                let mut last_downstream_write = Instant::now();
                let mut wrote_any_downstream_bytes = false;
                let mut cs_rewriter = SseCapacityShedRewriter::new();
                let mut chat_translator = if convert_response_to_chat {
                    Some(ResponsesToChatSseTranslator::new(meta_bg.model.clone()))
                } else {
                    None
                };

                for c in staged_chunks {
                    for outbound_chunk in cs_rewriter.push(&c) {
                        if let Some(tr) = chat_translator.as_mut() {
                            for out_frame in tr.feed(&outbound_chunk) {
                                if client_alive {
                                    if tx.send(Ok(out_frame)).await.is_err() {
                                        client_alive = false;
                                    } else {
                                        wrote_any_downstream_bytes = true;
                                        last_downstream_write = Instant::now();
                                    }
                                }
                            }
                        } else if client_alive {
                            if tx.send(Ok(outbound_chunk)).await.is_err() {
                                client_alive = false;
                            } else {
                                wrote_any_downstream_bytes = true;
                                last_downstream_write = Instant::now();
                            }
                        }
                    }
                }

                // CODE P0-3: Inject initial `: keepalive\n\n` AFTER flushing `staged_chunks` whenever
                // `SlowReasoningCommit` / `ProgressiveCommit` produced zero downstream bytes (including when
                // `cs_rewriter.buf` holds an unflushed partial frame or single-line comment, or when
                // `convert_response_to_chat` dropped lifecycle frames) and the downstream byte stream
                // sits at a clean SSE event boundary.
                if (is_slow_reasoning_commit || is_progressive_commit)
                    && client_alive
                    && !wrote_any_downstream_bytes
                    && cs_rewriter.is_downstream_at_boundary()
                {
                    if tx.send(Ok(Bytes::from_static(b": keepalive\n\n"))).await.is_err() {
                        client_alive = false;
                    } else {
                        last_downstream_write = Instant::now();
                    }
                }

                const MAX_DRAIN_BYTES_AFTER_DISCONNECT: usize = 8 * 1024 * 1024;
                let mut disconnect_drain_deadline: Option<Instant> = (!client_alive)
                    .then(|| Instant::now() + CLIENT_DISCONNECT_DRAIN_TIMEOUT);
                let mut disconnect_drained_bytes: usize = 0;
                let mut post_complete_drain_deadline: Option<Instant> = inspector
                    .telemetry
                    .completed
                    .then(|| Instant::now() + SSE_POST_COMPLETE_DRAIN_TIMEOUT);
                let mut post_complete_drained_bytes: usize = 0;
                // R2-028: Refresh Redis concurrency slots every 300s during long SSE streams (>900s).
                let mut slot_refresh_ticker =
                    tokio::time::interval(std::time::Duration::from_secs(300));
                slot_refresh_ticker.tick().await;
                let mut keepalive_ticker =
                    tokio::time::interval(std::time::Duration::from_secs(15));
                keepalive_ticker.tick().await;
                let mut last_upstream_activity = Instant::now();

                if !stage_eof {
                    loop {
                        if TEST_SSE_LOOP_COUNTER_ENABLED
                            .load(std::sync::atomic::Ordering::Relaxed)
                        {
                            TEST_SSE_LOOP_ITERS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        }
                        let (read_timeout, wait_kind) = if let Some(dl) = post_complete_drain_deadline {
                            let rem = dl.saturating_duration_since(Instant::now());
                            if rem.is_zero() {
                                break;
                            }
                            (rem, SseReadWaitKind::PostCompleteDrain)
                        } else if let Some(dl) = disconnect_drain_deadline {
                            let rem = dl.saturating_duration_since(Instant::now());
                            if rem.is_zero() {
                                warn!(req_id = %req_id_bg, "Stopped draining disconnected SSE stream after 3s timeout");
                                abort_reason = SseAbortReason::ClientDisconnected;
                                break;
                            }
                            (rem, SseReadWaitKind::DisconnectDrain)
                        } else if !inspector.saw_semantic_output && !inspector.telemetry.completed {
                            let effective_first_output_timeout =
                                if inspector.telemetry.saw_safety_buffering {
                                    post_commit_first_output_timeout
                                        .max(std::time::Duration::from_secs(120))
                                } else {
                                    post_commit_first_output_timeout
                                };
                            let rem = (attempt_started_bg + effective_first_output_timeout)
                                .saturating_duration_since(Instant::now());
                            if rem.is_zero() {
                                warn!(req_id = %req_id_bg, "Upstream SSE first-output timeout after commit");
                                abort_reason = SseAbortReason::FirstOutputTimeout;
                                break;
                            }
                            (rem, SseReadWaitKind::FirstOutput)
                        } else {
                            let rem = (last_upstream_activity + post_output_idle_timeout)
                                .saturating_duration_since(Instant::now());
                            if rem.is_zero() {
                                warn!(req_id = %req_id_bg, "Upstream SSE idle timeout after semantic output");
                                abort_reason = SseAbortReason::IdleTimeout;
                                break;
                            }
                            (rem, SseReadWaitKind::Idle)
                        };

                        tokio::select! {
                            _ = slot_refresh_ticker.tick() => {
                                guard.refresh_slots().await;
                            }
                            _ = keepalive_ticker.tick() => {
                                if client_alive
                                    && cs_rewriter.is_downstream_at_boundary()
                                    && last_downstream_write.elapsed() >= std::time::Duration::from_secs(14)
                                {
                                    if tx.send(Ok(Bytes::from_static(b": keepalive\n\n"))).await.is_err() {
                                        client_alive = false;
                                        disconnect_drain_deadline = Some(
                                            Instant::now() + CLIENT_DISCONNECT_DRAIN_TIMEOUT,
                                        );
                                    } else {
                                        last_downstream_write = Instant::now();
                                    }
                                }
                            }
                            _ = state_bg.shutdown_token.cancelled(), if !client_alive => {
                                abort_reason = SseAbortReason::ClientDisconnected;
                                break;
                            }
                            res = tokio::time::timeout(read_timeout, stream.next()) => {
                                match res {
                                    Ok(Some(Ok(c))) => {
                                        last_upstream_activity = Instant::now();
                                        if !client_alive {
                                            disconnect_drained_bytes =
                                                disconnect_drained_bytes.saturating_add(c.len());
                                            if disconnect_drained_bytes > MAX_DRAIN_BYTES_AFTER_DISCONNECT {
                                                warn!(req_id = %req_id_bg, "Stopped draining disconnected SSE stream after 8 MiB cap");
                                                abort_reason = SseAbortReason::ClientDisconnected;
                                                break;
                                            }
                                        }
                                        let already_completed_before_chunk =
                                            post_complete_drain_deadline.is_some();
                                        inspector.feed(&c);
                                        if attempt_first_frame_ms.is_none()
                                            && (inspector.telemetry.staged_event_count > 0
                                                || inspector.saw_semantic_output
                                                || inspector.telemetry.completed)
                                        {
                                            attempt_first_frame_ms = Some(
                                                attempt_started_bg.elapsed().as_millis() as f64,
                                            );
                                        }
                                        if !already_completed_before_chunk
                                            && inspector.telemetry.completed
                                        {
                                            post_complete_drain_deadline = Some(
                                                Instant::now() + SSE_POST_COMPLETE_DRAIN_TIMEOUT,
                                            );
                                        }
                                        // BE-02: Capture first_token_ms when staging exited early at the 4 MiB cap before semantic output.
                                        if first_token_ms.is_none()
                                            && (inspector.saw_semantic_output
                                                || inspector.telemetry.completed)
                                        {
                                            first_token_ms =
                                                Some(started.elapsed().as_millis() as i32);
                                        }
                                        for outbound_chunk in cs_rewriter.push(&c) {
                                            if let Some(tr) = chat_translator.as_mut() {
                                                for out_frame in tr.feed(&outbound_chunk) {
                                                    if client_alive {
                                                        if tx.send(Ok(out_frame)).await.is_err() {
                                                            client_alive = false;
                                                            disconnect_drain_deadline = Some(
                                                                Instant::now()
                                                                    + CLIENT_DISCONNECT_DRAIN_TIMEOUT,
                                                            );
                                                        } else {
                                                            last_downstream_write = Instant::now();
                                                        }
                                                    }
                                                }
                                            } else if client_alive {
                                                if tx.send(Ok(outbound_chunk)).await.is_err() {
                                                    client_alive = false;
                                                    disconnect_drain_deadline = Some(
                                                        Instant::now()
                                                            + CLIENT_DISCONNECT_DRAIN_TIMEOUT,
                                                    );
                                                } else {
                                                    last_downstream_write = Instant::now();
                                                }
                                            }
                                        }
                                        if already_completed_before_chunk {
                                            post_complete_drained_bytes =
                                                post_complete_drained_bytes.saturating_add(c.len());
                                            if post_complete_drained_bytes
                                                >= SSE_POST_COMPLETE_DRAIN_MAX_BYTES
                                            {
                                                break;
                                            }
                                        }
                                    }
                                    Ok(Some(Err(e))) => {
                                        let cooldowns = state_bg.settings.load().cooldowns.clone();
                                        let (h2_recorded, safe_err) =
                                            state_bg.http_pool.handle_transport_error(
                                                acc_bg.id,
                                                used_proxy_id,
                                                &e,
                                                Some(&cooldowns),
                                            );
                                        warn!(
                                            req_id = %req_id_bg,
                                            account_id = acc_bg.id,
                                            proxy_id = ?used_proxy_id,
                                            h2_recorded,
                                            error = %safe_err,
                                            "Upstream SSE chunk error post-commit"
                                        );
                                        abort_reason = SseAbortReason::UpstreamReadError;
                                        break;
                                    }
                                    Ok(None) => break,
                                    Err(_) => {
                                        match wait_kind {
                                            SseReadWaitKind::PostCompleteDrain => {
                                                // Stream already emitted `response.completed`; trailing EOF/DONE did not arrive within 100ms.
                                            }
                                            SseReadWaitKind::DisconnectDrain => {
                                                warn!(req_id = %req_id_bg, "Stopped draining disconnected SSE stream after 3s timeout");
                                                abort_reason = SseAbortReason::ClientDisconnected;
                                            }
                                            SseReadWaitKind::FirstOutput => {
                                                warn!(req_id = %req_id_bg, "Upstream SSE first-output timeout after commit");
                                                abort_reason = SseAbortReason::FirstOutputTimeout;
                                            }
                                            SseReadWaitKind::Idle => {
                                                warn!(req_id = %req_id_bg, "Upstream SSE idle timeout after semantic output");
                                                abort_reason = SseAbortReason::IdleTimeout;
                                            }
                                        }
                                        break;
                                    }
                                }
                            }
                        }
                    }
                }

                inspector.finish();
                let is_in_stream_fault = inspector.telemetry.in_stream_rate_limit
                    || inspector.telemetry.in_stream_capacity_shed
                    || inspector.telemetry.in_stream_overload
                    || inspector.telemetry.failed;
                if !is_in_stream_fault
                    && abort_reason == SseAbortReason::None
                    && inspector.telemetry.staged_event_count == 0
                    && !inspector.telemetry.saw_done_sentinel
                    && !inspector.saw_semantic_output
                {
                    abort_reason = SseAbortReason::EmptyStream;
                }
                let effective_abort_reason = normalize_post_commit_sse_abort(
                    abort_reason,
                    inspector.telemetry.completed,
                    is_in_stream_fault,
                );
                let empty_stream_preview = if effective_abort_reason == SseAbortReason::EmptyStream {
                    let preview =
                        sanitize_non_event_preview(&inspector.telemetry.non_event_preview);
                    warn!(
                        req_id = %req_id_bg,
                        account_id = acc_bg.id,
                        preview = %preview,
                        "Upstream SSE ended with empty stream post-commit"
                    );
                    preview
                } else {
                    if effective_abort_reason == SseAbortReason::None
                        && !is_in_stream_fault
                        && !inspector.telemetry.completed
                        && !inspector.telemetry.incomplete
                        && !inspector.telemetry.saw_done_sentinel
                        && !inspector
                            .telemetry
                            .seen_event_types
                            .iter()
                            .any(|t| t == "response.cancelled" || t == "response.canceled")
                    {
                        warn!(
                            req_id = %req_id_bg,
                            account_id = acc_bg.id,
                            staged_events = inspector.telemetry.staged_event_count,
                            seen_event_types = ?inspector.telemetry.seen_event_types,
                            "Upstream SSE ended without terminal event"
                        );
                    }
                    String::new()
                };
                let is_effective_post_commit_timeout = !is_in_stream_fault
                    && matches!(
                        effective_abort_reason,
                        SseAbortReason::FirstOutputTimeout | SseAbortReason::IdleTimeout
                    );
                if should_emit_post_commit_sse_timeout_error_frame(
                    effective_abort_reason,
                    inspector.telemetry.completed,
                    inspector.telemetry.failed,
                ) && client_alive
                    && !convert_response_to_chat
                    && cs_rewriter.is_downstream_at_boundary()
                {
                    let (err_code, err_msg) = match effective_abort_reason {
                        SseAbortReason::FirstOutputTimeout => (
                            "UPSTREAM_SSE_FIRST_OUTPUT_TIMEOUT",
                            "Upstream SSE stream timed out before first output",
                        ),
                        _ => (
                            "UPSTREAM_SSE_IDLE_TIMEOUT",
                            "Upstream SSE stream timed out while waiting for next event",
                        ),
                    };
                    let err_frame = format!(
                        "event: error\ndata: {}\n\n",
                        json!({
                            "type": "error",
                            "error": {
                                "type": "api_error",
                                "code": err_code,
                                "message": err_msg
                            }
                        })
                    );
                    if tx.send(Ok(Bytes::from(err_frame))).await.is_err() {
                        client_alive = false;
                    }
                } else if let Some(mut tail) = cs_rewriter.finish() {
                    if inspector.telemetry.completed
                        && let Some(pad) = missing_sse_event_terminator(&tail)
                    {
                        let mut padded = bytes::BytesMut::with_capacity(tail.len() + pad.len());
                        padded.extend_from_slice(&tail);
                        padded.extend_from_slice(pad);
                        tail = padded.freeze();
                    }
                    if let Some(tr) = chat_translator.as_mut() {
                        for out_frame in tr.feed(&tail) {
                            if client_alive && tx.send(Ok(out_frame)).await.is_err() {
                                client_alive = false;
                            }
                        }
                    } else if client_alive && tx.send(Ok(tail)).await.is_err() {
                        client_alive = false;
                    }
                } else if inspector.telemetry.completed
                    && client_alive
                    && !convert_response_to_chat
                    && let Some(pad) = cs_rewriter.completed_event_terminator()
                    && tx.send(Ok(Bytes::from_static(pad))).await.is_err()
                {
                    client_alive = false;
                }
                if first_token_ms.is_none()
                    && (inspector.saw_semantic_output || inspector.telemetry.completed)
                {
                    first_token_ms = Some(started.elapsed().as_millis() as i32);
                }
                // R2-034: Apply fallback input-token estimate if stream ended without terminal usage.
                inspector.apply_fallback_input_tokens(estimated_input_tokens);

                if let Some(tr) = chat_translator.as_mut() {
                    let final_frames = if effective_abort_reason != SseAbortReason::None
                        || inspector.telemetry.failed
                    {
                        tr.finish_aborted()
                    } else {
                        tr.finish()
                    };
                    for out_frame in final_frames {
                        if client_alive && tx.send(Ok(out_frame)).await.is_err() {
                            client_alive = false;
                        }
                    }
                }

                let in_stream_client_4xx = if inspector.telemetry.failed
                    && !inspector.telemetry.in_stream_rate_limit
                    && !inspector.telemetry.in_stream_capacity_shed
                    && !inspector.telemetry.in_stream_overload
                {
                    classify_in_stream_client_4xx(
                        inspector.telemetry.failed_error_code.as_deref(),
                        inspector.telemetry.failed_error_type.as_deref(),
                        inspector.telemetry.error_message.as_deref(),
                    )
                } else {
                    None
                };
                let stream_failed =
                    is_in_stream_fault || effective_abort_reason != SseAbortReason::None;

                if inspector.telemetry.in_stream_rate_limit {
                    let settings_now = state_bg.settings.load();
                    let ra = inspector
                        .telemetry
                        .retry_after_seconds
                        .unwrap_or(settings_now.cooldowns.rate_limit_429_default_seconds)
                        .min(settings_now.cooldowns.retry_after_max_seconds);
                    let _ = set_account_rate_limited(
                        &state_bg.db,
                        acc_bg.id,
                        Utc::now() + Duration::seconds(ra as i64),
                    )
                    .await;
                    state_bg.ewma.record_error(acc_bg.id);
                    guard.skip_sticky_update();
                    if let Some(sh) = sticky_bg.as_deref() {
                        let _ = clear_sticky_session(
                            &state_bg.redis,
                            snap_bg.group.id,
                            sh,
                            Some(acc_bg.id),
                        )
                        .await;
                    }
                    state_bg.trigger_scheduler_reload_and_broadcast();
                } else if inspector.telemetry.in_stream_capacity_shed {
                    // Request-level capacity shed: NO account cooldown, NO EWMA overload penalty,
                    // and preserve sticky session so prompt cache locality is not broken (P1-4).
                } else if inspector.telemetry.in_stream_overload {
                    let settings_now = state_bg.settings.load();
                    let _ = state_bg.ewma.record_overload(acc_bg.id);
                    state_bg
                        .ewma
                        .record_model_transient_failure(acc_bg.id, &upstream_model_bg);
                    let backoff = state_bg.ewma.get(acc_bg.id).overload_backoff_seconds(
                        settings_now.cooldowns.overload_529_default_seconds,
                        settings_now.cooldowns.retry_after_max_seconds,
                    );
                    let cd = inspector
                        .telemetry
                        .retry_after_seconds
                        .unwrap_or(backoff)
                        .max(backoff)
                        .min(settings_now.cooldowns.retry_after_max_seconds);
                    let _ = set_account_overload(
                        &state_bg.db,
                        acc_bg.id,
                        Utc::now() + Duration::seconds(cd as i64),
                    )
                    .await;
                    guard.skip_sticky_update();
                    if let Some(sh) = sticky_bg.as_deref() {
                        let _ = clear_sticky_session(
                            &state_bg.redis,
                            snap_bg.group.id,
                            sh,
                            Some(acc_bg.id),
                        )
                        .await;
                    }
                    state_bg.trigger_scheduler_reload_and_broadcast();
                } else if in_stream_client_4xx.is_some() {
                    // LIVE P1-2: Client-caused in-stream 4xx (e.g., context_length_exceeded) must
                    // NOT penalize healthy account EWMA or evict sticky session.
                } else if is_effective_post_commit_timeout {
                    let timeout_cnt = state_bg.ewma.record_stream_timeout(acc_bg.id);
                    state_bg
                        .ewma
                        .record_model_transient_failure(acc_bg.id, &upstream_model_bg);
                    if timeout_cnt >= 3 {
                        let _ = set_account_temp_unschedulable(
                            &state_bg.db,
                            acc_bg.id,
                            Utc::now() + Duration::seconds(300),
                            "stream_timeout_threshold",
                        )
                        .await;
                        state_bg.trigger_scheduler_reload_and_broadcast();
                    }
                    guard.skip_sticky_update();
                    if let Some(sh) = sticky_bg.as_deref() {
                        let _ = clear_sticky_session(
                            &state_bg.redis,
                            snap_bg.group.id,
                            sh,
                            Some(acc_bg.id),
                        )
                        .await;
                    }
                } else if inspector.telemetry.failed
                    || effective_abort_reason == SseAbortReason::UpstreamReadError
                    || effective_abort_reason == SseAbortReason::EmptyStream
                {
                    state_bg.ewma.record_error(acc_bg.id);
                    state_bg
                        .ewma
                        .record_model_transient_failure(acc_bg.id, &upstream_model_bg);
                    guard.skip_sticky_update();
                    if let Some(sh) = sticky_bg.as_deref() {
                        let _ = clear_sticky_session(
                            &state_bg.redis,
                            snap_bg.group.id,
                            sh,
                            Some(acc_bg.id),
                        )
                        .await;
                    }
                } else if effective_abort_reason == SseAbortReason::ClientDisconnected {
                    // CODE P0-4: Client disconnect drain stop or shutdown exit MUST NOT penalize
                    // account EWMA or clear sticky session.
                } else {
                    // Unify EWMA latency across ALL reasoning efforts (symmetric with WS `first_frame_ms`):
                    // measure network + upstream queue latency (first SSE event frame, falling back to
                    // HTTP response header latency) so model reasoning time never pollutes routing EWMA.
                    // `usage_logs.first_token_ms` still faithfully records true semantic TTFT.
                    let ewma_net_latency_ms =
                        attempt_first_frame_ms.unwrap_or(header_latency_ms_bg);
                    state_bg.ewma.record_success(acc_bg.id, ewma_net_latency_ms);
                    state_bg
                        .ewma
                        .record_model_success(acc_bg.id, &upstream_model_bg);
                    if let Some(pid) = used_proxy_id {
                        state_bg.ewma.record_proxy_success(pid);
                    }
                }

                // R2-029 / R2-227: Prefer upstream-reported model & service_tier for accurate billing.
                let effective_tier = inspector
                    .telemetry
                    .upstream_service_tier
                    .as_deref()
                    .or(force_tier_bg.as_deref())
                    .or(meta_bg.service_tier.as_deref());
                let reported_model = inspector
                    .telemetry
                    .upstream_model
                    .as_deref()
                    .unwrap_or(&upstream_model_bg);

                // R2-234 / BE-05 / CODE P0-4 / LIVE P1-2: Classify post-commit failures accurately
                // (never write fake 502 SLA faults on client disconnect or client 4xx), and settle
                // any partial token cost in Redis + PG cumulative totals WITHOUT writing `usage_logs`.
                if stream_failed {
                    let (stream_err, count_in_sla) = if !is_in_stream_fault
                        && effective_abort_reason == SseAbortReason::ClientDisconnected
                    {
                        (
                            AppError::Api {
                                status: 499,
                                code: "CLIENT_DISCONNECTED".into(),
                                error_type: "client_cancelled".into(),
                                message: "Client disconnected before SSE stream completed".into(),
                                phase: ErrorPhase::Client,
                                category: ErrorCategory::ClientCancelled,
                                retry_after: None,
                            },
                            false,
                        )
                    } else if inspector.telemetry.in_stream_capacity_shed {
                        (
                            AppError::upstream_service_unavailable(
                                "UPSTREAM_CAPACITY_SHED",
                                "Upstream temporarily shed request capacity",
                                ErrorCategory::CapacityShed,
                                None,
                            ),
                            true,
                        )
                    } else if let Some(client_cat) = in_stream_client_4xx {
                        let err_code = match client_cat {
                            ErrorCategory::ContextLimit => "CONTEXT_LENGTH_EXCEEDED",
                            ErrorCategory::ContentPolicy => "CONTENT_POLICY_VIOLATION",
                            ErrorCategory::ModelUnsupported => "MODEL_UNSUPPORTED",
                            _ => "INVALID_REQUEST_ERROR",
                        };
                        let safe_msg: String = inspector
                            .telemetry
                            .error_message
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(|s| s.chars().take(300).collect())
                            .unwrap_or_else(|| {
                                "Upstream rejected the request parameters.".to_string()
                            });
                        (
                            AppError::Api {
                                status: 400,
                                code: err_code.into(),
                                error_type: "invalid_request_error".into(),
                                message: safe_msg,
                                phase: ErrorPhase::Client,
                                category: client_cat,
                                retry_after: None,
                            },
                            false,
                        )
                    } else if !is_in_stream_fault
                        && effective_abort_reason == SseAbortReason::FirstOutputTimeout
                    {
                        (
                            AppError::gateway_timeout(
                                "UPSTREAM_SSE_FIRST_OUTPUT_TIMEOUT",
                                "Upstream SSE stream timed out before first output",
                            ),
                            true,
                        )
                    } else if !is_in_stream_fault
                        && effective_abort_reason == SseAbortReason::IdleTimeout
                    {
                        (
                            AppError::gateway_timeout(
                                "UPSTREAM_SSE_IDLE_TIMEOUT",
                                "Upstream SSE stream timed out while waiting for next event",
                            ),
                            true,
                        )
                    } else if !is_in_stream_fault
                        && effective_abort_reason == SseAbortReason::EmptyStream
                    {
                        let empty_msg = if empty_stream_preview.is_empty() {
                            "Upstream returned empty SSE stream without any events".to_string()
                        } else {
                            format!(
                                "Upstream returned empty SSE stream (preview: {empty_stream_preview})"
                            )
                        };
                        (AppError::bad_gateway("UPSTREAM_EMPTY_STREAM", empty_msg), true)
                    } else {
                        let err_msg = inspector.telemetry.error_message.clone().unwrap_or_else(
                            || "Upstream SSE stream failed post-commit".to_string(),
                        );
                        (AppError::bad_gateway("UPSTREAM_SSE_FAILED", err_msg), true)
                    };
                    let log_kind = if !is_in_stream_fault
                        && effective_abort_reason == SseAbortReason::ClientDisconnected
                    {
                        GatewayErrorLogKind::ClientCancelled
                    } else if in_stream_client_4xx.is_some()
                        && !inspector.telemetry.in_stream_capacity_shed
                    {
                        GatewayErrorLogKind::TerminalNonSlaClient
                    } else {
                        GatewayErrorLogKind::TerminalSla
                    };
                    record_gateway_error_inner(
                        &state_bg,
                        &req_id_bg,
                        &snap_bg,
                        Some(acc_bg.id),
                        used_proxy_id,
                        Some(&meta_bg.model),
                        &inbound_ep_bg,
                        &stream_err,
                        Some(200),
                        started,
                        &client_ip_bg,
                        &hdrs_bg,
                        count_in_sla,
                        log_kind,
                    );
                    settle_partial_failed_stream_cost(
                        &state_bg,
                        guard,
                        &snap_bg,
                        &acc_bg,
                        &req_id_bg,
                        &meta_bg.model,
                        reported_model,
                        effective_tier,
                        &inspector.telemetry.usage,
                    )
                    .await;
                } else {
                    // R2-201: Never bind response_id to a failed/overloaded/rate-limited account!
                    if let Some(rid) = &inspector.telemetry.response_id {
                        let ttl = state_bg.settings.load().scheduler.response_id_ttl_seconds;
                        state_bg.caches.response_owner_l1.insert(
                            (snap_bg.group.id, rid.clone()),
                            (acc_bg.id, snap_bg.user_id, snap_bg.api_key_id),
                        );
                        let _ = set_response_owner(
                            &state_bg.redis,
                            snap_bg.group.id,
                            rid,
                            acc_bg.id,
                            snap_bg.user_id,
                            snap_bg.api_key_id,
                            ttl,
                        )
                        .await;
                    }

                    settle_and_record_usage(
                        &state_bg,
                        guard,
                        &snap_bg,
                        &acc_bg,
                        &req_id_bg,
                        sticky_bg,
                        &meta_bg.model,
                        reported_model,
                        &inbound_ep_bg,
                        &up_url_bg,
                        true,
                        None,
                        effective_tier,
                        meta_bg.reasoning_effort.as_deref(),
                        &inspector.telemetry.usage,
                        started.elapsed().as_millis() as i32,
                        first_token_ms,
                        ua_bg,
                        Some(client_ip_bg),
                    )
                    .await;
                }
            });

            let body_stream = tokio_stream::wrappers::ReceiverStream::new(rx);
            let mut resp = match Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "text/event-stream; charset=utf-8")
                .header(header::CACHE_CONTROL, "private, no-store")
                .header("X-Accel-Buffering", "no")
                .body(Body::from_stream(body_stream))
            {
                Ok(r) => r,
                Err(e) => {
                    cancel_audit.disarm();
                    return Err(AppError::Internal(anyhow::anyhow!(e)).into());
                }
            };
            forward_safe_codex_response_headers(&up_headers, resp.headers_mut());
            align_downstream_codex_models_etag_headers(&state, &snap, &headers, resp.headers_mut());
            cancel_audit.disarm();
            return Ok(resp);
        }

        // R2-186 / R2-036 / R2-121: Non-streaming body read & billing decoupled inside a spawned task
        // so client TCP disconnect CANNOT cancel billing ($0 bypass)!
        let state_ns = state.clone();
        let snap_ns = snap.clone();
        let acc_ns = acc.clone();
        let req_id_ns = req_id.clone();
        let meta_ns = meta.clone();
        let upstream_model_ns = upstream_model.clone();
        let inbound_ep_ns = inbound_endpoint.to_string();
        let up_url_ns = upstream_url.clone();
        let client_ip_ns = client_ip.clone();
        let hdrs_ns = headers.clone();
        let up_hdrs_ns = up_headers.clone();
        let sticky_ns = sticky_hash.clone();
        let force_tier_ns = force_tier.map(ToString::to_string);

        enum NonStreamResult {
            Success(Response),
            RetryStripEncrypted(Box<AdmissionGuard>, Option<String>),
            RetryRateLimit(Box<AdmissionGuard>, Option<u64>),
            RetryCapacityShed(Box<AdmissionGuard>),
            RetryOverload(Box<AdmissionGuard>, Option<u64>),
            Fatal(AppError),
        }

        let ns_handle = state.bg_tasks.spawn(async move {
            let non_stream_read_timeout =
                effective_post_output_idle_timeout(std::time::Duration::from_secs(300));
            let cooldowns_ns = state_ns.settings.load().cooldowns.clone();
            let resp_bytes = match read_response_bytes_bounded_tracked(
                upstream_resp,
                MAX_NON_STREAM_RESPONSE_BYTES,
                non_stream_read_timeout,
                &state_ns.http_pool,
                acc_ns.id,
                used_proxy_id,
                Some(&cooldowns_ns),
            )
            .await
            {
                Ok(b) => b,
                Err(e) => {
                    let is_read_timeout = matches!(
                        &e,
                        AppError::Api {
                            category: ErrorCategory::Timeout,
                            ..
                        }
                    );
                    if is_read_timeout {
                        let timeout_cnt = state_ns.ewma.record_stream_timeout(acc_ns.id);
                        state_ns
                            .ewma
                            .record_model_transient_failure(acc_ns.id, &upstream_model_ns);
                        if timeout_cnt >= 3 {
                            let _ = set_account_temp_unschedulable(
                                &state_ns.db,
                                acc_ns.id,
                                Utc::now() + Duration::seconds(300),
                                "stream_timeout_threshold",
                            )
                            .await;
                            state_ns.trigger_scheduler_reload_and_broadcast();
                        }
                        guard.skip_sticky_update();
                        if let Some(sh) = sticky_ns.as_deref() {
                            let _ = clear_sticky_session(
                                &state_ns.redis,
                                snap_ns.group.id,
                                sh,
                                Some(acc_ns.id),
                            )
                            .await;
                        }
                    } else {
                        state_ns
                            .ewma
                            .record_model_transient_failure(acc_ns.id, &upstream_model_ns);
                    }
                    record_gateway_error(
                        &state_ns,
                        &req_id_ns,
                        &snap_ns,
                        Some(acc_ns.id),
                        used_proxy_id,
                        Some(&meta_ns.model),
                        &inbound_ep_ns,
                        &e,
                        if is_read_timeout {
                            Some(200)
                        } else {
                            Some(502)
                        },
                        started,
                        &client_ip_ns,
                        &hdrs_ns,
                    );
                    guard.settle_now(0).await;
                    return NonStreamResult::Fatal(e);
                }
            };

            let (final_json, usage, resp_id_opt, reported_model_opt, reported_tier_opt) =
                if is_sse_upstream {
                    let mut insp = SseFrameInspector::new();
                    insp.feed(&resp_bytes);
                    insp.finish();
                    if insp.telemetry.invalid_encrypted_content && !stripped_encrypted_once {
                        return NonStreamResult::RetryStripEncrypted(
                            Box::new(guard),
                            insp.telemetry.error_message.clone(),
                        );
                    }
                    if insp.telemetry.in_stream_rate_limit {
                        return NonStreamResult::RetryRateLimit(
                            Box::new(guard),
                            insp.telemetry.retry_after_seconds,
                        );
                    }
                    if insp.telemetry.in_stream_capacity_shed {
                        return NonStreamResult::RetryCapacityShed(Box::new(guard));
                    }
                    if insp.telemetry.in_stream_overload {
                        return NonStreamResult::RetryOverload(
                            Box::new(guard),
                            insp.telemetry.retry_after_seconds,
                        );
                    }
                    if insp.telemetry.failed || !insp.telemetry.completed || insp.telemetry.completed_payload.is_none() {
                        let ns_client_4xx = if insp.telemetry.failed {
                            classify_in_stream_client_4xx(
                                insp.telemetry.failed_error_code.as_deref(),
                                insp.telemetry.failed_error_type.as_deref(),
                                insp.telemetry.error_message.as_deref(),
                            )
                        } else {
                            None
                        };
                        let (app_err, count_in_sla) = if let Some(client_cat) = ns_client_4xx {
                            let err_code = match client_cat {
                                ErrorCategory::ContextLimit => "CONTEXT_LENGTH_EXCEEDED",
                                ErrorCategory::ContentPolicy => "CONTENT_POLICY_VIOLATION",
                                ErrorCategory::ModelUnsupported => "MODEL_UNSUPPORTED",
                                _ => "INVALID_REQUEST_ERROR",
                            };
                            let safe_msg: String = insp
                                .telemetry
                                .error_message
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(|s| s.chars().take(300).collect())
                                .unwrap_or_else(|| {
                                    "Upstream rejected the request parameters.".to_string()
                                });
                            (
                                AppError::Api {
                                    status: 400,
                                    code: err_code.into(),
                                    error_type: "invalid_request_error".into(),
                                    message: safe_msg,
                                    phase: ErrorPhase::Client,
                                    category: client_cat,
                                    retry_after: None,
                                },
                                false,
                            )
                        } else {
                            state_ns.ewma.record_error(acc_ns.id);
                            state_ns
                                .ewma
                                .record_model_transient_failure(acc_ns.id, &upstream_model_ns);
                            guard.skip_sticky_update();
                            if let Some(sh) = sticky_ns.as_deref() {
                                let _ = clear_sticky_session(
                                    &state_ns.redis,
                                    snap_ns.group.id,
                                    sh,
                                    Some(acc_ns.id),
                                )
                                .await;
                            }
                            let raw_msg = insp.telemetry.error_message.unwrap_or_else(|| {
                                "Upstream SSE ended without a completed response payload"
                                    .to_string()
                            });
                            (
                                AppError::bad_gateway(
                                    "UPSTREAM_STREAM_FAILED",
                                    sanitize_upstream_error_message(&raw_msg, 502),
                                ),
                                true,
                            )
                        };
                        record_gateway_error_inner(
                            &state_ns,
                            &req_id_ns,
                            &snap_ns,
                            Some(acc_ns.id),
                            used_proxy_id,
                            Some(&meta_ns.model),
                            &inbound_ep_ns,
                            &app_err,
                            Some(200),
                            started,
                            &client_ip_ns,
                            &hdrs_ns,
                            count_in_sla,
                            if count_in_sla {
                                GatewayErrorLogKind::TerminalSla
                            } else {
                                GatewayErrorLogKind::TerminalNonSlaClient
                            },
                        );
                        // R2-234 / BE-05: Do NOT write usage_logs on non-streaming failure (prevents 50% SLA double-counting);
                        // settle any partial cost in Redis + PG cumulative totals only.
                        let effective_tier = insp
                            .telemetry
                            .upstream_service_tier
                            .as_deref()
                            .or(force_tier_ns.as_deref())
                            .or(meta_ns.service_tier.as_deref());
                        let reported_model = insp
                            .telemetry
                            .upstream_model
                            .as_deref()
                            .unwrap_or(&upstream_model_ns);
                        settle_partial_failed_stream_cost(
                            &state_ns,
                            guard,
                            &snap_ns,
                            &acc_ns,
                            &req_id_ns,
                            &meta_ns.model,
                            reported_model,
                            effective_tier,
                            &insp.telemetry.usage,
                        )
                        .await;
                        return NonStreamResult::Fatal(app_err);
                    }
                    let payload = insp.telemetry.completed_payload.unwrap();
                    (
                        payload,
                        insp.telemetry.usage,
                        insp.telemetry.response_id,
                        insp.telemetry.upstream_model,
                        insp.telemetry.upstream_service_tier,
                    )
                } else {
                    // R2-036: Reject malformed non-JSON upstream body with 502 instead of returning 200 `{}`!
                    let v: Value = match serde_json::from_slice::<Value>(&resp_bytes) {
                        Ok(v) if v.is_object() => v,
                        _ => {
                            let app_err = AppError::bad_gateway(
                                "UPSTREAM_INVALID_JSON",
                                "Upstream returned non-JSON or malformed response body",
                            );
                            state_ns.ewma.record_error(acc_ns.id);
                            state_ns
                                .ewma
                                .record_model_transient_failure(acc_ns.id, &upstream_model_ns);
                            record_gateway_error(
                                &state_ns,
                                &req_id_ns,
                                &snap_ns,
                                Some(acc_ns.id),
                                used_proxy_id,
                                Some(&meta_ns.model),
                                &inbound_ep_ns,
                                &app_err,
                                Some(502),
                                started,
                                &client_ip_ns,
                                &hdrs_ns,
                            );
                            guard.settle_now(0).await;
                            return NonStreamResult::Fatal(app_err);
                        }
                    };
                    let mut u = TokenUsage::default();
                    extract_usage_from_value(v.get("usage"), &mut u);
                    let rid = v.get("id").and_then(|x| x.as_str()).map(ToString::to_string);
                    let rm = v
                        .get("model")
                        .and_then(|x| x.as_str())
                        .map(ToString::to_string);
                    let rt = v
                        .get("service_tier")
                        .and_then(|x| x.as_str())
                        .map(ToString::to_string);
                    (v, u, rid, rm, rt)
                };

            let dur_ms = started.elapsed().as_millis() as i32;
            // R2-239 / R2-261: Non-streaming requests do not produce TTFT; don't pollute EWMA TTFT or ttft_sum_ms.
            state_ns.ewma.record_success_no_ttft(acc_ns.id);
            state_ns
                .ewma
                .record_model_success(acc_ns.id, &upstream_model_ns);
            if let Some(pid) = used_proxy_id {
                state_ns.ewma.record_proxy_success(pid);
            }

            // R2-201: Record x-codex-turn-state provenance on non-streaming / compact responses too.
            if up_hdrs_ns.contains_key("x-codex-turn-state") {
                record_turn_state_provenance(
                    &state_ns,
                    snap_ns.api_key_id,
                    sticky_ns.as_deref(),
                    acc_ns.id,
                );
            }

            if let Some(rid) = &resp_id_opt {
                let ttl = state_ns.settings.load().scheduler.response_id_ttl_seconds;
                state_ns.caches.response_owner_l1.insert(
                    (snap_ns.group.id, rid.clone()),
                    (acc_ns.id, snap_ns.user_id, snap_ns.api_key_id),
                );
                let _ = set_response_owner(
                    &state_ns.redis,
                    snap_ns.group.id,
                    rid,
                    acc_ns.id,
                    snap_ns.user_id,
                    snap_ns.api_key_id,
                    ttl,
                )
                .await;
            }

            let ua = hdrs_ns
                .get(header::USER_AGENT)
                .and_then(|v| v.to_str().ok())
                .map(ToString::to_string);
            let effective_tier = reported_tier_opt
                .as_deref()
                .or(force_tier_ns.as_deref())
                .or(meta_ns.service_tier.as_deref());
            let reported_model = reported_model_opt
                .as_deref()
                .unwrap_or(&upstream_model_ns);

            settle_and_record_usage(
                &state_ns,
                guard,
                &snap_ns,
                &acc_ns,
                &req_id_ns,
                sticky_ns,
                &meta_ns.model,
                reported_model,
                &inbound_ep_ns,
                &up_url_ns,
                false,
                None,
                effective_tier,
                meta_ns.reasoning_effort.as_deref(),
                &usage,
                dur_ms,
                None, // R2-261: Never write total non-stream duration into first_token_ms!
                ua,
                Some(client_ip_ns),
            )
            .await;

            let out_val = if convert_response_to_chat {
                responses_json_to_chat_completion(&final_json, &meta_ns.model)
            } else {
                final_json
            };
            let mut resp = with_no_store_headers(Json(out_val).into_response());
            forward_safe_codex_response_headers(&up_hdrs_ns, resp.headers_mut());
            align_downstream_codex_models_etag_headers(
                &state_ns,
                &snap_ns,
                &hdrs_ns,
                resp.headers_mut(),
            );
            NonStreamResult::Success(resp)
        });

        match ns_handle.await {
            Ok(NonStreamResult::Success(resp)) => {
                cancel_audit.disarm();
                return Ok(resp);
            }
            Ok(NonStreamResult::Fatal(err)) => {
                cancel_audit.disarm();
                return Err(err.into());
            }
            Ok(NonStreamResult::RetryStripEncrypted(returned_guard, err_msg_opt)) => {
                // Reuse the already-admitted guard without double-counting RPM or racing async slot release
                last_attempt_was_timeout = false;
                guard = *returned_guard;
                let err_lower = err_msg_opt.as_deref().unwrap_or("").to_ascii_lowercase();
                if try_strip_encrypted_for_retry(&mut working_val, &err_lower) {
                    stripped_encrypted_once = true;
                    body_modified = true;
                    skip_retry_backoff_once = true;
                    resp_aid = None;
                    continue;
                }
                let safe_msg = err_msg_opt
                    .as_deref()
                    .map(|m| sanitize_upstream_error_message(m, 400))
                    .unwrap_or_else(|| {
                        "Request contains account-bound history or unstrippable encrypted content."
                            .to_string()
                    });
                let app_err = AppError::Api {
                    status: 400,
                    code: "INVALID_REQUEST_ERROR".into(),
                    error_type: "invalid_request_error".into(),
                    message: safe_msg,
                    phase: ErrorPhase::Client,
                    category: ErrorCategory::InvalidRequest,
                    retry_after: None,
                };
                record_gateway_error_inner(
                    &state,
                    &req_id,
                    &snap,
                    Some(acc.id),
                    used_proxy_id,
                    Some(&meta.model),
                    inbound_endpoint,
                    &app_err,
                    Some(200),
                    started,
                    &client_ip,
                    &headers,
                    false,
                    GatewayErrorLogKind::TerminalNonSlaClient,
                );
                guard.settle_now(0).await;
                cancel_audit.disarm();
                return Err(app_err.into());
            }
            Ok(NonStreamResult::RetryRateLimit(returned_guard, ra_hint)) => {
                dispatched_hops = dispatched_hops.saturating_add(1);
                all_hops_capacity_shed = false;
                last_attempt_was_timeout = false;
                guard = *returned_guard;
                last_fail_account_id = Some(acc.id);
                last_fail_proxy_id = used_proxy_id;
                last_fail_status = Some(200);
                let ra = ra_hint
                    .unwrap_or(settings.cooldowns.rate_limit_429_default_seconds)
                    .min(settings.cooldowns.retry_after_max_seconds);
                max_retry_after = Some(max_retry_after.unwrap_or(0).max(ra));
                let hop_err = AppError::upstream_rate_limited(
                    "UPSTREAM_SSE_RATE_LIMITED",
                    "Upstream non-stream SSE reported rate limit",
                    Some(ra),
                );
                record_gateway_retry_error(
                    &state,
                    &req_id,
                    &snap,
                    Some(acc.id),
                    used_proxy_id,
                    Some(&meta.model),
                    inbound_endpoint,
                    &hop_err,
                    Some(200),
                    started,
                    &client_ip,
                    &headers,
                );
                let _ = set_account_rate_limited(
                    &state.db,
                    acc.id,
                    Utc::now() + Duration::seconds(ra as i64),
                )
                .await;
                state.ewma.record_error(acc.id);
                excluded.insert(acc.id);
                state.trigger_scheduler_reload_and_broadcast();
                continue;
            }
            Ok(NonStreamResult::RetryCapacityShed(returned_guard)) => {
                dispatched_hops = dispatched_hops.saturating_add(1);
                last_attempt_was_timeout = false;
                guard = *returned_guard;
                last_fail_account_id = Some(acc.id);
                last_fail_proxy_id = used_proxy_id;
                last_fail_status = Some(200);
                let hop_err = AppError::upstream_service_unavailable(
                    "UPSTREAM_CAPACITY_SHED",
                    "Upstream non-stream SSE temporarily shed request capacity",
                    ErrorCategory::CapacityShed,
                    None,
                );
                record_gateway_retry_error(
                    &state,
                    &req_id,
                    &snap,
                    Some(acc.id),
                    used_proxy_id,
                    Some(&meta.model),
                    inbound_endpoint,
                    &hop_err,
                    Some(200),
                    started,
                    &client_ip,
                    &headers,
                );
                excluded.insert(acc.id);
                continue;
            }
            Ok(NonStreamResult::RetryOverload(returned_guard, ra_hint)) => {
                dispatched_hops = dispatched_hops.saturating_add(1);
                all_hops_capacity_shed = false;
                last_attempt_was_timeout = false;
                guard = *returned_guard;
                last_fail_account_id = Some(acc.id);
                last_fail_proxy_id = used_proxy_id;
                last_fail_status = Some(200);
                let _ = state.ewma.record_overload(acc.id);
                state
                    .ewma
                    .record_model_transient_failure(acc.id, &upstream_model);
                let backoff = state.ewma.get(acc.id).overload_backoff_seconds(
                    settings.cooldowns.overload_529_default_seconds,
                    settings.cooldowns.retry_after_max_seconds,
                );
                let cd = ra_hint
                    .unwrap_or(backoff)
                    .max(backoff)
                    .min(settings.cooldowns.retry_after_max_seconds);
                max_retry_after = Some(max_retry_after.unwrap_or(0).max(cd));
                let hop_err = AppError::service_unavailable(
                    ErrorPhase::Upstream,
                    "UPSTREAM_SSE_OVERLOADED",
                    "Upstream non-stream SSE reported overload",
                    Some(cd),
                );
                record_gateway_retry_error(
                    &state,
                    &req_id,
                    &snap,
                    Some(acc.id),
                    used_proxy_id,
                    Some(&meta.model),
                    inbound_endpoint,
                    &hop_err,
                    Some(200),
                    started,
                    &client_ip,
                    &headers,
                );
                let _ = set_account_overload(
                    &state.db,
                    acc.id,
                    Utc::now() + Duration::seconds(cd as i64),
                )
                .await;
                excluded.insert(acc.id);
                state.trigger_scheduler_reload_and_broadcast();
                continue;
            }
            Err(e) => {
                cancel_audit.disarm();
                return Err(AppError::Internal(anyhow::anyhow!(
                    "Non-streaming worker task failed: {e}"
                ))
                .into());
            }
        }
    }

    let final_err = if let Some(gate_err) = last_codex_gate_err {
        gate_err
    } else if dispatched_hops > 0 && all_hops_capacity_shed {
        AppError::upstream_service_unavailable(
            "UPSTREAM_CAPACITY_SHED",
            "Upstream temporarily shed request capacity",
            ErrorCategory::CapacityShed,
            None,
        )
    } else if dispatched_hops > 0 && empty_stream_hops == dispatched_hops {
        AppError::bad_gateway(
            "UPSTREAM_EMPTY_STREAM",
            "Upstream returned empty SSE stream without any events",
        )
    } else {
        AppError::service_unavailable(
            ErrorPhase::Upstream,
            "UPSTREAM_FAILOVER_EXHAUSTED",
            "All candidate OpenAI accounts failed to complete the request",
            Some(max_retry_after.unwrap_or(5).clamp(1, 300)),
        )
    };
    record_gateway_error(
        &state,
        &req_id,
        &snap,
        last_fail_account_id,
        last_fail_proxy_id,
        Some(&meta.model),
        inbound_endpoint,
        &final_err,
        last_fail_status,
        started,
        &client_ip,
        &headers,
    );
    guard.settle_now(0).await;
    cancel_audit.disarm();
    Err(final_err.into())
}

#[allow(clippy::type_complexity)]
fn prepare_upstream_chat_passthrough(
    acc: &AccountSnapshot,
    chat_val: &Value,
    upstream_model: &str,
    force_tier: Option<&str>,
) -> Result<(String, Bytes, bool, String, Vec<(String, String)>), AppError> {
    let api_key = acc
        .credentials
        .get("api_key")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| AppError::unauthorized("MISSING_UPSTREAM_KEY", "Upstream API key missing"))?
        .to_string();
    let base = acc.base_url();
    let url = if base.ends_with("/v1") {
        format!("{base}/chat/completions")
    } else {
        format!("{base}/v1/chat/completions")
    };
    let mut next = chat_val.clone();
    if let Some(obj) = next.as_object_mut() {
        obj.insert("model".into(), Value::String(upstream_model.to_string()));
        if let Some(t) = force_tier {
            obj.insert("service_tier".into(), Value::String(t.to_string()));
        }
    }
    let body = Bytes::from(
        serde_json::to_vec(&next).map_err(|e| AppError::Internal(anyhow::anyhow!(e)))?,
    );
    Ok((url, body, false, api_key, Vec::new()))
}

#[allow(clippy::too_many_arguments, clippy::type_complexity)]
fn prepare_upstream_responses_request(
    state: &AppState,
    acc: &AccountSnapshot,
    val: &Value,
    raw_body: &Bytes,
    body_modified: bool,
    upstream_model: &str,
    is_compact: bool,
    force_tier: Option<&str>,
    inbound_headers: &HeaderMap,
    sticky_hash: Option<&str>,
    api_key_id: i64,
    codex_cfg: &apicloud_core::config::CodexClientPolicy,
) -> Result<(String, Bytes, bool, String, Vec<(String, String)>), AppError> {
    if acc.auth_type.is_codex_oauth_like() {
        let token = acc
            .credentials
            .get("access_token")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                AppError::unauthorized("MISSING_OAUTH_TOKEN", "OAuth access token missing")
            })?
            .to_string();
        let url = if is_compact {
            state
                .test_upstream_overrides
                .codex_compact_url
                .as_deref()
                .unwrap_or(CHATGPT_CODEX_COMPACT_URL)
                .to_string()
        } else {
            state
                .test_upstream_overrides
                .codex_responses_url
                .as_deref()
                .unwrap_or(CHATGPT_CODEX_RESPONSES_URL)
                .to_string()
        };
        let responses_lite = inbound_headers.contains_key("x-openai-internal-codex-responses-lite")
            || inbound_headers.contains_key("x-responses-lite");
        let fp_ids = resolve_codex_fingerprint_ids(
            acc,
            inbound_headers,
            &codex_cfg.default_fingerprint_mode,
        );
        let body = transform_for_codex_oauth(
            val.clone(),
            upstream_model,
            is_compact,
            force_tier,
            sticky_hash,
            responses_lite,
            fp_ids.as_ref(),
        )?;
        let mut hdrs: Vec<(String, String)> = build_codex_oauth_client_headers_for_profile(
            Some(codex_cfg),
            resolve_account_os_profile(acc).as_deref(),
        )
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
        if let Some(cid) = acc
            .credentials
            .get("chatgpt_account_id")
            .and_then(|v| v.as_str())
            && !cid.is_empty()
        {
            hdrs.push(("chatgpt-account-id".into(), cid.to_string()));
        }
        for name in CODEX_HTTP_PASSTHROUGH_HEADERS {
            if let Some(v) = inbound_headers.get(*name).and_then(|h| h.to_str().ok()) {
                hdrs.push(((*name).to_string(), v.to_string()));
            }
        }
        if let Some(fp) = fp_ids.as_ref() {
            apply_fingerprint_headers(&mut hdrs, fp);
        }
        if let Some(ts) = inbound_headers
            .get("x-codex-turn-state")
            .and_then(|h| h.to_str().ok())
        {
            // R2-072: Fail-closed (`unwrap_or(false)`) when provenance cache misses so turn-state never leaks across accounts!
            let same_account = sticky_hash
                .and_then(|sh| {
                    state
                        .caches
                        .turn_state_provenance
                        .get(&(api_key_id, sh.to_string()))
                })
                .map(|minted_aid| minted_aid == acc.id)
                .unwrap_or(false);
            if same_account {
                hdrs.push(("x-codex-turn-state".into(), ts.to_string()));
            }
        }
        Ok((url, body, true, token, hdrs))
    } else {
        let api_key = acc
            .credentials
            .get("api_key")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                AppError::unauthorized("MISSING_UPSTREAM_KEY", "Upstream API key missing")
            })?
            .to_string();
        let base = acc.base_url();
        let suffix = if is_compact {
            "/v1/responses/compact"
        } else {
            "/v1/responses"
        };
        let url = if base.ends_with("/v1") {
            format!("{}{}", base, suffix.trim_start_matches("/v1"))
        } else {
            format!("{base}{suffix}")
        };
        // R2-049: Always re-serialize `working_val` when `body_modified` is true (compact fallback / encrypted strip)!
        let needs_rewrite = body_modified
            || val.get("model").and_then(|v| v.as_str()) != Some(upstream_model)
            || force_tier.is_some();
        let body = if !needs_rewrite {
            raw_body.clone()
        } else {
            let mut next = val.clone();
            if let Some(obj) = next.as_object_mut() {
                obj.insert("model".into(), Value::String(upstream_model.to_string()));
                if let Some(t) = force_tier {
                    obj.insert("service_tier".into(), Value::String(t.to_string()));
                }
            }
            Bytes::from(serde_json::to_vec(&next).unwrap_or_else(|_| raw_body.to_vec()))
        };
        Ok((url, body, false, api_key, Vec::new()))
    }
}

// =============================================================================
// 2. GET /v1/responses (WebSocket Relay with Handshake Isolation & Per-Turn Billing)
// =============================================================================

#[allow(clippy::too_many_arguments)]
fn record_ws_handshake_headers(
    state: &AppState,
    api_key_id: i64,
    turn_sticky_hash: Option<&str>,
    acc: &AccountSnapshot,
    group: &apicloud_core::domain::GroupSnapshot,
    client_kind: InboundClientKind,
    inbound_headers: &HeaderMap,
    quota_cfg: &QuotaAutoPauseDefaults,
    up_headers: &HeaderMap,
) {
    if up_headers.is_empty() {
        return;
    }
    observe_codex_models_etag_hint(state, group, client_kind, inbound_headers, up_headers);
    if up_headers.contains_key("x-codex-turn-state") {
        record_turn_state_provenance(state, api_key_id, turn_sticky_hash, acc.id);
    }
    if let Some(patch) = parse_codex_ratelimit_headers(up_headers) {
        persist_codex_quota_patch_async_if_allowed(state, acc, quota_cfg, patch);
    }
}

#[allow(clippy::too_many_arguments)]
async fn reject_ws_message_too_large(
    state: &AppState,
    up_conn: apicloud_openai::ws::CheckedOutWs,
    guard_opt: &mut Option<AdmissionGuard>,
    client_ws: &mut AxumWebSocket,
    turn_req_id: &str,
    snap: &ApiKeyAuthSnapshot,
    account_id: i64,
    proxy_id: Option<i64>,
    model: &str,
    turn_started: Instant,
    client_ip: &str,
    inbound_headers: &HeaderMap,
    max_bytes: usize,
) {
    state.ws_pool.checkin(up_conn).await;
    if let Some(g) = guard_opt.take() {
        g.settle_now(0).await;
    }
    let err_msg = format!("WebSocket message exceeds upstream limit ({max_bytes} bytes)");
    let too_large_err = AppError::Api {
        status: 413,
        code: "message_too_large".into(),
        error_type: "invalid_request_error".into(),
        message: err_msg.clone(),
        phase: ErrorPhase::Client,
        category: ErrorCategory::InvalidRequest,
        retry_after: None,
    };
    record_gateway_error_inner(
        state,
        turn_req_id,
        snap,
        Some(account_id),
        proxy_id,
        Some(model),
        "/v1/responses",
        &too_large_err,
        None,
        turn_started,
        client_ip,
        inbound_headers,
        false,
        GatewayErrorLogKind::TerminalNonSlaClient,
    );
    let _ = send_client_ws_bounded(
        client_ws,
        AxumWsMsg::Text(
            json!({
                "type": "error",
                "error": {
                    "code": "message_too_large",
                    "type": "invalid_request_error",
                    "message": err_msg,
                }
            })
            .to_string()
            .into(),
        ),
    )
    .await;
}

/// Dispatch upstream WS checkout/dial with optional backup proxy failover on transport/407 errors (BE-16).
#[allow(clippy::too_many_arguments)]
async fn checkout_or_dial_ws_with_proxy_failover(
    state: &AppState,
    acc_id: i64,
    is_oauth: bool,
    primary_proxy: Option<&ProxySnapshot>,
    backup_proxy: Option<&ProxySnapshot>,
    compat_key: &str,
    ws_url: &str,
    bearer: &str,
    extra_headers: &[(String, String)],
    force_fresh: bool,
    cookie_affinity_scope: Option<&str>,
    ws_affinity: WsCheckoutAffinity<'_>,
) -> Result<(apicloud_openai::ws::CheckedOutWs, Option<i64>), (Box<apicloud_openai::ws::WsDialFailure>, Option<i64>)>
{
    checkout_or_dial_ws_with_proxy_failover_inner(
        state,
        acc_id,
        is_oauth,
        primary_proxy,
        backup_proxy,
        compat_key,
        ws_url,
        bearer,
        extra_headers,
        force_fresh,
        true,
        cookie_affinity_scope,
        ws_affinity,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn checkout_or_dial_ws_with_proxy_failover_inner(
    state: &AppState,
    acc_id: i64,
    is_oauth: bool,
    primary_proxy: Option<&ProxySnapshot>,
    backup_proxy: Option<&ProxySnapshot>,
    compat_key: &str,
    ws_url: &str,
    bearer: &str,
    extra_headers: &[(String, String)],
    force_fresh: bool,
    apply_h2_cooldowns: bool,
    cookie_affinity_scope: Option<&str>,
    ws_affinity: WsCheckoutAffinity<'_>,
) -> Result<(apicloud_openai::ws::CheckedOutWs, Option<i64>), (Box<apicloud_openai::ws::WsDialFailure>, Option<i64>)>
{
    let mut proxies_to_try: Vec<(Option<&ProxySnapshot>, Option<i64>)> =
        vec![(primary_proxy, primary_proxy.map(|p| p.id))];
    if let Some(bp) = backup_proxy {
        proxies_to_try.push((Some(bp), Some(bp.id)));
    } else if primary_proxy.is_some_and(|p| p.fallback_mode == "direct") {
        if !is_oauth {
            proxies_to_try.push((None, None));
        } else {
            warn!(
                account_id = acc_id,
                proxy_id = ?primary_proxy.map(|p| p.id),
                "Blocked direct fallback for OAuth account to prevent origin IP exposure"
            );
        }
    }

    let cooldowns = apply_h2_cooldowns.then(|| state.settings.load().cooldowns.clone());
    let has_explicit_cookie = extra_headers
        .iter()
        .any(|(hk, _)| hk.eq_ignore_ascii_case("cookie"));
    let mut last_err: Option<(Box<apicloud_openai::ws::WsDialFailure>, Option<i64>)> = None;
    for (idx, (px, px_id)) in proxies_to_try.iter().enumerate() {
        let mut attempt_headers_owned: Option<Vec<(String, String)>> = None;
        if is_oauth
            && !has_explicit_cookie
            && let Some(cookie_hdr) = state
                .http_pool
                .infra_cookie_header_for_request_with_affinity(
                    acc_id,
                    *px_id,
                    ws_url,
                    cookie_affinity_scope,
                )
        {
            let mut h = extra_headers.to_vec();
            h.push(("Cookie".into(), cookie_hdr));
            attempt_headers_owned = Some(h);
        }
        let attempt_headers = attempt_headers_owned.as_deref().unwrap_or(extra_headers);
        let ws_key = UpstreamWsPool::make_key(acc_id, *px, compat_key.to_string());
        match state
            .ws_pool
            .checkout_or_dial_with_affinity(
                &state.http_pool,
                ws_key,
                is_oauth,
                *px,
                ws_url,
                bearer,
                attempt_headers,
                force_fresh,
                cooldowns.as_ref(),
                apply_h2_cooldowns,
                ws_affinity,
            )
            .await
        {
            Ok(conn) => {
                if is_oauth {
                    state
                        .http_pool
                        .record_infra_cookies_from_response_with_affinity(
                            acc_id,
                            *px_id,
                            ws_url,
                            &conn.response_headers,
                            cookie_affinity_scope,
                        );
                }
                return Ok((conn, *px_id));
            }
            Err(fail) => {
                if is_oauth && !fail.headers.is_empty() {
                    state
                        .http_pool
                        .record_infra_cookies_from_response_with_affinity(
                            acc_id,
                            *px_id,
                            ws_url,
                            &fail.headers,
                            cookie_affinity_scope,
                        );
                }
                // Only fail over to backup proxy/direct when transport/dial failed or proxy returned 407.
                let is_proxy_transport_err = fail.status.is_none() || fail.status == Some(407);
                if is_proxy_transport_err && idx + 1 < proxies_to_try.len() {
                    warn!(
                        account_id = acc_id,
                        proxy_id = ?px_id,
                        status = ?fail.status,
                        error = %fail.error,
                        "Primary proxy WS dial failed; attempting backup proxy/fallback"
                    );
                    last_err = Some((fail, *px_id));
                    continue;
                }
                return Err((fail, *px_id));
            }
        }
    }
    Err(last_err.expect("proxies_to_try is non-empty"))
}

pub async fn responses_ws(
    State(state): State<AppState>,
    OptionalPeerAddr(peer): OptionalPeerAddr,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> ApiResult<Response> {
    let settings = state.settings.load();
    let client_kind = check_inbound_client_gate(&headers, &settings.codex_client)?;
    let (snap, client_ip) = authenticate_gateway_key(&state, &headers, peer, true).await?;

    {
        let pool_snap = state.snapshots.load();
        let now = Utc::now();
        let mut saw_codex_only_blocked = false;
        let mut has_ready_account = false;
        if let Some(accs) = pool_snap.by_group.get(&snap.group.id) {
            for a in accs {
                if snap.group.require_oauth_only && !a.auth_type.is_codex_oauth_like() {
                    continue;
                }
                if !apicloud_scheduler::quota_pause::evaluate_account_runtime(
                    a,
                    &settings.quota_auto_pause,
                    now,
                )
                .schedulable_now
                {
                    continue;
                }
                // BE-16: Fail closed when account's configured proxy is missing/disabled so we don't
                // accept a WS upgrade only to fail every turn immediately.
                if resolve_active_proxy_fail_closed(a, &pool_snap.proxies).is_none() {
                    continue;
                }
                if check_codex_client_gate(client_kind, a, &settings.codex_client).is_err() {
                    saw_codex_only_blocked = true;
                    continue;
                }
                has_ready_account = true;
                break;
            }
        }
        if !has_ready_account {
            // R2-199 / R2-235: Propagate 403 CODEX_CLI_ONLY when all schedulable accounts are Codex-CLI-only OAuth!
            if saw_codex_only_blocked {
                return Err(AppError::forbidden(
                    "CODEX_CLI_ONLY",
                    "This account pool only accepts official Codex CLI requests",
                )
                .into());
            }
            return Ok(Response::builder()
                .status(StatusCode::UPGRADE_REQUIRED)
                .header(header::UPGRADE, "HTTP/1.1")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "error": {
                            "type": "websocket_unavailable",
                            "code": "WS_FALLBACK_TO_HTTP",
                            "message": "No available upstream WebSocket accounts in this routing group; please fall back to HTTP SSE."
                        }
                    })
                    .to_string(),
                ))
                .map_err(|e| AppError::Internal(anyhow::anyhow!(e)))?);
        }
    }

    let conn_id = format!("ws_{}", Uuid::now_v7().simple());
    let now_sec = Utc::now().timestamp();
    let ws_mult = settings
        .codex_client
        .ws_ingress_max_conns_multiplier
        .clamp(1, 16) as usize;
    let max_conns = (snap.user_concurrency_limit.max(1) as usize)
        .saturating_mul(ws_mult)
        .min(128);

    // R2-005: Dual-layer WS ingress lease (per User + per API Key).
    let leased = acquire_ws_ingress_lease(
        &state.redis,
        snap.user_id,
        snap.api_key_id,
        &conn_id,
        max_conns,
        max_conns,
        now_sec,
        60,
    )
    .await?;
    if !leased {
        let ws_limit_err = AppError::rate_limited(
            "WS_INGRESS_LIMIT",
            "Too many concurrent WebSocket connections for this account or API key",
            Some(5),
        );
        record_local_429_if_needed(
            &state,
            &conn_id,
            &snap,
            None,
            "/v1/responses",
            &ws_limit_err,
            Instant::now(),
            &client_ip,
            &headers,
        );
        return Err(ws_limit_err.into());
    }

    // R2-204: RAII guard ensures lease is released even if upgrade future is dropped before callback runs.
    let lease_guard = WsIngressLeaseGuard::new(state.clone(), snap.user_id, snap.api_key_id, conn_id.clone());
    let base_sticky_hash = derive_session_hash(&headers, None);
    let state_clone = state.clone();

    // R2-229: Enforce bounded inbound WS buffers/frame limits and allowlisted Sec-WebSocket-Protocol negotiation.
    Ok(ws
        .protocols(["openai-beta.responses.v1", "openai-realtime", "realtime"])
        .max_frame_size(UPSTREAM_WS_MAX_FRAME_SIZE)
        .max_message_size(UPSTREAM_WS_MAX_MESSAGE_SIZE)
        .max_write_buffer_size(UPSTREAM_WS_MAX_WRITE_BUFFER_SIZE)
        .on_upgrade(move |socket| async move {
            let state_bg = state_clone.clone();
            let handle = state_bg.bg_tasks.spawn(async move {
                run_ws_session(
                    state_clone,
                    socket,
                    snap,
                    peer,
                    lease_guard,
                    base_sticky_hash,
                    client_ip,
                    headers,
                    client_kind,
                )
                .await;
            });
            let _ = handle.await;
        }))
}

async fn send_client_ws_bounded(ws: &mut AxumWebSocket, msg: AxumWsMsg) -> bool {
    matches!(tokio::time::timeout(WS_WRITE_TIMEOUT, ws.send(msg)).await, Ok(Ok(())))
}

struct PreparedWsDialParams {
    ws_url: String,
    bearer: String,
    extra_hdrs: Vec<(String, String)>,
    compat_key: String,
    turn_state_header: Option<String>,
    fp_ids: Option<CodexFingerprintIds>,
}

/// Build canonical upstream WebSocket dial URL, credentials, converged headers, and `WsPoolKey`
/// compatibility key. Shared between live WS turns and speculative post-upgrade pre-dial so both
/// hit the exact same `UpstreamWsPool` bucket with identical anti-ban headers & fingerprints.
fn prepare_ws_dial_params(
    state: &AppState,
    acc: &AccountSnapshot,
    api_key_id: i64,
    sticky_hash: Option<&str>,
    inbound_headers: &HeaderMap,
    codex_policy: &CodexClientPolicy,
) -> Result<PreparedWsDialParams, Option<AppError>> {
    let is_oauth = acc.auth_type.is_codex_oauth_like();
    let (ws_url, bearer) = if is_oauth {
        let tok = acc
            .credentials
            .get("access_token")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let Some(t) = tok else {
            return Err(None);
        };
        let ws_base = state
            .test_upstream_overrides
            .codex_ws_url
            .as_deref()
            .unwrap_or(CHATGPT_CODEX_WS_URL);
        (ws_base.to_string(), t.to_string())
    } else {
        let key = acc
            .credentials
            .get("api_key")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let Some(k) = key else {
            return Err(None);
        };
        match build_apikey_ws_url(&acc.base_url()) {
            Ok(u) => (u, k.to_string()),
            Err(e) => return Err(Some(e)),
        }
    };

    let fp_mode = effective_fingerprint_mode(acc, &codex_policy.default_fingerprint_mode);
    let fp_ids = if is_oauth {
        resolve_codex_fingerprint_ids(acc, inbound_headers, &codex_policy.default_fingerprint_mode)
    } else {
        None
    };

    // R2-062 / R2-200: Attach Codex/ChatGPT private headers ONLY for OAuth accounts!
    let ws_beta = resolve_ws_openai_beta(inbound_headers);
    let mut extra_hdrs: Vec<(String, String)> = Vec::new();
    let turn_state_header = if is_oauth {
        extra_hdrs.push(("OpenAI-Beta".into(), ws_beta));
        for (hk, hv) in build_codex_oauth_client_headers_for_profile(
            Some(codex_policy),
            resolve_account_os_profile(acc).as_deref(),
        ) {
            extra_hdrs.push((hk.to_string(), hv));
        }
        if let Some(cid) = acc
            .credentials
            .get("chatgpt_account_id")
            .and_then(|v| v.as_str())
            && !cid.is_empty()
        {
            extra_hdrs.push(("chatgpt-account-id".into(), cid.to_string()));
        }
        for hname in CODEX_WS_PASSTHROUGH_HEADERS {
            if let Some(hv) = inbound_headers.get(*hname).and_then(|v| v.to_str().ok()) {
                extra_hdrs.push(((*hname).to_string(), hv.to_string()));
            }
        }
        if let Some(fp) = fp_ids.as_ref() {
            apply_fingerprint_headers(&mut extra_hdrs, fp);
        }
        let mut turn_state_header = None;
        if let Some(ts) = inbound_headers
            .get("x-codex-turn-state")
            .and_then(|v| v.to_str().ok())
        {
            let same_acc = sticky_hash
                .and_then(|sh| {
                    state
                        .caches
                        .turn_state_provenance
                        .get(&(api_key_id, sh.to_string()))
                })
                .map(|m| m == acc.id)
                .unwrap_or(false);
            if same_acc {
                turn_state_header = Some(ts.to_string());
                extra_hdrs.push(("x-codex-turn-state".into(), ts.to_string()));
            }
        }
        turn_state_header
    } else {
        extra_hdrs.push(("OpenAI-Beta".into(), ws_beta));
        None
    };

    // Use converged outbound headers for OAuth accounts so heterogeneous inbound
    // telemetry headers never fragment the WS pool; keep inbound session isolation
    // for non-OAuth apikey accounts whose `extra_hdrs` omits `session-id`/`user-agent`.
    let compat_key = if is_oauth {
        compute_outbound_handshake_compat_key(
            api_key_id,
            &extra_hdrs,
            &ws_url,
            fp_mode.as_str(),
            &bearer,
        )
    } else {
        compute_handshake_compat_key(
            api_key_id,
            inbound_headers,
            &ws_url,
            fp_mode.as_str(),
            &bearer,
        )
    };

    Ok(PreparedWsDialParams {
        ws_url,
        bearer,
        extra_hdrs,
        compat_key,
        turn_state_header,
        fp_ids,
    })
}

/// Ready-connection payload handed off by `PendingWsPredial` (compile-time Ok-only invariant).
type PredialReadyConn = (apicloud_openai::ws::CheckedOutWs, Option<i64>);

/// Full isolation match key for speculative WS pre-dial handoff.
/// Covers account, primary/backup proxy IDs + full config fingerprints + primary fallback_mode,
/// handshake `compat_key`, and exact `x-codex-turn-state` header attachment.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PredialMatchKey {
    account_id: i64,
    primary_proxy_id: Option<i64>,
    primary_proxy_fp: u64,
    primary_fallback_mode: Option<String>,
    backup_proxy_id: Option<i64>,
    backup_proxy_fp: u64,
    compat_key: String,
    turn_state_header: Option<String>,
}

impl PredialMatchKey {
    fn build(
        account_id: i64,
        primary_proxy: Option<&ProxySnapshot>,
        backup_proxy: Option<&ProxySnapshot>,
        compat_key: String,
        turn_state_header: Option<String>,
    ) -> Self {
        Self {
            account_id,
            primary_proxy_id: primary_proxy.map(|p| p.id),
            primary_proxy_fp: proxy_config_fingerprint(primary_proxy),
            primary_fallback_mode: primary_proxy.map(|p| p.fallback_mode.clone()),
            backup_proxy_id: backup_proxy.map(|p| p.id),
            backup_proxy_fp: proxy_config_fingerprint(backup_proxy),
            compat_key,
            turn_state_header,
        }
    }
}

type PredialClaimReq = (
    PredialMatchKey,
    tokio::sync::oneshot::Sender<Option<PredialReadyConn>>,
);

/// Non-blocking session-owned speculative upstream WS pre-dial handle.
/// Dropping this handle cancels only an in-progress dial (never interrupting `ws_pool.checkin`),
/// with zero bare `tokio::spawn` and zero TOCTOU socket leaks.
struct PendingWsPredial {
    claim_tx: Option<tokio::sync::oneshot::Sender<PredialClaimReq>>,
    cancel: tokio_util::sync::CancellationToken,
}

impl PendingWsPredial {
    async fn claim(mut self, key: PredialMatchKey) -> Option<PredialReadyConn> {
        let tx = self.claim_tx.take()?;
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        if tx.send((key, reply_tx)).is_err() {
            return None;
        }
        reply_rx.await.ok().flatten()
    }
}

impl Drop for PendingWsPredial {
    fn drop(&mut self) {
        let _ = self.claim_tx.take();
        self.cancel.cancel();
    }
}

async fn return_or_close_predial_conn(
    ws_pool: &UpstreamWsPool,
    shutdown_token: &tokio_util::sync::CancellationToken,
    conn: apicloud_openai::ws::CheckedOutWs,
    start_epoch: u64,
) {
    if !shutdown_token.is_cancelled()
        && !conn.is_expired()
        && ws_pool.eviction_epoch() == start_epoch
    {
        ws_pool.checkin(conn).await;
    } else {
        ws_close_with_timeout(conn.ws);
    }
}

/// Immediately spawn (0ms non-blocking) a session-owned speculative upstream WSS pre-dial task
/// tracked by `state.bg_tasks`. Guards against amplification via `(node_id, api_key_id)` debounce,
/// zero-quota blocking, verified-account health gate (`ewma.success_samples >= 1`, no active
/// overload/high-error degradation), per-key `UpstreamWsPool::try_acquire_predial_slot` dedup &
/// global cap, `force_fresh = true`, `apply_h2_cooldowns = false`, full `PredialMatchKey` +
/// `eviction_epoch` verification, and Ok-only handoff (5s Ok -> `checkin` into keepalive pool;
/// any speculative Err is dropped so real turns always run standard `apply_h2_cooldowns = true`
/// dial & H2 fallback accounting).
fn spawn_session_ws_predial(
    state: &AppState,
    snap: &Arc<ApiKeyAuthSnapshot>,
    base_sticky_hash: Option<&str>,
    inbound_headers: &HeaderMap,
    client_kind: InboundClientKind,
) -> Option<PendingWsPredial> {
    if state.shutdown_token.is_cancelled() || api_key_has_zero_quota_block(snap) {
        return None;
    }
    if !allow_ws_predial_debounce(&state.node_id, snap.api_key_id, Instant::now()) {
        return None;
    }

    let (claim_tx, mut claim_rx) = tokio::sync::oneshot::channel::<PredialClaimReq>();
    let cancel = tokio_util::sync::CancellationToken::new();
    let cancel_bg = cancel.clone();
    let state_bg = state.clone();
    let snap_bg = snap.clone();
    let sticky_bg = base_sticky_hash.map(ToString::to_string);
    let hdrs_bg = inbound_headers.clone();

    state.bg_tasks.spawn(async move {
        if cancel_bg.is_cancelled() || state_bg.shutdown_token.is_cancelled() {
            return;
        }
        let settings = state_bg.settings.load();
        let pool_snap = state_bg.snapshots.load();
        let Some(accs) = pool_snap.by_group.get(&snap_bg.group.id) else {
            return;
        };

        #[derive(Clone)]
        struct PredialCandidate {
            acc: Arc<AccountSnapshot>,
            primary: Option<Arc<ProxySnapshot>>,
            backup: Option<Arc<ProxySnapshot>>,
        }

        let now = Utc::now();
        let mut ready: Vec<PredialCandidate> = Vec::new();
        for a in accs {
            if snap_bg.group.require_oauth_only && !a.auth_type.is_codex_oauth_like() {
                continue;
            }
            if !apicloud_scheduler::quota_pause::evaluate_account_runtime(
                a,
                &settings.quota_auto_pause,
                now,
            )
            .schedulable_now
            {
                continue;
            }
            let Some(px) = resolve_active_proxy_fail_closed(a, &pool_snap.proxies) else {
                continue;
            };
            if let Some(p) = px.primary.as_ref()
                && state_bg.ewma.is_proxy_waf_cooled_down(p.id)
            {
                continue;
            }
            if check_codex_client_gate(client_kind, a, &settings.codex_client).is_err() {
                continue;
            }
            ready.push(PredialCandidate {
                acc: a.clone(),
                primary: px.primary,
                backup: px.backup,
            });
        }
        if ready.is_empty() {
            return;
        }

        let eligible_accs: Vec<Arc<AccountSnapshot>> =
            ready.iter().map(|c| c.acc.clone()).collect();
        let target = if let Some(sh) = sticky_bg.as_deref() {
            let sticky_res = tokio::select! {
                biased;
                _ = cancel_bg.cancelled() => return,
                r = tokio::time::timeout(
                    WS_PREDIAL_STICKY_LOOKUP_TIMEOUT,
                    get_sticky_session(&state_bg.redis, snap_bg.group.id, sh),
                ) => r,
            };
            match sticky_res {
                Ok(Ok(Some(sticky_aid))) => {
                    ready.iter().find(|c| c.acc.id == sticky_aid).and_then(|cand| {
                        let ewma = state_bg.ewma.get(sticky_aid);
                        // Reuse AccountScheduler::should_sticky_escape directly so pool-wide slow
                        // conditions and overload/error thresholds match live routing 1:1.
                        if state_bg.scheduler.should_sticky_escape(
                            sticky_aid,
                            &ewma,
                            &eligible_accs,
                            &settings.scheduler,
                        ) {
                            None
                        } else {
                            Some(cand.clone())
                        }
                    })
                }
                _ => None,
            }
        } else {
            None
        }
        .or_else(|| if ready.len() == 1 { ready.into_iter().next() } else { None });

        let Some(PredialCandidate {
            acc,
            primary: primary_proxy,
            backup: backup_proxy,
        }) = target
        else {
            return;
        };
        // Only speculatively pre-dial accounts with at least one verified healthy success
        // (`success_samples > 0`) and not currently degraded/overloaded (protects both sticky
        // and single-account pools from pre-dialing cold, error-only, or overloaded accounts).
        let acc_ewma = state_bg.ewma.get(acc.id);
        if acc_ewma.success_samples == 0
            || acc_ewma.overload_streak > 0
            || (acc_ewma.samples >= 3
                && acc_ewma.error_rate > settings.scheduler.sticky_escape_error_rate)
        {
            return;
        }
        let Ok(dial) = prepare_ws_dial_params(
            &state_bg,
            &acc,
            snap_bg.api_key_id,
            sticky_bg.as_deref(),
            &hdrs_bg,
            &settings.codex_client,
        ) else {
            return;
        };

        let my_key = PredialMatchKey::build(
            acc.id,
            primary_proxy.as_deref(),
            backup_proxy.as_deref(),
            dial.compat_key.clone(),
            dial.turn_state_header.clone(),
        );

        // If the first turn already arrived while resolving sticky/metadata, abort early on mismatch.
        let mut claimed_reply: Option<tokio::sync::oneshot::Sender<Option<PredialReadyConn>>> =
            None;
        match claim_rx.try_recv() {
            Ok((req_key, reply_tx)) => {
                if req_key != my_key {
                    let _ = reply_tx.send(None);
                    return;
                }
                claimed_reply = Some(reply_tx);
            }
            Err(tokio::sync::oneshot::error::TryRecvError::Closed) => return,
            Err(tokio::sync::oneshot::error::TryRecvError::Empty) => {}
        }

        if (cancel_bg.is_cancelled() && claimed_reply.is_none())
            || state_bg.shutdown_token.is_cancelled()
        {
            if let Some(reply_tx) = claimed_reply {
                let _ = reply_tx.send(None);
            }
            return;
        }
        let pool_key =
            UpstreamWsPool::make_key(acc.id, primary_proxy.as_deref(), dial.compat_key.clone());
        let Some(_slot_guard) = state_bg.ws_pool.try_acquire_predial_slot(pool_key).await else {
            if let Some(reply_tx) = claimed_reply {
                let _ = reply_tx.send(None);
            }
            return;
        };

        let start_epoch = state_bg.ws_pool.eviction_epoch();
        let predial_cookie_scope =
            build_session_cookie_affinity_scope(snap_bg.api_key_id, sticky_bg.as_deref());
        let dial_fut = tokio::time::timeout(
            WS_PREDIAL_DIAL_TIMEOUT,
            checkout_or_dial_ws_with_proxy_failover_inner(
                &state_bg,
                acc.id,
                acc.auth_type.is_codex_oauth_like(),
                primary_proxy.as_deref(),
                backup_proxy.as_deref(),
                &dial.compat_key,
                &dial.ws_url,
                &dial.bearer,
                &dial.extra_hdrs,
                true,  // force_fresh: never steal idle warm sockets from other sessions
                false, // apply_h2_cooldowns: never pollute H2 downgrade counters before a real turn
                Some(&predial_cookie_scope),
                WsCheckoutAffinity::default(),
            ),
        );
        tokio::pin!(dial_fut);

        let timed_outcome = loop {
            tokio::select! {
                biased;
                _ = cancel_bg.cancelled(), if claimed_reply.is_none() => {
                    return;
                }
                claim_res = &mut claim_rx, if claimed_reply.is_none() => {
                    match claim_res {
                        Ok((req_key, reply_tx)) => {
                            if req_key != my_key {
                                let _ = reply_tx.send(None);
                                return;
                            }
                            claimed_reply = Some(reply_tx);
                        }
                        Err(_) => return,
                    }
                }
                res = &mut dial_fut => {
                    break res;
                }
            }
        };

        let Ok(outcome) = timed_outcome else {
            if let Some(reply_tx) = claimed_reply {
                let _ = reply_tx.send(None);
            }
            return;
        };

        // Dial completed: NEVER let `cancel_bg` interrupt `checkin` or graceful socket close.
        match outcome {
            Ok((mut conn, px_id)) => {
                // Mark as reused so any transient first-write failure on a pre-dialed socket
                // transparently redials fresh rather than penalizing a healthy account.
                conn.reused = true;

                if let Some(reply_tx) = claimed_reply {
                    if !state_bg.shutdown_token.is_cancelled()
                        && !conn.is_expired()
                        && state_bg.ws_pool.eviction_epoch() == start_epoch
                    {
                        if let Err(Some((c, _))) = reply_tx.send(Some((conn, px_id))) {
                            return_or_close_predial_conn(
                                &state_bg.ws_pool,
                                &state_bg.shutdown_token,
                                c,
                                start_epoch,
                            )
                            .await;
                        }
                    } else {
                        let _ = reply_tx.send(None);
                        ws_close_with_timeout(conn.ws);
                    }
                    return;
                }

                // Wait briefly for the first turn; otherwise check into UpstreamWsPool so it gets
                // full Ping/Pong keepalive and pool eviction lifecycle immediately.
                tokio::select! {
                    biased;
                    claim_res = &mut claim_rx => {
                        match claim_res {
                            Ok((req_key, reply_tx)) => {
                                if req_key == my_key
                                    && !state_bg.shutdown_token.is_cancelled()
                                    && !conn.is_expired()
                                    && state_bg.ws_pool.eviction_epoch() == start_epoch
                                {
                                    if let Err(Some((c, _))) = reply_tx.send(Some((conn, px_id))) {
                                        return_or_close_predial_conn(
                                            &state_bg.ws_pool,
                                            &state_bg.shutdown_token,
                                            c,
                                            start_epoch,
                                        )
                                        .await;
                                    }
                                } else {
                                    let _ = reply_tx.send(None);
                                    return_or_close_predial_conn(
                                        &state_bg.ws_pool,
                                        &state_bg.shutdown_token,
                                        conn,
                                        start_epoch,
                                    )
                                    .await;
                                }
                            }
                            Err(_) => {
                                return_or_close_predial_conn(
                                    &state_bg.ws_pool,
                                    &state_bg.shutdown_token,
                                    conn,
                                    start_epoch,
                                )
                                .await;
                            }
                        }
                    }
                    _ = tokio::time::sleep(WS_PREDIAL_OK_HANDOFF_TTL) => {
                        return_or_close_predial_conn(
                            &state_bg.ws_pool,
                            &state_bg.shutdown_token,
                            conn,
                            start_epoch,
                        )
                        .await;
                    }
                }
            }
            Err((fail, px_id)) => {
                // Never hand off speculative dial failures (which ran with `apply_h2_cooldowns = false`):
                // return `None` so the real first turn performs a standard `apply_h2_cooldowns = true`
                // dial with accurate H2 fallback accounting and without penalizing healthy accounts on
                // speculative transient blips.
                debug!(
                    account_id = acc.id,
                    proxy_id = ?px_id,
                    status = ?fail.status,
                    "Discarding speculative WS pre-dial failure so real turn dials cleanly"
                );
                if let Some(reply_tx) = claimed_reply {
                    let _ = reply_tx.send(None);
                }
            }
        }
    });

    Some(PendingWsPredial { claim_tx: Some(claim_tx), cancel })
}

#[allow(clippy::too_many_arguments)]
async fn run_ws_session(
    state: AppState,
    mut client_ws: AxumWebSocket,
    mut snap: Arc<ApiKeyAuthSnapshot>,
    peer: Option<SocketAddr>,
    lease_guard: WsIngressLeaseGuard,
    base_sticky_hash: Option<String>,
    client_ip: String,
    inbound_headers: HeaderMap,
    client_kind: InboundClientKind,
) {
    let mut pending_predial = spawn_session_ws_predial(
        &state,
        &snap,
        base_sticky_hash.as_deref(),
        &inbound_headers,
        client_kind,
    );
    let mut lease_ticker = tokio::time::interval(std::time::Duration::from_secs(20));
    lease_ticker.tick().await;
    let mut last_completed_response_id: Option<String> = None;

    'session: loop {
        tokio::select! {
            _ = state.shutdown_token.cancelled() => {
                // R2-044: Graceful shutdown sends Close frame cleanly.
                let _ = send_client_ws_bounded(&mut client_ws, AxumWsMsg::Close(None)).await;
                break 'session;
            }
            _ = lease_ticker.tick() => {
                // R2-030 / R2-203: Drop session immediately if ingress lease expired or failed!
                match refresh_ws_ingress_lease(
                    &state.redis,
                    snap.user_id,
                    snap.api_key_id,
                    &lease_guard.conn_id,
                    Utc::now().timestamp(),
                    60,
                )
                .await
                {
                    Ok(true) => {}
                    _ => {
                        let _ = send_client_ws_bounded(&mut client_ws, AxumWsMsg::Close(None)).await;
                        break 'session;
                    }
                }
            }
            maybe_msg = client_ws.recv() => {
                let Some(Ok(msg)) = maybe_msg else {
                    break 'session;
                };
                match msg {
                    AxumWsMsg::Text(text) => {
                        let turn_started = Instant::now();
                        let turn_req_id = format!("wst_{}", Uuid::now_v7().simple());

                        // R2-061: Enforce BodyMemoryBudget on inbound WS frames.
                        let mut frame_budget_permit = match state.body_budget.try_acquire(text.len()) {
                            Ok(p) => Some(p),
                            Err(e) => {
                                if !send_client_ws_bounded(
                                    &mut client_ws,
                                    AxumWsMsg::Text(json!({"type":"error","error":{"code":"BODY_BUDGET_EXCEEDED","message": e.user_safe_message()}}).to_string().into()),
                                ).await {
                                    break 'session;
                                }
                                continue;
                            }
                        };

                        // R2-243: Reject duplicate top-level keys via UniqueTopLevelObject.
                        let mut val = match parse_unique_json_object(text.as_bytes()) {
                            Ok(v) => v,
                            Err(e) => {
                                if !send_client_ws_bounded(
                                    &mut client_ws,
                                    AxumWsMsg::Text(json!({"type":"error","error":{"code":"INVALID_JSON","message": e.user_safe_message()}}).to_string().into()),
                                ).await {
                                    break 'session;
                                }
                                continue;
                            }
                        };
                        let ev_type = val.get("type").and_then(|v| v.as_str()).unwrap_or("");
                        if ev_type != "response.create" {
                            continue;
                        }

                        // Per-turn re-authentication (Moka L1 zero-DB hit).
                        match authenticate_gateway_key(&state, &inbound_headers, peer, true).await {
                            Ok((fresh_snap, _)) => {
                                snap = fresh_snap;
                            }
                            Err(e) => {
                                let _ = send_client_ws_bounded(
                                    &mut client_ws,
                                    AxumWsMsg::Text(
                                        json!({
                                            "type": "error",
                                            "error": {
                                                "code": "AUTH_REVOKED",
                                                "message": e.user_safe_message()
                                            }
                                        })
                                        .to_string()
                                        .into(),
                                    ),
                                )
                                .await;
                                let _ = send_client_ws_bounded(&mut client_ws, AxumWsMsg::Close(None)).await;
                                break 'session;
                            }
                        }

                        // R2-227 / R2-243: Validate top-level `model` and nested `response.model` consistency
                        // and UNCONDITIONALLY reject empty `model`!
                        let top_model = val
                            .get("model")
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty());
                        let nested_model = val
                            .pointer("/response/model")
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty());
                        if let (Some(tm), Some(nm)) = (top_model, nested_model)
                            && tm != nm
                        {
                            if !send_client_ws_bounded(
                                &mut client_ws,
                                AxumWsMsg::Text(json!({"type":"error","error":{"code":"CONFLICTING_MODEL","message":"Conflicting top-level model and response.model"}}).to_string().into()),
                            ).await {
                                break 'session;
                            }
                            continue;
                        }
                        let model = match top_model.or(nested_model) {
                            Some(m) => m.to_string(),
                            None => {
                                if !send_client_ws_bounded(
                                    &mut client_ws,
                                    AxumWsMsg::Text(json!({"type":"error","error":{"code":"MODEL_REQUIRED","message":"Field 'model' is required"}}).to_string().into()),
                                ).await {
                                    break 'session;
                                }
                                continue;
                            }
                        };
                        if reject_nul_bytes("model", &model).is_err() {
                            if !send_client_ws_bounded(
                                &mut client_ws,
                                AxumWsMsg::Text(json!({"type":"error","error":{"code":"INVALID_MODEL","message":"Field 'model' contains invalid characters"}}).to_string().into()),
                            ).await {
                                break 'session;
                            }
                            continue;
                        }
                        if !snap.group.model_allowlist.allows(&model) {
                            if !send_client_ws_bounded(
                                &mut client_ws,
                                AxumWsMsg::Text(json!({"type":"error","error":{"code":"MODEL_NOT_ALLOWED","message":"Model is not allowed in this group"}}).to_string().into()),
                            ).await {
                                break 'session;
                            }
                            continue;
                        }

                        // R2-201: Extract per-turn prompt_cache_key & nested previous_response_id.
                        let turn_pck = val
                            .get("prompt_cache_key")
                            .or_else(|| val.pointer("/response/prompt_cache_key"))
                            .and_then(|v| v.as_str());
                        let turn_sticky_hash =
                            derive_session_hash(&inbound_headers, turn_pck).or_else(|| base_sticky_hash.clone());
                        let prev_rid = val
                            .get("previous_response_id")
                            .or_else(|| val.pointer("/response/previous_response_id"))
                            .and_then(|v| v.as_str())
                            .map(ToString::to_string);
                        let turn_reasoning_effort = val
                            .pointer("/reasoning/effort")
                            .or_else(|| val.pointer("/response/reasoning/effort"))
                            .or_else(|| val.get("reasoning_effort"))
                            .and_then(|v| v.as_str())
                            .map(ToString::to_string);
                        let turn_requested_tier = val
                            .get("service_tier")
                            .or_else(|| val.pointer("/response/service_tier"))
                            .and_then(|v| v.as_str())
                            .map(ToString::to_string);

                        let est_input_tokens = estimate_input_tokens_safe(&val);
                        let est_cost_micros = estimate_admission_cost_micros(
                            &state,
                            &snap,
                            &model,
                            est_input_tokens,
                            turn_requested_tier.as_deref(),
                        );

                        let (guard_init, sticky_aid, mut resp_aid) = match admit_with_rehydration(
                            &state,
                            &snap,
                            &turn_req_id,
                            est_cost_micros,
                            turn_sticky_hash.clone(),
                            prev_rid.clone(),
                        )
                        .await
                        {
                            Ok(x) => x,
                            Err(e) => {
                                pending_predial = None;
                                record_ws_predial_admission_backoff(
                                    &state.node_id,
                                    snap.api_key_id,
                                    Instant::now(),
                                );
                                record_local_429_if_needed(
                                    &state,
                                    &turn_req_id,
                                    &snap,
                                    Some(&model),
                                    "/v1/responses",
                                    &e,
                                    turn_started,
                                    &client_ip,
                                    &inbound_headers,
                                );
                                if !send_client_ws_bounded(
                                    &mut client_ws,
                                    AxumWsMsg::Text(json!({"type":"error","error":{"code":"ADMISSION_REJECTED","message": e.user_safe_message()}}).to_string().into()),
                                ).await {
                                    break 'session;
                                }
                                continue;
                            }
                        };
                        let mut guard_opt = Some(guard_init);

                        let settings = state.settings.load();
                        let mut ws_excluded: HashSet<i64> = HashSet::new();
                        let mut ws_refreshed: HashSet<i64> = HashSet::new();
                        let mut ws_stripped_encrypted = false;
                        let mut ws_conn_limit_retried = false;
                        let mut ws_first_output_timeout_switches: u32 = 0;
                        let mut ws_skip_backoff_once = false;
                        let mut ws_dispatched_hops: u32 = 0;
                        let mut ws_all_hops_capacity_shed = true;
                        let mut turn_completed_or_sent = false;
                        let mut last_ws_codex_gate_err: Option<AppError> = None;
                        let mut last_ws_err: Option<AppError> = None;
                        let mut last_ws_acc_id: Option<i64> = None;
                        let mut last_ws_px_id: Option<i64> = None;
                        let mut last_ws_status: Option<i32> = None;
                        let mut client_disconnected = false;

                        let is_codex_client = matches!(client_kind, InboundClientKind::CodexOfficial);
                        let ws_failover_wall_budget = compute_failover_wall_budget(
                            settings.codex_client.first_output_timeout_seconds,
                        );

                        for ws_attempt in 0..4 {
                            guard_opt
                                .as_mut()
                                .expect("ws admission guard present")
                                .release_current_account()
                                .await;
                            if ws_attempt > 0 {
                                if turn_started.elapsed() >= ws_failover_wall_budget {
                                    warn!(
                                        req_id = %turn_req_id,
                                        elapsed_ms = turn_started.elapsed().as_millis() as i64,
                                        budget_secs = ws_failover_wall_budget.as_secs(),
                                        "Stopping WS failover fanout after wall-clock budget exhausted"
                                    );
                                    if last_ws_codex_gate_err.is_none() {
                                        if ws_dispatched_hops > 0 && ws_all_hops_capacity_shed {
                                            last_ws_err =
                                                Some(AppError::upstream_service_unavailable(
                                                    "UPSTREAM_CAPACITY_SHED",
                                                    "Upstream temporarily shed request capacity",
                                                    ErrorCategory::CapacityShed,
                                                    None,
                                                ));
                                        } else if last_ws_err.is_none() {
                                            last_ws_err = Some(AppError::gateway_timeout(
                                                "UPSTREAM_WS_FIRST_OUTPUT_TIMEOUT",
                                                "Upstream WebSocket failover exceeded wall-clock budget",
                                            ));
                                        }
                                    }
                                    break;
                                }
                                if ws_skip_backoff_once {
                                    ws_skip_backoff_once = false;
                                } else {
                                    tokio::time::sleep(std::time::Duration::from_millis(
                                        150 * (ws_attempt as u64).min(3),
                                    ))
                                    .await;
                                }
                            }
                            let sched_req = ScheduleRequest {
                                req_id: turn_req_id.clone(),
                                group_id: snap.group.id,
                                model: model.clone(),
                                require_oauth_only: snap.group.require_oauth_only,
                                require_apikey_only: !is_codex_client
                                    && settings.codex_client.enforce_codex_cli_only,
                                exclude_free_plan: false,
                                exclude_codex_cli_only_oauth: !is_codex_client,
                                sticky_account_id: sticky_aid,
                                response_account_id: resp_aid,
                                excluded_accounts: ws_excluded.clone(),
                            };
                            let mut scheduled = match state
                                .scheduler
                                .select_and_acquire(
                                    &sched_req,
                                    &settings.scheduler,
                                    &settings.quota_auto_pause,
                                )
                                .await
                            {
                                Ok(s) => s,
                                Err(e) => {
                                    if ws_attempt == 0 {
                                        guard_opt
                                            .as_ref()
                                            .expect("ws admission guard present")
                                            .rollback_rpm_on_pre_dispatch_failure()
                                            .await;
                                    }
                                    if last_ws_codex_gate_err.is_none() {
                                        if ws_attempt > 0
                                            && ws_dispatched_hops > 0
                                            && ws_all_hops_capacity_shed
                                        {
                                            last_ws_err =
                                                Some(AppError::upstream_service_unavailable(
                                                    "UPSTREAM_CAPACITY_SHED",
                                                    "Upstream temporarily shed request capacity",
                                                    ErrorCategory::CapacityShed,
                                                    None,
                                                ));
                                        } else {
                                            last_ws_err = Some(e);
                                        }
                                    }
                                    break;
                                }
                            };
                            guard_opt
                                .as_mut()
                                .expect("ws admission guard present")
                                .set_account_from_scheduled(&mut scheduled);
                            let acc = scheduled.account.clone();
                            if let Err(err) =
                                check_codex_client_gate(client_kind, &acc, &settings.codex_client)
                            {
                                ws_excluded.insert(acc.id);
                                last_ws_codex_gate_err = Some(err);
                                continue;
                            }

                            let is_oauth = acc.auth_type.is_codex_oauth_like();
                            let PreparedWsDialParams {
                                ws_url,
                                bearer,
                                extra_hdrs,
                                compat_key,
                                turn_state_header,
                                fp_ids,
                            } = match prepare_ws_dial_params(
                                &state,
                                &acc,
                                snap.api_key_id,
                                turn_sticky_hash.as_deref(),
                                &inbound_headers,
                                &settings.codex_client,
                            ) {
                                Ok(p) => p,
                                Err(opt_err) => {
                                    // R2-149: Never send empty `Authorization: Bearer `.
                                    ws_dispatched_hops = ws_dispatched_hops.saturating_add(1);
                                    ws_all_hops_capacity_shed = false;
                                    ws_excluded.insert(acc.id);
                                    if let Some(e) = opt_err {
                                        last_ws_err = Some(e);
                                    }
                                    continue;
                                }
                            };

                            let ws_cookie_scope = build_session_cookie_affinity_scope(
                                snap.api_key_id,
                                turn_sticky_hash.as_deref(),
                            );
                            let ws_affinity = WsCheckoutAffinity {
                                expected_prev_resp_id: prev_rid.as_deref(),
                                downstream_conn_id: Some(lease_guard.conn_id.as_str()),
                            };

                            // If this turn continues a `previous_response_id`, check the idle pool
                            // for an exact-affinity socket FIRST so a fresh stateless `pending_predial`
                            // never hijacks a reconnect turn that can still resume its upstream state.
                            let mut exact_affinity_conn: Option<(
                                apicloud_openai::ws::CheckedOutWs,
                                Option<i64>,
                            )> = None;
                            if !ws_conn_limit_retried
                                && let Some(rid) = prev_rid.as_deref()
                            {
                                let primary_px = scheduled.proxy.as_deref();
                                let exact_key = UpstreamWsPool::make_key(
                                    acc.id,
                                    primary_px,
                                    compat_key.clone(),
                                );
                                if let Some(conn) = state
                                    .ws_pool
                                    .checkout_idle_exact_response_id(&exact_key, rid)
                                    .await
                                {
                                    exact_affinity_conn = Some((conn, primary_px.map(|p| p.id)));
                                } else if let Some(bp) = scheduled.backup_proxy.as_deref() {
                                    let bp_key = UpstreamWsPool::make_key(
                                        acc.id,
                                        Some(bp),
                                        compat_key.clone(),
                                    );
                                    if let Some(conn) = state
                                        .ws_pool
                                        .checkout_idle_exact_response_id(&bp_key, rid)
                                        .await
                                    {
                                        exact_affinity_conn = Some((conn, Some(bp.id)));
                                    }
                                }
                            }

                            let predial_conn = if exact_affinity_conn.is_some() {
                                // Zero-blocking drop: cancels in-flight predial or returns ready
                                // socket to `ws_pool` via background task without calling `.claim().await`.
                                let _ = pending_predial.take();
                                None
                            } else if ws_attempt == 0 && !ws_conn_limit_retried {
                                if let Some(pd) = pending_predial.take() {
                                    let match_key = PredialMatchKey::build(
                                        acc.id,
                                        scheduled.proxy.as_deref(),
                                        scheduled.backup_proxy.as_deref(),
                                        compat_key.clone(),
                                        turn_state_header,
                                    );
                                    pd.claim(match_key).await
                                } else {
                                    None
                                }
                            } else {
                                pending_predial = None;
                                None
                            };

                            let ws_dial_result = match exact_affinity_conn.or(predial_conn) {
                                Some(ready_pair) => Ok(ready_pair),
                                None => {
                                    checkout_or_dial_ws_with_proxy_failover(
                                        &state,
                                        acc.id,
                                        is_oauth,
                                        scheduled.proxy.as_deref(),
                                        scheduled.backup_proxy.as_deref(),
                                        &compat_key,
                                        &ws_url,
                                        &bearer,
                                        &extra_hdrs,
                                        ws_conn_limit_retried,
                                        Some(&ws_cookie_scope),
                                        ws_affinity,
                                    )
                                    .await
                                }
                            };

                            let (mut up_conn, mut used_ws_proxy_id) = match ws_dial_result {
                                Ok(pair) => pair,
                                Err((fail, failed_ws_px_id)) => {
                                    last_ws_acc_id = Some(acc.id);
                                    last_ws_px_id = failed_ws_px_id;
                                    last_ws_status = fail.status.map(|s| s as i32);
                                    // R2-061: Classify WS handshake HTTP failure via `classify_upstream_error`!
                                    let mut hs_retry_err_override: Option<AppError> = None;
                                    let mut hs_is_capacity_shed = false;
                                    if let Some(st_code) = fail.status {
                                        let act = classify_upstream_error(
                                            st_code,
                                            &fail.headers,
                                            &fail.body,
                                        );
                                        match act {
                                            UpstreamErrorAction::OAuthTokenInvalid {
                                                missing_scope,
                                                snippet,
                                            } => {
                                                if is_oauth
                                                    && !missing_scope
                                                    && ws_refreshed.insert(acc.id)
                                                {
                                                    match state
                                                        .refresh_and_persist_oauth_token(acc.id)
                                                        .await
                                                    {
                                                        OAuthRefreshOutcome::Refreshed(_) => {
                                                            ws_skip_backoff_once = true;
                                                            continue;
                                                        }
                                                        OAuthRefreshOutcome::PermanentlyRejected(
                                                            reason,
                                                        ) => {
                                                            let _ = set_account_error(
                                                                &state.db,
                                                                acc.id,
                                                                &format!(
                                                                    "WS OAuth refresh rejected: {reason}"
                                                                ),
                                                            )
                                                            .await;
                                                        }
                                                        OAuthRefreshOutcome::InProgressOrTransient(
                                                            reason,
                                                        ) => {
                                                            let _ = set_account_temp_unschedulable(
                                                                &state.db,
                                                                acc.id,
                                                                Utc::now() + Duration::seconds(30),
                                                                &format!("ws_oauth_transient: {reason}"),
                                                            )
                                                            .await;
                                                        }
                                                    }
                                                } else {
                                                    let _ = set_account_error(
                                                        &state.db,
                                                        acc.id,
                                                        &format!("WS 401: {snippet}"),
                                                    )
                                                    .await;
                                                }
                                            }
                                            UpstreamErrorAction::AccountDeactivated { snippet } => {
                                                let _ = set_account_error(
                                                    &state.db,
                                                    acc.id,
                                                    &format!("WS deactivated: {snippet}"),
                                                )
                                                .await;
                                            }
                                            UpstreamErrorAction::ForbiddenAccount {
                                                cooldown_secs,
                                                snippet,
                                            } => {
                                                let f403_cnt =
                                                    state.ewma.record_forbidden_403(acc.id);
                                                if f403_cnt >= 3 {
                                                    let _ = set_account_error(
                                                        &state.db,
                                                        acc.id,
                                                        &format!(
                                                            "Repeated WS 403 forbidden ({f403_cnt}x): {snippet}"
                                                        ),
                                                    )
                                                    .await;
                                                } else {
                                                    let _ = set_account_temp_unschedulable(
                                                        &state.db,
                                                        acc.id,
                                                        Utc::now()
                                                            + Duration::seconds(
                                                                cooldown_secs as i64,
                                                            ),
                                                        "ws_handshake_403",
                                                    )
                                                    .await;
                                                }
                                                state.ewma.record_error(acc.id);
                                            }
                                            UpstreamErrorAction::CloudflareHtml403 {
                                                cooldown_secs,
                                            }
                                            | UpstreamErrorAction::IpNotAuthorized {
                                                cooldown_secs,
                                                ..
                                            } => {
                                                if let Some(pid) = failed_ws_px_id {
                                                    state.ewma.record_proxy_waf_cooldown(
                                                        pid,
                                                        cooldown_secs.min(180),
                                                    );
                                                }
                                                let _ = set_account_temp_unschedulable(
                                                    &state.db,
                                                    acc.id,
                                                    Utc::now()
                                                        + Duration::seconds(cooldown_secs as i64),
                                                    "ws_handshake_403",
                                                )
                                                .await;
                                            }
                                            UpstreamErrorAction::UsageLimitOrQuota {
                                                retry_after_secs,
                                            } => {
                                                let ra = retry_after_secs
                                                    .unwrap_or(
                                                        settings
                                                            .cooldowns
                                                            .rate_limit_429_default_seconds,
                                                    )
                                                    .min(settings.cooldowns.retry_after_max_seconds);
                                                let _ = set_account_rate_limited(
                                                    &state.db,
                                                    acc.id,
                                                    Utc::now() + Duration::seconds(ra as i64),
                                                )
                                                .await;
                                            }
                                            UpstreamErrorAction::CapacityShed { .. } => {
                                                hs_is_capacity_shed = true;
                                                hs_retry_err_override = Some(
                                                    retry_app_err_for_upstream_action(
                                                        st_code, &act, &fail.body,
                                                    ),
                                                );
                                            }
                                            UpstreamErrorAction::ClientOrPolicyError => {
                                                // Do NOT penalize healthy account on 400/403 policy handshake error;
                                                // record as non-SLA client error in post-loop terminal handler.
                                                ws_dispatched_hops =
                                                    ws_dispatched_hops.saturating_add(1);
                                                ws_all_hops_capacity_shed = false;
                                                last_ws_err = Some(AppError::Api {
                                                    status: st_code,
                                                    code: "UPSTREAM_ERROR".into(),
                                                    error_type: "invalid_request_error".into(),
                                                    message: sanitize_upstream_error_message(
                                                        &fail.body, st_code,
                                                    ),
                                                    phase: ErrorPhase::Client,
                                                    category: classify_client_4xx_category(
                                                        st_code, &fail.body,
                                                    ),
                                                    retry_after: None,
                                                });
                                                break;
                                            }
                                            _ => {
                                                let _ = state.ewma.record_overload(acc.id);
                                                let cd = state
                                                    .ewma
                                                    .get(acc.id)
                                                    .overload_backoff_seconds(
                                                        settings
                                                            .cooldowns
                                                            .reachability_cooldown_seconds,
                                                        settings.cooldowns.retry_after_max_seconds,
                                                    );
                                                let _ = set_account_overload(
                                                    &state.db,
                                                    acc.id,
                                                    Utc::now() + Duration::seconds(cd as i64),
                                                )
                                                .await;
                                            }
                                        }
                                    } else {
                                        let _ = state.ewma.record_overload(acc.id);
                                        let cd = state.ewma.get(acc.id).overload_backoff_seconds(
                                            settings.cooldowns.reachability_cooldown_seconds,
                                            settings.cooldowns.retry_after_max_seconds,
                                        );
                                        let _ = set_account_overload(
                                            &state.db,
                                            acc.id,
                                            Utc::now() + Duration::seconds(cd as i64),
                                        )
                                        .await;
                                    }
                                    ws_dispatched_hops = ws_dispatched_hops.saturating_add(1);
                                    if !hs_is_capacity_shed {
                                        ws_all_hops_capacity_shed = false;
                                    }
                                    let log_err =
                                        hs_retry_err_override.as_ref().unwrap_or(&fail.error);
                                    record_gateway_retry_error(
                                        &state,
                                        &turn_req_id,
                                        &snap,
                                        Some(acc.id),
                                        failed_ws_px_id,
                                        Some(&model),
                                        "/v1/responses",
                                        log_err,
                                        fail.status.map(|s| s as i32),
                                        turn_started,
                                        &client_ip,
                                        &inbound_headers,
                                    );
                                    ws_excluded.insert(acc.id);
                                    if !hs_is_capacity_shed {
                                        state.trigger_scheduler_reload_and_broadcast();
                                    }
                                    last_ws_err = Some(hs_retry_err_override.unwrap_or(fail.error));
                                    continue;
                                }
                            };

                            record_ws_handshake_headers(
                                &state,
                                snap.api_key_id,
                                turn_sticky_hash.as_deref(),
                                &acc,
                                &snap.group,
                                client_kind,
                                &inbound_headers,
                                &settings.quota_auto_pause,
                                &up_conn.response_headers,
                            );

                            // R2-029 / R2-236: Apply model mapping, force_tier, responses_lite, and fingerprint
                            // to BOTH top-level and nested `response` object!
                            let upstream_ws_model = acc.map_model(&model);
                            let force_tier = if snap.group.force_openai_ultrafast {
                                Some("ultrafast")
                            } else if snap.group.force_openai_fast {
                                Some("priority")
                            } else {
                                None
                            };
                            let mut outbound_val = val.clone();
                            let ws_lite = inbound_headers
                                .contains_key("x-openai-internal-codex-responses-lite")
                                || inbound_headers.contains_key("x-responses-lite");
                            if let Some(obj) = outbound_val.as_object_mut() {
                                if obj.contains_key("model") {
                                    obj.insert(
                                        "model".into(),
                                        Value::String(upstream_ws_model.clone()),
                                    );
                                }
                                if let Some(ft) = force_tier {
                                    obj.insert("service_tier".into(), Value::String(ft.to_string()));
                                }
                                if is_oauth && ws_lite {
                                    obj.insert("parallel_tool_calls".into(), Value::Bool(false));
                                }
                                if let Some(resp_obj) =
                                    obj.get_mut("response").and_then(|v| v.as_object_mut())
                                {
                                    if resp_obj.contains_key("model") {
                                        resp_obj.insert(
                                            "model".into(),
                                            Value::String(upstream_ws_model.clone()),
                                        );
                                    }
                                    if let Some(ft) = force_tier {
                                        resp_obj.insert(
                                            "service_tier".into(),
                                            Value::String(ft.to_string()),
                                        );
                                    }
                                    if is_oauth && ws_lite {
                                        resp_obj.insert(
                                            "parallel_tool_calls".into(),
                                            Value::Bool(false),
                                        );
                                    }
                                }
                            }
                            if is_oauth
                                && let Some(fp) = fp_ids.as_ref()
                            {
                                if outbound_val.get("response").is_some_and(Value::is_object) {
                                    if let Some(r) = outbound_val.get_mut("response") {
                                        apply_fingerprint_body(r, fp);
                                    }
                                    let has_top_fp_fields =
                                        outbound_val.as_object().is_some_and(|o| {
                                            o.contains_key("client_metadata")
                                                || o.contains_key("prompt_cache_key")
                                        });
                                    if has_top_fp_fields {
                                        let mut tmp = serde_json::Map::new();
                                        if let Some(obj) = outbound_val.as_object() {
                                            if let Some(cm) = obj.get("client_metadata") {
                                                tmp.insert("client_metadata".into(), cm.clone());
                                            }
                                            if let Some(pck) = obj.get("prompt_cache_key") {
                                                tmp.insert("prompt_cache_key".into(), pck.clone());
                                            }
                                        }
                                        let mut tmp_val = Value::Object(tmp);
                                        apply_fingerprint_body(&mut tmp_val, fp);
                                        if let (Some(obj), Some(res_obj)) =
                                            (outbound_val.as_object_mut(), tmp_val.as_object())
                                        {
                                            for key in ["client_metadata", "prompt_cache_key"] {
                                                if obj.contains_key(key)
                                                    && let Some(v) = res_obj.get(key)
                                                {
                                                    obj.insert(key.into(), v.clone());
                                                }
                                            }
                                        }
                                    }
                                } else {
                                    apply_fingerprint_body(&mut outbound_val, fp);
                                }
                            }
                            let outbound_text = serde_json::to_string(&outbound_val)
                                .unwrap_or_else(|_| text.to_string());

                            if let Some(max_bytes) = up_conn.max_message_bytes
                                && outbound_text.len() > max_bytes
                            {
                                reject_ws_message_too_large(
                                    &state,
                                    up_conn,
                                    &mut guard_opt,
                                    &mut client_ws,
                                    &turn_req_id,
                                    &snap,
                                    acc.id,
                                    used_ws_proxy_id,
                                    &model,
                                    turn_started,
                                    &client_ip,
                                    &inbound_headers,
                                    max_bytes,
                                )
                                .await;
                                turn_completed_or_sent = true;
                                break;
                            }

                            // R2-038 / BE-02 (CR Minor-1): Track per-attempt dispatch timestamp for EWMA `first_frame_ms`.
                            let mut ws_attempt_started = Instant::now();
                            // If writing to a reused pooled connection fails, redial once fresh before excluding account!
                            let mut first_send_err: Option<String> = match tokio::time::timeout(
                                WS_WRITE_TIMEOUT,
                                up_conn.ws.send(WreqWsMsg::text(outbound_text.clone())),
                            )
                            .await
                            {
                                Ok(Ok(())) => None,
                                Ok(Err(e)) => Some(e.to_string()),
                                Err(_) => Some("write timeout".into()),
                            };
                            if first_send_err.is_some() && up_conn.reused {
                                ws_close_with_timeout(up_conn.ws);
                                match checkout_or_dial_ws_with_proxy_failover(
                                    &state,
                                    acc.id,
                                    is_oauth,
                                    scheduled.proxy.as_deref(),
                                    scheduled.backup_proxy.as_deref(),
                                    &compat_key,
                                    &ws_url,
                                    &bearer,
                                    &extra_hdrs,
                                    true,
                                    Some(&ws_cookie_scope),
                                    ws_affinity,
                                )
                                .await
                                {
                                    Ok((fresh_conn, fresh_px_id)) => {
                                        up_conn = fresh_conn;
                                        used_ws_proxy_id = fresh_px_id;
                                        record_ws_handshake_headers(
                                            &state,
                                            snap.api_key_id,
                                            turn_sticky_hash.as_deref(),
                                            &acc,
                                            &snap.group,
                                            client_kind,
                                            &inbound_headers,
                                            &settings.quota_auto_pause,
                                            &up_conn.response_headers,
                                        );
                                        if let Some(max_bytes) = up_conn.max_message_bytes
                                            && outbound_text.len() > max_bytes
                                        {
                                            reject_ws_message_too_large(
                                                &state,
                                                up_conn,
                                                &mut guard_opt,
                                                &mut client_ws,
                                                &turn_req_id,
                                                &snap,
                                                acc.id,
                                                used_ws_proxy_id,
                                                &model,
                                                turn_started,
                                                &client_ip,
                                                &inbound_headers,
                                                max_bytes,
                                            )
                                            .await;
                                            turn_completed_or_sent = true;
                                            break;
                                        }
                                        ws_attempt_started = Instant::now();
                                        first_send_err = match tokio::time::timeout(
                                            WS_WRITE_TIMEOUT,
                                            up_conn.ws.send(WreqWsMsg::text(outbound_text)),
                                        )
                                        .await
                                        {
                                            Ok(Ok(())) => None,
                                            Ok(Err(e)) => Some(e.to_string()),
                                            Err(_) => Some("write timeout".into()),
                                        };
                                    }
                                    Err((fail, failed_ws_px_id)) => {
                                        last_ws_acc_id = Some(acc.id);
                                        last_ws_px_id = failed_ws_px_id;
                                        last_ws_status = fail.status.map(|s| s as i32);
                                        let mut should_refresh = false;
                                        let mut client_policy_err: Option<AppError> = None;
                                        let mut redial_retry_err_override: Option<AppError> = None;
                                        let mut redial_is_capacity_shed = false;
                                        if let Some(st_code) = fail.status {
                                            let act = classify_upstream_error(
                                                st_code,
                                                &fail.headers,
                                                &fail.body,
                                            );
                                            match act {
                                                UpstreamErrorAction::OAuthTokenInvalid {
                                                    missing_scope,
                                                    ..
                                                } => {
                                                    if is_oauth
                                                        && !missing_scope
                                                        && ws_refreshed.insert(acc.id)
                                                    {
                                                        match state
                                                            .refresh_and_persist_oauth_token(acc.id)
                                                            .await
                                                        {
                                                            OAuthRefreshOutcome::Refreshed(_) => {
                                                                should_refresh = true;
                                                            }
                                                            OAuthRefreshOutcome::PermanentlyRejected(
                                                                _,
                                                            ) => {
                                                                let _ = set_account_error(
                                                                    &state.db,
                                                                    acc.id,
                                                                    "WS redial OAuth refresh rejected",
                                                                )
                                                                .await;
                                                            }
                                                            OAuthRefreshOutcome::InProgressOrTransient(
                                                                _,
                                                            ) => {
                                                                let _ = set_account_temp_unschedulable(
                                                                    &state.db,
                                                                    acc.id,
                                                                    Utc::now() + Duration::seconds(30),
                                                                    "ws_redial_oauth_transient",
                                                                )
                                                                .await;
                                                            }
                                                        }
                                                    } else {
                                                        let _ = set_account_error(
                                                            &state.db,
                                                            acc.id,
                                                            "WS redial 401 unauthorized",
                                                        )
                                                        .await;
                                                    }
                                                }
                                                UpstreamErrorAction::AccountDeactivated { .. } => {
                                                    let _ = set_account_error(
                                                        &state.db,
                                                        acc.id,
                                                        "WS redial account deactivated",
                                                    )
                                                    .await;
                                                }
                                                UpstreamErrorAction::ForbiddenAccount {
                                                    cooldown_secs,
                                                    snippet,
                                                } => {
                                                    let f403_cnt =
                                                        state.ewma.record_forbidden_403(acc.id);
                                                    if f403_cnt >= 3 {
                                                        let _ = set_account_error(
                                                            &state.db,
                                                            acc.id,
                                                            &format!(
                                                                "Repeated WS 403 forbidden ({f403_cnt}x): {snippet}"
                                                            ),
                                                        )
                                                        .await;
                                                    } else {
                                                        let _ = set_account_temp_unschedulable(
                                                            &state.db,
                                                            acc.id,
                                                            Utc::now()
                                                                + Duration::seconds(
                                                                    cooldown_secs as i64,
                                                                ),
                                                            "ws_redial_403",
                                                        )
                                                        .await;
                                                    }
                                                    state.ewma.record_error(acc.id);
                                                }
                                                UpstreamErrorAction::CloudflareHtml403 {
                                                    cooldown_secs,
                                                }
                                                | UpstreamErrorAction::IpNotAuthorized {
                                                    cooldown_secs,
                                                    ..
                                                } => {
                                                    if let Some(pid) = failed_ws_px_id {
                                                        state.ewma.record_proxy_waf_cooldown(
                                                            pid,
                                                            cooldown_secs.min(180),
                                                        );
                                                    }
                                                    let _ = set_account_temp_unschedulable(
                                                        &state.db,
                                                        acc.id,
                                                        Utc::now()
                                                            + Duration::seconds(
                                                                cooldown_secs as i64,
                                                            ),
                                                        "ws_redial_403",
                                                    )
                                                    .await;
                                                }
                                                UpstreamErrorAction::UsageLimitOrQuota {
                                                    retry_after_secs,
                                                } => {
                                                    let ra = retry_after_secs
                                                        .unwrap_or(
                                                            settings
                                                                .cooldowns
                                                                .rate_limit_429_default_seconds,
                                                        )
                                                        .min(
                                                            settings
                                                                .cooldowns
                                                                .retry_after_max_seconds,
                                                        );
                                                    let _ = set_account_rate_limited(
                                                        &state.db,
                                                        acc.id,
                                                        Utc::now() + Duration::seconds(ra as i64),
                                                    )
                                                    .await;
                                                }
                                                UpstreamErrorAction::CapacityShed { .. } => {
                                                    redial_is_capacity_shed = true;
                                                    redial_retry_err_override = Some(
                                                        retry_app_err_for_upstream_action(
                                                            st_code, &act, &fail.body,
                                                        ),
                                                    );
                                                }
                                                UpstreamErrorAction::ClientOrPolicyError => {
                                                    client_policy_err = Some(AppError::Api {
                                                        status: st_code,
                                                        code: "UPSTREAM_ERROR".into(),
                                                        error_type: "invalid_request_error".into(),
                                                        message: sanitize_upstream_error_message(
                                                            &fail.body, st_code,
                                                        ),
                                                        phase: ErrorPhase::Client,
                                                        category: classify_client_4xx_category(
                                                            st_code, &fail.body,
                                                        ),
                                                        retry_after: None,
                                                    });
                                                }
                                                _ => {
                                                    let _ = state.ewma.record_overload(acc.id);
                                                    let cd = state
                                                        .ewma
                                                        .get(acc.id)
                                                        .overload_backoff_seconds(
                                                            settings
                                                                .cooldowns
                                                                .reachability_cooldown_seconds,
                                                            settings
                                                                .cooldowns
                                                                .retry_after_max_seconds,
                                                        );
                                                    let _ = set_account_overload(
                                                        &state.db,
                                                        acc.id,
                                                        Utc::now() + Duration::seconds(cd as i64),
                                                    )
                                                    .await;
                                                }
                                            }
                                        } else {
                                            let _ = state.ewma.record_overload(acc.id);
                                            let cd = state
                                                .ewma
                                                .get(acc.id)
                                                .overload_backoff_seconds(
                                                    settings
                                                        .cooldowns
                                                        .reachability_cooldown_seconds,
                                                    settings.cooldowns.retry_after_max_seconds,
                                                );
                                            let _ = set_account_overload(
                                                &state.db,
                                                acc.id,
                                                Utc::now() + Duration::seconds(cd as i64),
                                            )
                                            .await;
                                        }
                                        if should_refresh {
                                            ws_skip_backoff_once = true;
                                            continue;
                                        }
                                        ws_dispatched_hops = ws_dispatched_hops.saturating_add(1);
                                        if !redial_is_capacity_shed {
                                            ws_all_hops_capacity_shed = false;
                                        }
                                        if let Some(cp_err) = client_policy_err {
                                            ws_all_hops_capacity_shed = false;
                                            last_ws_err = Some(cp_err);
                                            break;
                                        }
                                        let log_err = redial_retry_err_override
                                            .as_ref()
                                            .unwrap_or(&fail.error);
                                        record_gateway_retry_error(
                                            &state,
                                            &turn_req_id,
                                            &snap,
                                            Some(acc.id),
                                            failed_ws_px_id,
                                            Some(&model),
                                            "/v1/responses",
                                            log_err,
                                            fail.status.map(|s| s as i32),
                                            turn_started,
                                            &client_ip,
                                            &inbound_headers,
                                        );
                                        last_ws_err =
                                            Some(redial_retry_err_override.unwrap_or(fail.error));
                                        ws_excluded.insert(acc.id);
                                        if !redial_is_capacity_shed {
                                            state.trigger_scheduler_reload_and_broadcast();
                                        }
                                        continue;
                                    }
                                }
                            }
                            if let Some(send_reason) = first_send_err {
                                ws_dispatched_hops = ws_dispatched_hops.saturating_add(1);
                                ws_all_hops_capacity_shed = false;
                                ws_close_with_timeout(up_conn.ws);
                                let cd_secs = settings.cooldowns.reachability_cooldown_seconds;
                                let sanitized_reason = if send_reason == "write timeout" {
                                    "ws_send: write_timeout"
                                } else {
                                    "ws_send: transport_error"
                                };
                                let _ = set_account_temp_unschedulable(
                                    &state.db,
                                    acc.id,
                                    Utc::now() + Duration::seconds(cd_secs as i64),
                                    sanitized_reason,
                                )
                                .await;
                                state.ewma.record_error(acc.id);
                                state
                                    .ewma
                                    .record_model_transient_failure(acc.id, &upstream_ws_model);
                                let send_err = AppError::service_unavailable(
                                    ErrorPhase::Upstream,
                                    "UPSTREAM_WS_SEND_ERROR",
                                    "Upstream WebSocket send failed",
                                    Some(cd_secs),
                                );
                                record_gateway_retry_error(
                                    &state,
                                    &turn_req_id,
                                    &snap,
                                    Some(acc.id),
                                    used_ws_proxy_id,
                                    Some(&model),
                                    "/v1/responses",
                                    &send_err,
                                    None,
                                    turn_started,
                                    &client_ip,
                                    &inbound_headers,
                                );
                                last_ws_acc_id = Some(acc.id);
                                last_ws_px_id = used_ws_proxy_id;
                                last_ws_status = None;
                                last_ws_err = Some(send_err);
                                ws_excluded.insert(acc.id);
                                state.trigger_scheduler_reload_and_broadcast();
                                continue;
                            }

                            // Release inbound frame budget once dispatched upstream.
                            drop(frame_budget_permit.take());

                            let mut turn_usage = TokenUsage::default();
                            let mut turn_resp_id: Option<String> = None;
                            let mut turn_upstream_model: Option<String> = None;
                            let mut turn_upstream_tier: Option<String> = None;
                            let mut turn_healthy = true;
                            let mut turn_failed = false;
                            let mut turn_error_msg: Option<String> = None;
                            let mut turn_error_code: Option<String> = None;
                            let mut turn_error_type: Option<String> = None;
                            let mut ws_post_commit_first_output_timeout = false;
                            let mut ws_post_commit_idle_timeout = false;
                            let mut forwarded_terminal_frame = false;
                            let mut first_ms: Option<i32> = None;
                            let mut attempt_first_ms: Option<f64> = None;
                            let mut first_frame_ms: Option<f64> = None;
                            let mut staged_frames: Vec<String> = Vec::new();
                            let mut staged_bytes: usize = 0;
                            let mut ws_staged_event_count: u32 = 0;
                            let mut ws_saw_progress_lifecycle = false;
                            let mut ws_progress_commit_deadline: Option<Instant> = None;
                            let mut committed_to_client = false;
                            let mut saw_semantic_output = false;
                            let mut ws_need_capacity_shed_failover = false;
                            let mut ws_need_timeout_failover = false;
                            let mut ws_need_eof_or_read_failover = false;
                            let mut ws_need_conn_limit_retry = false;
                            let mut ws_need_conn_limit_failover = false;
                            let mut is_prev_resp_not_found_terminal = false;
                            let mut ws_need_overload_failover = false;
                            let mut ws_need_ratelimit_failover = false;
                            let mut ws_need_strip_retry = false;
                            let mut ws_pending_invalid_enc_frame: Option<String> = None;
                            let mut ws_saw_safety_buffering = false;
                            let mut ws_client_disconnected_abort = false;
                            let mut turn_terminal_non_error = false;
                            let mut ws_retry_after: Option<u64> = None;
                            let mut ws_streamed_bytes = 0usize;
                            let mut turn_completed = false;
                            let mut client_closed_during_turn = false;
                            let mut client_drain_deadline: Option<Instant> = None;

                            // R2-061 / CODE P1-1: Respect runtime `high_reasoning_first_output_timeout_seconds`
                            // directly without hardcoded `.max(300)` bypass, and cap retry hops by remaining budget.
                            let high_reasoning =
                                is_high_reasoning_effort(turn_reasoning_effort.as_deref())
                                    || upstream_ws_model.contains("o3")
                                    || upstream_ws_model.contains("o4")
                                    || upstream_ws_model.contains("pro");
                            let base_ws_first_timeout = std::time::Duration::from_secs(
                                if high_reasoning {
                                    settings
                                        .codex_client
                                        .high_reasoning_first_output_timeout_seconds
                                        .max(10)
                                } else {
                                    settings.codex_client.first_output_timeout_seconds.max(5)
                                },
                            );
                            let ws_first_timeout = if ws_attempt > 0 {
                                let rem =
                                    ws_failover_wall_budget.saturating_sub(turn_started.elapsed());
                                base_ws_first_timeout.min(rem.max(std::time::Duration::from_secs(1)))
                            } else {
                                base_ws_first_timeout
                            };
                            let mut ws_first_deadline = Instant::now() + ws_first_timeout;
                            let mut ws_last_activity = Instant::now();
                            let ws_idle_timeout = effective_post_output_idle_timeout(
                                if high_reasoning {
                                    base_ws_first_timeout.max(std::time::Duration::from_secs(300))
                                } else {
                                    std::time::Duration::from_secs(300)
                                },
                            );
                            let mut slot_refresh_ticker =
                                tokio::time::interval(std::time::Duration::from_secs(300));
                            slot_refresh_ticker.tick().await;
                            let mut ws_keepalive_ticker =
                                tokio::time::interval(std::time::Duration::from_secs(15));
                            ws_keepalive_ticker.tick().await;
                            let mut turn_ws_rate_limits_patch: Option<serde_json::Map<String, Value>> =
                                None;

                            loop {
                                let read_budget = if let Some(dl) = client_drain_deadline {
                                    dl.saturating_duration_since(Instant::now())
                                } else if !saw_semantic_output && !turn_completed {
                                    ws_first_deadline.saturating_duration_since(Instant::now())
                                } else {
                                    (ws_last_activity + ws_idle_timeout)
                                        .saturating_duration_since(Instant::now())
                                };
                                if read_budget.is_zero() {
                                    turn_healthy = false;
                                    if client_closed_during_turn {
                                        if !turn_completed && !turn_failed {
                                            ws_client_disconnected_abort = true;
                                        }
                                        break;
                                    }
                                    if !committed_to_client {
                                        ws_need_timeout_failover = true;
                                    } else if !saw_semantic_output && !turn_completed {
                                        turn_failed = true;
                                        ws_post_commit_first_output_timeout = true;
                                        turn_error_msg =
                                            Some("Upstream WS first-output timeout after commit".into());
                                    } else {
                                        turn_failed = true;
                                        ws_post_commit_idle_timeout = true;
                                        turn_error_msg =
                                            Some("Upstream WS idle timeout after semantic output".into());
                                    }
                                    break;
                                }
                                tokio::select! {
                                    _ = state.shutdown_token.cancelled() => {
                                        turn_healthy = false;
                                        let _ = send_client_ws_bounded(&mut client_ws, AxumWsMsg::Close(None)).await;
                                        client_disconnected = true;
                                        break;
                                    }
                                    // R2-030: Keep WS ingress lease alive even during multi-minute active turns!
                                    _ = lease_ticker.tick() => {
                                        if !matches!(
                                            refresh_ws_ingress_lease(
                                                &state.redis,
                                                snap.user_id,
                                                snap.api_key_id,
                                                &lease_guard.conn_id,
                                                Utc::now().timestamp(),
                                                60,
                                            )
                                            .await,
                                            Ok(true)
                                        ) {
                                            turn_healthy = false;
                                            client_disconnected = true;
                                            let _ = send_client_ws_bounded(&mut client_ws, AxumWsMsg::Close(None)).await;
                                            break;
                                        }
                                    }
                                    // R2-028: Refresh concurrency slot TTL during long WS turns (>900s)
                                    _ = slot_refresh_ticker.tick() => {
                                        guard_opt
                                            .as_ref()
                                            .expect("ws admission guard present")
                                            .refresh_slots()
                                            .await;
                                    }
                                    _ = ws_keepalive_ticker.tick(), if !client_closed_during_turn => {
                                        if !send_client_ws_bounded(
                                            &mut client_ws,
                                            AxumWsMsg::Ping(Bytes::from_static(b"keepalive")),
                                        ).await {
                                            turn_healthy = false;
                                            client_closed_during_turn = true;
                                            client_disconnected = true;
                                            client_drain_deadline = Some(Instant::now() + CLIENT_DISCONNECT_DRAIN_TIMEOUT);
                                        }
                                    }
                                    _ = async {
                                        if let Some(dl) = ws_progress_commit_deadline {
                                            tokio::time::sleep_until(tokio::time::Instant::from_std(dl)).await;
                                        }
                                    }, if !committed_to_client && !client_closed_during_turn && ws_progress_commit_deadline.is_some() => {
                                        committed_to_client = true;
                                        ws_progress_commit_deadline = None;
                                        for sf in staged_frames.drain(..) {
                                            if !send_client_ws_bounded(&mut client_ws, AxumWsMsg::Text(sf.into())).await {
                                                client_closed_during_turn = true;
                                                client_disconnected = true;
                                                client_drain_deadline = Some(Instant::now() + CLIENT_DISCONNECT_DRAIN_TIMEOUT);
                                                break;
                                            }
                                        }
                                    }
                                    _ = tokio::time::sleep(read_budget) => {
                                        turn_healthy = false;
                                        if client_closed_during_turn {
                                            if !turn_completed && !turn_failed {
                                                ws_client_disconnected_abort = true;
                                            }
                                        } else if !committed_to_client {
                                            ws_need_timeout_failover = true;
                                        } else if !saw_semantic_output && !turn_completed {
                                            turn_failed = true;
                                            ws_post_commit_first_output_timeout = true;
                                            turn_error_msg = Some(
                                                "Upstream WS first-output timeout after commit"
                                                    .into(),
                                            );
                                        } else {
                                            turn_failed = true;
                                            ws_post_commit_idle_timeout = true;
                                            turn_error_msg = Some(
                                                "Upstream WS idle timeout after semantic output"
                                                    .into(),
                                            );
                                        }
                                        break;
                                    }
                                    client_ctrl = client_ws.recv(), if !client_closed_during_turn => {
                                        match client_ctrl {
                                            Some(Ok(AxumWsMsg::Text(ctrl_txt))) => {
                                                let ctrl_str = ctrl_txt.to_string();
                                                if let Ok(cv) = serde_json::from_str::<Value>(&ctrl_str) {
                                                    match cv.get("type").and_then(|v| v.as_str()) {
                                                        Some("response.cancel" | "response.interrupt") => {
                                                            let _ = tokio::time::timeout(
                                                                WS_WRITE_TIMEOUT,
                                                                up_conn.ws.send(WreqWsMsg::text(ctrl_str)),
                                                            )
                                                            .await;
                                                        }
                                                        Some("response.create") => {
                                                            // R2-132: Explicitly report unsupported pipelined response.create mid-turn
                                                            if !send_client_ws_bounded(
                                                                &mut client_ws,
                                                                AxumWsMsg::Text(json!({"type":"error","error":{"code":"CONCURRENT_TURN_NOT_SUPPORTED","message":"Wait for current response turn to finish before sending another response.create"}}).to_string().into()),
                                                            ).await {
                                                                client_closed_during_turn = true;
                                                                client_disconnected = true;
                                                                client_drain_deadline = Some(Instant::now() + CLIENT_DISCONNECT_DRAIN_TIMEOUT);
                                                            }
                                                        }
                                                        _ => {}
                                                    }
                                                }
                                            }
                                            Some(Ok(AxumWsMsg::Ping(p))) => {
                                                if !send_client_ws_bounded(&mut client_ws, AxumWsMsg::Pong(p)).await {
                                                    client_closed_during_turn = true;
                                                    client_disconnected = true;
                                                    client_drain_deadline = Some(Instant::now() + CLIENT_DISCONNECT_DRAIN_TIMEOUT);
                                                }
                                            }
                                            Some(Ok(AxumWsMsg::Close(_))) | None => {
                                                // Drain upstream briefly (up to 3s) on client close to capture terminal usage.
                                                turn_healthy = false;
                                                client_closed_during_turn = true;
                                                client_disconnected = true;
                                                client_drain_deadline = Some(Instant::now() + CLIENT_DISCONNECT_DRAIN_TIMEOUT);
                                            }
                                            _ => {}
                                        }
                                    }
                                    up_opt = up_conn.ws.next() => {
                                        let Some(up_frame) = up_opt else {
                                            // R2-038 / CODE P1-1: Upstream silent EOF pre-output uses 30s temp_unschedulable
                                            // short cooldown rather than 180s overload_until.
                                            turn_healthy = false;
                                            if !turn_completed && !turn_failed {
                                                if client_closed_during_turn {
                                                    ws_client_disconnected_abort = true;
                                                } else if !committed_to_client {
                                                    ws_need_eof_or_read_failover = true;
                                                } else {
                                                    turn_failed = true;
                                                    turn_error_msg = Some("Upstream WebSocket closed prematurely".into());
                                                }
                                            }
                                            break;
                                        };
                                        match up_frame {
                                            Ok(WreqWsMsg::Text(t)) => {
                                                ws_last_activity = Instant::now();
                                                let mut t_str = t.to_string();
                                                let mut is_capacity_shed_err = false;
                                                let mut is_conn_limit_err = false;
                                                let mut is_prev_resp_not_found = false;
                                                let mut is_overload_err = false;
                                                let mut is_ratelimit_err = false;
                                                let mut is_invalid_enc = false;
                                                let mut is_terminal = false;
                                                let mut is_semantic_frame = false;
                                                let mut is_metadata_event = false;

                                                if let Ok(mut ev) = serde_json::from_str::<Value>(&t_str) {
                                                    let ev_t = ev
                                                        .get("type")
                                                        .and_then(|x| x.as_str())
                                                        .unwrap_or("")
                                                        .to_string();
                                                    match ev_t.as_str() {
                                                        "response.metadata"
                                                        | "codex.response.metadata" => {
                                                            is_metadata_event = true;
                                                            if process_and_rewrite_ws_metadata_headers(
                                                                &state,
                                                                &snap,
                                                                acc.id,
                                                                client_kind,
                                                                &inbound_headers,
                                                                turn_sticky_hash.as_deref(),
                                                                &mut ev,
                                                            ) && let Ok(rewritten) =
                                                                serde_json::to_string(&ev)
                                                            {
                                                                t_str = rewritten;
                                                            }
                                                            if is_safety_buffering_metadata_event(&ev)
                                                                && !ws_saw_safety_buffering
                                                            {
                                                                ws_saw_safety_buffering = true;
                                                                let ext = ws_attempt_started
                                                                    + base_ws_first_timeout.max(
                                                                        std::time::Duration::from_secs(120),
                                                                    );
                                                                if ext > ws_first_deadline {
                                                                    ws_first_deadline = ext;
                                                                }
                                                                debug!(
                                                                    req_id = %turn_req_id,
                                                                    account_id = acc.id,
                                                                    "Observed safety_buffering metadata event on WS turn; extending first-output deadline"
                                                                );
                                                            }
                                                        }
                                                        "codex.rate_limits" => {
                                                            is_metadata_event = true;
                                                            merge_ws_rate_limits_patch(
                                                                &mut turn_ws_rate_limits_patch,
                                                                &ev,
                                                                Utc::now(),
                                                            );
                                                        }
                                                        "responsesapi.websocket_timing" => {
                                                            is_metadata_event = true;
                                                        }
                                                        "response.created" => {
                                                            turn_resp_id = ev
                                                                .pointer("/response/id")
                                                                .and_then(|x| x.as_str())
                                                                .map(ToString::to_string);
                                                            turn_upstream_model = ev
                                                                .pointer("/response/model")
                                                                .and_then(|x| x.as_str())
                                                                .map(ToString::to_string);
                                                            turn_upstream_tier = ev
                                                                .pointer("/response/service_tier")
                                                                .and_then(|x| x.as_str())
                                                                .map(ToString::to_string);
                                                        }
                                                        "response.completed"
                                                        | "response.done"
                                                        | "response.incomplete"
                                                        | "response.cancelled"
                                                        | "response.canceled" => {
                                                            let ev_resp_id = ev
                                                                .pointer("/response/id")
                                                                .and_then(|x| x.as_str());
                                                            if matches!(
                                                                ev_t.as_str(),
                                                                "response.completed"
                                                                    | "response.done"
                                                                    | "response.incomplete"
                                                                    | "response.cancelled"
                                                                    | "response.canceled"
                                                            ) && turn_resp_id.is_none()
                                                                && last_completed_response_id
                                                                    .is_some()
                                                                && ev_resp_id
                                                                    == last_completed_response_id
                                                                        .as_deref()
                                                            {
                                                                debug!(
                                                                    req_id = %turn_req_id,
                                                                    account_id = acc.id,
                                                                    ev_type = %ev_t,
                                                                    response_id = ?ev_resp_id,
                                                                    "Ignoring stale residual terminal WS frame from previous turn"
                                                                );
                                                                continue;
                                                            }
                                                            is_semantic_frame = true;
                                                            is_terminal = true;
                                                            turn_terminal_non_error = true;
                                                            if matches!(ev_t.as_str(), "response.completed" | "response.done") {
                                                                turn_completed = true;
                                                            }
                                                            if turn_resp_id.is_none() {
                                                                turn_resp_id = ev_resp_id
                                                                    .map(ToString::to_string);
                                                            }
                                                            if let Some(m) = ev.pointer("/response/model").and_then(|x| x.as_str()) {
                                                                turn_upstream_model = Some(m.to_string());
                                                            }
                                                            if let Some(st) = ev.pointer("/response/service_tier").and_then(|x| x.as_str()) {
                                                                turn_upstream_tier = Some(st.to_string());
                                                            }
                                                            extract_usage_from_value(
                                                                ev.pointer("/response/usage"),
                                                                &mut turn_usage,
                                                            );
                                                        }
                                                        "response.failed" | "error" => {
                                                            let ev_resp_id = ev
                                                                .pointer("/response/id")
                                                                .and_then(|x| x.as_str());
                                                            if ev_t == "response.failed"
                                                                && turn_resp_id.is_none()
                                                                && last_completed_response_id
                                                                    .is_some()
                                                                && ev_resp_id
                                                                    == last_completed_response_id
                                                                        .as_deref()
                                                            {
                                                                debug!(
                                                                    req_id = %turn_req_id,
                                                                    account_id = acc.id,
                                                                    response_id = ?ev_resp_id,
                                                                    "Ignoring stale residual response.failed WS frame from previous turn"
                                                                );
                                                                continue;
                                                            }
                                                            if turn_resp_id.is_none() {
                                                                turn_resp_id = ev_resp_id
                                                                    .map(ToString::to_string);
                                                            }
                                                            is_terminal = true;
                                                            turn_failed = true;
                                                            if let Some(u) = ev.pointer("/response/usage").or_else(|| ev.get("usage")) {
                                                                extract_usage_from_value(Some(u), &mut turn_usage);
                                                            }
                                                            let (code, err_type, msg_raw) =
                                                                extract_ws_error_fields(&ev);
                                                            if !code.is_empty() {
                                                                turn_error_code = Some(code.clone());
                                                            }
                                                            if !err_type.is_empty() {
                                                                turn_error_type = Some(err_type.clone());
                                                            }
                                                            turn_error_msg = Some(msg_raw.clone());
                                                            let msg = msg_raw.to_ascii_lowercase();
                                                            ws_retry_after = extract_retry_after_from_json(&ev);
                                                            if code == "websocket_connection_limit_reached" {
                                                                is_conn_limit_err = true;
                                                            } else if code == "previous_response_not_found" {
                                                                is_prev_resp_not_found = true;
                                                            } else if is_invalid_encrypted_or_account_bound_error(
                                                                &code,
                                                                &err_type,
                                                                &msg_raw,
                                                                true,
                                                            ) || msg.contains(
                                                                "invalid_encrypted_content",
                                                            ) {
                                                                is_invalid_enc = true;
                                                            } else if matches!(
                                                                code.as_str(),
                                                                "server_is_overloaded"
                                                                    | "model_at_capacity"
                                                                    | "slow_down"
                                                                    | "policy_capacity_unavailable"
                                                            ) || err_type == "overloaded_error"
                                                            {
                                                                is_capacity_shed_err = true;
                                                            } else if matches!(
                                                                code.as_str(),
                                                                "usage_limit_reached"
                                                                    | "insufficient_quota"
                                                                    | "rate_limit_exceeded"
                                                            ) || matches!(
                                                                err_type.as_str(),
                                                                "rate_limit_error"
                                                                    | "insufficient_quota"
                                                                    | "usage_limit_reached"
                                                            ) || msg.contains("usage_limit_reached")
                                                                || msg.contains("insufficient_quota")
                                                            {
                                                                is_ratelimit_err = true;
                                                            } else if msg.contains("server_is_overloaded")
                                                                || msg.contains("model_at_capacity")
                                                            {
                                                                is_capacity_shed_err = true;
                                                            } else if msg.contains("overloaded")
                                                                || msg.contains("at capacity")
                                                            {
                                                                is_overload_err = true;
                                                            }
                                                        }
                                                        t if is_semantic_delta_event_type(t) => {
                                                            is_semantic_frame = true;
                                                            let delta_len = ev
                                                                .get("delta")
                                                                .and_then(|d| d.as_str())
                                                                .map(|s| s.len())
                                                                .unwrap_or_else(|| t_str.len().saturating_sub(80))
                                                                .min(16 * 1024);
                                                            ws_streamed_bytes =
                                                                ws_streamed_bytes.saturating_add(delta_len);
                                                        }
                                                        "response.in_progress"
                                                        | "response.output_item.added" => {
                                                            ws_saw_progress_lifecycle = true;
                                                        }
                                                        "response.output_item.done" => {
                                                            is_semantic_frame = true;
                                                        }
                                                        t if t.contains("content_part.added")
                                                            || is_active_progress_event_type(t) =>
                                                        {
                                                            is_semantic_frame = true;
                                                        }
                                                        _ => {}
                                                    }
                                                }

                                                if !is_metadata_event {
                                                    ws_staged_event_count =
                                                        ws_staged_event_count.saturating_add(1);
                                                }
                                                if !is_metadata_event && first_frame_ms.is_none() {
                                                    first_frame_ms = Some(
                                                        ws_attempt_started.elapsed().as_millis()
                                                            as f64,
                                                    );
                                                }
                                                if !committed_to_client && (is_conn_limit_err || is_prev_resp_not_found) && !ws_conn_limit_retried {
                                                    turn_healthy = false;
                                                    ws_need_conn_limit_retry = true;
                                                    break;
                                                }
                                                if !committed_to_client && is_conn_limit_err && ws_conn_limit_retried {
                                                    turn_healthy = false;
                                                    ws_need_conn_limit_failover = true;
                                                    break;
                                                }
                                                if is_prev_resp_not_found {
                                                    is_prev_resp_not_found_terminal = true;
                                                }
                                                if !committed_to_client && is_invalid_enc && !ws_stripped_encrypted {
                                                    turn_healthy = false;
                                                    ws_need_strip_retry = true;
                                                    ws_pending_invalid_enc_frame = Some(t_str);
                                                    break;
                                                }
                                                if !committed_to_client
                                                    && (is_capacity_shed_err
                                                        || is_overload_err
                                                        || is_ratelimit_err)
                                                {
                                                    turn_healthy = false;
                                                    ws_need_capacity_shed_failover = is_capacity_shed_err;
                                                    ws_need_overload_failover = is_overload_err;
                                                    ws_need_ratelimit_failover = is_ratelimit_err;
                                                    break;
                                                }

                                                // Hot-path zero second-DOM-parse: only rewrite frames classified as CapacityShed.
                                                let outbound_t = if is_capacity_shed_err {
                                                    rewrite_capacity_shed_ws_frame(&t_str)
                                                        .unwrap_or(t_str)
                                                } else {
                                                    t_str
                                                };

                                                if is_semantic_frame || turn_completed {
                                                    saw_semantic_output = true;
                                                }
                                                if !client_closed_during_turn {
                                                    if !committed_to_client {
                                                        staged_bytes = staged_bytes.saturating_add(outbound_t.len());
                                                        staged_frames.push(outbound_t);
                                                        // R2-040 / R2-132: Flush staged frames if semantic/terminal OR > 4 MiB cap
                                                        if is_semantic_frame
                                                            || is_terminal
                                                            || staged_bytes >= MAX_FIRST_OUTPUT_STAGE_BYTES
                                                        {
                                                            committed_to_client = true;
                                                            ws_progress_commit_deadline = None;
                                                            if is_semantic_frame || turn_completed {
                                                                first_ms = Some(turn_started.elapsed().as_millis() as i32);
                                                                attempt_first_ms = Some(ws_attempt_started.elapsed().as_millis() as f64);
                                                            }
                                                            let mut sent_all_staged = true;
                                                            for sf in staged_frames.drain(..) {
                                                                if !send_client_ws_bounded(&mut client_ws, AxumWsMsg::Text(sf.into())).await {
                                                                    client_closed_during_turn = true;
                                                                    client_disconnected = true;
                                                                    client_drain_deadline = Some(Instant::now() + CLIENT_DISCONNECT_DRAIN_TIMEOUT);
                                                                    sent_all_staged = false;
                                                                    break;
                                                                }
                                                            }
                                                            if is_terminal && sent_all_staged {
                                                                forwarded_terminal_frame = true;
                                                            }
                                                        } else if ws_saw_progress_lifecycle
                                                            && ws_staged_event_count >= 2
                                                            && ws_progress_commit_deadline.is_none()
                                                        {
                                                            ws_progress_commit_deadline = Some(
                                                                (Instant::now() + SSE_PROGRESS_COMMIT_GRACE)
                                                                    .min(ws_first_deadline),
                                                            );
                                                        }
                                                    } else {
                                                        // BE-02: Record first_ms if staging exited at 4 MiB cap before semantic frame.
                                                        if (first_ms.is_none() || attempt_first_ms.is_none())
                                                            && (is_semantic_frame || turn_completed)
                                                        {
                                                            if first_ms.is_none() {
                                                                first_ms = Some(turn_started.elapsed().as_millis() as i32);
                                                            }
                                                            if attempt_first_ms.is_none() {
                                                                attempt_first_ms = Some(ws_attempt_started.elapsed().as_millis() as f64);
                                                            }
                                                        }
                                                        if !send_client_ws_bounded(&mut client_ws, AxumWsMsg::Text(outbound_t.into())).await {
                                                            client_closed_during_turn = true;
                                                            client_disconnected = true;
                                                            client_drain_deadline = Some(Instant::now() + CLIENT_DISCONNECT_DRAIN_TIMEOUT);
                                                        } else if is_terminal {
                                                            forwarded_terminal_frame = true;
                                                        }
                                                    }
                                                } else if (first_ms.is_none() || attempt_first_ms.is_none())
                                                    && (is_semantic_frame || turn_completed)
                                                {
                                                    if first_ms.is_none() {
                                                        first_ms = Some(turn_started.elapsed().as_millis() as i32);
                                                    }
                                                    if attempt_first_ms.is_none() {
                                                        attempt_first_ms = Some(ws_attempt_started.elapsed().as_millis() as f64);
                                                    }
                                                }

                                                if is_terminal {
                                                    if is_capacity_shed_err
                                                        || is_overload_err
                                                        || is_ratelimit_err
                                                    {
                                                        turn_healthy = false;
                                                        ws_need_capacity_shed_failover =
                                                            is_capacity_shed_err;
                                                        ws_need_overload_failover = is_overload_err;
                                                        ws_need_ratelimit_failover = is_ratelimit_err;
                                                    }
                                                    break;
                                                }
                                            }
                                            Ok(WreqWsMsg::Ping(p)) => {
                                                ws_last_activity = Instant::now();
                                                if tokio::time::timeout(
                                                    WS_WRITE_TIMEOUT,
                                                    up_conn.ws.send(WreqWsMsg::Pong(p)),
                                                )
                                                .await
                                                .is_err()
                                                {
                                                    turn_healthy = false;
                                                    turn_failed = true;
                                                    break;
                                                }
                                            }
                                            Ok(WreqWsMsg::Pong(_)) => {
                                                ws_last_activity = Instant::now();
                                            }
                                            Ok(WreqWsMsg::Binary(_)) => {
                                                // Ignore unexpected binary frames without corrupting text stream (R2-132)
                                            }
                                            _ => {
                                                turn_healthy = false;
                                                if !turn_completed && !turn_failed {
                                                    if client_closed_during_turn {
                                                        ws_client_disconnected_abort = true;
                                                    } else if !committed_to_client {
                                                        ws_need_eof_or_read_failover = true;
                                                    } else {
                                                        turn_failed = true;
                                                        turn_error_msg = Some("Upstream WebSocket error or close".into());
                                                    }
                                                }
                                                break;
                                            }
                                        }
                                    }
                                }
                            }

                            if let Some(merged_patch) = turn_ws_rate_limits_patch.take()
                                && !merged_patch.is_empty()
                            {
                                persist_codex_quota_patch_async_if_allowed(
                                    &state,
                                    &acc,
                                    &settings.quota_auto_pause,
                                    Value::Object(merged_patch),
                                );
                            }

                            // R2-034: Fallback both output AND input token billing if WS terminated before terminal usage!
                            if !turn_terminal_non_error {
                                if turn_usage.output_tokens == 0 && ws_streamed_bytes > 0 {
                                    turn_usage.output_tokens =
                                        ((ws_streamed_bytes as f64) / 4.0).ceil() as i64;
                                }
                                if turn_usage.input_tokens == 0
                                    && turn_usage.cache_read_tokens == 0
                                    && (committed_to_client || client_closed_during_turn)
                                    && est_input_tokens > 0
                                {
                                    turn_usage.input_tokens = est_input_tokens;
                                }
                            }

                            // Transparent single retry on websocket_connection_limit_reached / previous_response_not_found
                            // with ZERO account penalty (no cooldown, no EWMA, not excluded).
                            if !committed_to_client
                                && ws_need_conn_limit_retry
                                && !ws_conn_limit_retried
                            {
                                ws_close_with_timeout(up_conn.ws);
                                ws_conn_limit_retried = true;
                                ws_skip_backoff_once = true;
                                resp_aid = None;
                                continue;
                            }

                            // Second websocket_connection_limit_reached pre-output: zero EWMA / cooldown, exclude and failover.
                            if !committed_to_client && ws_need_conn_limit_failover {
                                ws_close_with_timeout(up_conn.ws);
                                ws_dispatched_hops = ws_dispatched_hops.saturating_add(1);
                                ws_all_hops_capacity_shed = false;
                                last_ws_acc_id = Some(acc.id);
                                last_ws_px_id = used_ws_proxy_id;
                                last_ws_status = None;
                                let hop_err = AppError::service_unavailable(
                                    ErrorPhase::Upstream,
                                    "UPSTREAM_WS_ERROR",
                                    "Upstream WebSocket connection limit reached",
                                    Some(5),
                                );
                                record_gateway_retry_error(
                                    &state,
                                    &turn_req_id,
                                    &snap,
                                    Some(acc.id),
                                    used_ws_proxy_id,
                                    Some(&model),
                                    "/v1/responses",
                                    &hop_err,
                                    None,
                                    turn_started,
                                    &client_ip,
                                    &inbound_headers,
                                );
                                last_ws_err = Some(hop_err);
                                ws_excluded.insert(acc.id);
                                continue;
                            }

                            // R2-206: Self-heal invalid_encrypted_content on WS pre-output
                            let ws_err_lower = turn_error_msg
                                .as_deref()
                                .unwrap_or("")
                                .to_ascii_lowercase();
                            if !committed_to_client
                                && ws_need_strip_retry
                                && !ws_stripped_encrypted
                            {
                                if try_strip_encrypted_for_retry(&mut val, &ws_err_lower) {
                                    ws_close_with_timeout(up_conn.ws);
                                    ws_stripped_encrypted = true;
                                    ws_skip_backoff_once = true;
                                    resp_aid = None;
                                    continue;
                                }
                                if let Some(raw_err_frame) = ws_pending_invalid_enc_frame.take() {
                                    staged_frames.push(raw_err_frame);
                                    forwarded_terminal_frame = true;
                                }
                            }

                            if !committed_to_client
                                && (ws_need_capacity_shed_failover
                                    || ws_need_timeout_failover
                                    || ws_need_eof_or_read_failover
                                    || ws_need_overload_failover
                                    || ws_need_ratelimit_failover)
                            {
                                ws_close_with_timeout(up_conn.ws);
                                ws_dispatched_hops = ws_dispatched_hops.saturating_add(1);
                                last_ws_acc_id = Some(acc.id);
                                last_ws_px_id = used_ws_proxy_id;
                                if ws_need_ratelimit_failover {
                                    ws_all_hops_capacity_shed = false;
                                    let ra = ws_retry_after
                                        .unwrap_or(settings.cooldowns.rate_limit_429_default_seconds)
                                        .min(settings.cooldowns.retry_after_max_seconds);
                                    let hop_err = AppError::upstream_rate_limited(
                                        "UPSTREAM_WS_RATE_LIMITED",
                                        "Upstream WebSocket reported rate limit during staging",
                                        Some(ra),
                                    );
                                    record_gateway_retry_error(
                                        &state,
                                        &turn_req_id,
                                        &snap,
                                        Some(acc.id),
                                        used_ws_proxy_id,
                                        Some(&model),
                                        "/v1/responses",
                                        &hop_err,
                                        Some(429),
                                        turn_started,
                                        &client_ip,
                                        &inbound_headers,
                                    );
                                    let _ = set_account_rate_limited(
                                        &state.db,
                                        acc.id,
                                        Utc::now() + Duration::seconds(ra as i64),
                                    )
                                    .await;
                                    state.ewma.record_error(acc.id);
                                    last_ws_status = Some(429);
                                    last_ws_err = Some(hop_err);
                                } else if ws_need_capacity_shed_failover {
                                    // Request-level capacity shed: NO account cooldown, NO EWMA penalty!
                                    let hop_err = AppError::upstream_service_unavailable(
                                        "UPSTREAM_CAPACITY_SHED",
                                        "Upstream WebSocket shed capacity during staging",
                                        ErrorCategory::CapacityShed,
                                        None,
                                    );
                                    record_gateway_retry_error(
                                        &state,
                                        &turn_req_id,
                                        &snap,
                                        Some(acc.id),
                                        used_ws_proxy_id,
                                        Some(&model),
                                        "/v1/responses",
                                        &hop_err,
                                        Some(200),
                                        turn_started,
                                        &client_ip,
                                        &inbound_headers,
                                    );
                                    last_ws_status = Some(200);
                                    last_ws_err = Some(hop_err);
                                    ws_excluded.insert(acc.id);
                                    continue;
                                } else if ws_need_timeout_failover {
                                    ws_all_hops_capacity_shed = false;
                                    let timeout_cnt = state.ewma.record_stream_timeout(acc.id);
                                    state
                                        .ewma
                                        .record_model_transient_failure(acc.id, &upstream_ws_model);
                                    if timeout_cnt >= 3 {
                                        let _ = set_account_temp_unschedulable(
                                            &state.db,
                                            acc.id,
                                            Utc::now() + Duration::seconds(300),
                                            "stream_timeout_threshold",
                                        )
                                        .await;
                                        state.trigger_scheduler_reload_and_broadcast();
                                    }
                                    ws_first_output_timeout_switches =
                                        ws_first_output_timeout_switches.saturating_add(1);
                                    let hop_err = AppError::gateway_timeout(
                                        "UPSTREAM_WS_FIRST_OUTPUT_TIMEOUT",
                                        "Upstream WebSocket timed out before first output",
                                    );
                                    last_ws_status = Some(200);
                                    if ws_first_output_timeout_switches > 1 {
                                        last_ws_err = Some(hop_err);
                                        break;
                                    }
                                    record_gateway_retry_error(
                                        &state,
                                        &turn_req_id,
                                        &snap,
                                        Some(acc.id),
                                        used_ws_proxy_id,
                                        Some(&model),
                                        "/v1/responses",
                                        &hop_err,
                                        Some(200),
                                        turn_started,
                                        &client_ip,
                                        &inbound_headers,
                                    );
                                    last_ws_err = Some(hop_err);
                                    ws_excluded.insert(acc.id);
                                    continue;
                                } else if ws_need_eof_or_read_failover {
                                    ws_all_hops_capacity_shed = false;
                                    let hop_err = AppError::upstream_service_unavailable(
                                        "UPSTREAM_WS_PRE_OUTPUT_CLOSED",
                                        "Upstream WebSocket closed or errored before first output",
                                        ErrorCategory::TransportOrStream,
                                        Some(30),
                                    );
                                    record_gateway_retry_error(
                                        &state,
                                        &turn_req_id,
                                        &snap,
                                        Some(acc.id),
                                        used_ws_proxy_id,
                                        Some(&model),
                                        "/v1/responses",
                                        &hop_err,
                                        Some(200),
                                        turn_started,
                                        &client_ip,
                                        &inbound_headers,
                                    );
                                    state.ewma.record_error(acc.id);
                                    state
                                        .ewma
                                        .record_model_transient_failure(acc.id, &upstream_ws_model);
                                    let _ = set_account_temp_unschedulable(
                                        &state.db,
                                        acc.id,
                                        Utc::now() + Duration::seconds(30),
                                        "ws_pre_output_closed",
                                    )
                                    .await;
                                    last_ws_status = Some(200);
                                    last_ws_err = Some(hop_err);
                                } else {
                                    ws_all_hops_capacity_shed = false;
                                    let _ = state.ewma.record_overload(acc.id);
                                    state
                                        .ewma
                                        .record_model_transient_failure(acc.id, &upstream_ws_model);
                                    let backoff = state.ewma.get(acc.id).overload_backoff_seconds(
                                        settings.cooldowns.overload_529_default_seconds,
                                        settings.cooldowns.retry_after_max_seconds,
                                    );
                                    let cd = ws_retry_after
                                        .unwrap_or(backoff)
                                        .max(backoff)
                                        .min(settings.cooldowns.retry_after_max_seconds);
                                    let hop_err = AppError::service_unavailable(
                                        ErrorPhase::Upstream,
                                        "UPSTREAM_WS_STAGING_FAILED",
                                        "Upstream WebSocket overloaded or failed during staging",
                                        Some(cd),
                                    );
                                    record_gateway_retry_error(
                                        &state,
                                        &turn_req_id,
                                        &snap,
                                        Some(acc.id),
                                        used_ws_proxy_id,
                                        Some(&model),
                                        "/v1/responses",
                                        &hop_err,
                                        Some(503),
                                        turn_started,
                                        &client_ip,
                                        &inbound_headers,
                                    );
                                    let _ = set_account_overload(
                                        &state.db,
                                        acc.id,
                                        Utc::now() + Duration::seconds(cd as i64),
                                    )
                                    .await;
                                    last_ws_status = Some(503);
                                    last_ws_err = Some(hop_err);
                                }
                                ws_excluded.insert(acc.id);
                                state.trigger_scheduler_reload_and_broadcast();
                                continue;
                            }

                            if !client_closed_during_turn {
                                for sf in staged_frames.drain(..) {
                                    if !send_client_ws_bounded(&mut client_ws, AxumWsMsg::Text(sf.into())).await {
                                        client_disconnected = true;
                                        break;
                                    }
                                }
                                // R2-038: Notify client if upstream died or timed out post-commit before forwarding a terminal frame.
                                if turn_failed
                                    && !turn_completed
                                    && !client_disconnected
                                    && !forwarded_terminal_frame
                                {
                                    let (err_code, err_msg) = if ws_post_commit_first_output_timeout {
                                        (
                                            "UPSTREAM_WS_FIRST_OUTPUT_TIMEOUT",
                                            "Upstream WebSocket timed out before first semantic output",
                                        )
                                    } else if ws_post_commit_idle_timeout {
                                        (
                                            "UPSTREAM_WS_IDLE_TIMEOUT",
                                            "Upstream WebSocket stream timed out while waiting for next event",
                                        )
                                    } else {
                                        (
                                            "UPSTREAM_WS_INTERRUPTED",
                                            "Upstream WebSocket stream terminated unexpectedly",
                                        )
                                    };
                                    let _ = send_client_ws_bounded(
                                        &mut client_ws,
                                        AxumWsMsg::Text(
                                            json!({
                                                "type": "error",
                                                "error": {
                                                    "code": err_code,
                                                    "message": err_msg
                                                }
                                            })
                                            .to_string()
                                            .into(),
                                        ),
                                    )
                                    .await;
                                }
                            }

                            if turn_healthy {
                                if !turn_failed
                                    && (turn_completed || turn_terminal_non_error)
                                    && turn_resp_id.is_some()
                                {
                                    up_conn.set_affinity(
                                        turn_resp_id.clone(),
                                        Some(lease_guard.conn_id.clone()),
                                    );
                                } else if turn_failed {
                                    up_conn.clear_last_response_id();
                                } else {
                                    up_conn.clear_last_response_id();
                                    up_conn.owner_conn_id = Some(lease_guard.conn_id.clone());
                                }
                                state.ws_pool.checkin(up_conn).await;
                            } else {
                                ws_close_with_timeout(up_conn.ws);
                            }

                            let ws_in_stream_client_4xx = if turn_failed
                                && !ws_need_capacity_shed_failover
                                && !ws_need_overload_failover
                                && !ws_need_ratelimit_failover
                                && !ws_post_commit_first_output_timeout
                                && !ws_post_commit_idle_timeout
                                && !is_prev_resp_not_found_terminal
                            {
                                classify_in_stream_client_4xx(
                                    turn_error_code.as_deref(),
                                    turn_error_type.as_deref(),
                                    turn_error_msg.as_deref(),
                                )
                            } else {
                                None
                            };

                            let any_failure = ws_need_capacity_shed_failover
                                || ws_need_timeout_failover
                                || ws_need_overload_failover
                                || ws_need_ratelimit_failover
                                || ws_client_disconnected_abort
                                || turn_failed;

                            let mut guard = guard_opt.take().expect("ws admission guard present");
                            if ws_need_capacity_shed_failover {
                                // Post-commit capacity shed: NO account cooldown, NO EWMA penalty,
                                // preserve sticky session so prompt cache locality stays intact (P1-4).
                            } else if ws_need_overload_failover {
                                let _ = state.ewma.record_overload(acc.id);
                                state
                                    .ewma
                                    .record_model_transient_failure(acc.id, &upstream_ws_model);
                                let backoff = state.ewma.get(acc.id).overload_backoff_seconds(
                                    settings.cooldowns.overload_529_default_seconds,
                                    settings.cooldowns.retry_after_max_seconds,
                                );
                                let cd = ws_retry_after
                                    .unwrap_or(backoff)
                                    .max(backoff)
                                    .min(settings.cooldowns.retry_after_max_seconds);
                                let _ = set_account_overload(
                                    &state.db,
                                    acc.id,
                                    Utc::now() + Duration::seconds(cd as i64),
                                )
                                .await;
                                guard.skip_sticky_update();
                                if let Some(sh) = turn_sticky_hash.as_deref() {
                                    let _ = clear_sticky_session(
                                        &state.redis,
                                        snap.group.id,
                                        sh,
                                        Some(acc.id),
                                    )
                                    .await;
                                }
                                state.trigger_scheduler_reload_and_broadcast();
                            } else if ws_need_ratelimit_failover {
                                let ra = ws_retry_after
                                    .unwrap_or(settings.cooldowns.rate_limit_429_default_seconds)
                                    .min(settings.cooldowns.retry_after_max_seconds);
                                let _ = set_account_rate_limited(
                                    &state.db,
                                    acc.id,
                                    Utc::now() + Duration::seconds(ra as i64),
                                )
                                .await;
                                state.ewma.record_error(acc.id);
                                guard.skip_sticky_update();
                                if let Some(sh) = turn_sticky_hash.as_deref() {
                                    let _ = clear_sticky_session(
                                        &state.redis,
                                        snap.group.id,
                                        sh,
                                        Some(acc.id),
                                    )
                                    .await;
                                }
                                state.trigger_scheduler_reload_and_broadcast();
                            } else if ws_client_disconnected_abort {
                                // Client closed WS mid-turn and upstream did not complete within 3s drain:
                                // log non-SLA 499, settle partial usage, ZERO EWMA penalty, preserve sticky.
                            } else if ws_in_stream_client_4xx.is_some() {
                                // LIVE P1-2: Client-caused in-stream 4xx (e.g., context_length_exceeded) must
                                // NOT penalize healthy account EWMA or evict sticky session.
                            } else if ws_post_commit_first_output_timeout || ws_post_commit_idle_timeout {
                                let timeout_cnt = state.ewma.record_stream_timeout(acc.id);
                                state
                                    .ewma
                                    .record_model_transient_failure(acc.id, &upstream_ws_model);
                                if timeout_cnt >= 3 {
                                    let _ = set_account_temp_unschedulable(
                                        &state.db,
                                        acc.id,
                                        Utc::now() + Duration::seconds(300),
                                        "stream_timeout_threshold",
                                    )
                                    .await;
                                    state.trigger_scheduler_reload_and_broadcast();
                                }
                                guard.skip_sticky_update();
                                if let Some(sh) = turn_sticky_hash.as_deref() {
                                    let _ = clear_sticky_session(
                                        &state.redis,
                                        snap.group.id,
                                        sh,
                                        Some(acc.id),
                                    )
                                    .await;
                                }
                            } else if turn_failed {
                                if !is_prev_resp_not_found_terminal {
                                    state.ewma.record_error(acc.id);
                                    state
                                        .ewma
                                        .record_model_transient_failure(acc.id, &upstream_ws_model);
                                    guard.skip_sticky_update();
                                    if let Some(sh) = turn_sticky_hash.as_deref() {
                                        let _ = clear_sticky_session(
                                            &state.redis,
                                            snap.group.id,
                                            sh,
                                            Some(acc.id),
                                        )
                                        .await;
                                    }
                                }
                            } else {
                                // Unify WS EWMA latency across ALL reasoning efforts (symmetric with SSE):
                                // prefer first upstream event frame (`first_frame_ms`) so model thinking time
                                // never pollutes account link EWMA; `usage_logs.first_token_ms` keeps true TTFT.
                                if let Some(lat) = first_frame_ms.or(attempt_first_ms) {
                                    state.ewma.record_success(acc.id, lat);
                                } else {
                                    state.ewma.record_success_no_ttft(acc.id);
                                }
                                state
                                    .ewma
                                    .record_model_success(acc.id, &upstream_ws_model);
                                if let Some(pid) = used_ws_proxy_id {
                                    state.ewma.record_proxy_success(pid);
                                }
                            }

                            if (turn_completed || turn_terminal_non_error || turn_failed)
                                && let Some(rid) = turn_resp_id.as_deref()
                            {
                                last_completed_response_id = Some(rid.to_string());
                            }

                            let effective_tier = turn_upstream_tier
                                .as_deref()
                                .or(force_tier)
                                .or(turn_requested_tier.as_deref());
                            let reported_model = turn_upstream_model
                                .as_deref()
                                .unwrap_or(&upstream_ws_model);

                            // R2-061 / R2-234 / BE-05 / CODE P1-1 / LIVE P1-2: On post-commit WS turn failures,
                            // record `ops_error_logs` with real `upstream_status = Some(200)` and settle
                            // partial token cost WITHOUT writing `usage_logs` or success rollup counts.
                            if any_failure {
                                let (ws_err, count_in_sla) = if ws_need_capacity_shed_failover {
                                    (
                                        AppError::upstream_service_unavailable(
                                            "UPSTREAM_CAPACITY_SHED",
                                            "Upstream temporarily shed request capacity",
                                            ErrorCategory::CapacityShed,
                                            None,
                                        ),
                                        true,
                                    )
                                } else if ws_client_disconnected_abort {
                                    (
                                        AppError::Api {
                                            status: 499,
                                            code: "CLIENT_DISCONNECTED".into(),
                                            error_type: "client_cancelled".into(),
                                            message: "Client closed WebSocket connection before turn completed".into(),
                                            phase: ErrorPhase::Client,
                                            category: ErrorCategory::ClientCancelled,
                                            retry_after: None,
                                        },
                                        false,
                                    )
                                } else if let Some(client_cat) = ws_in_stream_client_4xx {
                                    let err_code = match client_cat {
                                        ErrorCategory::ContextLimit => "CONTEXT_LENGTH_EXCEEDED",
                                        ErrorCategory::ContentPolicy => "CONTENT_POLICY_VIOLATION",
                                        ErrorCategory::ModelUnsupported => "MODEL_UNSUPPORTED",
                                        _ => "INVALID_REQUEST_ERROR",
                                    };
                                    let safe_msg: String = turn_error_msg
                                        .as_deref()
                                        .map(str::trim)
                                        .filter(|s| !s.is_empty())
                                        .map(|s| s.chars().take(300).collect())
                                        .unwrap_or_else(|| {
                                            "Upstream rejected the request parameters.".to_string()
                                        });
                                    (
                                        AppError::Api {
                                            status: 400,
                                            code: err_code.into(),
                                            error_type: "invalid_request_error".into(),
                                            message: safe_msg,
                                            phase: ErrorPhase::Client,
                                            category: client_cat,
                                            retry_after: None,
                                        },
                                        false,
                                    )
                                } else if ws_post_commit_first_output_timeout {
                                    (
                                        AppError::gateway_timeout(
                                            "UPSTREAM_WS_FIRST_OUTPUT_TIMEOUT",
                                            "Upstream WebSocket timed out before first semantic output",
                                        ),
                                        true,
                                    )
                                } else if ws_post_commit_idle_timeout {
                                    (
                                        AppError::gateway_timeout(
                                            "UPSTREAM_WS_IDLE_TIMEOUT",
                                            "Upstream WebSocket stream timed out while waiting for next event",
                                        ),
                                        true,
                                    )
                                } else {
                                    (
                                        AppError::bad_gateway(
                                            "UPSTREAM_WS_TURN_FAILED",
                                            turn_error_msg.unwrap_or_else(|| {
                                                "Upstream WebSocket turn failed".into()
                                            }),
                                        ),
                                        true,
                                    )
                                };
                                let ws_log_kind = if ws_need_capacity_shed_failover {
                                    GatewayErrorLogKind::TerminalSla
                                } else if ws_client_disconnected_abort {
                                    GatewayErrorLogKind::ClientCancelled
                                } else if ws_in_stream_client_4xx.is_some() {
                                    GatewayErrorLogKind::TerminalNonSlaClient
                                } else {
                                    GatewayErrorLogKind::TerminalSla
                                };
                                record_gateway_error_inner(
                                    &state,
                                    &turn_req_id,
                                    &snap,
                                    Some(acc.id),
                                    used_ws_proxy_id,
                                    Some(&model),
                                    "/v1/responses",
                                    &ws_err,
                                    Some(200),
                                    turn_started,
                                    &client_ip,
                                    &inbound_headers,
                                    count_in_sla,
                                    ws_log_kind,
                                );
                                settle_partial_failed_stream_cost(
                                    &state,
                                    guard,
                                    &snap,
                                    &acc,
                                    &turn_req_id,
                                    &model,
                                    reported_model,
                                    effective_tier,
                                    &turn_usage,
                                )
                                .await;
                            } else {
                                // R2-201: Do NOT bind response_id on failed turns!
                                if let Some(rid) = &turn_resp_id {
                                    let ttl = settings.scheduler.response_id_ttl_seconds;
                                    state.caches.response_owner_l1.insert(
                                        (snap.group.id, rid.clone()),
                                        (acc.id, snap.user_id, snap.api_key_id),
                                    );
                                    let _ = set_response_owner(
                                        &state.redis,
                                        snap.group.id,
                                        rid,
                                        acc.id,
                                        snap.user_id,
                                        snap.api_key_id,
                                        ttl,
                                    )
                                    .await;
                                }

                                let ua = inbound_headers
                                    .get(header::USER_AGENT)
                                    .and_then(|v| v.to_str().ok())
                                    .map(ToString::to_string);

                                settle_and_record_usage(
                                    &state,
                                    guard,
                                    &snap,
                                    &acc,
                                    &turn_req_id,
                                    turn_sticky_hash.clone(),
                                    &model,
                                    reported_model,
                                    "/v1/responses",
                                    &ws_url,
                                    true,
                                    Some("ctx_pool"),
                                    effective_tier,
                                    turn_reasoning_effort.as_deref(),
                                    &turn_usage,
                                    turn_started.elapsed().as_millis() as i32,
                                    first_ms,
                                    ua,
                                    Some(client_ip.clone()),
                                )
                                .await;
                            }
                            turn_completed_or_sent = true;
                            break;
                        }

                        if !turn_completed_or_sent {
                            // CODE P1-1: Synchronously release Redis concurrency & inflight slots
                            // BEFORE sending the terminal WS error frame so immediate same-connection
                            // client retries never race with async `AdmissionGuard::drop`.
                            if let Some(g) = guard_opt.take() {
                                g.settle_now(0).await;
                            }
                            let is_all_capacity_shed = last_ws_codex_gate_err.is_none()
                                && ws_dispatched_hops > 0
                                && ws_all_hops_capacity_shed;
                            let final_err = if let Some(gate_err) = last_ws_codex_gate_err {
                                gate_err
                            } else if is_all_capacity_shed {
                                AppError::upstream_service_unavailable(
                                    "UPSTREAM_CAPACITY_SHED",
                                    "Upstream temporarily shed request capacity",
                                    ErrorCategory::CapacityShed,
                                    None,
                                )
                            } else {
                                last_ws_err.unwrap_or_else(|| {
                                    AppError::service_unavailable(
                                        ErrorPhase::Upstream,
                                        "UPSTREAM_WS_ERROR",
                                        "All candidate OpenAI accounts failed for WebSocket turn",
                                        Some(5),
                                    )
                                })
                            };
                            let final_count_in_sla = !matches!(
                                &final_err,
                                AppError::Api {
                                    phase: ErrorPhase::Client,
                                    ..
                                }
                            );
                            record_gateway_error_inner(
                                &state,
                                &turn_req_id,
                                &snap,
                                last_ws_acc_id,
                                last_ws_px_id,
                                Some(&model),
                                "/v1/responses",
                                &final_err,
                                last_ws_status,
                                turn_started,
                                &client_ip,
                                &inbound_headers,
                                final_count_in_sla,
                                if final_count_in_sla {
                                    GatewayErrorLogKind::TerminalSla
                                } else {
                                    GatewayErrorLogKind::TerminalNonSlaClient
                                },
                            );
                            let client_err_code = if is_all_capacity_shed {
                                "server_error"
                            } else {
                                "UPSTREAM_WS_ERROR"
                            };
                            if !send_client_ws_bounded(
                                &mut client_ws,
                                AxumWsMsg::Text(
                                    json!({
                                        "type": "error",
                                        "error": {
                                            "code": client_err_code,
                                            "message": final_err.user_safe_message()
                                        }
                                    })
                                    .to_string()
                                    .into(),
                                ),
                            )
                            .await
                            {
                                break 'session;
                            }
                        }

                        if client_disconnected {
                            break 'session;
                        }
                    }
                    AxumWsMsg::Ping(p) => {
                        if !send_client_ws_bounded(&mut client_ws, AxumWsMsg::Pong(p)).await {
                            break 'session;
                        }
                    }
                    AxumWsMsg::Close(_) => break 'session,
                    _ => {}
                }
            }
        }
    }

    lease_guard.release().await;
}

// =============================================================================
// 3. POST /v1/chat/completions (OAuth -> Responses Auto-Bridge + API Key Native Passthrough)
// =============================================================================

pub async fn chat_completions(
    State(state): State<AppState>,
    OptionalPeerAddr(peer): OptionalPeerAddr,
    headers: HeaderMap,
    GatewayBytes(raw_body): GatewayBytes,
) -> ApiResult<Response> {
    // R2-004: Auth, client gate, budget, and UniqueTopLevelObject parsing all happen inside `handle_responses_inner`!
    handle_responses_inner(
        state,
        peer,
        headers,
        raw_body,
        "/v1/chat/completions",
        false,
        true,
    )
    .await
}

// =============================================================================
// 4. GET /v1/models & GET /v1/models/{model} (Group-Isolated Singleflight + Health Gate)
// =============================================================================

#[derive(Debug, Deserialize, Default)]
pub struct ModelsQuery {
    pub client_version: Option<String>,
    pub format: Option<String>,
}

/// R2-035: Strictly normalize `client_version` to canonical semver (`X.Y.Z` with optional short prerelease)
/// so arbitrary query strings cannot explode L1/Redis caches or amplify upstream OAuth fetches.
fn sanitize_codex_client_version(raw: Option<&str>, default_ver: &str) -> String {
    let s = raw.unwrap_or("").trim();
    let is_semver = !s.is_empty()
        && s.len() <= 24
        && {
            let main_part = s.split('-').next().unwrap_or("");
            let parts: Vec<&str> = main_part.split('.').collect();
            parts.len() == 3
                && parts
                    .iter()
                    .all(|p| !p.is_empty() && p.len() <= 4 && p.bytes().all(|b| b.is_ascii_digit()))
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
        };
    if is_semver {
        s.to_string()
    } else {
        default_ver.to_string()
    }
}

fn filter_codex_manifest_by_allowlist(
    raw_json: &str,
    group: &apicloud_core::domain::GroupSnapshot,
) -> String {
    if !group.model_allowlist.enabled {
        return raw_json.to_string();
    }
    let Ok(mut val) = serde_json::from_str::<Value>(raw_json) else {
        return raw_json.to_string();
    };
    if let Some(arr) = val.get_mut("models").and_then(|m| m.as_array_mut()) {
        arr.retain(|item| {
            let slug = item
                .get("slug")
                .or_else(|| item.get("id"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            !slug.is_empty() && group.model_allowlist.allows(slug)
        });
    }
    serde_json::to_string(&val).unwrap_or_else(|_| raw_json.to_string())
}

const MODELS_CACHE_ENVELOPE_PREFIX: &str = "__APICLOUD_MODELS_ENV_V1__:";

#[derive(Debug, Clone, PartialEq, Eq)]
struct ModelsCacheEnvelope {
    fresh_until_epoch: i64,
    stale_until_epoch: i64,
    verified: bool,
    etag: String,
    body: String,
}

fn encode_models_cache_envelope(
    fresh_until_epoch: i64,
    stale_until_epoch: i64,
    verified: bool,
    etag: &str,
    body: &str,
) -> String {
    let flag = if verified { "1" } else { "0" };
    format!(
        "{MODELS_CACHE_ENVELOPE_PREFIX}{fresh_until_epoch}:{stale_until_epoch}:{flag}:{etag}\n{body}"
    )
}

fn decode_models_cache_envelope(raw: &str) -> Option<ModelsCacheEnvelope> {
    let rest = raw.strip_prefix(MODELS_CACHE_ENVELOPE_PREFIX)?;
    let (meta_line, body) = rest.split_once('\n')?;
    let mut parts = meta_line.splitn(4, ':');
    let fresh_until_epoch = parts.next()?.parse::<i64>().ok()?;
    let stale_until_epoch = parts.next()?.parse::<i64>().ok()?;
    let verified = match parts.next()? {
        "1" => true,
        "0" => false,
        _ => return None,
    };
    let etag = parts.next()?.to_string();
    if etag.is_empty() || body.is_empty() {
        return None;
    }
    Some(ModelsCacheEnvelope {
        fresh_until_epoch,
        stale_until_epoch,
        verified,
        etag,
        body: body.to_string(),
    })
}

#[allow(clippy::too_many_arguments)]
fn classify_sse_stage_timeout_exit(
    use_slow_reasoning_commit: bool,
    saw_safety_buffering: bool,
    saw_progress_commit: bool,
    progress_commit_deadline_capped: bool,
    attempt: usize,
    staged_event_count: u32,
    first_output_timeout_switches: u32,
) -> SseStageExit {
    if !should_commit_sse_on_stage_timeout(
        use_slow_reasoning_commit,
        saw_safety_buffering,
        saw_progress_commit,
        attempt,
        staged_event_count,
        first_output_timeout_switches,
    ) {
        return SseStageExit::FirstOutputTimeout;
    }
    if saw_progress_commit && progress_commit_deadline_capped {
        return SseStageExit::ProgressiveCommit;
    }
    let hop2_already_started =
        attempt > 0 && staged_event_count > 0 && first_output_timeout_switches >= 1;
    if use_slow_reasoning_commit || saw_safety_buffering || hop2_already_started {
        SseStageExit::SlowReasoningCommit
    } else {
        SseStageExit::ProgressiveCommit
    }
}

/// Derive an RFC 9110 §8.8.3.3 representation-specific strong `ETag` for the selected
/// `Content-Encoding` while keeping `x-models-etag` as the raw catalog digest.
fn representation_etag(raw_etag: &str, encoding: Option<&str>) -> String {
    let Some(enc) = encoding else {
        return raw_etag.to_string();
    };
    if raw_etag.len() >= 2 && raw_etag.starts_with('"') && raw_etag.ends_with('"') {
        format!("\"{}-{enc}\"", &raw_etag[1..raw_etag.len() - 1])
    } else {
        format!("\"{raw_etag}-{enc}\"")
    }
}

/// Sequentially prewarm `br` / `zstd` / `gzip` representations in `models_encoded_l1`
/// via Moka singleflight `try_get_with` so post-refresh requests avoid concurrent 2-vCPU spikes
/// without negatively caching transient `spawn_blocking` join errors.
fn spawn_prewarm_models_encoded(state: &AppState, etag: String, body: String) {
    if body.len() < PRECOMPRESS_MIN_BYTES || state.shutdown_token.is_cancelled() {
        return;
    }
    let cache = state.models_encoded_l1.clone();
    let shutdown = state.shutdown_token.clone();
    let raw_bytes = Bytes::from(body.into_bytes());
    state.bg_tasks.spawn(async move {
        prewarm_models_encoded_into_cache(&cache, &shutdown, &etag, raw_bytes).await;
    });
}

async fn prewarm_models_encoded_into_cache(
    cache: &moka::future::Cache<(String, &'static str), Option<Bytes>>,
    shutdown: &tokio_util::sync::CancellationToken,
    etag: &str,
    raw_bytes: Bytes,
) {
    for encoding in ["br", "zstd", "gzip"] {
        if shutdown.is_cancelled() {
            break;
        }
        let key = (etag.to_string(), encoding);
        let raw_for_worker = raw_bytes.clone();
        let _ = cache
            .try_get_with(key, async move {
                tokio::task::spawn_blocking(move || {
                    encode_models_body_sync(&raw_for_worker, encoding)
                })
                .await
            })
            .await;
    }
}

async fn store_verified_models_manifest(
    state: &AppState,
    cache_key: &str,
    body: &str,
    ttl_seconds: u64,
    swr_seconds: u64,
) -> String {
    let etag = compute_etag(body.as_bytes());
    let now = Utc::now().timestamp();
    let fresh_until = now.saturating_add(ttl_seconds as i64);
    let stale_until = fresh_until.saturating_add(swr_seconds as i64);
    let redis_ttl = ttl_seconds.saturating_add(swr_seconds);
    let encoded = encode_models_cache_envelope(fresh_until, stale_until, true, &etag, body);
    let _ = set_models_manifest_cache(&state.redis, cache_key, &encoded, redis_ttl).await;
    state
        .models_l1
        .insert(cache_key.to_string(), (etag.clone(), encoded));
    if !cache_key.starts_with("models:codex:raw:") {
        spawn_prewarm_models_encoded(state, etag.clone(), body.to_string());
    }
    etag
}

fn canonical_codex_client_version(codex_cfg: &CodexClientPolicy) -> String {
    let trimmed = codex_cfg.canonical_client_version.trim();
    if trimmed.is_empty() {
        CodexClientPolicy::default().canonical_client_version
    } else {
        trimmed.to_string()
    }
}

fn render_codex_manifest_for_group(
    raw_text: &str,
    group: &apicloud_core::domain::GroupSnapshot,
    want_standard: bool,
) -> String {
    let filtered = filter_codex_manifest_by_allowlist(raw_text, group);
    if want_standard {
        if let Ok(mv) = serde_json::from_str::<Value>(&filtered) {
            serde_json::to_string(&codex_manifest_to_standard_list(&mv, group))
                .unwrap_or(filtered)
        } else {
            filtered
        }
    } else {
        filtered
    }
}

/// Probe up to 3 eligible upstream OAuth accounts (filtering ineligible accounts BEFORE counting `probed < 3`, BE-03)
/// using a shared raw manifest cache `models:codex:raw:{canonical_ver}` so multiple inbound client minor versions
/// share one upstream fetch. Logs `warn!` diagnostics on upstream probe failures.
async fn fetch_codex_models_manifest_from_upstream(
    state: &AppState,
    group: &apicloud_core::domain::GroupSnapshot,
    client_kind: InboundClientKind,
    headers: &HeaderMap,
    want_standard: bool,
) -> Option<String> {
    let settings = state.settings.load();
    let canonical_ver = canonical_codex_client_version(&settings.codex_client);
    let raw_cache_key = format!("models:codex:raw:{canonical_ver}");
    let now_epoch = Utc::now().timestamp();

    // Fast path: fresh shared raw manifest in L1.
    if let Some((_, raw_l1)) = state.models_l1.get(&raw_cache_key)
        && let Some(env) = decode_models_cache_envelope(&raw_l1)
        && env.verified
        && now_epoch < env.fresh_until_epoch
    {
        return Some(render_codex_manifest_for_group(&env.body, group, want_standard));
    }

    // Distinct key (`models:codex:raw:*`) from outer group cache key (`models:codex:g*`), avoiding reentrant deadlock.
    if state.models_sf.len() > 256 {
        state.models_sf.retain(|_, v| Arc::strong_count(v) > 1);
    }
    let raw_sf_lock = state
        .models_sf
        .entry(raw_cache_key.clone())
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone();
    let _raw_sf_guard = raw_sf_lock.lock().await;

    let now_epoch = Utc::now().timestamp();
    if let Some((_, raw_l1)) = state.models_l1.get(&raw_cache_key)
        && let Some(env) = decode_models_cache_envelope(&raw_l1)
        && env.verified
        && now_epoch < env.fresh_until_epoch
    {
        return Some(render_codex_manifest_for_group(&env.body, group, want_standard));
    }

    if let Ok(Some(raw_l2)) = get_models_manifest_cache(&state.redis, &raw_cache_key).await {
        if let Some(env) = decode_models_cache_envelope(&raw_l2) {
            if env.verified && now_epoch < env.fresh_until_epoch {
                state
                    .models_l1
                    .insert(raw_cache_key.clone(), (env.etag.clone(), raw_l2));
                return Some(render_codex_manifest_for_group(&env.body, group, want_standard));
            }
        } else if validate_codex_manifest_health(raw_l2.as_bytes(), &settings.models_cache).is_ok() {
            let etag = compute_etag(raw_l2.as_bytes());
            let mc = &settings.models_cache;
            let fresh_until = now_epoch.saturating_add(mc.ttl_seconds as i64);
            let stale_until = fresh_until.saturating_add(mc.stale_while_revalidate_seconds as i64);
            let wrapped =
                encode_models_cache_envelope(fresh_until, stale_until, true, &etag, &raw_l2);
            state
                .models_l1
                .insert(raw_cache_key.clone(), (etag, wrapped));
            return Some(render_codex_manifest_for_group(&raw_l2, group, want_standard));
        }
    }

    let raw_text = probe_and_store_raw_codex_models_manifest(
        state,
        group,
        client_kind,
        headers,
        &canonical_ver,
        &raw_cache_key,
    )
    .await?;
    Some(render_codex_manifest_for_group(&raw_text, group, want_standard))
}

/// Probe up to 3 eligible upstream OAuth accounts (filtering ineligible accounts BEFORE counting
/// `probed < 3`) and store the verified raw Codex models manifest under `raw_cache_key`.
/// Caller must hold `state.models_sf[raw_cache_key]` so concurrent probes are singleflight-deduped.
async fn probe_and_store_raw_codex_models_manifest(
    state: &AppState,
    group: &apicloud_core::domain::GroupSnapshot,
    client_kind: InboundClientKind,
    headers: &HeaderMap,
    canonical_ver: &str,
    raw_cache_key: &str,
) -> Option<String> {
    let text = probe_raw_codex_models_manifest(state, group, client_kind, headers, canonical_ver)
        .await?;
    let mc = state.settings.load().models_cache.clone();
    let _ = store_verified_models_manifest(
        state,
        raw_cache_key,
        &text,
        mc.ttl_seconds,
        mc.stale_while_revalidate_seconds,
    )
    .await;
    Some(text)
}

async fn probe_raw_codex_models_manifest(
    state: &AppState,
    group: &apicloud_core::domain::GroupSnapshot,
    client_kind: InboundClientKind,
    headers: &HeaderMap,
    canonical_ver: &str,
) -> Option<String> {
    let settings = state.settings.load();
    let snap_pool = state.snapshots.load();

    let mut candidate_accs: Vec<Arc<AccountSnapshot>> = Vec::new();
    let mf_cfg = &group.codex_models_manifest_config;
    if mf_cfg.enabled && !mf_cfg.account_ids.is_empty() {
        for &aid in &mf_cfg.account_ids {
            if let Some(a) = snap_pool.by_id.get(&aid) {
                candidate_accs.push(a.clone());
            }
        }
        if mf_cfg.fallback_to_scheduler
            && let Some(group_accs) = snap_pool.by_group.get(&group.id)
        {
            for a in group_accs {
                if !mf_cfg.account_ids.contains(&a.id) {
                    candidate_accs.push(a.clone());
                }
            }
        }
    } else if let Some(group_accs) = snap_pool.by_group.get(&group.id) {
        candidate_accs.extend(group_accs.iter().cloned());
    }

    // BE-03: Filter eligible accounts FIRST, then cap actual upstream probes to 3 (`probed < 3`).
    let mut probed = 0usize;
    for acc in &candidate_accs {
        if probed >= 3 {
            break;
        }
        if !acc.auth_type.is_codex_oauth_like() || acc.is_free_plan() {
            continue;
        }
        // R2-035: Respect codex_cli_only gate on manifest probes as well.
        if check_codex_client_gate(client_kind, acc, &settings.codex_client).is_err() {
            continue;
        }
        let eval = apicloud_scheduler::quota_pause::evaluate_account_runtime(
            acc,
            &settings.quota_auto_pause,
            Utc::now(),
        );
        if !eval.schedulable_now {
            continue;
        }
        // R2-241: Skip empty access_token
        let Some(token) = acc
            .credentials
            .get("access_token")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        // R2-222: Fail-closed proxy lookup — NEVER silently bypass a configured missing/disabled proxy!
        let Some(resolved_px) = resolve_active_proxy_fail_closed(acc, &snap_pool.proxies) else {
            continue;
        };

        probed += 1;

        let models_base = state
            .test_upstream_overrides
            .codex_models_url
            .as_deref()
            .unwrap_or(CHATGPT_CODEX_MODELS_URL);
        let url = format!("{models_base}?client_version={canonical_ver}");
        let mut hdrs: Vec<(String, String)> = build_codex_oauth_client_headers_for_profile(
            Some(&settings.codex_client),
            resolve_account_os_profile(acc).as_deref(),
        )
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
        if let Some(fp) = resolve_codex_fingerprint_ids(
            acc,
            headers,
            &settings.codex_client.default_fingerprint_mode,
        ) {
            apply_fingerprint_headers(&mut hdrs, &fp);
        }
        let chatgpt_account_id = acc
            .credentials
            .get("chatgpt_account_id")
            .and_then(|v| v.as_str())
            .filter(|cid| !cid.is_empty());

        let mut proxies_to_try: Vec<(Option<&ProxySnapshot>, Option<i64>)> = vec![(
            resolved_px.primary.as_deref(),
            resolved_px.primary.as_deref().map(|p| p.id),
        )];
        if let Some(bp) = resolved_px.backup.as_deref() {
            proxies_to_try.push((Some(bp), Some(bp.id)));
        } else if resolved_px
            .primary
            .as_deref()
            .is_some_and(|p| p.fallback_mode == "direct")
        {
            warn!(
                account_id = acc.id,
                proxy_id = ?resolved_px.primary.as_deref().map(|p| p.id),
                "Blocked direct fallback for OAuth account to prevent origin IP exposure"
            );
        }

        // R2-035 / R2-121 / BE-03: 15s request timeout + backup proxy failover + redacted warn diagnostics.
        let mut resp_opt: Option<(wreq::Response, Option<i64>)> = None;
        for (idx, (px, px_id)) in proxies_to_try.iter().enumerate() {
            let has_fallback = idx + 1 < proxies_to_try.len();
            let cg = match state.http_pool.acquire_oauth_client(acc.id, *px) {
                Ok(g) => g,
                Err(_) => {
                    warn!(
                        account_id = acc.id,
                        proxy_id = ?px_id,
                        has_fallback,
                        "Failed to acquire OAuth client while probing upstream Codex models manifest"
                    );
                    continue;
                }
            };

            let mut req = cg
                .client()
                .get(&url)
                .header("Authorization", format!("Bearer {token}"))
                .header("Accept", "application/json");
            for (k, v) in &hdrs {
                req = req.header(k.as_str(), v.as_str());
            }
            if let Some(cookie_hdr) = state
                .http_pool
                .infra_cookie_header_for_request_with_affinity(
                    acc.id,
                    *px_id,
                    &url,
                    Some("__models__"),
                )
            {
                req = req.header("Cookie", cookie_hdr);
            }
            if let Some(cid) = chatgpt_account_id {
                req = req.header("chatgpt-account-id", cid);
            }

            match tokio::time::timeout(std::time::Duration::from_secs(15), req.send()).await {
                Ok(Ok(r)) => {
                    state
                        .http_pool
                        .record_infra_cookies_from_response_with_affinity(
                            acc.id,
                            *px_id,
                            &url,
                            r.headers(),
                            Some("__models__"),
                        );
                    resp_opt = Some((r, *px_id));
                    break;
                }
                Ok(Err(e)) => {
                    let (h2_recorded, err_str) = state.http_pool.handle_transport_error(
                        acc.id,
                        *px_id,
                        &e,
                        Some(&settings.cooldowns),
                    );
                    warn!(
                        account_id = acc.id,
                        proxy_id = ?px_id,
                        is_timeout = e.is_timeout(),
                        is_connect = e.is_connect(),
                        h2_recorded,
                        error = %err_str,
                        has_fallback,
                        "Upstream Codex models manifest probe transport error"
                    );
                    continue;
                }
                Err(_) => {
                    warn!(
                        account_id = acc.id,
                        proxy_id = ?px_id,
                        has_fallback,
                        "Upstream Codex models manifest probe timed out after 15s"
                    );
                    continue;
                }
            }
        }
        let Some((resp, hit_px_id)) = resp_opt else {
            continue;
        };

        if !resp.status().is_success() {
            warn!(
                account_id = acc.id,
                status = resp.status().as_u16(),
                "Upstream Codex models manifest probe returned non-2xx status"
            );
            continue;
        }

        let bytes = match read_response_bytes_bounded_tracked(
            resp,
            MAX_MODELS_MANIFEST_BYTES,
            std::time::Duration::from_secs(15),
            &state.http_pool,
            acc.id,
            hit_px_id,
            Some(&settings.cooldowns),
        )
        .await
        {
            Ok(b) => b,
            Err(e) => {
                warn!(
                    account_id = acc.id,
                    status_code = e.status_code(),
                    "Failed reading upstream Codex models manifest response body"
                );
                continue;
            }
        };

        let Ok(text) = std::str::from_utf8(&bytes) else {
            warn!(
                account_id = acc.id,
                "Upstream Codex models manifest body was not valid UTF-8"
            );
            continue;
        };

        match validate_codex_manifest_health(bytes.as_ref(), &settings.models_cache) {
            Ok(_) => {
                if let Some(pid) = hit_px_id {
                    state.ewma.record_proxy_success(pid);
                }
                return Some(text.to_string());
            }
            Err(reason) => {
                warn!(account_id = acc.id, %reason, "Rejected shrunk or malformed Codex manifest");
            }
        }
    }
    None
}

/// Passively refresh `models:codex:raw:{canonical_ver}` when an upstream `/v1/responses` HTTP or
/// WS handshake header reports a changed catalog-level `x-models-etag` outside the 60s
/// cooldown window. Never sends `If-None-Match` upstream, and skips global cache eviction when
/// the fetched manifest byte hash is unchanged (preventing 60s A/B header churn across accounts).
fn observe_codex_models_etag_hint(
    state: &AppState,
    group: &apicloud_core::domain::GroupSnapshot,
    client_kind: InboundClientKind,
    inbound_headers: &HeaderMap,
    up_headers: &HeaderMap,
) {
    // Only plural `x-models-etag` represents catalog-level `EtagHint::Catalog`; singular
    // `x-model-etag` is per-model (`EtagHint::Model`) and must not trigger catalog refreshes.
    let Some(observed_etag) = up_headers
        .get("x-models-etag")
        .and_then(|v| v.to_str().ok())
    else {
        return;
    };
    let settings = state.settings.load();
    let canonical_ver = canonical_codex_client_version(&settings.codex_client);
    if !evaluate_models_etag_hint(&state.node_id, &canonical_ver, observed_etag, Instant::now()) {
        return;
    }
    let raw_cache_key = format!("models:codex:raw:{canonical_ver}");
    if state.models_sf.len() > 256 {
        state.models_sf.retain(|_, v| Arc::strong_count(v) > 1);
    }
    let raw_sf_lock = state
        .models_sf
        .entry(raw_cache_key.clone())
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone();
    let Ok(owned_sf_guard) = raw_sf_lock.try_lock_owned() else {
        return;
    };
    let state_bg = state.clone();
    let group_bg = group.clone();
    let hdrs_bg = inbound_headers.clone();
    let etag_bg = observed_etag.trim().to_string();
    state.bg_tasks.spawn(async move {
        let _sf_guard = owned_sf_guard;
        if state_bg.shutdown_token.is_cancelled() {
            return;
        }
        if let Some(refreshed_raw) = probe_raw_codex_models_manifest(
            &state_bg,
            &group_bg,
            client_kind,
            &hdrs_bg,
            &canonical_ver,
        )
        .await
        {
            let new_raw_etag = compute_etag(refreshed_raw.as_bytes());
            let mut existing_raw_etag = state_bg
                .models_l1
                .get(&raw_cache_key)
                .map(|entry| extract_l1_models_etag_and_len(&entry).0);
            if existing_raw_etag.is_none()
                && let Ok(Some(l2_raw)) =
                    get_models_manifest_cache(&state_bg.redis, &raw_cache_key).await
            {
                existing_raw_etag = decode_models_cache_envelope(&l2_raw)
                    .map(|env| env.etag)
                    .or_else(|| Some(compute_etag(l2_raw.as_bytes())));
            }

            let mc = state_bg.settings.load().models_cache.clone();
            if existing_raw_etag.as_deref() == Some(new_raw_etag.as_str()) {
                // Manifest body bytes are identical (upstream A/B header churn across accounts):
                // refresh raw TTL without wiping rendered group caches or `last_served_models_etag`.
                let _ = store_verified_models_manifest(
                    &state_bg,
                    &raw_cache_key,
                    &refreshed_raw,
                    mc.ttl_seconds,
                    mc.stale_while_revalidate_seconds,
                )
                .await;
                debug!(
                    raw_cache_key = %raw_cache_key,
                    etag = %etag_bg,
                    raw_etag = %new_raw_etag,
                    "Passive x-models-etag refresh found unchanged manifest bytes; preserved L1/L2 and last_served_models_etag"
                );
                return;
            }

            // Evict stale rendered group entries in Redis L2 and local L1 BEFORE storing the
            // newly probed raw manifest so `GET /v1/models` never serves a stale `HIT-L2`
            // envelope and the freshly written `raw_cache_key` is not wiped.
            if let Err(e) = invalidate_models_manifest_l2(&state_bg.redis).await {
                warn!(
                    error = %e,
                    raw_cache_key = %raw_cache_key,
                    "Failed to invalidate Redis L2 Codex models manifest cache before passive refresh"
                );
            }
            let stale_keys: Vec<String> = state_bg
                .models_l1
                .iter()
                .map(|(k, _)| k.as_ref().to_string())
                .filter(|k| !k.starts_with("models:codex:raw:"))
                .collect();
            for k in stale_keys {
                state_bg.models_l1.invalidate(&k);
            }
            state_bg.models_encoded_l1.invalidate_all();
            state_bg.last_served_models_etag.invalidate_all();
            let _ = store_verified_models_manifest(
                &state_bg,
                &raw_cache_key,
                &refreshed_raw,
                mc.ttl_seconds,
                mc.stale_while_revalidate_seconds,
            )
            .await;
            state_bg
                .publish_invalidation_cluster(&apicloud_redis::cache::InvalidationEvent::ModelsCache)
                .await;
            debug!(
                raw_cache_key = %raw_cache_key,
                etag = %etag_bg,
                raw_etag = %new_raw_etag,
                "Completed passive x-models-etag refresh for changed Codex models manifest"
            );
        }
    });
}

#[allow(clippy::too_many_arguments)]
fn spawn_models_swr_refresh(
    state: AppState,
    owned_sf_guard: tokio::sync::OwnedMutexGuard<()>,
    cache_key: String,
    group: apicloud_core::domain::GroupSnapshot,
    client_kind: InboundClientKind,
    headers: HeaderMap,
    want_standard: bool,
) {
    let state_bg = state.clone();
    state.bg_tasks.spawn(async move {
        let _sf_guard = owned_sf_guard;
        if state_bg.shutdown_token.is_cancelled() {
            return;
        }
        // Double-check L1 in case another replica/task already refreshed it fresh.
        let now = Utc::now().timestamp();
        if let Some((_, raw)) = state_bg.models_l1.get(&cache_key)
            && let Some(env) = decode_models_cache_envelope(&raw)
            && env.verified
            && now < env.fresh_until_epoch
        {
            return;
        }
        if let Some(refreshed_body) = fetch_codex_models_manifest_from_upstream(
            &state_bg,
            &group,
            client_kind,
            &headers,
            want_standard,
        )
        .await
        {
            let mc = state_bg.settings.load().models_cache.clone();
            let _ = store_verified_models_manifest(
                &state_bg,
                &cache_key,
                &refreshed_body,
                mc.ttl_seconds,
                mc.stale_while_revalidate_seconds,
            )
            .await;
            debug!(cache_key = %cache_key, "Completed SWR background refresh for Codex models manifest");
        }
    });
}

#[allow(clippy::too_many_arguments)]
async fn serve_codex_models_cached_response(
    state: &AppState,
    snap: &ApiKeyAuthSnapshot,
    req_headers: &HeaderMap,
    cache_key: &str,
    etag: &str,
    body: String,
    cache_status: &str,
    record_for_codex: bool,
) -> ApiResult<Response> {
    let resp = build_cached_json_response_precompressed(
        &state.models_encoded_l1,
        req_headers,
        etag,
        body,
        cache_status,
    )
    .await?;
    if record_for_codex
        && cache_status != "FALLBACK"
        && let Some(served_etag) = resp
            .headers()
            .get(header::ETAG)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        let policy_hash = group_policy_cache_hash(&snap.group);
        state.last_served_models_etag.insert(
            (snap.api_key_id, policy_hash),
            crate::state::LastServedModelsEtag {
                cache_key: cache_key.to_string(),
                raw_etag: etag.to_string(),
                served_rep_etag: served_etag.to_string(),
            },
        );
    }
    Ok(resp)
}

pub async fn list_models(
    State(state): State<AppState>,
    OptionalPeerAddr(peer): OptionalPeerAddr,
    OriginalUri(orig_uri): OriginalUri,
    headers: HeaderMap,
    AppQuery(q): AppQuery<ModelsQuery>,
) -> ApiResult<Response> {
    let settings = state.settings.load();
    let client_kind = check_inbound_client_gate(&headers, &settings.codex_client)?;
    let (snap, _ip) = authenticate_gateway_key(&state, &headers, peer, true).await?;

    // R2-035: Per-API-key rate limit on /v1/models (60/min) to prevent cache/upstream amplification.
    if !check_ip_rate_limit(
        &state.redis,
        "v1_models",
        &snap.api_key_id.to_string(),
        60,
        60,
    )
    .await?
    {
        return Err(
            AppError::rate_limited("MODELS_RATE_LIMITED", "Too many /v1/models requests", Some(10))
                .into(),
        );
    }

    // R2-130: `/backend-api/codex/models` defaults to Codex manifest format even without query params.
    let is_codex_path = orig_uri.path().starts_with("/backend-api/codex/models");
    let want_standard = q
        .format
        .as_deref()
        .is_some_and(|f| f.eq_ignore_ascii_case("standard"));
    let is_codex_fetch = (is_codex_path && !want_standard)
        || q.client_version.is_some()
        || q.format
            .as_deref()
            .is_some_and(|f| f.eq_ignore_ascii_case("codex"));

    if !is_codex_fetch {
        let body = serde_json::to_string(&build_standard_models_list(&snap.group))
            .map_err(|e| AppError::Internal(anyhow::anyhow!(e)))?;
        let etag = compute_etag(body.as_bytes());
        return build_cached_json_response_precompressed(
            &state.models_encoded_l1,
            &headers,
            &etag,
            body,
            "HIT",
        )
        .await;
    }

    let client_ver = sanitize_codex_client_version(
        q.client_version.as_deref(),
        &settings.codex_client.canonical_client_version,
    );
    let fmt = if want_standard { "standard" } else { "codex" };
    let cache_key = codex_manifest_cache_key(&snap.group, &client_ver, fmt);

    let record_for_codex = !want_standard;
    let now_epoch = Utc::now().timestamp();
    if let Some((etag, raw_l1)) = state.models_l1.get(&cache_key) {
        if let Some(env) = decode_models_cache_envelope(&raw_l1) {
            if env.verified && now_epoch < env.fresh_until_epoch {
                return serve_codex_models_cached_response(
                    &state,
                    &snap,
                    &headers,
                    &cache_key,
                    &env.etag,
                    env.body,
                    "HIT-L1",
                    record_for_codex,
                )
                .await;
            }
            if env.verified && now_epoch < env.stale_until_epoch {
                if state.models_sf.len() > 256 {
                    state.models_sf.retain(|_, v| Arc::strong_count(v) > 1);
                }
                let sf_lock = state
                    .models_sf
                    .entry(cache_key.clone())
                    .or_insert_with(|| Arc::new(Mutex::new(())))
                    .clone();
                if let Ok(owned_guard) = sf_lock.try_lock_owned() {
                    spawn_models_swr_refresh(
                        state.clone(),
                        owned_guard,
                        cache_key.clone(),
                        snap.group.clone(),
                        client_kind,
                        headers.clone(),
                        want_standard,
                    );
                }
                return serve_codex_models_cached_response(
                    &state,
                    &snap,
                    &headers,
                    &cache_key,
                    &env.etag,
                    env.body,
                    "STALE",
                    record_for_codex,
                )
                .await;
            }
        } else {
            return serve_codex_models_cached_response(
                &state,
                &snap,
                &headers,
                &cache_key,
                &etag,
                raw_l1,
                "HIT-L1",
                record_for_codex,
            )
            .await;
        }
    }

    if state.models_sf.len() > 256 {
        state.models_sf.retain(|_, v| Arc::strong_count(v) > 1);
    }

    let sf_lock = state
        .models_sf
        .entry(cache_key.clone())
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone();
    let sf_guard = sf_lock.lock_owned().await;

    let now_epoch = Utc::now().timestamp();
    if let Some((etag, raw_l1)) = state.models_l1.get(&cache_key) {
        if let Some(env) = decode_models_cache_envelope(&raw_l1) {
            if env.verified && now_epoch < env.fresh_until_epoch {
                return serve_codex_models_cached_response(
                    &state,
                    &snap,
                    &headers,
                    &cache_key,
                    &env.etag,
                    env.body,
                    "HIT-L1",
                    record_for_codex,
                )
                .await;
            }
            if env.verified && now_epoch < env.stale_until_epoch {
                spawn_models_swr_refresh(
                    state.clone(),
                    sf_guard,
                    cache_key.clone(),
                    snap.group.clone(),
                    client_kind,
                    headers.clone(),
                    want_standard,
                );
                return serve_codex_models_cached_response(
                    &state,
                    &snap,
                    &headers,
                    &cache_key,
                    &env.etag,
                    env.body,
                    "STALE",
                    record_for_codex,
                )
                .await;
            }
        } else {
            return serve_codex_models_cached_response(
                &state,
                &snap,
                &headers,
                &cache_key,
                &etag,
                raw_l1,
                "HIT-L1",
                record_for_codex,
            )
            .await;
        }
    }

    // R2-130 / BE-03: L2 envelope hits carry a `verified` flag and skip redundant 900KB DOM parsing;
    // legacy raw JSON entries in Redis remain backward-compatible via full validation.
    if let Ok(Some(raw_l2)) = get_models_manifest_cache(&state.redis, &cache_key).await {
        if let Some(env) = decode_models_cache_envelope(&raw_l2) {
            if env.verified && now_epoch < env.fresh_until_epoch {
                state
                    .models_l1
                    .insert(cache_key.clone(), (env.etag.clone(), raw_l2));
                spawn_prewarm_models_encoded(&state, env.etag.clone(), env.body.clone());
                return serve_codex_models_cached_response(
                    &state,
                    &snap,
                    &headers,
                    &cache_key,
                    &env.etag,
                    env.body,
                    "HIT-L2",
                    record_for_codex,
                )
                .await;
            }
            if env.verified && now_epoch < env.stale_until_epoch {
                state
                    .models_l1
                    .insert(cache_key.clone(), (env.etag.clone(), raw_l2));
                spawn_prewarm_models_encoded(&state, env.etag.clone(), env.body.clone());
                spawn_models_swr_refresh(
                    state.clone(),
                    sf_guard,
                    cache_key.clone(),
                    snap.group.clone(),
                    client_kind,
                    headers.clone(),
                    want_standard,
                );
                return serve_codex_models_cached_response(
                    &state,
                    &snap,
                    &headers,
                    &cache_key,
                    &env.etag,
                    env.body,
                    "STALE",
                    record_for_codex,
                )
                .await;
            }
        } else {
            let settings = state.settings.load();
            let valid_l2 = if want_standard {
                serde_json::from_str::<Value>(&raw_l2)
                    .ok()
                    .and_then(|v| v.get("data").and_then(|d| d.as_array()).map(|a| !a.is_empty()))
                    .unwrap_or(false)
            } else if snap.group.model_allowlist.enabled {
                serde_json::from_str::<Value>(&raw_l2)
                    .ok()
                    .and_then(|v| {
                        v.get("models").and_then(|m| m.as_array()).map(|a| {
                            a.iter().all(|item| {
                                item.as_object().is_some_and(|o| {
                                    o.get("slug")
                                        .or_else(|| o.get("id"))
                                        .and_then(|x| x.as_str())
                                        .is_some_and(|s| !s.trim().is_empty())
                                })
                            })
                        })
                    })
                    .unwrap_or(false)
            } else {
                validate_codex_manifest_health(raw_l2.as_bytes(), &settings.models_cache).is_ok()
            };
            if valid_l2 {
                let etag = compute_etag(raw_l2.as_bytes());
                let mc = &settings.models_cache;
                let fresh_until = now_epoch.saturating_add(mc.ttl_seconds as i64);
                let stale_until =
                    fresh_until.saturating_add(mc.stale_while_revalidate_seconds as i64);
                let wrapped =
                    encode_models_cache_envelope(fresh_until, stale_until, true, &etag, &raw_l2);
                state
                    .models_l1
                    .insert(cache_key.clone(), (etag.clone(), wrapped));
                spawn_prewarm_models_encoded(&state, etag.clone(), raw_l2.clone());
                return serve_codex_models_cached_response(
                    &state,
                    &snap,
                    &headers,
                    &cache_key,
                    &etag,
                    raw_l2,
                    "HIT-L2",
                    record_for_codex,
                )
                .await;
            }
        }
    }

    let fetched_body = fetch_codex_models_manifest_from_upstream(
        &state,
        &snap.group,
        client_kind,
        &headers,
        want_standard,
    )
    .await;

    let (body, etag, cache_status) = match fetched_body {
        Some(b) => {
            let mc = state.settings.load().models_cache.clone();
            let etag = store_verified_models_manifest(
                &state,
                &cache_key,
                &b,
                mc.ttl_seconds,
                mc.stale_while_revalidate_seconds,
            )
            .await;
            (b, etag, "MISS")
        }
        None => {
            let fallback_val = if want_standard {
                build_standard_models_list(&snap.group)
            } else {
                build_local_codex_fallback_manifest(&snap.group)
            };
            let fallback = serde_json::to_string(&fallback_val)
                .map_err(|e| AppError::Internal(anyhow::anyhow!(e)))?;
            let etag = compute_etag(fallback.as_bytes());
            (fallback, etag, "FALLBACK")
        }
    };

    drop(sf_guard);
    serve_codex_models_cached_response(
        &state,
        &snap,
        &headers,
        &cache_key,
        &etag,
        body,
        cache_status,
        record_for_codex,
    )
    .await
}

/// `GET /v1/models/{model}` and `GET /models/{model}` (R2-130: also falls back to PricingCatalog).
pub async fn get_single_model(
    State(state): State<AppState>,
    OptionalPeerAddr(peer): OptionalPeerAddr,
    headers: HeaderMap,
    AppPath(model_id): AppPath<String>,
) -> ApiResult<Response> {
    let settings = state.settings.load();
    let _client_kind = check_inbound_client_gate(&headers, &settings.codex_client)?;
    let (snap, _ip) = authenticate_gateway_key(&state, &headers, peer, true).await?;
    if !snap.group.model_allowlist.allows(&model_id) {
        return Err(
            AppError::not_found("MODEL_NOT_FOUND", format!("Model '{model_id}' not found")).into(),
        );
    }
    let model = find_standard_model(&snap.group, &model_id)
        .or_else(|| {
            state.pricing.list_cards().into_iter().find(|c| c.model == model_id).map(|c| {
                json!({
                    "id": c.model,
                    "object": "model",
                    "created": 1735689600,
                    "owned_by": "openai",
                    "display_name": c.model,
                })
            })
        })
        .ok_or_else(|| {
            AppError::not_found("MODEL_NOT_FOUND", format!("Model '{model_id}' not found"))
        })?;
    Ok(with_no_store_headers(Json(model).into_response()))
}

/// Strictly parse an RFC 9110 §12.4.2 qvalue (`0(\.[0-9]{0,3})?` or `1(\.0{0,3})?`) into permille `0..=1000`.
fn parse_rfc9110_qvalue(raw: &str) -> Option<u16> {
    let b = raw.as_bytes();
    if b.is_empty() || b.len() > 5 {
        return None;
    }
    match b[0] {
        b'1' => {
            if b.len() == 1 {
                return Some(1000);
            }
            if b[1] != b'.' || b[2..].iter().any(|&c| c != b'0') {
                return None;
            }
            Some(1000)
        }
        b'0' => {
            if b.len() == 1 {
                return Some(0);
            }
            if b[1] != b'.' {
                return None;
            }
            let frac = &b[2..];
            if frac.iter().any(|c| !c.is_ascii_digit()) {
                return None;
            }
            let mut mult = 100u16;
            let mut acc = 0u16;
            for &d in frac {
                acc += u16::from(d - b'0') * mult;
                mult /= 10;
            }
            Some(acc)
        }
        _ => None,
    }
}

fn negotiate_precompressed_encoding(headers: &HeaderMap) -> Option<&'static str> {
    let mut q_br: Option<u16> = None;
    let mut q_zstd: Option<u16> = None;
    let mut q_gzip: Option<u16> = None;
    let mut q_identity: Option<u16> = None;
    let mut q_star: Option<u16> = None;
    let merge_q = |slot: &mut Option<u16>, q: u16| {
        *slot = Some(slot.map_or(q, |prev| prev.max(q)));
    };

    for val in headers.get_all(header::ACCEPT_ENCODING) {
        let Ok(raw) = val.to_str() else { continue };
        for part in raw.split(',') {
            let mut segs = part.split(';');
            let coding = segs.next().unwrap_or("").trim().to_ascii_lowercase();
            if coding.is_empty() {
                continue;
            }
            let mut q: u16 = 1000;
            let mut valid = true;
            for param in segs {
                let p = param.trim();
                if p.is_empty() {
                    continue;
                }
                if let Some((k, v)) = p.split_once('=')
                    && k.trim().eq_ignore_ascii_case("q")
                {
                    match parse_rfc9110_qvalue(v.trim()) {
                        Some(parsed) => q = parsed,
                        None => valid = false,
                    }
                }
            }
            if !valid {
                continue;
            }
            match coding.as_str() {
                "br" => merge_q(&mut q_br, q),
                "zstd" => merge_q(&mut q_zstd, q),
                "gzip" | "x-gzip" => merge_q(&mut q_gzip, q),
                "identity" => merge_q(&mut q_identity, q),
                "*" => merge_q(&mut q_star, q),
                _ => {}
            }
        }
    }

    let eff = |specific: Option<u16>| specific.or(q_star).unwrap_or(0);
    let candidates = [
        ("br", eff(q_br)),
        ("zstd", eff(q_zstd)),
        ("gzip", eff(q_gzip)),
    ];
    let (best_name, best_q) = candidates
        .into_iter()
        .filter(|(_, q)| *q > 0)
        .max_by(|(a_name, a_q), (b_name, b_q)| {
            a_q.cmp(b_q).then_with(|| {
                let rank = |n: &str| match n {
                    "br" => 3,
                    "zstd" => 2,
                    "gzip" => 1,
                    _ => 0,
                };
                rank(a_name).cmp(&rank(b_name))
            })
        })?;
    if let Some(id_q) = q_identity.or(q_star)
        && id_q > best_q
    {
        return None;
    }
    Some(best_name)
}

fn encode_models_body_sync(raw: &[u8], encoding: &'static str) -> Option<Bytes> {
    use std::io::Write as _;
    let compressed = match encoding {
        "br" => {
            let mut out = Vec::with_capacity(raw.len() / 6);
            let mut writer = brotli::CompressorWriter::new(&mut out, 4096, 4, 22);
            writer.write_all(raw).ok()?;
            writer.flush().ok()?;
            drop(writer);
            out
        }
        "gzip" => {
            let mut encoder =
                flate2::write::GzEncoder::new(Vec::with_capacity(raw.len() / 5), flate2::Compression::new(6));
            encoder.write_all(raw).ok()?;
            encoder.finish().ok()?
        }
        "zstd" => zstd::stream::encode_all(raw, 1).ok()?,
        _ => return None,
    };
    if compressed.len() < raw.len() {
        Some(Bytes::from(compressed))
    } else {
        None
    }
}

fn headers_match_if_none_match(req_headers: &HeaderMap, current_etag: &str) -> bool {
    req_headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .any(|v| v.to_str().is_ok_and(|inm| etag_matches_if_none_match(inm, current_etag)))
}

async fn build_cached_json_response_precompressed(
    encoded_cache: &moka::future::Cache<(String, &'static str), Option<Bytes>>,
    req_headers: &HeaderMap,
    etag: &str,
    body: String,
    cache_status: &str,
) -> ApiResult<Response> {
    if body.len() >= PRECOMPRESS_MIN_BYTES
        && let Some(encoding) = negotiate_precompressed_encoding(req_headers)
    {
        let key = (etag.to_string(), encoding);
        let raw_bytes = Bytes::from(body.into_bytes());
        let raw_for_worker = raw_bytes.clone();
        // Moka future::Cache::try_get_with provides lock-free per-(etag, encoding) singleflight
        // coalescing while refusing to negatively cache transient `spawn_blocking` JoinErrors.
        let compressed_opt = encoded_cache
            .try_get_with(key, async move {
                tokio::task::spawn_blocking(move || {
                    encode_models_body_sync(&raw_for_worker, encoding)
                })
                .await
            })
            .await
            .ok()
            .flatten();

        let actual_encoding = compressed_opt.as_ref().map(|_| encoding);
        let rep_etag = representation_etag(etag, actual_encoding);

        if headers_match_if_none_match(req_headers, &rep_etag) {
            return Ok(Response::builder()
                .status(StatusCode::NOT_MODIFIED)
                .header(header::ETAG, &rep_etag)
                .header("x-models-etag", etag)
                .header(header::CACHE_CONTROL, "private, no-store")
                .header(header::VARY, "Authorization, x-api-key, Accept-Encoding")
                .header("X-Cache-Status", cache_status)
                .body(Body::empty())
                .map_err(|e| AppError::Internal(anyhow::anyhow!(e)))?);
        }

        if let Some(compressed) = compressed_opt {
            return Ok(Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::CONTENT_ENCODING, encoding)
                .header(header::ETAG, &rep_etag)
                .header("x-models-etag", etag)
                .header(header::CACHE_CONTROL, "private, no-store")
                .header(header::VARY, "Authorization, x-api-key, Accept-Encoding")
                .header("X-Cache-Status", cache_status)
                .body(Body::from(compressed))
                .map_err(|e| AppError::Internal(anyhow::anyhow!(e)))?);
        }

        return Ok(Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ETAG, &rep_etag)
            .header("x-models-etag", etag)
            .header(header::CACHE_CONTROL, "private, no-store")
            .header(header::VARY, "Authorization, x-api-key, Accept-Encoding")
            .header("X-Cache-Status", cache_status)
            .body(Body::from(raw_bytes))
            .map_err(|e| AppError::Internal(anyhow::anyhow!(e)))?);
    }

    build_cached_json_response(req_headers, etag, body, cache_status)
}

fn build_cached_json_response(
    req_headers: &HeaderMap,
    etag: &str,
    body: String,
    cache_status: &str,
) -> ApiResult<Response> {
    // R2-130 / R2-200: Weak/multi ETag matching across all `If-None-Match` headers + consistent `Vary`.
    if headers_match_if_none_match(req_headers, etag) {
        return Ok(Response::builder()
            .status(StatusCode::NOT_MODIFIED)
            .header(header::ETAG, etag)
            .header("x-models-etag", etag)
            .header(header::CACHE_CONTROL, "private, no-store")
            .header(header::VARY, "Authorization, x-api-key, Accept-Encoding")
            .header("X-Cache-Status", cache_status)
            .body(Body::empty())
            .map_err(|e| AppError::Internal(anyhow::anyhow!(e)))?);
    }
    Ok(Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ETAG, etag)
        .header("x-models-etag", etag)
        .header(header::CACHE_CONTROL, "private, no-store")
        .header(header::VARY, "Authorization, x-api-key, Accept-Encoding")
        .header("X-Cache-Status", cache_status)
        .body(Body::from(body))
        .map_err(|e| AppError::Internal(anyhow::anyhow!(e)))?)
}

// =============================================================================
// 5. Embeddings, Images, Alpha Search & Anthropic Messages Bridge
// =============================================================================

pub async fn embeddings(
    State(state): State<AppState>,
    OptionalPeerAddr(peer): OptionalPeerAddr,
    headers: HeaderMap,
    GatewayBytes(raw_body): GatewayBytes,
) -> ApiResult<Response> {
    proxy_apikey_json_endpoint(
        state,
        peer,
        headers,
        raw_body,
        "/v1/embeddings",
        "/v1/embeddings",
        true,
        false,
    )
    .await
}

pub async fn images_generations(
    State(state): State<AppState>,
    OptionalPeerAddr(peer): OptionalPeerAddr,
    headers: HeaderMap,
    GatewayBytes(raw_body): GatewayBytes,
) -> ApiResult<Response> {
    proxy_apikey_json_endpoint(
        state,
        peer,
        headers,
        raw_body,
        "/v1/images/generations",
        "/v1/images/generations",
        true,
        true,
    )
    .await
}

pub async fn images_edits(
    State(state): State<AppState>,
    OptionalPeerAddr(peer): OptionalPeerAddr,
    headers: HeaderMap,
    GatewayBytes(raw_body): GatewayBytes,
) -> ApiResult<Response> {
    proxy_apikey_json_endpoint(
        state,
        peer,
        headers,
        raw_body,
        "/v1/images/edits",
        "/v1/images/edits",
        true,
        true,
    )
    .await
}

pub async fn alpha_search(
    State(state): State<AppState>,
    OptionalPeerAddr(peer): OptionalPeerAddr,
    headers: HeaderMap,
    GatewayBytes(raw_body): GatewayBytes,
) -> ApiResult<Response> {
    let settings = state.settings.load();
    let client_kind = check_inbound_client_gate(&headers, &settings.codex_client)?;
    let (snap, client_ip) = authenticate_gateway_key(&state, &headers, peer, true).await?;
    if !snap.group.allow_alpha_search {
        return Err(AppError::forbidden(
            "ALPHA_SEARCH_DISABLED",
            "Codex alpha search is disabled for this routing group",
        )
        .into());
    }
    let (raw_body, mut body_permit) =
        decode_inbound_request_body(&state, &headers, raw_body).await?;
    // R2-240: Validate inbound JSON strictly before scheduling/dispatching.
    let parsed_search = parse_unique_json_object(&raw_body)?;
    let canonical_body = Bytes::from(
        serde_json::to_vec(&parsed_search)
            .map_err(|e| AppError::Internal(anyhow::anyhow!(e)))?,
    );

    let started = Instant::now();
    let req_id = format!("src_{}", Uuid::now_v7().simple());
    let est_micros = decimal_usd_to_micros(snap.group.web_search_price_per_call)
        .unwrap_or(10_000)
        .max(10_000);
    let (mut guard, sticky_aid, _) = match admit_with_rehydration(
        &state,
        &snap,
        &req_id,
        est_micros,
        None,
        None,
    )
    .await
    {
        Ok(x) => x,
        Err(e) => {
            record_local_429_if_needed(
                &state,
                &req_id,
                &snap,
                Some("codex-alpha-search"),
                "/v1/alpha/search",
                &e,
                started,
                &client_ip,
                &headers,
            );
            return Err(e.into());
        }
    };
    let is_codex_client = matches!(client_kind, InboundClientKind::CodexOfficial);

    let mut excluded: HashSet<i64> = HashSet::new();
    let mut refreshed: HashSet<i64> = HashSet::new();
    let mut last_codex_gate_err: Option<AppError> = None;
    let mut last_fail_acc: Option<i64> = None;
    let mut last_fail_px: Option<i64> = None;
    let mut last_fail_status: Option<i32> = None;
    let mut max_retry_after: Option<u64> = None;
    let mut dispatched_hops: u32 = 0;
    let mut all_hops_capacity_shed = true;

    for attempt in 0..2 {
        guard.release_current_account().await;
        let mut sched = match state
            .scheduler
            .select_and_acquire(
                &ScheduleRequest {
                    req_id: req_id.clone(),
                    group_id: snap.group.id,
                    model: "codex-alpha-search".into(),
                    require_oauth_only: true,
                    require_apikey_only: false,
                    exclude_free_plan: false,
                    exclude_codex_cli_only_oauth: !is_codex_client,
                    sticky_account_id: sticky_aid,
                    response_account_id: None,
                    excluded_accounts: excluded.clone(),
                },
                &settings.scheduler,
                &settings.quota_auto_pause,
            )
            .await
        {
            Ok(s) => s,
            Err(e) => {
                if attempt == 0 {
                    guard.rollback_rpm_on_pre_dispatch_failure().await;
                }
                let final_err = if let Some(gate_err) = last_codex_gate_err {
                    gate_err
                } else if attempt > 0 && dispatched_hops > 0 && all_hops_capacity_shed {
                    AppError::upstream_service_unavailable(
                        "UPSTREAM_CAPACITY_SHED",
                        "Upstream temporarily shed request capacity",
                        ErrorCategory::CapacityShed,
                        None,
                    )
                } else {
                    e
                };
                record_gateway_error(
                    &state,
                    &req_id,
                    &snap,
                    last_fail_acc,
                    last_fail_px,
                    Some("codex-alpha-search"),
                    "/v1/alpha/search",
                    &final_err,
                    last_fail_status,
                    started,
                    &client_ip,
                    &headers,
                );
                // R2-240: Explicit synchronous settlement on scheduling failure.
                guard.settle_now(0).await;
                return Err(final_err.into());
            }
        };
        guard.set_account_from_scheduled(&mut sched);
        let acc = &sched.account;
        if let Err(err) = check_codex_client_gate(client_kind, acc, &settings.codex_client) {
            excluded.insert(acc.id);
            last_codex_gate_err = Some(err);
            continue;
        }
        // R2-149: Verify non-empty OAuth access_token before sending.
        let Some(token) = acc
            .credentials
            .get("access_token")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            excluded.insert(acc.id);
            continue;
        };

        // R2-062 / CODE P1-3: Attach canonical Codex headers (`version`, `originator`, `User-Agent`)
        // + chatgpt-account-id + fingerprint headers.
        let mut extra_hdrs: Vec<(String, String)> = build_codex_oauth_client_headers_for_profile(
            Some(&settings.codex_client),
            resolve_account_os_profile(acc).as_deref(),
        )
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
        if let Some(cid) = acc
            .credentials
            .get("chatgpt_account_id")
            .and_then(|v| v.as_str())
            && !cid.is_empty()
        {
            extra_hdrs.push(("chatgpt-account-id".into(), cid.to_string()));
        }
        if let Some(fp) = resolve_codex_fingerprint_ids(
            acc,
            &headers,
            &settings.codex_client.default_fingerprint_mode,
        ) {
            apply_fingerprint_headers(&mut extra_hdrs, &fp);
        }

        let alpha_search_url = state
            .test_upstream_overrides
            .codex_alpha_search_url
            .as_deref()
            .unwrap_or(CHATGPT_ALPHA_SEARCH_URL)
            .to_string();

        let alpha_cookie_scope = build_session_cookie_affinity_scope(snap.api_key_id, None);
        let (resp, used_px_id) = match send_upstream_with_proxy_failover(
            &state,
            acc,
            true,
            sched.proxy.as_deref(),
            sched.backup_proxy.as_deref(),
            &alpha_search_url,
            token,
            &extra_hdrs,
            canonical_body.clone(),
            false,
            std::time::Duration::from_secs(60),
            Some(&alpha_cookie_scope),
        )
        .await
        {
            Ok(pair) => pair,
            Err((e, is_timeout, px_id)) => {
                dispatched_hops = dispatched_hops.saturating_add(1);
                all_hops_capacity_shed = false;
                last_fail_acc = Some(acc.id);
                last_fail_px = px_id;
                state.ewma.record_error(acc.id);
                state
                    .ewma
                    .record_model_transient_failure(acc.id, "codex-alpha-search");
                let hop_err = if is_timeout {
                    AppError::gateway_timeout(
                        "ALPHA_SEARCH_TIMEOUT",
                        "Upstream alpha search timed out",
                    )
                } else {
                    AppError::service_unavailable(
                        ErrorPhase::Upstream,
                        "ALPHA_SEARCH_TRANSPORT_ERROR",
                        "Upstream alpha search transport error",
                        Some(settings.cooldowns.reachability_cooldown_seconds),
                    )
                };
                record_gateway_retry_error(
                    &state,
                    &req_id,
                    &snap,
                    Some(acc.id),
                    px_id,
                    Some("codex-alpha-search"),
                    "/v1/alpha/search",
                    &hop_err,
                    None,
                    started,
                    &client_ip,
                    &headers,
                );
                let _ = set_account_temp_unschedulable(
                    &state.db,
                    acc.id,
                    Utc::now()
                        + Duration::seconds(settings.cooldowns.reachability_cooldown_seconds as i64),
                    &format!("alpha_search transport: {}", e.chars().take(120).collect::<String>()),
                )
                .await;
                excluded.insert(acc.id);
                state.trigger_scheduler_reload_and_broadcast();
                continue;
            }
        };

        let status = StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
        let up_headers = resp.headers().clone();
        if !status.is_success() {
            let code_u16 = status.as_u16();
            last_fail_acc = Some(acc.id);
            last_fail_px = used_px_id;
            last_fail_status = Some(code_u16 as i32);
            let bytes = read_response_bytes_bounded_tracked(
                resp,
                MAX_ERROR_BODY_BYTES,
                std::time::Duration::from_secs(10),
                &state.http_pool,
                acc.id,
                used_px_id,
                Some(&settings.cooldowns),
            )
            .await
            .unwrap_or_default();
            let err_text = String::from_utf8_lossy(&bytes);
            let action = classify_upstream_error(code_u16, &up_headers, &err_text);
            let should_failover = match &action {
                UpstreamErrorAction::AccountDeactivated { snippet } => {
                    let _ = set_account_error(
                        &state.db,
                        acc.id,
                        &format!("Account deactivated: {snippet}"),
                    )
                    .await;
                    state.ewma.record_error(acc.id);
                    true
                }
                UpstreamErrorAction::ForbiddenAccount {
                    cooldown_secs,
                    snippet,
                } => {
                    let f403_cnt = state.ewma.record_forbidden_403(acc.id);
                    if f403_cnt >= 3 {
                        let _ = set_account_error(
                            &state.db,
                            acc.id,
                            &format!("Repeated 403 forbidden ({f403_cnt}x): {snippet}"),
                        )
                        .await;
                    } else {
                        max_retry_after = Some(max_retry_after.unwrap_or(0).max(*cooldown_secs));
                        let _ = set_account_temp_unschedulable(
                            &state.db,
                            acc.id,
                            Utc::now() + Duration::seconds(*cooldown_secs as i64),
                            &format!("alpha_search 403: {snippet}"),
                        )
                        .await;
                    }
                    state.ewma.record_error(acc.id);
                    true
                }
                UpstreamErrorAction::IpNotAuthorized {
                    cooldown_secs,
                    snippet,
                } => {
                    if let Some(pid) = used_px_id {
                        state
                            .ewma
                            .record_proxy_waf_cooldown(pid, (*cooldown_secs).min(180));
                    }
                    max_retry_after = Some(max_retry_after.unwrap_or(0).max(*cooldown_secs));
                    let _ = set_account_temp_unschedulable(
                        &state.db,
                        acc.id,
                        Utc::now() + Duration::seconds(*cooldown_secs as i64),
                        &format!("alpha_search 403: {snippet}"),
                    )
                    .await;
                    state.ewma.record_error(acc.id);
                    true
                }
                UpstreamErrorAction::CloudflareHtml403 { cooldown_secs } => {
                    if let Some(pid) = used_px_id {
                        state
                            .ewma
                            .record_proxy_waf_cooldown(pid, (*cooldown_secs).min(180));
                    }
                    max_retry_after = Some(max_retry_after.unwrap_or(0).max(*cooldown_secs));
                    let _ = set_account_temp_unschedulable(
                        &state.db,
                        acc.id,
                        Utc::now() + Duration::seconds(*cooldown_secs as i64),
                        "cloudflare_html_403",
                    )
                    .await;
                    true
                }
                UpstreamErrorAction::UsageLimitOrQuota { retry_after_secs } => {
                    let ra = retry_after_secs
                        .unwrap_or(settings.cooldowns.rate_limit_429_default_seconds)
                        .min(settings.cooldowns.retry_after_max_seconds);
                    max_retry_after = Some(max_retry_after.unwrap_or(0).max(ra));
                    let _ = set_account_rate_limited(
                        &state.db,
                        acc.id,
                        Utc::now() + Duration::seconds(ra as i64),
                    )
                    .await;
                    state.ewma.record_error(acc.id);
                    true
                }
                UpstreamErrorAction::CapacityShed { .. } => true,
                UpstreamErrorAction::ServerOverloaded { retry_after_secs } => {
                    let _ = state.ewma.record_overload(acc.id);
                    let backoff = state.ewma.get(acc.id).overload_backoff_seconds(
                        settings.cooldowns.overload_529_default_seconds,
                        settings.cooldowns.retry_after_max_seconds,
                    );
                    let cd = retry_after_secs
                        .unwrap_or(backoff)
                        .max(backoff)
                        .min(settings.cooldowns.retry_after_max_seconds);
                    max_retry_after = Some(max_retry_after.unwrap_or(0).max(cd));
                    let _ = set_account_overload(
                        &state.db,
                        acc.id,
                        Utc::now() + Duration::seconds(cd as i64),
                    )
                    .await;
                    true
                }
                UpstreamErrorAction::OAuthTokenInvalid {
                    missing_scope,
                    snippet,
                } => {
                    // R2-062: Trigger detached OAuth refresh on 401!
                    if *missing_scope {
                        let _ = set_account_error(
                            &state.db,
                            acc.id,
                            &format!("OAuth missing scope: {snippet}"),
                        )
                        .await;
                    } else if refreshed.insert(acc.id) {
                        match state.refresh_and_persist_oauth_token(acc.id).await {
                            OAuthRefreshOutcome::Refreshed(_) => {
                                continue;
                            }
                            OAuthRefreshOutcome::PermanentlyRejected(reason) => {
                                let _ = set_account_error(
                                    &state.db,
                                    acc.id,
                                    &format!("OAuth refresh rejected: {reason}"),
                                )
                                .await;
                            }
                            OAuthRefreshOutcome::InProgressOrTransient(reason) => {
                                let _ = set_account_temp_unschedulable(
                                    &state.db,
                                    acc.id,
                                    Utc::now() + Duration::seconds(30),
                                    &format!("oauth_transient: {reason}"),
                                )
                                .await;
                            }
                        }
                    } else {
                        let _ = set_account_error(
                            &state.db,
                            acc.id,
                            &format!("OAuth token still invalid after refresh: {snippet}"),
                        )
                        .await;
                    }
                    state.ewma.record_error(acc.id);
                    true
                }
                _ => false,
            };
            if should_failover {
                dispatched_hops = dispatched_hops.saturating_add(1);
                if !matches!(action, UpstreamErrorAction::CapacityShed { .. }) {
                    all_hops_capacity_shed = false;
                }
                let hop_err = retry_app_err_for_upstream_action(code_u16, &action, &err_text);
                record_gateway_retry_error(
                    &state,
                    &req_id,
                    &snap,
                    Some(acc.id),
                    used_px_id,
                    Some("codex-alpha-search"),
                    "/v1/alpha/search",
                    &hop_err,
                    Some(code_u16 as i32),
                    started,
                    &client_ip,
                    &headers,
                );
                if !matches!(action, UpstreamErrorAction::CapacityShed { .. }) {
                    state.trigger_scheduler_reload_and_broadcast();
                }
                excluded.insert(acc.id);
                continue;
            }
            let is_client_policy = matches!(
                action,
                UpstreamErrorAction::ClientOrPolicyError
                    | UpstreamErrorAction::InvalidEncryptedContent
            );
            let app_err = AppError::Api {
                status: code_u16,
                code: "UPSTREAM_ERROR".into(),
                error_type: if is_client_policy {
                    "invalid_request_error".into()
                } else {
                    "upstream_error".into()
                },
                message: sanitize_upstream_error_message(&err_text, code_u16),
                phase: if is_client_policy {
                    ErrorPhase::Client
                } else {
                    ErrorPhase::Upstream
                },
                category: classify_client_4xx_category(code_u16, &err_text),
                retry_after: None,
            };
            record_gateway_error_inner(
                &state,
                &req_id,
                &snap,
                Some(acc.id),
                used_px_id,
                Some("codex-alpha-search"),
                "/v1/alpha/search",
                &app_err,
                Some(code_u16 as i32),
                started,
                &client_ip,
                &headers,
                !is_client_policy,
                if is_client_policy {
                    GatewayErrorLogKind::TerminalNonSlaClient
                } else {
                    GatewayErrorLogKind::TerminalSla
                },
            );
            guard.settle_now(0).await;
            return Err(app_err.into());
        }
        drop(body_permit.take());

        // R2-186 / R2-122: Decouple response body reading & billing in bg_tasks, and reject empty/corrupt JSON!
        let state_bg = state.clone();
        let snap_bg = snap.clone();
        let acc_bg = acc.clone();
        let req_id_bg = req_id.clone();
        let client_ip_bg = client_ip.clone();
        let hdrs_bg = headers.clone();
        let handle = state.bg_tasks.spawn(async move {
            let cooldowns_bg = state_bg.settings.load().cooldowns.clone();
            let bytes = match read_response_bytes_bounded_tracked(
                resp,
                MAX_NON_STREAM_RESPONSE_BYTES,
                std::time::Duration::from_secs(60),
                &state_bg.http_pool,
                acc_bg.id,
                used_px_id,
                Some(&cooldowns_bg),
            )
            .await
            {
                Ok(b) if !b.is_empty() && serde_json::from_slice::<Value>(&b).is_ok() => b,
                Ok(_) => {
                    let err = AppError::bad_gateway(
                        "UPSTREAM_INVALID_JSON",
                        "Upstream alpha search returned empty or invalid JSON",
                    );
                    state_bg.ewma.record_error(acc_bg.id);
                    record_gateway_error(
                        &state_bg,
                        &req_id_bg,
                        &snap_bg,
                        Some(acc_bg.id),
                        used_px_id,
                        Some("codex-alpha-search"),
                        "/v1/alpha/search",
                        &err,
                        Some(502),
                        started,
                        &client_ip_bg,
                        &hdrs_bg,
                    );
                    guard.settle_now(0).await;
                    return Err(err);
                }
                Err(err) => {
                    state_bg.ewma.record_error(acc_bg.id);
                    record_gateway_error(
                        &state_bg,
                        &req_id_bg,
                        &snap_bg,
                        Some(acc_bg.id),
                        used_px_id,
                        Some("codex-alpha-search"),
                        "/v1/alpha/search",
                        &err,
                        Some(502),
                        started,
                        &client_ip_bg,
                        &hdrs_bg,
                    );
                    guard.settle_now(0).await;
                    return Err(err);
                }
            };

            let now = Utc::now();
            let peak = evaluate_peak_multiplier(&snap_bg.group, now, state_bg.cfg.timezone)
                .max(rust_decimal::Decimal::ZERO);
            let eff_mult = (snap_bg.group.rate_multiplier.max(rust_decimal::Decimal::ZERO) * peak)
                .round_dp_with_strategy(8, rust_decimal::RoundingStrategy::MidpointAwayFromZero);
            let base_cost = snap_bg
                .group
                .web_search_price_per_call
                .max(rust_decimal::Decimal::ZERO);
            let actual_cost = (base_cost * eff_mult)
                .round_dp_with_strategy(8, rust_decimal::RoundingStrategy::MidpointAwayFromZero);
            let account_cost = (base_cost * acc_bg.rate_multiplier.max(rust_decimal::Decimal::ZERO))
                .round_dp_with_strategy(8, rust_decimal::RoundingStrategy::MidpointAwayFromZero);
            let call_cost_micros = decimal_usd_to_micros(actual_cost).unwrap_or(0);
            state_bg.ewma.record_success_no_ttft(acc_bg.id);
            state_bg
                .ewma
                .record_model_success(acc_bg.id, "codex-alpha-search");
            if let Some(pid) = used_px_id {
                state_bg.ewma.record_proxy_success(pid);
            }

            let ev = UsageSettlementEvent {
                id: Uuid::now_v7(),
                request_id: req_id_bg,
                upstream_request_id: None,
                session_id: None,
                user_id: snap_bg.user_id,
                team_id: snap_bg.team_id,
                api_key_id: snap_bg.api_key_id,
                account_id: acc_bg.id,
                group_id: snap_bg.group.id,
                model: "codex-alpha-search".into(),
                requested_model: "codex-alpha-search".into(),
                upstream_model: "codex-alpha-search".into(),
                inbound_endpoint: "/v1/alpha/search".into(),
                upstream_endpoint: alpha_search_url,
                stream: false,
                openai_ws_mode: None,
                service_tier: None,
                reasoning_effort: None,
                input_tokens: 0,
                output_tokens: 0,
                cache_read_tokens: 0,
                cache_creation_tokens: 0,
                input_cost: rust_decimal::Decimal::ZERO,
                output_cost: base_cost,
                cache_read_cost: rust_decimal::Decimal::ZERO,
                cache_creation_cost: rust_decimal::Decimal::ZERO,
                total_cost: base_cost,
                actual_cost,
                account_cost,
                rate_multiplier: eff_mult,
                long_context_applied: false,
                duration_ms: started.elapsed().as_millis() as i32,
                first_token_ms: None, // R2-261: Non-streaming endpoint has no TTFT
                user_agent: hdrs_bg
                    .get(header::USER_AGENT)
                    .and_then(|v| v.to_str().ok())
                    .map(ToString::to_string),
                ip_address: Some(client_ip_bg),
                admitted_at: Some(now),
                settled_at: now,
                today_midnight_epoch: 0,
                week_monday_midnight_epoch: 0,
            };
            guard.settle_now_with_usage(call_cost_micros, Some(ev)).await;
            Ok(with_no_store_headers(
                (status, [(header::CONTENT_TYPE, "application/json")], bytes).into_response(),
            ))
        });

        return match handle.await {
            Ok(Ok(resp)) => Ok(resp),
            Ok(Err(e)) => Err(e.into()),
            Err(e) => Err(AppError::Internal(anyhow::anyhow!("alpha_search task join: {e}")).into()),
        };
    }

    let err = if let Some(gate_err) = last_codex_gate_err {
        gate_err
    } else if dispatched_hops > 0 && all_hops_capacity_shed {
        AppError::upstream_service_unavailable(
            "UPSTREAM_CAPACITY_SHED",
            "Upstream temporarily shed request capacity",
            ErrorCategory::CapacityShed,
            None,
        )
    } else {
        AppError::service_unavailable(
            ErrorPhase::Upstream,
            "ALPHA_SEARCH_UNAVAILABLE",
            "All candidate accounts failed for alpha search",
            Some(max_retry_after.unwrap_or(5).clamp(1, 300)),
        )
    };
    record_gateway_error(
        &state,
        &req_id,
        &snap,
        last_fail_acc,
        last_fail_px,
        Some("codex-alpha-search"),
        "/v1/alpha/search",
        &err,
        last_fail_status,
        started,
        &client_ip,
        &headers,
    );
    guard.settle_now(0).await;
    Err(err.into())
}

pub async fn anthropic_messages() -> ApiResult<Response> {
    Err(AppError::forbidden(
        "CLIENT_NOT_ALLOWED",
        "Only Codex CLI and OpenAI SDK clients are allowed",
    )
    .into())
}

pub async fn anthropic_count_tokens() -> ApiResult<Json<Value>> {
    Err(AppError::forbidden(
        "CLIENT_NOT_ALLOWED",
        "Only Codex CLI and OpenAI SDK clients are allowed",
    )
    .into())
}

/// RFC 7578 multipart/form-data parser using `multer` handling case-insensitive `BOUNDARY=`
/// and LF/CRLF variants; fails closed with 400 on malformed Content-Type or body (R2-031, R2-131).
async fn extract_image_request_params(
    headers: &HeaderMap,
    raw_body: Bytes,
) -> Result<(String, Option<String>, usize, Option<Value>), AppError> {
    let ct = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .trim();
    let ct_lower = ct.to_ascii_lowercase();

    if ct_lower.is_empty() || ct_lower.starts_with("application/json") {
        let v = parse_unique_json_object(&raw_body)?;
        let model = v
            .get("model")
            .and_then(|m| m.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("gpt-image-1")
            .to_string();
        reject_nul_bytes("model", &model)?;
        let size = v
            .get("size")
            .and_then(|s| s.as_str())
            .map(|s| s.trim().to_string());
        let n = v
            .get("n")
            .and_then(|n| n.as_u64())
            .unwrap_or(1)
            .clamp(1, 10) as usize;
        return Ok((model, size, n, Some(v)));
    }

    if ct_lower.starts_with("multipart/form-data") {
        let boundary = multer::parse_boundary(ct).map_err(|_| {
            AppError::bad_request(
                "INVALID_MULTIPART",
                "Invalid or missing multipart/form-data boundary",
            )
        })?;
        let stream = futures_util::stream::once(async move { Ok::<Bytes, std::io::Error>(raw_body) });
        let mut mp = multer::Multipart::new(stream, boundary);
        let mut model: Option<String> = None;
        let mut size: Option<String> = None;
        let mut n: usize = 1;
        while let Some(field) = mp.next_field().await.map_err(|_| {
            AppError::bad_request("INVALID_MULTIPART", "Malformed multipart/form-data payload")
        })? {
            let name = field.name().unwrap_or("").to_ascii_lowercase();
            match name.as_str() {
                "model" => {
                    if let Ok(txt) = field.text().await {
                        let t = txt.trim();
                        if !t.is_empty() && t.len() <= 128 {
                            reject_nul_bytes("model", t)?;
                            model = Some(t.to_string());
                        }
                    }
                }
                "size" => {
                    if let Ok(txt) = field.text().await {
                        let t = txt.trim();
                        if !t.is_empty() && t.len() <= 64 {
                            size = Some(t.to_string());
                        }
                    }
                }
                "n" => {
                    if let Ok(txt) = field.text().await
                        && let Ok(parsed_n) = txt.trim().parse::<usize>()
                    {
                        n = parsed_n.clamp(1, 10);
                    }
                }
                _ => {
                    // Drain binary/other parts cleanly to ensure structural validity
                    let _ = field.bytes().await;
                }
            }
        }
        return Ok((model.unwrap_or_else(|| "gpt-image-1".into()), size, n, None));
    }

    Err(AppError::bad_request(
        "UNSUPPORTED_CONTENT_TYPE",
        "Image endpoints require application/json or multipart/form-data",
    ))
}

fn select_image_unit_price(
    group: &apicloud_core::domain::GroupSnapshot,
    size: Option<&str>,
) -> rust_decimal::Decimal {
    let raw_price = match size.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        // R2-131: Explicit policy for `size: "auto"` (uses 2K tier when configured, else 1K)
        Some("auto") => {
            if group.image_price_2k > rust_decimal::Decimal::ZERO {
                group.image_price_2k
            } else {
                group.image_price_1k
            }
        }
        _ => {
            let max_dim = size
                .and_then(|s| {
                    s.split(['x', 'X'])
                        .filter_map(|p| p.trim().parse::<u32>().ok())
                        .max()
                })
                .unwrap_or(1024);
            if max_dim > 2048 {
                group.image_price_4k
            } else if max_dim > 1024 {
                group.image_price_2k
            } else {
                group.image_price_1k
            }
        }
    };
    // R2-131: Fallback to sensible non-zero default ($0.04/image) when group price tier is 0
    // so image models without output token pricing never silently bill $0!
    if raw_price > rust_decimal::Decimal::ZERO {
        raw_price
    } else {
        rust_decimal::Decimal::new(4, 2)
    }
}

fn sanitize_multipart_header_token(raw: &str) -> String {
    raw.chars()
        .filter(|&c| c != '\r' && c != '\n' && c != '\0')
        .map(|c| match c {
            '"' => '\'',
            '\\' => '_',
            other => other,
        })
        .collect()
}

/// Losslessly rewrite the `model` text part in a `multipart/form-data` payload while preserving
/// all binary image parts, filenames, and part Content-Types (BE-16).
async fn rewrite_multipart_model_field(
    content_type: &str,
    raw_body: Bytes,
    upstream_model: &str,
) -> Result<(String, Bytes), AppError> {
    let boundary = multer::parse_boundary(content_type).map_err(|_| {
        AppError::bad_request(
            "INVALID_MULTIPART",
            "Invalid or missing multipart/form-data boundary",
        )
    })?;
    let stream = futures_util::stream::once(async move { Ok::<Bytes, std::io::Error>(raw_body) });
    let mut mp = multer::Multipart::new(stream, boundary);

    struct MultipartPart {
        name: Option<String>,
        file_name: Option<String>,
        content_type: Option<String>,
        data: Bytes,
    }

    let mut parts: Vec<MultipartPart> = Vec::new();
    let mut replaced_model = false;
    while let Some(field) = mp.next_field().await.map_err(|_| {
        AppError::bad_request("INVALID_MULTIPART", "Malformed multipart/form-data payload")
    })? {
        let name = field.name().map(ToString::to_string);
        let file_name = field.file_name().map(ToString::to_string);
        let part_ct = field.content_type().map(|m| m.to_string());
        let data = field.bytes().await.map_err(|_| {
            AppError::bad_request("INVALID_MULTIPART", "Failed to read multipart field bytes")
        })?;
        if name.as_deref().is_some_and(|n| n.eq_ignore_ascii_case("model")) {
            parts.push(MultipartPart {
                name,
                file_name: None,
                content_type: None,
                data: Bytes::from(upstream_model.as_bytes().to_vec()),
            });
            replaced_model = true;
        } else {
            parts.push(MultipartPart {
                name,
                file_name,
                content_type: part_ct,
                data,
            });
        }
    }
    if !replaced_model {
        parts.push(MultipartPart {
            name: Some("model".to_string()),
            file_name: None,
            content_type: None,
            data: Bytes::from(upstream_model.as_bytes().to_vec()),
        });
    }

    // Nit-1: Regenerate fresh 44-byte UUID boundary on collision (always <= RFC 2046 70-byte limit).
    let mut new_boundary = format!("apicloud-mp-{}", Uuid::now_v7().simple());
    while parts
        .iter()
        .any(|p| p.data.windows(new_boundary.len()).any(|w| w == new_boundary.as_bytes()))
    {
        new_boundary = format!("apicloud-mp-{}", Uuid::new_v4().simple());
    }

    let mut out = Vec::with_capacity(
        parts.iter().map(|p| p.data.len() + 128).sum::<usize>() + 128,
    );
    for p in parts {
        out.extend_from_slice(b"--");
        out.extend_from_slice(new_boundary.as_bytes());
        out.extend_from_slice(b"\r\nContent-Disposition: form-data");
        if let Some(ref name) = p.name {
            out.extend_from_slice(b"; name=\"");
            out.extend_from_slice(sanitize_multipart_header_token(name).as_bytes());
            out.extend_from_slice(b"\"");
        }
        if let Some(ref fname) = p.file_name {
            out.extend_from_slice(b"; filename=\"");
            out.extend_from_slice(sanitize_multipart_header_token(fname).as_bytes());
            out.extend_from_slice(b"\"");
        }
        out.extend_from_slice(b"\r\n");
        if let Some(ref pct) = p.content_type {
            let safe_ct: String = pct
                .chars()
                .filter(|&c| c != '\r' && c != '\n' && c != '\0')
                .collect();
            if !safe_ct.is_empty() {
                out.extend_from_slice(b"Content-Type: ");
                out.extend_from_slice(safe_ct.as_bytes());
                out.extend_from_slice(b"\r\n");
            }
        }
        out.extend_from_slice(b"\r\n");
        out.extend_from_slice(&p.data);
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(b"--");
    out.extend_from_slice(new_boundary.as_bytes());
    out.extend_from_slice(b"--\r\n");

    Ok((
        format!("multipart/form-data; boundary={new_boundary}"),
        Bytes::from(out),
    ))
}

#[allow(clippy::too_many_arguments)]
async fn proxy_apikey_json_endpoint(
    state: AppState,
    peer: Option<SocketAddr>,
    headers: HeaderMap,
    raw_body: Bytes,
    inbound_ep: &str,
    upstream_suffix: &str,
    apikey_only: bool,
    require_image_gen: bool,
) -> ApiResult<Response> {
    let started = Instant::now();
    let req_id = format!("req_{}", Uuid::now_v7().simple());
    let settings = state.settings.load();
    let _client_kind = check_inbound_client_gate(&headers, &settings.codex_client)?;
    let (snap, client_ip) = authenticate_gateway_key(&state, &headers, peer, true).await?;
    if require_image_gen && !snap.group.allow_image_generation {
        return Err(AppError::forbidden(
            "IMAGE_GENERATION_DISABLED",
            "Image generation is disabled for this routing group",
        )
        .into());
    }
    let (raw_body, mut body_permit) =
        decode_inbound_request_body(&state, &headers, raw_body).await?;

    // R2-031 / R2-240 / R2-243: Strict JSON duplicate-key check & fail-closed multipart parsing.
    let (model, req_image_size, req_image_n, parsed_json_opt) = if require_image_gen {
        extract_image_request_params(&headers, raw_body.clone()).await?
    } else {
        let v = parse_unique_json_object(&raw_body)?;
        let m = v
            .get("model")
            .and_then(|m| m.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .ok_or_else(|| {
                AppError::bad_request("MODEL_REQUIRED", "Missing required 'model' field")
            })?;
        reject_nul_bytes("model", &m)?;
        (m, None, 1, Some(v))
    };
    if !snap.group.model_allowlist.allows(&model) {
        return Err(AppError::not_found("MODEL_NOT_ALLOWED", "Model not allowed in group").into());
    }

    let est_cost_micros = if require_image_gen {
        let up = select_image_unit_price(&snap.group, req_image_size.as_deref());
        decimal_usd_to_micros(up * rust_decimal::Decimal::from(req_image_n as u64))
            .unwrap_or(4_000_000)
            .clamp(10_000, 50_000_000)
    } else {
        10_000
    };

    let (mut guard, sticky_aid, _) = match admit_with_rehydration(
        &state,
        &snap,
        &req_id,
        est_cost_micros,
        None,
        None,
    )
    .await
    {
        Ok(x) => x,
        Err(e) => {
            record_local_429_if_needed(
                &state,
                &req_id,
                &snap,
                Some(&model),
                inbound_ep,
                &e,
                started,
                &client_ip,
                &headers,
            );
            return Err(e.into());
        }
    };
    let settings = state.settings.load();
    let mut excluded: HashSet<i64> = HashSet::new();
    let ct = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/json")
        .to_string();
    let mut last_fail_acc: Option<i64> = None;
    let mut last_fail_px: Option<i64> = None;
    let mut last_fail_status: Option<i32> = None;
    let mut max_retry_after: Option<u64> = None;
    let mut dispatched_hops: u32 = 0;
    let mut all_hops_capacity_shed = true;

    for attempt in 0..2 {
        guard.release_current_account().await;
        let mut sched = match state
            .scheduler
            .select_and_acquire(
                &ScheduleRequest {
                    req_id: req_id.clone(),
                    group_id: snap.group.id,
                    model: model.clone(),
                    require_oauth_only: false,
                    require_apikey_only: apikey_only,
                    exclude_free_plan: false,
                    exclude_codex_cli_only_oauth: false,
                    sticky_account_id: sticky_aid,
                    response_account_id: None,
                    excluded_accounts: excluded.clone(),
                },
                &settings.scheduler,
                &settings.quota_auto_pause,
            )
            .await
        {
            Ok(s) => s,
            Err(e) => {
                if attempt == 0 {
                    guard.rollback_rpm_on_pre_dispatch_failure().await;
                }
                let final_err = if attempt > 0 && dispatched_hops > 0 && all_hops_capacity_shed {
                    AppError::upstream_service_unavailable(
                        "UPSTREAM_CAPACITY_SHED",
                        "Upstream temporarily shed request capacity",
                        ErrorCategory::CapacityShed,
                        None,
                    )
                } else {
                    e
                };
                record_gateway_error(
                    &state,
                    &req_id,
                    &snap,
                    last_fail_acc,
                    last_fail_px,
                    Some(&model),
                    inbound_ep,
                    &final_err,
                    last_fail_status,
                    started,
                    &client_ip,
                    &headers,
                );
                guard.settle_now(0).await;
                return Err(final_err.into());
            }
        };

        guard.set_account_from_scheduled(&mut sched);
        let acc = &sched.account;
        let Some(bearer) = acc
            .credentials
            .get("api_key")
            .or_else(|| acc.credentials.get("access_token"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            excluded.insert(acc.id);
            continue;
        };

        // R2-227 / R2-243 / BE-16: Apply `acc.map_model(&model)` to BOTH JSON and multipart/form-data bodies!
        let upstream_model = acc.map_model(&model);
        let (outbound_ct, outbound_body) = if let Some(ref parsed_v) = parsed_json_opt {
            let mut next = parsed_v.clone();
            if let Some(obj) = next.as_object_mut() {
                obj.insert("model".into(), Value::String(upstream_model.clone()));
            }
            (
                ct.clone(),
                Bytes::from(
                    serde_json::to_vec(&next)
                        .map_err(|e| AppError::Internal(anyhow::anyhow!(e)))?,
                ),
            )
        } else if upstream_model != model
            && ct.trim().to_ascii_lowercase().starts_with("multipart/form-data")
        {
            rewrite_multipart_model_field(&ct, raw_body.clone(), &upstream_model).await?
        } else {
            (ct.clone(), raw_body.clone())
        };

        let base = acc.base_url();
        let url = if base.ends_with("/v1") {
            format!("{}{}", base, upstream_suffix.trim_start_matches("/v1"))
        } else {
            format!("{base}{upstream_suffix}")
        };

        // BE-16: Reuse unified backup_proxy / fallback_mode failover across embeddings, images/generations & images/edits.
        let req_timeout = state
            .test_upstream_overrides
            .apikey_endpoint_timeout_ms
            .map(std::time::Duration::from_millis)
            .unwrap_or_else(|| std::time::Duration::from_secs(120));
        let (resp, used_px_id) = match send_upstream_with_ct_and_proxy_failover(
            &state,
            acc,
            false,
            sched.proxy.as_deref(),
            sched.backup_proxy.as_deref(),
            &url,
            bearer,
            &outbound_ct,
            &[],
            outbound_body,
            false,
            req_timeout,
            None,
        )
        .await
        {
            Ok(pair) => pair,
            Err((err_str, is_timeout, failed_px_id)) => {
                dispatched_hops = dispatched_hops.saturating_add(1);
                all_hops_capacity_shed = false;
                last_fail_acc = Some(acc.id);
                last_fail_px = failed_px_id;
                let cd_secs = settings.cooldowns.reachability_cooldown_seconds;
                max_retry_after = Some(max_retry_after.unwrap_or(0).max(cd_secs));
                state.ewma.record_error(acc.id);
                state
                    .ewma
                    .record_model_transient_failure(acc.id, &upstream_model);
                let (reason, hop_err) = if is_timeout {
                    (
                        "upstream_timeout".to_string(),
                        AppError::gateway_timeout(
                            "UPSTREAM_REQUEST_TIMEOUT",
                            "Upstream request timed out",
                        ),
                    )
                } else {
                    let is_proxy_auth =
                        err_str.contains("authentication") || err_str.contains("407");
                    warn!(
                        req_id = %req_id,
                        account_id = acc.id,
                        proxy_id = ?failed_px_id,
                        error = %err_str,
                        "Upstream transport error"
                    );
                    let hop_msg = if is_proxy_auth {
                        "Upstream proxy authentication failed"
                    } else {
                        "Upstream transport connection failed"
                    };
                    (
                        format!(
                            "transport: {}",
                            err_str.chars().take(120).collect::<String>()
                        ),
                        AppError::upstream_service_unavailable(
                            "UPSTREAM_TRANSPORT_ERROR",
                            hop_msg,
                            ErrorCategory::TransportOrStream,
                            Some(cd_secs),
                        ),
                    )
                };
                let _ = set_account_temp_unschedulable(
                    &state.db,
                    acc.id,
                    Utc::now() + Duration::seconds(cd_secs as i64),
                    &reason,
                )
                .await;
                record_gateway_retry_error(
                    &state,
                    &req_id,
                    &snap,
                    Some(acc.id),
                    failed_px_id,
                    Some(&model),
                    inbound_ep,
                    &hop_err,
                    None,
                    started,
                    &client_ip,
                    &headers,
                );
                excluded.insert(acc.id);
                state.trigger_scheduler_reload_and_broadcast();
                continue;
            }
        };

        // R2-004: Release inbound body memory budget immediately after upstream accepted request.
        drop(body_permit.take());

        let status = StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
        let up_headers = resp.headers().clone();
        if !status.is_success() {
            let code_u16 = status.as_u16();
            last_fail_acc = Some(acc.id);
            last_fail_px = used_px_id;
            last_fail_status = Some(code_u16 as i32);
            let resp_bytes = read_response_bytes_bounded_tracked(
                resp,
                MAX_ERROR_BODY_BYTES,
                std::time::Duration::from_secs(10),
                &state.http_pool,
                acc.id,
                used_px_id,
                Some(&settings.cooldowns),
            )
            .await
            .unwrap_or_default();
            let err_msg = String::from_utf8_lossy(&resp_bytes);
            let action = classify_upstream_error(code_u16, &up_headers, &err_msg);
            let should_failover = match &action {
                UpstreamErrorAction::AccountDeactivated { snippet } => {
                    let _ = set_account_error(
                        &state.db,
                        acc.id,
                        &format!("Account deactivated: {snippet}"),
                    )
                    .await;
                    state.ewma.record_error(acc.id);
                    true
                }
                UpstreamErrorAction::ForbiddenAccount {
                    cooldown_secs,
                    snippet,
                } => {
                    let f403_cnt = state.ewma.record_forbidden_403(acc.id);
                    if f403_cnt >= 3 {
                        let _ = set_account_error(
                            &state.db,
                            acc.id,
                            &format!("Repeated 403 forbidden ({f403_cnt}x): {snippet}"),
                        )
                        .await;
                    } else {
                        max_retry_after = Some(max_retry_after.unwrap_or(0).max(*cooldown_secs));
                        let _ = set_account_temp_unschedulable(
                            &state.db,
                            acc.id,
                            Utc::now() + Duration::seconds(*cooldown_secs as i64),
                            &format!("upstream 403: {snippet}"),
                        )
                        .await;
                    }
                    state.ewma.record_error(acc.id);
                    true
                }
                UpstreamErrorAction::IpNotAuthorized {
                    cooldown_secs,
                    snippet,
                } => {
                    if let Some(pid) = used_px_id {
                        state
                            .ewma
                            .record_proxy_waf_cooldown(pid, (*cooldown_secs).min(180));
                    }
                    max_retry_after = Some(max_retry_after.unwrap_or(0).max(*cooldown_secs));
                    let _ = set_account_temp_unschedulable(
                        &state.db,
                        acc.id,
                        Utc::now() + Duration::seconds(*cooldown_secs as i64),
                        &format!("upstream 403: {snippet}"),
                    )
                    .await;
                    state.ewma.record_error(acc.id);
                    true
                }
                UpstreamErrorAction::CloudflareHtml403 { cooldown_secs } => {
                    if let Some(pid) = used_px_id {
                        state
                            .ewma
                            .record_proxy_waf_cooldown(pid, (*cooldown_secs).min(180));
                    }
                    max_retry_after = Some(max_retry_after.unwrap_or(0).max(*cooldown_secs));
                    let _ = set_account_temp_unschedulable(
                        &state.db,
                        acc.id,
                        Utc::now() + Duration::seconds(*cooldown_secs as i64),
                        "cloudflare_html_403",
                    )
                    .await;
                    true
                }
                UpstreamErrorAction::UsageLimitOrQuota { retry_after_secs } => {
                    let ra = retry_after_secs
                        .unwrap_or(settings.cooldowns.rate_limit_429_default_seconds)
                        .min(settings.cooldowns.retry_after_max_seconds);
                    max_retry_after = Some(max_retry_after.unwrap_or(0).max(ra));
                    let _ = set_account_rate_limited(
                        &state.db,
                        acc.id,
                        Utc::now() + Duration::seconds(ra as i64),
                    )
                    .await;
                    state.ewma.record_error(acc.id);
                    true
                }
                UpstreamErrorAction::CapacityShed { .. } => true,
                UpstreamErrorAction::ServerOverloaded { retry_after_secs } => {
                    let _ = state.ewma.record_overload(acc.id);
                    let backoff = state.ewma.get(acc.id).overload_backoff_seconds(
                        settings.cooldowns.overload_529_default_seconds,
                        settings.cooldowns.retry_after_max_seconds,
                    );
                    let cd = retry_after_secs
                        .unwrap_or(backoff)
                        .max(backoff)
                        .min(settings.cooldowns.retry_after_max_seconds);
                    max_retry_after = Some(max_retry_after.unwrap_or(0).max(cd));
                    let _ = set_account_overload(
                        &state.db,
                        acc.id,
                        Utc::now() + Duration::seconds(cd as i64),
                    )
                    .await;
                    true
                }
                UpstreamErrorAction::OAuthTokenInvalid { snippet, .. } => {
                    if !acc.auth_type.is_codex_oauth_like() {
                        let _ = set_account_error(
                            &state.db,
                            acc.id,
                            &format!("Upstream 401: {snippet}"),
                        )
                        .await;
                    }
                    state.ewma.record_error(acc.id);
                    true
                }
                _ => false,
            };
            if should_failover {
                dispatched_hops = dispatched_hops.saturating_add(1);
                if !matches!(action, UpstreamErrorAction::CapacityShed { .. }) {
                    all_hops_capacity_shed = false;
                }
                let hop_err = retry_app_err_for_upstream_action(code_u16, &action, &err_msg);
                record_gateway_retry_error(
                    &state,
                    &req_id,
                    &snap,
                    Some(acc.id),
                    used_px_id,
                    Some(&model),
                    inbound_ep,
                    &hop_err,
                    Some(code_u16 as i32),
                    started,
                    &client_ip,
                    &headers,
                );
                if !matches!(action, UpstreamErrorAction::CapacityShed { .. }) {
                    state.trigger_scheduler_reload_and_broadcast();
                }
                excluded.insert(acc.id);
                continue;
            }
            let is_client_policy = matches!(
                action,
                UpstreamErrorAction::ClientOrPolicyError
                    | UpstreamErrorAction::InvalidEncryptedContent
            );
            let app_err = AppError::Api {
                status: code_u16,
                code: "UPSTREAM_ERROR".into(),
                error_type: if is_client_policy {
                    "invalid_request_error".into()
                } else {
                    "upstream_error".into()
                },
                message: sanitize_upstream_error_message(&err_msg, code_u16),
                phase: if is_client_policy {
                    ErrorPhase::Client
                } else {
                    ErrorPhase::Upstream
                },
                category: classify_client_4xx_category(code_u16, &err_msg),
                retry_after: None,
            };
            record_gateway_error_inner(
                &state,
                &req_id,
                &snap,
                Some(acc.id),
                used_px_id,
                Some(&model),
                inbound_ep,
                &app_err,
                Some(code_u16 as i32),
                started,
                &client_ip,
                &headers,
                !is_client_policy,
                if is_client_policy {
                    GatewayErrorLogKind::TerminalNonSlaClient
                } else {
                    GatewayErrorLogKind::TerminalSla
                },
            );
            guard.settle_now(0).await;
            return Err(app_err.into());
        }

        // R2-186 / R2-121 / R2-122: Spawn detached body read & settlement so disconnect cannot bypass billing!
        let state_bg = state.clone();
        let snap_bg = snap.clone();
        let acc_bg = acc.clone();
        let req_id_bg = req_id.clone();
        let model_bg = model.clone();
        let upstream_model_bg = upstream_model.clone();
        let inbound_ep_bg = inbound_ep.to_string();
        let url_bg = url.clone();
        let client_ip_bg = client_ip.clone();
        let hdrs_bg = headers.clone();
        let req_image_size_bg = req_image_size.clone();

        let handle = state.bg_tasks.spawn(async move {
            let cooldowns_bg = state_bg.settings.load().cooldowns.clone();
            let resp_bytes = match read_response_bytes_bounded_tracked(
                resp,
                MAX_NON_STREAM_RESPONSE_BYTES,
                std::time::Duration::from_secs(120),
                &state_bg.http_pool,
                acc_bg.id,
                used_px_id,
                Some(&cooldowns_bg),
            )
            .await
            {
                Ok(b) => b,
                Err(err) => {
                    state_bg.ewma.record_error(acc_bg.id);
                    record_gateway_error(
                        &state_bg,
                        &req_id_bg,
                        &snap_bg,
                        Some(acc_bg.id),
                        used_px_id,
                        Some(&model_bg),
                        &inbound_ep_bg,
                        &err,
                        Some(502),
                        started,
                        &client_ip_bg,
                        &hdrs_bg,
                    );
                    guard.settle_now(0).await;
                    return Err(err);
                }
            };

            let resp_json: Value = match serde_json::from_slice::<Value>(&resp_bytes) {
                Ok(v) if v.is_object() => v,
                _ => {
                    let err = AppError::bad_gateway(
                        "UPSTREAM_INVALID_JSON",
                        "Upstream returned malformed or empty JSON body",
                    );
                    state_bg.ewma.record_error(acc_bg.id);
                    record_gateway_error(
                        &state_bg,
                        &req_id_bg,
                        &snap_bg,
                        Some(acc_bg.id),
                        used_px_id,
                        Some(&model_bg),
                        &inbound_ep_bg,
                        &err,
                        Some(502),
                        started,
                        &client_ip_bg,
                        &hdrs_bg,
                    );
                    guard.settle_now(0).await;
                    return Err(err);
                }
            };

            let mut usage = TokenUsage::default();
            extract_usage_from_value(resp_json.get("usage"), &mut usage);
            let ua = hdrs_bg
                .get(header::USER_AGENT)
                .and_then(|v| v.to_str().ok())
                .map(ToString::to_string);
            state_bg.ewma.record_success_no_ttft(acc_bg.id);
            state_bg
                .ewma
                .record_model_success(acc_bg.id, &upstream_model_bg);
            if let Some(pid) = used_px_id {
                state_bg.ewma.record_proxy_success(pid);
            }

            if require_image_gen {
                // R2-227: Bill strictly by actual produced images in `data[]` (0 if `data: []`)!
                let image_count = resp_json
                    .get("data")
                    .and_then(|d| d.as_array())
                    .map(|a| a.len())
                    .unwrap_or(0);
                let unit_price =
                    select_image_unit_price(&snap_bg.group, req_image_size_bg.as_deref());
                let base_image_cost = unit_price * rust_decimal::Decimal::from(image_count as u64);
                let now = Utc::now();
                let peak = evaluate_peak_multiplier(&snap_bg.group, now, state_bg.cfg.timezone)
                    .max(rust_decimal::Decimal::ZERO);
                let eff_mult =
                    (snap_bg.group.rate_multiplier.max(rust_decimal::Decimal::ZERO) * peak)
                        .round_dp_with_strategy(
                            8,
                            rust_decimal::RoundingStrategy::MidpointAwayFromZero,
                        );
                let actual_cost = (base_image_cost * eff_mult).round_dp_with_strategy(
                    8,
                    rust_decimal::RoundingStrategy::MidpointAwayFromZero,
                );
                let account_cost = (base_image_cost
                    * acc_bg.rate_multiplier.max(rust_decimal::Decimal::ZERO))
                .round_dp_with_strategy(8, rust_decimal::RoundingStrategy::MidpointAwayFromZero);
                let actual_micros = decimal_usd_to_micros(actual_cost).unwrap_or(0);
                let ev = UsageSettlementEvent {
                    id: Uuid::now_v7(),
                    request_id: req_id_bg,
                    upstream_request_id: None,
                    session_id: None,
                    user_id: snap_bg.user_id,
                    team_id: snap_bg.team_id,
                    api_key_id: snap_bg.api_key_id,
                    account_id: acc_bg.id,
                    group_id: snap_bg.group.id,
                    model: model_bg.clone(),
                    requested_model: model_bg,
                    upstream_model: upstream_model_bg,
                    inbound_endpoint: inbound_ep_bg,
                    upstream_endpoint: url_bg,
                    stream: false,
                    openai_ws_mode: None,
                    service_tier: None,
                    reasoning_effort: None,
                    input_tokens: usage.input_tokens,
                    output_tokens: usage.output_tokens,
                    cache_read_tokens: usage.cache_read_tokens,
                    cache_creation_tokens: usage.cache_creation_tokens,
                    input_cost: rust_decimal::Decimal::ZERO,
                    output_cost: base_image_cost,
                    cache_read_cost: rust_decimal::Decimal::ZERO,
                    cache_creation_cost: rust_decimal::Decimal::ZERO,
                    total_cost: base_image_cost,
                    actual_cost,
                    account_cost,
                    rate_multiplier: eff_mult,
                    long_context_applied: false,
                    duration_ms: started.elapsed().as_millis() as i32,
                    first_token_ms: None, // R2-261: Non-streaming endpoint has no TTFT
                    user_agent: ua,
                    ip_address: Some(client_ip_bg),
                    admitted_at: Some(now),
                    settled_at: now,
                    today_midnight_epoch: 0,
                    week_monday_midnight_epoch: 0,
                };
                guard.settle_now_with_usage(actual_micros, Some(ev)).await;
                return Ok(with_no_store_headers(
                    (status, [(header::CONTENT_TYPE, "application/json")], resp_bytes)
                        .into_response(),
                ));
            }

            settle_and_record_usage(
                &state_bg,
                guard,
                &snap_bg,
                &acc_bg,
                &req_id_bg,
                None,
                &model_bg,
                &upstream_model_bg,
                &inbound_ep_bg,
                &url_bg,
                false,
                None,
                None,
                None,
                &usage,
                started.elapsed().as_millis() as i32,
                None, // R2-261: Non-streaming endpoint has no TTFT
                ua,
                Some(client_ip_bg),
            )
            .await;

            Ok(with_no_store_headers(
                (status, [(header::CONTENT_TYPE, "application/json")], resp_bytes).into_response(),
            ))
        });

        return match handle.await {
            Ok(Ok(resp)) => Ok(resp),
            Ok(Err(e)) => Err(e.into()),
            Err(e) => Err(AppError::Internal(anyhow::anyhow!("proxy_apikey task join: {e}")).into()),
        };
    }

    let err = if dispatched_hops > 0 && all_hops_capacity_shed {
        AppError::upstream_service_unavailable(
            "UPSTREAM_CAPACITY_SHED",
            "Upstream temporarily shed request capacity",
            ErrorCategory::CapacityShed,
            None,
        )
    } else {
        AppError::service_unavailable(
            ErrorPhase::Upstream,
            "UPSTREAM_FAILOVER_EXHAUSTED",
            "All candidate OpenAI accounts failed to complete the request",
            Some(max_retry_after.unwrap_or(5).clamp(1, 300)),
        )
    };
    record_gateway_error(
        &state,
        &req_id,
        &snap,
        last_fail_acc,
        last_fail_px,
        Some(&model),
        inbound_ep,
        &err,
        last_fail_status,
        started,
        &client_ip,
        &headers,
    );
    guard.settle_now(0).await;
    Err(err.into())
}

// =============================================================================
// 6. Self-Service Key Introspection (/v1/usage, /v1/usage/errors, /v1/sub2api/billing)
// =============================================================================

#[derive(Debug, Deserialize)]
pub struct V1UsageQuery {
    pub days: Option<i64>,
}

pub async fn v1_usage(
    State(state): State<AppState>,
    OptionalPeerAddr(peer): OptionalPeerAddr,
    headers: HeaderMap,
    AppQuery(q): AppQuery<V1UsageQuery>,
) -> ApiResult<Response> {
    let settings = state.settings.load();
    let _client_kind = check_inbound_client_gate(&headers, &settings.codex_client)?;
    let client_ip = extract_real_ip_with_peer(&headers, state.cfg.trust_proxy_headers, peer);
    if !check_ip_rate_limit(&state.redis, "v1_usage", &client_ip, 30, 60).await? {
        return Err(
            AppError::rate_limited("USAGE_RATE_LIMITED", "Too many requests", Some(30)).into(),
        );
    }
    // R2-012: Enforce active key/expiry/team/group check and strip cross-key `user_quota`!
    let (snap, _) = authenticate_gateway_key(&state, &headers, peer, true).await?;
    let days = q.days.unwrap_or(30);
    if !(1..=90).contains(&days) {
        return Err(AppError::bad_request(
            "invalid_request_error",
            "Invalid days, allowed range is 1-90",
        )
        .into());
    }
    let mut payload = build_key_usage_payload(&state, &snap, days).await?;
    if let Some(obj) = payload.as_object_mut() {
        obj.remove("user_quota");
    }
    Ok(with_no_store_headers(Json(payload).into_response()))
}

fn business_month_bounds_epoch(now: chrono::DateTime<Utc>, tz: chrono_tz::Tz) -> (i64, i64) {
    let local_date = now.with_timezone(&tz).date_naive();
    let month_start_date =
        NaiveDate::from_ymd_opt(local_date.year(), local_date.month(), 1).unwrap_or(local_date);
    let (next_year, next_month) = if local_date.month() == 12 {
        (local_date.year() + 1, 1)
    } else {
        (local_date.year(), local_date.month() + 1)
    };
    let next_month_date =
        NaiveDate::from_ymd_opt(next_year, next_month, 1).unwrap_or(month_start_date);
    let start = local_day_start_epoch(month_start_date, tz)
        .unwrap_or_else(|| business_day_midnight_epoch(now, tz));
    let end = local_day_start_epoch(next_month_date, tz)
        .unwrap_or_else(|| start.saturating_add(30 * 86_400))
        .max(start.saturating_add(1));
    (start, end)
}

fn format_usd_6dp(val: rust_decimal::Decimal) -> String {
    let clamped = val
        .max(rust_decimal::Decimal::ZERO)
        .round_dp_with_strategy(6, rust_decimal::RoundingStrategy::MidpointAwayFromZero);
    format!("{clamped:.6}")
}

#[derive(Debug, Clone)]
struct UsageMeQuotaInputs {
    key_quota_limit: Option<rust_decimal::Decimal>,
    key_quota_used: rust_decimal::Decimal,
    key_limit_5h: Option<rust_decimal::Decimal>,
    key_limit_1d: Option<rust_decimal::Decimal>,
    key_limit_7d: Option<rust_decimal::Decimal>,
    key_usage_5h: rust_decimal::Decimal,
    key_usage_1d: rust_decimal::Decimal,
    key_usage_7d: rust_decimal::Decimal,
    key_w5h_start: Option<chrono::DateTime<Utc>>,
    key_w1d_start: Option<chrono::DateTime<Utc>>,
    key_w7d_start: Option<chrono::DateTime<Utc>>,
    user_limit_5h: Option<rust_decimal::Decimal>,
    user_limit_1d: Option<rust_decimal::Decimal>,
    user_limit_7d: Option<rust_decimal::Decimal>,
    user_limit_total: Option<rust_decimal::Decimal>,
    user_usage_5h: rust_decimal::Decimal,
    user_usage_1d: rust_decimal::Decimal,
    user_usage_7d: rust_decimal::Decimal,
    user_usage_total: rust_decimal::Decimal,
    user_w5h_start: Option<chrono::DateTime<Utc>>,
    user_w1d_start: Option<chrono::DateTime<Utc>>,
    user_w7d_start: Option<chrono::DateTime<Utc>>,
}

/// Build an `openai/codex` `GET /v1/usage/me` `UsageResponse` payload (matching
/// `codex-rs/codex-api/src/endpoint/usage.rs`: fixed single-element `usage_periods`,
/// `period: "month"`, Unix `i64` seconds with `period_end > period_start`, 6-decimal USD strings,
/// explicit `effective_usage_limit: null` when uncapped, and R2-012 zero cross-key spend leakage).
fn build_codex_usage_me_response(
    q: &UsageMeQuotaInputs,
    now: chrono::DateTime<Utc>,
    tz: chrono_tz::Tz,
) -> Value {
    use rust_decimal::Decimal;

    let now_sec = now.timestamp();
    let local_date = now.with_timezone(&tz).date_naive();

    let day_start = business_day_midnight_epoch(now, tz);
    let day_end = local_date
        .succ_opt()
        .and_then(|d| local_day_start_epoch(d, tz))
        .unwrap_or_else(|| day_start.saturating_add(86_400))
        .max(day_start.saturating_add(1));

    let week_start = business_week_monday_midnight_epoch(now, tz);
    let days_since_mon = i64::from(local_date.weekday().num_days_from_monday());
    let monday_date = local_date - chrono::Duration::days(days_since_mon);
    let week_end = local_day_start_epoch(monday_date + chrono::Duration::days(7), tz)
        .unwrap_or_else(|| week_start.saturating_add(7 * 86_400))
        .max(week_start.saturating_add(1));

    let (month_start, month_end) = business_month_bounds_epoch(now, tz);

    let rolling_5h_bounds = |ws: Option<chrono::DateTime<Utc>>| -> (i64, i64) {
        match ws {
            Some(dt) if dt.timestamp().saturating_add(18_000) > now_sec => {
                let s = dt.timestamp();
                (s, s.saturating_add(18_000).max(s.saturating_add(1)))
            }
            _ => (now_sec, now_sec.saturating_add(18_000)),
        }
    };

    let k_u5h = effective_rolling_5h_usage(q.key_usage_5h, q.key_w5h_start, now).max(Decimal::ZERO);
    let k_u1d = effective_calendar_usage(q.key_usage_1d, q.key_w1d_start, day_start).max(Decimal::ZERO);
    let k_u7d = effective_calendar_usage(q.key_usage_7d, q.key_w7d_start, week_start).max(Decimal::ZERO);
    let k_utot = q.key_quota_used.max(Decimal::ZERO);

    let u_u5h = effective_rolling_5h_usage(q.user_usage_5h, q.user_w5h_start, now).max(Decimal::ZERO);
    let u_u1d = effective_calendar_usage(q.user_usage_1d, q.user_w1d_start, day_start).max(Decimal::ZERO);
    let u_u7d = effective_calendar_usage(q.user_usage_7d, q.user_w7d_start, week_start).max(Decimal::ZERO);
    let u_utot = q.user_usage_total.max(Decimal::ZERO);

    #[derive(Clone, Copy)]
    struct CappedWindow {
        rank: u8, // total=4 > 7d=3 > 1d=2 > 5h=1
        key_used: Decimal,
        eff_limit: Decimal,
        remaining: Decimal,
        reached: bool,
        period_start: i64,
        period_end: i64,
    }

    let resolve_window = |rank: u8,
                          key_used: Decimal,
                          key_lim: Option<Decimal>,
                          user_used: Decimal,
                          user_lim: Option<Decimal>,
                          key_bounds: (i64, i64),
                          user_bounds: (i64, i64)|
     -> Option<CappedWindow> {
        let key_cap = key_lim.map(|l| l.max(Decimal::ZERO));
        // Project user's remaining headroom onto this key without ever exposing sibling keys' spend (R2-012).
        let user_eff_cap = user_lim.map(|ul| {
            let user_rem = (ul.max(Decimal::ZERO) - user_used).max(Decimal::ZERO);
            key_used + user_rem
        });
        let (eff_limit, (period_start, period_end)) = match (key_cap, user_eff_cap) {
            (Some(kl), Some(ul_eff)) => {
                if ul_eff < kl {
                    (ul_eff, user_bounds)
                } else if kl < ul_eff {
                    (kl, key_bounds)
                } else if user_bounds.1 >= key_bounds.1 {
                    (ul_eff, user_bounds)
                } else {
                    (kl, key_bounds)
                }
            }
            (Some(kl), None) => (kl, key_bounds),
            (None, Some(ul_eff)) => (ul_eff, user_bounds),
            (None, None) => return None,
        };
        let remaining = (eff_limit - key_used).max(Decimal::ZERO);
        let reached = key_used >= eff_limit;
        Some(CappedWindow {
            rank,
            key_used,
            eff_limit,
            remaining,
            reached,
            period_start,
            period_end: period_end.max(period_start.saturating_add(1)),
        })
    };

    let candidates: Vec<CappedWindow> = [
        resolve_window(
            1,
            k_u5h,
            q.key_limit_5h,
            u_u5h,
            q.user_limit_5h,
            rolling_5h_bounds(q.key_w5h_start),
            rolling_5h_bounds(q.user_w5h_start),
        ),
        resolve_window(
            2,
            k_u1d,
            q.key_limit_1d,
            u_u1d,
            q.user_limit_1d,
            (day_start, day_end),
            (day_start, day_end),
        ),
        resolve_window(
            3,
            k_u7d,
            q.key_limit_7d,
            u_u7d,
            q.user_limit_7d,
            (week_start, week_end),
            (week_start, week_end),
        ),
        resolve_window(
            4,
            k_utot,
            q.key_quota_limit,
            u_utot,
            q.user_limit_total,
            (month_start, month_end),
            (month_start, month_end),
        ),
    ]
    .into_iter()
    .flatten()
    .collect();

    if candidates.is_empty() {
        return json!({
            "reached": false,
            "usage_periods": [
                {
                    "period": "month",
                    "period_start": month_start,
                    "period_end": month_end,
                    "current_usage_amount": {
                        "amount": format_usd_6dp(k_utot),
                        "unit": "usd"
                    },
                    "effective_usage_limit": Value::Null
                }
            ]
        });
    }

    let any_reached = candidates.iter().any(|c| c.reached);
    let chosen = if any_reached {
        // Among reached windows, pick the latest recovery time (`period_end` DESC), then total > 7d > 1d > 5h.
        candidates
            .into_iter()
            .filter(|c| c.reached)
            .max_by(|a, b| a.period_end.cmp(&b.period_end).then_with(|| a.rank.cmp(&b.rank)))
            .expect("at least one reached window")
    } else {
        // Among active non-reached windows, pick smallest remaining USD headroom; tie-break by latest `period_end`, then rank.
        candidates
            .into_iter()
            .min_by(|a, b| {
                a.remaining
                    .cmp(&b.remaining)
                    .then_with(|| b.period_end.cmp(&a.period_end))
                    .then_with(|| b.rank.cmp(&a.rank))
            })
            .expect("at least one capped window")
    };

    json!({
        "reached": chosen.reached,
        "usage_periods": [
            {
                "period": "month",
                "period_start": chosen.period_start,
                "period_end": chosen.period_end,
                "current_usage_amount": {
                    "amount": format_usd_6dp(chosen.key_used),
                    "unit": "usd"
                },
                "effective_usage_limit": {
                    "amount": format_usd_6dp(chosen.eff_limit),
                    "unit": "usd"
                }
            }
        ]
    })
}

/// `GET /v1/usage/me`: Standard `openai/codex` custom gateway monthly spend endpoint.
pub async fn v1_usage_me(
    State(state): State<AppState>,
    OptionalPeerAddr(peer): OptionalPeerAddr,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let settings = state.settings.load();
    let _client_kind = check_inbound_client_gate(&headers, &settings.codex_client)?;
    let client_ip = extract_real_ip_with_peer(&headers, state.cfg.trust_proxy_headers, peer);
    if !check_ip_rate_limit(&state.redis, "v1_usage_me", &client_ip, 30, 60).await? {
        return Err(
            AppError::rate_limited("USAGE_RATE_LIMITED", "Too many requests", Some(30)).into(),
        );
    }
    let (snap, _) = authenticate_gateway_key(&state, &headers, peer, true).await?;

    use rust_decimal::Decimal;
    use sqlx::Row;

    let row = sqlx::query(
        r#"
        SELECT u.quota_limit_5h, u.quota_limit_1d, u.quota_limit_7d, u.quota_limit_total,
               u.usage_5h AS u_usage_5h, u.usage_1d AS u_usage_1d, u.usage_7d AS u_usage_7d,
               u.usage_total, u.window_5h_start AS u_window_5h_start,
               u.window_1d_start AS u_window_1d_start, u.window_7d_start AS u_window_7d_start,
               k.quota_limit, k.quota_used, k.rate_limit_5h, k.rate_limit_1d, k.rate_limit_7d,
               k.usage_5h AS k_usage_5h, k.usage_1d AS k_usage_1d, k.usage_7d AS k_usage_7d,
               k.window_5h_start AS k_window_5h_start, k.window_1d_start AS k_window_1d_start,
               k.window_7d_start AS k_window_7d_start
        FROM api_keys k
        JOIN users u ON u.id = k.user_id
        WHERE k.id = $1 AND u.id = $2 AND k.deleted_at IS NULL AND u.deleted_at IS NULL
        "#,
    )
    .bind(snap.api_key_id)
    .bind(snap.user_id)
    .fetch_optional(&state.db)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?
    .ok_or_else(|| AppError::unauthorized("INVALID_API_KEY", "API key not found"))?;

    let inputs = UsageMeQuotaInputs {
        key_quota_limit: row.get::<Option<Decimal>, _>("quota_limit"),
        key_quota_used: row.get::<Decimal, _>("quota_used"),
        key_limit_5h: row.get::<Option<Decimal>, _>("rate_limit_5h"),
        key_limit_1d: row.get::<Option<Decimal>, _>("rate_limit_1d"),
        key_limit_7d: row.get::<Option<Decimal>, _>("rate_limit_7d"),
        key_usage_5h: row.get::<Decimal, _>("k_usage_5h"),
        key_usage_1d: row.get::<Decimal, _>("k_usage_1d"),
        key_usage_7d: row.get::<Decimal, _>("k_usage_7d"),
        key_w5h_start: row.get::<Option<chrono::DateTime<Utc>>, _>("k_window_5h_start"),
        key_w1d_start: row.get::<Option<chrono::DateTime<Utc>>, _>("k_window_1d_start"),
        key_w7d_start: row.get::<Option<chrono::DateTime<Utc>>, _>("k_window_7d_start"),
        user_limit_5h: row.get::<Option<Decimal>, _>("quota_limit_5h"),
        user_limit_1d: row.get::<Option<Decimal>, _>("quota_limit_1d"),
        user_limit_7d: row.get::<Option<Decimal>, _>("quota_limit_7d"),
        user_limit_total: row.get::<Option<Decimal>, _>("quota_limit_total"),
        user_usage_5h: row.get::<Decimal, _>("u_usage_5h"),
        user_usage_1d: row.get::<Decimal, _>("u_usage_1d"),
        user_usage_7d: row.get::<Decimal, _>("u_usage_7d"),
        user_usage_total: row.get::<Decimal, _>("usage_total"),
        user_w5h_start: row.get::<Option<chrono::DateTime<Utc>>, _>("u_window_5h_start"),
        user_w1d_start: row.get::<Option<chrono::DateTime<Utc>>, _>("u_window_1d_start"),
        user_w7d_start: row.get::<Option<chrono::DateTime<Utc>>, _>("u_window_7d_start"),
    };

    let payload = build_codex_usage_me_response(&inputs, Utc::now(), state.cfg.timezone);
    Ok(with_no_store_headers(Json(payload).into_response()))
}

#[derive(Debug, Deserialize)]
pub struct V1UsageErrorsQuery {
    pub range: Option<String>,
    #[serde(default = "default_p1")]
    pub page: i64,
    #[serde(default = "default_ps10")]
    pub page_size: i64,
}
fn default_p1() -> i64 {
    1
}
fn default_ps10() -> i64 {
    10
}

pub async fn v1_usage_errors(
    State(state): State<AppState>,
    OptionalPeerAddr(peer): OptionalPeerAddr,
    headers: HeaderMap,
    AppQuery(q): AppQuery<V1UsageErrorsQuery>,
) -> ApiResult<Response> {
    let settings = state.settings.load();
    let _client_kind = check_inbound_client_gate(&headers, &settings.codex_client)?;
    let client_ip = extract_real_ip_with_peer(&headers, state.cfg.trust_proxy_headers, peer);
    if !check_ip_rate_limit(&state.redis, "v1_usage_err", &client_ip, 30, 60).await? {
        return Err(
            AppError::rate_limited("USAGE_RATE_LIMITED", "Too many requests", Some(30)).into(),
        );
    }
    // R2-012: Enforce active key/expiry/team/group check.
    let (snap, _) = authenticate_gateway_key(&state, &headers, peer, true).await?;
    let days = match q.range.as_deref() {
        Some("24h") => 1i64,
        Some("30d") => 30,
        _ => 7,
    };
    let now_ts = Utc::now();
    let since_ts = now_ts - Duration::days(days);
    let upper_ts = now_ts + Duration::seconds(60);
    let (page, limit, offset) = safe_pagination(q.page, q.page_size, 50);

    // R2-260 / BE-15 (CR Major-1): Deterministic `, id DESC` tie-breaker and exclude non-SLA failover retries.
    let rows = sqlx::query(
        r#"
        SELECT id, request_id, model, endpoint, status_code,
               user_safe_category, user_safe_message, duration_ms, created_at
        FROM ops_error_logs
        WHERE api_key_id = $1 AND created_at >= $2 AND created_at <= $5 AND count_in_sla = TRUE
        ORDER BY created_at DESC, id DESC LIMIT $3 OFFSET $4
        "#,
    )
    .bind(snap.api_key_id)
    .bind(since_ts)
    .bind(limit)
    .bind(offset)
    .bind(upper_ts)
    .fetch_all(&state.db)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;

    use sqlx::Row;
    let items: Vec<Value> = rows
        .into_iter()
        .map(|r| {
            json!({
                "id": r.get::<Uuid, _>("id"),
                "request_id": r.get::<String, _>("request_id"),
                "model": r.get::<Option<String>, _>("model"),
                "endpoint": r.get::<String, _>("endpoint"),
                "status_code": r.get::<i32, _>("status_code"),
                "category": r.get::<String, _>("user_safe_category"),
                "message": r.get::<String, _>("user_safe_message"),
                "duration_ms": r.get::<i32, _>("duration_ms"),
                "created_at": r.get::<chrono::DateTime<Utc>, _>("created_at"),
            })
        })
        .collect();

    Ok(with_no_store_headers(
        Json(json!({ "items": items, "page": page, "page_size": limit })).into_response(),
    ))
}

pub async fn v1_sub2api_billing(
    State(state): State<AppState>,
    OptionalPeerAddr(peer): OptionalPeerAddr,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let settings = state.settings.load();
    let _client_kind = check_inbound_client_gate(&headers, &settings.codex_client)?;
    let client_ip = extract_real_ip_with_peer(&headers, state.cfg.trust_proxy_headers, peer);
    // R2-012: Add IP rate limit and enforce active key/expiry/team/group checks.
    if !check_ip_rate_limit(&state.redis, "v1_billing", &client_ip, 30, 60).await? {
        return Err(
            AppError::rate_limited("BILLING_RATE_LIMITED", "Too many requests", Some(30)).into(),
        );
    }
    let (snap, _) = authenticate_gateway_key(&state, &headers, peer, true).await?;
    let now = Utc::now();
    // R2-238: Align 8dp MidpointAwayFromZero rounding and non-negative clamp with billing.rs.
    let peak = evaluate_peak_multiplier(&snap.group, now, state.cfg.timezone)
        .max(rust_decimal::Decimal::ZERO);
    let base_mult = snap.group.rate_multiplier.max(rust_decimal::Decimal::ZERO);
    let eff = (base_mult * peak)
        .round_dp_with_strategy(8, rust_decimal::RoundingStrategy::MidpointAwayFromZero);
    Ok(with_no_store_headers(
        Json(json!({
            "object": "apicloud.key_billing",
            "schema_version": 1,
            "billing_scope": "token",
            "group_rate_multiplier": base_mult,
            "resolved_rate_multiplier": base_mult,
            "peak_rate_enabled": snap.group.peak_rate_enabled,
            "peak_start": snap.group.peak_start,
            "peak_end": snap.group.peak_end,
            "peak_rate_multiplier": snap.group.peak_rate_multiplier,
            "applied_peak_multiplier": peak,
            "effective_rate_multiplier": eff,
            "timezone": state.cfg.timezone.name(),
            "observed_at": now.to_rfc3339(),
        }))
        .into_response(),
    ))
}

pub async fn codex_turn_costs_silent() -> StatusCode {
    StatusCode::NO_CONTENT
}

// =============================================================================
// Settlement & Error Logging Helpers
// =============================================================================

#[allow(clippy::too_many_arguments)]
async fn settle_and_record_usage(
    state: &AppState,
    guard: AdmissionGuard,
    snap: &ApiKeyAuthSnapshot,
    acc: &AccountSnapshot,
    req_id: &str,
    session_id: Option<String>,
    requested_model: &str,
    upstream_model: &str,
    inbound_ep: &str,
    upstream_ep: &str,
    stream: bool,
    ws_mode: Option<&str>,
    service_tier: Option<&str>,
    reasoning_effort: Option<&str>,
    usage: &TokenUsage,
    duration_ms: i32,
    first_token_ms: Option<i32>,
    user_agent: Option<String>,
    ip_address: Option<String>,
) {
    let now = Utc::now();
    // R2-065 / R2-227: Resolve pricing with group-level overrides and upstream model fallback.
    let billing_model = if requested_model.trim().is_empty() {
        upstream_model
    } else {
        requested_model
    };
    let card = state
        .pricing
        .resolve_with_group_overrides(billing_model, &snap.group.model_pricing_overrides);
    let breakdown = calculate_token_cost(
        &card,
        usage,
        &snap.group,
        acc.rate_multiplier,
        acc.long_context_billing_enabled(),
        service_tier,
        now,
        state.cfg.timezone,
    );
    let cost_micros = decimal_usd_to_micros(breakdown.actual_cost).unwrap_or(0);
    debug!(
        req_id = %req_id,
        user_id = snap.user_id,
        api_key_id = snap.api_key_id,
        account_id = acc.id,
        model = %billing_model,
        upstream_model = %upstream_model,
        endpoint = inbound_ep,
        stream,
        ws_mode = ?ws_mode,
        input_tokens = usage.input_tokens,
        output_tokens = usage.output_tokens,
        cache_read_tokens = usage.cache_read_tokens,
        actual_cost = %breakdown.actual_cost,
        cost_micros,
        duration_ms,
        first_token_ms = ?first_token_ms,
        "Settled request usage and enqueued micro-batch"
    );
    let ev = UsageSettlementEvent {
        id: Uuid::now_v7(),
        request_id: req_id.to_string(),
        upstream_request_id: None,
        session_id,
        user_id: snap.user_id,
        team_id: snap.team_id,
        api_key_id: snap.api_key_id,
        account_id: acc.id,
        group_id: snap.group.id,
        model: billing_model.to_string(),
        requested_model: requested_model.to_string(),
        upstream_model: upstream_model.to_string(),
        inbound_endpoint: inbound_ep.to_string(),
        upstream_endpoint: redact_url_for_log(upstream_ep),
        stream,
        openai_ws_mode: ws_mode.map(ToString::to_string),
        service_tier: service_tier.map(ToString::to_string),
        reasoning_effort: reasoning_effort.map(ToString::to_string),
        input_tokens: usage.input_tokens,
        output_tokens: usage.output_tokens,
        cache_read_tokens: usage.cache_read_tokens,
        cache_creation_tokens: usage.cache_creation_tokens,
        input_cost: breakdown.input_cost,
        output_cost: breakdown.output_cost,
        cache_read_cost: breakdown.cache_read_cost,
        cache_creation_cost: breakdown.cache_creation_cost,
        total_cost: breakdown.total_cost,
        actual_cost: breakdown.actual_cost,
        account_cost: breakdown.account_cost,
        rate_multiplier: breakdown.effective_multiplier,
        long_context_applied: breakdown.long_context_applied,
        duration_ms,
        first_token_ms,
        user_agent,
        ip_address,
        admitted_at: Some(now),
        settled_at: now,
        today_midnight_epoch: 0,
        week_monday_midnight_epoch: 0,
    };
    guard.settle_now_with_usage(cost_micros, Some(ev)).await;
}

/// BE-05 (CR Major-2): Settle any partial token consumption from a post-commit failed stream/WS
/// turn atomically via `AdmissionGuard::settle_now_with_partial_pg_cost` without writing
/// `usage_logs` or success `usage_rollups_hourly` rows.
#[allow(clippy::too_many_arguments)]
async fn settle_partial_failed_stream_cost(
    state: &AppState,
    guard: AdmissionGuard,
    snap: &ApiKeyAuthSnapshot,
    acc: &AccountSnapshot,
    _req_id: &str,
    requested_model: &str,
    upstream_model: &str,
    service_tier: Option<&str>,
    usage: &TokenUsage,
) {
    let now = Utc::now();
    let billing_model = if requested_model.trim().is_empty() {
        upstream_model
    } else {
        requested_model
    };
    let card = state
        .pricing
        .resolve_with_group_overrides(billing_model, &snap.group.model_pricing_overrides);
    let breakdown = calculate_token_cost(
        &card,
        usage,
        &snap.group,
        acc.rate_multiplier,
        acc.long_context_billing_enabled(),
        service_tier,
        now,
        state.cfg.timezone,
    );
    let cost_micros = decimal_usd_to_micros(breakdown.actual_cost).unwrap_or(0);
    guard
        .settle_now_with_partial_pg_cost(cost_micros, breakdown.actual_cost)
        .await;
}

fn retry_app_err_for_upstream_action(
    status: u16,
    action: &UpstreamErrorAction,
    raw_err: &str,
) -> AppError {
    let safe_msg = sanitize_upstream_error_message(raw_err, status);
    match action {
        UpstreamErrorAction::AccountDeactivated { .. } => AppError::upstream_service_unavailable(
            "UPSTREAM_ACCOUNT_DEACTIVATED",
            safe_msg,
            ErrorCategory::UpstreamForbidden,
            None,
        ),
        UpstreamErrorAction::IpNotAuthorized { cooldown_secs, .. }
        | UpstreamErrorAction::CloudflareHtml403 { cooldown_secs }
        | UpstreamErrorAction::ForbiddenAccount { cooldown_secs, .. } => {
            AppError::upstream_service_unavailable(
                "UPSTREAM_FORBIDDEN",
                safe_msg,
                ErrorCategory::UpstreamForbidden,
                Some(*cooldown_secs),
            )
        }
        UpstreamErrorAction::OAuthTokenInvalid { .. } => AppError::upstream_service_unavailable(
            "UPSTREAM_OAUTH_INVALID",
            safe_msg,
            ErrorCategory::Authentication,
            None,
        ),
        UpstreamErrorAction::UsageLimitOrQuota { retry_after_secs } => {
            AppError::upstream_rate_limited("UPSTREAM_RATE_LIMITED", safe_msg, *retry_after_secs)
        }
        UpstreamErrorAction::CapacityShed { .. } => AppError::upstream_service_unavailable(
            "UPSTREAM_CAPACITY_SHED",
            "Upstream temporarily shed request capacity",
            ErrorCategory::CapacityShed,
            None,
        ),
        UpstreamErrorAction::ServerOverloaded { retry_after_secs } => {
            AppError::upstream_service_unavailable(
                "UPSTREAM_OVERLOADED",
                safe_msg,
                ErrorCategory::RateOrCapacity,
                *retry_after_secs,
            )
        }
        UpstreamErrorAction::InvalidEncryptedContent | UpstreamErrorAction::ClientOrPolicyError => {
            AppError::bad_gateway("UPSTREAM_RETRY_ERROR", safe_msg)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn record_gateway_error_inner(
    state: &AppState,
    req_id: &str,
    snap: &ApiKeyAuthSnapshot,
    account_id: Option<i64>,
    proxy_id: Option<i64>,
    model: Option<&str>,
    endpoint: &str,
    err: &AppError,
    upstream_status: Option<i32>,
    started: Instant,
    client_ip: &str,
    headers: &HeaderMap,
    count_in_sla: bool,
    kind: GatewayErrorLogKind,
) {
    let (phase, cat) = match err {
        AppError::Api {
            phase, category, ..
        } => (*phase, *category),
        _ => (ErrorPhase::Internal, ErrorCategory::Internal),
    };
    match kind {
        GatewayErrorLogKind::TerminalSla => {
            debug!(
                req_id = %req_id,
                user_id = snap.user_id,
                api_key_id = snap.api_key_id,
                account_id = ?account_id,
                proxy_id = ?proxy_id,
                model = ?model,
                endpoint,
                status_code = err.status_code(),
                upstream_status = ?upstream_status,
                phase = phase.as_str(),
                category = cat.as_str(),
                duration_ms = started.elapsed().as_millis() as i64,
                "Recorded terminal gateway error"
            );
        }
        GatewayErrorLogKind::UpstreamFailoverHop => {
            warn!(
                req_id = %req_id,
                user_id = snap.user_id,
                api_key_id = snap.api_key_id,
                account_id = ?account_id,
                proxy_id = ?proxy_id,
                model = ?model,
                endpoint,
                status_code = err.status_code(),
                upstream_status = ?upstream_status,
                phase = phase.as_str(),
                category = cat.as_str(),
                duration_ms = started.elapsed().as_millis() as i64,
                error = %err,
                "Gateway upstream failover hop recorded (non-SLA)"
            );
        }
        GatewayErrorLogKind::LocalRateLimit => {
            info!(
                req_id = %req_id,
                user_id = snap.user_id,
                api_key_id = snap.api_key_id,
                account_id = ?account_id,
                proxy_id = ?proxy_id,
                model = ?model,
                endpoint,
                status_code = err.status_code(),
                upstream_status = ?upstream_status,
                phase = phase.as_str(),
                category = cat.as_str(),
                duration_ms = started.elapsed().as_millis() as i64,
                error = %err,
                "Gateway local rate/concurrency rejection recorded (non-SLA)"
            );
        }
        GatewayErrorLogKind::ClientCancelled => {
            debug!(
                req_id = %req_id,
                user_id = snap.user_id,
                api_key_id = snap.api_key_id,
                account_id = ?account_id,
                proxy_id = ?proxy_id,
                model = ?model,
                endpoint,
                status_code = err.status_code(),
                upstream_status = ?upstream_status,
                phase = phase.as_str(),
                category = cat.as_str(),
                duration_ms = started.elapsed().as_millis() as i64,
                "Gateway client cancellation recorded (non-SLA)"
            );
        }
        GatewayErrorLogKind::TerminalNonSlaClient => {
            debug!(
                req_id = %req_id,
                user_id = snap.user_id,
                api_key_id = snap.api_key_id,
                account_id = ?account_id,
                proxy_id = ?proxy_id,
                model = ?model,
                endpoint,
                status_code = err.status_code(),
                upstream_status = ?upstream_status,
                phase = phase.as_str(),
                category = cat.as_str(),
                duration_ms = started.elapsed().as_millis() as i64,
                "Gateway non-SLA terminal client error recorded"
            );
        }
    }
    let ev = OpsErrorLogEvent {
        id: Uuid::now_v7(),
        request_id: req_id.to_string(),
        user_id: Some(snap.user_id),
        team_id: snap.team_id,
        api_key_id: Some(snap.api_key_id),
        group_id: Some(snap.group.id),
        account_id,
        proxy_id,
        model: model.map(ToString::to_string),
        endpoint: endpoint.to_string(),
        status_code: err.status_code() as i32,
        upstream_status_code: upstream_status,
        error_phase: phase.as_str().to_string(),
        error_category: cat.as_str().to_string(),
        user_safe_category: cat.user_safe_category().to_string(),
        user_safe_message: err.user_safe_message(),
        internal_message: err.to_string(),
        duration_ms: started.elapsed().as_millis() as i32,
        client_ip: Some(client_ip.to_string()),
        user_agent: headers
            .get(header::USER_AGENT)
            .and_then(|v| v.to_str().ok())
            .map(ToString::to_string),
        cf_ray: headers
            .get("cf-ray")
            .and_then(|v| v.to_str().ok())
            .map(ToString::to_string),
        created_at: Utc::now(),
        count_in_sla,
    };
    state.batcher.try_enqueue_error(ev);
}

#[allow(clippy::too_many_arguments)]
fn record_gateway_error(
    state: &AppState,
    req_id: &str,
    snap: &ApiKeyAuthSnapshot,
    account_id: Option<i64>,
    proxy_id: Option<i64>,
    model: Option<&str>,
    endpoint: &str,
    err: &AppError,
    upstream_status: Option<i32>,
    started: Instant,
    client_ip: &str,
    headers: &HeaderMap,
) {
    record_gateway_error_inner(
        state,
        req_id,
        snap,
        account_id,
        proxy_id,
        model,
        endpoint,
        err,
        upstream_status,
        started,
        client_ip,
        headers,
        true,
        GatewayErrorLogKind::TerminalSla,
    );
}

/// BE-15: Record intermediate failover/retry upstream errors to `ops_error_logs` for observability
/// while keeping `count_in_sla = false` so recovered requests do not pollute SLA error counts.
#[allow(clippy::too_many_arguments)]
fn record_gateway_retry_error(
    state: &AppState,
    req_id: &str,
    snap: &ApiKeyAuthSnapshot,
    account_id: Option<i64>,
    proxy_id: Option<i64>,
    model: Option<&str>,
    endpoint: &str,
    err: &AppError,
    upstream_status: Option<i32>,
    started: Instant,
    client_ip: &str,
    headers: &HeaderMap,
) {
    record_gateway_error_inner(
        state,
        req_id,
        snap,
        account_id,
        proxy_id,
        model,
        endpoint,
        err,
        upstream_status,
        started,
        client_ip,
        headers,
        false,
        GatewayErrorLogKind::UpstreamFailoverHop,
    );
}

#[allow(dead_code)]
fn _unused_types(_: HashMap<i64, ProxySnapshot>, _: ScheduledAccount) {}

#[cfg(test)]
mod unit_tests {
    use super::*;
    use apicloud_core::config::CodexClientPolicy;
    use apicloud_core::domain::{
        AccountAuthType, CodexModelsManifestConfig, GroupSnapshot, ModelAllowlist,
    };
    use rust_decimal::Decimal;

    fn sample_group() -> GroupSnapshot {
        GroupSnapshot {
            id: 1,
            name: "test-group".into(),
            status: "active".into(),
            rate_multiplier: Decimal::ONE,
            peak_rate_enabled: false,
            peak_start: None,
            peak_end: None,
            peak_rate_multiplier: Decimal::ONE,
            rpm_limit: None,
            long_context_pricing_enabled: true,
            model_allowlist: ModelAllowlist::default(),
            codex_models_manifest_config: CodexModelsManifestConfig::default(),
            model_pricing_overrides: json!({}),
            allow_image_generation: true,
            image_price_1k: Decimal::new(4, 2),
            image_price_2k: Decimal::new(8, 2),
            image_price_4k: Decimal::new(16, 2),
            allow_alpha_search: true,
            web_search_price_per_call: Decimal::new(1, 2),
            allow_messages_dispatch: false,
            messages_dispatch_model_config: json!({}),
            force_openai_fast: false,
            force_openai_ultrafast: false,
            free_openai_fast: false,
            max_reasoning_effort: None,
            max_reasoning_effort_over_limit: "downgrade".into(),
            reasoning_effort_mappings: json!({}),
            require_oauth_only: false,
            policy_rev: 1,
        }
    }

    fn sample_account(auth_type: AccountAuthType, creds: Value, extra: Value) -> AccountSnapshot {
        AccountSnapshot {
            id: 42,
            name: "acc-unit".into(),
            auth_type,
            status: "active".into(),
            error_message: None,
            credentials: creds,
            extra,
            proxy_id: None,
            priority: 1,
            concurrency: 5,
            load_factor: Decimal::ONE,
            rate_multiplier: Decimal::ONE,
            schedulable: true,
            expires_at: None,
            auto_pause_on_expired: true,
            rate_limit_reset_at: None,
            overload_until: None,
            temp_unschedulable_until: None,
            temp_unschedulable_reason: None,
            parent_account_id: None,
            quota_dimension: "global".into(),
            group_ids: vec![1],
            credential_error: None,
        }
    }

    #[test]
    fn test_redact_url_for_log_strips_secrets_and_query() {
        assert_eq!(
            redact_url_for_log("https://user:secret@api.openai.com/v1/responses?api_key=abc#frag"),
            "https://api.openai.com/v1/responses"
        );
        assert_eq!(
            redact_url_for_log("http://127.0.0.1:8080/v1/models?token=123"),
            "http://127.0.0.1:8080/v1/models"
        );
        assert_eq!(redact_url_for_log("not a valid url"), "<invalid-url>");
    }

    #[tokio::test]
    async fn test_precompressed_models_negotiation_cache_and_roundtrip() {
        // 1. Accept-Encoding negotiation respects q-values, exclusions, and preference order
        let mk_hdr = |ae: &str| {
            let mut h = HeaderMap::new();
            h.insert(header::ACCEPT_ENCODING, HeaderValue::from_str(ae).unwrap());
            h
        };
        assert_eq!(negotiate_precompressed_encoding(&HeaderMap::new()), None);
        assert_eq!(negotiate_precompressed_encoding(&mk_hdr("gzip, deflate, br")), Some("br"));
        assert_eq!(negotiate_precompressed_encoding(&mk_hdr("gzip;q=1.0, br;q=0.5")), Some("gzip"));
        assert_eq!(negotiate_precompressed_encoding(&mk_hdr("zstd, gzip")), Some("zstd"));
        assert_eq!(negotiate_precompressed_encoding(&mk_hdr("br;q=0, gzip;q=0, zstd;q=0")), None);
        assert_eq!(negotiate_precompressed_encoding(&mk_hdr("br;q=0, *")), Some("zstd"));
        // RFC 9110 §12.5.3 identity preference, alias merging, multi-header & strict qvalue parsing
        assert_eq!(negotiate_precompressed_encoding(&mk_hdr("identity;q=1.0, gzip;q=0.5")), None);
        assert_eq!(negotiate_precompressed_encoding(&mk_hdr("identity;q=0.5, gzip;q=0.5")), Some("gzip"));
        assert_eq!(negotiate_precompressed_encoding(&mk_hdr("zstd, identity;q=0")), Some("zstd"));
        assert_eq!(negotiate_precompressed_encoding(&mk_hdr("br;q=0, zstd;q=0, gzip;q=0.5, *;q=1.0")), None);
        assert_eq!(negotiate_precompressed_encoding(&mk_hdr("gzip;q=1.0, x-gzip;q=0.5")), Some("gzip"));
        assert_eq!(negotiate_precompressed_encoding(&mk_hdr("gzip;q=+0.5, br;q=-0.0, zstd;q=1e-1")), None);
        assert_eq!(negotiate_precompressed_encoding(&mk_hdr("gzip;q=.5, br;q=0.1234")), None);
        let mut multi_h = HeaderMap::new();
        multi_h.append(header::ACCEPT_ENCODING, HeaderValue::from_static("gzip;q=0.4"));
        multi_h.append(header::ACCEPT_ENCODING, HeaderValue::from_static("zstd;q=0.9"));
        assert_eq!(negotiate_precompressed_encoding(&multi_h), Some("zstd"));
        assert_eq!(parse_rfc9110_qvalue("1.000"), Some(1000));
        assert_eq!(parse_rfc9110_qvalue("0.125"), Some(125));
        assert_eq!(parse_rfc9110_qvalue("1.001"), None);
        assert_eq!(parse_rfc9110_qvalue("+0.5"), None);

        // 2. Large manifest precompresses & caches across br / gzip / zstd with RFC 9110 §8.8.3.3
        //    representation-scoped strong ETags and lossless round-trip parity.
        let cache = AppState::build_models_encoded_l1();
        let body = serde_json::to_string(&json!({
            "models": (0..64).map(|i| json!({
                "slug": format!("gpt-5.{i}"),
                "description": "High-performance coding model manifest entry for zero-copy cache verification"
            })).collect::<Vec<_>>()
        }))
        .unwrap();
        let etag = compute_etag(body.as_bytes());

        let mut seen_etags = std::collections::HashSet::new();
        for enc in ["br", "gzip", "zstd"] {
            let expected_rep_etag = representation_etag(&etag, Some(enc));
            let resp = build_cached_json_response_precompressed(
                &cache,
                &mk_hdr(enc),
                &etag,
                body.clone(),
                "HIT-L1",
            )
            .await
            .unwrap_or_else(|e| panic!("precompressed response failed for {enc}: {}", e.0));
            assert_eq!(resp.status(), StatusCode::OK);
            assert_eq!(
                resp.headers()
                    .get(header::CONTENT_ENCODING)
                    .and_then(|v| v.to_str().ok()),
                Some(enc)
            );
            assert_eq!(
                resp.headers()
                    .get(header::ETAG)
                    .and_then(|v| v.to_str().ok()),
                Some(expected_rep_etag.as_str()),
                "RFC 9110 §8.8.3.3: strong ETag must be unique per Content-Encoding"
            );
            assert_eq!(
                resp.headers()
                    .get("x-models-etag")
                    .and_then(|v| v.to_str().ok()),
                Some(etag.as_str()),
                "x-models-etag must remain raw catalog digest for Codex CLI"
            );
            assert!(seen_etags.insert(expected_rep_etag.clone()));
            let bytes = axum::body::to_bytes(resp.into_body(), 2 * 1024 * 1024)
                .await
                .unwrap();
            assert!(bytes.len() < body.len());
            assert!(cache.get(&(etag.clone(), enc)).await.flatten().is_some());

            // Verify lossless decompression parity
            let decoded = match enc {
                "br" => {
                    let mut out = Vec::new();
                    let mut dec = brotli::Decompressor::new(bytes.as_ref(), 4096);
                    std::io::Read::read_to_end(&mut dec, &mut out).unwrap();
                    out
                }
                "gzip" => {
                    let mut out = Vec::new();
                    let mut dec = flate2::read::GzDecoder::new(bytes.as_ref());
                    std::io::Read::read_to_end(&mut dec, &mut out).unwrap();
                    out
                }
                "zstd" => zstd::stream::decode_all(bytes.as_ref()).unwrap(),
                _ => unreachable!(),
            };
            assert_eq!(decoded, body.as_bytes(), "roundtrip mismatch for {enc}");
        }

        // 3a. Matching representation ETag (including across multiple `If-None-Match` headers per RFC 9110 §13.1.2)
        //     returns 304 Not Modified with representation ETag & raw x-models-etag
        let br_rep_etag = representation_etag(&etag, Some("br"));
        let mut h304 = mk_hdr("br, gzip");
        h304.append(header::IF_NONE_MATCH, HeaderValue::from_static("\"other-etag\""));
        h304.append(header::IF_NONE_MATCH, HeaderValue::from_str(&br_rep_etag).unwrap());
        let r304 = build_cached_json_response_precompressed(
            &cache,
            &h304,
            &etag,
            body.clone(),
            "HIT-L1",
        )
        .await
        .unwrap_or_else(|e| panic!("304 response failed: {}", e.0));
        assert_eq!(r304.status(), StatusCode::NOT_MODIFIED);
        assert!(r304.headers().get(header::CONTENT_ENCODING).is_none());
        assert_eq!(
            r304.headers().get(header::ETAG).and_then(|v| v.to_str().ok()),
            Some(br_rep_etag.as_str())
        );
        assert_eq!(
            r304.headers().get("x-models-etag").and_then(|v| v.to_str().ok()),
            Some(etag.as_str())
        );

        // 3b. Cross-encoding If-None-Match (e.g., gzip ETag sent with Accept-Encoding: br) MUST NOT return 304
        let gzip_rep_etag = representation_etag(&etag, Some("gzip"));
        let mut h_cross = mk_hdr("br");
        h_cross.insert(header::IF_NONE_MATCH, HeaderValue::from_str(&gzip_rep_etag).unwrap());
        let r_cross = build_cached_json_response_precompressed(
            &cache,
            &h_cross,
            &etag,
            body.clone(),
            "HIT-L1",
        )
        .await
        .unwrap_or_else(|e| panic!("cross-encoding response failed: {}", e.0));
        assert_eq!(r_cross.status(), StatusCode::OK);
        assert_eq!(
            r_cross.headers().get(header::CONTENT_ENCODING).and_then(|v| v.to_str().ok()),
            Some("br")
        );
        assert_eq!(
            r_cross.headers().get(header::ETAG).and_then(|v| v.to_str().ok()),
            Some(br_rep_etag.as_str())
        );

        // 3c. Concurrent cache miss coalesces cleanly via Moka future::Cache singleflight
        let cold_cache = AppState::build_models_encoded_l1();
        let h_br_conc = mk_hdr("br");
        let (c1, c2, c3) = tokio::join!(
            build_cached_json_response_precompressed(&cold_cache, &h_br_conc, &etag, body.clone(), "MISS"),
            build_cached_json_response_precompressed(&cold_cache, &h_br_conc, &etag, body.clone(), "MISS"),
            build_cached_json_response_precompressed(&cold_cache, &h_br_conc, &etag, body.clone(), "MISS"),
        );
        for r in [c1, c2, c3] {
            let resp = r.unwrap_or_else(|e| panic!("concurrent br failed: {}", e.0));
            assert_eq!(resp.status(), StatusCode::OK);
            assert_eq!(
                resp.headers().get(header::ETAG).and_then(|v| v.to_str().ok()),
                Some(br_rep_etag.as_str())
            );
        }

        // 4. Small payload (< 1024B) stays uncompressed with raw identity ETag
        let small = r#"{"models":[]}"#.to_string();
        let small_etag = compute_etag(small.as_bytes());
        let r_small = build_cached_json_response_precompressed(
            &cache,
            &mk_hdr("br, gzip"),
            &small_etag,
            small,
            "HIT-L1",
        )
        .await
        .unwrap_or_else(|e| panic!("small response failed: {}", e.0));
        assert_eq!(r_small.status(), StatusCode::OK);
        assert!(r_small.headers().get(header::CONTENT_ENCODING).is_none());
        assert_eq!(
            r_small.headers().get(header::ETAG).and_then(|v| v.to_str().ok()),
            Some(small_etag.as_str())
        );
        assert_eq!(
            r_small.headers().get(header::VARY).and_then(|v| v.to_str().ok()),
            Some("Authorization, x-api-key, Accept-Encoding")
        );
    }

    #[test]
    fn test_classify_sse_stage_timeout_exit_distinguishes_progressive_and_slow_reasoning() {
        // High-reasoning request that received progress lifecycle events and hit the 1.2s cap
        // MUST report ProgressiveCommit (not SlowReasoningCommit).
        assert!(matches!(
            classify_sse_stage_timeout_exit(true, false, true, true, 0, 3, 0),
            SseStageExit::ProgressiveCommit
        ));
        // High-reasoning request with zero progress events hitting the 15s cap still reports SlowReasoningCommit.
        assert!(matches!(
            classify_sse_stage_timeout_exit(true, false, false, false, 0, 0, 0),
            SseStageExit::SlowReasoningCommit
        ));
        // Non-high-reasoning request hitting safety_buffering without progress commit reports SlowReasoningCommit.
        assert!(matches!(
            classify_sse_stage_timeout_exit(false, true, false, false, 0, 1, 0),
            SseStageExit::SlowReasoningCommit
        ));
        // Normal request with zero progress events times out cleanly for failover.
        assert!(matches!(
            classify_sse_stage_timeout_exit(false, false, false, false, 0, 0, 0),
            SseStageExit::FirstOutputTimeout
        ));
    }

    #[tokio::test]
    async fn test_prewarm_models_encoded_and_predial_debounce_and_match_key() {
        // 1. Prewarm populates br / zstd / gzip entries cleanly and respects cancellation
        let cache = AppState::build_models_encoded_l1();
        let body = serde_json::to_string(&json!({
            "models": (0..64).map(|i| json!({
                "slug": format!("gpt-5.{i}"),
                "description": "Prewarmed model catalog entry for zero-copy singleflight verification"
            })).collect::<Vec<_>>()
        }))
        .unwrap();
        let etag = compute_etag(body.as_bytes());
        let shutdown = tokio_util::sync::CancellationToken::new();
        prewarm_models_encoded_into_cache(&cache, &shutdown, &etag, Bytes::from(body.into_bytes()))
            .await;
        for enc in ["br", "zstd", "gzip"] {
            assert!(
                cache.get(&(etag.clone(), enc)).await.flatten().is_some(),
                "prewarm must populate {enc} entry"
            );
        }

        // Cancelled shutdown token stops prewarm immediately
        let cache2 = AppState::build_models_encoded_l1();
        let shutdown_cancelled = tokio_util::sync::CancellationToken::new();
        shutdown_cancelled.cancel();
        prewarm_models_encoded_into_cache(
            &cache2,
            &shutdown_cancelled,
            "\"cancelled\"",
            Bytes::from(vec![b'a'; 4096]),
        )
        .await;
        assert!(cache2.get(&("\"cancelled\"".into(), "br")).await.is_none());

        // 2. Per-(node_id, api_key_id) debounce & 30s admission rejection backoff
        let node = format!("node-predial-test-{}", Uuid::now_v7().simple());
        let t0 = Instant::now();
        assert!(allow_ws_predial_debounce(&node, 101, t0));
        assert!(
            !allow_ws_predial_debounce(&node, 101, t0 + std::time::Duration::from_secs(1)),
            "within 3s debounce window must be suppressed"
        );
        assert!(
            allow_ws_predial_debounce(&node, 101, t0 + std::time::Duration::from_secs(4)),
            "after 3s debounce window must allow again"
        );
        record_ws_predial_admission_backoff(&node, 101, t0 + std::time::Duration::from_secs(4));
        assert!(
            !allow_ws_predial_debounce(&node, 101, t0 + std::time::Duration::from_secs(20)),
            "within 30s admission backoff must suppress speculative pre-dial"
        );
        assert!(
            allow_ws_predial_debounce(&node, 101, t0 + std::time::Duration::from_secs(35)),
            "after 30s admission backoff must allow again"
        );

        // 3. PredialMatchKey strictly distinguishes proxy fingerprint, fallback_mode, and x-codex-turn-state
        let mk_px = |host: &str, fb: &str| ProxySnapshot {
            id: 9,
            name: "px".into(),
            protocol: "socks5".into(),
            host: host.into(),
            port: 1080,
            username: None,
            password_plain: None,
            fallback_mode: fb.into(),
            backup_proxy_id: None,
            status: "active".into(),
        };
        let p1 = mk_px("1.1.1.1", "reject");
        let p2 = mk_px("2.2.2.2", "reject");
        let p3 = mk_px("1.1.1.1", "direct");
        let k_base = PredialMatchKey::build(1, Some(&p1), None, "ck".into(), Some("ts1".into()));
        let k_host_changed =
            PredialMatchKey::build(1, Some(&p2), None, "ck".into(), Some("ts1".into()));
        let k_fb_changed =
            PredialMatchKey::build(1, Some(&p3), None, "ck".into(), Some("ts1".into()));
        let k_ts_changed = PredialMatchKey::build(1, Some(&p1), None, "ck".into(), None);
        assert_ne!(k_base, k_host_changed, "same proxy_id with changed host must not match");
        assert_ne!(k_base, k_fb_changed, "changed fallback_mode must not match");
        assert_ne!(k_base, k_ts_changed, "different x-codex-turn-state attachment must not match");

        // 4. `return_or_close_predial_conn` skips checkin during graceful shutdown and checks in when active
        let ws_app = axum::Router::new().route(
            "/ws",
            axum::routing::get(|ws: WebSocketUpgrade| async move {
                ws.on_upgrade(|mut sock| async move {
                    while let Some(Ok(_)) = sock.recv().await {}
                })
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, ws_app).await;
        });
        let http_pool = apicloud_openai::pool::UpstreamClientPool::new();
        let ws_pool = UpstreamWsPool::new();
        let ws_url = format!("ws://{addr}/ws");
        let k_shut = UpstreamWsPool::make_key(88, None, "shut".into());
        let ep = ws_pool.eviction_epoch();
        let c1 = ws_pool
            .checkout_or_dial(&http_pool, k_shut.clone(), false, None, &ws_url, "tok", &[], true)
            .await
            .unwrap();
        let shut_tok = tokio_util::sync::CancellationToken::new();
        shut_tok.cancel();
        return_or_close_predial_conn(&ws_pool, &shut_tok, c1, ep).await;
        assert!(
            !ws_pool.has_idle(&k_shut).await,
            "cancelled shutdown_token must close predial socket instead of checking into ws_pool"
        );
        let c2 = ws_pool
            .checkout_or_dial(&http_pool, k_shut.clone(), false, None, &ws_url, "tok", &[], true)
            .await
            .unwrap();
        let active_tok = tokio_util::sync::CancellationToken::new();
        return_or_close_predial_conn(&ws_pool, &active_tok, c2, ep).await;
        assert!(
            ws_pool.has_idle(&k_shut).await,
            "active shutdown_token must check healthy predial socket into ws_pool"
        );
        ws_pool.evict_all();
        srv.abort();
    }

    #[test]
    fn test_build_apikey_ws_url_all_schemes_and_errors() {
        assert_eq!(
            build_apikey_ws_url("https://api.openai.com").unwrap(),
            "wss://api.openai.com/v1/responses"
        );
        assert_eq!(
            build_apikey_ws_url("https://api.openai.com/v1/").unwrap(),
            "wss://api.openai.com/v1/responses"
        );
        assert_eq!(
            build_apikey_ws_url("http://127.0.0.1:9000?foo=bar#baz").unwrap(),
            "ws://127.0.0.1:9000/v1/responses"
        );
        assert_eq!(
            build_apikey_ws_url("ws://127.0.0.1:9000/v1").unwrap(),
            "ws://127.0.0.1:9000/v1/responses"
        );
        assert_eq!(
            build_apikey_ws_url("wss://relay.example.com/custom").unwrap(),
            "wss://relay.example.com/custom/v1/responses"
        );
        assert!(build_apikey_ws_url("ftp://example.com").is_err());
        assert!(build_apikey_ws_url(":::invalid:::").is_err());
    }

    #[test]
    fn test_classify_client_4xx_category_exhaustive() {
        assert_eq!(classify_client_4xx_category(500, "err"), ErrorCategory::Upstream5xx);
        assert_eq!(classify_client_4xx_category(503, "err"), ErrorCategory::Upstream5xx);
        assert_eq!(classify_client_4xx_category(404, "not found"), ErrorCategory::NotFound);
        assert_eq!(
            classify_client_4xx_category(400, "context_length_exceeded"),
            ErrorCategory::ContextLimit
        );
        assert_eq!(
            classify_client_4xx_category(400, "Exceeds maximum context length"),
            ErrorCategory::ContextLimit
        );
        assert_eq!(
            classify_client_4xx_category(400, "exceeds context window"),
            ErrorCategory::ContextLimit
        );
        assert_eq!(
            classify_client_4xx_category(400, "content_policy violation"),
            ErrorCategory::ContentPolicy
        );
        assert_eq!(
            classify_client_4xx_category(400, "violates usage policy"),
            ErrorCategory::ContentPolicy
        );
        assert_eq!(
            classify_client_4xx_category(400, "rejected by safety system"),
            ErrorCategory::ContentPolicy
        );
        assert_eq!(
            classify_client_4xx_category(400, "prompt was flagged"),
            ErrorCategory::ContentPolicy
        );
        assert_eq!(
            classify_client_4xx_category(400, "model_not_found"),
            ErrorCategory::ModelUnsupported
        );
        assert_eq!(
            classify_client_4xx_category(400, "The model does not exist"),
            ErrorCategory::ModelUnsupported
        );
        assert_eq!(
            classify_client_4xx_category(400, "unsupported model requested"),
            ErrorCategory::ModelUnsupported
        );
        assert_eq!(
            classify_client_4xx_category(400, "invalid temperature value"),
            ErrorCategory::InvalidRequest
        );
    }

    #[test]
    fn test_sanitize_upstream_error_message_utf8_and_pointers() {
        assert_eq!(
            sanitize_upstream_error_message("raw stack trace", 502),
            "Upstream AI service is temporarily unavailable. Please retry shortly."
        );
        assert_eq!(
            sanitize_upstream_error_message(r#"{"error":{"message":"bad param"}}"#, 400),
            "bad param"
        );
        assert_eq!(
            sanitize_upstream_error_message(
                r#"{"response":{"error":{"message":"nested msg"}}}"#,
                400
            ),
            "nested msg"
        );
        assert_eq!(
            sanitize_upstream_error_message(r#"{"message":"top level msg"}"#, 400),
            "top level msg"
        );
        // UTF-8 multi-byte > 300 chars must truncate safely at char boundary without panicking
        let long_cjk = "错".repeat(400);
        let raw_cjk = json!({"error": {"message": long_cjk}}).to_string();
        let sanitized = sanitize_upstream_error_message(&raw_cjk, 400);
        assert_eq!(sanitized.chars().count(), 300);
        // Blank or non-JSON falls back cleanly
        assert_eq!(
            sanitize_upstream_error_message(r#"{"error":{"message":"   "}}"#, 400),
            "Upstream rejected the request parameters."
        );
        assert_eq!(
            sanitize_upstream_error_message("plain text error", 400),
            "Upstream rejected the request parameters."
        );
    }

    #[test]
    fn test_sanitize_codex_client_version_semver_boundaries() {
        assert_eq!(sanitize_codex_client_version(Some("0.177.3"), "0.100.0"), "0.177.3");
        assert_eq!(
            sanitize_codex_client_version(Some("1.2.3-beta.1"), "0.100.0"),
            "1.2.3-beta.1"
        );
        assert_eq!(sanitize_codex_client_version(None, "0.100.0"), "0.100.0");
        assert_eq!(sanitize_codex_client_version(Some(""), "0.100.0"), "0.100.0");
        assert_eq!(sanitize_codex_client_version(Some("1.2"), "0.100.0"), "0.100.0");
        assert_eq!(sanitize_codex_client_version(Some("1.2.3.4"), "0.100.0"), "0.100.0");
        assert_eq!(
            sanitize_codex_client_version(Some("1.2.3?inject=1"), "0.100.0"),
            "0.100.0"
        );
        assert_eq!(
            sanitize_codex_client_version(Some("12345.0.0"), "0.100.0"),
            "0.100.0"
        );
        assert_eq!(
            sanitize_codex_client_version(Some("1.2.3-very-long-prerelease-tag-overflow"), "0.100.0"),
            "0.100.0"
        );
    }

    #[test]
    fn test_filter_codex_manifest_by_allowlist() {
        let mut g = sample_group();
        let raw = r#"{"models":[{"slug":"gpt-5.4"},{"id":"gpt-4o"},{"slug":"o3"},{"slug":""}]}"#;
        // Disabled allowlist returns raw unchanged
        assert_eq!(filter_codex_manifest_by_allowlist(raw, &g), raw);

        // Enabled allowlist retains only matching non-empty slug/id entries
        g.model_allowlist = ModelAllowlist {
            enabled: true,
            models: vec!["gpt-5.*".into(), "gpt-4o".into()],
        };
        let filtered: Value =
            serde_json::from_str(&filter_codex_manifest_by_allowlist(raw, &g)).unwrap();
        let models = filtered["models"].as_array().unwrap();
        assert_eq!(models.len(), 2);
        assert_eq!(models[0]["slug"], "gpt-5.4");
        assert_eq!(models[1]["id"], "gpt-4o");

        // Malformed JSON passes through untouched
        assert_eq!(filter_codex_manifest_by_allowlist("not-json", &g), "not-json");
    }

    #[test]
    fn test_select_image_unit_price_all_tiers_and_zero_fallback() {
        let mut g = sample_group();
        assert_eq!(select_image_unit_price(&g, Some("1024x1024")), Decimal::new(4, 2));
        assert_eq!(select_image_unit_price(&g, Some("2048x1024")), Decimal::new(8, 2));
        assert_eq!(select_image_unit_price(&g, Some("4096X4096")), Decimal::new(16, 2));
        assert_eq!(select_image_unit_price(&g, Some("auto")), Decimal::new(8, 2));
        assert_eq!(select_image_unit_price(&g, None), Decimal::new(4, 2));

        // When 2k is 0, `auto` falls back to 1k; when 1k is also 0, falls back to $0.04
        g.image_price_2k = Decimal::ZERO;
        assert_eq!(select_image_unit_price(&g, Some("auto")), Decimal::new(4, 2));
        g.image_price_1k = Decimal::ZERO;
        assert_eq!(select_image_unit_price(&g, Some("auto")), Decimal::new(4, 2));
        assert_eq!(select_image_unit_price(&g, Some("1024x1024")), Decimal::new(4, 2));
    }

    #[tokio::test]
    async fn test_extract_image_request_params_json_multipart_and_errors() {
        // 1. JSON with explicit fields + clamping n to 10
        let mut h = HeaderMap::new();
        h.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
        let (m, sz, n, parsed) = extract_image_request_params(
            &h,
            Bytes::from_static(br#"{"model":"gpt-image-1","size":"2048x2048","n":99}"#),
        )
        .await
        .unwrap();
        assert_eq!(m, "gpt-image-1");
        assert_eq!(sz.as_deref(), Some("2048x2048"));
        assert_eq!(n, 10);
        assert!(parsed.is_some());

        // Default model when omitted
        let (m_def, _, n_def, _) =
            extract_image_request_params(&HeaderMap::new(), Bytes::from_static(br#"{"prompt":"hi"}"#))
                .await
                .unwrap();
        assert_eq!(m_def, "gpt-image-1");
        assert_eq!(n_def, 1);

        // NUL byte rejected
        assert!(
            extract_image_request_params(
                &h,
                Bytes::from_static(br#"{"model":"gpt-image-1\u0000x"}"#),
            )
            .await
            .is_err()
        );

        // 2. Multipart valid with uppercase BOUNDARY and extra binary field
        let mut mp_h = HeaderMap::new();
        mp_h.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("multipart/form-data; BOUNDARY=TESTB"),
        );
        let mp_body = "--TESTB\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\ngpt-image-1\r\n--TESTB\r\nContent-Disposition: form-data; name=\"size\"\r\n\r\n4096x4096\r\n--TESTB\r\nContent-Disposition: form-data; name=\"n\"\r\n\r\n3\r\n--TESTB\r\nContent-Disposition: form-data; name=\"image\"; filename=\"i.png\"\r\n\r\nBIN\r\n--TESTB--\r\n";
        let (mp_m, mp_sz, mp_n, mp_json) =
            extract_image_request_params(&mp_h, Bytes::from(mp_body))
                .await
                .unwrap();
        assert_eq!(mp_m, "gpt-image-1");
        assert_eq!(mp_sz.as_deref(), Some("4096x4096"));
        assert_eq!(mp_n, 3);
        assert!(mp_json.is_none());

        // Multipart missing boundary -> 400
        let mut bad_mp_h = HeaderMap::new();
        bad_mp_h.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("multipart/form-data"),
        );
        assert!(
            extract_image_request_params(&bad_mp_h, Bytes::from_static(b"x"))
                .await
                .is_err()
        );

        // Unsupported Content-Type -> 400
        let mut txt_h = HeaderMap::new();
        txt_h.insert(header::CONTENT_TYPE, HeaderValue::from_static("text/plain"));
        assert!(
            extract_image_request_params(&txt_h, Bytes::from_static(b"hello"))
                .await
                .is_err()
        );
    }

    #[test]
    fn test_prepare_upstream_chat_passthrough_and_errors() {
        let acc = sample_account(
            AccountAuthType::Apikey,
            json!({"api_key": "sk-up", "base_url": "https://relay.example.com/v1"}),
            json!({}),
        );
        let (url, body, is_oauth, bearer, hdrs) = prepare_upstream_chat_passthrough(
            &acc,
            &json!({"model": "gpt-4o", "messages": []}),
            "gpt-4o-mapped",
            Some("priority"),
        )
        .unwrap();
        assert_eq!(url, "https://relay.example.com/v1/chat/completions");
        assert!(!is_oauth);
        assert_eq!(bearer, "sk-up");
        assert!(hdrs.is_empty());
        let parsed: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(parsed["model"], "gpt-4o-mapped");
        assert_eq!(parsed["service_tier"], "priority");

        let no_key_acc = sample_account(AccountAuthType::Apikey, json!({}), json!({}));
        assert!(
            prepare_upstream_chat_passthrough(&no_key_acc, &json!({}), "gpt-4o", None).is_err()
        );
    }

    #[test]
    fn test_build_cached_json_response_etag_matching() {
        let etag = "\"abc123\"";
        let resp_ok =
            build_cached_json_response(&HeaderMap::new(), etag, "{}".into(), "MISS")
                .ok()
                .expect("200 cached response");
        assert_eq!(resp_ok.status(), StatusCode::OK);
        assert_eq!(
            resp_ok.headers().get("x-cache-status").unwrap(),
            "MISS"
        );

        let mut h_inm = HeaderMap::new();
        h_inm.insert(header::IF_NONE_MATCH, HeaderValue::from_static("W/\"abc123\""));
        let resp_304 = build_cached_json_response(&h_inm, etag, "{}".into(), "HIT-L1")
            .ok()
            .expect("304 cached response");
        assert_eq!(resp_304.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(
            resp_304.headers().get("x-cache-status").unwrap(),
            "HIT-L1"
        );
    }

    #[test]
    fn test_check_inbound_and_codex_client_gates() {
        let policy = CodexClientPolicy::default();
        let mut h_codex = HeaderMap::new();
        h_codex.insert(
            header::USER_AGENT,
            HeaderValue::from_static("codex_cli_rs/0.177.3 (macOS; arm64)"),
        );
        let kind = check_inbound_client_gate(&h_codex, &policy).unwrap();
        assert_eq!(kind, InboundClientKind::CodexOfficial);

        let mut h_curl = HeaderMap::new();
        h_curl.insert(header::USER_AGENT, HeaderValue::from_static("curl/8.7.1"));
        assert!(check_inbound_client_gate(&h_curl, &policy).is_err());

        let oauth_codex_only = sample_account(
            AccountAuthType::Oauth,
            json!({"access_token": "tok"}),
            json!({"codex_cli_only": true}),
        );
        assert!(check_codex_client_gate(InboundClientKind::CodexOfficial, &oauth_codex_only, &policy).is_ok());
        assert!(check_codex_client_gate(InboundClientKind::OpenAiSdk, &oauth_codex_only, &policy).is_err());
    }

    #[tokio::test]
    async fn test_prepare_upstream_responses_request_oauth_and_turn_state_provenance() {
        let Ok(test_db_url) = std::env::var("TEST_DATABASE_URL") else {
            return;
        };
        let Ok(test_redis_url) = std::env::var("TEST_REDIS_URL") else {
            return;
        };
        let allow_destructive = std::env::var("APICLOUD_ALLOW_DESTRUCTIVE_TESTS")
            .ok()
            .is_some_and(|v| matches!(v.as_str(), "1" | "true" | "TRUE" | "yes"));
        if !allow_destructive {
            let db_name = test_db_url
                .rsplit('/')
                .next()
                .unwrap_or("")
                .split('?')
                .next()
                .unwrap_or("");
            let redis_db = test_redis_url
                .rsplit('/')
                .next()
                .unwrap_or("0")
                .split('?')
                .next()
                .unwrap_or("0");
            assert!(
                !db_name.is_empty() && db_name != "apicloud" && !redis_db.is_empty() && redis_db != "0",
                "Refusing to run gateway_routes unit test against default DB/Redis 0"
            );
        }
        let cfg = Arc::new(apicloud_core::config::BootstrapConfig {
            server_host: "127.0.0.1".into(),
            server_port: 0,
            database_url: test_db_url,
            database_max_connections: 4,
            redis_url: test_redis_url,
            jwt_secret: "unit-jwt-secret-0123456789abcdef0123456789".into(),
            jwt_expire_hours: 24,
            encryption_key: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".into(),
            admin_email: "admin@test.local".into(),
            admin_password: "AdminPassword123!".into(),
            api_key_prefix: "sk-".into(),
            timezone: chrono_tz::Asia::Shanghai,
            static_dir: "/nonexistent-static".into(),
            trust_proxy_headers: false,
            email_verification_mode: apicloud_core::config::EmailVerificationMode::DevLog,
            smtp: Default::default(),
            max_body_size_bytes: 8 * 1024 * 1024,
            body_memory_budget_mb: 16,
            cors_allowed_origins: Vec::new(),
            public_base_url: None,
        });
        let state = crate::init_app_state(cfg, Arc::new(|_| {}), false)
            .await
            .unwrap();
        let codex_cfg = CodexClientPolicy::default();

        let oauth_acc = sample_account(
            AccountAuthType::Oauth,
            json!({
                "access_token": "oauth-tok-xyz",
                "chatgpt_account_id": "acct_123"
            }),
            json!({
                "codex_fingerprint_mode": "session",
                "codex_fingerprint_seed": "11111111-2222-4333-8444-555555555555"
            }),
        );
        let mut inbound = HeaderMap::new();
        inbound.insert("conversation_id", HeaderValue::from_static("conv_1"));
        inbound.insert("x-responses-lite", HeaderValue::from_static("1"));
        inbound.insert("x-codex-turn-state", HeaderValue::from_static("ts_secret"));
        inbound.insert("x-oai-attestation", HeaderValue::from_static("att_secret"));
        inbound.insert("traceparent", HeaderValue::from_static("00-abcd-ef01-01"));

        let req_val = json!({"model": "gpt-5.4", "input": "hello"});
        let raw_bytes = Bytes::from(req_val.to_string());

        // 1. R2-072 fail-closed: when provenance cache has NO entry, `x-codex-turn-state` MUST NOT be forwarded!
        let (url, body, is_oauth, bearer, hdrs) = prepare_upstream_responses_request(
            &state,
            &oauth_acc,
            &req_val,
            &raw_bytes,
            false,
            "gpt-5.4",
            false,
            Some("priority"),
            &inbound,
            Some("sticky_abc"),
            77,
            &codex_cfg,
        )
        .unwrap();
        assert_eq!(url, CHATGPT_CODEX_RESPONSES_URL);
        assert!(is_oauth);
        assert_eq!(bearer, "oauth-tok-xyz");
        assert!(hdrs.iter().any(|(k, v)| k == "chatgpt-account-id" && v == "acct_123"));
        let body_v: Value = serde_json::from_slice(&body).unwrap();
        let converged_sid = body_v["client_metadata"]["session_id"]
            .as_str()
            .expect("session fingerprint mode must converge client_metadata.session_id");
        assert_ne!(converged_sid, "conv_1");
        assert!(
            hdrs.iter()
                .any(|(k, v)| k == "conversation_id" && v == converged_sid),
            "session fingerprint mode must converge conversation_id to match session_id"
        );
        assert!(
            !hdrs.iter().any(|(k, _)| k == "x-codex-turn-state"),
            "R2-072: missing provenance must NOT forward x-codex-turn-state"
        );
        assert!(
            hdrs.iter().any(|(k, _)| k.eq_ignore_ascii_case("x-codex-installation-id")),
            "session fingerprint mode must converge x-codex-installation-id"
        );
        assert!(
            !hdrs.iter().any(|(k, _)| k.eq_ignore_ascii_case("x-oai-attestation")
                || k.eq_ignore_ascii_case("traceparent")),
            "session fingerprint mode must strip attestation and traceparent"
        );
        assert_eq!(body_v["parallel_tool_calls"], json!(false));

        // 2. Provenance owned by DIFFERENT account -> STILL blocked
        state
            .caches
            .turn_state_provenance
            .insert((77, "sticky_abc".into()), 999);
        let (_, _, _, _, hdrs_diff) = prepare_upstream_responses_request(
            &state,
            &oauth_acc,
            &req_val,
            &raw_bytes,
            false,
            "gpt-5.4",
            true, // compact URL
            None,
            &inbound,
            Some("sticky_abc"),
            77,
            &codex_cfg,
        )
        .unwrap();
        assert!(!hdrs_diff.iter().any(|(k, _)| k == "x-codex-turn-state"));

        // 3. Provenance owned by SAME account (42) -> forwarded!
        state
            .caches
            .turn_state_provenance
            .insert((77, "sticky_abc".into()), 42);
        let (url_cmp, _, _, _, hdrs_same) = prepare_upstream_responses_request(
            &state,
            &oauth_acc,
            &req_val,
            &raw_bytes,
            false,
            "gpt-5.4",
            true,
            None,
            &inbound,
            Some("sticky_abc"),
            77,
            &codex_cfg,
        )
        .unwrap();
        assert_eq!(url_cmp, CHATGPT_CODEX_COMPACT_URL);
        assert!(hdrs_same.iter().any(|(k, v)| k == "x-codex-turn-state" && v == "ts_secret"));

        // 4. API Key zero-copy vs rewrite & missing credentials error
        let apikey_acc = sample_account(
            AccountAuthType::Apikey,
            json!({"api_key": "sk-k", "base_url": "http://127.0.0.1:9999/v1"}),
            json!({}),
        );
        let (ak_url, ak_body, ak_oauth, _, _) = prepare_upstream_responses_request(
            &state,
            &apikey_acc,
            &req_val,
            &raw_bytes,
            false,
            "gpt-5.4",
            true,
            None,
            &HeaderMap::new(),
            None,
            77,
            &codex_cfg,
        )
        .unwrap();
        assert_eq!(ak_url, "http://127.0.0.1:9999/v1/responses/compact");
        assert!(!ak_oauth);
        assert_eq!(ak_body, raw_bytes);

        let missing_ak = sample_account(AccountAuthType::Apikey, json!({}), json!({}));
        assert!(
            prepare_upstream_responses_request(
                &state,
                &missing_ak,
                &req_val,
                &raw_bytes,
                false,
                "gpt-5.4",
                false,
                None,
                &HeaderMap::new(),
                None,
                77,
                &codex_cfg,
            )
            .is_err()
        );

        let missing_oauth = sample_account(AccountAuthType::Oauth, json!({}), json!({}));
        assert!(
            prepare_upstream_responses_request(
                &state,
                &missing_oauth,
                &req_val,
                &raw_bytes,
                false,
                "gpt-5.4",
                false,
                None,
                &HeaderMap::new(),
                None,
                77,
                &codex_cfg,
            )
            .is_err()
        );

        // 5. AdmissionGuard::refresh_slots & Drop settlement path (RAII safety on cancel/drop)
        let now = Utc::now();
        let guard = AdmissionGuard::new(
            state.clone(),
            SettleParams {
                user_id: 9001,
                api_key_id: 9002,
                group_id: 1,
                req_id: "req_unit_drop".into(),
                actual_cost_micros: 0,
                now_sec: now.timestamp(),
                admitted_at_sec: now.timestamp(),
                today_midnight_tz_sec: now.timestamp() - 60,
                week_monday_midnight_tz_sec: now.timestamp() - 60,
                account_id: Some(42),
                sticky_session_hash: Some("sh".into()),
                sticky_ttl_sec: 60,
                expected_prev_sticky_account: None,
            },
            now,
            10,
            10,
        );
        guard.refresh_slots().await;
        drop(guard); // Exercises AdmissionGuard::drop detached settle_request!

        let ws_guard = WsIngressLeaseGuard::new(state.clone(), 9001, 9002, "ws_unit_drop".into());
        drop(ws_guard); // Exercises WsIngressLeaseGuard::drop detached release!

        state.bg_tasks.close();
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            state.bg_tasks.wait(),
        )
        .await;
        state.batcher.shutdown().await;
    }

    #[test]
    fn test_check_inbound_client_gate_blocks_duplicate_and_obs_text_anthropic_headers() {
        let mut policy = apicloud_core::config::RuntimeSettings::default().codex_client;
        policy.enforce_allowed_clients = false;

        // 1. Duplicate User-Agent headers: legitimate first + Claude second -> rejected
        let mut dup_ua = HeaderMap::new();
        dup_ua.append(
            header::USER_AGENT,
            HeaderValue::from_static("codex_cli_rs/0.177.3"),
        );
        dup_ua.append(
            header::USER_AGENT,
            HeaderValue::from_static("ClaudeBot/1.0"),
        );
        assert_eq!(
            check_inbound_client_gate(&dup_ua, &policy).unwrap_err().status_code(),
            403
        );

        // 2. Duplicate originator headers: legitimate first + claude-code second -> rejected
        let mut dup_orig = HeaderMap::new();
        dup_orig.insert(
            header::USER_AGENT,
            HeaderValue::from_static("codex_cli_rs/0.177.3"),
        );
        dup_orig.append("originator", HeaderValue::from_static("codex_cli_rs"));
        dup_orig.append("originator", HeaderValue::from_static("claude-code"));
        assert_eq!(
            check_inbound_client_gate(&dup_orig, &policy).unwrap_err().status_code(),
            403
        );

        // 3. Non-ASCII obs-text byte in User-Agent & originator -> rejected even when allowlist disabled
        let mut obs_ua = HeaderMap::new();
        obs_ua.insert(
            header::USER_AGENT,
            HeaderValue::from_bytes(b"claude-code/1.0 \x80").unwrap(),
        );
        assert_eq!(
            check_inbound_client_gate(&obs_ua, &policy).unwrap_err().status_code(),
            403
        );

        let mut obs_orig = HeaderMap::new();
        obs_orig.insert(
            header::USER_AGENT,
            HeaderValue::from_static("codex_cli_rs/0.177.3"),
        );
        obs_orig.insert(
            "originator",
            HeaderValue::from_bytes(b"Anthropic \xff").unwrap(),
        );
        assert_eq!(
            check_inbound_client_gate(&obs_orig, &policy).unwrap_err().status_code(),
            403
        );

        // 4. BE-11: Spoofed Codex UA carrying Anthropic protocol headers must be rejected with 403 CLIENT_NOT_ALLOWED
        for (hdr_name, hdr_val) in [
            ("anthropic-version", "2023-06-01"),
            ("anthropic-beta", "prompt-caching-2024-07-31"),
        ] {
            let mut proto_hdrs = HeaderMap::new();
            proto_hdrs.insert(
                header::USER_AGENT,
                HeaderValue::from_static("codex_cli_rs/0.177.3"),
            );
            proto_hdrs.insert(hdr_name, HeaderValue::from_static(hdr_val));
            let err = check_inbound_client_gate(&proto_hdrs, &policy).unwrap_err();
            assert_eq!(err.status_code(), 403);
            assert!(format!("{err:?}").contains("CLIENT_NOT_ALLOWED"));
        }

        // 5. Legitimate Codex CLI passes
        let mut ok_hdrs = HeaderMap::new();
        ok_hdrs.insert(
            header::USER_AGENT,
            HeaderValue::from_static("codex_cli_rs/0.177.3"),
        );
        assert_eq!(
            check_inbound_client_gate(&ok_hdrs, &policy).unwrap(),
            InboundClientKind::CodexOfficial
        );
    }

    #[test]
    fn test_models_cache_envelope_roundtrip_and_high_reasoning_effort_helper() {
        let raw_body = r#"{"models":[{"slug":"gpt-5.4"}]}"#;
        let encoded = encode_models_cache_envelope(1700003600, 1700005400, true, "\"abc123\"", raw_body);
        let decoded = decode_models_cache_envelope(&encoded).expect("decode valid envelope");
        assert_eq!(decoded.fresh_until_epoch, 1700003600);
        assert_eq!(decoded.stale_until_epoch, 1700005400);
        assert!(decoded.verified);
        assert_eq!(decoded.etag, "\"abc123\"");
        assert_eq!(decoded.body, raw_body);

        // Legacy raw JSON returns None so callers fall back to legacy validation
        assert!(decode_models_cache_envelope(raw_body).is_none());
        assert!(decode_models_cache_envelope("__APICLOUD_MODELS_ENV_V1__:bad").is_none());

        assert!(is_high_reasoning_effort(Some("high")));
        assert!(is_high_reasoning_effort(Some("XHIGH")));
        assert!(is_high_reasoning_effort(Some(" max ")));
        assert!(is_high_reasoning_effort(Some("ultra")));
        assert!(is_high_reasoning_effort(Some("PERSISTENT")));
        assert!(!is_high_reasoning_effort(Some("medium")));
        assert!(!is_high_reasoning_effort(Some("low")));
        assert!(!is_high_reasoning_effort(None));
    }

    #[test]
    fn test_is_h2_protocol_error_strict_classification() {
        // Exclusions, bare "reset", and non-H2 substrings like "oauth2" must NOT trigger H2 downgrade
        assert!(!is_h2_protocol_error("tcp connection reset by peer"));
        assert!(!is_h2_protocol_error("read error: reset"));
        assert!(!is_h2_protocol_error("operation timed out"));
        assert!(!is_h2_protocol_error("http2 request timeout"));
        assert!(!is_h2_protocol_error("stream error: timed out"));
        assert!(!is_h2_protocol_error("upstream error: connection dropped"));
        assert!(!is_h2_protocol_error("downstream error"));
        assert!(!is_h2_protocol_error("alpn negotiation timeout"));
        assert!(!is_h2_protocol_error("alpn: connection refused"));
        assert!(!is_h2_protocol_error("proxyconnect tcp: h2"));
        assert!(!is_h2_protocol_error("oauth2 handshake failed"));
        assert!(!is_h2_protocol_error("oauth2: invalid_grant"));
        assert!(!is_h2_protocol_error("connection refused"));
        assert!(!is_h2_protocol_error("dns lookup failed"));
        assert!(!is_h2_protocol_error("request canceled"));
        assert!(!is_h2_protocol_error("context cancelled"));

        // Explicit HTTP/2 protocol errors MUST match (even when wrapped in Connect errors)
        assert!(is_h2_protocol_error("client error (Connect): http2 protocol error"));
        assert!(is_h2_protocol_error("error trying to connect: received GOAWAY"));
        assert!(is_h2_protocol_error("connect error: http2"));
        assert!(is_h2_protocol_error("http2 protocol error"));
        assert!(is_h2_protocol_error("HTTP/2 stream error: REFUSED_STREAM"));
        assert!(is_h2_protocol_error("received GOAWAY frame"));
        assert!(is_h2_protocol_error("RST_STREAM error code 0x2"));
        assert!(is_h2_protocol_error("FRAME_SIZE_ERROR"));
        assert!(is_h2_protocol_error("frame too large"));
        assert!(is_h2_protocol_error("ALPN negotiation failed"));
        assert!(is_h2_protocol_error("h2 handshake failed"));
        assert!(is_h2_protocol_error("h2: protocol error"));
    }

    #[test]
    fn test_resolve_ws_openai_beta_and_capacity_shed_retry_err() {
        let empty = HeaderMap::new();
        assert_eq!(resolve_ws_openai_beta(&empty), "responses_websockets=2026-02-06");

        let mut custom_old = HeaderMap::new();
        custom_old.insert("openai-beta", HeaderValue::from_static("responses=experimental"));
        assert_eq!(
            resolve_ws_openai_beta(&custom_old),
            "responses_websockets=2026-02-06"
        );

        let mut custom_ws = HeaderMap::new();
        custom_ws.insert(
            "openai-beta",
            HeaderValue::from_static("responses_websockets=2026-05-01"),
        );
        assert_eq!(
            resolve_ws_openai_beta(&custom_ws),
            "responses_websockets=2026-05-01"
        );

        // Invalid suffixes / empty / overly long values must fall back to canonical default
        for bad in [
            "responses_websockets=",
            "responses_websockets=2026-05-01 bad",
            "responses_websockets=2026/05/01",
            "responses_websockets=2026-05-01;foo=bar",
            "responses_websockets=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        ] {
            let mut h = HeaderMap::new();
            h.insert("openai-beta", HeaderValue::from_str(bad).unwrap());
            assert_eq!(
                resolve_ws_openai_beta(&h),
                "responses_websockets=2026-02-06",
                "bad value must fall back: {bad:?}"
            );
        }

        let shed_err = retry_app_err_for_upstream_action(
            503,
            &UpstreamErrorAction::CapacityShed {
                retry_after_secs: Some(120),
            },
            r#"{"error":{"code":"server_is_overloaded","message":"busy"}}"#,
        );
        assert_eq!(shed_err.status_code(), 503);
        match shed_err {
            AppError::Api {
                code,
                phase,
                category,
                retry_after,
                ..
            } => {
                assert_eq!(code, "UPSTREAM_CAPACITY_SHED");
                assert_eq!(phase, ErrorPhase::Upstream);
                assert_eq!(category, ErrorCategory::CapacityShed);
                assert_eq!(retry_after, None);
            }
            other => panic!("expected AppError::Api, got {other:?}"),
        }

        // Verify CODE P1-3 / FULLSTACK P1-3 retry_app_err_for_upstream_action mappings
        let rl_err = retry_app_err_for_upstream_action(
            429,
            &UpstreamErrorAction::UsageLimitOrQuota {
                retry_after_secs: Some(30),
            },
            r#"{"error":{"message":"rate limit"}}"#,
        );
        match rl_err {
            AppError::Api {
                status,
                phase,
                category,
                retry_after,
                ..
            } => {
                assert_eq!(status, 429);
                assert_eq!(phase, ErrorPhase::Upstream);
                assert_eq!(category, ErrorCategory::RateOrCapacity);
                assert_eq!(retry_after, Some(30));
            }
            other => panic!("expected AppError::Api, got {other:?}"),
        }

        for act in [
            UpstreamErrorAction::AccountDeactivated {
                snippet: "deactivated".into(),
            },
            UpstreamErrorAction::ForbiddenAccount {
                cooldown_secs: 60,
                snippet: "forbidden".into(),
            },
            UpstreamErrorAction::CloudflareHtml403 { cooldown_secs: 30 },
            UpstreamErrorAction::IpNotAuthorized {
                cooldown_secs: 60,
                snippet: "ip".into(),
            },
        ] {
            match retry_app_err_for_upstream_action(403, &act, "forbidden") {
                AppError::Api {
                    status,
                    phase,
                    category,
                    ..
                } => {
                    assert_eq!(status, 503);
                    assert_eq!(phase, ErrorPhase::Upstream);
                    assert_eq!(category, ErrorCategory::UpstreamForbidden);
                }
                other => panic!("expected UpstreamForbidden for {act:?}, got {other:?}"),
            }
        }

        match retry_app_err_for_upstream_action(
            401,
            &UpstreamErrorAction::OAuthTokenInvalid {
                missing_scope: false,
                snippet: "expired".into(),
            },
            "expired",
        ) {
            AppError::Api {
                status,
                phase,
                category,
                ..
            } => {
                assert_eq!(status, 503);
                assert_eq!(phase, ErrorPhase::Upstream);
                assert_eq!(category, ErrorCategory::Authentication);
            }
            other => panic!("expected Authentication for OAuthTokenInvalid, got {other:?}"),
        }
    }

    #[test]
    fn test_classify_in_stream_client_4xx_matrix() {
        assert_eq!(
            classify_in_stream_client_4xx(
                Some("context_length_exceeded"),
                None,
                Some("Your input exceeds the context window of this model.")
            ),
            Some(ErrorCategory::ContextLimit)
        );
        assert_eq!(
            classify_in_stream_client_4xx(
                None,
                None,
                Some("Your input exceeds the context window of this model. Please adjust your input and try again.")
            ),
            Some(ErrorCategory::ContextLimit)
        );
        assert_eq!(
            classify_in_stream_client_4xx(
                Some("content_policy_violation"),
                None,
                Some("Blocked by safety system")
            ),
            Some(ErrorCategory::ContentPolicy)
        );
        assert_eq!(
            classify_in_stream_client_4xx(
                Some("invalid_request_error"),
                None,
                Some("Missing field")
            ),
            Some(ErrorCategory::InvalidRequest)
        );
        assert_eq!(
            classify_in_stream_client_4xx(
                None,
                Some("invalid_request_error"),
                Some("Unsupported parameter")
            ),
            Some(ErrorCategory::InvalidRequest)
        );
        assert_eq!(
            classify_in_stream_client_4xx(
                Some("server_error"),
                Some("invalid_request_error"),
                Some("internal failure")
            ),
            None
        );
        assert_eq!(
            classify_in_stream_client_4xx(None, None, Some("internal model failure")),
            None
        );
    }

    #[test]
    fn test_should_persist_codex_quota_patch_and_debounce() {
        let defaults = QuotaAutoPauseDefaults {
            default_threshold_5h: 90.0,
            default_threshold_7d: 85.0,
            stale_snapshot_seconds: 7200,
        };
        let now = Utc::now();
        let reset_base = (now + Duration::hours(4)).to_rfc3339();
        let reset_jitter = (now + Duration::hours(4) + Duration::seconds(5)).to_rfc3339();
        let reset_shifted = (now + Duration::hours(5)).to_rfc3339();

        // 1. First sample -> PersistDebounced
        let patch_first = json!({
            "codex_5h_used_percent": 10.0,
            "codex_7d_used_percent": 20.0,
            "codex_5h_reset_at": reset_base,
            "codex_usage_updated_at": now.to_rfc3339(),
        });
        assert_eq!(
            should_persist_codex_quota_patch(&json!({}), &patch_first, &defaults, now),
            QuotaPersistDecision::PersistDebounced
        );

        // 2. Unchanged within 60s (even with 5s relative reset_at jitter) -> Skip
        let existing = json!({
            "codex_5h_used_percent": 10.0,
            "codex_7d_used_percent": 20.0,
            "codex_5h_reset_at": reset_base,
            "codex_usage_updated_at": (now - Duration::seconds(20)).to_rfc3339(),
        });
        let patch_same = json!({
            "codex_5h_used_percent": 10.4,
            "codex_7d_used_percent": 20.5,
            "codex_5h_reset_at": reset_jitter,
            "codex_usage_updated_at": now.to_rfc3339(),
        });
        assert_eq!(
            should_persist_codex_quota_patch(&existing, &patch_same, &defaults, now),
            QuotaPersistDecision::Skip
        );

        // 3. Delta >= 1.0% -> PersistDebounced
        let patch_delta = json!({
            "codex_5h_used_percent": 11.0,
            "codex_7d_used_percent": 20.0,
            "codex_5h_reset_at": reset_base,
        });
        assert_eq!(
            should_persist_codex_quota_patch(&existing, &patch_delta, &defaults, now),
            QuotaPersistDecision::PersistDebounced
        );

        // 4. Genuine reset_at window roll (> 30s) -> PersistDebounced
        let patch_reset = json!({
            "codex_5h_used_percent": 10.0,
            "codex_7d_used_percent": 20.0,
            "codex_5h_reset_at": reset_shifted,
        });
        assert_eq!(
            should_persist_codex_quota_patch(&existing, &patch_reset, &defaults, now),
            QuotaPersistDecision::PersistDebounced
        );

        // 5. Near threshold (>= eff_thr - 1.0) -> PersistDebounced; Crossing threshold -> PersistImmediate
        let near_existing = json!({
            "codex_5h_used_percent": 89.2,
            "codex_7d_used_percent": 20.0,
            "codex_usage_updated_at": (now - Duration::seconds(10)).to_rfc3339(),
        });
        let patch_near = json!({
            "codex_5h_used_percent": 89.5,
            "codex_7d_used_percent": 20.0,
        });
        assert_eq!(
            should_persist_codex_quota_patch(&near_existing, &patch_near, &defaults, now),
            QuotaPersistDecision::PersistDebounced
        );
        let patch_cross = json!({
            "codex_5h_used_percent": 90.0,
            "codex_7d_used_percent": 20.0,
        });
        assert_eq!(
            should_persist_codex_quota_patch(&near_existing, &patch_cross, &defaults, now),
            QuotaPersistDecision::PersistImmediate
        );

        // 6. Stale < 300s -> Skip; >= 300s -> PersistQuiet (quiet persistence, no reload broadcast)
        let stale_recent = json!({
            "codex_5h_used_percent": 10.0,
            "codex_7d_used_percent": 20.0,
            "codex_5h_reset_at": reset_base,
            "codex_quota_updated_at": (now - Duration::seconds(65)).to_rfc3339(),
        });
        assert_eq!(
            should_persist_codex_quota_patch(&stale_recent, &patch_same, &defaults, now),
            QuotaPersistDecision::Skip
        );
        let stale_existing = json!({
            "codex_5h_used_percent": 10.0,
            "codex_7d_used_percent": 20.0,
            "codex_5h_reset_at": reset_base,
            "codex_quota_updated_at": (now - Duration::seconds(305)).to_rfc3339(),
        });
        assert_eq!(
            should_persist_codex_quota_patch(&stale_existing, &patch_same, &defaults, now),
            QuotaPersistDecision::PersistQuiet
        );

        // 6b. Idle `used=0.0` window whose `reset_at` drifts forward with `now` (+45s) MUST NOT
        //     trigger reset_changed or broadcast reload; jumping `used` from 0.0 -> 2.0 DOES trigger.
        let idle_existing = json!({
            "codex_5h_used_percent": 0.0,
            "codex_7d_used_percent": 10.0,
            "codex_5h_reset_at": (now - Duration::seconds(45)).to_rfc3339(),
            "codex_7d_reset_at": reset_base,
            "codex_usage_updated_at": (now - Duration::seconds(20)).to_rfc3339(),
        });
        let idle_drifted = json!({
            "codex_5h_used_percent": 0.0,
            "codex_7d_used_percent": 10.0,
            "codex_5h_reset_at": now.to_rfc3339(),
            "codex_7d_reset_at": reset_base,
        });
        assert!(!quota_reset_at_changed(
            idle_existing.get("codex_5h_reset_at"),
            idle_drifted.get("codex_5h_reset_at"),
            Some(0.0),
            Some(0.0),
            now,
        ));
        assert_eq!(
            should_persist_codex_quota_patch(&idle_existing, &idle_drifted, &defaults, now),
            QuotaPersistDecision::Skip
        );
        let idle_to_active = json!({
            "codex_5h_used_percent": 2.0,
            "codex_7d_used_percent": 10.0,
            "codex_5h_reset_at": now.to_rfc3339(),
            "codex_7d_reset_at": reset_base,
        });
        assert_eq!(
            should_persist_codex_quota_patch(&idle_existing, &idle_to_active, &defaults, now),
            QuotaPersistDecision::PersistDebounced
        );
        let idle_to_pause = json!({
            "codex_5h_used_percent": 92.0,
            "codex_7d_used_percent": 10.0,
            "codex_5h_reset_at": now.to_rfc3339(),
            "codex_7d_reset_at": reset_base,
        });
        assert_eq!(
            should_persist_codex_quota_patch(&idle_existing, &idle_to_pause, &defaults, now),
            QuotaPersistDecision::PersistImmediate
        );

        // 6c. Extended Codex metadata headers alone MUST persist quietly (never trigger reload broadcast).
        let extra_meta_patch = json!({
            "codex_5h_used_percent": 10.0,
            "codex_7d_used_percent": 20.0,
            "codex_5h_reset_at": reset_base,
            "codex_rate_limit_reached_type": "primary_window",
            "codex_active_limit": "bengalfox",
            "codex_extra_limits": { "bengalfox": { "primary_used_percent": 42.0 } },
        });
        assert_eq!(
            should_persist_codex_quota_patch(&stale_recent, &extra_meta_patch, &defaults, now),
            QuotaPersistDecision::PersistQuiet
        );
        let mut stale_with_extra = stale_recent.clone();
        stale_with_extra["codex_rate_limit_reached_type"] = json!("primary_window");
        stale_with_extra["codex_active_limit"] = json!("bengalfox");
        stale_with_extra["codex_extra_limits"] =
            json!({ "bengalfox": { "primary_used_percent": 42.0 } });
        assert_eq!(
            should_persist_codex_quota_patch(&stale_with_extra, &extra_meta_patch, &defaults, now),
            QuotaPersistDecision::Skip
        );

        // 7. 5s per-account debounce keyed by unique node_id blocks same-second repeats,
        //    isolates distinct AppState instances (no pointer ABA), and allows threshold crossings.
        let node_a = "node-uuid-a";
        let node_b = "node-uuid-b";
        let t0 = Instant::now();
        assert!(!allow_codex_quota_persist_debounce(
            node_a,
            777,
            QuotaPersistDecision::Skip,
            t0
        ));
        assert!(allow_codex_quota_persist_debounce(
            node_a,
            777,
            QuotaPersistDecision::PersistDebounced,
            t0
        ));
        assert!(!allow_codex_quota_persist_debounce(
            node_a,
            777,
            QuotaPersistDecision::PersistDebounced,
            t0 + std::time::Duration::from_secs(2)
        ));
        assert!(allow_codex_quota_persist_debounce(
            node_b,
            777,
            QuotaPersistDecision::PersistDebounced,
            t0 + std::time::Duration::from_secs(2)
        ));
        assert!(allow_codex_quota_persist_debounce(
            node_a,
            777,
            QuotaPersistDecision::PersistImmediate,
            t0 + std::time::Duration::from_secs(2)
        ));
        assert!(allow_codex_quota_persist_debounce(
            node_a,
            777,
            QuotaPersistDecision::PersistDebounced,
            t0 + std::time::Duration::from_secs(8)
        ));
        assert!(!allow_codex_quota_persist_debounce(
            node_a,
            777,
            QuotaPersistDecision::PersistQuiet,
            t0 + std::time::Duration::from_secs(9)
        ));
        assert!(allow_codex_quota_persist_debounce(
            node_a,
            777,
            QuotaPersistDecision::PersistQuiet,
            t0 + std::time::Duration::from_secs(14)
        ));

        // 8. PersistQuiet triggered solely by extended metadata deduplicates repeated identical
        //    digests on the same node even after the 5s debounce elapses and `acc.extra` has not
        //    yet been reloaded; a digest change or stale refresh allows persistence again.
        let node_ext = "node-extra-digest-a";
        let t_ext = Instant::now();
        let extra_meta_patch_v2 = json!({
            "codex_5h_used_percent": 10.0,
            "codex_7d_used_percent": 20.0,
            "codex_5h_reset_at": reset_base,
            "codex_rate_limit_reached_type": "primary_window",
            "codex_active_limit": "bengalfox",
            "codex_extra_limits": { "bengalfox": { "primary_used_percent": 55.0 } },
        });
        assert!(allow_codex_quota_persist_for_patch(
            node_ext,
            888,
            &stale_recent,
            &extra_meta_patch,
            QuotaPersistDecision::PersistQuiet,
            now,
            t_ext
        ));
        assert!(!allow_codex_quota_persist_for_patch(
            node_ext,
            888,
            &stale_recent,
            &extra_meta_patch,
            QuotaPersistDecision::PersistQuiet,
            now,
            t_ext + std::time::Duration::from_secs(10)
        ));
        assert!(allow_codex_quota_persist_for_patch(
            node_ext,
            888,
            &stale_recent,
            &extra_meta_patch_v2,
            QuotaPersistDecision::PersistQuiet,
            now,
            t_ext + std::time::Duration::from_secs(11)
        ));
        assert!(!allow_codex_quota_persist_for_patch(
            node_ext,
            888,
            &stale_recent,
            &extra_meta_patch_v2,
            QuotaPersistDecision::PersistQuiet,
            now,
            t_ext + std::time::Duration::from_secs(20)
        ));
        // A patch without extended keys must not disturb the stored digest.
        assert!(allow_codex_quota_persist_for_patch(
            node_ext,
            888,
            &stale_existing,
            &patch_same,
            QuotaPersistDecision::PersistQuiet,
            now,
            t_ext + std::time::Duration::from_secs(21)
        ));
        assert!(!allow_codex_quota_persist_for_patch(
            node_ext,
            888,
            &stale_recent,
            &extra_meta_patch_v2,
            QuotaPersistDecision::PersistQuiet,
            now,
            t_ext + std::time::Duration::from_secs(30)
        ));
        // Stale refresh (>= 300s) is not suppressed by the extended-header digest cache.
        assert!(allow_codex_quota_persist_for_patch(
            node_ext,
            888,
            &stale_existing,
            &extra_meta_patch_v2,
            QuotaPersistDecision::PersistQuiet,
            now,
            t_ext + std::time::Duration::from_secs(30)
        ));
    }

    #[test]
    fn test_local_429_log_debounce_and_non_event_preview() {
        let t0 = Instant::now();
        let node_a = "node-429-a";
        let node_b = "node-429-b";
        assert!(allow_local_429_log_debounce(
            node_a,
            101,
            "USER_CONCURRENCY_EXCEEDED",
            t0
        ));
        assert!(!allow_local_429_log_debounce(
            node_a,
            101,
            "USER_CONCURRENCY_EXCEEDED",
            t0 + std::time::Duration::from_secs(5)
        ));
        // Distinct error code or node_id is isolated
        assert!(allow_local_429_log_debounce(
            node_a,
            101,
            "USER_RPM_EXCEEDED",
            t0 + std::time::Duration::from_secs(5)
        ));
        assert!(allow_local_429_log_debounce(
            node_b,
            101,
            "USER_CONCURRENCY_EXCEEDED",
            t0 + std::time::Duration::from_secs(5)
        ));
        assert!(allow_local_429_log_debounce(
            node_a,
            101,
            "USER_CONCURRENCY_EXCEEDED",
            t0 + std::time::Duration::from_secs(10)
        ));

        let long_raw = format!(
            "socks5h://u:secret@10.0.0.1:1080 {}",
            "中".repeat(250)
        );
        let preview = sanitize_non_event_preview(&long_raw);
        assert!(!preview.contains("secret"));
        assert!(preview.contains("<redacted>"));
        assert_eq!(preview.chars().count(), 200);
    }

    #[test]
    fn test_sse_post_commit_timeout_normalization_and_single_terminal_frame_guard() {
        // 1. Clean response.completed followed by slow TCP close IdleTimeout -> normalized to None (not a 504)
        assert_eq!(
            normalize_post_commit_sse_abort(SseAbortReason::IdleTimeout, true, false),
            SseAbortReason::None
        );
        assert!(!should_emit_post_commit_sse_timeout_error_frame(
            SseAbortReason::IdleTimeout,
            true,
            false
        ));

        // 2. response.failed followed by IdleTimeout -> never emit duplicate error frame
        assert_eq!(
            normalize_post_commit_sse_abort(SseAbortReason::IdleTimeout, false, true),
            SseAbortReason::IdleTimeout
        );
        assert!(!should_emit_post_commit_sse_timeout_error_frame(
            SseAbortReason::IdleTimeout,
            false,
            true
        ));

        // 3. Unfinished stream hitting FirstOutputTimeout or IdleTimeout -> emits canonical error frame
        assert_eq!(
            normalize_post_commit_sse_abort(SseAbortReason::IdleTimeout, false, false),
            SseAbortReason::IdleTimeout
        );
        assert!(should_emit_post_commit_sse_timeout_error_frame(
            SseAbortReason::FirstOutputTimeout,
            false,
            false
        ));
        assert!(should_emit_post_commit_sse_timeout_error_frame(
            SseAbortReason::IdleTimeout,
            false,
            false
        ));
        assert!(!should_emit_post_commit_sse_timeout_error_frame(
            SseAbortReason::ClientDisconnected,
            false,
            false
        ));
        assert!(!should_emit_post_commit_sse_timeout_error_frame(
            SseAbortReason::UpstreamReadError,
            false,
            false
        ));
        assert_eq!(
            normalize_post_commit_sse_abort(SseAbortReason::EmptyStream, false, false),
            SseAbortReason::EmptyStream
        );
        assert!(!should_emit_post_commit_sse_timeout_error_frame(
            SseAbortReason::EmptyStream,
            false,
            false
        ));
    }

    #[tokio::test]
    async fn test_rewrite_multipart_model_field_preserves_binary_image_and_maps_model() {
        let boundary = "orig-boundary-123";
        let png_bytes: &[u8] = &[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0xFF];
        let mut raw = Vec::new();
        raw.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\ngpt-image-1\r\n"
            )
            .as_bytes(),
        );
        raw.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"prompt\"\r\n\r\nmake it bright\r\n"
            )
            .as_bytes(),
        );
        raw.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"image\"; filename=\"sample.png\"\r\nContent-Type: image/png\r\n\r\n"
            )
            .as_bytes(),
        );
        raw.extend_from_slice(png_bytes);
        raw.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

        let ct = format!("multipart/form-data; boundary={boundary}");
        let (new_ct, new_body) =
            rewrite_multipart_model_field(&ct, Bytes::from(raw), "gpt-image-1-mapped")
                .await
                .expect("rewrite multipart");

        let new_boundary = multer::parse_boundary(&new_ct).expect("new boundary");
        let stream = futures_util::stream::once(async move { Ok::<Bytes, std::io::Error>(new_body) });
        let mut mp = multer::Multipart::new(stream, new_boundary);
        let mut got_model = None;
        let mut got_prompt = None;
        let mut got_img = None;
        let mut got_filename = None;
        while let Some(field) = mp.next_field().await.unwrap() {
            match field.name() {
                Some("model") => got_model = Some(field.text().await.unwrap()),
                Some("prompt") => got_prompt = Some(field.text().await.unwrap()),
                Some("image") => {
                    got_filename = field.file_name().map(ToString::to_string);
                    got_img = Some(field.bytes().await.unwrap().to_vec());
                }
                _ => {}
            }
        }
        assert_eq!(got_model.as_deref(), Some("gpt-image-1-mapped"));
        assert_eq!(got_prompt.as_deref(), Some("make it bright"));
        assert_eq!(got_filename.as_deref(), Some("sample.png"));
        assert_eq!(got_img.as_deref(), Some(png_bytes));
    }

    #[test]
    fn test_extract_ws_error_fields_matches_sse_nested_object_semantics() {
        // 1. Nested `/response/error` object extracts code, type, and message
        let v1 = json!({
            "type": "response.failed",
            "response": {
                "error": {
                    "code": " context_length_exceeded ",
                    "type": " INVALID_REQUEST_ERROR ",
                    "message": "too many tokens"
                }
            }
        });
        assert_eq!(
            extract_ws_error_fields(&v1),
            (
                "context_length_exceeded".to_string(),
                "invalid_request_error".to_string(),
                "too many tokens".to_string()
            )
        );

        // 2. Nested `/error` object extracts its own `type`
        let v2 = json!({
            "type": "error",
            "error": {
                "code": "slow_down",
                "type": "overloaded_error",
                "message": "busy"
            }
        });
        assert_eq!(
            extract_ws_error_fields(&v2),
            (
                "slow_down".to_string(),
                "overloaded_error".to_string(),
                "busy".to_string()
            )
        );

        // 3. Flat root error or non-object `error` field MUST NOT treat top-level `"type": "error"` as `err_type`
        let v3 = json!({
            "type": "error",
            "code": "server_is_overloaded",
            "message": "root error"
        });
        assert_eq!(
            extract_ws_error_fields(&v3),
            (
                "server_is_overloaded".to_string(),
                String::new(),
                "root error".to_string()
            )
        );

        let v4 = json!({
            "type": "error",
            "error": "string_placeholder",
            "code": "context_length_exceeded",
            "message": "root fallback"
        });
        assert_eq!(
            extract_ws_error_fields(&v4),
            (
                "context_length_exceeded".to_string(),
                String::new(),
                "root fallback".to_string()
            )
        );
    }

    #[test]
    fn test_wave2_pure_helpers_and_guards() {
        // 1. failover_wall_budget default >= 90s and clamped [90, 120]
        assert_eq!(
            compute_failover_wall_budget(45),
            std::time::Duration::from_secs(90)
        );
        assert_eq!(
            compute_failover_wall_budget(10),
            std::time::Duration::from_secs(90)
        );
        assert_eq!(
            compute_failover_wall_budget(60),
            std::time::Duration::from_secs(105)
        );
        assert_eq!(
            compute_failover_wall_budget(120),
            std::time::Duration::from_secs(120)
        );

        // 2. should_commit_sse_on_stage_timeout covers high-reasoning, safety_buffering, progressive lifecycle, and Hop 2 started
        assert!(should_commit_sse_on_stage_timeout(true, false, false, 0, 0, 0));
        assert!(should_commit_sse_on_stage_timeout(false, true, false, 0, 0, 0));
        assert!(should_commit_sse_on_stage_timeout(false, false, true, 0, 2, 0));
        assert!(should_commit_sse_on_stage_timeout(false, false, false, 1, 1, 1));
        assert!(!should_commit_sse_on_stage_timeout(false, false, false, 0, 1, 0));
        assert!(!should_commit_sse_on_stage_timeout(false, false, false, 1, 0, 1));
        assert!(!should_commit_sse_on_stage_timeout(false, false, false, 1, 1, 0));

        // 3. forward_safe_codex_response_headers allowlist + drops sensitive/quota/empty headers
        let mut src = HeaderMap::new();
        src.insert("x-codex-turn-state", HeaderValue::from_static("ts-1"));
        src.insert(
            "x-codex-websocket-max-message-bytes",
            HeaderValue::from_static("1048576"),
        );
        src.insert("x-models-etag", HeaderValue::from_static("etag-1"));
        src.insert("x-model-etag", HeaderValue::from_static("etag-2"));
        src.insert("x-reasoning-included", HeaderValue::from_static("true"));
        src.insert("openai-model", HeaderValue::from_static("gpt-5"));
        src.insert("x-openai-model", HeaderValue::from_static("gpt-5.4"));
        src.insert("set-cookie", HeaderValue::from_static("sid=secret"));
        src.insert("x-codex-primary-used-percent", HeaderValue::from_static("42"));
        src.insert("x-codex-secondary-used-percent", HeaderValue::from_static("10"));
        src.insert("x-codex-credits-balance", HeaderValue::from_static("99"));
        let mut dst = HeaderMap::new();
        forward_safe_codex_response_headers(&src, &mut dst);
        assert_eq!(dst.len(), 7);
        assert_eq!(dst.get("x-codex-turn-state").and_then(|v| v.to_str().ok()), Some("ts-1"));
        assert_eq!(
            dst.get("x-codex-websocket-max-message-bytes")
                .and_then(|v| v.to_str().ok()),
            Some("1048576")
        );
        assert_eq!(dst.get("x-models-etag").and_then(|v| v.to_str().ok()), Some("etag-1"));
        assert_eq!(dst.get("x-model-etag").and_then(|v| v.to_str().ok()), Some("etag-2"));
        assert_eq!(dst.get("x-reasoning-included").and_then(|v| v.to_str().ok()), Some("true"));
        assert_eq!(dst.get("openai-model").and_then(|v| v.to_str().ok()), Some("gpt-5"));
        assert_eq!(dst.get("x-openai-model").and_then(|v| v.to_str().ok()), Some("gpt-5.4"));
        assert!(dst.get("set-cookie").is_none());
        assert!(dst.get("x-codex-primary-used-percent").is_none());
        assert!(dst.get("x-codex-secondary-used-percent").is_none());
        assert!(dst.get("x-codex-credits-balance").is_none());
        assert!(CODEX_HTTP_PASSTHROUGH_HEADERS.contains(&"x-codex-guardian"));
        assert!(CODEX_WS_PASSTHROUGH_HEADERS.contains(&"x-codex-guardian"));

        // Blank/whitespace-only allowlisted value is skipped; later non-blank duplicate wins
        let mut src_blank = HeaderMap::new();
        src_blank.insert("x-codex-turn-state", HeaderValue::from_static("   "));
        let mut dst_blank = HeaderMap::new();
        forward_safe_codex_response_headers(&src_blank, &mut dst_blank);
        assert!(dst_blank.is_empty());

        let mut src_dup = HeaderMap::new();
        src_dup.append("x-codex-turn-state", HeaderValue::from_static("   "));
        src_dup.append("x-codex-turn-state", HeaderValue::from_static("ts-valid"));
        let mut dst_dup = HeaderMap::new();
        forward_safe_codex_response_headers(&src_dup, &mut dst_dup);
        assert_eq!(
            dst_dup.get("x-codex-turn-state").and_then(|v| v.to_str().ok()),
            Some("ts-valid")
        );

        // 4. redact_transport_error_for_log strips proxy user:pass credentials safely
        assert_eq!(
            apicloud_openai::pool::redact_transport_error_for_log(
                "connect error: socks5h://alice:s3cr3t@10.0.0.2:1080/path refused"
            ),
            "connect error: socks5h://<redacted>@10.0.0.2:1080/path refused"
        );
        assert_eq!(
            apicloud_openai::pool::redact_transport_error_for_log("proxy auth 407 failed at http://u:p@127.0.0.1:8080"),
            "proxy auth 407 failed at http://<redacted>@127.0.0.1:8080"
        );
        assert_eq!(
            apicloud_openai::pool::redact_transport_error_for_log("tcp reset 中文错误"),
            "tcp reset 中文错误"
        );

        // 4b. classify_client_4xx_category stays aligned with DETERMINISTIC_CONTENT_POLICY_CODES
        for code in apicloud_openai::upstream_error::DETERMINISTIC_CONTENT_POLICY_CODES {
            assert_eq!(
                classify_client_4xx_category(403, &format!(r#"{{"error":{{"code":"{code}"}}}}"#)),
                ErrorCategory::ContentPolicy,
                "HTTP 403 policy code {code} must classify as ContentPolicy"
            );
        }
        assert_eq!(
            classify_client_4xx_category(400, r#"{"error":{"code":"context_too_large"}}"#),
            ErrorCategory::ContextLimit
        );
        assert_eq!(
            classify_in_stream_client_4xx(Some("context_too_large"), None, None),
            Some(ErrorCategory::ContextLimit)
        );

        // 5. classify_in_stream_client_4xx extended policy & audio/budget codes
        for code in [
            "cyber_policy",
            "bio_policy",
            "misalignment_policy_violation",
            "inference_hook_denied",
        ] {
            assert_eq!(
                classify_in_stream_client_4xx(Some(code), None, Some("blocked")),
                Some(ErrorCategory::ContentPolicy),
                "expected ContentPolicy for {code}"
            );
        }
        for code in [
            "invalid_prompt",
            "budget_reached",
            "audio_too_large",
            "audio_too_short",
            "invalid_audio",
            "invalid_audio_data",
            "invalid_audio_format",
            "missing_audio_sample_rate",
        ] {
            assert_eq!(
                classify_in_stream_client_4xx(Some(code), None, Some("bad input")),
                Some(ErrorCategory::InvalidRequest),
                "expected InvalidRequest for {code}"
            );
        }

        // 6. account-bound history strip guard: check unstrippable references (incl.
        //    previous_response_id) BEFORE stripping, reject empty `input` after strip,
        //    and strip cleanly when only encrypted_content/compaction items remain.
        let mut with_file_id = json!({
            "model": "gpt-5",
            "previous_response_id": "resp_1",
            "input": [
                {"type": "reasoning", "id": "rs_1", "encrypted_content": "enc"},
                {"type": "input_file", "file_id": "file_abc"}
            ]
        });
        assert!(!try_strip_encrypted_for_retry(
            &mut with_file_id,
            "cannot verify account-bound history across accounts"
        ));
        // Original payload untouched when retry is skipped
        assert_eq!(
            with_file_id.get("previous_response_id").and_then(Value::as_str),
            Some("resp_1")
        );

        let mut with_prev_resp = json!({
            "model": "gpt-5",
            "previous_response_id": "resp_2",
            "input": [
                {"type": "reasoning", "id": "rs_2", "encrypted_content": "enc"},
                {"role": "user", "content": "hi"}
            ]
        });
        assert!(!try_strip_encrypted_for_retry(
            &mut with_prev_resp,
            "cannot verify account-bound history across accounts"
        ));
        assert_eq!(
            with_prev_resp.get("previous_response_id").and_then(Value::as_str),
            Some("resp_2")
        );

        let mut would_empty_input = json!({
            "model": "gpt-5",
            "input": [
                {"type": "reasoning", "id": "rs_only", "encrypted_content": "enc"}
            ]
        });
        assert!(!try_strip_encrypted_for_retry(
            &mut would_empty_input,
            "invalid_encrypted_content"
        ));
        assert_eq!(
            would_empty_input.get("input").and_then(Value::as_array).map(|a| a.len()),
            Some(1)
        );

        let mut strippable_only = json!({
            "model": "gpt-5",
            "input": [
                {"type": "reasoning", "id": "rs_3", "encrypted_content": "enc"},
                {"role": "user", "content": "hi"}
            ]
        });
        assert!(try_strip_encrypted_for_retry(
            &mut strippable_only,
            "cannot verify account-bound history across accounts"
        ));
        assert_eq!(
            strippable_only.get("input").and_then(Value::as_array).map(|a| a.len()),
            Some(1)
        );

        // 7. Short disconnect drain constant is 3s (not 15s)
        assert_eq!(
            CLIENT_DISCONNECT_DRAIN_TIMEOUT,
            std::time::Duration::from_secs(3)
        );
        assert_eq!(
            SSE_POST_COMPLETE_DRAIN_TIMEOUT,
            std::time::Duration::from_millis(100)
        );
        assert_eq!(SSE_POST_COMPLETE_DRAIN_MAX_BYTES, 512);

        // 8. Zstd fallback retry guards attempt + 1 < 4 and uses tightened 400 keywords
        assert!(should_retry_zstd_uncompressed(true, false, 0, 415, ""));
        assert!(should_retry_zstd_uncompressed(true, false, 2, 415, ""));
        assert!(!should_retry_zstd_uncompressed(true, false, 3, 415, "unsupported media type"));
        assert!(!should_retry_zstd_uncompressed(true, true, 0, 415, ""));
        assert!(!should_retry_zstd_uncompressed(false, false, 0, 415, ""));
        assert!(should_retry_zstd_uncompressed(true, false, 0, 400, "unsupported content-encoding"));
        assert!(should_retry_zstd_uncompressed(true, false, 0, 400, "failed to decompress body"));
        assert!(should_retry_zstd_uncompressed(true, false, 0, 400, "invalid json payload"));
        assert!(!should_retry_zstd_uncompressed(true, false, 0, 400, "invalid character encoding in prompt"));
        assert!(!should_retry_zstd_uncompressed(true, false, 0, 400, "gzip option is unsupported"));
    }

    #[test]
    fn test_evaluate_models_etag_hint_baseline_cooldown_and_validation() {
        let node = format!("etag-ut-{}", Uuid::now_v7().simple());
        let ver = "0.177.3";
        let t0 = Instant::now();

        // Reject empty, oversized, and control-char values
        assert!(!evaluate_models_etag_hint(&node, ver, "", t0));
        assert!(!evaluate_models_etag_hint(&node, ver, "   ", t0));
        assert!(!evaluate_models_etag_hint(&node, ver, &"a".repeat(257), t0));
        assert!(!evaluate_models_etag_hint(&node, ver, "v1\r\nX-Inject: 1", t0));

        // First seen value establishes baseline without triggering refresh
        assert!(!evaluate_models_etag_hint(&node, ver, "\"v1\"", t0));
        // Unchanged value stays silent
        assert!(!evaluate_models_etag_hint(
            &node,
            ver,
            "\"v1\"",
            t0 + std::time::Duration::from_secs(1)
        ));
        // First change after baseline triggers refresh immediately
        let t1 = t0 + std::time::Duration::from_secs(2);
        assert!(evaluate_models_etag_hint(&node, ver, "\"v2\"", t1));
        // Subsequent change inside 60s cooldown is debounced
        assert!(!evaluate_models_etag_hint(
            &node,
            ver,
            "\"v3\"",
            t1 + std::time::Duration::from_secs(30)
        ));
        // After 60s cooldown expires, changed value triggers again
        let t2 = t1 + std::time::Duration::from_secs(60);
        assert!(evaluate_models_etag_hint(&node, ver, "\"v3\"", t2));

        // Cleanup synthetic entry
        MODELS_ETAG_HINT_STATE.remove(&(node, ver.to_string()));
    }

    #[test]
    fn test_inbound_content_encoding_parse_and_bounded_decompression() {
        use std::io::Write;

        let mk_ce = |vals: &[&str]| {
            let mut h = HeaderMap::new();
            for v in vals {
                h.append(header::CONTENT_ENCODING, HeaderValue::from_str(v).unwrap());
            }
            h
        };

        // 1. Header parsing matrix (case-insensitive, identity stripping, multi-header, stacked rejection)
        assert_eq!(
            parse_inbound_content_encoding(&HeaderMap::new()).unwrap(),
            InboundContentEncoding::Identity
        );
        assert_eq!(
            parse_inbound_content_encoding(&mk_ce(&["identity", " , IDENTITY "])).unwrap(),
            InboundContentEncoding::Identity
        );
        assert_eq!(
            parse_inbound_content_encoding(&mk_ce(&["ZSTD"])).unwrap(),
            InboundContentEncoding::Zstd
        );
        assert_eq!(
            parse_inbound_content_encoding(&mk_ce(&["identity, zstd"])).unwrap(),
            InboundContentEncoding::Zstd
        );
        assert_eq!(
            parse_inbound_content_encoding(&mk_ce(&["identity", "X-GZIP"])).unwrap(),
            InboundContentEncoding::Gzip
        );

        let err_stacked = parse_inbound_content_encoding(&mk_ce(&["zstd, gzip"])).unwrap_err();
        assert_eq!(err_stacked.status_code(), 415);
        assert!(matches!(
            err_stacked,
            AppError::Api { ref code, .. } if code == "UNSUPPORTED_CONTENT_ENCODING"
        ));
        let err_multi_stacked =
            parse_inbound_content_encoding(&mk_ce(&["zstd", "gzip"])).unwrap_err();
        assert_eq!(err_multi_stacked.status_code(), 415);

        let err_br = parse_inbound_content_encoding(&mk_ce(&["br"])).unwrap_err();
        assert_eq!(err_br.status_code(), 415);

        let mut h_bad_bytes = HeaderMap::new();
        h_bad_bytes.insert(
            header::CONTENT_ENCODING,
            HeaderValue::from_bytes(b"zstd\xff").unwrap(),
        );
        let err_bad = parse_inbound_content_encoding(&h_bad_bytes).unwrap_err();
        assert_eq!(err_bad.status_code(), 400);
        assert!(matches!(
            err_bad,
            AppError::Api { ref code, .. } if code == "INVALID_CONTENT_ENCODING"
        ));

        // 2. Roundtrip zstd & gzip decompression (including multi-member gzip, trailing-garbage,
        //    post-decompression permit shrinking, and RFC 8878 window header accounting)
        let budget = apicloud_core::budget::BodyMemoryBudget::new(4); // 4 MiB
        let payload = br#"{"model":"gpt-5.4","input":"hello world compressed payload"}"#;
        let zstd_vec = zstd::stream::encode_all(&payload[..], 1).unwrap();
        let (decoded_zstd, p_zstd) = decompress_inbound_bounded(
            InboundContentEncoding::Zstd,
            Bytes::from(zstd_vec.clone()),
            None,
            4096,
            &budget,
        )
        .unwrap();
        assert_eq!(decoded_zstd, Bytes::from_static(payload));
        assert_eq!(p_zstd.reserved_kb, 1);
        drop(p_zstd);
        assert_eq!(budget.available_kb(), 4096);

        // Verify post-decompression permit shrinking after 2x Vec growth on a 192 KiB payload
        let medium_raw = vec![b'a'; 192 * 1024];
        let medium_zstd = Bytes::from(zstd::stream::encode_all(&medium_raw[..], 1).unwrap());
        let medium_comp_permit = budget.try_acquire(medium_zstd.len()).unwrap();
        let (decoded_med, p_med) = decompress_inbound_bounded(
            InboundContentEncoding::Zstd,
            medium_zstd,
            Some(medium_comp_permit),
            512 * 1024,
            &budget,
        )
        .unwrap();
        assert_eq!(decoded_med.len(), 192 * 1024);
        assert_eq!(
            p_med.reserved_kb, 192,
            "permit must shrink to exact decoded KiB after decompression (no 2x overshoot or leftover compressed permit)"
        );
        assert_eq!(budget.available_kb(), 4096 - 192);
        drop(p_med);
        assert_eq!(budget.available_kb(), 4096);

        // RFC 8878 frame header inspection: excessive Window_Descriptor (exponent=31 => windowLog=41, 2 TiB) -> 413
        let huge_win_frame =
            Bytes::from_static(&[0x28, 0xB5, 0x2F, 0xFD, 0x00, 0xF8, 0x01, 0x00, 0x00]);
        let hdr_huge = inspect_zstd_first_frame_header(&huge_win_frame).unwrap();
        assert_eq!(hdr_huge.window_bytes, 1u64 << 41);
        let err_huge_win = decompress_inbound_bounded(
            InboundContentEncoding::Zstd,
            huge_win_frame,
            None,
            4096,
            &budget,
        )
        .err()
        .unwrap();
        assert_eq!(err_huge_win.status_code(), 413);
        assert!(matches!(
            err_huge_win,
            AppError::Api { ref code, .. } if code == "PAYLOAD_TOO_LARGE"
        ));
        assert_eq!(budget.available_kb(), 4096);

        // Single-segment frame declaring Frame_Content_Size > max_decoded rejected pre-decode with 413
        let fcs_oversize = Bytes::from_static(&[
            0x28, 0xB5, 0x2F, 0xFD, 0xA0, 0x88, 0x13, 0x00, 0x00, 0x01, 0x00, 0x00,
        ]);
        let err_fcs = decompress_inbound_bounded(
            InboundContentEncoding::Zstd,
            fcs_oversize,
            None,
            4096,
            &budget,
        )
        .err()
        .unwrap();
        assert_eq!(err_fcs.status_code(), 413);
        assert_eq!(budget.available_kb(), 4096);

        // Zstd C-heap window memory is accounted in BodyMemoryBudget (budget=2 MiB -> cap=1 MiB;
        // hold 1536 KiB leaving 512 KiB, frame requesting 1 MiB window -> 503 GATEWAY_MEMORY_BUDGET_EXHAUSTED)
        let win_1m_frame =
            Bytes::from_static(&[0x28, 0xB5, 0x2F, 0xFD, 0x00, 0x50, 0x01, 0x00, 0x00]);
        let b2m = apicloud_core::budget::BodyMemoryBudget::new(2);
        let hold_1536 = b2m.try_acquire(1536 * 1024).unwrap();
        let err_win_budget = decompress_inbound_bounded(
            InboundContentEncoding::Zstd,
            win_1m_frame,
            None,
            4 * 1024 * 1024,
            &b2m,
        )
        .err()
        .unwrap();
        assert_eq!(err_win_budget.status_code(), 503);
        assert!(matches!(
            err_win_budget,
            AppError::Api { ref code, .. } if code == "GATEWAY_MEMORY_BUDGET_EXHAUSTED"
        ));
        drop(hold_1536);
        assert_eq!(b2m.available_kb(), 2048);

        // Trailing non-zstd garbage after valid frame must fail closed with 400
        let mut zstd_trailing = zstd_vec;
        zstd_trailing.extend_from_slice(b"trailing-garbage");
        let err_ztrail = decompress_inbound_bounded(
            InboundContentEncoding::Zstd,
            Bytes::from(zstd_trailing),
            None,
            4096,
            &budget,
        )
        .err()
        .unwrap();
        assert_eq!(err_ztrail.status_code(), 400);
        assert!(matches!(
            err_ztrail,
            AppError::Api { ref code, .. } if code == "INVALID_CONTENT_ENCODING"
        ));
        assert_eq!(budget.available_kb(), 4096);

        let mut gz_buf = Vec::new();
        {
            let mut enc = flate2::write::GzEncoder::new(&mut gz_buf, flate2::Compression::fast());
            enc.write_all(&payload[..20]).unwrap();
            enc.finish().unwrap();
        }
        {
            let mut enc = flate2::write::GzEncoder::new(&mut gz_buf, flate2::Compression::fast());
            enc.write_all(&payload[20..]).unwrap();
            enc.finish().unwrap();
        }
        let (decoded_gz, p_gz) = decompress_inbound_bounded(
            InboundContentEncoding::Gzip,
            Bytes::from(gz_buf.clone()),
            None,
            4096,
            &budget,
        )
        .unwrap();
        assert_eq!(decoded_gz, Bytes::from_static(payload));
        drop(p_gz);
        assert_eq!(budget.available_kb(), 4096);

        // Trailing non-gzip garbage after valid member must fail closed with 400
        let mut gz_trailing = gz_buf;
        gz_trailing.extend_from_slice(b"trailing-garbage");
        let err_trail = decompress_inbound_bounded(
            InboundContentEncoding::Gzip,
            Bytes::from(gz_trailing),
            None,
            4096,
            &budget,
        )
        .err()
        .unwrap();
        assert_eq!(err_trail.status_code(), 400);
        assert_eq!(budget.available_kb(), 4096);

        // 3. Zip bomb defense: 256 KiB zeroes compressed to <200 B rejected at 64 KiB cap with 413
        let bomb_raw = vec![0u8; 256 * 1024];
        let zstd_bomb = Bytes::from(zstd::stream::encode_all(&bomb_raw[..], 3).unwrap());
        assert!(zstd_bomb.len() < 1024);
        let err_zbomb = decompress_inbound_bounded(
            InboundContentEncoding::Zstd,
            zstd_bomb,
            None,
            64 * 1024,
            &budget,
        )
        .err()
        .unwrap();
        assert_eq!(err_zbomb.status_code(), 413);
        assert!(matches!(
            err_zbomb,
            AppError::Api { ref code, .. } if code == "PAYLOAD_TOO_LARGE"
        ));
        assert_eq!(budget.available_kb(), 4096);

        let mut gz_bomb_vec = Vec::new();
        {
            let mut enc =
                flate2::write::GzEncoder::new(&mut gz_bomb_vec, flate2::Compression::best());
            enc.write_all(&bomb_raw).unwrap();
            enc.finish().unwrap();
        }
        assert!(gz_bomb_vec.len() < 1024);
        let err_gbomb = decompress_inbound_bounded(
            InboundContentEncoding::Gzip,
            Bytes::from(gz_bomb_vec),
            None,
            64 * 1024,
            &budget,
        )
        .err()
        .unwrap();
        assert_eq!(err_gbomb.status_code(), 413);
        assert_eq!(budget.available_kb(), 4096);

        // 4. Streaming BodyMemoryBudget enforcement mid-decompression (1 MiB budget vs 2 MiB gzip payload)
        let tight_budget = apicloud_core::budget::BodyMemoryBudget::new(1); // 1024 KiB
        let two_mb_raw = vec![0u8; 2 * 1024 * 1024];
        let mut two_mb_gz = Vec::new();
        {
            let mut enc =
                flate2::write::GzEncoder::new(&mut two_mb_gz, flate2::Compression::best());
            enc.write_all(&two_mb_raw).unwrap();
            enc.finish().unwrap();
        }
        let err_over_budget = decompress_inbound_bounded(
            InboundContentEncoding::Gzip,
            Bytes::from(two_mb_gz),
            None,
            4 * 1024 * 1024,
            &tight_budget,
        )
        .err()
        .unwrap();
        assert_eq!(err_over_budget.status_code(), 400);
        assert!(matches!(
            err_over_budget,
            AppError::Api { ref code, .. } if code == "REQUEST_BODY_TOO_LARGE"
        ));
        assert_eq!(
            tight_budget.available_kb(),
            1024,
            "streaming budget permits must be fully released on mid-stream abort"
        );

        // 4c. Small 1 MiB total budget rejects a streaming zstd level-3 frame declaring a 2 MiB window
        //     with 413 PAYLOAD_TOO_LARGE before libzstd allocates C-heap window buffers
        let half_mb_raw = vec![0u8; 512 * 1024];
        let half_mb_zstd_stream =
            Bytes::from(zstd::stream::encode_all(&half_mb_raw[..], 3).unwrap());
        let err_tight_win = decompress_inbound_bounded(
            InboundContentEncoding::Zstd,
            half_mb_zstd_stream.clone(),
            None,
            4 * 1024 * 1024,
            &tight_budget,
        )
        .err()
        .unwrap();
        assert_eq!(err_tight_win.status_code(), 413);
        assert!(matches!(
            err_tight_win,
            AppError::Api { ref code, .. } if code == "PAYLOAD_TOO_LARGE"
        ));
        assert_eq!(tight_budget.available_kb(), 1024);

        // 4d. Concurrent pressure on 4 MiB budget (max_allowed_window = 2 MiB):
        //     when 3.5 MiB is already held, a valid zstd frame (2 MiB window) or single-segment
        //     frame hits 503 GATEWAY_MEMORY_BUDGET_EXHAUSTED and releases all permits cleanly
        let hold_permit = budget.try_acquire(3584 * 1024).unwrap();
        let err_exhausted = decompress_inbound_bounded(
            InboundContentEncoding::Zstd,
            half_mb_zstd_stream,
            None,
            4 * 1024 * 1024,
            &budget,
        )
        .err()
        .unwrap();
        assert_eq!(err_exhausted.status_code(), 503);
        assert!(matches!(
            err_exhausted,
            AppError::Api { ref code, .. } if code == "GATEWAY_MEMORY_BUDGET_EXHAUSTED"
        ));
        drop(hold_permit);
        assert_eq!(budget.available_kb(), 4096);

        // 5. Empty / corrupted / plaintext masquerading as compressed -> 400 INVALID_CONTENT_ENCODING
        for enc in [InboundContentEncoding::Zstd, InboundContentEncoding::Gzip] {
            let e_empty = decompress_inbound_bounded(enc, Bytes::new(), None, 4096, &budget)
                .err()
                .unwrap();
            assert_eq!(e_empty.status_code(), 400);
            let e_plain = decompress_inbound_bounded(
                enc,
                Bytes::from_static(b"{\"plain\":true}"),
                None,
                4096,
                &budget,
            )
            .err()
            .unwrap();
            assert_eq!(e_plain.status_code(), 400);
            assert!(matches!(
                e_plain,
                AppError::Api { ref code, .. } if code == "INVALID_CONTENT_ENCODING"
            ));
            assert_eq!(budget.available_kb(), 4096);
        }
    }

    #[test]
    fn test_codex_usage_me_response_windows_option_conjunction_and_privacy() {
        use rust_decimal::Decimal;
        use std::str::FromStr;

        let tz: chrono_tz::Tz = "Asia/Shanghai".parse().unwrap();
        let now = chrono::DateTime::parse_from_rfc3339("2027-01-02T08:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let d = |s: &str| Decimal::from_str(s).unwrap();

        // 1. Uncapped across all 4 windows -> explicit `effective_usage_limit: null`, reached: false, valid month bounds
        let uncapped = UsageMeQuotaInputs {
            key_quota_limit: None,
            key_quota_used: d("12.3456789"),
            key_limit_5h: None,
            key_limit_1d: None,
            key_limit_7d: None,
            key_usage_5h: Decimal::ZERO,
            key_usage_1d: Decimal::ZERO,
            key_usage_7d: Decimal::ZERO,
            key_w5h_start: None,
            key_w1d_start: None,
            key_w7d_start: None,
            user_limit_5h: None,
            user_limit_1d: None,
            user_limit_7d: None,
            user_limit_total: None,
            user_usage_5h: Decimal::ZERO,
            user_usage_1d: Decimal::ZERO,
            user_usage_7d: Decimal::ZERO,
            user_usage_total: d("99.99"),
            user_w5h_start: None,
            user_w1d_start: None,
            user_w7d_start: None,
        };
        let r_uncapped = build_codex_usage_me_response(&uncapped, now, tz);
        assert_eq!(r_uncapped["reached"], json!(false));
        let p0 = &r_uncapped["usage_periods"][0];
        assert_eq!(r_uncapped["usage_periods"].as_array().unwrap().len(), 1);
        assert_eq!(p0["period"], json!("month"));
        assert!(p0["period_end"].as_i64().unwrap() > p0["period_start"].as_i64().unwrap());
        assert_eq!(p0["current_usage_amount"]["amount"], json!("12.345679"));
        assert_eq!(p0["current_usage_amount"]["unit"], json!("usd"));
        assert!(p0.as_object().unwrap().contains_key("effective_usage_limit"));
        assert!(p0["effective_usage_limit"].is_null());

        // 2. Single-sided User 7d cap ($500) where sibling key spent $450 and this key spent $10:
        //    R2-012 privacy -> current_usage_amount MUST be $10 (never $460), effective_usage_limit = $10 + ($500-$460) = $50!
        let mut user_7d_only = uncapped.clone();
        user_7d_only.key_usage_7d = d("10");
        user_7d_only.key_w7d_start = Some(now);
        user_7d_only.user_limit_7d = Some(d("500"));
        user_7d_only.user_usage_7d = d("460");
        user_7d_only.user_w7d_start = Some(now);
        let r_u7 = build_codex_usage_me_response(&user_7d_only, now, tz);
        assert_eq!(r_u7["reached"], json!(false));
        assert_eq!(r_u7["usage_periods"][0]["current_usage_amount"]["amount"], json!("10.000000"));
        assert_eq!(r_u7["usage_periods"][0]["effective_usage_limit"]["amount"], json!("50.000000"));

        // 3. Expired 5h window falls back to fresh [now, now + 18000) with effective usage 0
        let mut expired_5h = uncapped.clone();
        expired_5h.key_limit_5h = Some(d("25"));
        expired_5h.key_usage_5h = d("25");
        expired_5h.key_w5h_start = Some(now - Duration::hours(6));
        let r_5h = build_codex_usage_me_response(&expired_5h, now, tz);
        assert_eq!(r_5h["reached"], json!(false));
        assert_eq!(r_5h["usage_periods"][0]["current_usage_amount"]["amount"], json!("0.000000"));
        assert_eq!(r_5h["usage_periods"][0]["effective_usage_limit"]["amount"], json!("25.000000"));
        assert_eq!(r_5h["usage_periods"][0]["period_start"].as_i64(), Some(now.timestamp()));
        assert_eq!(r_5h["usage_periods"][0]["period_end"].as_i64(), Some(now.timestamp() + 18_000));

        // 4. Multiple reached windows tie-break: latest recovery time (`period_end` DESC) wins (total > 7d > 1d > 5h)
        let mut multi_reached = user_7d_only.clone();
        multi_reached.key_limit_1d = Some(d("5"));
        multi_reached.key_usage_1d = d("5");
        multi_reached.key_w1d_start = Some(now);
        multi_reached.user_usage_7d = d("500"); // 7d also reached
        let r_tie = build_codex_usage_me_response(&multi_reached, now, tz);
        assert_eq!(r_tie["reached"], json!(true));
        // 7d recovers later than 1d, so 7d window (`key_used = 10.000000`, `eff_limit = 10.000000`) wins
        assert_eq!(r_tie["usage_periods"][0]["current_usage_amount"]["amount"], json!("10.000000"));
        assert_eq!(r_tie["usage_periods"][0]["effective_usage_limit"]["amount"], json!("10.000000"));

        // 5. Same-window tie (`ul_eff == kl`) selects the later `period_end` (key 5h ends later than user 5h)
        let mut same_cap_5h = uncapped.clone();
        same_cap_5h.key_limit_5h = Some(d("20"));
        same_cap_5h.key_usage_5h = d("20");
        same_cap_5h.key_w5h_start = Some(now - Duration::hours(1)); // ends at now + 4h
        same_cap_5h.user_limit_5h = Some(d("20"));
        same_cap_5h.user_usage_5h = d("20");
        same_cap_5h.user_w5h_start = Some(now - Duration::hours(3)); // ends at now + 2h
        let r_same = build_codex_usage_me_response(&same_cap_5h, now, tz);
        assert_eq!(r_same["reached"], json!(true));
        assert_eq!(
            r_same["usage_periods"][0]["period_end"].as_i64(),
            Some((now + Duration::hours(4)).timestamp())
        );
    }

    #[test]
    fn test_extract_codex_quota_patch_from_ws_rate_limits_and_extra_deep_merge() {
        let now = chrono::DateTime::parse_from_rfc3339("2027-01-02T08:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let reset_5h = (now + Duration::hours(5)).timestamp();
        let reset_7d = (now + Duration::days(7)).timestamp();

        // 1. Primary `codex` family with singular `reset_at`, string `credits.balance`, and `plan_type`
        let primary_ev = json!({
            "type": "codex.rate_limits",
            "plan_type": "Pro",
            "rate_limits": {
                "primary": { "used_percent": 27.5, "window_minutes": 300, "reset_at": reset_5h },
                "secondary": { "used_percent": 61.0, "window_minutes": 10080, "reset_at": reset_7d }
            },
            "credits": { "has_credits": true, "unlimited": false, "balance": "14.25" }
        });
        let p1 = extract_codex_quota_patch_from_ws_rate_limits(&primary_ev, now)
            .expect("primary patch");
        assert_eq!(p1["codex_5h_used_percent"], json!(27.5));
        assert_eq!(p1["codex_7d_used_percent"], json!(61.0));
        assert_eq!(p1["codex_7d_window_minutes"], json!(10080));
        assert_eq!(p1["codex_credits_balance"], json!(14.25));
        assert_eq!(p1["plan_type"], json!("pro"));
        assert!(p1["codex_5h_reset_at"].as_str().unwrap().contains("2027-"));

        // 1b. 7d-only primary window (`window_minutes = 10080`) routes to 7d bucket + rejects epoch 0 reset_at
        let seven_day_only_ev = json!({
            "type": "codex.rate_limits",
            "rate_limits": {
                "primary": { "used_percent": 42.0, "window_minutes": 10080, "reset_at": 0 }
            }
        });
        let p_7d =
            extract_codex_quota_patch_from_ws_rate_limits(&seven_day_only_ev, now)
                .expect("7d-only patch");
        assert!(p_7d.get("codex_5h_used_percent").is_none());
        assert_eq!(p_7d["codex_7d_used_percent"], json!(42.0));
        assert_eq!(p_7d["codex_7d_window_minutes"], json!(10080));
        assert!(p_7d.get("codex_7d_reset_at").is_none(), "reset_at=0 must be discarded");

        // 1c. Invalid sub-family name (control chars / invalid chars / >48B) is rejected rather than falling back to primary
        let bad_fam_ev = json!({
            "type": "codex.rate_limits",
            "metered_limit_name": "../bad\nfamily",
            "rate_limits": { "primary": { "used_percent": 50.0, "window_minutes": 300 } }
        });
        assert!(extract_codex_quota_patch_from_ws_rate_limits(&bad_fam_ev, now).is_none());

        // 2. Non-primary `metered_limit_name` emits delta-only hyphenated HTTP-aligned key + `i64` epoch reset_at
        //    (never copying stale in-memory sibling entries, delegating cross-turn merging to PG JSONB merge).
        let sub_ev = json!({
            "type": "codex.rate_limits",
            "metered_limit_name": "codex-bengalfox",
            "rate_limits": {
                "primary": { "used_percent": 88.0, "window_minutes": 300, "reset_at": reset_5h }
            }
        });
        let p2 = extract_codex_quota_patch_from_ws_rate_limits(&sub_ev, now)
            .expect("sub-family patch");
        assert!(p2.get("codex_5h_used_percent").is_none(), "sub-family must never overwrite primary 5h bucket");
        assert_eq!(p2["codex_extra_limits"].as_object().unwrap().len(), 1);
        assert_eq!(p2["codex_extra_limits"]["codex-bengalfox"]["primary_used_percent"], json!(88.0));
        assert_eq!(p2["codex_extra_limits"]["codex-bengalfox"]["primary_reset_at"], json!(reset_5h));

        // 3. Same-turn coalescing merges primary + multiple sub-families into one atomic delta patch
        let sub_ev2 = json!({
            "type": "codex.rate_limits",
            "limit_id": "codex_spark",
            "rate_limits": {
                "primary": { "used_percent": 19.0, "window_minutes": 300, "reset_at": reset_5h }
            }
        });
        let mut merged = None;
        merge_ws_rate_limits_patch(&mut merged, &primary_ev, now);
        merge_ws_rate_limits_patch(&mut merged, &sub_ev, now);
        merge_ws_rate_limits_patch(&mut merged, &sub_ev2, now);
        let merged = Value::Object(merged.expect("merged turn patch"));
        assert_eq!(merged["codex_5h_used_percent"], json!(27.5));
        assert_eq!(merged["plan_type"], json!("pro"));
        assert_eq!(merged["codex_extra_limits"]["codex-bengalfox"]["primary_used_percent"], json!(88.0));
        assert_eq!(merged["codex_extra_limits"]["codex_spark"]["primary_used_percent"], json!(19.0));

        // 4. `codex_extra_limits_digest` includes `plan_type` so repeated PersistQuiet with same plan_type
        //    is deduplicated and a changed plan_type is admitted again.
        let fresh_acc_extra = json!({
            "codex_5h_used_percent": 27.5,
            "codex_usage_updated_at": now.to_rfc3339(),
            "plan_type": "plus"
        });
        let plan_pro_patch = json!({ "plan_type": "pro", "codex_usage_updated_at": now.to_rfc3339() });
        let plan_team_patch = json!({ "plan_type": "team", "codex_usage_updated_at": now.to_rfc3339() });
        let t0 = Instant::now();
        let node = "test-plan-type-digest-node";
        assert!(allow_codex_quota_persist_for_patch(
            node,
            99001,
            &fresh_acc_extra,
            &plan_pro_patch,
            QuotaPersistDecision::PersistQuiet,
            now,
            t0,
        ));
        // Even after debounce window passes, identical `plan_type` digest is suppressed
        assert!(!allow_codex_quota_persist_for_patch(
            node,
            99001,
            &fresh_acc_extra,
            &plan_pro_patch,
            QuotaPersistDecision::PersistQuiet,
            now,
            t0 + std::time::Duration::from_secs(60),
        ));
        // Different `plan_type` produces a new digest and is allowed
        assert!(allow_codex_quota_persist_for_patch(
            node,
            99001,
            &fresh_acc_extra,
            &plan_team_patch,
            QuotaPersistDecision::PersistQuiet,
            now,
            t0 + std::time::Duration::from_secs(60),
        ));

        // 5. Sub-family `reset_at` ±1s jitter, countdown `reset_after_seconds`, idle `used=0` drift,
        //    and mixed HTTP/WS partial-key alternation never cause ping-pong PG writes.
        let defaults = QuotaAutoPauseDefaults::default();
        let base_reset_bucket = (now.timestamp() + 18_000) / 60 * 60 + 10;
        let acc_with_sub = json!({
            "codex_5h_used_percent": 27.5,
            "codex_usage_updated_at": now.to_rfc3339(),
            "codex_extra_limits": {
                "codex-bengalfox": {
                    "primary_used_percent": 42.0,
                    "primary_window_minutes": 300,
                    "primary_reset_at": base_reset_bucket,
                    "primary_reset_after_seconds": 18000
                },
                "codex-idle": {
                    "primary_used_percent": 0.0,
                    "primary_reset_at": now.timestamp() + 5
                }
            }
        });
        let jittered_http_patch = json!({
            "codex_5h_used_percent": 27.5,
            "codex_extra_limits": {
                "codex-bengalfox": {
                    "primary_used_percent": 42.0,
                    "primary_window_minutes": 300,
                    "primary_reset_at": base_reset_bucket + 2,
                    "primary_reset_after_seconds": 17998
                },
                "codex-idle": {
                    "primary_used_percent": 0.0,
                    "primary_reset_at": now.timestamp() + 20
                }
            }
        });
        assert_eq!(
            should_persist_codex_quota_patch(&acc_with_sub, &jittered_http_patch, &defaults, now),
            QuotaPersistDecision::Skip,
            "sub-family ±2s reset jitter, countdown seconds, and idle used=0 drift must Skip"
        );

        // Mixed WS (plan_type only) + HTTP (codex-bengalfox only) alternation deduplicates cleanly
        let node_mix = "test-mixed-http-ws-quiet-node";
        let t_mix = Instant::now();
        let stale_acc_no_plan = json!({
            "codex_5h_used_percent": 27.5,
            "codex_usage_updated_at": now.to_rfc3339()
        });
        let ws_plan_only = json!({ "plan_type": "pro" });
        let http_sub_v1 = json!({
            "codex_extra_limits": {
                "codex-bengalfox": {
                    "primary_used_percent": 42.0,
                    "primary_reset_at": base_reset_bucket,
                    "primary_reset_after_seconds": 18000
                }
            }
        });
        let http_sub_v1_jitter = json!({
            "codex_extra_limits": {
                "codex-bengalfox": {
                    "primary_used_percent": 42.0,
                    "primary_reset_at": base_reset_bucket + 1,
                    "primary_reset_after_seconds": 17990
                }
            }
        });
        assert!(allow_codex_quota_persist_for_patch(
            node_mix, 99002, &stale_acc_no_plan, &ws_plan_only, QuotaPersistDecision::PersistQuiet, now, t_mix
        ));
        assert!(allow_codex_quota_persist_for_patch(
            node_mix, 99002, &stale_acc_no_plan, &http_sub_v1, QuotaPersistDecision::PersistQuiet, now, t_mix + std::time::Duration::from_secs(20)
        ));
        // Alternating back to WS plan_type or jittered HTTP sub-family must BOTH be suppressed
        assert!(!allow_codex_quota_persist_for_patch(
            node_mix, 99002, &stale_acc_no_plan, &ws_plan_only, QuotaPersistDecision::PersistQuiet, now, t_mix + std::time::Duration::from_secs(40)
        ));
        assert!(!allow_codex_quota_persist_for_patch(
            node_mix, 99002, &stale_acc_no_plan, &http_sub_v1_jitter, QuotaPersistDecision::PersistQuiet, now, t_mix + std::time::Duration::from_secs(60)
        ));
        // Adding a new sibling sub-family via real `extract_codex_quota_patch_from_ws_rate_limits`
        // must NOT carry stale `codex-bengalfox=10.0` from memory snapshot (no rollback / no ping-pong).
        let stale_acc_with_old_bengalfox = json!({
            "codex_5h_used_percent": 27.5,
            "codex_usage_updated_at": now.to_rfc3339(),
            "codex_extra_limits": {
                "codex-bengalfox": { "primary_used_percent": 10.0 }
            }
        });
        let node_e2e = "test-http-ws-no-rollback-node";
        let t_e2e = Instant::now();
        // Turn 1: HTTP updates codex-bengalfox to 42.0 (stale memory snapshot still has 10.0)
        assert!(allow_codex_quota_persist_for_patch(
            node_e2e, 99003, &stale_acc_with_old_bengalfox, &http_sub_v1, QuotaPersistDecision::PersistQuiet, now, t_e2e
        ));
        // Turn 2: WS receives codex-spark=18.0 through real extractor -> delta patch only contains codex-spark
        let ws_spark_ev = json!({
            "type": "codex.rate_limits",
            "metered_limit_name": "codex-spark",
            "rate_limits": { "primary": { "used_percent": 18.0, "window_minutes": 300 } }
        });
        let ws_spark_patch = extract_codex_quota_patch_from_ws_rate_limits(&ws_spark_ev, now)
            .expect("ws spark delta");
        assert!(
            ws_spark_patch["codex_extra_limits"].get("codex-bengalfox").is_none(),
            "WS extractor must emit delta only and never copy stale sibling codex-bengalfox"
        );
        assert!(allow_codex_quota_persist_for_patch(
            node_e2e, 99003, &stale_acc_with_old_bengalfox, &ws_spark_patch, QuotaPersistDecision::PersistQuiet, now, t_e2e + std::time::Duration::from_secs(20)
        ));
        // Turn 3: Next HTTP codex-bengalfox=42.0 (jittered) MUST still match cached 42.0 -> zero ping-pong!
        assert!(!allow_codex_quota_persist_for_patch(
            node_e2e, 99003, &stale_acc_with_old_bengalfox, &http_sub_v1_jitter, QuotaPersistDecision::PersistQuiet, now, t_e2e + std::time::Duration::from_secs(40)
        ));

        // 6. Snapshot reload (newer `codex_usage_updated_at` from peer node / WHAM) invalidates
        //    stale quiet-persist cache so reverting back to an earlier value is never swallowed.
        let reloaded_acc_extra = json!({
            "codex_5h_used_percent": 27.5,
            "codex_usage_updated_at": (now + Duration::seconds(10)).to_rfc3339(),
            "plan_type": "team"
        });
        assert!(
            allow_codex_quota_persist_for_patch(
                node,
                99001,
                &reloaded_acc_extra,
                &plan_pro_patch,
                QuotaPersistDecision::PersistQuiet,
                now + Duration::seconds(10),
                t0 + std::time::Duration::from_secs(120),
            ),
            "reloaded snapshot with new updated_at must invalidate stale cached plan_type=pro"
        );
    }
}
