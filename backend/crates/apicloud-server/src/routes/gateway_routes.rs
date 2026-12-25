use apicloud_core::billing::{TokenUsage, calculate_token_cost, evaluate_peak_multiplier};
use apicloud_core::client_gate::{
    InboundClientKind, enforce_account_codex_only, enforce_gateway_client_allowlist,
    is_valid_stainless_lang,
};
use apicloud_core::domain::{
    AccountSnapshot, ApiKeyAuthSnapshot, OpsErrorLogEvent, ProxySnapshot, UsageSettlementEvent,
};
use apicloud_core::error::{AppError, ErrorCategory, ErrorPhase};
use apicloud_core::validation::{
    business_day_midnight_epoch, business_week_monday_midnight_epoch, decimal_usd_to_micros,
    safe_pagination,
};
use apicloud_db::repos::{
    set_account_error, set_account_overload, set_account_rate_limited,
    set_account_temp_unschedulable, update_account_codex_extra,
};
use apicloud_openai::catalog::{
    build_local_codex_fallback_manifest, build_standard_models_list, codex_manifest_cache_key,
    compute_etag, find_standard_model, validate_codex_manifest_health,
};
use apicloud_openai::fingerprint::{
    apply_fingerprint_body, apply_fingerprint_headers, resolve_codex_fingerprint_ids,
};
use apicloud_openai::sse::{
    FirstOutputStage, ResponsesToChatSseTranslator, SseFrameInspector, extract_usage_from_value,
    parse_codex_ratelimit_headers,
};
use apicloud_openai::transform::{
    chat_completions_to_responses, compress_zstd, derive_session_hash, estimate_input_tokens_safe,
    parse_and_validate_ingress, responses_json_to_chat_completion, strip_invalid_encrypted_content,
    transform_for_codex_oauth,
};
use apicloud_openai::upstream_error::{
    UpstreamErrorAction, classify_upstream_error, extract_retry_after_from_json,
};
use apicloud_openai::ws::{WsPoolKey, compute_handshake_compat_key};
use apicloud_redis::cache::QuotaEntityKey;
use apicloud_redis::lua::{
    AdmitOutcome, AdmitParams, SettleParams, admit_request, settle_request,
};
use apicloud_redis::state::{
    acquire_ws_ingress_lease, check_ip_rate_limit, clear_sticky_session, get_models_manifest_cache,
    parse_response_owner, refresh_ws_ingress_lease, release_account_concurrency_slot,
    release_ws_ingress_lease, set_models_manifest_cache, set_response_owner,
};
use apicloud_scheduler::scheduler::{ScheduleRequest, ScheduledAccount};
use axum::Json;
use axum::body::Body;
use axum::extract::ws::{Message as AxumWsMsg, WebSocket as AxumWebSocket, WebSocketUpgrade};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use chrono::{Duration, Utc};
use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::Mutex;
use tracing::{debug, warn};
use uuid::Uuid;
use wreq::ws::message::Message as WreqWsMsg;

use crate::auth::{authenticate_api_key, extract_api_key_from_headers, extract_real_ip};
use crate::http_error::ApiResult;
use crate::routes::public_routes::build_key_usage_payload;
use crate::state::AppState;

const CHATGPT_CODEX_RESPONSES_URL: &str = "https://chatgpt.com/backend-api/codex/responses";
const CHATGPT_CODEX_COMPACT_URL: &str = "https://chatgpt.com/backend-api/codex/responses/compact";
const CHATGPT_CODEX_WS_URL: &str = "wss://chatgpt.com/backend-api/codex/responses";
const CHATGPT_CODEX_MODELS_URL: &str = "https://chatgpt.com/backend-api/codex/models";
const CHATGPT_ALPHA_SEARCH_URL: &str = "https://chatgpt.com/backend-api/codex/alpha/search";

/// RAII guard guaranteeing Redis concurrency slots & inflight reservations are ALWAYS settled
/// even if the request handler errors, cancels, or the client disconnects mid-flight.
struct AdmissionGuard {
    state: AppState,
    params: SettleParams,
    settled: bool,
}

impl AdmissionGuard {
    fn new(state: AppState, params: SettleParams) -> Self {
        Self {
            state,
            params,
            settled: false,
        }
    }

    fn set_account(&mut self, account_id: i64) {
        self.params.account_id = Some(account_id);
    }

    /// Prevent failed or overloaded completions from pinning/overwriting sticky session affinity.
    fn skip_sticky_update(&mut self) {
        self.params.sticky_session_hash = None;
    }

    async fn release_current_account(&mut self) {
        // F-053: cancel-safe release — await Redis ZREM BEFORE clearing account_id
        if let Some(prev_aid) = self.params.account_id {
            if let Err(e) =
                release_account_concurrency_slot(&self.state.redis, prev_aid, &self.params.req_id)
                    .await
            {
                warn!(
                    req_id = %self.params.req_id,
                    account_id = prev_aid,
                    error = %e,
                    "Failed to release upstream account concurrency slot before failover"
                );
            }
            self.params.account_id = None;
        }
    }

    /// Recompute current business-day/week boundaries at settlement time (F-015),
    /// settle Redis quota & enqueue PG micro-batch atomically under quota read locks (F-054),
    /// and mark settled AFTER await completes for cancel safety (F-053).
    async fn settle_now_with_usage(
        mut self,
        cost_micros: i64,
        usage_event: Option<UsageSettlementEvent>,
    ) {
        let now = Utc::now();
        self.params.now_sec = now.timestamp();
        self.params.today_midnight_tz_sec =
            business_day_midnight_epoch(now, self.state.cfg.timezone);
        self.params.week_monday_midnight_tz_sec =
            business_week_monday_midnight_epoch(now, self.state.cfg.timezone);
        self.params.actual_cost_micros = cost_micros;

        let u_lock = self
            .state
            .caches
            .quota_lock(QuotaEntityKey::User(self.params.user_id));
        let k_lock = self
            .state
            .caches
            .quota_lock(QuotaEntityKey::ApiKey(self.params.api_key_id));
        let _u_read = u_lock.read().await;
        let _k_read = k_lock.read().await;
        if let Err(e) = settle_request(&self.state.redis, &self.params).await {
            warn!(
                req_id = %self.params.req_id,
                user_id = self.params.user_id,
                api_key_id = self.params.api_key_id,
                error = %e,
                "Failed to settle request in Redis"
            );
        }
        if let Some(mut ev) = usage_event {
            ev.settled_at = now;
            ev.today_midnight_epoch = self.params.today_midnight_tz_sec;
            ev.week_monday_midnight_epoch = self.params.week_monday_midnight_tz_sec;
            self.state.batcher.enqueue_usage(ev).await;
        }
        self.settled = true;
    }

    async fn settle_now(self, cost_micros: i64) {
        self.settle_now_with_usage(cost_micros, None).await;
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
            // Never overwrite existing sticky session binding on abnormal/failed abort (#9499)
            params.sticky_session_hash = None;
            tokio::spawn(async move {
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
    enforce_active: bool,
) -> Result<(Arc<ApiKeyAuthSnapshot>, String), AppError> {
    let client_ip = extract_real_ip(headers, state.cfg.trust_proxy_headers);
    let raw_key = extract_api_key_from_headers(headers).ok_or_else(|| {
        AppError::unauthorized(
            "API_KEY_REQUIRED",
            "API key is required in Authorization (Bearer) or x-api-key header",
        )
    })?;
    let snap = authenticate_api_key(state, &raw_key, &client_ip, enforce_active).await?;
    Ok((snap, client_ip))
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

    let params = AdmitParams {
        user_id: snap.user_id,
        api_key_id: snap.api_key_id,
        group_id: snap.group.id,
        req_id: req_id.to_string(),
        user_concurrency_limit: snap.user_concurrency_limit,
        slot_ttl_sec: 900,
        user_rpm_limit: snap.user_rpm_limit.unwrap_or(-1),
        est_cost_micros,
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
                // Verify ownership on previous_response_id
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
                        today_midnight_tz_sec: midnight,
                        week_monday_midnight_tz_sec: week_monday,
                        account_id: None,
                        sticky_session_hash: sticky_hash,
                        sticky_ttl_sec: settings.scheduler.sticky_session_ttl_seconds,
                        expected_prev_sticky_account: sticky_account_id,
                    },
                );
                return Ok((guard, sticky_account_id, resp_acc_id));
            }
            AdmitOutcome::CacheMiss { which } if attempt == 0 => {
                // Flush micro-batch + write-locked atomic PG -> Redis hydration!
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
                debug!(
                    req_id = %req_id,
                    user_id = snap.user_id,
                    api_key_id = snap.api_key_id,
                    group_id = snap.group.id,
                    code = %code,
                    detail = %detail,
                    "Redis Lua admission rejected request"
                );
                if code.contains("CONCURRENCY") || code.contains("RPM") {
                    return Err(AppError::rate_limited(
                        code,
                        "Concurrency or RPM limit exceeded",
                        Some(2),
                    ));
                }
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

// =============================================================================
// 1. POST /v1/responses, /responses, /backend-api/codex/responses, /compact, /input_tokens
// =============================================================================

pub async fn responses_http(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<Response> {
    handle_responses_inner(state, headers, body, "/v1/responses", false, false).await
}

pub async fn responses_compact(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<Response> {
    handle_responses_inner(state, headers, body, "/v1/responses/compact", true, false).await
}

pub async fn responses_input_tokens(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<Response> {
    let settings = state.settings.load();
    let _client_kind = check_inbound_client_gate(&headers, &settings.codex_client)?;
    let (_snap, _ip) = authenticate_gateway_key(&state, &headers, true).await?;
    // F-056: enforce global large-body memory budget on input_tokens endpoint
    let _body_permit = state.body_budget.try_acquire(body.len())?;
    let val: Value = serde_json::from_slice(&body)
        .map_err(|e| AppError::bad_request("INVALID_JSON", e.to_string()))?;
    // Safely skip inline Base64 image data URIs when estimating tokens (#7148)
    let approx = estimate_input_tokens_safe(&val);
    Ok(Json(json!({
        "object": "response.input_tokens",
        "input_tokens": approx
    }))
    .into_response())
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

async fn handle_responses_inner(
    state: AppState,
    headers: HeaderMap,
    raw_body: Bytes,
    inbound_endpoint: &str,
    is_compact: bool,
    convert_to_chat_completion: bool,
) -> ApiResult<Response> {
    let started = Instant::now();
    let req_id = format!("req_{}", Uuid::now_v7().simple());
    let settings = state.settings.load();
    let client_kind = check_inbound_client_gate(&headers, &settings.codex_client)?;
    let (snap, client_ip) = authenticate_gateway_key(&state, &headers, true).await?;

    // Global large-body memory budget permit (F-056: wrapped in Option so we drop it immediately after dispatch)
    let mut body_permit = Some(state.body_budget.try_acquire(raw_body.len())?);

    let (parsed_val, mut meta) = parse_and_validate_ingress(&raw_body)?;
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
        has_sticky = sticky_hash.is_some(),
        has_prev_resp = meta.previous_response_id.is_some(),
        reasoning_effort = ?meta.reasoning_effort,
        service_tier = ?meta.service_tier,
        client_ip = %client_ip,
        ua = headers.get(header::USER_AGENT).and_then(|v| v.to_str().ok()).unwrap_or(""),
        "Gateway HTTP request admitted for routing"
    );
    let (mut guard, sticky_aid, resp_aid) = admit_with_rehydration(
        &state,
        &snap,
        &req_id,
        10_000, // 0.0001 USD conservative inflight pre-reserve
        sticky_hash.clone(),
        meta.previous_response_id.clone(),
    )
    .await?;

    let mut excluded: HashSet<i64> = HashSet::new();
    let mut refreshed_oauth_accounts: HashSet<i64> = HashSet::new();
    let mut last_codex_gate_err: Option<AppError> = None;
    let mut working_val = parsed_val;
    let mut compact_fallback_used = false;
    let mut stripped_encrypted_once = false;

    let is_codex_client = matches!(client_kind, InboundClientKind::CodexOfficial);

    for attempt in 0..4 {
        // Release any previously acquired account concurrency slot before failover retry!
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
            response_account_id: resp_aid,
            excluded_accounts: excluded.clone(),
        };

        let scheduled = match state
            .scheduler
            .select_and_acquire(&sched_req, &settings.scheduler, &settings.quota_auto_pause)
            .await
        {
            Ok(s) => s,
            Err(err) => {
                let final_err = last_codex_gate_err.unwrap_or(err);
                record_gateway_error(&state, &req_id, &snap, None, None, Some(&meta.model), inbound_endpoint, &final_err, None, started, &client_ip, &headers);
                return Err(final_err.into());
            }
        };

        let acc = &scheduled.account;
        guard.set_account(acc.id);

        if let Err(err) = check_codex_client_gate(client_kind, acc, &settings.codex_client) {
            // In mixed pools (OAuth codex-only + API Key), skip this OAuth account and try others first.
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

        let (upstream_url, outbound_body, is_oauth, bearer, extra_headers) =
            prepare_upstream_responses_request(
                &state,
                acc,
                &working_val,
                &raw_body,
                &upstream_model,
                is_compact,
                force_tier,
                &headers,
                sticky_hash.as_deref(),
                snap.api_key_id,
                &settings.codex_client,
            )?;

        let client_guard = if is_oauth {
            state
                .http_pool
                .acquire_oauth_client(acc.id, scheduled.proxy.as_deref())?
        } else {
            state
                .http_pool
                .acquire_apikey_client(acc.id, scheduled.proxy.as_deref())?
        };

        let mut req_builder = client_guard
            .client()
            .post(&upstream_url)
            .header("Authorization", format!("Bearer {bearer}"))
            .header("Content-Type", "application/json");

        for (hk, hv) in &extra_headers {
            req_builder = req_builder.header(hk.as_str(), hv.as_str());
        }

        // Optional zstd body compression for Codex OAuth
        let send_bytes = if is_oauth
            && acc
                .extra
                .get("codex_request_compression")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
        {
            req_builder = req_builder.header("Content-Encoding", "zstd");
            compress_zstd(&outbound_body)?
        } else {
            outbound_body
        };

        let first_output_timeout = {
            let high_reasoning = meta
                .reasoning_effort
                .as_deref()
                .is_some_and(|e| matches!(e, "high" | "xhigh" | "max"))
                || upstream_model.contains("o3")
                || upstream_model.contains("o4")
                || upstream_model.contains("pro");
            let secs = if high_reasoning {
                settings.codex_client.high_reasoning_first_output_timeout_seconds
            } else {
                settings.codex_client.first_output_timeout_seconds
            }
            .max(10);
            std::time::Duration::from_secs(secs)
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
            upstream_url = %upstream_url,
            outbound_bytes = send_bytes.len(),
            timeout_secs = first_output_timeout.as_secs(),
            "Dispatching upstream HTTP request"
        );

        let upstream_resp = match tokio::time::timeout(
            first_output_timeout,
            req_builder.body(send_bytes).send(),
        )
        .await
        {
            Ok(Ok(r)) => r,
            Ok(Err(e)) => {
                let err_str = e.to_string();
                let is_proxy_auth = err_str.contains("authentication") || err_str.contains("407");
                let cd_secs = if is_proxy_auth {
                    settings.cooldowns.proxy_auth_cooldown_seconds
                } else {
                    settings.cooldowns.reachability_cooldown_seconds
                };
                debug!(
                    req_id = %req_id,
                    attempt = attempt + 1,
                    account_id = acc.id,
                    proxy_id = ?acc.proxy_id,
                    elapsed_ms = attempt_started.elapsed().as_millis() as i64,
                    cooldown_secs = cd_secs,
                    err = %err_str,
                    "Upstream transport error; applying cooldown and failing over"
                );
                if let Some(pid) = acc.proxy_id
                    && (err_str.contains("h2") || err_str.contains("HTTP/2") || err_str.contains("reset"))
                {
                    state.http_pool.record_proxy_h2_error(pid, &settings.cooldowns);
                }
                let _ = set_account_temp_unschedulable(
                    &state.db,
                    acc.id,
                    Utc::now() + Duration::seconds(cd_secs as i64),
                    &format!("transport: {err_str}"),
                )
                .await;
                state.ewma.record_error(acc.id);
                excluded.insert(acc.id);
                state.reload_scheduler_snapshot().await;
                continue;
            }
            Err(_) => {
                // First-byte/header timeout (#2738 / #4248): soft overload cooldown + failover
                let _ = state.ewma.record_overload(acc.id);
                let cd = state.ewma.get(acc.id).overload_backoff_seconds(
                    settings.cooldowns.overload_529_default_seconds,
                    settings.cooldowns.retry_after_max_seconds,
                );
                let _ = set_account_overload(&state.db, acc.id, Utc::now() + Duration::seconds(cd as i64)).await;
                excluded.insert(acc.id);
                state.reload_scheduler_snapshot().await;
                continue;
            }
        };

        let up_status = upstream_resp.status();
        let up_headers = upstream_resp.headers().clone();

        debug!(
            req_id = %req_id,
            attempt = attempt + 1,
            account_id = acc.id,
            status = up_status.as_u16(),
            header_latency_ms = attempt_started.elapsed().as_millis() as i64,
            content_type = up_headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or(""),
            has_turn_state = up_headers.contains_key("x-codex-turn-state"),
            codex_5h = up_headers.get("x-codex-primary-used-percent").and_then(|v| v.to_str().ok()).unwrap_or(""),
            codex_7d = up_headers.get("x-codex-secondary-used-percent").and_then(|v| v.to_str().ok()).unwrap_or(""),
            "Received upstream HTTP response headers"
        );

        // Persist Codex 5h/7d rate-limit headers asynchronously when present
        if let Some(patch) = parse_codex_ratelimit_headers(&up_headers) {
            let db = state.db.clone();
            let aid = acc.id;
            tokio::spawn(async move {
                let _ = update_account_codex_extra(&db, aid, patch, None).await;
            });
        }

        if !up_status.is_success() {
            let err_bytes = upstream_resp.bytes().await.unwrap_or_default();
            let err_text = String::from_utf8_lossy(&err_bytes).to_string();
            let code_u16 = up_status.as_u16();
            let err_lower = err_text.to_ascii_lowercase();

            // F-014: Self-heal `/compact` fallback model ONLY on model-unsupported / 400-404 errors,
            // and keep `meta.model` synchronized for accurate billing & logging.
            if is_compact
                && !compact_fallback_used
                && matches!(code_u16, 400 | 404)
                && (err_lower.contains("model")
                    || err_lower.contains("unsupported")
                    || err_lower.contains("not found")
                    || err_lower.contains("compact"))
                && let Some(obj) = working_val.as_object_mut()
            {
                let fb = settings.codex_client.compact_fallback_model.clone();
                obj.insert("model".into(), Value::String(fb.clone()));
                meta.model = fb;
                compact_fallback_used = true;
                continue;
            }

            let action = classify_upstream_error(code_u16, &up_headers, &err_text);
            debug!(
                req_id = %req_id,
                attempt = attempt + 1,
                account_id = acc.id,
                status = code_u16,
                action = ?action,
                safe_msg = %sanitize_upstream_error_message(&err_text, code_u16),
                "Classified non-2xx upstream HTTP error"
            );
            match action {
                UpstreamErrorAction::InvalidEncryptedContent => {
                    if !stripped_encrypted_once
                        && let Ok((stripped, removed)) = strip_invalid_encrypted_content(
                            &serde_json::to_vec(&working_val).unwrap_or_default(),
                        )
                        && removed > 0
                        && let Ok(next_v) = serde_json::from_slice(&stripped)
                    {
                        working_val = next_v;
                        stripped_encrypted_once = true;
                        continue;
                    }
                }
                UpstreamErrorAction::AccountDeactivated { snippet } => {
                    let _ = set_account_error(&state.db, acc.id, &format!("Account deactivated: {snippet}")).await;
                    state.ewma.record_error(acc.id);
                    excluded.insert(acc.id);
                    state.reload_scheduler_snapshot().await;
                    continue;
                }
                UpstreamErrorAction::IpNotAuthorized { cooldown_secs, snippet } => {
                    let _ = set_account_temp_unschedulable(
                        &state.db,
                        acc.id,
                        Utc::now() + Duration::seconds(cooldown_secs as i64),
                        &format!("proxy_ip_rejected: {snippet}"),
                    )
                    .await;
                    state.ewma.record_error(acc.id);
                    excluded.insert(acc.id);
                    state.reload_scheduler_snapshot().await;
                    continue;
                }
                UpstreamErrorAction::CloudflareHtml403 { cooldown_secs } => {
                    // Brief cooldown only — never permanently ban accounts on edge HTML 403 (#4491)
                    let _ = set_account_temp_unschedulable(
                        &state.db,
                        acc.id,
                        Utc::now() + Duration::seconds(cooldown_secs as i64),
                        "cloudflare_html_403",
                    )
                    .await;
                    excluded.insert(acc.id);
                    state.reload_scheduler_snapshot().await;
                    continue;
                }
                UpstreamErrorAction::OAuthTokenInvalid { missing_scope, snippet } => {
                    if is_oauth
                        && !missing_scope
                        && refreshed_oauth_accounts.insert(acc.id)
                        && let Ok(Some(_)) = state.refresh_and_persist_oauth_token(acc.id).await
                    {
                        // Retry same account immediately with freshly refreshed OAuth token (#5542)
                        continue;
                    }
                    let msg = if missing_scope {
                        format!("OAuth missing scope (re-authorize required): {snippet}")
                    } else {
                        format!("Upstream 401: {snippet}")
                    };
                    let _ = set_account_error(&state.db, acc.id, &msg).await;
                    state.reload_scheduler_snapshot().await;
                    excluded.insert(acc.id);
                    continue;
                }
                UpstreamErrorAction::UsageLimitOrQuota { retry_after_secs } => {
                    // Never shorten existing long cooldowns (PG uses GREATEST) + failover immediately
                    let ra = retry_after_secs
                        .unwrap_or(settings.cooldowns.rate_limit_429_default_seconds)
                        .min(settings.cooldowns.retry_after_max_seconds);
                    let _ = set_account_rate_limited(&state.db, acc.id, Utc::now() + Duration::seconds(ra as i64)).await;
                    state.ewma.record_error(acc.id);
                    excluded.insert(acc.id);
                    state.reload_scheduler_snapshot().await;
                    continue;
                }
                UpstreamErrorAction::ServerOverloaded { retry_after_secs } => {
                    // Exponential overload backoff + Sticky Escape trigger (#8239 / #8645 / #9183)
                    let _ = state.ewma.record_overload(acc.id);
                    let backoff = state.ewma.get(acc.id).overload_backoff_seconds(
                        settings.cooldowns.overload_529_default_seconds,
                        settings.cooldowns.retry_after_max_seconds,
                    );
                    let cd = retry_after_secs
                        .unwrap_or(backoff)
                        .max(backoff)
                        .min(settings.cooldowns.retry_after_max_seconds);
                    let _ = set_account_overload(&state.db, acc.id, Utc::now() + Duration::seconds(cd as i64)).await;
                    excluded.insert(acc.id);
                    state.reload_scheduler_snapshot().await;
                    continue;
                }
                UpstreamErrorAction::ClientOrPolicyError => {
                    // Client 4xx, prompt usage policy, or response protection -> ZERO account penalty!
                }
            }

            // F-027: sanitize upstream error message before returning to API callers
            let safe_msg = sanitize_upstream_error_message(&err_text, code_u16);
            let app_err = AppError::Api {
                status: code_u16,
                code: "UPSTREAM_ERROR".into(),
                error_type: "upstream_error".into(),
                message: safe_msg,
                phase: ErrorPhase::Upstream,
                category: if code_u16 < 500 {
                    ErrorCategory::InvalidRequest
                } else {
                    ErrorCategory::Upstream5xx
                },
                retry_after: None,
            };
            record_gateway_error(&state, &req_id, &snap, Some(acc.id), acc.proxy_id, Some(&meta.model), inbound_endpoint, &app_err, Some(code_u16 as i32), started, &client_ip, &headers);
            return Err(app_err.into());
        }

        // F-056: upstream accepted request (2xx), release inbound body memory budget before streaming!
        drop(body_permit.take());

        // Upstream returned 2xx! Check whether upstream response is SSE stream vs JSON
        let is_sse_upstream = up_headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.contains("text/event-stream"))
            .unwrap_or(is_oauth && !is_compact);

        if is_sse_upstream && meta.stream {
            // Zero-copy SSE streaming with First-Output Staging, first-output timeout, and in-stream failover!
            let mut stream = upstream_resp.bytes_stream();
            let mut inspector = SseFrameInspector::new();
            let mut stage = FirstOutputStage::default();
            let mut first_token_ms: Option<i32> = None;
            let mut need_overload_failover = false;
            let mut need_ratelimit_failover = false;
            let mut need_strip_retry = false;
            let mut retry_after_hint = None;

            let stage_deadline = Instant::now() + first_output_timeout;
            loop {
                let remaining = stage_deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    warn!(account_id = acc.id, "Upstream SSE first-output timeout during staging");
                    need_overload_failover = true;
                    break;
                }
                match tokio::time::timeout(remaining, stream.next()).await {
                    Ok(Some(Ok(chunk))) => {
                        inspector.feed(&chunk);
                        if inspector.telemetry.invalid_encrypted_content && !inspector.saw_semantic_output {
                            need_strip_retry = true;
                            break;
                        }
                        if inspector.telemetry.in_stream_rate_limit && !inspector.saw_semantic_output {
                            need_ratelimit_failover = true;
                            retry_after_hint = inspector.telemetry.retry_after_seconds;
                            break;
                        }
                        if inspector.telemetry.in_stream_overload && !inspector.saw_semantic_output {
                            need_overload_failover = true;
                            retry_after_hint = inspector.telemetry.retry_after_seconds;
                            break;
                        }
                        stage.push(chunk);
                        if inspector.saw_semantic_output || inspector.telemetry.completed {
                            first_token_ms = Some(started.elapsed().as_millis() as i32);
                            break;
                        }
                    }
                    Ok(Some(Err(e))) => {
                        warn!(account_id = acc.id, "Upstream SSE read error during staging: {e}");
                        need_overload_failover = true;
                        break;
                    }
                    Ok(None) => break,
                    Err(_) => {
                        warn!(account_id = acc.id, "Upstream SSE first-output timeout during staging");
                        need_overload_failover = true;
                        break;
                    }
                }
            }

            if need_strip_retry
                && !stripped_encrypted_once
                && let Ok((stripped, removed)) = strip_invalid_encrypted_content(
                    &serde_json::to_vec(&working_val).unwrap_or_default(),
                )
                && removed > 0
                && let Ok(next_v) = serde_json::from_slice(&stripped)
            {
                working_val = next_v;
                stripped_encrypted_once = true;
                continue;
            }

            if need_ratelimit_failover {
                let ra = retry_after_hint
                    .unwrap_or(settings.cooldowns.rate_limit_429_default_seconds)
                    .min(settings.cooldowns.retry_after_max_seconds);
                let _ = set_account_rate_limited(&state.db, acc.id, Utc::now() + Duration::seconds(ra as i64)).await;
                state.ewma.record_error(acc.id);
                excluded.insert(acc.id);
                state.reload_scheduler_snapshot().await;
                continue;
            }

            if need_overload_failover {
                let _ = state.ewma.record_overload(acc.id);
                let backoff = state.ewma.get(acc.id).overload_backoff_seconds(
                    settings.cooldowns.overload_529_default_seconds,
                    settings.cooldowns.retry_after_max_seconds,
                );
                let cd = retry_after_hint
                    .unwrap_or(backoff)
                    .max(backoff)
                    .min(settings.cooldowns.retry_after_max_seconds);
                let _ = set_account_overload(&state.db, acc.id, Utc::now() + Duration::seconds(cd as i64)).await;
                excluded.insert(acc.id);
                state.reload_scheduler_snapshot().await;
                continue;
            }

            // Record turn-state provenance ONLY after headers are committed (post-staging!)
            if let Some(sid) = sticky_hash.as_deref()
                && up_headers.contains_key("x-codex-turn-state") {
                    state
                        .caches
                        .turn_state_provenance
                        .insert((snap.api_key_id, sid.to_string()), acc.id);
                }

            // Stream staged + remaining chunks to client; keep draining upstream on client disconnect!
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
            let ua_bg = headers
                .get(header::USER_AGENT)
                .and_then(|v| v.to_str().ok())
                .map(ToString::to_string);
            let sticky_bg = sticky_hash.clone();

            tokio::spawn(async move {
                let mut client_alive = true;
                let mut chat_translator = if convert_to_chat_completion {
                    Some(ResponsesToChatSseTranslator::new(meta_bg.model.clone()))
                } else {
                    None
                };

                for c in staged_chunks {
                    if let Some(tr) = chat_translator.as_mut() {
                        for out_frame in tr.feed(&c) {
                            if client_alive && tx.send(Ok(out_frame)).await.is_err() {
                                client_alive = false;
                            }
                        }
                    } else if client_alive && tx.send(Ok(c)).await.is_err() {
                        client_alive = false;
                    }
                }
                // F-057 / CR-B-07: start 180s post-disconnect drain deadline immediately if client already dropped during staged_chunks
                const MAX_DRAIN_BYTES_AFTER_DISCONNECT: usize = 64 * 1024 * 1024;
                let mut disconnect_drain_deadline: Option<Instant> =
                    (!client_alive).then(|| Instant::now() + std::time::Duration::from_secs(180));
                let mut disconnect_drained_bytes: usize = 0;

                loop {
                    let next_chunk = if let Some(dl) = disconnect_drain_deadline {
                        let rem = dl.saturating_duration_since(Instant::now());
                        if rem.is_zero() {
                            warn!(req_id = %req_id_bg, "Stopped draining disconnected SSE stream after 180s timeout");
                            break;
                        }
                        match tokio::time::timeout(rem, stream.next()).await {
                            Ok(opt) => opt,
                            Err(_) => {
                                warn!(req_id = %req_id_bg, "Stopped draining disconnected SSE stream after timeout");
                                break;
                            }
                        }
                    } else {
                        match tokio::time::timeout(std::time::Duration::from_secs(300), stream.next()).await {
                            Ok(opt) => opt,
                            Err(_) => {
                                warn!(req_id = %req_id_bg, "Upstream SSE idle read timeout (300s)");
                                break;
                            }
                        }
                    };

                    let Some(next_chunk) = next_chunk else {
                        break;
                    };
                    match next_chunk {
                        Ok(c) => {
                            if !client_alive {
                                disconnect_drained_bytes = disconnect_drained_bytes.saturating_add(c.len());
                                if disconnect_drained_bytes > MAX_DRAIN_BYTES_AFTER_DISCONNECT {
                                    warn!(req_id = %req_id_bg, "Stopped draining disconnected SSE stream after 64 MiB cap");
                                    break;
                                }
                            }
                            inspector.feed(&c);
                            if let Some(tr) = chat_translator.as_mut() {
                                for out_frame in tr.feed(&c) {
                                    if client_alive && tx.send(Ok(out_frame)).await.is_err() {
                                        client_alive = false;
                                        disconnect_drain_deadline =
                                            Some(Instant::now() + std::time::Duration::from_secs(180));
                                        debug!(req_id = %req_id_bg, "Client disconnected mid-stream; draining upstream for accurate billing");
                                    }
                                }
                            } else if client_alive && tx.send(Ok(c)).await.is_err() {
                                client_alive = false;
                                disconnect_drain_deadline =
                                    Some(Instant::now() + std::time::Duration::from_secs(180));
                                debug!(req_id = %req_id_bg, "Client disconnected mid-stream; draining upstream for accurate billing");
                            }
                        }
                        Err(e) => {
                            warn!(req_id = %req_id_bg, "Upstream SSE chunk error post-commit: {e}");
                            break;
                        }
                    }
                }
                inspector.finish();
                if let Some(tr) = chat_translator.as_mut() {
                    for out_frame in tr.finish() {
                        if client_alive && tx.send(Ok(out_frame)).await.is_err() {
                            client_alive = false;
                        }
                    }
                }

                if inspector.telemetry.in_stream_rate_limit {
                    let settings_now = state_bg.settings.load();
                    let ra = inspector
                        .telemetry
                        .retry_after_seconds
                        .unwrap_or(settings_now.cooldowns.rate_limit_429_default_seconds)
                        .min(settings_now.cooldowns.retry_after_max_seconds);
                    let _ = set_account_rate_limited(&state_bg.db, acc_bg.id, Utc::now() + Duration::seconds(ra as i64)).await;
                    state_bg.ewma.record_error(acc_bg.id);
                    guard.skip_sticky_update();
                    if let Some(sh) = sticky_bg.as_deref() {
                        let _ = clear_sticky_session(&state_bg.redis, snap_bg.group.id, sh, Some(acc_bg.id)).await;
                    }
                    state_bg.reload_scheduler_snapshot().await;
                } else if inspector.telemetry.in_stream_overload {
                    // Post-commit in-stream overload -> exponential cooldown + actively clear sticky binding (#9183)
                    let settings_now = state_bg.settings.load();
                    let _ = state_bg.ewma.record_overload(acc_bg.id);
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
                    let _ = set_account_overload(&state_bg.db, acc_bg.id, Utc::now() + Duration::seconds(cd as i64)).await;
                    guard.skip_sticky_update();
                    if let Some(sh) = sticky_bg.as_deref() {
                        let _ = clear_sticky_session(&state_bg.redis, snap_bg.group.id, sh, Some(acc_bg.id)).await;
                    }
                    state_bg.reload_scheduler_snapshot().await;
                } else if inspector.telemetry.failed {
                    // Failed stream (`response.failed` / `error`) must NOT count as success or retain sticky pin (#6594)
                    state_bg.ewma.record_error(acc_bg.id);
                    guard.skip_sticky_update();
                    if let Some(sh) = sticky_bg.as_deref() {
                        let _ = clear_sticky_session(&state_bg.redis, snap_bg.group.id, sh, Some(acc_bg.id)).await;
                    }
                } else {
                    state_bg
                        .ewma
                        .record_success(acc_bg.id, first_token_ms.unwrap_or(100) as f64);
                }

                if let Some(rid) = &inspector.telemetry.response_id {
                    let ttl = state_bg.settings.load().scheduler.response_id_ttl_seconds;
                    state_bg
                        .caches
                        .response_owner_l1
                        .insert((snap_bg.group.id, rid.clone()), (acc_bg.id, snap_bg.user_id, snap_bg.api_key_id));
                    let _ = set_response_owner(&state_bg.redis, snap_bg.group.id, rid, acc_bg.id, snap_bg.user_id, snap_bg.api_key_id, ttl).await;
                }

                settle_and_record_usage(
                    &state_bg,
                    guard,
                    &snap_bg,
                    &acc_bg,
                    &req_id_bg,
                    sticky_bg,
                    &meta_bg.model,
                    &upstream_model_bg,
                    &inbound_ep_bg,
                    &up_url_bg,
                    true,
                    None,
                    meta_bg.service_tier.as_deref(),
                    meta_bg.reasoning_effort.as_deref(),
                    &inspector.telemetry.usage,
                    started.elapsed().as_millis() as i32,
                    first_token_ms,
                    ua_bg,
                    Some(client_ip_bg),
                )
                .await;
            });

            let body_stream = tokio_stream::wrappers::ReceiverStream::new(rx);
            let mut resp = Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "text/event-stream; charset=utf-8")
                .header(header::CACHE_CONTROL, "no-cache")
                .header("X-Accel-Buffering", "no");

            if let Some(ts) = up_headers.get("x-codex-turn-state") {
                resp = resp.header("x-codex-turn-state", ts);
            }
            return Ok(resp
                .body(Body::from_stream(body_stream))
                .map_err(|e| AppError::Internal(anyhow::anyhow!(e)))?);
        }

        // Non-streaming response (or OAuth SSE aggregated into non-streaming JSON!)
        let resp_bytes = upstream_resp
            .bytes()
            .await
            .map_err(|e| AppError::Internal(anyhow::anyhow!("Read upstream body failed: {e}")))?;

        let (final_json, usage, resp_id_opt) = if is_sse_upstream {
            let mut insp = SseFrameInspector::new();
            insp.feed(&resp_bytes);
            insp.finish();
            if insp.telemetry.invalid_encrypted_content
                && !stripped_encrypted_once
                && let Ok((stripped, removed)) = strip_invalid_encrypted_content(
                    &serde_json::to_vec(&working_val).unwrap_or_default(),
                )
                && removed > 0
                && let Ok(next_v) = serde_json::from_slice(&stripped)
            {
                working_val = next_v;
                stripped_encrypted_once = true;
                continue;
            }
            if insp.telemetry.in_stream_rate_limit {
                let ra = insp
                    .telemetry
                    .retry_after_seconds
                    .unwrap_or(settings.cooldowns.rate_limit_429_default_seconds)
                    .min(settings.cooldowns.retry_after_max_seconds);
                let _ = set_account_rate_limited(&state.db, acc.id, Utc::now() + Duration::seconds(ra as i64)).await;
                state.ewma.record_error(acc.id);
                excluded.insert(acc.id);
                state.reload_scheduler_snapshot().await;
                continue;
            }
            if insp.telemetry.in_stream_overload {
                let _ = state.ewma.record_overload(acc.id);
                let backoff = state.ewma.get(acc.id).overload_backoff_seconds(
                    settings.cooldowns.overload_529_default_seconds,
                    settings.cooldowns.retry_after_max_seconds,
                );
                let cd = insp
                    .telemetry
                    .retry_after_seconds
                    .unwrap_or(backoff)
                    .max(backoff)
                    .min(settings.cooldowns.retry_after_max_seconds);
                let _ = set_account_overload(&state.db, acc.id, Utc::now() + Duration::seconds(cd as i64)).await;
                excluded.insert(acc.id);
                state.reload_scheduler_snapshot().await;
                continue;
            }
            // F-013: never mask a failed aggregated OAuth SSE response as HTTP 200 OK with empty output!
            if insp.telemetry.failed {
                state.ewma.record_error(acc.id);
                guard.skip_sticky_update();
                if let Some(sh) = sticky_hash.as_deref() {
                    let _ = clear_sticky_session(&state.redis, snap.group.id, sh, Some(acc.id)).await;
                }
                let raw_msg = insp
                    .telemetry
                    .error_message
                    .unwrap_or_else(|| "Upstream response failed".to_string());
                let app_err = AppError::Api {
                    status: 502,
                    code: "UPSTREAM_STREAM_FAILED".into(),
                    error_type: "upstream_error".into(),
                    message: sanitize_upstream_error_message(&raw_msg, 502),
                    phase: ErrorPhase::Upstream,
                    category: ErrorCategory::Upstream5xx,
                    retry_after: None,
                };
                record_gateway_error(
                    &state,
                    &req_id,
                    &snap,
                    Some(acc.id),
                    acc.proxy_id,
                    Some(&meta.model),
                    inbound_endpoint,
                    &app_err,
                    Some(502),
                    started,
                    &client_ip,
                    &headers,
                );
                // Settle any partial usage reported on the failed stream before returning error
                let dur_ms = started.elapsed().as_millis() as i32;
                let ua = headers
                    .get(header::USER_AGENT)
                    .and_then(|v| v.to_str().ok())
                    .map(ToString::to_string);
                settle_and_record_usage(
                    &state,
                    guard,
                    &snap,
                    acc,
                    &req_id,
                    None,
                    &meta.model,
                    &upstream_model,
                    inbound_endpoint,
                    &upstream_url,
                    false,
                    None,
                    meta.service_tier.as_deref(),
                    meta.reasoning_effort.as_deref(),
                    &insp.telemetry.usage,
                    dur_ms,
                    None,
                    ua,
                    Some(client_ip),
                )
                .await;
                return Err(app_err.into());
            }
            let payload = insp
                .telemetry
                .completed_payload
                .unwrap_or_else(|| json!({ "status": "completed", "output": [] }));
            (payload, insp.telemetry.usage, insp.telemetry.response_id)
        } else {
            let v: Value = serde_json::from_slice(&resp_bytes).unwrap_or_else(|_| json!({}));
            let mut u = TokenUsage::default();
            extract_usage_from_value(v.get("usage"), &mut u);
            let rid = v.get("id").and_then(|x| x.as_str()).map(ToString::to_string);
            (v, u, rid)
        };

        let dur_ms = started.elapsed().as_millis() as i32;
        state.ewma.record_success(acc.id, dur_ms as f64);

        if let Some(rid) = &resp_id_opt {
            let ttl = settings.scheduler.response_id_ttl_seconds;
            state
                .caches
                .response_owner_l1
                .insert((snap.group.id, rid.clone()), (acc.id, snap.user_id, snap.api_key_id));
            let _ = set_response_owner(&state.redis, snap.group.id, rid, acc.id, snap.user_id, snap.api_key_id, ttl).await;
        }

        let ua = headers
            .get(header::USER_AGENT)
            .and_then(|v| v.to_str().ok())
            .map(ToString::to_string);

        settle_and_record_usage(
            &state,
            guard,
            &snap,
            acc,
            &req_id,
            sticky_hash,
            &meta.model,
            &upstream_model,
            inbound_endpoint,
            &upstream_url,
            false,
            None,
            meta.service_tier.as_deref(),
            meta.reasoning_effort.as_deref(),
            &usage,
            dur_ms,
            Some(dur_ms),
            ua,
            Some(client_ip),
        )
        .await;

        let out_val = if convert_to_chat_completion {
            responses_json_to_chat_completion(&final_json, &meta.model)
        } else {
            final_json
        };
        return Ok(Json(out_val).into_response());
    }

    let err = AppError::service_unavailable(
        ErrorPhase::Upstream,
        "UPSTREAM_FAILOVER_EXHAUSTED",
        "All candidate OpenAI accounts failed to complete the request",
        Some(5),
    );
    record_gateway_error(&state, &req_id, &snap, None, None, Some(&meta.model), inbound_endpoint, &err, None, started, &client_ip, &headers);
    Err(err.into())
}

#[allow(clippy::too_many_arguments, clippy::type_complexity)]
fn prepare_upstream_responses_request(
    state: &AppState,
    acc: &AccountSnapshot,
    val: &Value,
    raw_body: &Bytes,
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
            .ok_or_else(|| AppError::unauthorized("MISSING_OAUTH_TOKEN", "OAuth access token missing"))?
            .to_string();
        let url = if is_compact {
            CHATGPT_CODEX_COMPACT_URL.to_string()
        } else {
            CHATGPT_CODEX_RESPONSES_URL.to_string()
        };
        let responses_lite = inbound_headers.contains_key("x-openai-internal-codex-responses-lite")
            || inbound_headers.contains_key("x-responses-lite");
        // Resolve converged Codex fingerprint IDs ONCE so headers & body share identical turn_id / installation_id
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
        let mut hdrs = vec![
            ("OpenAI-Beta".into(), "responses=experimental".into()),
            ("originator".into(), codex_cfg.canonical_originator.clone()),
            (
                "User-Agent".into(),
                format!(
                    "{}/{} (Ubuntu 22.04; x86_64) xterm-256color",
                    codex_cfg.canonical_originator, codex_cfg.canonical_client_version
                ),
            ),
        ];
        if let Some(cid) = acc.credentials.get("chatgpt_account_id").and_then(|v| v.as_str())
            && !cid.is_empty()
        {
            hdrs.push(("chatgpt-account-id".into(), cid.to_string()));
        }
        // Safe allowlisted Codex headers + x-codex-turn-state provenance check (strip if switched accounts!)
        for name in [
            "conversation_id",
            "session_id",
            "session-id",
            "thread-id",
            "x-client-request-id",
            "x-codex-beta-features",
            "x-codex-installation-id",
            "x-codex-turn-metadata",
            "x-codex-window-id",
            "x-responses-lite",
            "x-openai-internal-codex-responses-lite",
        ] {
            if let Some(v) = inbound_headers.get(name).and_then(|h| h.to_str().ok()) {
                hdrs.push((name.to_string(), v.to_string()));
            }
        }
        if let Some(fp) = fp_ids.as_ref() {
            apply_fingerprint_headers(&mut hdrs, fp);
        }
        if let Some(ts) = inbound_headers
            .get("x-codex-turn-state")
            .and_then(|h| h.to_str().ok())
        {
            let same_account = sticky_hash
                .and_then(|sh| {
                    state
                        .caches
                        .turn_state_provenance
                        .get(&(api_key_id, sh.to_string()))
                })
                .map(|minted_aid| minted_aid == acc.id)
                .unwrap_or(true);
            if same_account {
                hdrs.push(("x-codex-turn-state".into(), ts.to_string()));
            }
        }
        Ok((url, body, true, token, hdrs))
    } else {
        // API Key upstream: ZERO Value re-serialization when model & tier unchanged!
        let api_key = acc
            .credentials
            .get("api_key")
            .and_then(|v| v.as_str())
            .ok_or_else(|| AppError::unauthorized("MISSING_UPSTREAM_KEY", "Upstream API key missing"))?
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
        let needs_rewrite = val.get("model").and_then(|v| v.as_str()) != Some(upstream_model)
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

pub async fn responses_ws(
    State(state): State<AppState>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> ApiResult<Response> {
    let settings = state.settings.load();
    let client_kind = check_inbound_client_gate(&headers, &settings.codex_client)?;
    let (snap, client_ip) = authenticate_gateway_key(&state, &headers, true).await?;

    // Fast-fail handshake with 426 Upgrade Required if this group has zero schedulable accounts,
    // allowing Codex CLI to fall back immediately to HTTP SSE without 5x reconnect loops (#8647).
    {
        let pool_snap = state.snapshots.load();
        let now = Utc::now();
        let has_ready_account = pool_snap
            .by_group
            .get(&snap.group.id)
            .is_some_and(|accs| {
                accs.iter().any(|a| {
                    if snap.group.require_oauth_only && !a.auth_type.is_codex_oauth_like() {
                        return false;
                    }
                    if check_codex_client_gate(client_kind, a, &settings.codex_client).is_err() {
                        return false;
                    }
                    apicloud_scheduler::quota_pause::evaluate_account_runtime(
                        a,
                        &settings.quota_auto_pause,
                        now,
                    )
                    .schedulable_now
                })
            });
        if !has_ready_account {
            debug!(
                user_id = snap.user_id,
                api_key_id = snap.api_key_id,
                group_id = snap.group.id,
                client_kind = ?client_kind,
                "WS handshake rejected with 426 Upgrade Required (no ready account in group)"
            );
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

    let leased = acquire_ws_ingress_lease(
        &state.redis,
        snap.api_key_id,
        &conn_id,
        snap.user_concurrency_limit.max(1) as usize,
        now_sec,
        60,
    )
    .await?;
    if !leased {
        return Err(AppError::rate_limited(
            "WS_INGRESS_LIMIT",
            "Too many concurrent WebSocket connections for this API key",
            Some(5),
        )
        .into());
    }

    let compat_key = compute_handshake_compat_key(snap.api_key_id, &headers);
    let sticky_hash = derive_session_hash(&headers, None);
    debug!(
        conn_id = %conn_id,
        user_id = snap.user_id,
        api_key_id = snap.api_key_id,
        group_id = snap.group.id,
        client_kind = ?client_kind,
        has_sticky = sticky_hash.is_some(),
        client_ip = %client_ip,
        "Upgrading client WebSocket connection"
    );
    let state_clone = state.clone();
    Ok(ws.on_upgrade(move |socket| async move {
        run_ws_session(
            state_clone,
            socket,
            snap,
            conn_id,
            compat_key,
            sticky_hash,
            client_ip,
            headers,
            client_kind,
        )
        .await;
    }))
}

#[allow(clippy::too_many_arguments)]
async fn run_ws_session(
    state: AppState,
    mut client_ws: AxumWebSocket,
    mut snap: Arc<ApiKeyAuthSnapshot>,
    conn_id: String,
    compat_key: String,
    sticky_hash: Option<String>,
    client_ip: String,
    inbound_headers: HeaderMap,
    client_kind: InboundClientKind,
) {
    let mut lease_ticker = tokio::time::interval(std::time::Duration::from_secs(20));
    lease_ticker.tick().await;

    loop {
        tokio::select! {
            _ = lease_ticker.tick() => {
                let _ = refresh_ws_ingress_lease(&state.redis, snap.api_key_id, &conn_id, Utc::now().timestamp(), 60).await;
            }
            maybe_msg = client_ws.recv() => {
                let Some(Ok(msg)) = maybe_msg else {
                    break;
                };
                match msg {
                    AxumWsMsg::Text(text) => {
                        let turn_started = Instant::now();
                        let turn_req_id = format!("wst_{}", Uuid::now_v7().simple());
                        let val: Value = match serde_json::from_str(&text) {
                            Ok(v) => v,
                            Err(_) => {
                                let _ = client_ws.send(AxumWsMsg::Text(json!({"type":"error","error":{"code":"INVALID_JSON","message":"Invalid JSON frame"}}).to_string().into())).await;
                                continue;
                            }
                        };
                        let ev_type = val.get("type").and_then(|v| v.as_str()).unwrap_or("");
                        if ev_type != "response.create" {
                            continue;
                        }

                        // Per-turn re-authentication (zero-DB L1 cache hit when unchanged;
                        // immediately enforces key revocation, user ban, team switch, or pool revocation).
                        match authenticate_gateway_key(&state, &inbound_headers, true).await {
                            Ok((fresh_snap, _)) => {
                                snap = fresh_snap;
                            }
                            Err(e) => {
                                let _ = client_ws
                                    .send(AxumWsMsg::Text(
                                        json!({
                                            "type": "error",
                                            "error": {
                                                "code": "AUTH_REVOKED",
                                                "message": e.user_safe_message()
                                            }
                                        })
                                        .to_string()
                                        .into(),
                                    ))
                                    .await;
                                let _ = client_ws.send(AxumWsMsg::Close(None)).await;
                                break;
                            }
                        }

                        let model = val.get("model")
                            .or_else(|| val.pointer("/response/model"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();

                        // Per-turn model allowlist check (respects `enabled` flag; empty model cannot bypass!)
                        if snap.group.model_allowlist.enabled
                            && (model.is_empty() || !snap.group.model_allowlist.allows(&model))
                        {
                            let _ = client_ws.send(AxumWsMsg::Text(json!({"type":"error","error":{"code":"MODEL_NOT_ALLOWED","message":"Model is not allowed in this group"}}).to_string().into())).await;
                            continue;
                        }

                        // Per-turn quota & concurrency admission!
                        let prev_rid = val.get("previous_response_id").and_then(|v| v.as_str()).map(ToString::to_string);
                        let (mut guard, sticky_aid, resp_aid) = match admit_with_rehydration(
                            &state,
                            &snap,
                            &turn_req_id,
                            10_000,
                            sticky_hash.clone(),
                            prev_rid,
                        ).await {
                            Ok(x) => x,
                            Err(e) => {
                                let _ = client_ws.send(AxumWsMsg::Text(json!({"type":"error","error":{"code":"ADMISSION_REJECTED","message": e.user_safe_message()}}).to_string().into())).await;
                                continue;
                            }
                        };

                        let settings = state.settings.load();
                        let mut ws_excluded: HashSet<i64> = HashSet::new();
                        let mut ws_refreshed: HashSet<i64> = HashSet::new();
                        let mut turn_completed_or_sent = false;
                        let mut last_ws_err: Option<String> = None;

                        let is_codex_client = matches!(client_kind, InboundClientKind::CodexOfficial);

                        for _ws_attempt in 0..3 {
                            guard.release_current_account().await;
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
                            let scheduled = match state
                                .scheduler
                                .select_and_acquire(&sched_req, &settings.scheduler, &settings.quota_auto_pause)
                                .await
                            {
                                Ok(s) => s,
                                Err(e) => {
                                    last_ws_err = Some(e.user_safe_message());
                                    break;
                                }
                            };
                            let acc = scheduled.account.clone();
                            guard.set_account(acc.id);
                            if let Err(err) = check_codex_client_gate(client_kind, &acc, &settings.codex_client) {
                                ws_excluded.insert(acc.id);
                                last_ws_err = Some(err.user_safe_message());
                                continue;
                            }

                            let is_oauth = acc.auth_type.is_codex_oauth_like();
                            let (ws_url, bearer) = if is_oauth {
                                (
                                    CHATGPT_CODEX_WS_URL.to_string(),
                                    acc.credentials
                                        .get("access_token")
                                        .and_then(|v| v.as_str())
                                        .unwrap_or("")
                                        .to_string(),
                                )
                            } else {
                                let base = acc
                                    .base_url()
                                    .replace("https://", "wss://")
                                    .replace("http://", "ws://");
                                let endpoint = if base.ends_with("/v1") {
                                    format!("{base}/responses")
                                } else {
                                    format!("{base}/v1/responses")
                                };
                                (
                                    endpoint,
                                    acc.credentials
                                        .get("api_key")
                                        .and_then(|v| v.as_str())
                                        .unwrap_or("")
                                        .to_string(),
                                )
                            };

                            let fp_ids = if is_oauth {
                                resolve_codex_fingerprint_ids(
                                    &acc,
                                    &inbound_headers,
                                    &settings.codex_client.default_fingerprint_mode,
                                )
                            } else {
                                None
                            };

                            let mut extra_hdrs = vec![
                                ("OpenAI-Beta".into(), "responses=experimental".into()),
                                ("originator".into(), settings.codex_client.canonical_originator.clone()),
                            ];
                            if let Some(cid) = acc.credentials.get("chatgpt_account_id").and_then(|v| v.as_str())
                                && !cid.is_empty()
                            {
                                extra_hdrs.push(("chatgpt-account-id".into(), cid.to_string()));
                            }
                            for hname in [
                                "session-id",
                                "session_id",
                                "thread-id",
                                "x-codex-beta-features",
                                "x-codex-installation-id",
                                "x-codex-turn-metadata",
                                "x-codex-window-id",
                                "x-openai-internal-codex-responses-lite",
                            ] {
                                if let Some(hv) = inbound_headers.get(hname).and_then(|v| v.to_str().ok()) {
                                    extra_hdrs.push((hname.to_string(), hv.to_string()));
                                }
                            }
                            if let Some(fp) = fp_ids.as_ref() {
                                apply_fingerprint_headers(&mut extra_hdrs, fp);
                            }

                            let ws_key = WsPoolKey {
                                account_id: acc.id,
                                proxy_id: acc.proxy_id,
                                handshake_compat_key: compat_key.clone(),
                            };

                            let mut up_conn = match state
                                .ws_pool
                                .checkout_or_dial(
                                    &state.http_pool,
                                    ws_key,
                                    is_oauth,
                                    scheduled.proxy.as_deref(),
                                    &ws_url,
                                    &bearer,
                                    &extra_hdrs,
                                )
                                .await
                            {
                                Ok(c) => c,
                                Err(e) => {
                                    let es = e.to_string();
                                    if is_oauth
                                        && (es.contains("401") || es.contains("Unauthorized"))
                                        && ws_refreshed.insert(acc.id)
                                        && let Ok(Some(_)) = state.refresh_and_persist_oauth_token(acc.id).await
                                    {
                                        continue;
                                    }
                                    let _ = state.ewma.record_overload(acc.id);
                                    let cd = state.ewma.get(acc.id).overload_backoff_seconds(
                                        settings.cooldowns.reachability_cooldown_seconds,
                                        settings.cooldowns.retry_after_max_seconds,
                                    );
                                    let _ = set_account_overload(&state.db, acc.id, Utc::now() + Duration::seconds(cd as i64)).await;
                                    ws_excluded.insert(acc.id);
                                    state.reload_scheduler_snapshot().await;
                                    last_ws_err = Some(e.user_safe_message());
                                    continue;
                                }
                            };

                            // F-011: apply account model mapping to outbound WS turn payload + fingerprint body
                            let upstream_ws_model = acc.map_model(&model);
                            let mut outbound_val = val.clone();
                            if !upstream_ws_model.is_empty()
                                && upstream_ws_model != model
                                && let Some(obj) = outbound_val.as_object_mut()
                            {
                                if obj.contains_key("model") {
                                    obj.insert(
                                        "model".into(),
                                        Value::String(upstream_ws_model.clone()),
                                    );
                                }
                                if let Some(resp_obj) =
                                    obj.get_mut("response").and_then(|v| v.as_object_mut())
                                    && resp_obj.contains_key("model")
                                {
                                    resp_obj.insert(
                                        "model".into(),
                                        Value::String(upstream_ws_model.clone()),
                                    );
                                }
                            }
                            if is_oauth {
                                let ws_lite = inbound_headers.contains_key("x-openai-internal-codex-responses-lite")
                                    || inbound_headers.contains_key("x-responses-lite");
                                if ws_lite
                                    && let Some(obj) = outbound_val.as_object_mut()
                                {
                                    obj.insert("parallel_tool_calls".into(), Value::Bool(false));
                                }
                                if let Some(fp) = fp_ids.as_ref() {
                                    apply_fingerprint_body(&mut outbound_val, fp);
                                }
                            }
                            let outbound_text = serde_json::to_string(&outbound_val)
                                .unwrap_or_else(|_| text.to_string());

                            if up_conn.ws.send(WreqWsMsg::text(outbound_text)).await.is_err() {
                                ws_excluded.insert(acc.id);
                                continue;
                            }

                            let mut turn_usage = TokenUsage::default();
                            let mut turn_resp_id: Option<String> = None;
                            let mut turn_healthy = true;
                            let mut turn_failed = false;
                            let mut first_ms: Option<i32> = None;
                            let mut staged_frames: Vec<String> = Vec::new();
                            let mut emitted_semantic = false;
                            let mut ws_need_overload_failover = false;
                            let mut ws_need_ratelimit_failover = false;
                            let mut ws_retry_after: Option<u64> = None;
                            let mut ws_streamed_bytes = 0usize;
                            let mut turn_completed = false;

                            // F-012: enforce first-output timeout before first semantic frame & 120s idle read timeout thereafter
                            let ws_first_timeout = std::time::Duration::from_secs(
                                settings
                                    .codex_client
                                    .first_output_timeout_seconds
                                    .max(10),
                            );
                            let ws_first_deadline = Instant::now() + ws_first_timeout;
                            let ws_idle_timeout = std::time::Duration::from_secs(120);

                            loop {
                                let read_budget = if !emitted_semantic {
                                    ws_first_deadline.saturating_duration_since(Instant::now())
                                } else {
                                    ws_idle_timeout
                                };
                                if read_budget.is_zero() {
                                    warn!(account_id = acc.id, "Upstream WS first-output timeout");
                                    turn_healthy = false;
                                    ws_need_overload_failover = true;
                                    break;
                                }
                                tokio::select! {
                                    _ = tokio::time::sleep(read_budget) => {
                                        warn!(account_id = acc.id, emitted_semantic, "Upstream WS read timeout");
                                        turn_healthy = false;
                                        if !emitted_semantic {
                                            ws_need_overload_failover = true;
                                        } else {
                                            turn_failed = true;
                                        }
                                        break;
                                    }
                                    // Forward mid-turn client control frames (`response.cancel` / `response.interrupt` #8180)
                                    client_ctrl = client_ws.recv() => {
                                        match client_ctrl {
                                            Some(Ok(AxumWsMsg::Text(ctrl_txt))) => {
                                                let ctrl_str = ctrl_txt.to_string();
                                                if let Ok(cv) = serde_json::from_str::<Value>(&ctrl_str)
                                                    && matches!(
                                                        cv.get("type").and_then(|v| v.as_str()),
                                                        Some("response.cancel" | "response.interrupt")
                                                    )
                                                {
                                                    let _ = up_conn.ws.send(WreqWsMsg::text(ctrl_str)).await;
                                                }
                                            }
                                            Some(Ok(AxumWsMsg::Ping(p))) => {
                                                let _ = client_ws.send(AxumWsMsg::Pong(p)).await;
                                            }
                                            Some(Ok(AxumWsMsg::Close(_))) | None => {
                                                turn_healthy = false;
                                                break;
                                            }
                                            _ => {}
                                        }
                                    }
                                    up_opt = up_conn.ws.next() => {
                                        let Some(up_frame) = up_opt else {
                                            break;
                                        };
                                        match up_frame {
                                            Ok(WreqWsMsg::Text(t)) => {
                                                let t_str = t.to_string();
                                                let mut is_overload_err = false;
                                                let mut is_ratelimit_err = false;
                                                let mut is_terminal = false;
                                                let mut is_semantic_frame = false;

                                                if let Ok(ev) = serde_json::from_str::<Value>(&t_str) {
                                                    let ev_t = ev.get("type").and_then(|x| x.as_str()).unwrap_or("");
                                                    match ev_t {
                                                        "response.created" => {
                                                            turn_resp_id = ev
                                                                .pointer("/response/id")
                                                                .and_then(|x| x.as_str())
                                                                .map(ToString::to_string);
                                                        }
                                                        "response.completed" | "response.done" | "response.incomplete" | "response.cancelled" | "response.canceled" => {
                                                            is_semantic_frame = true;
                                                            is_terminal = true;
                                                            if matches!(ev_t, "response.completed" | "response.done") {
                                                                turn_completed = true;
                                                            }
                                                            if turn_resp_id.is_none() {
                                                                turn_resp_id = ev
                                                                    .pointer("/response/id")
                                                                    .and_then(|x| x.as_str())
                                                                    .map(ToString::to_string);
                                                            }
                                                            extract_usage_from_value(
                                                                ev.pointer("/response/usage"),
                                                                &mut turn_usage,
                                                            );
                                                        }
                                                        "response.failed" | "error" => {
                                                            is_terminal = true;
                                                            turn_failed = true;
                                                            if let Some(u) = ev.pointer("/response/usage").or_else(|| ev.get("usage")) {
                                                                extract_usage_from_value(Some(u), &mut turn_usage);
                                                            }
                                                            let err_obj = ev
                                                                .pointer("/response/error")
                                                                .or_else(|| ev.get("error"))
                                                                .unwrap_or(&ev);
                                                            let code = err_obj.get("code").and_then(|x| x.as_str()).unwrap_or("");
                                                            let msg = err_obj
                                                                .get("message")
                                                                .and_then(|x| x.as_str())
                                                                .unwrap_or("")
                                                                .to_ascii_lowercase();
                                                            ws_retry_after = extract_retry_after_from_json(&ev);
                                                            if code == "usage_limit_reached"
                                                                || code == "insufficient_quota"
                                                                || code == "rate_limit_exceeded"
                                                                || msg.contains("usage_limit_reached")
                                                            {
                                                                is_ratelimit_err = true;
                                                            } else if code == "server_is_overloaded"
                                                                || code == "model_at_capacity"
                                                                || code == "slow_down"
                                                                || msg.contains("overloaded")
                                                                || msg.contains("at capacity")
                                                            {
                                                                is_overload_err = true;
                                                            }
                                                        }
                                                        t if t.contains(".delta") => {
                                                            is_semantic_frame = true;
                                                            let delta_len = ev
                                                                .get("delta")
                                                                .and_then(|d| d.as_str())
                                                                .map(|s| s.len())
                                                                .unwrap_or_else(|| t_str.len().saturating_sub(80))
                                                                .min(4096);
                                                            ws_streamed_bytes = ws_streamed_bytes.saturating_add(delta_len);
                                                        }
                                                        t if t.contains("content_part.added") => {
                                                            is_semantic_frame = true;
                                                        }
                                                        _ => {}
                                                    }
                                                }

                                                if !emitted_semantic && (is_overload_err || is_ratelimit_err) {
                                                    turn_healthy = false;
                                                    ws_need_overload_failover = is_overload_err;
                                                    ws_need_ratelimit_failover = is_ratelimit_err;
                                                    break;
                                                }

                                                if !emitted_semantic {
                                                    staged_frames.push(t_str);
                                                    if is_semantic_frame || is_terminal {
                                                        emitted_semantic = true;
                                                        first_ms = Some(turn_started.elapsed().as_millis() as i32);
                                                        for sf in staged_frames.drain(..) {
                                                            let _ = client_ws.send(AxumWsMsg::Text(sf.into())).await;
                                                        }
                                                    }
                                                } else {
                                                    let _ = client_ws.send(AxumWsMsg::Text(t_str.into())).await;
                                                }

                                                if is_terminal {
                                                    if is_overload_err || is_ratelimit_err {
                                                        turn_healthy = false;
                                                        ws_need_overload_failover = is_overload_err;
                                                        ws_need_ratelimit_failover = is_ratelimit_err;
                                                    }
                                                    break;
                                                }
                                            }
                                            Ok(WreqWsMsg::Ping(p)) => {
                                                let _ = up_conn.ws.send(WreqWsMsg::Pong(p)).await;
                                            }
                                            Ok(WreqWsMsg::Pong(_)) => {}
                                            _ => {
                                                turn_healthy = false;
                                                break;
                                            }
                                        }
                                    }
                                }
                            }

                            if !turn_completed && turn_usage.output_tokens == 0 && ws_streamed_bytes > 0 {
                                turn_usage.output_tokens = ((ws_streamed_bytes as f64) / 4.0).ceil() as i64;
                            }

                            // Pre-output failover: discard staged frames, cool down account, try next!
                            if !emitted_semantic && (ws_need_overload_failover || ws_need_ratelimit_failover) {
                                if ws_need_ratelimit_failover {
                                    let ra = ws_retry_after
                                        .unwrap_or(settings.cooldowns.rate_limit_429_default_seconds)
                                        .min(settings.cooldowns.retry_after_max_seconds);
                                    let _ = set_account_rate_limited(&state.db, acc.id, Utc::now() + Duration::seconds(ra as i64)).await;
                                    state.ewma.record_error(acc.id);
                                } else {
                                    let _ = state.ewma.record_overload(acc.id);
                                    let backoff = state.ewma.get(acc.id).overload_backoff_seconds(
                                        settings.cooldowns.overload_529_default_seconds,
                                        settings.cooldowns.retry_after_max_seconds,
                                    );
                                    let cd = ws_retry_after
                                        .unwrap_or(backoff)
                                        .max(backoff)
                                        .min(settings.cooldowns.retry_after_max_seconds);
                                    let _ = set_account_overload(&state.db, acc.id, Utc::now() + Duration::seconds(cd as i64)).await;
                                }
                                ws_excluded.insert(acc.id);
                                state.reload_scheduler_snapshot().await;
                                continue;
                            }

                            // Flush any remaining pre-semantic frames if stream ended cleanly
                            for sf in staged_frames.drain(..) {
                                let _ = client_ws.send(AxumWsMsg::Text(sf.into())).await;
                            }

                            if turn_healthy {
                                state.ws_pool.checkin(up_conn).await;
                            }

                            if ws_need_overload_failover {
                                let _ = state.ewma.record_overload(acc.id);
                                let backoff = state.ewma.get(acc.id).overload_backoff_seconds(
                                    settings.cooldowns.overload_529_default_seconds,
                                    settings.cooldowns.retry_after_max_seconds,
                                );
                                // F-045: honor max(backoff, ws_retry_after) on post-commit WS overload
                                let cd = ws_retry_after
                                    .unwrap_or(backoff)
                                    .max(backoff)
                                    .min(settings.cooldowns.retry_after_max_seconds);
                                let _ = set_account_overload(&state.db, acc.id, Utc::now() + Duration::seconds(cd as i64)).await;
                                guard.skip_sticky_update();
                                if let Some(sh) = sticky_hash.as_deref() {
                                    let _ = clear_sticky_session(&state.redis, snap.group.id, sh, Some(acc.id)).await;
                                }
                                state.reload_scheduler_snapshot().await;
                            } else if ws_need_ratelimit_failover {
                                let ra = ws_retry_after
                                    .unwrap_or(settings.cooldowns.rate_limit_429_default_seconds)
                                    .min(settings.cooldowns.retry_after_max_seconds);
                                let _ = set_account_rate_limited(&state.db, acc.id, Utc::now() + Duration::seconds(ra as i64)).await;
                                state.ewma.record_error(acc.id);
                                guard.skip_sticky_update();
                                if let Some(sh) = sticky_hash.as_deref() {
                                    let _ = clear_sticky_session(&state.redis, snap.group.id, sh, Some(acc.id)).await;
                                }
                                state.reload_scheduler_snapshot().await;
                            } else if turn_failed {
                                state.ewma.record_error(acc.id);
                                guard.skip_sticky_update();
                                if let Some(sh) = sticky_hash.as_deref() {
                                    let _ = clear_sticky_session(&state.redis, snap.group.id, sh, Some(acc.id)).await;
                                }
                            } else {
                                state.ewma.record_success(acc.id, first_ms.unwrap_or(100) as f64);
                            }

                            if let Some(rid) = &turn_resp_id {
                                let ttl = settings.scheduler.response_id_ttl_seconds;
                                // F-045: keep response_owner_l1 synchronized with Redis on WS turns too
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
                                sticky_hash.clone(),
                                &model,
                                &acc.map_model(&model),
                                "/v1/responses",
                                &ws_url,
                                true,
                                Some("ctx_pool"),
                                None,
                                None,
                                &turn_usage,
                                turn_started.elapsed().as_millis() as i32,
                                first_ms,
                                ua,
                                Some(client_ip.clone()),
                            )
                            .await;
                            turn_completed_or_sent = true;
                            break;
                        }

                        if !turn_completed_or_sent {
                            let _ = client_ws
                                .send(AxumWsMsg::Text(
                                    json!({
                                        "type": "error",
                                        "error": {
                                            "code": "UPSTREAM_WS_ERROR",
                                            "message": last_ws_err.unwrap_or_else(|| "All candidate OpenAI accounts failed for WebSocket turn".into())
                                        }
                                    })
                                    .to_string()
                                    .into(),
                                ))
                                .await;
                        }
                    }
                    AxumWsMsg::Ping(p) => {
                        let _ = client_ws.send(AxumWsMsg::Pong(p)).await;
                    }
                    AxumWsMsg::Close(_) => break,
                    _ => {}
                }
            }
        }
    }

    let _ = release_ws_ingress_lease(&state.redis, snap.api_key_id, &conn_id).await;
}

// =============================================================================
// 3. POST /v1/chat/completions (OAuth -> Responses Auto-Bridge + API Key Passthrough)
// =============================================================================

pub async fn chat_completions(
    State(state): State<AppState>,
    headers: HeaderMap,
    raw_body: Bytes,
) -> ApiResult<Response> {
    let val: Value = serde_json::from_slice(&raw_body)
        .map_err(|e| AppError::bad_request("INVALID_JSON", e.to_string()))?;
    let converted = chat_completions_to_responses(&val)?;
    let bytes = Bytes::from(
        serde_json::to_vec(&converted)
            .map_err(|e| AppError::Internal(anyhow::anyhow!(e)))?,
    );
    handle_responses_inner(state, headers, bytes, "/v1/chat/completions", false, true).await
}

// =============================================================================
// 4. GET /v1/models & GET /v1/models/{model} (Group-Isolated Singleflight + Health Gate)
// =============================================================================

#[derive(Debug, Deserialize, Default)]
pub struct ModelsQuery {
    pub client_version: Option<String>,
    pub format: Option<String>,
}

fn sanitize_codex_client_version(raw: Option<&str>) -> String {
    let s = raw.unwrap_or("0.177.3").trim();
    if !s.is_empty()
        && s.len() <= 32
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
    {
        s.to_string()
    } else {
        "0.177.3".to_string()
    }
}

fn filter_codex_manifest_by_allowlist(raw_json: &str, group: &apicloud_core::domain::GroupSnapshot) -> String {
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

pub async fn list_models(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<ModelsQuery>,
) -> ApiResult<Response> {
    let settings = state.settings.load();
    let _client_kind = check_inbound_client_gate(&headers, &settings.codex_client)?;
    let (snap, _ip) = authenticate_gateway_key(&state, &headers, true).await?;
    let is_codex = q.client_version.is_some()
        || q.format
            .as_deref()
            .map(|f| f.eq_ignore_ascii_case("codex"))
            .unwrap_or(false);

    if !is_codex {
        let body = serde_json::to_string(&build_standard_models_list(&snap.group))
            .map_err(|e| AppError::Internal(anyhow::anyhow!(e)))?;
        let etag = compute_etag(body.as_bytes());
        return build_cached_json_response(&headers, &etag, body, "HIT");
    }

    // F-032: strictly validate client_version & format to prevent URL injection and cache key explosion
    let client_ver = sanitize_codex_client_version(q.client_version.as_deref());
    let fmt = match q.format.as_deref() {
        Some(f) if f.eq_ignore_ascii_case("standard") => "standard",
        _ => "codex",
    };
    let cache_key = codex_manifest_cache_key(&snap.group, &client_ver, fmt);

    // L1 cache fast path
    if let Some((etag, body)) = state.models_l1.get(&cache_key) {
        return build_cached_json_response(&headers, &etag, body, "HIT-L1");
    }

    // GW-17: bound models_sf DashMap by pruning idle locks before inserting
    if state.models_sf.len() > 256 {
        state.models_sf.retain(|_, v| Arc::strong_count(v) > 1);
    }

    // Singleflight lock per cache_key
    let sf_lock = state
        .models_sf
        .entry(cache_key.clone())
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone();
    let _guard = sf_lock.lock().await;

    if let Some((etag, body)) = state.models_l1.get(&cache_key) {
        return build_cached_json_response(&headers, &etag, body, "HIT-L1");
    }

    // L2 Redis check
    if let Ok(Some(body)) = get_models_manifest_cache(&state.redis, &cache_key).await {
        let settings = state.settings.load();
        if snap.group.model_allowlist.enabled
            || validate_codex_manifest_health(body.as_bytes(), &settings.models_cache).is_ok()
        {
            let etag = compute_etag(body.as_bytes());
            state
                .models_l1
                .insert(cache_key.clone(), (etag.clone(), body.clone()));
            return build_cached_json_response(&headers, &etag, body, "HIT-L2");
        }
    }

    // Fetch upstream from a non-free, non-expired OAuth account with shrunk-manifest health gate!
    // F-028: honor group `codex_models_manifest_config` pinned `account_ids` & `fallback_to_scheduler`.
    let settings = state.settings.load();
    let snap_pool = state.snapshots.load();
    let mut fetched_body: Option<String> = None;

    let mut candidate_accs: Vec<Arc<AccountSnapshot>> = Vec::new();
    let mf_cfg = &snap.group.codex_models_manifest_config;
    if mf_cfg.enabled && !mf_cfg.account_ids.is_empty() {
        for &aid in &mf_cfg.account_ids {
            if let Some(a) = snap_pool.by_id.get(&aid) {
                candidate_accs.push(a.clone());
            }
        }
        if mf_cfg.fallback_to_scheduler
            && let Some(group_accs) = snap_pool.by_group.get(&snap.group.id)
        {
            for a in group_accs {
                if !mf_cfg.account_ids.contains(&a.id) {
                    candidate_accs.push(a.clone());
                }
            }
        }
    } else if let Some(group_accs) = snap_pool.by_group.get(&snap.group.id) {
        candidate_accs.extend(group_accs.iter().cloned());
    }

    for acc in &candidate_accs {
        if !acc.auth_type.is_codex_oauth_like() || acc.is_free_plan() {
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
        let Some(token) = acc.credentials.get("access_token").and_then(|v| v.as_str()) else {
            continue;
        };
        let proxy = acc.proxy_id.and_then(|pid| snap_pool.proxies.get(&pid).cloned());
        if let Ok(cg) = state.http_pool.acquire_oauth_client(acc.id, proxy.as_deref()) {
            let url = format!("{CHATGPT_CODEX_MODELS_URL}?client_version={client_ver}");
            let mut req = cg
                .client()
                .get(&url)
                .header("Authorization", format!("Bearer {token}"))
                .header("Accept", "application/json");
            if let Some(cid) = acc.credentials.get("chatgpt_account_id").and_then(|v| v.as_str()) {
                req = req.header("chatgpt-account-id", cid);
            }
            if let Ok(resp) = req.send().await
                && resp.status().is_success()
                && let Ok(text) = resp.text().await
            {
                match validate_codex_manifest_health(text.as_bytes(), &settings.models_cache) {
                    Ok(_) => {
                        // F-028: enforce group model_allowlist before caching & returning!
                        fetched_body = Some(filter_codex_manifest_by_allowlist(&text, &snap.group));
                        break;
                    }
                    Err(reason) => {
                        warn!(account_id = acc.id, %reason, "Rejected shrunk Codex manifest (prevented cache poisoning!)");
                    }
                }
            }
        }
    }

    let (body, cache_status) = match fetched_body {
        Some(b) => {
            let _ = set_models_manifest_cache(
                &state.redis,
                &cache_key,
                &b,
                settings.models_cache.ttl_seconds,
            )
            .await;
            let etag = compute_etag(b.as_bytes());
            state.models_l1.insert(cache_key, (etag, b.clone()));
            (b, "MISS")
        }
        None => {
            // Local clean-room fallback catalog (not cached in Redis so next healthy probe recovers)
            let fallback = serde_json::to_string(&build_local_codex_fallback_manifest(&snap.group))
                .map_err(|e| AppError::Internal(anyhow::anyhow!(e)))?;
            (fallback, "FALLBACK")
        }
    };

    let etag = compute_etag(body.as_bytes());
    build_cached_json_response(&headers, &etag, body, cache_status)
}

/// `GET /v1/models/{model}` and `GET /models/{model}` (required by official OpenAI SDKs).
pub async fn get_single_model(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(model_id): Path<String>,
) -> ApiResult<Json<Value>> {
    let settings = state.settings.load();
    let _client_kind = check_inbound_client_gate(&headers, &settings.codex_client)?;
    let (snap, _ip) = authenticate_gateway_key(&state, &headers, true).await?;
    let model = find_standard_model(&snap.group, &model_id).ok_or_else(|| {
        AppError::not_found("MODEL_NOT_FOUND", format!("Model '{model_id}' not found"))
    })?;
    Ok(Json(model))
}

fn build_cached_json_response(
    req_headers: &HeaderMap,
    etag: &str,
    body: String,
    cache_status: &str,
) -> ApiResult<Response> {
    if let Some(inm) = req_headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        && inm.trim() == etag {
            return Ok(Response::builder()
                .status(StatusCode::NOT_MODIFIED)
                .header(header::ETAG, etag)
                .header("X-Cache-Status", cache_status)
                .body(Body::empty())
                .map_err(|e| AppError::Internal(anyhow::anyhow!(e)))?);
        }
    Ok(Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ETAG, etag)
        .header("X-Cache-Status", cache_status)
        .body(Body::from(body))
        .map_err(|e| AppError::Internal(anyhow::anyhow!(e)))?)
}

// =============================================================================
// 5. Embeddings, Images, Alpha Search & Anthropic Messages Bridge
// =============================================================================

pub async fn embeddings(
    State(state): State<AppState>,
    headers: HeaderMap,
    raw_body: Bytes,
) -> ApiResult<Response> {
    proxy_apikey_json_endpoint(state, headers, raw_body, "/v1/embeddings", "/v1/embeddings", true, false).await
}

pub async fn images_generations(
    State(state): State<AppState>,
    headers: HeaderMap,
    raw_body: Bytes,
) -> ApiResult<Response> {
    // F-042: /v1/images/* requires an OpenAI API Key upstream (ChatGPT OAuth tokens are rejected by api.openai.com)
    proxy_apikey_json_endpoint(state, headers, raw_body, "/v1/images/generations", "/v1/images/generations", true, true).await
}

pub async fn images_edits(
    State(state): State<AppState>,
    headers: HeaderMap,
    raw_body: Bytes,
) -> ApiResult<Response> {
    proxy_apikey_json_endpoint(state, headers, raw_body, "/v1/images/edits", "/v1/images/edits", true, true).await
}

pub async fn alpha_search(
    State(state): State<AppState>,
    headers: HeaderMap,
    raw_body: Bytes,
) -> ApiResult<Response> {
    let settings = state.settings.load();
    let client_kind = check_inbound_client_gate(&headers, &settings.codex_client)?;
    let (snap, client_ip) = authenticate_gateway_key(&state, &headers, true).await?;
    if !snap.group.allow_alpha_search {
        return Err(AppError::forbidden(
            "ALPHA_SEARCH_DISABLED",
            "Codex alpha search is disabled for this routing group",
        )
        .into());
    }
    // F-041 / F-056: enforce global large-body memory budget
    let mut body_permit = Some(state.body_budget.try_acquire(raw_body.len())?);
    let started = Instant::now();
    let req_id = format!("src_{}", Uuid::now_v7().simple());
    let (mut guard, sticky_aid, _) =
        admit_with_rehydration(&state, &snap, &req_id, 10_000, None, None).await?;
    let is_codex_client = matches!(client_kind, InboundClientKind::CodexOfficial);

    let mut excluded: HashSet<i64> = HashSet::new();
    for _attempt in 0..2 {
        guard.release_current_account().await;
        let sched = match state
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
                record_gateway_error(
                    &state,
                    &req_id,
                    &snap,
                    None,
                    None,
                    Some("codex-alpha-search"),
                    "/v1/alpha/search",
                    &e,
                    None,
                    started,
                    &client_ip,
                    &headers,
                );
                return Err(e.into());
            }
        };
        let acc = &sched.account;
        guard.set_account(acc.id);
        if check_codex_client_gate(client_kind, acc, &settings.codex_client).is_err() {
            excluded.insert(acc.id);
            continue;
        }
        let token = acc
            .credentials
            .get("access_token")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let cg = state
            .http_pool
            .acquire_oauth_client(acc.id, sched.proxy.as_deref())?;
        let resp = match cg
            .client()
            .post(CHATGPT_ALPHA_SEARCH_URL)
            .header("Authorization", format!("Bearer {token}"))
            .header("Content-Type", "application/json")
            .body(raw_body.clone())
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => {
                state.ewma.record_error(acc.id);
                let _ = set_account_temp_unschedulable(
                    &state.db,
                    acc.id,
                    Utc::now()
                        + Duration::seconds(settings.cooldowns.reachability_cooldown_seconds as i64),
                    &format!("alpha_search transport: {e}"),
                )
                .await;
                excluded.insert(acc.id);
                state.reload_scheduler_snapshot().await;
                continue;
            }
        };
        let status = StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
        let up_headers = resp.headers().clone();
        let bytes = resp.bytes().await.unwrap_or_default();
        if !status.is_success() {
            let code_u16 = status.as_u16();
            let err_text = String::from_utf8_lossy(&bytes);
            let action = classify_upstream_error(code_u16, &up_headers, &err_text);
            let should_failover = match &action {
                UpstreamErrorAction::AccountDeactivated { snippet } => {
                    let _ = set_account_error(&state.db, acc.id, &format!("Account deactivated: {snippet}")).await;
                    state.ewma.record_error(acc.id);
                    true
                }
                UpstreamErrorAction::IpNotAuthorized { cooldown_secs, snippet } => {
                    let _ = set_account_temp_unschedulable(
                        &state.db,
                        acc.id,
                        Utc::now() + Duration::seconds(*cooldown_secs as i64),
                        &format!("proxy_ip_rejected: {snippet}"),
                    )
                    .await;
                    state.ewma.record_error(acc.id);
                    true
                }
                UpstreamErrorAction::CloudflareHtml403 { cooldown_secs } => {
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
                    let _ = set_account_rate_limited(&state.db, acc.id, Utc::now() + Duration::seconds(ra as i64)).await;
                    state.ewma.record_error(acc.id);
                    true
                }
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
                    let _ = set_account_overload(&state.db, acc.id, Utc::now() + Duration::seconds(cd as i64)).await;
                    true
                }
                UpstreamErrorAction::OAuthTokenInvalid { .. } => {
                    state.ewma.record_error(acc.id);
                    true
                }
                _ => false,
            };
            // Always failover & return unified sanitized 503 if exhausted so sensitive upstream
            // 401/403/IP messages never leak to callers (CR-B2-02).
            if should_failover {
                state.reload_scheduler_snapshot().await;
                excluded.insert(acc.id);
                continue;
            }
            let app_err = AppError::Api {
                status: code_u16,
                code: "UPSTREAM_ERROR".into(),
                error_type: "upstream_error".into(),
                message: sanitize_upstream_error_message(&err_text, code_u16),
                phase: ErrorPhase::Upstream,
                category: if code_u16 < 500 {
                    ErrorCategory::InvalidRequest
                } else {
                    ErrorCategory::Upstream5xx
                },
                retry_after: None,
            };
            record_gateway_error(
                &state,
                &req_id,
                &snap,
                Some(acc.id),
                acc.proxy_id,
                Some("codex-alpha-search"),
                "/v1/alpha/search",
                &app_err,
                Some(code_u16 as i32),
                started,
                &client_ip,
                &headers,
            );
            guard.settle_now(0).await;
            return Err(app_err.into());
        }
        body_permit.take();

        // F-041: apply group & peak rate multipliers consistently to web_search_price_per_call
        let now = Utc::now();
        let peak = evaluate_peak_multiplier(&snap.group, now, state.cfg.timezone)
            .max(rust_decimal::Decimal::ZERO);
        let eff_mult = (snap.group.rate_multiplier.max(rust_decimal::Decimal::ZERO) * peak)
            .round_dp_with_strategy(8, rust_decimal::RoundingStrategy::MidpointAwayFromZero);
        let base_cost = snap.group.web_search_price_per_call.max(rust_decimal::Decimal::ZERO);
        let actual_cost = (base_cost * eff_mult)
            .round_dp_with_strategy(8, rust_decimal::RoundingStrategy::MidpointAwayFromZero);
        let account_cost = (base_cost * acc.rate_multiplier.max(rust_decimal::Decimal::ZERO))
            .round_dp_with_strategy(8, rust_decimal::RoundingStrategy::MidpointAwayFromZero);
        let call_cost_micros = decimal_usd_to_micros(actual_cost).unwrap_or(0);
        state
            .ewma
            .record_success(acc.id, started.elapsed().as_millis() as f64);

        let ev = UsageSettlementEvent {
            id: Uuid::now_v7(),
            request_id: req_id,
            upstream_request_id: None,
            session_id: None,
            user_id: snap.user_id,
            team_id: snap.team_id,
            api_key_id: snap.api_key_id,
            account_id: acc.id,
            group_id: snap.group.id,
            model: "codex-alpha-search".into(),
            requested_model: "codex-alpha-search".into(),
            upstream_model: "codex-alpha-search".into(),
            inbound_endpoint: "/v1/alpha/search".into(),
            upstream_endpoint: CHATGPT_ALPHA_SEARCH_URL.into(),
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
            first_token_ms: Some(started.elapsed().as_millis() as i32),
            user_agent: headers
                .get(header::USER_AGENT)
                .and_then(|v| v.to_str().ok())
                .map(ToString::to_string),
            ip_address: Some(client_ip),
            settled_at: now,
            today_midnight_epoch: 0,
            week_monday_midnight_epoch: 0,
        };
        guard.settle_now_with_usage(call_cost_micros, Some(ev)).await;
        return Ok((status, [(header::CONTENT_TYPE, "application/json")], bytes).into_response());
    }

    let err = AppError::service_unavailable(
        ErrorPhase::Upstream,
        "ALPHA_SEARCH_UNAVAILABLE",
        "All candidate accounts failed for alpha search",
        Some(5),
    );
    record_gateway_error(
        &state,
        &req_id,
        &snap,
        None,
        None,
        Some("codex-alpha-search"),
        "/v1/alpha/search",
        &err,
        None,
        started,
        &client_ip,
        &headers,
    );
    guard.settle_now(0).await;
    Err(err.into())
}

/// Claude Code / Anthropic Messages endpoints are intentionally rejected:
/// APICloud allows ONLY Codex CLI and OpenAI SDK clients.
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

fn extract_multipart_text_field(body: &[u8], boundary: &str, field_name: &str) -> Option<String> {
    let delim = format!("--{boundary}");
    let delim_bytes = delim.as_bytes();
    let needle = format!("name=\"{field_name}\"");
    let mut pos = 0;
    while pos < body.len() {
        let Some(rel) = body[pos..].windows(delim_bytes.len()).position(|w| w == delim_bytes) else {
            break;
        };
        // GW-26: boundary must occur at offset 0 or immediately after LF
        let abs = pos + rel;
        if abs > 0 && body[abs - 1] != b'\n' {
            pos = abs + 1;
            continue;
        }
        let part_start = abs + delim_bytes.len();
        if part_start + 2 <= body.len() && &body[part_start..part_start + 2] == b"--" {
            break;
        }
        let next_start = body[part_start..]
            .windows(delim_bytes.len())
            .position(|w| w == delim_bytes)
            .map(|r| part_start + r)
            .unwrap_or(body.len());
        let part = &body[part_start..next_start];
        if let Some(hdr_end) = part.windows(4).position(|w| w == b"\r\n\r\n") {
            let hdr_str = std::str::from_utf8(&part[..hdr_end]).unwrap_or("");
            // Match exact Content-Disposition parameter token (avoid matching filename="model" etc.)
            let matched = hdr_str.lines().any(|line| {
                let lower = line.to_ascii_lowercase();
                lower.starts_with("content-disposition:")
                    && line
                        .split(';')
                        .map(str::trim)
                        .any(|tok| tok == needle)
            });
            if matched {
                let val_bytes = &part[hdr_end + 4..];
                let trimmed = val_bytes
                    .strip_suffix(b"\r\n")
                    .or_else(|| val_bytes.strip_suffix(b"\n"))
                    .unwrap_or(val_bytes);
                if trimmed.len() <= 256
                    && let Ok(s) = std::str::from_utf8(trimmed)
                {
                    let t = s.trim();
                    if !t.is_empty() {
                        return Some(t.to_string());
                    }
                }
            }
        }
        pos = next_start;
    }
    None
}

fn extract_image_request_params(headers: &HeaderMap, raw_body: &[u8]) -> (String, Option<String>, usize) {
    if let Ok(v) = serde_json::from_slice::<Value>(raw_body) {
        let model = v
            .get("model")
            .and_then(|m| m.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("gpt-image-1")
            .to_string();
        let size = v
            .get("size")
            .and_then(|s| s.as_str())
            .map(|s| s.trim().to_string());
        let n = v
            .get("n")
            .and_then(|n| n.as_u64())
            .unwrap_or(1)
            .clamp(1, 10) as usize;
        return (model, size, n);
    }

    if let Some(ct) = headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok())
        && let Some(boundary) = ct
            .split(';')
            .map(str::trim)
            .find_map(|p| p.strip_prefix("boundary="))
            .map(|b| b.trim_matches('"'))
            .filter(|b| !b.is_empty())
    {
        let model = extract_multipart_text_field(raw_body, boundary, "model")
            .unwrap_or_else(|| "gpt-image-1".into());
        let size = extract_multipart_text_field(raw_body, boundary, "size");
        let n = extract_multipart_text_field(raw_body, boundary, "n")
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(1)
            .clamp(1, 10);
        return (model, size, n);
    }

    ("gpt-image-1".into(), None, 1)
}

fn select_image_unit_price(group: &apicloud_core::domain::GroupSnapshot, size: Option<&str>) -> rust_decimal::Decimal {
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

async fn proxy_apikey_json_endpoint(
    state: AppState,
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
    let (snap, client_ip) = authenticate_gateway_key(&state, &headers, true).await?;
    if require_image_gen && !snap.group.allow_image_generation {
        return Err(AppError::forbidden(
            "IMAGE_GENERATION_DISABLED",
            "Image generation is disabled for this routing group",
        )
        .into());
    }
    let _permit = state.body_budget.try_acquire(raw_body.len())?;

    let (model, req_image_size, req_image_n) = if require_image_gen {
        extract_image_request_params(&headers, &raw_body)
    } else {
        let m = serde_json::from_slice::<Value>(&raw_body)
            .ok()
            .and_then(|v| {
                v.get("model")
                    .and_then(|m| m.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string)
            })
            .ok_or_else(|| AppError::bad_request("MODEL_REQUIRED", "Missing required 'model' field"))?;
        (m, None, 1)
    };
    if !snap.group.model_allowlist.allows(&model) {
        return Err(AppError::not_found("MODEL_NOT_ALLOWED", "Model not allowed in group").into());
    }

    let (mut guard, sticky_aid, _) =
        admit_with_rehydration(&state, &snap, &req_id, 10_000, None, None).await?;
    let settings = state.settings.load();
    let mut excluded: HashSet<i64> = HashSet::new();
    let ct = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/json")
        .to_string();

    for attempt in 0..2 {
        guard.release_current_account().await;
        let sched = match state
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
                record_gateway_error(
                    &state,
                    &req_id,
                    &snap,
                    None,
                    None,
                    Some(&model),
                    inbound_ep,
                    &e,
                    None,
                    started,
                    &client_ip,
                    &headers,
                );
                return Err(e.into());
            }
        };

        let acc = &sched.account;
        guard.set_account(acc.id);
        let bearer = acc
            .credentials
            .get("api_key")
            .or_else(|| acc.credentials.get("access_token"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let base = acc.base_url();
        let url = if base.ends_with("/v1") {
            format!("{}{}", base, upstream_suffix.trim_start_matches("/v1"))
        } else {
            format!("{base}{upstream_suffix}")
        };
        let cg = state
            .http_pool
            .acquire_apikey_client(acc.id, sched.proxy.as_deref())?;
        let resp = match cg
            .client()
            .post(&url)
            .header("Authorization", format!("Bearer {bearer}"))
            .header("Content-Type", &ct)
            .body(raw_body.clone())
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => {
                state.ewma.record_error(acc.id);
                let _ = set_account_temp_unschedulable(
                    &state.db,
                    acc.id,
                    Utc::now()
                        + Duration::seconds(settings.cooldowns.reachability_cooldown_seconds as i64),
                    &format!("transport: {e}"),
                )
                .await;
                excluded.insert(acc.id);
                state.reload_scheduler_snapshot().await;
                if attempt == 0 {
                    continue;
                }
                let err = AppError::service_unavailable(
                    ErrorPhase::Upstream,
                    "UPSTREAM_TRANSPORT",
                    "Upstream AI service is temporarily unreachable",
                    Some(5),
                );
                record_gateway_error(
                    &state,
                    &req_id,
                    &snap,
                    Some(acc.id),
                    acc.proxy_id,
                    Some(&model),
                    inbound_ep,
                    &err,
                    None,
                    started,
                    &client_ip,
                    &headers,
                );
                guard.settle_now(0).await;
                return Err(err.into());
            }
        };

        let status = StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
        let up_headers = resp.headers().clone();
        let resp_bytes = resp.bytes().await.unwrap_or_default();
        if !status.is_success() {
            let code_u16 = status.as_u16();
            let err_msg = String::from_utf8_lossy(&resp_bytes);
            let action = classify_upstream_error(code_u16, &up_headers, &err_msg);
            let should_failover = match &action {
                UpstreamErrorAction::AccountDeactivated { snippet } => {
                    let _ = set_account_error(&state.db, acc.id, &format!("Account deactivated: {snippet}")).await;
                    state.ewma.record_error(acc.id);
                    true
                }
                UpstreamErrorAction::IpNotAuthorized { cooldown_secs, snippet } => {
                    let _ = set_account_temp_unschedulable(
                        &state.db,
                        acc.id,
                        Utc::now() + Duration::seconds(*cooldown_secs as i64),
                        &format!("proxy_ip_rejected: {snippet}"),
                    )
                    .await;
                    state.ewma.record_error(acc.id);
                    true
                }
                UpstreamErrorAction::CloudflareHtml403 { cooldown_secs } => {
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
                    let _ = set_account_rate_limited(&state.db, acc.id, Utc::now() + Duration::seconds(ra as i64)).await;
                    state.ewma.record_error(acc.id);
                    true
                }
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
                    let _ = set_account_overload(&state.db, acc.id, Utc::now() + Duration::seconds(cd as i64)).await;
                    true
                }
                UpstreamErrorAction::OAuthTokenInvalid { snippet, .. } => {
                    if !acc.auth_type.is_codex_oauth_like() {
                        let _ = set_account_error(&state.db, acc.id, &format!("Upstream 401: {snippet}")).await;
                    }
                    state.ewma.record_error(acc.id);
                    true
                }
                _ => false,
            };
            // Always failover & return unified sanitized 503 if exhausted so sensitive upstream
            // 401/403/API-key/IP messages never leak to callers (CR-B2-02).
            if should_failover {
                state.reload_scheduler_snapshot().await;
                excluded.insert(acc.id);
                continue;
            }
            let app_err = AppError::Api {
                status: code_u16,
                code: "UPSTREAM_ERROR".into(),
                error_type: "upstream_error".into(),
                message: sanitize_upstream_error_message(&err_msg, code_u16),
                phase: ErrorPhase::Upstream,
                category: if code_u16 < 500 {
                    ErrorCategory::InvalidRequest
                } else {
                    ErrorCategory::Upstream5xx
                },
                retry_after: None,
            };
            record_gateway_error(
                &state,
                &req_id,
                &snap,
                Some(acc.id),
                acc.proxy_id,
                Some(&model),
                inbound_ep,
                &app_err,
                Some(code_u16 as i32),
                started,
                &client_ip,
                &headers,
            );
            guard.settle_now(0).await;
            return Err(app_err.into());
        }

        let mut usage = TokenUsage::default();
        let resp_json = serde_json::from_slice::<Value>(&resp_bytes).ok();
        if let Some(ref v) = resp_json {
            extract_usage_from_value(v.get("usage"), &mut usage);
        }
        let ua = headers
            .get(header::USER_AGENT)
            .and_then(|v| v.to_str().ok())
            .map(ToString::to_string);
        if require_image_gen {
            let image_count = resp_json
                .as_ref()
                .and_then(|v| v.get("data").and_then(|d| d.as_array()).map(|a| a.len()))
                .filter(|&n| n > 0)
                .unwrap_or(req_image_n);
            let unit_price = select_image_unit_price(&snap.group, req_image_size.as_deref());
            let base_image_cost = unit_price * rust_decimal::Decimal::from(image_count as u64);
            if base_image_cost > rust_decimal::Decimal::ZERO {
                let now = Utc::now();
                let peak = evaluate_peak_multiplier(&snap.group, now, state.cfg.timezone)
                    .max(rust_decimal::Decimal::ZERO);
                // QUOTA-24: align rounding strategy & precision with billing.rs round8
                let eff_mult = (snap.group.rate_multiplier.max(rust_decimal::Decimal::ZERO) * peak)
                    .round_dp_with_strategy(8, rust_decimal::RoundingStrategy::MidpointAwayFromZero);
                let actual_cost = (base_image_cost * eff_mult)
                    .round_dp_with_strategy(8, rust_decimal::RoundingStrategy::MidpointAwayFromZero);
                let account_cost = (base_image_cost * acc.rate_multiplier.max(rust_decimal::Decimal::ZERO))
                    .round_dp_with_strategy(8, rust_decimal::RoundingStrategy::MidpointAwayFromZero);
                let actual_micros = decimal_usd_to_micros(actual_cost).unwrap_or(0);
                let ev = UsageSettlementEvent {
                    id: Uuid::now_v7(),
                    request_id: req_id,
                    upstream_request_id: None,
                    session_id: None,
                    user_id: snap.user_id,
                    team_id: snap.team_id,
                    api_key_id: snap.api_key_id,
                    account_id: acc.id,
                    group_id: snap.group.id,
                    model: model.clone(),
                    requested_model: model.clone(),
                    upstream_model: model,
                    inbound_endpoint: inbound_ep.to_string(),
                    upstream_endpoint: url,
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
                    first_token_ms: Some(started.elapsed().as_millis() as i32),
                    user_agent: ua,
                    ip_address: Some(client_ip),
                    settled_at: now,
                    today_midnight_epoch: 0,
                    week_monday_midnight_epoch: 0,
                };
                guard.settle_now_with_usage(actual_micros, Some(ev)).await;
                return Ok((status, [(header::CONTENT_TYPE, "application/json")], resp_bytes).into_response());
            }
        }
        settle_and_record_usage(
            &state,
            guard,
            &snap,
            acc,
            &req_id,
            None,
            &model,
            &model,
            inbound_ep,
            &url,
            false,
            None,
            None,
            None,
            &usage,
            started.elapsed().as_millis() as i32,
            Some(started.elapsed().as_millis() as i32),
            ua,
            Some(client_ip),
        )
        .await;

        return Ok((status, [(header::CONTENT_TYPE, "application/json")], resp_bytes).into_response());
    }

    let err = AppError::service_unavailable(
        ErrorPhase::Upstream,
        "UPSTREAM_FAILOVER_EXHAUSTED",
        "All candidate OpenAI accounts failed to complete the request",
        Some(5),
    );
    record_gateway_error(
        &state,
        &req_id,
        &snap,
        None,
        None,
        Some(&model),
        inbound_ep,
        &err,
        None,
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
    headers: HeaderMap,
    Query(q): Query<V1UsageQuery>,
) -> ApiResult<Response> {
    let client_ip = extract_real_ip(&headers, state.cfg.trust_proxy_headers);
    if !check_ip_rate_limit(&state.redis, "v1_usage", &client_ip, 30, 60).await? {
        return Err(AppError::rate_limited("USAGE_RATE_LIMITED", "Too many requests", Some(30)).into());
    }
    let (snap, _) = authenticate_gateway_key(&state, &headers, false).await?;
    let days = q.days.unwrap_or(30);
    if !(1..=90).contains(&days) {
        return Err(AppError::bad_request("invalid_request_error", "Invalid days, allowed range is 1-90").into());
    }
    let payload = build_key_usage_payload(&state, &snap, days).await?;
    let mut resp = Json(payload).into_response();
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(resp)
}

#[derive(Debug, Deserialize)]
pub struct V1UsageErrorsQuery {
    pub range: Option<String>,
    #[serde(default = "default_p1")]
    pub page: i64,
    #[serde(default = "default_ps10")]
    pub page_size: i64,
}
fn default_p1() -> i64 { 1 }
fn default_ps10() -> i64 { 10 }

/// Native indexed AK-authenticated sanitized error diagnostics (eliminates status-work's 4000-row full scan!).
pub async fn v1_usage_errors(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<V1UsageErrorsQuery>,
) -> ApiResult<Json<Value>> {
    let client_ip = extract_real_ip(&headers, state.cfg.trust_proxy_headers);
    if !check_ip_rate_limit(&state.redis, "v1_usage_err", &client_ip, 30, 60).await? {
        return Err(AppError::rate_limited("USAGE_RATE_LIMITED", "Too many requests", Some(30)).into());
    }
    let (snap, _) = authenticate_gateway_key(&state, &headers, false).await?;
    let days = match q.range.as_deref() {
        Some("24h") => 1i64,
        Some("30d") => 30,
        _ => 7,
    };
    let since_ts = Utc::now() - Duration::days(days);
    let (page, limit, offset) = safe_pagination(q.page, q.page_size, 50);

    let rows = sqlx::query(
        r#"
        SELECT id, request_id, model, endpoint, status_code,
               user_safe_category, user_safe_message, duration_ms, created_at
        FROM ops_error_logs
        WHERE api_key_id = $1 AND created_at >= $2
        ORDER BY created_at DESC LIMIT $3 OFFSET $4
        "#,
    )
    .bind(snap.api_key_id)
    .bind(since_ts)
    .bind(limit)
    .bind(offset)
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

    Ok(Json(json!({ "items": items, "page": page, "page_size": limit })))
}

pub async fn v1_sub2api_billing(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    let (snap, _) = authenticate_gateway_key(&state, &headers, false).await?;
    let now = Utc::now();
    let peak = evaluate_peak_multiplier(&snap.group, now, state.cfg.timezone);
    let eff = (snap.group.rate_multiplier * peak).round_dp(4);
    Ok(Json(json!({
        "object": "apicloud.key_billing",
        "schema_version": 1,
        "billing_scope": "token",
        "group_rate_multiplier": snap.group.rate_multiplier,
        "resolved_rate_multiplier": snap.group.rate_multiplier,
        "peak_rate_enabled": snap.group.peak_rate_enabled,
        "peak_start": snap.group.peak_start,
        "peak_end": snap.group.peak_end,
        "peak_rate_multiplier": snap.group.peak_rate_multiplier,
        "applied_peak_multiplier": peak,
        "effective_rate_multiplier": eff,
        "timezone": state.cfg.timezone.name(),
        "observed_at": now.to_rfc3339(),
    })))
}

/// Silent handler for Codex CLI's noisy `/v1/analytics/codex/turn-costs` probe (zero error log pollution).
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
    let card = state.pricing.resolve(requested_model);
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
        model = %requested_model,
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
        model: requested_model.to_string(),
        requested_model: requested_model.to_string(),
        upstream_model: upstream_model.to_string(),
        inbound_endpoint: inbound_ep.to_string(),
        upstream_endpoint: upstream_ep.to_string(),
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
        settled_at: now,
        today_midnight_epoch: 0,
        week_monday_midnight_epoch: 0,
    };
    // F-054: settle Redis and enqueue PG micro-batch while holding quota read locks!
    guard.settle_now_with_usage(cost_micros, Some(ev)).await;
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
    let (phase, cat) = match err {
        AppError::Api {
            phase, category, ..
        } => (*phase, *category),
        _ => (ErrorPhase::Internal, ErrorCategory::Internal),
    };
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
        detail = %err.to_string().chars().take(240).collect::<String>(),
        "Recorded gateway error"
    );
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
    };
    state.batcher.try_enqueue_error(ev);
}

#[allow(dead_code)]
fn _unused_types(_: HashMap<i64, ProxySnapshot>, _: ScheduledAccount) {}
