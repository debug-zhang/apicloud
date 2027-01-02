use apicloud_core::config::{RegistrationPolicy, RuntimeSettings, SchedulerSettings};
use apicloud_core::crypto::{
    decrypt_secret, derive_hmac_subkey, encrypt_secret, hmac_sha256, mask_api_key,
};
use apicloud_core::domain::{AccountAuthType, AccountRuntimeStatus, AccountSnapshot, ModelAllowlist};
use apicloud_core::error::AppError;
use apicloud_core::quota_planner::{
    AccountCapacityInput, GlobalPlanObservedSample, GroupQuotaPlanInput, QuotaPlannerStrategy,
    UserDailyPoint, UserHistoryInput, WindowMode, compute_observed_raw_full_7d,
    count_complete_iso_weeks, plan_group_quota,
};
use apicloud_core::validation::{
    MAX_QUOTA_LIMIT_USD, business_day_midnight_epoch, business_week_monday_midnight_epoch,
    effective_calendar_usage, effective_rolling_5h_usage, normalize_and_validate_domain,
    reject_nul_bytes, safe_pagination, validate_outbound_host_ssrf, validate_quota_limit,
    validate_upstream_base_url,
};
use apicloud_db::repos::{record_audit_log, update_account_codex_extra};
use apicloud_openai::fingerprint::{
    CODEX_FINGERPRINT_MODE_KEY, CODEX_FINGERPRINT_SEED_KEY, CODEX_OS_PROFILE_KEY,
    CodexFingerprintMode, derive_os_profile_for_seed, effective_fingerprint_mode,
    ensure_legacy_stable_seed_in_extra, ensure_os_profile_in_extra, ensure_seed_in_extra,
    generate_fingerprint_seed, resolve_account_os_profile, validate_canonical_uuid,
    validate_safe_device_id, validate_safe_os_profile,
};
use apicloud_openai::oauth::{
    clamp_oauth_expires_in, consume_wham_reset_credit_at_with_profile,
    consume_wham_reset_credit_with_profile, exchange_oauth_code_at_with_policy,
    exchange_oauth_code_with_policy, fetch_subscription_expiry_at_with_profile,
    fetch_subscription_expiry_with_profile, fetch_wham_reset_credits_at_with_profile,
    fetch_wham_reset_credits_with_profile, fetch_wham_usage_at_with_profile,
    fetch_wham_usage_with_profile, generate_pkce_auth_url_with_originator, parse_id_token_claims,
};
use apicloud_openai::pool::read_response_bytes_bounded;
use apicloud_redis::cache::{InvalidationEvent, QuotaEntityKey};
use apicloud_redis::state::{
    check_ip_rate_limit, cleanup_account_redis_keys, consume_oauth_pkce_state,
    delete_api_key_quota_cache, delete_user_quota_cache, get_account_concurrency_and_wait_batch,
    get_account_concurrency_batch, invalidate_models_manifest_l2, peek_oauth_pkce_state,
    store_oauth_pkce_state,
};
use apicloud_scheduler::quota_pause::evaluate_account_runtime;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::Json;
use chrono::{DateTime, Duration, NaiveDate, TimeZone, Utc};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use serde::Deserialize;
use serde_json::json;
use sqlx::Row;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tracing::{debug, warn};

const LAST_ADMIN_ADVISORY_LOCK_KEY: i64 = 73_819_201;
const RUNTIME_SETTINGS_ADVISORY_LOCK_KEY: i64 = 73_819_203;
const MAX_RELATION_IDS: usize = 500;
const MAX_ALLOWLIST_MODELS: usize = 500;
const MAX_EXTRA_JSON_BYTES: usize = 16 * 1024;
const MAX_CREDS_JSON_BYTES: usize = 64 * 1024;
const MAX_PROBE_BODY_BYTES: usize = 128 * 1024;

use crate::auth::{AuthUser, OptionalPeerAddr, extract_real_ip_with_peer};
use crate::http_error::{ApiResult, AppJson, AppPath, AppQuery};
use crate::routes::member_routes::{
    KNOWN_INBOUND_ENDPOINTS, PageQuery, normalize_opt_exact, normalize_opt_like,
    parse_range_days_strict,
};
use crate::state::{AppState, OAuthRefreshOutcome, QuotaPlannerUsageAggregate};

fn map_pg_unique_or_db(e: sqlx::Error, conflict_code: &str, conflict_msg: &str) -> AppError {
    if let sqlx::Error::Database(ref db_err) = e
        && db_err.code().as_deref() == Some("23505")
    {
        return AppError::conflict(conflict_code, conflict_msg);
    }
    AppError::Database(e.to_string())
}

fn validate_text_field(
    field: &str,
    raw: &str,
    min_chars: usize,
    max_chars: usize,
    err_code: &str,
) -> Result<String, AppError> {
    reject_nul_bytes(field, raw)?;
    let trimmed = raw.trim();
    let len = trimmed.chars().count();
    if len < min_chars || len > max_chars {
        return Err(AppError::bad_request(
            err_code,
            format!("{field} must be {min_chars}-{max_chars} characters"),
        ));
    }
    Ok(trimmed.to_string())
}

fn validate_positive_rpm(val: Option<i32>, field: &str) -> Result<Option<i32>, AppError> {
    match val {
        None => Ok(None),
        Some(v) if (1..=100_000).contains(&v) => Ok(Some(v)),
        Some(_) => Err(AppError::bad_request(
            "INVALID_RPM_LIMIT",
            format!("{field} must be between 1 and 100000"),
        )),
    }
}

fn validate_rate_multiplier(val: Decimal) -> Result<Decimal, AppError> {
    let min = Decimal::new(1, 4); // 0.0001
    let max = Decimal::from(1000);
    if val < min || val > max {
        return Err(AppError::bad_request(
            "INVALID_MULTIPLIER",
            "rate_multiplier must be between 0.0001 and 1000",
        ));
    }
    Ok(val)
}

fn dedup_and_cap_ids(ids: &[i64], field: &str) -> Result<Vec<i64>, AppError> {
    let mut seen = HashSet::with_capacity(ids.len().min(MAX_RELATION_IDS));
    let mut out = Vec::with_capacity(ids.len().min(MAX_RELATION_IDS));
    for &id in ids {
        if id <= 0 {
            return Err(AppError::bad_request(
                "INVALID_ID_LIST",
                format!("{field} contains an invalid non-positive ID"),
            ));
        }
        if seen.insert(id) {
            if out.len() >= MAX_RELATION_IDS {
                return Err(AppError::bad_request(
                    "TOO_MANY_ITEMS",
                    format!("{field} cannot exceed {MAX_RELATION_IDS} items"),
                ));
            }
            out.push(id);
        }
    }
    Ok(out)
}

async fn audit_or_warn(
    state: &AppState,
    user: &AuthUser,
    action: &str,
    target_type: &str,
    target_id: Option<&str>,
    details: serde_json::Value,
    ip: &str,
) {
    if let Err(e) = record_audit_log(
        &state.db,
        Some(user.user_id),
        &user.email,
        action,
        target_type,
        target_id,
        details,
        Some(ip),
    )
    .await
    {
        warn!(action, target_type, error = %e, "Failed to record admin audit log");
    }
}

async fn invalidate_models_everywhere(state: &AppState) {
    state.models_l1.invalidate_all();
    state.models_encoded_l1.invalidate_all();
    state.last_served_models_etag.invalidate_all();
    if let Err(e) = invalidate_models_manifest_l2(&state.redis).await {
        warn!(error = %e, "Failed to clear Redis L2 models manifest cache");
    }
    state
        .publish_invalidation_cluster(&InvalidationEvent::ModelsCache)
        .await;
}

// =============================================================================
// Overview
// =============================================================================

pub async fn admin_overview(
    State(state): State<AppState>,
    user: AuthUser,
) -> ApiResult<Json<serde_json::Value>> {
    user.require_admin()?;

    let counts_fut = sqlx::query(
        r#"
        SELECT
            (SELECT COUNT(*) FROM users WHERE deleted_at IS NULL)::bigint AS users_cnt,
            (SELECT COUNT(*) FROM teams WHERE deleted_at IS NULL)::bigint AS teams_cnt,
            (SELECT COUNT(*) FROM api_keys k
               JOIN users u ON u.id = k.user_id AND u.deleted_at IS NULL
               JOIN groups g ON g.id = k.group_id AND g.deleted_at IS NULL
               WHERE k.deleted_at IS NULL)::bigint AS keys_cnt,
            (SELECT COUNT(*) FROM groups WHERE deleted_at IS NULL)::bigint AS groups_cnt,
            (SELECT COUNT(*) FROM proxies WHERE deleted_at IS NULL)::bigint AS proxies_cnt
        "#,
    )
    .fetch_one(&state.db);

    let now_ts = Utc::now();
    let since_24h = now_ts - Duration::hours(24);
    let upper_ts = now_ts + Duration::seconds(60);
    let stats_fut = sqlx::query(
        r#"
        SELECT COUNT(*) AS requests,
               COALESCE(SUM(total_tokens), 0)::bigint AS total_tokens,
               COALESCE(SUM(input_tokens + output_tokens), 0)::bigint AS real_tokens,
               COALESCE(SUM(actual_cost), 0) AS actual_cost,
               AVG(first_token_ms)::float8 AS avg_ttft_ms
        FROM usage_logs WHERE created_at >= $1 AND created_at <= $2
        "#,
    )
    .bind(since_24h)
    .bind(upper_ts)
    .fetch_one(&state.db);

    let errors_fut = sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM ops_error_logs WHERE created_at >= $1 AND created_at <= $2 AND count_in_sla = TRUE",
    )
    .bind(since_24h)
    .bind(upper_ts)
    .fetch_one(&state.db);

    let (counts_row, stats_24h, errors_24h) = tokio::try_join!(counts_fut, stats_fut, errors_fut)
        .map_err(|e| AppError::Database(e.to_string()))?;

    let users_cnt: i64 = counts_row.get("users_cnt");
    let teams_cnt: i64 = counts_row.get("teams_cnt");
    let keys_cnt: i64 = counts_row.get("keys_cnt");
    let groups_cnt: i64 = counts_row.get("groups_cnt");
    let proxies_cnt: i64 = counts_row.get("proxies_cnt");

    let snap = state.snapshots.load();
    let settings = state.settings.load();
    let now = Utc::now();
    let mut active_accounts = 0usize;
    let mut quota_paused_accounts = 0usize;
    let mut error_accounts = 0usize;
    for a in &snap.accounts {
        let ev = evaluate_account_runtime(a, &settings.quota_auto_pause, now);
        match ev.status {
            apicloud_core::domain::AccountRuntimeStatus::Active => active_accounts += 1,
            apicloud_core::domain::AccountRuntimeStatus::QuotaPaused => quota_paused_accounts += 1,
            apicloud_core::domain::AccountRuntimeStatus::Error => error_accounts += 1,
            _ => {}
        }
    }

    Ok(Json(json!({
        "counts": {
            "users": users_cnt,
            "teams": teams_cnt,
            "api_keys": keys_cnt,
            "groups": groups_cnt,
            "proxies": proxies_cnt,
            "accounts_total": snap.accounts.len(),
            "accounts_active": active_accounts,
            "accounts_quota_paused": quota_paused_accounts,
            "accounts_error": error_accounts,
        },
        "last_24h": {
            "requests": stats_24h.get::<i64, _>("requests"),
            "errors": errors_24h,
            "total_tokens": stats_24h.get::<i64, _>("total_tokens"),
            "real_tokens": stats_24h.get::<i64, _>("real_tokens"),
            "actual_cost": stats_24h.get::<Decimal, _>("actual_cost"),
            "avg_ttft_ms": stats_24h.get::<Option<f64>, _>("avg_ttft_ms"),
        },
        "registration_domains_configured": !settings.registration.allowed_email_domains.is_empty(),
    })))
}

// =============================================================================
// Teams & Team TL Management
// =============================================================================

pub async fn list_teams(
    State(state): State<AppState>,
    user: AuthUser,
) -> ApiResult<Json<serde_json::Value>> {
    user.require_admin()?;
    let rows = sqlx::query(
        r#"
        SELECT t.id, t.name, t.slug, t.description, t.status, t.join_policy,
               (t.join_code_hash IS NOT NULL) AS has_join_code,
               t.inherit_default_quota_on_open_join,
               t.default_quota_5h, t.default_quota_1d, t.default_quota_7d, t.default_quota_total,
               t.default_concurrency, t.default_rpm_limit, t.default_group_id,
               g.name AS default_group_name,
               t.created_at,
               COALESCE(mc.member_count, 0)::bigint AS member_count,
               COALESCE(mc.pending_count, 0)::bigint AS pending_count,
               COALESCE(mc.tl_count, 0)::bigint AS tl_count,
               COALESCE(tg.group_ids, ARRAY[]::BIGINT[]) AS group_ids
        FROM teams t
        LEFT JOIN groups g ON g.id = t.default_group_id AND g.deleted_at IS NULL
        LEFT JOIN (
            SELECT tm.team_id,
                   COUNT(*) FILTER (WHERE tm.join_status = 'active') AS member_count,
                   COUNT(*) FILTER (WHERE tm.join_status = 'pending') AS pending_count,
                   COUNT(*) FILTER (WHERE tm.join_status = 'active' AND tm.team_role = 'tl') AS tl_count
            FROM team_members tm
            JOIN users u ON u.id = tm.user_id AND u.deleted_at IS NULL AND u.status <> 'disabled'
            GROUP BY tm.team_id
        ) mc ON mc.team_id = t.id
        LEFT JOIN (
            SELECT tg_in.team_id,
                   array_agg(tg_in.group_id ORDER BY tg_in.group_id) AS group_ids
            FROM team_groups tg_in
            JOIN groups g_in ON g_in.id = tg_in.group_id AND g_in.deleted_at IS NULL
            GROUP BY tg_in.team_id
        ) tg ON tg.team_id = t.id
        WHERE t.deleted_at IS NULL
        ORDER BY t.id ASC
        LIMIT 500
        "#,
    )
    .fetch_all(&state.db)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;

    let items: Vec<serde_json::Value> = rows
        .into_iter()
        .map(|r| {
            json!({
                "id": r.get::<i64, _>("id"),
                "name": r.get::<String, _>("name"),
                "slug": r.get::<String, _>("slug"),
                "description": r.get::<String, _>("description"),
                "status": r.get::<String, _>("status"),
                "join_policy": r.get::<String, _>("join_policy"),
                "has_join_code": r.get::<bool, _>("has_join_code"),
                "inherit_default_quota_on_open_join": r.get::<bool, _>("inherit_default_quota_on_open_join"),
                "default_quota_5h": r.get::<Option<Decimal>, _>("default_quota_5h"),
                "default_quota_1d": r.get::<Option<Decimal>, _>("default_quota_1d"),
                "default_quota_7d": r.get::<Option<Decimal>, _>("default_quota_7d"),
                "default_quota_total": r.get::<Option<Decimal>, _>("default_quota_total"),
                "default_concurrency": r.get::<i32, _>("default_concurrency"),
                "default_rpm_limit": r.get::<Option<i32>, _>("default_rpm_limit"),
                "default_group_id": r.get::<Option<i64>, _>("default_group_id"),
                "default_group_name": r.get::<Option<String>, _>("default_group_name"),
                "group_ids": r.get::<Vec<i64>, _>("group_ids"),
                "member_count": r.get::<i64, _>("member_count"),
                "pending_count": r.get::<i64, _>("pending_count"),
                "tl_count": r.get::<i64, _>("tl_count"),
                "created_at": r.get::<DateTime<Utc>, _>("created_at"),
            })
        })
        .collect();
    Ok(Json(json!({ "teams": items })))
}

#[derive(Debug, Deserialize)]
pub struct CreateTeamReq {
    pub name: String,
    #[serde(default)]
    pub slug: Option<String>,
    #[serde(default)]
    pub description: String,
    #[serde(default = "default_join_policy")]
    pub join_policy: String,
    pub join_code: Option<String>,
    #[serde(default = "default_true")]
    pub inherit_default_quota_on_open_join: bool,
    pub default_quota_5h: Option<Decimal>,
    pub default_quota_1d: Option<Decimal>,
    /// Tri-state: omitted => defaults to $0 (safe closed); explicit `null` => unlimited (R2-024, R2-078).
    #[serde(default, deserialize_with = "deserialize_some")]
    pub default_quota_7d: Option<Option<Decimal>>,
    pub default_quota_total: Option<Decimal>,
    #[serde(default = "default_conc")]
    pub default_concurrency: i32,
    pub default_rpm_limit: Option<i32>,
    pub default_group_id: Option<i64>,
    #[serde(default)]
    pub group_ids: Vec<i64>,
}

fn default_join_policy() -> String {
    "approval".to_string()
}
fn default_true() -> bool {
    true
}
fn default_conc() -> i32 {
    5
}

pub async fn create_team(
    State(state): State<AppState>,
    user: AuthUser,
    OptionalPeerAddr(peer): OptionalPeerAddr,
    headers: HeaderMap,
    AppJson(req): AppJson<CreateTeamReq>,
) -> ApiResult<Json<serde_json::Value>> {
    user.require_admin()?;
    let team_name = validate_text_field("name", &req.name, 1, 100, "INVALID_TEAM_NAME")?;
    let description = validate_text_field("description", &req.description, 0, 500, "INVALID_DESCRIPTION")?;
    let join_policy = match req.join_policy.trim() {
        p @ ("open" | "approval" | "join_code" | "closed") => p,
        _ => {
            return Err(AppError::bad_request(
                "INVALID_JOIN_POLICY",
                "join_policy must be open, approval, join_code, or closed",
            )
            .into());
        }
    };
    let clean_join_code: Option<String> = match req.join_code.as_deref() {
        Some(raw) if !raw.trim().is_empty() => {
            let code = validate_text_field("join_code", raw, 4, 64, "INVALID_JOIN_CODE")?;
            Some(code)
        }
        _ => None,
    };
    if join_policy == "join_code" && clean_join_code.is_none() {
        return Err(AppError::bad_request(
            "JOIN_CODE_REQUIRED",
            "A join_code of 4-64 characters is required when join_policy is 'join_code'",
        )
        .into());
    }
    let q5 = validate_quota_limit(req.default_quota_5h)?;
    let q1 = validate_quota_limit(req.default_quota_1d)?;
    let q7_raw = match req.default_quota_7d {
        Some(explicit) => explicit,
        None => Some(Decimal::ZERO),
    };
    let q7 = validate_quota_limit(q7_raw)?;
    let qt = validate_quota_limit(req.default_quota_total)?;
    let default_rpm = validate_positive_rpm(req.default_rpm_limit, "default_rpm_limit")?;
    let group_ids = dedup_and_cap_ids(&req.group_ids, "group_ids")?;

    let resolved_slug = match req.slug.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => {
            reject_nul_bytes("slug", raw)?;
            if raw.chars().count() > 64 {
                return Err(AppError::bad_request(
                    "INVALID_SLUG",
                    "slug must be at most 64 characters",
                )
                .into());
            }
            raw.to_ascii_lowercase()
        }
        None => {
            let uid = uuid::Uuid::now_v7().simple().to_string();
            format!("team-{}", &uid[..12])
        }
    };

    let mut tx = state
        .db
        .begin()
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    if let Some(dgid) = req.default_group_id {
        let exists: Option<(i64,)> = sqlx::query_as(
            "SELECT id FROM groups WHERE id = $1 AND deleted_at IS NULL AND status = 'active' FOR SHARE",
        )
        .bind(dgid)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;
        if exists.is_none() {
            return Err(AppError::bad_request(
                "GROUP_NOT_FOUND",
                "Target default routing group does not exist or is disabled",
            )
            .into());
        }
    }

    let row = sqlx::query(
        r#"
        INSERT INTO teams (
            name, slug, description, join_policy, inherit_default_quota_on_open_join,
            default_quota_5h, default_quota_1d, default_quota_7d, default_quota_total,
            default_concurrency, default_rpm_limit, default_group_id
        ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)
        RETURNING id
        "#,
    )
    .bind(&team_name)
    .bind(&resolved_slug)
    .bind(&description)
    .bind(join_policy)
    .bind(req.inherit_default_quota_on_open_join)
    .bind(q5)
    .bind(q1)
    .bind(q7)
    .bind(qt)
    .bind(req.default_concurrency.clamp(1, 1000))
    .bind(default_rpm)
    .bind(req.default_group_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| map_pg_unique_or_db(e, "TEAM_ALREADY_EXISTS", "Team name or slug already exists"))?;

    let team_id: i64 = row.get("id");

    if join_policy == "join_code"
        && let Some(ref code) = clean_join_code
    {
        let subkey = derive_hmac_subkey(state.aes_key_ref(), "join_code");
        let hash = hmac_sha256(&subkey, &format!("team_join:{team_id}:{code}"));
        sqlx::query("UPDATE teams SET join_code_hash = $2 WHERE id = $1")
            .bind(team_id)
            .bind(&hash)
            .execute(&mut *tx)
            .await
            .map_err(|e| AppError::Database(e.to_string()))?;
    }

    let mut bind_gids = group_ids;
    if let Some(dgid) = req.default_group_id
        && !bind_gids.contains(&dgid)
    {
        bind_gids.push(dgid);
    }
    if !bind_gids.is_empty() {
        let active_gids: Vec<i64> = sqlx::query_scalar(
            "SELECT id FROM groups WHERE id = ANY($1) AND deleted_at IS NULL AND status = 'active' FOR SHARE",
        )
        .bind(&bind_gids)
        .fetch_all(&mut *tx)
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;
        if !active_gids.is_empty() {
            sqlx::query(
                "INSERT INTO team_groups (team_id, group_id) SELECT $1, UNNEST($2::bigint[]) ON CONFLICT DO NOTHING",
            )
            .bind(team_id)
            .bind(&active_gids)
            .execute(&mut *tx)
            .await
            .map_err(|e| AppError::Database(e.to_string()))?;
        }
    }

    tx.commit()
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    let ip = extract_real_ip_with_peer(&headers, state.cfg.trust_proxy_headers, peer);
    audit_or_warn(
        &state,
        &user,
        "team.create",
        "team",
        Some(&team_id.to_string()),
        json!({ "name": team_name, "join_policy": join_policy, "default_quota_7d": q7 }),
        &ip,
    )
    .await;

    Ok(Json(json!({ "id": team_id })))
}

#[derive(Debug, Deserialize)]
pub struct UpdateTeamReq {
    pub name: Option<String>,
    pub description: Option<String>,
    pub status: Option<String>,
    pub join_policy: Option<String>,
    pub join_code: Option<String>,
    pub inherit_default_quota_on_open_join: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_some")]
    pub default_group_id: Option<Option<i64>>,
    pub group_ids: Option<Vec<i64>>,
    #[serde(default, deserialize_with = "deserialize_some")]
    pub default_quota_5h: Option<Option<Decimal>>,
    #[serde(default, deserialize_with = "deserialize_some")]
    pub default_quota_1d: Option<Option<Decimal>>,
    #[serde(default, deserialize_with = "deserialize_some")]
    pub default_quota_7d: Option<Option<Decimal>>,
    #[serde(default, deserialize_with = "deserialize_some")]
    pub default_quota_total: Option<Option<Decimal>>,
    pub default_concurrency: Option<i32>,
    #[serde(default, deserialize_with = "deserialize_some")]
    pub default_rpm_limit: Option<Option<i32>>,
    #[serde(default)]
    pub sync_existing_members: bool,
}

pub async fn update_team(
    State(state): State<AppState>,
    user: AuthUser,
    OptionalPeerAddr(peer): OptionalPeerAddr,
    headers: HeaderMap,
    AppPath(team_id): AppPath<i64>,
    AppJson(req): AppJson<UpdateTeamReq>,
) -> ApiResult<Json<serde_json::Value>> {
    user.require_admin()?;
    let mut tx = state
        .db
        .begin()
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    // Canonical lock order: teams -> users -> api_keys (R2-021, R2-050)
    let cur = sqlx::query(
        r#"
        SELECT name, description, status, join_policy, join_code_hash,
               inherit_default_quota_on_open_join, default_group_id,
               default_quota_5h, default_quota_1d, default_quota_7d, default_quota_total,
               default_concurrency, default_rpm_limit
        FROM teams
        WHERE id = $1 AND deleted_at IS NULL
        FOR UPDATE
        "#,
    )
    .bind(team_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?
    .ok_or_else(|| AppError::not_found("TEAM_NOT_FOUND", "Team not found"))?;

    let name: String = match req.name.as_deref() {
        Some(n) => validate_text_field("name", n, 1, 100, "INVALID_TEAM_NAME")?,
        None => cur.get("name"),
    };
    let description: String = match req.description.as_deref() {
        Some(d) => validate_text_field("description", d, 0, 500, "INVALID_DESCRIPTION")?,
        None => cur.get("description"),
    };
    let prev_status: String = cur.get("status");
    let status: String = match req.status.as_deref() {
        Some(s @ ("active" | "disabled")) => s.to_string(),
        Some(_) => {
            return Err(
                AppError::bad_request("INVALID_STATUS", "status must be active or disabled").into(),
            );
        }
        None => prev_status.clone(),
    };
    let join_policy = match req.join_policy.as_deref() {
        Some(p @ ("open" | "approval" | "join_code" | "closed")) => p.to_string(),
        Some(_) => {
            return Err(AppError::bad_request(
                "INVALID_JOIN_POLICY",
                "join_policy must be open, approval, join_code, or closed",
            )
            .into());
        }
        None => cur.get("join_policy"),
    };
    let inherit_on_open: bool = req
        .inherit_default_quota_on_open_join
        .unwrap_or_else(|| cur.get("inherit_default_quota_on_open_join"));
    let existing_join_code_hash: Option<Vec<u8>> = cur.get("join_code_hash");
    let next_join_code_hash: Option<Vec<u8>> = if join_policy == "join_code" {
        if let Some(raw) = req.join_code.as_deref().filter(|s| !s.trim().is_empty()) {
            let code = validate_text_field("join_code", raw, 4, 64, "INVALID_JOIN_CODE")?;
            let subkey = derive_hmac_subkey(state.aes_key_ref(), "join_code");
            Some(hmac_sha256(&subkey, &format!("team_join:{team_id}:{code}")))
        } else if existing_join_code_hash.is_some() {
            existing_join_code_hash
        } else {
            return Err(AppError::bad_request(
                "JOIN_CODE_REQUIRED",
                "A join_code of 4-64 characters is required when join_policy is 'join_code'",
            )
            .into());
        }
    } else {
        None
    };

    let deduped_group_ids = match &req.group_ids {
        Some(gids) => Some(dedup_and_cap_ids(gids, "group_ids")?),
        None => None,
    };
    let prev_default_group_id: Option<i64> = cur.get("default_group_id");
    let default_group_id: Option<i64> = match req.default_group_id {
        Some(v) => v,
        None => match (&deduped_group_ids, prev_default_group_id) {
            (Some(gids), Some(prev)) if !gids.contains(&prev) => None,
            _ => prev_default_group_id,
        },
    };
    if let Some(gid) = default_group_id {
        let exists: Option<(i64,)> = sqlx::query_as(
            "SELECT id FROM groups WHERE id = $1 AND deleted_at IS NULL AND status = 'active' FOR SHARE",
        )
        .bind(gid)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;
        if exists.is_none() {
            return Err(AppError::bad_request(
                "GROUP_NOT_FOUND",
                "Target default routing group does not exist or is disabled",
            )
            .into());
        }
    }

    let q5 = match req.default_quota_5h {
        Some(v) => validate_quota_limit(v)?,
        None => cur.get("default_quota_5h"),
    };
    let q1 = match req.default_quota_1d {
        Some(v) => validate_quota_limit(v)?,
        None => cur.get("default_quota_1d"),
    };
    let q7 = match req.default_quota_7d {
        Some(v) => validate_quota_limit(v)?,
        None => cur.get("default_quota_7d"),
    };
    let qt = match req.default_quota_total {
        Some(v) => validate_quota_limit(v)?,
        None => cur.get("default_quota_total"),
    };
    let conc = req
        .default_concurrency
        .map(|v| v.clamp(1, 1000))
        .unwrap_or_else(|| cur.get("default_concurrency"));
    let rpm = match req.default_rpm_limit {
        Some(v) => validate_positive_rpm(v, "default_rpm_limit")?,
        None => cur.get("default_rpm_limit"),
    };

    sqlx::query(
        r#"
        UPDATE teams SET
            name = $2,
            description = $3,
            status = $4,
            join_policy = $5,
            join_code_hash = $6,
            inherit_default_quota_on_open_join = $7,
            default_group_id = $8,
            default_quota_5h = $9,
            default_quota_1d = $10,
            default_quota_7d = $11,
            default_quota_total = $12,
            default_concurrency = $13,
            default_rpm_limit = $14,
            updated_at = now()
        WHERE id = $1 AND deleted_at IS NULL
        "#,
    )
    .bind(team_id)
    .bind(&name)
    .bind(&description)
    .bind(&status)
    .bind(&join_policy)
    .bind(&next_join_code_hash)
    .bind(inherit_on_open)
    .bind(default_group_id)
    .bind(q5)
    .bind(q1)
    .bind(q7)
    .bind(qt)
    .bind(conc)
    .bind(rpm)
    .execute(&mut *tx)
    .await
    .map_err(|e| map_pg_unique_or_db(e, "TEAM_ALREADY_EXISTS", "Team name already exists"))?;

    let status_changed = prev_status != status;
    let group_changed = prev_default_group_id != default_group_id || deduped_group_ids.is_some();
    if let Some(ref gids) = deduped_group_ids {
        sqlx::query("DELETE FROM team_groups WHERE team_id = $1")
            .bind(team_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| AppError::Database(e.to_string()))?;
        if !gids.is_empty() {
            let active_gids: Vec<i64> = sqlx::query_scalar(
                "SELECT id FROM groups WHERE id = ANY($1) AND deleted_at IS NULL AND status = 'active' FOR SHARE",
            )
            .bind(gids)
            .fetch_all(&mut *tx)
            .await
            .map_err(|e| AppError::Database(e.to_string()))?;
            if !active_gids.is_empty() {
                sqlx::query(
                    "INSERT INTO team_groups (team_id, group_id) SELECT $1, UNNEST($2::bigint[]) ON CONFLICT DO NOTHING",
                )
                .bind(team_id)
                .bind(&active_gids)
                .execute(&mut *tx)
                .await
                .map_err(|e| AppError::Database(e.to_string()))?;
            }
        }
    } else if group_changed
        && let Some(prev_gid) = prev_default_group_id
    {
        sqlx::query("DELETE FROM team_groups WHERE team_id = $1 AND group_id = $2")
            .bind(team_id)
            .bind(prev_gid)
            .execute(&mut *tx)
            .await
            .map_err(|e| AppError::Database(e.to_string()))?;
    }
    if let Some(gid) = default_group_id {
        sqlx::query(
            "INSERT INTO team_groups (team_id, group_id) SELECT $1, id FROM groups WHERE id = $2 AND deleted_at IS NULL AND status = 'active' ON CONFLICT DO NOTHING",
        )
        .bind(team_id)
        .bind(gid)
        .execute(&mut *tx)
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;
    }

    // Lock order: `users` BEFORE `api_keys` (R2-050).
    // Sync all 6 quota dimensions when requested so `quota_customized` is never cleared inconsistently (R2-001, R2-251).
    let mut synced_member_ids: Vec<i64> = Vec::new();
    if req.sync_existing_members {
        let rows = sqlx::query(
            r#"
            UPDATE users u SET
                quota_limit_5h = $2,
                quota_limit_1d = $3,
                quota_limit_7d = $4,
                quota_limit_total = $5,
                concurrency_limit = $6,
                rpm_limit = $7,
                quota_customized = FALSE,
                initial_zero_lifted = TRUE,
                updated_at = now()
            FROM team_members tm
            WHERE tm.user_id = u.id
              AND tm.team_id = $1
              AND tm.join_status = 'active'
              AND u.role != 'admin'
              AND u.deleted_at IS NULL
            RETURNING u.id
            "#,
        )
        .bind(team_id)
        .bind(q5)
        .bind(q1)
        .bind(q7)
        .bind(qt)
        .bind(conc)
        .bind(rpm)
        .fetch_all(&mut *tx)
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;
        for r in rows {
            synced_member_ids.push(r.get::<i64, _>("id"));
        }
    }

    if group_changed {
        sqlx::query(
            r#"
            UPDATE api_keys k
            SET status = 'disabled', updated_at = now()
            FROM team_members tm
            JOIN users u ON u.id = tm.user_id
            WHERE tm.team_id = $1
              AND k.user_id = tm.user_id
              AND u.role != 'admin'
              AND k.deleted_at IS NULL
              AND k.status = 'active'
              AND k.group_id NOT IN (
                  SELECT group_id FROM team_groups WHERE team_id = $1
                  UNION
                  SELECT default_group_id FROM teams WHERE id = $1 AND default_group_id IS NOT NULL
              )
            "#,
        )
        .bind(team_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;
    }

    tx.commit()
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    for uid in &synced_member_ids {
        state.sync_user_quota_decimals_in_place(*uid, q5, q1, q7, qt).await;
    }
    if !synced_member_ids.is_empty() || group_changed || status_changed {
        state.caches.invalidate_all_auth();
        state
            .publish_invalidation_cluster(&InvalidationEvent::AuthAll)
            .await;
    }

    let ip = extract_real_ip_with_peer(&headers, state.cfg.trust_proxy_headers, peer);
    audit_or_warn(
        &state,
        &user,
        "team.update",
        "team",
        Some(&team_id.to_string()),
        json!({
            "status": status,
            "join_policy": join_policy,
            "default_quota_5h": q5,
            "default_quota_1d": q1,
            "default_quota_7d": q7,
            "default_quota_total": qt,
            "default_concurrency": conc,
            "default_rpm_limit": rpm,
            "sync_existing_members": req.sync_existing_members,
            "synced_member_count": synced_member_ids.len(),
        }),
        &ip,
    )
    .await;

    Ok(Json(json!({
        "updated": true,
        "synced_member_count": synced_member_ids.len(),
    })))
}

pub async fn delete_team(
    State(state): State<AppState>,
    user: AuthUser,
    OptionalPeerAddr(peer): OptionalPeerAddr,
    headers: HeaderMap,
    AppPath(team_id): AppPath<i64>,
) -> ApiResult<Json<serde_json::Value>> {
    user.require_admin()?;
    let mut tx = state
        .db
        .begin()
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    // Canonical lock order: teams -> users -> api_keys (R2-021, R2-050); clear default_group_id (R2-018)
    let res = sqlx::query(
        "UPDATE teams SET deleted_at = now(), status = 'disabled', default_group_id = NULL, updated_at = now() WHERE id = $1 AND deleted_at IS NULL",
    )
    .bind(team_id)
    .execute(&mut *tx)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;
    if res.rows_affected() == 0 {
        return Err(AppError::not_found("TEAM_NOT_FOUND", "Team not found").into());
    }

    // Release active/pending members BEFORE touching api_keys, strictly preserving `disabled` status
    sqlx::query(
        r#"
        UPDATE users u
        SET status = CASE
                WHEN u.status = 'disabled' THEN 'disabled'
                WHEN u.role = 'member' THEN 'pending_team'
                ELSE u.status
            END,
            token_version = CASE
                WHEN u.status <> 'disabled' AND u.role = 'member' THEN u.token_version + 1
                ELSE u.token_version
            END,
            updated_at = now()
        FROM team_members tm
        WHERE tm.user_id = u.id
          AND tm.team_id = $1
          AND u.deleted_at IS NULL
          AND u.status <> 'disabled'
        "#,
    )
    .bind(team_id)
    .execute(&mut *tx)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;

    let disabled_keys = sqlx::query(
        r#"
        UPDATE api_keys k
        SET status = 'disabled', updated_at = now()
        FROM team_members tm
        JOIN users u ON u.id = tm.user_id
        WHERE tm.team_id = $1
          AND k.user_id = tm.user_id
          AND u.role != 'admin'
          AND k.deleted_at IS NULL
          AND k.status = 'active'
        "#,
    )
    .bind(team_id)
    .execute(&mut *tx)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?
    .rows_affected();

    sqlx::query("DELETE FROM team_members WHERE team_id = $1")
        .bind(team_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    sqlx::query("DELETE FROM team_groups WHERE team_id = $1")
        .bind(team_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    tx.commit()
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    state.caches.invalidate_all_auth();
    state
        .publish_invalidation_cluster(&InvalidationEvent::AuthAll)
        .await;

    let ip = extract_real_ip_with_peer(&headers, state.cfg.trust_proxy_headers, peer);
    audit_or_warn(
        &state,
        &user,
        "team.delete",
        "team",
        Some(&team_id.to_string()),
        json!({ "team_id": team_id, "disabled_keys": disabled_keys }),
        &ip,
    )
    .await;
    Ok(Json(json!({ "deleted": true, "disabled_keys": disabled_keys })))
}

#[derive(Debug, Deserialize)]
pub struct SetTeamRoleReq {
    pub team_role: String, // "member" | "tl"
}

pub async fn set_team_member_role(
    State(state): State<AppState>,
    user: AuthUser,
    OptionalPeerAddr(peer): OptionalPeerAddr,
    headers: HeaderMap,
    AppPath((team_id, member_user_id)): AppPath<(i64, i64)>,
    AppJson(req): AppJson<SetTeamRoleReq>,
) -> ApiResult<Json<serde_json::Value>> {
    user.require_admin()?;
    if req.team_role != "member" && req.team_role != "tl" {
        return Err(
            AppError::bad_request("INVALID_TEAM_ROLE", "team_role must be 'member' or 'tl'").into(),
        );
    }
    // Only allow assigning TL/member role on active membership of an active, non-deleted user & team (R2-025)
    let res = sqlx::query(
        r#"
        UPDATE team_members tm
        SET team_role = $3
        FROM teams t, users u
        WHERE tm.team_id = $1
          AND tm.user_id = $2
          AND tm.join_status = 'active'
          AND t.id = tm.team_id AND t.deleted_at IS NULL
          AND u.id = tm.user_id AND u.deleted_at IS NULL AND u.status = 'active'
        "#,
    )
    .bind(team_id)
    .bind(member_user_id)
    .bind(&req.team_role)
    .execute(&state.db)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;
    if res.rows_affected() == 0 {
        return Err(AppError::not_found(
            "MEMBER_NOT_FOUND",
            "Active member not found in this team",
        )
        .into());
    }
    let ip = extract_real_ip_with_peer(&headers, state.cfg.trust_proxy_headers, peer);
    audit_or_warn(
        &state,
        &user,
        "team.set_member_role",
        "team_member",
        Some(&format!("{team_id}:{member_user_id}")),
        json!({ "team_role": req.team_role }),
        &ip,
    )
    .await;
    Ok(Json(json!({ "updated": true, "team_role": req.team_role })))
}

pub async fn approve_team_member(
    State(state): State<AppState>,
    user: AuthUser,
    OptionalPeerAddr(peer): OptionalPeerAddr,
    headers: HeaderMap,
    AppPath((team_id, member_user_id)): AppPath<(i64, i64)>,
) -> ApiResult<Json<serde_json::Value>> {
    user.require_admin()?;
    let mut tx = state
        .db
        .begin()
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    // Canonical lock order: teams -> users; require team active (R2-020, R2-251)
    let t = sqlx::query(
        r#"
        SELECT status, default_quota_5h, default_quota_1d, default_quota_7d, default_quota_total,
               default_concurrency, default_rpm_limit
        FROM teams
        WHERE id = $1 AND deleted_at IS NULL
        FOR SHARE
        "#,
    )
    .bind(team_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?
    .ok_or_else(|| AppError::not_found("TEAM_NOT_FOUND", "Team not found"))?;

    let team_status: String = t.get("status");
    if team_status != "active" {
        return Err(AppError::conflict(
            "TEAM_DISABLED",
            "Cannot approve members into a disabled team",
        )
        .into());
    }

    let user_row = sqlx::query(
        "SELECT role, status, quota_customized FROM users WHERE id = $1 AND deleted_at IS NULL FOR UPDATE",
    )
    .bind(member_user_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?
    .ok_or_else(|| AppError::not_found("USER_NOT_FOUND", "User not found"))?;

    let target_role: String = user_row.get("role");
    let target_status: String = user_row.get("status");
    let quota_customized: bool = user_row.get("quota_customized");
    if target_status == "disabled" {
        return Err(AppError::conflict(
            "USER_DISABLED",
            "Cannot approve a disabled user into a team",
        )
        .into());
    }

    // Strict pending-only transition (R2-025)
    let res = sqlx::query(
        "UPDATE team_members SET join_status = 'active' WHERE team_id = $1 AND user_id = $2 AND join_status = 'pending'",
    )
    .bind(team_id)
    .bind(member_user_id)
    .execute(&mut *tx)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;
    if res.rows_affected() == 0 {
        return Err(AppError::not_found("MEMBER_NOT_FOUND", "Pending membership not found").into());
    }

    let q5: Option<Decimal> = t.get("default_quota_5h");
    let q1: Option<Decimal> = t.get("default_quota_1d");
    let q7: Option<Decimal> = t.get("default_quota_7d");
    let qt: Option<Decimal> = t.get("default_quota_total");
    let conc: i32 = t.get("default_concurrency");
    let rpm: Option<i32> = t.get("default_rpm_limit");

    let updated_row = if target_role != "admin" && !quota_customized {
        sqlx::query(
            r#"
            UPDATE users SET
                status = CASE WHEN status = 'pending_team' THEN 'active' ELSE status END,
                quota_limit_5h = $2,
                quota_limit_1d = $3,
                quota_limit_7d = $4,
                quota_limit_total = $5,
                concurrency_limit = $6,
                rpm_limit = $7,
                initial_zero_lifted = TRUE,
                updated_at = now()
            WHERE id = $1 AND status <> 'disabled' AND role != 'admin'
            RETURNING quota_limit_5h, quota_limit_1d, quota_limit_7d, quota_limit_total
            "#,
        )
        .bind(member_user_id)
        .bind(q5)
        .bind(q1)
        .bind(q7)
        .bind(qt)
        .bind(conc)
        .bind(rpm)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| AppError::Database(e.to_string()))?
    } else {
        sqlx::query(
            r#"
            UPDATE users SET
                status = CASE WHEN status = 'pending_team' THEN 'active' ELSE status END,
                initial_zero_lifted = TRUE,
                updated_at = now()
            WHERE id = $1 AND status <> 'disabled'
            "#,
        )
        .bind(member_user_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;
        None
    };

    tx.commit()
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    if let Some(ur) = updated_row {
        state
            .sync_user_quota_decimals_in_place(
                member_user_id,
                ur.get("quota_limit_5h"),
                ur.get("quota_limit_1d"),
                ur.get("quota_limit_7d"),
                ur.get("quota_limit_total"),
            )
            .await;
    }
    state.caches.invalidate_all_auth();
    state
        .publish_invalidation_cluster(&InvalidationEvent::AuthAll)
        .await;

    let ip = extract_real_ip_with_peer(&headers, state.cfg.trust_proxy_headers, peer);
    audit_or_warn(
        &state,
        &user,
        "team.approve_member",
        "user",
        Some(&member_user_id.to_string()),
        json!({ "team_id": team_id }),
        &ip,
    )
    .await;

    Ok(Json(json!({ "approved": true })))
}

#[derive(Debug, Deserialize)]
pub struct SetSystemRoleReq {
    pub role: String,
}

/// Promote a user to super-admin or demote an admin back to regular member.
/// Safeguards: cannot demote yourself, cannot demote the last active super-admin,
/// bumps `token_version` and converges unlimited admin quotas on demotion (R2-015, R2-019, R2-248).
pub async fn set_user_system_role(
    State(state): State<AppState>,
    user: AuthUser,
    OptionalPeerAddr(peer): OptionalPeerAddr,
    headers: HeaderMap,
    AppPath(target_user_id): AppPath<i64>,
    AppJson(req): AppJson<SetSystemRoleReq>,
) -> ApiResult<Json<serde_json::Value>> {
    user.require_admin()?;
    let next_role = req.role.trim();
    if next_role != "admin" && next_role != "member" {
        return Err(AppError::bad_request(
            "INVALID_ROLE",
            "Role must be 'admin' or 'member'",
        )
        .into());
    }
    if target_user_id == user.user_id && next_role != "admin" {
        return Err(AppError::conflict(
            "CANNOT_DEMOTE_SELF",
            "You cannot revoke your own administrator role",
        )
        .into());
    }

    let mut tx = state
        .db
        .begin()
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(LAST_ADMIN_ADVISORY_LOCK_KEY)
        .execute(&mut *tx)
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    let row = sqlx::query(
        "SELECT email, role, status, quota_customized FROM users WHERE id = $1 AND deleted_at IS NULL FOR UPDATE",
    )
    .bind(target_user_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;

    let Some(r) = row else {
        return Err(AppError::not_found("USER_NOT_FOUND", "User not found").into());
    };
    let target_email: String = r.get("email");
    let old_role: String = r.get("role");
    let current_status: String = r.get("status");
    let quota_customized: bool = r.get("quota_customized");

    if next_role == "admin" && current_status == "disabled" {
        return Err(AppError::conflict(
            "USER_DISABLED",
            "Cannot promote a disabled user to administrator",
        )
        .into());
    }

    // Only enforce last-admin protection when demoting an ACTIVE admin (R2-019)
    if old_role == "admin" && current_status == "active" && next_role != "admin" {
        let (active_admins,): (i64,) = sqlx::query_as(
            "SELECT COUNT(*)::bigint FROM users WHERE role = 'admin' AND status = 'active' AND deleted_at IS NULL",
        )
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;
        if active_admins <= 1 {
            return Err(AppError::conflict(
                "LAST_ADMIN_REQUIRED",
                "Cannot demote the last active administrator",
            )
            .into());
        }
    }

    let active_team = if next_role != "admin" {
        sqlx::query(
            r#"
            SELECT t.default_quota_5h, t.default_quota_1d, t.default_quota_7d,
                   t.default_quota_total, t.default_concurrency, t.default_rpm_limit
            FROM team_members tm
            JOIN teams t ON t.id = tm.team_id AND t.deleted_at IS NULL AND t.status = 'active'
            WHERE tm.user_id = $1 AND tm.join_status = 'active'
            LIMIT 1
            "#,
        )
        .bind(target_user_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| AppError::Database(e.to_string()))?
    } else {
        None
    };
    let has_active_team = next_role == "admin" || active_team.is_some();

    let next_status = if next_role == "admin" && current_status == "pending_team" {
        "active"
    } else if next_role != "admin" && current_status == "active" && !has_active_team {
        "pending_team"
    } else {
        current_status.as_str()
    };

    let demoting = old_role == "admin" && next_role != "admin";
    type QuotaTuple = (Option<Decimal>, Option<Decimal>, Option<Decimal>, Option<Decimal>);
    let mut synced_limits: Option<QuotaTuple> = None;

    if demoting && !quota_customized {
        // Converge demoted admin's unlimited NULL quota & 100 concurrency to team defaults or safe $0/5 (R2-248)
        let (q5, q1, q7, qt, conc, rpm) = match &active_team {
            Some(td) => (
                td.get::<Option<Decimal>, _>("default_quota_5h"),
                td.get::<Option<Decimal>, _>("default_quota_1d"),
                td.get::<Option<Decimal>, _>("default_quota_7d"),
                td.get::<Option<Decimal>, _>("default_quota_total"),
                td.get::<i32, _>("default_concurrency"),
                td.get::<Option<i32>, _>("default_rpm_limit"),
            ),
            None => (None, None, Some(Decimal::ZERO), None, 5i32, None),
        };
        sqlx::query(
            r#"
            UPDATE users
            SET role = $2,
                status = $3,
                quota_limit_5h = $4,
                quota_limit_1d = $5,
                quota_limit_7d = $6,
                quota_limit_total = $7,
                concurrency_limit = $8,
                rpm_limit = $9,
                token_version = token_version + 1,
                updated_at = now()
            WHERE id = $1 AND deleted_at IS NULL
            "#,
        )
        .bind(target_user_id)
        .bind(next_role)
        .bind(next_status)
        .bind(q5)
        .bind(q1)
        .bind(q7)
        .bind(qt)
        .bind(conc)
        .bind(rpm)
        .execute(&mut *tx)
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;
        synced_limits = Some((q5, q1, q7, qt));
    } else {
        sqlx::query(
            r#"
            UPDATE users
            SET role = $2,
                status = $3,
                token_version = CASE WHEN $4 THEN token_version + 1 ELSE token_version END,
                updated_at = now()
            WHERE id = $1 AND deleted_at IS NULL
            "#,
        )
        .bind(target_user_id)
        .bind(next_role)
        .bind(next_status)
        .bind(demoting)
        .execute(&mut *tx)
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;
    }

    if demoting {
        sqlx::query(
            r#"
            UPDATE api_keys k
            SET status = 'disabled', updated_at = now()
            WHERE k.user_id = $1
              AND k.deleted_at IS NULL
              AND k.status = 'active'
              AND NOT EXISTS (
                  SELECT 1
                  FROM team_members tm
                  JOIN teams t ON t.id = tm.team_id AND t.deleted_at IS NULL AND t.status = 'active'
                  WHERE tm.user_id = $1
                    AND tm.join_status = 'active'
                    AND (
                        t.default_group_id = k.group_id
                        OR EXISTS (SELECT 1 FROM team_groups tg WHERE tg.team_id = tm.team_id AND tg.group_id = k.group_id)
                    )
              )
            "#,
        )
        .bind(target_user_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;
    }

    tx.commit()
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    if let Some((q5, q1, q7, qt)) = synced_limits {
        state
            .sync_user_quota_decimals_in_place(target_user_id, q5, q1, q7, qt)
            .await;
    }

    state.caches.invalidate_all_auth();
    state
        .publish_invalidation_cluster(&InvalidationEvent::AuthAll)
        .await;

    let ip = extract_real_ip_with_peer(&headers, state.cfg.trust_proxy_headers, peer);
    audit_or_warn(
        &state,
        &user,
        "user.role_update",
        "user",
        Some(&target_user_id.to_string()),
        json!({
            "target_email": target_email,
            "old_role": old_role,
            "new_role": next_role,
            "next_status": next_status,
        }),
        &ip,
    )
    .await;

    Ok(Json(json!({ "updated": true, "role": next_role })))
}

// =============================================================================
// Users, Quotas (In-Place Lua + Atomic Reset Fence), Team Reassignment
// =============================================================================

pub async fn list_users(
    State(state): State<AppState>,
    user: AuthUser,
) -> ApiResult<Json<serde_json::Value>> {
    user.require_admin()?;
    let rows = sqlx::query(
        r#"
        SELECT u.id, u.email, u.username, u.role, u.status,
               u.quota_limit_5h, u.quota_limit_1d, u.quota_limit_7d, u.quota_limit_total,
               u.usage_5h, u.usage_1d, u.usage_7d, u.usage_total,
               u.window_5h_start, u.window_1d_start, u.window_7d_start,
               u.concurrency_limit, u.rpm_limit, u.notes, u.last_active_at, u.created_at,
               tm.team_id, tm.team_role, tm.join_status, t.name AS team_name
        FROM users u
        LEFT JOIN team_members tm ON tm.user_id = u.id
        LEFT JOIN teams t ON t.id = tm.team_id AND t.deleted_at IS NULL
        WHERE u.deleted_at IS NULL
        ORDER BY u.id ASC
        LIMIT 1000
        "#,
    )
    .fetch_all(&state.db)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;

    let now = Utc::now();
    let day_start = business_day_midnight_epoch(now, state.cfg.timezone);
    let week_start = business_week_monday_midnight_epoch(now, state.cfg.timezone);

    let items: Vec<serde_json::Value> = rows
        .into_iter()
        .map(|r| {
            let w5: Option<DateTime<Utc>> = r.get("window_5h_start");
            let w1: Option<DateTime<Utc>> = r.get("window_1d_start");
            let w7: Option<DateTime<Utc>> = r.get("window_7d_start");
            json!({
                "id": r.get::<i64, _>("id"),
                "email": r.get::<String, _>("email"),
                "username": r.get::<String, _>("username"),
                "role": r.get::<String, _>("role"),
                "status": r.get::<String, _>("status"),
                "team_id": r.get::<Option<i64>, _>("team_id"),
                "team_name": r.get::<Option<String>, _>("team_name"),
                "team_role": r.get::<Option<String>, _>("team_role"),
                "join_status": r.get::<Option<String>, _>("join_status"),
                "concurrency_limit": r.get::<i32, _>("concurrency_limit"),
                "rpm_limit": r.get::<Option<i32>, _>("rpm_limit"),
                "quota_limit_5h": r.get::<Option<Decimal>, _>("quota_limit_5h"),
                "quota_limit_1d": r.get::<Option<Decimal>, _>("quota_limit_1d"),
                "quota_limit_7d": r.get::<Option<Decimal>, _>("quota_limit_7d"),
                "quota_limit_total": r.get::<Option<Decimal>, _>("quota_limit_total"),
                "usage_5h": effective_rolling_5h_usage(r.get::<Decimal, _>("usage_5h"), w5, now),
                "usage_1d": effective_calendar_usage(r.get::<Decimal, _>("usage_1d"), w1, day_start),
                "usage_7d": effective_calendar_usage(r.get::<Decimal, _>("usage_7d"), w7, week_start),
                "usage_total": r.get::<Decimal, _>("usage_total"),
                "notes": r.get::<String, _>("notes"),
                "last_active_at": r.get::<Option<DateTime<Utc>>, _>("last_active_at"),
                "created_at": r.get::<DateTime<Utc>, _>("created_at"),
            })
        })
        .collect();
    Ok(Json(json!({ "users": items })))
}

fn deserialize_some<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    T: serde::Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    serde::Deserialize::deserialize(deserializer).map(Some)
}

#[derive(Debug, Deserialize)]
pub struct UpdateUserQuotaReq {
    #[serde(default, deserialize_with = "deserialize_some")]
    pub quota_limit_5h: Option<Option<Decimal>>,
    #[serde(default, deserialize_with = "deserialize_some")]
    pub quota_limit_1d: Option<Option<Decimal>>,
    #[serde(default, deserialize_with = "deserialize_some")]
    pub quota_limit_7d: Option<Option<Decimal>>,
    #[serde(default, deserialize_with = "deserialize_some")]
    pub quota_limit_total: Option<Option<Decimal>>,
    pub concurrency_limit: Option<i32>,
    #[serde(default, deserialize_with = "deserialize_some")]
    pub rpm_limit: Option<Option<i32>>,
    pub status: Option<String>,
    pub notes: Option<String>,
}

/// Update user quota limits & concurrency WITHOUT deleting the Redis usage hash!
/// Uses tri-state patch semantics so omitted fields are preserved and NEVER silently wiped to NULL.
pub async fn update_user_quota(
    State(state): State<AppState>,
    user: AuthUser,
    OptionalPeerAddr(peer): OptionalPeerAddr,
    headers: HeaderMap,
    AppPath(target_user_id): AppPath<i64>,
    AppJson(req): AppJson<UpdateUserQuotaReq>,
) -> ApiResult<Json<serde_json::Value>> {
    user.require_admin()?;

    if let Some(ref st) = req.status
        && !matches!(st.as_str(), "active" | "pending_team" | "disabled")
    {
        return Err(AppError::bad_request(
            "INVALID_STATUS",
            "status must be active, pending_team, or disabled",
        )
        .into());
    }
    let clean_notes = match req.notes.as_deref() {
        Some(n) => Some(validate_text_field("notes", n, 0, 1000, "INVALID_NOTES")?),
        None => None,
    };

    let mut tx = state
        .db
        .begin()
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    if req.status.is_some() {
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(LAST_ADMIN_ADVISORY_LOCK_KEY)
            .execute(&mut *tx)
            .await
            .map_err(|e| AppError::Database(e.to_string()))?;
    }

    let cur = sqlx::query(
        r#"
        SELECT role, status, quota_limit_5h, quota_limit_1d, quota_limit_7d, quota_limit_total, rpm_limit
        FROM users
        WHERE id = $1 AND deleted_at IS NULL
        FOR UPDATE
        "#,
    )
    .bind(target_user_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?
    .ok_or_else(|| AppError::not_found("USER_NOT_FOUND", "User not found"))?;

    let target_role: String = cur.get("role");
    let current_status: String = cur.get("status");
    if let Some(ref next_status) = req.status {
        if target_role == "admin" && next_status == "pending_team" {
            return Err(AppError::bad_request(
                "INVALID_ADMIN_STATUS",
                "Administrators cannot be placed in pending_team status",
            )
            .into());
        }
        if target_role == "admin" && next_status != "active" {
            if target_user_id == user.user_id {
                return Err(AppError::conflict(
                    "CANNOT_DISABLE_SELF",
                    "You cannot disable or deactivate your own administrator account",
                )
                .into());
            }
            if current_status == "active" {
                let (active_admins,): (i64,) = sqlx::query_as(
                    "SELECT COUNT(*)::bigint FROM users WHERE role = 'admin' AND status = 'active' AND deleted_at IS NULL",
                )
                .fetch_one(&mut *tx)
                .await
                .map_err(|e| AppError::Database(e.to_string()))?;
                if active_admins <= 1 {
                    return Err(AppError::conflict(
                        "LAST_ADMIN_REQUIRED",
                        "Cannot disable the last active administrator",
                    )
                    .into());
                }
            }
        }
        // Non-admin transitioning to `active` must have an active membership in an active team (R2-244)
        if target_role != "admin" && next_status == "active" && current_status != "active" {
            let has_active_team: i64 = sqlx::query_scalar(
                r#"
                SELECT COUNT(*)::bigint
                FROM team_members tm
                JOIN teams t ON t.id = tm.team_id AND t.deleted_at IS NULL AND t.status = 'active'
                WHERE tm.user_id = $1 AND tm.join_status = 'active'
                "#,
            )
            .bind(target_user_id)
            .fetch_one(&mut *tx)
            .await
            .map_err(|e| AppError::Database(e.to_string()))?;
            if has_active_team == 0 {
                return Err(AppError::conflict(
                    "NO_ACTIVE_TEAM",
                    "Cannot set a member to active without an active team membership; assign a team instead",
                )
                .into());
            }
        }
    }

    let q5 = match req.quota_limit_5h {
        Some(v) => validate_quota_limit(v)?,
        None => cur.get("quota_limit_5h"),
    };
    let q1 = match req.quota_limit_1d {
        Some(v) => validate_quota_limit(v)?,
        None => cur.get("quota_limit_1d"),
    };
    let q7 = match req.quota_limit_7d {
        Some(v) => validate_quota_limit(v)?,
        None => cur.get("quota_limit_7d"),
    };
    let qt = match req.quota_limit_total {
        Some(v) => validate_quota_limit(v)?,
        None => cur.get("quota_limit_total"),
    };
    let rpm = match req.rpm_limit {
        Some(v) => validate_positive_rpm(v, "rpm_limit")?,
        None => cur.get("rpm_limit"),
    };

    let touched_quota = req.quota_limit_5h.is_some()
        || req.quota_limit_1d.is_some()
        || req.quota_limit_7d.is_some()
        || req.quota_limit_total.is_some()
        || req.concurrency_limit.is_some()
        || req.rpm_limit.is_some();
    let bump_token_version = matches!(req.status.as_deref(), Some("disabled" | "pending_team"));

    sqlx::query(
        r#"
        UPDATE users SET
            quota_limit_5h = $2,
            quota_limit_1d = $3,
            quota_limit_7d = $4,
            quota_limit_total = $5,
            concurrency_limit = COALESCE($6, concurrency_limit),
            rpm_limit = $7,
            status = COALESCE($8, status),
            notes = COALESCE($9, notes),
            quota_customized = CASE WHEN $10 THEN TRUE ELSE quota_customized END,
            token_version = CASE WHEN $11 THEN token_version + 1 ELSE token_version END,
            updated_at = now()
        WHERE id = $1 AND deleted_at IS NULL
        "#,
    )
    .bind(target_user_id)
    .bind(q5)
    .bind(q1)
    .bind(q7)
    .bind(qt)
    .bind(req.concurrency_limit.map(|v| v.clamp(1, 1000)))
    .bind(rpm)
    .bind(&req.status)
    .bind(&clean_notes)
    .bind(touched_quota)
    .bind(bump_token_version)
    .execute(&mut *tx)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;

    // Atomic state transition when placing a non-admin into `pending_team` (R2-244):
    // clear stale team_members & disable active keys so user is not deadlocked on join_team.
    if target_role != "admin" && req.status.as_deref() == Some("pending_team") {
        sqlx::query("DELETE FROM team_members WHERE user_id = $1")
            .bind(target_user_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| AppError::Database(e.to_string()))?;
        sqlx::query(
            "UPDATE api_keys SET status = 'disabled', updated_at = now() WHERE user_id = $1 AND deleted_at IS NULL AND status = 'active'",
        )
        .bind(target_user_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;
    }

    tx.commit()
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    state
        .sync_user_quota_decimals_in_place(target_user_id, q5, q1, q7, qt)
        .await;

    state.caches.invalidate_all_auth();
    state
        .publish_invalidation_cluster(&InvalidationEvent::AuthAll)
        .await;

    let ip = extract_real_ip_with_peer(&headers, state.cfg.trust_proxy_headers, peer);
    audit_or_warn(
        &state,
        &user,
        "user.update_quota",
        "user",
        Some(&target_user_id.to_string()),
        json!({
            "q5": q5,
            "q1": q1,
            "q7": q7,
            "qt": qt,
            "concurrency": req.concurrency_limit,
            "rpm_limit": rpm,
            "status": req.status,
        }),
        &ip,
    )
    .await;

    Ok(Json(json!({ "updated": true })))
}

/// Atomic one-click user quota window reset with `quota_reset_at = NOW()` ABA fence!
pub async fn reset_user_quota(
    State(state): State<AppState>,
    user: AuthUser,
    OptionalPeerAddr(peer): OptionalPeerAddr,
    headers: HeaderMap,
    AppPath(target_user_id): AppPath<i64>,
) -> ApiResult<Json<serde_json::Value>> {
    user.require_admin()?;
    let qlock = state.caches.quota_lock(QuotaEntityKey::User(target_user_id));
    let _guard = qlock.write().await;
    state.batcher.flush_now().await?;

    let res = sqlx::query(
        r#"
        UPDATE users SET
            usage_5h = 0, usage_1d = 0, usage_7d = 0,
            window_5h_start = NULL, window_1d_start = NULL, window_7d_start = NULL,
            quota_reset_at = now(),
            updated_at = now()
        WHERE id = $1 AND deleted_at IS NULL
        "#,
    )
    .bind(target_user_id)
    .execute(&state.db)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;
    if res.rows_affected() == 0 {
        return Err(AppError::not_found("USER_NOT_FOUND", "User not found").into());
    }

    delete_user_quota_cache(&state.redis, target_user_id).await?;
    drop(_guard);
    state.caches.invalidate_all_auth();
    state
        .publish_invalidation_cluster(&InvalidationEvent::AuthAll)
        .await;

    let ip = extract_real_ip_with_peer(&headers, state.cfg.trust_proxy_headers, peer);
    audit_or_warn(
        &state,
        &user,
        "user.reset_quota",
        "user",
        Some(&target_user_id.to_string()),
        json!({}),
        &ip,
    )
    .await;

    Ok(Json(json!({ "reset": true })))
}

#[derive(Debug, Deserialize)]
pub struct ReassignUserTeamReq {
    pub team_id: Option<i64>,
    #[serde(default = "default_member_role")]
    pub team_role: String,
    #[serde(default)]
    pub migrate_keys_to_default_group: bool,
}

fn default_member_role() -> String {
    "member".to_string()
}

/// Reassign or remove a user's team. Atomically disables (or migrates if requested)
/// any existing API keys bound to pools not belonging to the new team and evicts auth caches!
pub async fn reassign_user_team(
    State(state): State<AppState>,
    user: AuthUser,
    OptionalPeerAddr(peer): OptionalPeerAddr,
    headers: HeaderMap,
    AppPath(target_user_id): AppPath<i64>,
    AppJson(req): AppJson<ReassignUserTeamReq>,
) -> ApiResult<Json<serde_json::Value>> {
    user.require_admin()?;
    if req.team_role != "member" && req.team_role != "tl" {
        return Err(
            AppError::bad_request("INVALID_TEAM_ROLE", "team_role must be 'member' or 'tl'").into(),
        );
    }

    let mut tx = state
        .db
        .begin()
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    // Canonical lock order: teams (FOR SHARE) -> users (FOR UPDATE) -> api_keys (R2-020, R2-021, R2-251)
    let target_team = if let Some(new_tid) = req.team_id {
        let row = sqlx::query(
            r#"
            SELECT status, default_group_id,
                   default_quota_5h, default_quota_1d, default_quota_7d, default_quota_total,
                   default_concurrency, default_rpm_limit
            FROM teams
            WHERE id = $1 AND deleted_at IS NULL
            FOR SHARE
            "#,
        )
        .bind(new_tid)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| AppError::Database(e.to_string()))?
        .ok_or_else(|| AppError::not_found("TEAM_NOT_FOUND", "Target team not found"))?;
        let t_status: String = row.get("status");
        if t_status != "active" {
            return Err(AppError::conflict(
                "TEAM_DISABLED",
                "Cannot assign a user to a disabled team",
            )
            .into());
        }
        Some(row)
    } else {
        None
    };

    let target_user = sqlx::query(
        "SELECT role, status, quota_customized FROM users WHERE id = $1 AND deleted_at IS NULL FOR UPDATE",
    )
    .bind(target_user_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?
    .ok_or_else(|| AppError::not_found("USER_NOT_FOUND", "User not found"))?;

    let target_role: String = target_user.get("role");
    let target_status: String = target_user.get("status");
    let quota_customized: bool = target_user.get("quota_customized");

    if target_status == "disabled" && req.team_id.is_some() {
        return Err(AppError::conflict(
            "USER_DISABLED",
            "Cannot assign a disabled user to a team",
        )
        .into());
    }

    sqlx::query("DELETE FROM team_members WHERE user_id = $1")
        .bind(target_user_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    let affected_hashes: Vec<(Vec<u8>,)>;

    if let (Some(new_tid), Some(td)) = (req.team_id, target_team) {
        sqlx::query(
            "INSERT INTO team_members (team_id, user_id, team_role, join_status) VALUES ($1, $2, $3, 'active')",
        )
        .bind(new_tid)
        .bind(target_user_id)
        .bind(&req.team_role)
        .execute(&mut *tx)
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

        if target_role != "admin" && !quota_customized {
            sqlx::query(
                r#"
                UPDATE users
                SET status = CASE WHEN status = 'pending_team' THEN 'active' ELSE status END,
                    quota_limit_5h = $2,
                    quota_limit_1d = $3,
                    quota_limit_7d = $4,
                    quota_limit_total = $5,
                    concurrency_limit = $6,
                    rpm_limit = $7,
                    initial_zero_lifted = TRUE,
                    updated_at = now()
                WHERE id = $1 AND status <> 'disabled' AND role != 'admin'
                "#,
            )
            .bind(target_user_id)
            .bind(td.get::<Option<Decimal>, _>("default_quota_5h"))
            .bind(td.get::<Option<Decimal>, _>("default_quota_1d"))
            .bind(td.get::<Option<Decimal>, _>("default_quota_7d"))
            .bind(td.get::<Option<Decimal>, _>("default_quota_total"))
            .bind(td.get::<i32, _>("default_concurrency"))
            .bind(td.get::<Option<i32>, _>("default_rpm_limit"))
            .execute(&mut *tx)
            .await
            .map_err(|e| AppError::Database(e.to_string()))?;
        } else {
            sqlx::query(
                "UPDATE users SET status = CASE WHEN status = 'pending_team' THEN 'active' ELSE status END, initial_zero_lifted = TRUE, updated_at = now() WHERE id = $1 AND status <> 'disabled'",
            )
            .bind(target_user_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| AppError::Database(e.to_string()))?;
        }

        let default_gid: Option<i64> = td.get("default_group_id");
        let active_default_gid = if let Some(dgid) = default_gid {
            sqlx::query_scalar::<_, i64>(
                "SELECT id FROM groups WHERE id = $1 AND deleted_at IS NULL AND status = 'active' FOR SHARE",
            )
            .bind(dgid)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|e| AppError::Database(e.to_string()))?
        } else {
            None
        };

        // Never rewrite admin keys or already-disabled keys (R2-139, R2-251)
        if req.migrate_keys_to_default_group && target_role != "admin" {
            if let Some(dgid) = active_default_gid {
                affected_hashes = sqlx::query_as(
                    "UPDATE api_keys SET group_id = $2, updated_at = now() WHERE user_id = $1 AND deleted_at IS NULL AND status = 'active' RETURNING key_hash",
                )
                .bind(target_user_id)
                .bind(dgid)
                .fetch_all(&mut *tx)
                .await
                .map_err(|e| AppError::Database(e.to_string()))?;
            } else {
                affected_hashes = sqlx::query_as(
                    r#"
                    UPDATE api_keys SET status = 'disabled', updated_at = now()
                    WHERE user_id = $1 AND deleted_at IS NULL AND status = 'active'
                      AND group_id NOT IN (
                          SELECT group_id FROM team_groups WHERE team_id = $2
                          UNION
                          SELECT default_group_id FROM teams WHERE id = $2 AND default_group_id IS NOT NULL
                      )
                    RETURNING key_hash
                    "#,
                )
                .bind(target_user_id)
                .bind(new_tid)
                .fetch_all(&mut *tx)
                .await
                .map_err(|e| AppError::Database(e.to_string()))?;
            }
        } else if target_role != "admin" {
            affected_hashes = sqlx::query_as(
                r#"
                UPDATE api_keys SET status = 'disabled', updated_at = now()
                WHERE user_id = $1 AND deleted_at IS NULL AND status = 'active'
                  AND group_id NOT IN (
                      SELECT group_id FROM team_groups WHERE team_id = $2
                      UNION
                      SELECT default_group_id FROM teams WHERE id = $2 AND default_group_id IS NOT NULL
                  )
                RETURNING key_hash
                "#,
            )
            .bind(target_user_id)
            .bind(new_tid)
            .fetch_all(&mut *tx)
            .await
            .map_err(|e| AppError::Database(e.to_string()))?;
        } else {
            affected_hashes = Vec::new();
        }
    } else {
        sqlx::query(
            "UPDATE users SET status = 'pending_team', token_version = token_version + 1, updated_at = now() WHERE id = $1 AND role != 'admin' AND status <> 'disabled'",
        )
        .bind(target_user_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;
        if target_role != "admin" {
            affected_hashes = sqlx::query_as(
                "UPDATE api_keys SET status = 'disabled', updated_at = now() WHERE user_id = $1 AND deleted_at IS NULL AND status = 'active' RETURNING key_hash",
            )
            .bind(target_user_id)
            .fetch_all(&mut *tx)
            .await
            .map_err(|e| AppError::Database(e.to_string()))?;
        } else {
            affected_hashes = Vec::new();
        }
    }

    tx.commit()
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    if let Ok(Some(ur)) = sqlx::query(
        "SELECT quota_limit_5h, quota_limit_1d, quota_limit_7d, quota_limit_total FROM users WHERE id = $1 AND deleted_at IS NULL",
    )
    .bind(target_user_id)
    .fetch_optional(&state.db)
    .await
    {
        state
            .sync_user_quota_decimals_in_place(
                target_user_id,
                ur.get("quota_limit_5h"),
                ur.get("quota_limit_1d"),
                ur.get("quota_limit_7d"),
                ur.get("quota_limit_total"),
            )
            .await;
    }

    state.caches.invalidate_all_auth();
    state
        .publish_invalidation_cluster(&InvalidationEvent::AuthAll)
        .await;

    let ip = extract_real_ip_with_peer(&headers, state.cfg.trust_proxy_headers, peer);
    audit_or_warn(
        &state,
        &user,
        "user.reassign_team",
        "user",
        Some(&target_user_id.to_string()),
        json!({ "team_id": req.team_id, "keys_affected": affected_hashes.len() }),
        &ip,
    )
    .await;

    Ok(Json(json!({ "updated": true, "keys_affected": affected_hashes.len() })))
}

/// Soft-delete a user account, remove team membership, and revoke all owned API keys.
/// Safeguards: cannot delete self, and cannot delete the last active super-admin.
pub async fn delete_user(
    State(state): State<AppState>,
    user: AuthUser,
    OptionalPeerAddr(peer): OptionalPeerAddr,
    headers: HeaderMap,
    AppPath(target_user_id): AppPath<i64>,
) -> ApiResult<Json<serde_json::Value>> {
    user.require_admin()?;
    if target_user_id == user.user_id {
        return Err(AppError::conflict(
            "CANNOT_DELETE_SELF",
            "You cannot delete your own account",
        )
        .into());
    }

    let mut tx = state
        .db
        .begin()
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(LAST_ADMIN_ADVISORY_LOCK_KEY)
        .execute(&mut *tx)
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    let row = sqlx::query(
        "SELECT email, role, status FROM users WHERE id = $1 AND deleted_at IS NULL FOR UPDATE",
    )
    .bind(target_user_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;

    let Some(r) = row else {
        return Err(AppError::not_found("USER_NOT_FOUND", "User not found").into());
    };
    let target_email: String = r.get("email");
    let target_role: String = r.get("role");
    let target_status: String = r.get("status");

    if target_role == "admin" && target_status == "active" {
        let (active_admins,): (i64,) = sqlx::query_as(
            "SELECT COUNT(*)::bigint FROM users WHERE role = 'admin' AND status = 'active' AND deleted_at IS NULL",
        )
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;
        if active_admins <= 1 {
            return Err(AppError::conflict(
                "LAST_ADMIN_REQUIRED",
                "Cannot delete the last active administrator",
            )
            .into());
        }
    }

    sqlx::query("DELETE FROM team_members WHERE user_id = $1")
        .bind(target_user_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    let revoked_key_ids: Vec<i64> = sqlx::query_scalar(
        "UPDATE api_keys SET status = 'disabled', deleted_at = now(), updated_at = now() WHERE user_id = $1 AND deleted_at IS NULL RETURNING id",
    )
    .bind(target_user_id)
    .fetch_all(&mut *tx)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;

    sqlx::query(
        "UPDATE users SET status = 'disabled', token_version = token_version + 1, deleted_at = now(), updated_at = now() WHERE id = $1 AND deleted_at IS NULL",
    )
    .bind(target_user_id)
    .execute(&mut *tx)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;

    tx.commit()
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    if let Err(e) = delete_user_quota_cache(&state.redis, target_user_id).await {
        warn!(user_id = target_user_id, error = %e, "Failed to delete Redis user quota cache");
    }
    for kid in &revoked_key_ids {
        let _ = delete_api_key_quota_cache(&state.redis, *kid).await;
    }

    state.caches.invalidate_all_auth();
    state
        .publish_invalidation_cluster(&InvalidationEvent::AuthAll)
        .await;

    let ip = extract_real_ip_with_peer(&headers, state.cfg.trust_proxy_headers, peer);
    audit_or_warn(
        &state,
        &user,
        "user.delete",
        "user",
        Some(&target_user_id.to_string()),
        json!({
            "email": target_email,
            "role": target_role,
            "revoked_key_count": revoked_key_ids.len(),
        }),
        &ip,
    )
    .await;

    Ok(Json(json!({
        "deleted": true,
        "revoked_key_count": revoked_key_ids.len(),
    })))
}

// =============================================================================
// Global API Keys Overview, Status Governance, Deletion & Atomic Reset
// =============================================================================

pub async fn list_all_keys(
    State(state): State<AppState>,
    user: AuthUser,
) -> ApiResult<Json<serde_json::Value>> {
    user.require_admin()?;
    let now = Utc::now();
    let day_start = business_day_midnight_epoch(now, state.cfg.timezone);
    let week_start = business_week_monday_midnight_epoch(now, state.cfg.timezone);
    let week_start_dt = DateTime::from_timestamp(week_start, 0).unwrap_or(now);

    let rows = sqlx::query(
        r#"
        SELECT k.id, k.name, k.key_prefix, k.key_last4, k.status,
               k.user_id, u.email AS user_email, u.username,
               t.id AS team_id, t.name AS team_name,
               k.group_id, g.name AS group_name,
               k.quota_limit, k.quota_used,
               k.rate_limit_5h, k.rate_limit_1d, k.rate_limit_7d,
               k.usage_5h, k.usage_1d, k.usage_7d,
               k.window_5h_start, k.window_1d_start, k.window_7d_start,
               k.last_used_at, k.created_at
        FROM api_keys k
        JOIN users u ON u.id = k.user_id AND u.deleted_at IS NULL
        JOIN groups g ON g.id = k.group_id AND g.deleted_at IS NULL
        LEFT JOIN team_members tm ON tm.user_id = u.id
        LEFT JOIN teams t ON t.id = tm.team_id AND t.deleted_at IS NULL
        WHERE k.deleted_at IS NULL
        ORDER BY CASE WHEN k.window_7d_start >= $1 THEN k.usage_7d ELSE 0 END DESC, k.id DESC
        LIMIT 1000
        "#,
    )
    .bind(week_start_dt)
    .fetch_all(&state.db)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;

    let items: Vec<serde_json::Value> = rows
        .into_iter()
        .map(|r| {
            let prefix: String = r.get("key_prefix");
            let last4: String = r.get("key_last4");
            let w1: Option<DateTime<Utc>> = r.get("window_1d_start");
            let w7: Option<DateTime<Utc>> = r.get("window_7d_start");
            json!({
                "id": r.get::<i64, _>("id"),
                "name": r.get::<String, _>("name"),
                "masked_key": mask_api_key(&prefix, &last4),
                "status": r.get::<String, _>("status"),
                "user_id": r.get::<i64, _>("user_id"),
                "user_email": r.get::<String, _>("user_email"),
                "username": r.get::<String, _>("username"),
                "team_id": r.get::<Option<i64>, _>("team_id"),
                "team_name": r.get::<Option<String>, _>("team_name"),
                "group_id": r.get::<i64, _>("group_id"),
                "group_name": r.get::<String, _>("group_name"),
                "quota_limit": r.get::<Option<Decimal>, _>("quota_limit"),
                "quota_used": r.get::<Decimal, _>("quota_used"),
                "rate_limit_5h": r.get::<Option<Decimal>, _>("rate_limit_5h"),
                "rate_limit_1d": r.get::<Option<Decimal>, _>("rate_limit_1d"),
                "rate_limit_7d": r.get::<Option<Decimal>, _>("rate_limit_7d"),
                "usage_5h": effective_rolling_5h_usage(
                    r.get::<Decimal, _>("usage_5h"),
                    r.get::<Option<DateTime<Utc>>, _>("window_5h_start"),
                    now,
                ),
                "usage_1d": effective_calendar_usage(r.get::<Decimal, _>("usage_1d"), w1, day_start),
                "usage_7d": effective_calendar_usage(r.get::<Decimal, _>("usage_7d"), w7, week_start),
                "window_5h_start": r.get::<Option<DateTime<Utc>>, _>("window_5h_start"),
                "window_1d_start": w1,
                "window_7d_start": w7,
                "last_used_at": r.get::<Option<DateTime<Utc>>, _>("last_used_at"),
                "created_at": r.get::<DateTime<Utc>, _>("created_at"),
            })
        })
        .collect();
    Ok(Json(json!({ "keys": items })))
}

#[derive(Debug, Deserialize)]
pub struct AdminUpdateKeyStatusReq {
    pub status: String, // "active" | "disabled"
}

/// Admin endpoint to disable or re-enable any user's API key (R2-079).
pub async fn admin_update_key_status(
    State(state): State<AppState>,
    user: AuthUser,
    OptionalPeerAddr(peer): OptionalPeerAddr,
    headers: HeaderMap,
    AppPath(key_id): AppPath<i64>,
    AppJson(req): AppJson<AdminUpdateKeyStatusReq>,
) -> ApiResult<Json<serde_json::Value>> {
    user.require_admin()?;
    let next_status = match req.status.trim() {
        s @ ("active" | "disabled") => s,
        _ => {
            return Err(AppError::bad_request(
                "INVALID_STATUS",
                "status must be 'active' or 'disabled'",
            )
            .into());
        }
    };

    let mut tx = state
        .db
        .begin()
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    let row = sqlx::query(
        r#"
        SELECT k.key_hash, k.user_id, k.group_id, u.role AS user_role, u.status AS user_status,
               g.status AS group_status, g.deleted_at AS group_deleted_at
        FROM api_keys k
        JOIN users u ON u.id = k.user_id AND u.deleted_at IS NULL
        JOIN groups g ON g.id = k.group_id
        WHERE k.id = $1 AND k.deleted_at IS NULL
        FOR UPDATE OF k
        "#,
    )
    .bind(key_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?
    .ok_or_else(|| AppError::not_found("KEY_NOT_FOUND", "API key not found"))?;

    if next_status == "active" {
        let user_status: String = row.get("user_status");
        let user_role: String = row.get("user_role");
        let group_status: String = row.get("group_status");
        let group_deleted_at: Option<DateTime<Utc>> = row.get("group_deleted_at");
        if user_status != "active" {
            return Err(AppError::conflict(
                "USER_NOT_ACTIVE",
                "Cannot enable an API key belonging to a non-active user",
            )
            .into());
        }
        if group_deleted_at.is_some() || group_status != "active" {
            return Err(AppError::conflict(
                "GROUP_NOT_ACTIVE",
                "Cannot enable an API key bound to a disabled or deleted group",
            )
            .into());
        }
        if user_role != "admin" {
            let owner_uid: i64 = row.get("user_id");
            let gid: i64 = row.get("group_id");
            let permitted: i64 = sqlx::query_scalar(
                r#"
                SELECT COUNT(*)::bigint
                FROM team_members tm
                JOIN teams t ON t.id = tm.team_id AND t.deleted_at IS NULL AND t.status = 'active'
                WHERE tm.user_id = $1
                  AND tm.join_status = 'active'
                  AND (
                      t.default_group_id = $2
                      OR EXISTS (SELECT 1 FROM team_groups tg WHERE tg.team_id = tm.team_id AND tg.group_id = $2)
                  )
                "#,
            )
            .bind(owner_uid)
            .bind(gid)
            .fetch_one(&mut *tx)
            .await
            .map_err(|e| AppError::Database(e.to_string()))?;
            if permitted == 0 {
                return Err(AppError::conflict(
                    "GROUP_NOT_PERMITTED_FOR_TEAM",
                    "API key's routing group is not permitted for the owner's current team",
                )
                .into());
            }
        }
    }

    sqlx::query("UPDATE api_keys SET status = $2, updated_at = now() WHERE id = $1 AND deleted_at IS NULL")
        .bind(key_id)
        .bind(next_status)
        .execute(&mut *tx)
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    tx.commit()
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    let hash_bytes: Vec<u8> = row.get("key_hash");
    let hex_h = hex::encode(hash_bytes);
    state.caches.invalidate_auth_key_hex(&hex_h);
    state
        .publish_invalidation_cluster(&InvalidationEvent::AuthKey {
            key_hash_hex: hex_h,
        })
        .await;

    let ip = extract_real_ip_with_peer(&headers, state.cfg.trust_proxy_headers, peer);
    audit_or_warn(
        &state,
        &user,
        "api_key.admin_status",
        "api_key",
        Some(&key_id.to_string()),
        json!({ "status": next_status, "owner_user_id": row.get::<i64, _>("user_id") }),
        &ip,
    )
    .await;

    Ok(Json(json!({ "updated": true, "status": next_status })))
}

/// Admin endpoint to revoke & soft-delete any user's API key (R2-079).
pub async fn admin_delete_key(
    State(state): State<AppState>,
    user: AuthUser,
    OptionalPeerAddr(peer): OptionalPeerAddr,
    headers: HeaderMap,
    AppPath(key_id): AppPath<i64>,
) -> ApiResult<Json<serde_json::Value>> {
    user.require_admin()?;
    let row: Option<(Vec<u8>, i64)> = sqlx::query_as(
        "UPDATE api_keys SET status = 'disabled', deleted_at = now(), updated_at = now() WHERE id = $1 AND deleted_at IS NULL RETURNING key_hash, user_id",
    )
    .bind(key_id)
    .fetch_optional(&state.db)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;

    let Some((hash_bytes, owner_user_id)) = row else {
        return Err(AppError::not_found("KEY_NOT_FOUND", "API key not found").into());
    };

    if let Err(e) = delete_api_key_quota_cache(&state.redis, key_id).await {
        warn!(key_id, error = %e, "Failed to delete Redis API key quota cache");
    }
    let hex_h = hex::encode(hash_bytes);
    state.caches.invalidate_auth_key_hex(&hex_h);
    state
        .publish_invalidation_cluster(&InvalidationEvent::AuthKey {
            key_hash_hex: hex_h,
        })
        .await;

    let ip = extract_real_ip_with_peer(&headers, state.cfg.trust_proxy_headers, peer);
    audit_or_warn(
        &state,
        &user,
        "api_key.admin_delete",
        "api_key",
        Some(&key_id.to_string()),
        json!({ "owner_user_id": owner_user_id }),
        &ip,
    )
    .await;

    Ok(Json(json!({ "deleted": true })))
}

pub async fn reset_key_quota(
    State(state): State<AppState>,
    user: AuthUser,
    OptionalPeerAddr(peer): OptionalPeerAddr,
    headers: HeaderMap,
    AppPath(key_id): AppPath<i64>,
) -> ApiResult<Json<serde_json::Value>> {
    user.require_admin()?;
    let qlock = state.caches.quota_lock(QuotaEntityKey::ApiKey(key_id));
    let _guard = qlock.write().await;
    state.batcher.flush_now().await?;

    let row: Option<(Vec<u8>,)> = sqlx::query_as(
        r#"
        UPDATE api_keys SET
            usage_5h = 0, usage_1d = 0, usage_7d = 0,
            window_5h_start = NULL, window_1d_start = NULL, window_7d_start = NULL,
            quota_reset_at = now(),
            updated_at = now()
        WHERE id = $1 AND deleted_at IS NULL
        RETURNING key_hash
        "#,
    )
    .bind(key_id)
    .fetch_optional(&state.db)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;

    let Some((hash_bytes,)) = row else {
        return Err(AppError::not_found("KEY_NOT_FOUND", "API key not found").into());
    };

    delete_api_key_quota_cache(&state.redis, key_id).await?;
    drop(_guard);
    let hex_h = hex::encode(hash_bytes);
    state.caches.invalidate_auth_key_hex(&hex_h);
    state
        .publish_invalidation_cluster(&InvalidationEvent::AuthKey {
            key_hash_hex: hex_h,
        })
        .await;

    let ip = extract_real_ip_with_peer(&headers, state.cfg.trust_proxy_headers, peer);
    audit_or_warn(
        &state,
        &user,
        "api_key.reset_quota",
        "api_key",
        Some(&key_id.to_string()),
        json!({}),
        &ip,
    )
    .await;

    Ok(Json(json!({ "reset": true })))
}

// =============================================================================
// Groups / Pools & Interactive Scheduler Simulator
// =============================================================================

pub async fn list_groups(
    State(state): State<AppState>,
    user: AuthUser,
) -> ApiResult<Json<serde_json::Value>> {
    user.require_admin()?;
    let rows = sqlx::query(
        r#"
        SELECT g.id, g.name, g.description, g.status, g.sort_order,
               g.rate_multiplier, g.peak_rate_enabled, g.peak_start, g.peak_end, g.peak_rate_multiplier,
               g.rpm_limit, g.long_context_pricing_enabled, g.model_allowlist,
               g.allow_image_generation, g.allow_alpha_search,
               g.force_openai_fast, g.force_openai_ultrafast, g.free_openai_fast,
               g.require_oauth_only, g.policy_rev, g.created_at,
               COALESCE(ag_agg.account_count, 0)::bigint AS account_count,
               COALESCE(ag_agg.account_ids, ARRAY[]::BIGINT[]) AS account_ids
        FROM groups g
        LEFT JOIN (
            SELECT ag.group_id,
                   COUNT(*)::bigint AS account_count,
                   array_agg(ag.account_id ORDER BY ag.account_id) AS account_ids
            FROM account_groups ag
            JOIN accounts a ON a.id = ag.account_id AND a.deleted_at IS NULL
            GROUP BY ag.group_id
        ) ag_agg ON ag_agg.group_id = g.id
        WHERE g.deleted_at IS NULL
        ORDER BY g.sort_order ASC, g.id ASC
        LIMIT 500
        "#,
    )
    .fetch_all(&state.db)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;

    let items: Vec<serde_json::Value> = rows
        .into_iter()
        .map(|r| {
            json!({
                "id": r.get::<i64, _>("id"),
                "name": r.get::<String, _>("name"),
                "description": r.get::<String, _>("description"),
                "status": r.get::<String, _>("status"),
                "sort_order": r.get::<i32, _>("sort_order"),
                "rate_multiplier": r.get::<Decimal, _>("rate_multiplier"),
                "peak_rate_enabled": r.get::<bool, _>("peak_rate_enabled"),
                "peak_start": r.get::<Option<String>, _>("peak_start"),
                "peak_end": r.get::<Option<String>, _>("peak_end"),
                "peak_rate_multiplier": r.get::<Decimal, _>("peak_rate_multiplier"),
                "rpm_limit": r.get::<Option<i32>, _>("rpm_limit"),
                "long_context_pricing_enabled": r.get::<bool, _>("long_context_pricing_enabled"),
                "model_allowlist": r.get::<serde_json::Value, _>("model_allowlist"),
                "allow_image_generation": r.get::<bool, _>("allow_image_generation"),
                "allow_alpha_search": r.get::<bool, _>("allow_alpha_search"),
                "force_openai_fast": r.get::<bool, _>("force_openai_fast"),
                "force_openai_ultrafast": r.get::<bool, _>("force_openai_ultrafast"),
                "free_openai_fast": r.get::<bool, _>("free_openai_fast"),
                "require_oauth_only": r.get::<bool, _>("require_oauth_only"),
                "account_count": r.get::<i64, _>("account_count"),
                "account_ids": r.get::<Vec<i64>, _>("account_ids"),
                "created_at": r.get::<DateTime<Utc>, _>("created_at"),
            })
        })
        .collect();
    Ok(Json(json!({ "groups": items })))
}

#[derive(Debug, Deserialize)]
pub struct UpsertGroupReq {
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub rate_multiplier: Option<Decimal>,
    pub rpm_limit: Option<i32>,
    pub long_context_pricing_enabled: Option<bool>,
    pub allow_image_generation: Option<bool>,
    pub allow_alpha_search: Option<bool>,
    pub model_allowlist: Option<serde_json::Value>,
    pub require_oauth_only: Option<bool>,
}

fn validate_model_allowlist_value(raw: serde_json::Value) -> Result<serde_json::Value, AppError> {
    let obj = raw.as_object().ok_or_else(|| {
        AppError::bad_request(
            "INVALID_MODEL_ALLOWLIST",
            "model_allowlist must be { enabled: bool, models: string[] }: expected JSON object",
        )
    })?;
    let enabled = match obj.get("enabled") {
        None => false,
        Some(v) => v.as_bool().ok_or_else(|| {
            AppError::bad_request(
                "INVALID_MODEL_ALLOWLIST",
                "model_allowlist must be { enabled: bool, models: string[] }: enabled must be a boolean",
            )
        })?,
    };
    let raw_models = match obj.get("models") {
        None => &[][..],
        Some(v) => v.as_array().map(Vec::as_slice).ok_or_else(|| {
            AppError::bad_request(
                "INVALID_MODEL_ALLOWLIST",
                "model_allowlist must be { enabled: bool, models: string[] }: models must be a string array",
            )
        })?,
    };
    let mut seen = HashSet::new();
    let mut clean = Vec::with_capacity(raw_models.len().min(MAX_ALLOWLIST_MODELS));
    for item in raw_models {
        let m = item.as_str().ok_or_else(|| {
            AppError::bad_request(
                "INVALID_MODEL_ALLOWLIST",
                "model_allowlist must be { enabled: bool, models: string[] }: each model entry must be a string",
            )
        })?;
        reject_nul_bytes("model_allowlist.models", m)?;
        let trimmed = m.trim().to_string();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.chars().count() > 128 {
            return Err(AppError::bad_request(
                "INVALID_MODEL_ALLOWLIST",
                "Each model pattern must be at most 128 characters",
            ));
        }
        if seen.insert(trimmed.clone()) {
            if clean.len() >= MAX_ALLOWLIST_MODELS {
                return Err(AppError::bad_request(
                    "INVALID_MODEL_ALLOWLIST",
                    format!("model_allowlist.models cannot exceed {MAX_ALLOWLIST_MODELS} entries"),
                ));
            }
            clean.push(trimmed);
        }
    }
    let parsed = ModelAllowlist {
        enabled,
        models: clean,
    };
    serde_json::to_value(parsed)
        .map_err(|e| AppError::Internal(anyhow::anyhow!("Serialize model_allowlist: {e}")))
}

pub async fn create_group(
    State(state): State<AppState>,
    user: AuthUser,
    OptionalPeerAddr(peer): OptionalPeerAddr,
    headers: HeaderMap,
    AppJson(req): AppJson<UpsertGroupReq>,
) -> ApiResult<Json<serde_json::Value>> {
    user.require_admin()?;
    let gname = validate_text_field("name", &req.name, 1, 100, "INVALID_GROUP_NAME")?;
    let description = validate_text_field("description", &req.description, 0, 500, "INVALID_DESCRIPTION")?;
    if let Some(m) = req.rate_multiplier {
        validate_rate_multiplier(m)?;
    }
    let rpm_limit = validate_positive_rpm(req.rpm_limit, "rpm_limit")?;
    let validated_allowlist = match req.model_allowlist {
        Some(raw) => Some(validate_model_allowlist_value(raw)?),
        None => None,
    };
    let r = sqlx::query(
        r#"
        INSERT INTO groups (
            name, description, rate_multiplier, rpm_limit, long_context_pricing_enabled,
            allow_image_generation, allow_alpha_search,
            model_allowlist, require_oauth_only
        ) VALUES ($1, $2, COALESCE($3, 1.0), $4, COALESCE($5, true), COALESCE($6, false), COALESCE($7, false), COALESCE($8, '{"enabled":false,"models":[]}'::jsonb), COALESCE($9, false))
        RETURNING id
        "#,
    )
    .bind(&gname)
    .bind(&description)
    .bind(req.rate_multiplier)
    .bind(rpm_limit)
    .bind(req.long_context_pricing_enabled)
    .bind(req.allow_image_generation)
    .bind(req.allow_alpha_search)
    .bind(&validated_allowlist)
    .bind(req.require_oauth_only)
    .fetch_one(&state.db)
    .await
    .map_err(|e| map_pg_unique_or_db(e, "GROUP_ALREADY_EXISTS", "Group name already exists"))?;

    let id: i64 = r.get("id");
    state.caches.invalidate_all_auth();
    state
        .publish_invalidation_cluster(&InvalidationEvent::AuthAll)
        .await;
    invalidate_models_everywhere(&state).await;

    let ip = extract_real_ip_with_peer(&headers, state.cfg.trust_proxy_headers, peer);
    audit_or_warn(
        &state,
        &user,
        "group.create",
        "group",
        Some(&id.to_string()),
        json!({ "name": gname, "rate_multiplier": req.rate_multiplier, "rpm_limit": rpm_limit }),
        &ip,
    )
    .await;
    Ok(Json(json!({ "id": id })))
}

#[derive(Debug, Deserialize)]
pub struct UpdateGroupReq {
    pub name: Option<String>,
    pub description: Option<String>,
    pub status: Option<String>,
    pub rate_multiplier: Option<Decimal>,
    #[serde(default, deserialize_with = "deserialize_some")]
    pub rpm_limit: Option<Option<i32>>,
    pub long_context_pricing_enabled: Option<bool>,
    pub allow_image_generation: Option<bool>,
    pub allow_alpha_search: Option<bool>,
    pub model_allowlist: Option<serde_json::Value>,
    pub require_oauth_only: Option<bool>,
    /// When present, replaces the exact set of OpenAI accounts bound to this routing group.
    pub account_ids: Option<Vec<i64>>,
}

pub async fn update_group(
    State(state): State<AppState>,
    user: AuthUser,
    OptionalPeerAddr(peer): OptionalPeerAddr,
    headers: HeaderMap,
    AppPath(group_id): AppPath<i64>,
    AppJson(req): AppJson<UpdateGroupReq>,
) -> ApiResult<Json<serde_json::Value>> {
    user.require_admin()?;
    let deduped_account_ids = match &req.account_ids {
        Some(aids) => Some(dedup_and_cap_ids(aids, "account_ids")?),
        None => None,
    };
    let mut tx = state
        .db
        .begin()
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    // FOR NO KEY UPDATE avoids AB-BA FK lock conflict with concurrent update_account (R2-137)
    let cur = sqlx::query(
        r#"
        SELECT name, description, status, rate_multiplier, rpm_limit,
               long_context_pricing_enabled, allow_image_generation,
               allow_alpha_search, model_allowlist, require_oauth_only
        FROM groups
        WHERE id = $1 AND deleted_at IS NULL
        FOR NO KEY UPDATE
        "#,
    )
    .bind(group_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?
    .ok_or_else(|| AppError::not_found("GROUP_NOT_FOUND", "Group not found"))?;

    let name: String = match req.name.as_deref() {
        Some(n) => validate_text_field("name", n, 1, 100, "INVALID_GROUP_NAME")?,
        None => cur.get("name"),
    };
    let description: String = match req.description.as_deref() {
        Some(d) => validate_text_field("description", d, 0, 500, "INVALID_DESCRIPTION")?,
        None => cur.get("description"),
    };
    let status: String = match req.status.as_deref() {
        Some(s @ ("active" | "disabled")) => s.to_string(),
        Some(_) => {
            return Err(
                AppError::bad_request("INVALID_STATUS", "status must be active or disabled").into(),
            );
        }
        None => cur.get("status"),
    };
    let rate_multiplier: Decimal = match req.rate_multiplier {
        Some(m) => validate_rate_multiplier(m)?,
        None => cur.get("rate_multiplier"),
    };
    // Reject <= 0 explicitly instead of silently mapping to NULL (R2-024)
    let rpm_limit: Option<i32> = match req.rpm_limit {
        Some(v) => validate_positive_rpm(v, "rpm_limit")?,
        None => cur.get("rpm_limit"),
    };
    let long_ctx: bool = req
        .long_context_pricing_enabled
        .unwrap_or_else(|| cur.get("long_context_pricing_enabled"));
    let allow_img: bool = req
        .allow_image_generation
        .unwrap_or_else(|| cur.get("allow_image_generation"));
    let allow_search: bool = req
        .allow_alpha_search
        .unwrap_or_else(|| cur.get("allow_alpha_search"));
    let model_allowlist: serde_json::Value = match req.model_allowlist {
        Some(raw) => validate_model_allowlist_value(raw)?,
        None => cur.get("model_allowlist"),
    };
    let req_oauth: bool = req
        .require_oauth_only
        .unwrap_or_else(|| cur.get("require_oauth_only"));

    sqlx::query(
        r#"
        UPDATE groups SET
            name = $2,
            description = $3,
            status = $4,
            rate_multiplier = $5,
            rpm_limit = $6,
            long_context_pricing_enabled = $7,
            allow_image_generation = $8,
            allow_alpha_search = $9,
            model_allowlist = $10,
            require_oauth_only = $11,
            policy_rev = policy_rev + 1,
            updated_at = now()
        WHERE id = $1 AND deleted_at IS NULL
        "#,
    )
    .bind(group_id)
    .bind(&name)
    .bind(&description)
    .bind(&status)
    .bind(rate_multiplier)
    .bind(rpm_limit)
    .bind(long_ctx)
    .bind(allow_img)
    .bind(allow_search)
    .bind(&model_allowlist)
    .bind(req_oauth)
    .execute(&mut *tx)
    .await
    .map_err(|e| map_pg_unique_or_db(e, "GROUP_ALREADY_EXISTS", "Group name already exists"))?;

    if let Some(ref account_ids) = deduped_account_ids {
        sqlx::query("DELETE FROM account_groups WHERE group_id = $1")
            .bind(group_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| AppError::Database(e.to_string()))?;
        if !account_ids.is_empty() {
            sqlx::query(
                r#"
                INSERT INTO account_groups (account_id, group_id)
                SELECT a.id, $2
                FROM accounts a
                WHERE a.id = ANY($1) AND a.deleted_at IS NULL
                ON CONFLICT DO NOTHING
                "#,
            )
            .bind(account_ids)
            .bind(group_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| AppError::Database(e.to_string()))?;
        }
    }

    tx.commit()
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    state.quota_planner_l1.invalidate_all();
    state.trigger_scheduler_reload_and_broadcast();
    state.caches.invalidate_all_auth();
    state
        .publish_invalidation_cluster(&InvalidationEvent::AuthAll)
        .await;
    invalidate_models_everywhere(&state).await;

    let ip = extract_real_ip_with_peer(&headers, state.cfg.trust_proxy_headers, peer);
    audit_or_warn(
        &state,
        &user,
        "group.update",
        "group",
        Some(&group_id.to_string()),
        json!({
            "name": name,
            "status": status,
            "rate_multiplier": rate_multiplier,
            "rpm_limit": rpm_limit,
            "account_ids": deduped_account_ids,
        }),
        &ip,
    )
    .await;

    Ok(Json(json!({ "updated": true })))
}

pub async fn delete_group(
    State(state): State<AppState>,
    user: AuthUser,
    OptionalPeerAddr(peer): OptionalPeerAddr,
    headers: HeaderMap,
    AppPath(group_id): AppPath<i64>,
) -> ApiResult<Json<serde_json::Value>> {
    user.require_admin()?;
    let mut tx = state
        .db
        .begin()
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    let res = sqlx::query(
        "UPDATE groups SET deleted_at = now(), status = 'disabled', updated_at = now() WHERE id = $1 AND deleted_at IS NULL",
    )
    .bind(group_id)
    .execute(&mut *tx)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;
    if res.rows_affected() == 0 {
        return Err(AppError::not_found("GROUP_NOT_FOUND", "Group not found").into());
    }
    // Soft-delete & disable API keys bound to this deleted group so zero ghost keys remain (R2-196)
    let deleted_key_ids: Vec<i64> = sqlx::query_scalar(
        "UPDATE api_keys SET status = 'disabled', deleted_at = now(), updated_at = now() WHERE group_id = $1 AND deleted_at IS NULL RETURNING id",
    )
    .bind(group_id)
    .fetch_all(&mut *tx)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;

    sqlx::query("DELETE FROM account_groups WHERE group_id = $1")
        .bind(group_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;
    sqlx::query("DELETE FROM team_groups WHERE group_id = $1")
        .bind(group_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;
    sqlx::query("UPDATE teams SET default_group_id = NULL, updated_at = now() WHERE default_group_id = $1")
        .bind(group_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    tx.commit()
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    for kid in &deleted_key_ids {
        let _ = delete_api_key_quota_cache(&state.redis, *kid).await;
    }

    state.quota_planner_l1.invalidate_all();
    state.trigger_scheduler_reload_and_broadcast();
    state.caches.invalidate_all_auth();
    state
        .publish_invalidation_cluster(&InvalidationEvent::AuthAll)
        .await;
    invalidate_models_everywhere(&state).await;

    let ip = extract_real_ip_with_peer(&headers, state.cfg.trust_proxy_headers, peer);
    audit_or_warn(
        &state,
        &user,
        "group.delete",
        "group",
        Some(&group_id.to_string()),
        json!({ "group_id": group_id, "revoked_key_count": deleted_key_ids.len() }),
        &ip,
    )
    .await;
    Ok(Json(json!({ "deleted": true, "revoked_key_count": deleted_key_ids.len() })))
}

#[derive(Debug, Deserialize)]
pub struct SimulateSchedulerReq {
    pub group_id: i64,
    pub scheduler: Option<SchedulerSettings>,
}

/// Interactive Weighted Scheduler Simulator (returns exact real-time selection probabilities per pool).
pub async fn simulate_scheduler(
    State(state): State<AppState>,
    user: AuthUser,
    AppJson(req): AppJson<SimulateSchedulerReq>,
) -> ApiResult<Json<serde_json::Value>> {
    user.require_admin()?;
    let exists: Option<(i64,)> =
        sqlx::query_as("SELECT id FROM groups WHERE id = $1 AND deleted_at IS NULL")
            .bind(req.group_id)
            .fetch_optional(&state.db)
            .await
            .map_err(|e| AppError::Database(e.to_string()))?;
    if exists.is_none() {
        return Err(AppError::not_found("GROUP_NOT_FOUND", "Group not found").into());
    }
    let settings = state.settings.load();
    let cfg = if let Some(ref custom) = req.scheduler {
        validate_scheduler_settings(custom)?;
        custom
    } else {
        &settings.scheduler
    };
    let snap = state.snapshots.load();
    let ids: Vec<i64> = snap
        .by_group
        .get(&req.group_id)
        .map(|l| l.iter().map(|a| a.id).collect())
        .unwrap_or_default();
    let (conc_map, wait_map) =
        get_account_concurrency_and_wait_batch(&state.redis, &ids, Utc::now().timestamp())
            .await
            .unwrap_or_default();
    let preview = state
        .scheduler
        .preview_group_probabilities(req.group_id, &conc_map, &wait_map, cfg, &settings.quota_auto_pause);
    Ok(Json(json!({
        "group_id": req.group_id,
        "weights": cfg,
        "accounts": preview,
        "wait_queue_depths": wait_map,
    })))
}

#[derive(Debug, Deserialize)]
pub struct RecommendGroupQuotaReq {
    pub lookback_days: Option<i32>,
    pub strategy: Option<String>,
    pub target_utilization: Option<f64>,
    pub pool_capacity_7d_override: Option<Decimal>,
    #[serde(default)]
    pub skip_customized_users: bool,
}

#[derive(Debug, Deserialize)]
pub struct ApplyGroupQuotaReq {
    /// Positive value updates 1d limit; omitted or null preserves existing value (never clears to unlimited).
    pub quota_limit_1d: Option<Decimal>,
    /// Positive value updates 7d limit; omitted or null preserves existing value (never clears to unlimited).
    pub quota_limit_7d: Option<Decimal>,
    #[serde(default)]
    pub sync_bound_teams_default_quota: bool,
    #[serde(default)]
    pub skip_customized_users: bool,
    pub lookback_days: Option<i32>,
    pub strategy: Option<String>,
}

fn parse_extra_rfc3339(val: Option<&serde_json::Value>) -> Option<DateTime<Utc>> {
    val.and_then(|v| v.as_str())
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.with_timezone(&Utc))
}

fn parse_extra_f64(val: Option<&serde_json::Value>) -> Option<f64> {
    val.and_then(|v| {
        v.as_f64()
            .or_else(|| v.as_i64().map(|n| n as f64))
            .or_else(|| v.as_str().and_then(|s| s.parse::<f64>().ok()))
    })
    .filter(|n| n.is_finite())
}

struct AccountEvalMeta {
    runtime_status: AccountRuntimeStatus,
    healthy_for_group: bool,
    usage_7d_percent: Option<f64>,
    effective_pause_7d_threshold: f64,
    window_minutes: i64,
    window_start: DateTime<Utc>,
    window_end: Option<DateTime<Utc>>,
    snapshot_valid_for_estimation: bool,
}

fn evaluate_account_for_quota_planner(
    a: &AccountSnapshot,
    defaults: &apicloud_core::config::QuotaAutoPauseDefaults,
    group_require_oauth_only: bool,
    now: DateTime<Utc>,
    now_bucket_end: DateTime<Utc>,
) -> AccountEvalMeta {
    let eval = evaluate_account_runtime(a, defaults, now);
    let healthy_base = !matches!(
        eval.status,
        AccountRuntimeStatus::Error
            | AccountRuntimeStatus::InactiveOrExpired
            | AccountRuntimeStatus::Paused
    );
    let healthy_for_group =
        healthy_base && (!group_require_oauth_only || a.auth_type.is_codex_oauth_like());

    let eff_thr_7d = if a.auth_type.is_codex_oauth_like() {
        parse_extra_f64(a.extra.get("auto_pause_7d_threshold"))
            .unwrap_or(defaults.default_threshold_7d)
    } else {
        0.0
    };
    let window_minutes = a
        .extra
        .get("codex_7d_window_minutes")
        .and_then(|v| v.as_i64())
        .filter(|&m| m > 0 && m <= 60 * 24 * 30)
        .unwrap_or(7 * 24 * 60);
    let window_start = compute_account_7d_window_start(a, now);

    let raw_7d = parse_extra_f64(a.extra.get("codex_7d_used_percent"));
    let reset_7d = parse_extra_rfc3339(a.extra.get("codex_7d_reset_at"));
    let updated_at = parse_extra_rfc3339(a.extra.get("codex_usage_updated_at"));

    // Capacity estimation correlates `usage_logs` within `[window_start, updated_at]` against
    // `codex_7d_used_percent` observed at `updated_at`. As long as the current 7d reset cycle is
    // still active (`reset_7d > now`) and `updated_at` falls inside `[window_start, reset_7d]`
    // (not far in the future), the pair stays time-aligned even after idle periods (e.g. overnight)
    // longer than `stale_snapshot_seconds` (which only guards scheduler auto-pause staleness).
    // Fall back to `stale_snapshot_seconds` freshness only when `codex_7d_reset_at` is absent.
    let max_future_skew = Duration::minutes(5);
    let updated_not_far_future = updated_at
        .map(|u| u <= now + max_future_skew)
        .unwrap_or(false);
    let within_active_reset_window = match (reset_7d, updated_at) {
        (Some(r), Some(u)) => r > now && u >= window_start && u <= r && updated_not_far_future,
        _ => false,
    };
    let is_fresh_without_reset = reset_7d.is_none()
        && updated_not_far_future
        && updated_at
            .map(|u| (now - u).num_seconds() < defaults.stale_snapshot_seconds as i64)
            .unwrap_or(false);

    let window_end = updated_at.map(|u| u.min(now_bucket_end));
    let snapshot_valid_for_estimation = a.auth_type.is_codex_oauth_like()
        && raw_7d.map(|p| p >= 5.0).unwrap_or(false)
        && (within_active_reset_window || is_fresh_without_reset)
        && window_end.map(|end| end >= window_start).unwrap_or(false);

    AccountEvalMeta {
        runtime_status: eval.status,
        healthy_for_group,
        usage_7d_percent: eval.effective_7d_percent.or(raw_7d.filter(|&p| {
            p >= 0.0 && (within_active_reset_window || is_fresh_without_reset)
        })),
        effective_pause_7d_threshold: eff_thr_7d,
        window_minutes,
        window_start,
        window_end,
        snapshot_valid_for_estimation,
    }
}

fn runtime_status_str(status: AccountRuntimeStatus) -> &'static str {
    match status {
        AccountRuntimeStatus::QuotaPaused => "quota_paused",
        AccountRuntimeStatus::RateLimited => "rate_limited",
        AccountRuntimeStatus::Overloaded => "overloaded",
        AccountRuntimeStatus::Error => "error",
        AccountRuntimeStatus::TempUnschedulable => "temp_unschedulable",
        AccountRuntimeStatus::InactiveOrExpired => "inactive_or_expired",
        AccountRuntimeStatus::Paused => "paused",
        AccountRuntimeStatus::Active => "active",
    }
}

fn business_date_midnight_utc(date: NaiveDate, tz: chrono_tz::Tz) -> DateTime<Utc> {
    let naive = date
        .and_hms_opt(0, 0, 0)
        .expect("valid midnight NaiveDateTime");
    tz.from_local_datetime(&naive)
        .earliest()
        .or_else(|| tz.from_local_datetime(&naive).latest())
        .map(|dt| dt.with_timezone(&Utc))
        .unwrap_or_else(|| DateTime::<Utc>::from_naive_utc_and_offset(naive, Utc))
}

/// Optimal uniform 1d/7d quota planner for a routing group based on last `N` days of usage.
pub async fn recommend_group_quota(
    State(state): State<AppState>,
    user: AuthUser,
    OptionalPeerAddr(peer): OptionalPeerAddr,
    headers: HeaderMap,
    AppPath(group_id): AppPath<i64>,
    AppJson(req): AppJson<RecommendGroupQuotaReq>,
) -> ApiResult<Json<serde_json::Value>> {
    user.require_admin()?;

    let client_ip = extract_real_ip_with_peer(&headers, state.cfg.trust_proxy_headers, peer);
    if !check_ip_rate_limit(
        &state.redis,
        "quota_planner",
        &format!("{}:{}", user.user_id, client_ip),
        30,
        60,
    )
    .await
    .unwrap_or(true)
    {
        return Err(AppError::rate_limited(
            "QUOTA_PLANNER_RATE_LIMITED",
            "Too many quota recommendation requests; try again shortly",
            Some(60),
        )
        .into());
    }

    let lookback_days = req.lookback_days.unwrap_or(14);
    if !(1..=90).contains(&lookback_days) {
        return Err(AppError::bad_request(
            "INVALID_QUOTA_PLANNER_PARAMS",
            "lookback_days must be between 1 and 90",
        )
        .into());
    }

    let strategy = match req.strategy.as_deref() {
        None => QuotaPlannerStrategy::Balanced,
        Some(raw) => QuotaPlannerStrategy::parse(raw).ok_or_else(|| {
            AppError::bad_request(
                "INVALID_QUOTA_PLANNER_PARAMS",
                "strategy must be conservative, balanced, or aggressive",
            )
        })?,
    };
    let (default_eta, _, _) = strategy.defaults();
    let target_utilization = match req.target_utilization {
        None => default_eta,
        Some(v) if v.is_finite() && (0.50..=1.00).contains(&v) => v,
        Some(_) => {
            return Err(AppError::bad_request(
                "INVALID_QUOTA_PLANNER_PARAMS",
                "target_utilization must be between 0.50 and 1.00",
            )
            .into());
        }
    };
    let pool_override = match req.pool_capacity_7d_override {
        None => None,
        Some(ov) => {
            let max_usd = Decimal::from(MAX_QUOTA_LIMIT_USD);
            if ov <= Decimal::ZERO || ov > max_usd {
                return Err(AppError::bad_request(
                    "INVALID_QUOTA_PLANNER_PARAMS",
                    "pool_capacity_7d_override must be greater than 0 and at most 10,000,000 USD",
                )
                .into());
            }
            Some(ov)
        }
    };

    // 1. Live metadata queries (single sequential connection, millisecond-fast, never cached).
    let group_row = sqlx::query(
        r#"
        SELECT id, name, status, rate_multiplier, peak_rate_enabled, require_oauth_only
        FROM groups
        WHERE id = $1 AND deleted_at IS NULL
        "#,
    )
    .bind(group_id)
    .fetch_optional(&state.db)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?
    .ok_or_else(|| AppError::not_found("GROUP_NOT_FOUND", "Group not found"))?;

    let group_name: String = group_row.get("name");
    let group_status: String = group_row.get("status");
    let group_rate_mult: Decimal = group_row.get("rate_multiplier");
    let group_peak_enabled: bool = group_row.get("peak_rate_enabled");
    let group_require_oauth_only: bool = group_row.get("require_oauth_only");

    let active_group_ids: HashSet<i64> = sqlx::query_scalar::<_, i64>(
        "SELECT id FROM groups WHERE deleted_at IS NULL AND status = 'active'",
    )
    .fetch_all(&state.db)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?
    .into_iter()
    .collect();

    let team_rows = sqlx::query(
        r#"
        SELECT t.id, t.name, t.default_quota_1d, t.default_quota_7d,
               (
                   SELECT COUNT(DISTINCT gid)::bigint
                   FROM (
                       SELECT tg2.group_id AS gid
                       FROM team_groups tg2
                       JOIN groups g2 ON g2.id = tg2.group_id AND g2.deleted_at IS NULL AND g2.status = 'active'
                       WHERE tg2.team_id = t.id
                       UNION
                       SELECT t.default_group_id AS gid
                       FROM groups g3
                       WHERE t.default_group_id IS NOT NULL
                         AND g3.id = t.default_group_id
                         AND g3.deleted_at IS NULL
                         AND g3.status = 'active'
                   ) bound_g
               ) AS active_group_count,
               (
                   SELECT COUNT(*)::bigint
                   FROM team_members tm
                   JOIN users u ON u.id = tm.user_id
                   WHERE tm.team_id = t.id
                     AND tm.join_status = 'active'
                     AND u.deleted_at IS NULL
                     AND u.status = 'active'
                     AND u.role != 'admin'
               ) AS active_member_count
        FROM teams t
        WHERE t.deleted_at IS NULL
          AND t.status = 'active'
          AND (
              (t.default_group_id IS NOT NULL AND t.default_group_id = $1)
              OR EXISTS (
                  SELECT 1 FROM team_groups tg
                  WHERE tg.team_id = t.id AND tg.group_id = $1
              )
          )
        ORDER BY t.id ASC
        "#,
    )
    .bind(group_id)
    .fetch_all(&state.db)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;

    let mut bound_team_ids: Vec<i64> = Vec::with_capacity(team_rows.len());
    let mut bound_teams_json: Vec<serde_json::Value> = Vec::with_capacity(team_rows.len());
    for r in &team_rows {
        let tid: i64 = r.get("id");
        let active_group_cnt: i64 = r.get("active_group_count");
        bound_team_ids.push(tid);
        bound_teams_json.push(json!({
            "id": tid,
            "name": r.get::<String, _>("name"),
            "default_quota_1d": r.get::<Option<Decimal>, _>("default_quota_1d"),
            "default_quota_7d": r.get::<Option<Decimal>, _>("default_quota_7d"),
            "is_multi_group": active_group_cnt > 1,
            "member_count": r.get::<i64, _>("active_member_count"),
        }));
    }

    let bound_user_rows = if bound_team_ids.is_empty() {
        Vec::new()
    } else {
        sqlx::query(
            r#"
            SELECT u.id, u.email, u.username,
                   u.quota_limit_1d, u.quota_limit_7d, u.quota_customized,
                   tm.team_id, t.name AS team_name
            FROM users u
            JOIN team_members tm ON tm.user_id = u.id
            JOIN teams t ON t.id = tm.team_id AND t.deleted_at IS NULL AND t.status = 'active'
            WHERE tm.team_id = ANY($1)
              AND tm.join_status = 'active'
              AND u.deleted_at IS NULL
              AND u.status = 'active'
              AND u.role != 'admin'
            ORDER BY u.id ASC
            "#,
        )
        .bind(&bound_team_ids)
        .fetch_all(&state.db)
        .await
        .map_err(|e| AppError::Database(e.to_string()))?
    };

    let admin_user_ids: HashSet<i64> = sqlx::query_scalar::<_, i64>(
        "SELECT id FROM users WHERE role = 'admin' AND status = 'active' AND deleted_at IS NULL",
    )
    .fetch_all(&state.db)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?
    .into_iter()
    .collect();

    // 2. Live scheduler snapshot inspection for group accounts & candidate global plan-median accounts.
    let now = Utc::now();
    let now_bucket = now.timestamp().div_euclid(20);
    let now_bucket_end_sec = (now_bucket + 1) * 20;
    let now_bucket_end = DateTime::from_timestamp(now_bucket_end_sec, 0).unwrap_or(now);
    let upper_ts = now_bucket_end + Duration::seconds(60);

    let tz = state.cfg.timezone;
    let today_biz_date = now.with_timezone(&tz).date_naive();
    let today_start = business_date_midnight_utc(today_biz_date, tz);
    let today_start_epoch = today_start.timestamp();

    let snap = state.snapshots.load();
    let settings = state.settings.load();
    let group_accounts = snap
        .by_group
        .get(&group_id)
        .cloned()
        .unwrap_or_default();

    let mut group_account_metas: Vec<(Arc<AccountSnapshot>, AccountEvalMeta, Vec<i64>)> =
        Vec::with_capacity(group_accounts.len());
    // Collect ALL healthy OAuth plan_types in this group so global plan-median fallback
    // still works if a group account's snapshot_valid_for_estimation=true has $0 local window cost.
    let mut group_healthy_plans: HashSet<String> = HashSet::new();
    let mut shared_account_ids: Vec<i64> = Vec::new();
    let mut group_account_id_set: HashSet<i64> = HashSet::with_capacity(group_accounts.len());

    for acc in &group_accounts {
        group_account_id_set.insert(acc.id);
        let meta = evaluate_account_for_quota_planner(
            acc,
            &settings.quota_auto_pause,
            group_require_oauth_only,
            now,
            now_bucket_end,
        );
        let mut eff_groups: Vec<i64> = acc
            .group_ids
            .iter()
            .copied()
            .filter(|gid| active_group_ids.contains(gid) || *gid == group_id)
            .collect();
        if !eff_groups.contains(&group_id) {
            eff_groups.push(group_id);
        }
        eff_groups.sort_unstable();
        eff_groups.dedup();
        if meta.healthy_for_group && eff_groups.len() > 1 {
            shared_account_ids.push(acc.id);
        }
        if meta.healthy_for_group
            && acc.auth_type.is_codex_oauth_like()
            && let Some(plan) = acc
                .plan_type()
                .map(|p| p.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
        {
            group_healthy_plans.insert(plan);
        }
        group_account_metas.push((acc.clone(), meta, eff_groups));
    }

    let mut global_candidate_metas: Vec<(Arc<AccountSnapshot>, AccountEvalMeta, String)> = Vec::new();
    if !group_healthy_plans.is_empty() {
        for acc in &snap.accounts {
            if group_account_id_set.contains(&acc.id) || !acc.auth_type.is_codex_oauth_like() {
                continue;
            }
            let Some(plan_norm) = acc
                .plan_type()
                .map(|p| p.trim().to_ascii_lowercase())
                .filter(|p| group_healthy_plans.contains(p))
            else {
                continue;
            };
            let meta = evaluate_account_for_quota_planner(
                acc,
                &settings.quota_auto_pause,
                false,
                now,
                now_bucket_end,
            );
            if meta.healthy_for_group && meta.snapshot_valid_for_estimation {
                global_candidate_metas.push((acc.clone(), meta, plan_norm));
            }
        }
    }

    // Build deterministic window query list + cache key signature.
    let mut win_query_items: Vec<(i64, DateTime<Utc>, DateTime<Utc>)> = Vec::new();
    for (acc, meta, _) in &group_account_metas {
        if meta.healthy_for_group
            && meta.snapshot_valid_for_estimation
            && let Some(end) = meta.window_end
        {
            win_query_items.push((acc.id, meta.window_start, end));
        }
    }
    for (acc, meta, _) in &global_candidate_metas {
        if let Some(end) = meta.window_end {
            win_query_items.push((acc.id, meta.window_start, end));
        }
    }
    win_query_items.sort_by_key(|(id, _, _)| *id);
    shared_account_ids.sort_unstable();
    shared_account_ids.dedup();

    use std::hash::{Hash, Hasher};
    let mut sig_hasher = std::collections::hash_map::DefaultHasher::new();
    win_query_items.len().hash(&mut sig_hasher);
    for &(aid, ws, we) in &win_query_items {
        aid.hash(&mut sig_hasher);
        ws.timestamp().hash(&mut sig_hasher);
        we.timestamp().min(now_bucket_end_sec).hash(&mut sig_hasher);
    }
    shared_account_ids.len().hash(&mut sig_hasher);
    for &sid in &shared_account_ids {
        sid.hash(&mut sig_hasher);
    }
    let accounts_sig = sig_hasher.finish();

    let cache_key = if lookback_days == 1 {
        format!("qp:{group_id}:1:b{now_bucket}:{accounts_sig:x}")
    } else {
        format!("qp:{group_id}:{lookback_days}:d{today_start_epoch}:{accounts_sig:x}")
    };

    // 3. Singleflight-protected 20s L1 cache for raw `usage_logs` aggregations (never caches failures).
    let agg: Arc<QuotaPlannerUsageAggregate> = if let Some(cached) = state.quota_planner_l1.get(&cache_key) {
        cached
    } else {
        if state.quota_planner_sf.len() > 256 {
            state
                .quota_planner_sf
                .retain(|_, v| Arc::strong_count(v) > 1);
        }
        let sf_lock = state
            .quota_planner_sf
            .entry(cache_key.clone())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone();
        let _sf_guard = sf_lock.lock().await;
        if let Some(cached) = state.quota_planner_l1.get(&cache_key) {
            cached
        } else {
            let tz_name = tz.name();
            let usage_since = if lookback_days == 1 {
                now_bucket_end - Duration::hours(24)
            } else {
                let first_biz_date = today_biz_date - Duration::days(i64::from(lookback_days));
                business_date_midnight_utc(first_biz_date, tz)
            };

            let group_usage_fut = async {
                if lookback_days == 1 {
                    let rows = sqlx::query(
                        r#"
                        SELECT l.user_id,
                               COALESCE(SUM(l.actual_cost), 0) AS actual_cost,
                               COALESCE(SUM(l.total_cost), 0) AS total_cost
                        FROM usage_logs l
                        WHERE l.group_id = $1
                          AND l.created_at >= $2
                          AND l.created_at <= $3
                        GROUP BY l.user_id
                        "#,
                    )
                    .bind(group_id)
                    .bind(usage_since)
                    .bind(upper_ts)
                    .fetch_all(&state.db)
                    .await?;

                    let mut user_daily: HashMap<i64, Vec<UserDailyPoint>> = HashMap::new();
                    let mut sum_actual = Decimal::ZERO;
                    let mut sum_total = Decimal::ZERO;
                    for r in rows {
                        let uid: i64 = r.get("user_id");
                        let ac: Decimal = r.get("actual_cost");
                        let tc: Decimal = r.get("total_cost");
                        sum_actual += ac;
                        sum_total += tc;
                        if let Some(v) = ac.to_f64()
                            && v > 0.0
                        {
                            user_daily.insert(
                                uid,
                                vec![UserDailyPoint {
                                    day: today_biz_date,
                                    cost: v,
                                }],
                            );
                        }
                    }
                    Ok::<_, sqlx::Error>((
                        WindowMode::RollingFallback,
                        1_i32,
                        0_usize,
                        usage_since,
                        now_bucket_end,
                        user_daily,
                        sum_actual,
                        sum_total,
                    ))
                } else {
                    let first_biz_date = today_biz_date - Duration::days(i64::from(lookback_days));
                    let last_full_biz_date = today_biz_date - Duration::days(1);
                    let rows = sqlx::query(
                        r#"
                        SELECT l.user_id,
                               (l.created_at >= $5) AS is_today,
                               (l.created_at AT TIME ZONE $4)::date AS biz_day,
                               COALESCE(SUM(l.actual_cost), 0) AS actual_cost,
                               COALESCE(SUM(l.total_cost), 0) AS total_cost
                        FROM usage_logs l
                        WHERE l.group_id = $1
                          AND l.created_at >= $2
                          AND l.created_at <= $3
                        GROUP BY l.user_id, (l.created_at >= $5), (l.created_at AT TIME ZONE $4)::date
                        "#,
                    )
                    .bind(group_id)
                    .bind(usage_since)
                    .bind(upper_ts)
                    .bind(tz_name)
                    .bind(today_start)
                    .fetch_all(&state.db)
                    .await?;

                    let mut full_user_daily: HashMap<i64, Vec<UserDailyPoint>> = HashMap::new();
                    let mut full_actual = Decimal::ZERO;
                    let mut full_total = Decimal::ZERO;

                    let mut today_user_sum: HashMap<i64, f64> = HashMap::new();
                    let mut today_actual = Decimal::ZERO;
                    let mut today_total = Decimal::ZERO;

                    for r in rows {
                        let uid: i64 = r.get("user_id");
                        let is_today: bool = r.get("is_today");
                        let biz_day: NaiveDate = r.get("biz_day");
                        let ac: Decimal = r.get("actual_cost");
                        let tc: Decimal = r.get("total_cost");
                        if is_today {
                            today_actual += ac;
                            today_total += tc;
                            if let Some(v) = ac.to_f64()
                                && v > 0.0
                            {
                                *today_user_sum.entry(uid).or_insert(0.0) += v;
                            }
                        } else if biz_day >= first_biz_date && biz_day <= last_full_biz_date {
                            full_actual += ac;
                            full_total += tc;
                            if let Some(v) = ac.to_f64()
                                && v > 0.0
                            {
                                full_user_daily
                                    .entry(uid)
                                    .or_default()
                                    .push(UserDailyPoint {
                                        day: biz_day,
                                        cost: v,
                                    });
                            }
                        }
                    }

                    if full_actual > Decimal::ZERO || today_actual <= Decimal::ZERO {
                        let complete_weeks =
                            count_complete_iso_weeks(first_biz_date, last_full_biz_date);
                        Ok((
                            WindowMode::FullDays,
                            lookback_days,
                            complete_weeks,
                            usage_since,
                            today_start,
                            full_user_daily,
                            full_actual,
                            full_total,
                        ))
                    } else {
                        let mut fallback_daily: HashMap<i64, Vec<UserDailyPoint>> = HashMap::new();
                        for (uid, cost) in today_user_sum {
                            if cost > 0.0 {
                                fallback_daily.insert(
                                    uid,
                                    vec![UserDailyPoint {
                                        day: today_biz_date,
                                        cost,
                                    }],
                                );
                            }
                        }
                        Ok((
                            WindowMode::RollingFallback,
                            1_i32,
                            0_usize,
                            today_start,
                            now_bucket_end,
                            fallback_daily,
                            today_actual,
                            today_total,
                        ))
                    }
                }
            };

            let acc_window_fut = async {
                if win_query_items.is_empty() {
                    return Ok::<HashMap<i64, Decimal>, sqlx::Error>(HashMap::new());
                }
                let acc_ids: Vec<i64> = win_query_items.iter().map(|(id, _, _)| *id).collect();
                let win_starts: Vec<DateTime<Utc>> =
                    win_query_items.iter().map(|(_, s, _)| *s).collect();
                let win_ends: Vec<DateTime<Utc>> =
                    win_query_items.iter().map(|(_, _, e)| *e).collect();
                let min_win_start = win_starts
                    .iter()
                    .copied()
                    .min()
                    .unwrap_or_else(|| now - Duration::days(7));
                let rows = sqlx::query(
                    r#"
                    WITH account_windows AS (
                        SELECT * FROM UNNEST($1::bigint[], $2::timestamptz[], $3::timestamptz[])
                            AS t(account_id, window_start, window_end)
                    )
                    SELECT l.account_id,
                           COALESCE(SUM(l.total_cost), 0) AS total_cost
                    FROM usage_logs l
                    JOIN account_windows w ON w.account_id = l.account_id
                    WHERE l.created_at >= $4
                      AND l.created_at <= $5
                      AND l.created_at >= w.window_start
                      AND l.created_at <= w.window_end
                    GROUP BY l.account_id
                    "#,
                )
                .bind(&acc_ids)
                .bind(&win_starts)
                .bind(&win_ends)
                .bind(min_win_start)
                .bind(upper_ts)
                .fetch_all(&state.db)
                .await?;

                let mut map = HashMap::with_capacity(rows.len());
                for r in rows {
                    map.insert(r.get::<i64, _>("account_id"), r.get::<Decimal, _>("total_cost"));
                }
                Ok(map)
            };

            let shared_fut = async {
                if shared_account_ids.is_empty() {
                    return Ok::<HashMap<i64, HashMap<i64, Decimal>>, sqlx::Error>(HashMap::new());
                }
                let rows = sqlx::query(
                    r#"
                    SELECT l.account_id,
                           l.group_id,
                           COALESCE(SUM(l.total_cost), 0) AS total_cost
                    FROM usage_logs l
                    WHERE l.account_id = ANY($1)
                      AND l.created_at >= $2
                      AND l.created_at <= $3
                    GROUP BY l.account_id, l.group_id
                    "#,
                )
                .bind(&shared_account_ids)
                .bind(usage_since)
                .bind(upper_ts)
                .fetch_all(&state.db)
                .await?;

                let mut map: HashMap<i64, HashMap<i64, Decimal>> = HashMap::new();
                for r in rows {
                    let aid: i64 = r.get("account_id");
                    let gid: i64 = r.get("group_id");
                    let tc: Decimal = r.get("total_cost");
                    map.entry(aid).or_default().insert(gid, tc);
                }
                Ok(map)
            };

            let (group_usage_res, account_window_total_cost, shared_account_group_cost) =
                tokio::try_join!(group_usage_fut, acc_window_fut, shared_fut)
                    .map_err(|e| AppError::Database(e.to_string()))?;

            let (
                window_mode,
                effective_lookback_days,
                complete_iso_weeks_in_window,
                window_start,
                window_end,
                user_daily_actual,
                group_window_actual_cost,
                group_window_total_cost,
            ) = group_usage_res;

            let built = Arc::new(QuotaPlannerUsageAggregate {
                window_mode,
                effective_lookback_days,
                complete_iso_weeks_in_window,
                window_start,
                window_end,
                user_daily_actual,
                group_window_actual_cost,
                group_window_total_cost,
                account_window_total_cost,
                shared_account_group_cost,
            });
            state.quota_planner_l1.insert(cache_key, built.clone());
            built
        }
    };

    // 4. Assemble planner inputs from live metadata + cached usage aggregations.
    let base_mult_f64 = group_rate_mult.to_f64().unwrap_or(1.0);
    let effective_group_multiplier = if group_peak_enabled
        && agg.group_window_total_cost > Decimal::ZERO
        && agg.group_window_actual_cost > Decimal::ZERO
    {
        let ratio = agg.group_window_actual_cost.to_f64().unwrap_or(0.0)
            / agg.group_window_total_cost.to_f64().unwrap_or(1.0);
        if ratio.is_finite() && ratio > 0.0 {
            ratio
        } else {
            base_mult_f64
        }
    } else {
        base_mult_f64
    };

    let mut account_inputs: Vec<AccountCapacityInput> = Vec::with_capacity(group_account_metas.len());
    for (acc, meta, eff_groups) in &group_account_metas {
        let group_share = if eff_groups.len() <= 1 {
            1.0
        } else if let Some(by_g) = agg.shared_account_group_cost.get(&acc.id) {
            let eff_total: f64 = eff_groups
                .iter()
                .map(|gid| {
                    by_g.get(gid)
                        .and_then(|d| d.to_f64())
                        .filter(|v| v.is_finite() && *v > 0.0)
                        .unwrap_or(0.0)
                })
                .sum();
            if eff_total > 0.0 {
                let this_g = by_g
                    .get(&group_id)
                    .and_then(|d| d.to_f64())
                    .filter(|v| v.is_finite() && *v > 0.0)
                    .unwrap_or(0.0);
                (this_g / eff_total).clamp(0.0, 1.0)
            } else {
                1.0 / eff_groups.len() as f64
            }
        } else {
            1.0 / eff_groups.len() as f64
        };

        let win_total_cost = agg
            .account_window_total_cost
            .get(&acc.id)
            .copied()
            .unwrap_or(Decimal::ZERO);

        account_inputs.push(AccountCapacityInput {
            account_id: acc.id,
            name: acc.name.clone(),
            auth_type: acc.auth_type.as_str().to_string(),
            plan_type: acc.plan_type().map(ToString::to_string),
            runtime_status: runtime_status_str(meta.runtime_status).to_string(),
            healthy_for_group: meta.healthy_for_group,
            is_oauth_like: acc.auth_type.is_codex_oauth_like(),
            usage_7d_percent: meta.usage_7d_percent,
            snapshot_valid_for_estimation: meta.snapshot_valid_for_estimation,
            window_minutes: meta.window_minutes,
            window_total_cost: win_total_cost,
            effective_pause_7d_threshold: meta.effective_pause_7d_threshold,
            group_share,
            codex_7d_reset_at: acc
                .extra
                .get("codex_7d_reset_at")
                .and_then(|v| v.as_str())
                .map(ToString::to_string),
        });
    }

    let mut global_plan_samples: Vec<GlobalPlanObservedSample> = Vec::new();
    for (acc, meta, plan_norm) in &global_candidate_metas {
        let win_cost = agg
            .account_window_total_cost
            .get(&acc.id)
            .and_then(|d| d.to_f64())
            .unwrap_or(0.0);
        if let Some(pct) = meta.usage_7d_percent
            && let Some(raw_full) =
                compute_observed_raw_full_7d(win_cost, pct, meta.window_minutes)
        {
            global_plan_samples.push(GlobalPlanObservedSample {
                plan_type_norm: plan_norm.clone(),
                raw_100_capacity: raw_full,
            });
        }
    }

    let mut bound_user_id_set: HashSet<i64> = HashSet::with_capacity(bound_user_rows.len());
    let mut bound_users: Vec<UserHistoryInput> = Vec::with_capacity(bound_user_rows.len());
    for r in &bound_user_rows {
        let uid: i64 = r.get("id");
        bound_user_id_set.insert(uid);
        bound_users.push(UserHistoryInput {
            user_id: uid,
            email: r.get("email"),
            username: r.get("username"),
            team_id: r.get("team_id"),
            team_name: r.get("team_name"),
            quota_limit_1d: r.get("quota_limit_1d"),
            quota_limit_7d: r.get("quota_limit_7d"),
            quota_customized: r.get("quota_customized"),
            daily_costs: agg.user_daily_actual.get(&uid).cloned().unwrap_or_default(),
        });
    }

    let mut admin_daily_costs: Vec<UserDailyPoint> = Vec::new();
    let mut other_hist_sum = 0.0_f64;
    for (&uid, pts) in &agg.user_daily_actual {
        if bound_user_id_set.contains(&uid) {
            continue;
        }
        if admin_user_ids.contains(&uid) {
            admin_daily_costs.extend_from_slice(pts);
        } else {
            other_hist_sum += pts.iter().map(|p| p.cost.max(0.0)).sum::<f64>();
        }
    }
    let other_historical_cost = Decimal::try_from(other_hist_sum)
        .unwrap_or(Decimal::ZERO)
        .round_dp(4);

    let plan = plan_group_quota(&GroupQuotaPlanInput {
        lookback_days,
        effective_lookback_days: agg.effective_lookback_days,
        window_mode: agg.window_mode,
        complete_iso_weeks_in_window: agg.complete_iso_weeks_in_window,
        strategy,
        target_utilization,
        pool_capacity_7d_override: pool_override,
        skip_customized_users: req.skip_customized_users,
        effective_group_multiplier,
        accounts: account_inputs,
        global_plan_samples,
        bound_users,
        admin_daily_costs,
        other_historical_cost,
    });

    let effective_mult_rounded = (effective_group_multiplier * 10_000.0).round() / 10_000.0;

    Ok(Json(json!({
        "group": {
            "id": group_id,
            "name": group_name,
            "status": group_status,
            "rate_multiplier": group_rate_mult,
            "peak_rate_enabled": group_peak_enabled,
            "require_oauth_only": group_require_oauth_only,
            "effective_multiplier": effective_mult_rounded,
        },
        "params": {
            "lookback_days": lookback_days,
            "effective_lookback_days": agg.effective_lookback_days,
            "strategy": strategy.as_str(),
            "target_utilization": target_utilization,
            "wake_up_prior": plan.wake_up_prior,
            "max_oversubscription": plan.max_oversubscription,
            "skip_customized_users": req.skip_customized_users,
            "timezone": tz.name(),
            "window_mode": agg.window_mode.as_str(),
            "window_start": agg.window_start.to_rfc3339(),
            "window_end": agg.window_end.to_rfc3339(),
        },
        "pool": plan.pool,
        "recommendation": plan.recommendation,
        "simulation": plan.simulation,
        "bound_teams": bound_teams_json,
    })))
}

/// Apply recommended (or admin-tuned) uniform 1d/7d quotas to bound active non-admin members
/// (and optionally bound active teams' default 1d/7d quotas) using deadlock-safe lock order.
pub async fn apply_group_quota_recommendation(
    State(state): State<AppState>,
    user: AuthUser,
    OptionalPeerAddr(peer): OptionalPeerAddr,
    headers: HeaderMap,
    AppPath(group_id): AppPath<i64>,
    AppJson(req): AppJson<ApplyGroupQuotaReq>,
) -> ApiResult<Json<serde_json::Value>> {
    user.require_admin()?;

    if req.quota_limit_1d.is_none() && req.quota_limit_7d.is_none() {
        return Err(AppError::bad_request(
            "INVALID_QUOTA_PLANNER_PARAMS",
            "At least one of quota_limit_1d or quota_limit_7d must be provided",
        )
        .into());
    }

    let q1 = match req.quota_limit_1d {
        None => None,
        Some(v) => {
            let validated = validate_quota_limit(Some(v))?;
            if validated.map(|d| d <= Decimal::ZERO).unwrap_or(true) {
                return Err(AppError::bad_request(
                    "INVALID_QUOTA_PLANNER_PARAMS",
                    "quota_limit_1d must be strictly greater than 0",
                )
                .into());
            }
            validated
        }
    };
    let q7 = match req.quota_limit_7d {
        None => None,
        Some(v) => {
            let validated = validate_quota_limit(Some(v))?;
            if validated.map(|d| d <= Decimal::ZERO).unwrap_or(true) {
                return Err(AppError::bad_request(
                    "INVALID_QUOTA_PLANNER_PARAMS",
                    "quota_limit_7d must be strictly greater than 0",
                )
                .into());
            }
            validated
        }
    };
    if let (Some(d1), Some(d7)) = (q1, q7)
        && d1 > d7
    {
        return Err(AppError::bad_request(
            "INVALID_QUOTA_PLANNER_PARAMS",
            "Daily quota limit cannot exceed weekly quota limit",
        )
        .into());
    }

    if let Some(days) = req.lookback_days
        && !(1..=90).contains(&days)
    {
        return Err(AppError::bad_request(
            "INVALID_QUOTA_PLANNER_PARAMS",
            "lookback_days must be between 1 and 90",
        )
        .into());
    }
    let audit_strategy = match req.strategy.as_deref() {
        None => None,
        Some(raw) => Some(
            QuotaPlannerStrategy::parse(raw)
                .ok_or_else(|| {
                    AppError::bad_request(
                        "INVALID_QUOTA_PLANNER_PARAMS",
                        "strategy must be conservative, balanced, or aggressive",
                    )
                })?
                .as_str(),
        ),
    };

    let mut tx = state
        .db
        .begin()
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    // Deadlock-safe lock order: groups (FOR SHARE) -> teams (ORDER BY id ASC) -> users (ORDER BY id ASC FOR UPDATE OF u)
    let group_row = sqlx::query(
        "SELECT id, name, status FROM groups WHERE id = $1 AND deleted_at IS NULL FOR SHARE",
    )
    .bind(group_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?
    .ok_or_else(|| AppError::not_found("GROUP_NOT_FOUND", "Group not found"))?;

    let group_name: String = group_row.get("name");
    let group_status: String = group_row.get("status");
    if group_status != "active" {
        return Err(AppError::conflict(
            "GROUP_DISABLED",
            "Target routing group is disabled and cannot be used for batch quota updates",
        )
        .into());
    }

    let bound_team_ids: Vec<i64> = if req.sync_bound_teams_default_quota {
        sqlx::query_scalar(
            r#"
            SELECT t.id
            FROM teams t
            WHERE t.deleted_at IS NULL
              AND t.status = 'active'
              AND (
                  (t.default_group_id IS NOT NULL AND t.default_group_id = $1)
                  OR EXISTS (
                      SELECT 1 FROM team_groups tg
                      WHERE tg.team_id = t.id AND tg.group_id = $1
                  )
              )
            ORDER BY t.id ASC
            FOR UPDATE
            "#,
        )
        .bind(group_id)
        .fetch_all(&mut *tx)
        .await
        .map_err(|e| AppError::Database(e.to_string()))?
    } else {
        sqlx::query_scalar(
            r#"
            SELECT t.id
            FROM teams t
            WHERE t.deleted_at IS NULL
              AND t.status = 'active'
              AND (
                  (t.default_group_id IS NOT NULL AND t.default_group_id = $1)
                  OR EXISTS (
                      SELECT 1 FROM team_groups tg
                      WHERE tg.team_id = t.id AND tg.group_id = $1
                  )
              )
            ORDER BY t.id ASC
            FOR SHARE
            "#,
        )
        .bind(group_id)
        .fetch_all(&mut *tx)
        .await
        .map_err(|e| AppError::Database(e.to_string()))?
    };

    let mut updated_team_ids: Vec<i64> = Vec::new();
    if req.sync_bound_teams_default_quota && !bound_team_ids.is_empty() {
        updated_team_ids = sqlx::query_scalar(
            r#"
            UPDATE teams SET
                default_quota_1d = COALESCE($2, default_quota_1d),
                default_quota_7d = COALESCE($3, default_quota_7d),
                updated_at = now()
            WHERE id = ANY($1) AND deleted_at IS NULL
            RETURNING id
            "#,
        )
        .bind(&bound_team_ids)
        .bind(q1)
        .bind(q7)
        .fetch_all(&mut *tx)
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;
    }

    let locked_users: Vec<(i64, bool)> = if bound_team_ids.is_empty() {
        Vec::new()
    } else {
        sqlx::query_as(
            r#"
            SELECT u.id, u.quota_customized
            FROM users u
            JOIN team_members tm ON tm.user_id = u.id
            WHERE tm.team_id = ANY($1)
              AND tm.join_status = 'active'
              AND u.deleted_at IS NULL
              AND u.status = 'active'
              AND u.role != 'admin'
            ORDER BY u.id ASC
            FOR UPDATE OF u
            "#,
        )
        .bind(&bound_team_ids)
        .fetch_all(&mut *tx)
        .await
        .map_err(|e| AppError::Database(e.to_string()))?
    };

    let mut target_user_ids: Vec<i64> = Vec::with_capacity(locked_users.len());
    let mut skipped_customized_count: usize = 0;
    for (uid, is_customized) in locked_users {
        if req.skip_customized_users && is_customized {
            skipped_customized_count += 1;
        } else {
            target_user_ids.push(uid);
        }
    }

    type UpdatedUserQuotaRow = (
        i64,
        Option<Decimal>,
        Option<Decimal>,
        Option<Decimal>,
        Option<Decimal>,
    );
    let mark_customized = !req.sync_bound_teams_default_quota;
    let updated_users: Vec<UpdatedUserQuotaRow> =
        if target_user_ids.is_empty() {
            Vec::new()
        } else {
            sqlx::query_as(
                r#"
                UPDATE users SET
                    quota_limit_1d = COALESCE($2, quota_limit_1d),
                    quota_limit_7d = COALESCE($3, quota_limit_7d),
                    initial_zero_lifted = TRUE,
                    quota_customized = CASE WHEN $4 THEN TRUE ELSE quota_customized END,
                    updated_at = now()
                WHERE id = ANY($1) AND deleted_at IS NULL AND role != 'admin'
                RETURNING id, quota_limit_5h, quota_limit_1d, quota_limit_7d, quota_limit_total
                "#,
            )
            .bind(&target_user_ids)
            .bind(q1)
            .bind(q7)
            .bind(mark_customized)
            .fetch_all(&mut *tx)
            .await
            .map_err(|e| AppError::Database(e.to_string()))?
        };

    tx.commit()
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    for &(uid, l5, l1, l7, lt) in &updated_users {
        state
            .sync_user_quota_decimals_in_place(uid, l5, l1, l7, lt)
            .await;
    }

    if !updated_users.is_empty() || !updated_team_ids.is_empty() {
        state.caches.invalidate_all_auth();
        state
            .publish_invalidation_cluster(&InvalidationEvent::AuthAll)
            .await;
    }

    let ip = extract_real_ip_with_peer(&headers, state.cfg.trust_proxy_headers, peer);
    audit_or_warn(
        &state,
        &user,
        "group.apply_quota_recommendation",
        "group",
        Some(&group_id.to_string()),
        json!({
            "group_name": group_name,
            "quota_limit_1d": q1,
            "quota_limit_7d": q7,
            "sync_bound_teams_default_quota": req.sync_bound_teams_default_quota,
            "skip_customized_users": req.skip_customized_users,
            "updated_user_count": updated_users.len(),
            "skipped_customized_count": skipped_customized_count,
            "updated_team_count": updated_team_ids.len(),
            "updated_team_ids": updated_team_ids,
            "lookback_days": req.lookback_days,
            "strategy": audit_strategy,
        }),
        &ip,
    )
    .await;

    Ok(Json(json!({
        "applied": true,
        "updated_user_count": updated_users.len(),
        "skipped_customized_count": skipped_customized_count,
        "updated_team_count": updated_team_ids.len(),
        "quota_limit_1d": q1,
        "quota_limit_7d": q7,
    })))
}

// =============================================================================
// Static Proxies / IPs (<= 5 accounts capacity guardrail)
// =============================================================================

pub async fn list_proxies(
    State(state): State<AppState>,
    user: AuthUser,
) -> ApiResult<Json<serde_json::Value>> {
    user.require_admin()?;
    let rows = sqlx::query(
        r#"
        SELECT p.id, p.name, p.protocol, p.host, p.port, p.username,
               (p.password_encrypted IS NOT NULL) AS has_password,
               p.status, p.max_accounts,
               p.expires_at, p.expiry_warn_days, p.fallback_mode, p.backup_proxy_id,
               p.last_exit_ip, p.last_geo, p.last_latency_ms, p.last_quality_grade,
               p.last_quality_score, p.last_checked_at, p.created_at,
               COALESCE(ac.account_count, 0)::bigint AS account_count
        FROM proxies p
        LEFT JOIN (
            SELECT proxy_id, COUNT(*)::bigint AS account_count
            FROM accounts
            WHERE deleted_at IS NULL AND proxy_id IS NOT NULL
            GROUP BY proxy_id
        ) ac ON ac.proxy_id = p.id
        WHERE p.deleted_at IS NULL
        ORDER BY p.id ASC
        LIMIT 500
        "#,
    )
    .fetch_all(&state.db)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;

    let items: Vec<serde_json::Value> = rows
        .into_iter()
        .map(|r| {
            let proxy_id: i64 = r.get("id");
            let acc_cnt: i64 = r.get("account_count");
            let max_acc: i32 = r.get("max_accounts");
            json!({
                "id": proxy_id,
                "name": r.get::<String, _>("name"),
                "protocol": r.get::<String, _>("protocol"),
                "host": r.get::<String, _>("host"),
                "port": r.get::<i32, _>("port"),
                "username": r.get::<Option<String>, _>("username"),
                "has_password": r.get::<bool, _>("has_password"),
                "status": r.get::<String, _>("status"),
                "max_accounts": max_acc,
                "expires_at": r.get::<Option<DateTime<Utc>>, _>("expires_at"),
                "expiry_warn_days": r.get::<i32, _>("expiry_warn_days"),
                "fallback_mode": r.get::<String, _>("fallback_mode"),
                "backup_proxy_id": r.get::<Option<i64>, _>("backup_proxy_id"),
                "last_exit_ip": r.get::<Option<String>, _>("last_exit_ip"),
                "last_geo": r.get::<Option<String>, _>("last_geo"),
                "last_latency_ms": r.get::<Option<i32>, _>("last_latency_ms"),
                "last_quality_grade": r.get::<Option<String>, _>("last_quality_grade"),
                "last_quality_score": r.get::<Option<i32>, _>("last_quality_score"),
                "last_checked_at": r.get::<Option<DateTime<Utc>>, _>("last_checked_at"),
                "account_count": acc_cnt,
                "over_capacity_warning": acc_cnt > i64::from(max_acc),
                "h1_fallback_remaining_secs": state.http_pool.proxy_h1_fallback_remaining_secs(proxy_id),
            })
        })
        .collect();
    Ok(Json(json!({ "proxies": items })))
}

#[derive(Debug, Deserialize)]
pub struct CreateProxyReq {
    pub name: String,
    #[serde(default = "default_proto")]
    pub protocol: String,
    pub host: String,
    pub port: i32,
    pub username: Option<String>,
    pub password: Option<String>,
    pub max_accounts: Option<i32>,
    pub expires_at: Option<DateTime<Utc>>,
    pub expiry_warn_days: Option<i32>,
    pub backup_proxy_id: Option<i64>,
    #[serde(default = "default_fallback")]
    pub fallback_mode: String,
}

#[derive(Debug, Deserialize)]
pub struct UpdateProxyReq {
    pub name: Option<String>,
    pub protocol: Option<String>,
    pub host: Option<String>,
    pub port: Option<i32>,
    pub status: Option<String>,
    #[serde(default, deserialize_with = "deserialize_some")]
    pub username: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_some")]
    pub password: Option<Option<String>>,
    pub clear_password: Option<bool>,
    pub max_accounts: Option<i32>,
    pub fallback_mode: Option<String>,
    #[serde(default, deserialize_with = "deserialize_some")]
    pub backup_proxy_id: Option<Option<i64>>,
    #[serde(default, deserialize_with = "deserialize_some")]
    pub expires_at: Option<Option<DateTime<Utc>>>,
    pub expiry_warn_days: Option<i32>,
}

fn default_proto() -> String {
    "http".to_string()
}
fn default_fallback() -> String {
    "none".to_string()
}

pub async fn create_proxy(
    State(state): State<AppState>,
    user: AuthUser,
    OptionalPeerAddr(peer): OptionalPeerAddr,
    headers: HeaderMap,
    AppJson(req): AppJson<CreateProxyReq>,
) -> ApiResult<Json<serde_json::Value>> {
    user.require_admin()?;
    let name = validate_text_field("name", &req.name, 1, 100, "INVALID_PROXY_NAME")?;
    let host = validate_text_field("host", &req.host, 1, 253, "INVALID_PROXY_HOST")?;
    let username = match req.username.as_deref() {
        Some(u) if !u.trim().is_empty() => Some(validate_text_field("username", u, 1, 256, "INVALID_PROXY_CREDENTIALS")?),
        _ => None,
    };
    let password_raw = match req.password.as_deref() {
        Some(p) if !p.is_empty() => {
            reject_nul_bytes("password", p)?;
            if p.chars().count() > 256 {
                return Err(AppError::bad_request(
                    "INVALID_PROXY_CREDENTIALS",
                    "Proxy password must be at most 256 characters",
                )
                .into());
            }
            Some(p)
        }
        _ => None,
    };
    let protocol = match req.protocol.trim() {
        p @ ("http" | "https" | "socks5" | "socks5h") => p,
        _ => {
            return Err(AppError::bad_request(
                "INVALID_PROXY_PROTOCOL",
                "Protocol must be http, https, socks5, or socks5h",
            )
            .into());
        }
    };
    // Aligned with PostgreSQL CHECK (fallback_mode IN ('none','proxy','direct')) (R2-010)
    let fallback_mode = match req.fallback_mode.trim() {
        m @ ("none" | "proxy" | "direct") => m,
        _ => {
            return Err(AppError::bad_request(
                "INVALID_FALLBACK_MODE",
                "fallback_mode must be none, proxy, or direct",
            )
            .into());
        }
    };
    if fallback_mode == "proxy" && req.backup_proxy_id.is_none() {
        return Err(AppError::bad_request(
            "BACKUP_PROXY_REQUIRED",
            "backup_proxy_id is required when fallback_mode is 'proxy'",
        )
        .into());
    }
    if !(1..=65535).contains(&req.port) {
        return Err(AppError::bad_request(
            "INVALID_PROXY_PORT",
            "Proxy port must be between 1 and 65535",
        )
        .into());
    }
    validate_outbound_host_ssrf(&host, req.port as u16).await?;
    let pw_enc = match password_raw {
        Some(p) => Some(encrypt_secret(state.aes_key_ref(), p)?),
        None => None,
    };
    let max_accounts = req.max_accounts.unwrap_or(5).clamp(1, 100);
    let expiry_warn_days = req.expiry_warn_days.unwrap_or(7).clamp(1, 90);

    let mut tx = state
        .db
        .begin()
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    if let Some(backup_id) = req.backup_proxy_id {
        let exists: Option<(i64,)> = sqlx::query_as(
            "SELECT id FROM proxies WHERE id = $1 AND deleted_at IS NULL AND status = 'active' FOR SHARE",
        )
        .bind(backup_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;
        if exists.is_none() {
            return Err(AppError::bad_request(
                "BACKUP_PROXY_NOT_FOUND",
                "backup_proxy_id does not exist or is disabled",
            )
            .into());
        }
    }

    let r = sqlx::query(
        r#"
        INSERT INTO proxies (name, protocol, host, port, username, password_encrypted, max_accounts, expires_at, expiry_warn_days, fallback_mode, backup_proxy_id)
        VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)
        RETURNING id
        "#,
    )
    .bind(&name)
    .bind(protocol)
    .bind(&host)
    .bind(req.port)
    .bind(&username)
    .bind(&pw_enc)
    .bind(max_accounts)
    .bind(req.expires_at)
    .bind(expiry_warn_days)
    .bind(fallback_mode)
    .bind(req.backup_proxy_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| map_pg_unique_or_db(e, "PROXY_ALREADY_EXISTS", "Proxy name already exists"))?;

    let id: i64 = r.get("id");
    tx.commit()
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    state.trigger_scheduler_reload_and_broadcast();
    let ip = extract_real_ip_with_peer(&headers, state.cfg.trust_proxy_headers, peer);
    audit_or_warn(
        &state,
        &user,
        "proxy.create",
        "proxy",
        Some(&id.to_string()),
        json!({
            "name": name,
            "protocol": protocol,
            "host": host,
            "port": req.port,
            "max_accounts": max_accounts,
            "fallback_mode": fallback_mode,
            "backup_proxy_id": req.backup_proxy_id,
        }),
        &ip,
    )
    .await;
    Ok(Json(json!({ "id": id })))
}

pub async fn update_proxy(
    State(state): State<AppState>,
    user: AuthUser,
    OptionalPeerAddr(peer): OptionalPeerAddr,
    headers: HeaderMap,
    AppPath(proxy_id): AppPath<i64>,
    AppJson(req): AppJson<UpdateProxyReq>,
) -> ApiResult<Json<serde_json::Value>> {
    user.require_admin()?;

    // Perform external DNS/SSRF validation BEFORE acquiring the `proxies FOR UPDATE` row lock!
    if req.host.is_some() || req.port.is_some() {
        let cur_hp: Option<(String, i32)> = sqlx::query_as(
            "SELECT host, port FROM proxies WHERE id = $1 AND deleted_at IS NULL",
        )
        .bind(proxy_id)
        .fetch_optional(&state.db)
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;
        let Some((cur_host, cur_port)) = cur_hp else {
            return Err(AppError::not_found("PROXY_NOT_FOUND", "Proxy not found").into());
        };
        let pre_host = match req.host.as_deref() {
            Some(h) => validate_text_field("host", h, 1, 253, "INVALID_PROXY_HOST")?,
            None => cur_host.clone(),
        };
        let pre_port = match req.port {
            Some(p) if (1..=65535).contains(&p) => p,
            Some(_) => {
                return Err(AppError::bad_request(
                    "INVALID_PROXY_PORT",
                    "Proxy port must be between 1 and 65535",
                )
                .into());
            }
            None => cur_port,
        };
        if pre_host != cur_host || pre_port != cur_port {
            validate_outbound_host_ssrf(&pre_host, pre_port as u16).await?;
        }
    }

    let mut tx = state
        .db
        .begin()
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    let cur = sqlx::query(
        r#"
        SELECT name, protocol, host, port, status, username, password_encrypted,
               max_accounts, fallback_mode, backup_proxy_id, expires_at, expiry_warn_days
        FROM proxies
        WHERE id = $1 AND deleted_at IS NULL
        FOR UPDATE
        "#,
    )
    .bind(proxy_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?
    .ok_or_else(|| AppError::not_found("PROXY_NOT_FOUND", "Proxy not found"))?;

    let name = match req.name.as_deref() {
        Some(n) => validate_text_field("name", n, 1, 100, "INVALID_PROXY_NAME")?,
        None => cur.get("name"),
    };
    let protocol = match req.protocol.as_deref() {
        Some(p @ ("http" | "https" | "socks5" | "socks5h")) => p.to_string(),
        Some(_) => {
            return Err(AppError::bad_request(
                "INVALID_PROXY_PROTOCOL",
                "Protocol must be http, https, socks5, or socks5h",
            )
            .into());
        }
        None => cur.get("protocol"),
    };
    let old_host: String = cur.get("host");
    let old_port: i32 = cur.get("port");
    let host = match req.host.as_deref() {
        Some(h) => validate_text_field("host", h, 1, 253, "INVALID_PROXY_HOST")?,
        None => old_host.clone(),
    };
    let port = match req.port {
        Some(p) if (1..=65535).contains(&p) => p,
        Some(_) => {
            return Err(AppError::bad_request(
                "INVALID_PROXY_PORT",
                "Proxy port must be between 1 and 65535",
            )
            .into());
        }
        None => old_port,
    };
    let endpoint_changed = host != old_host || port != old_port;
    let status: String = match req.status.as_deref() {
        Some(s @ ("active" | "disabled")) => s.to_string(),
        Some(_) => {
            return Err(
                AppError::bad_request("INVALID_STATUS", "status must be active or disabled").into(),
            );
        }
        None => cur.get("status"),
    };
    let fallback_mode: String = match req.fallback_mode.as_deref() {
        Some(m @ ("none" | "proxy" | "direct")) => m.to_string(),
        Some(_) => {
            return Err(AppError::bad_request(
                "INVALID_FALLBACK_MODE",
                "fallback_mode must be none, proxy, or direct",
            )
            .into());
        }
        None => cur.get("fallback_mode"),
    };
    let backup_proxy_id: Option<i64> = match req.backup_proxy_id {
        Some(v) => v,
        None => cur.get("backup_proxy_id"),
    };
    if fallback_mode == "proxy" && backup_proxy_id.is_none() {
        return Err(AppError::bad_request(
            "BACKUP_PROXY_REQUIRED",
            "backup_proxy_id is required when fallback_mode is 'proxy'",
        )
        .into());
    }
    if let Some(bid) = backup_proxy_id {
        if bid == proxy_id {
            return Err(AppError::bad_request(
                "BACKUP_PROXY_CYCLE",
                "A proxy cannot reference itself as backup_proxy_id",
            )
            .into());
        }
        let target: Option<(i64, Option<i64>)> = sqlx::query_as(
            "SELECT id, backup_proxy_id FROM proxies WHERE id = $1 AND deleted_at IS NULL AND status = 'active' FOR SHARE",
        )
        .bind(bid)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;
        let Some((_, mut cursor_next)) = target else {
            return Err(AppError::bad_request(
                "BACKUP_PROXY_NOT_FOUND",
                "backup_proxy_id does not exist or is disabled",
            )
            .into());
        };
        // Walk backup chain to prevent cycles (R2-195)
        let mut hops = 0;
        while let Some(next_id) = cursor_next {
            if next_id == proxy_id {
                return Err(AppError::bad_request(
                    "BACKUP_PROXY_CYCLE",
                    "Circular backup_proxy_id chain is not allowed",
                )
                .into());
            }
            hops += 1;
            if hops > 16 {
                return Err(AppError::bad_request(
                    "BACKUP_PROXY_CYCLE",
                    "backup_proxy_id chain is too deep or cyclic",
                )
                .into());
            }
            let row: Option<(Option<i64>,)> = sqlx::query_as(
                "SELECT backup_proxy_id FROM proxies WHERE id = $1 AND deleted_at IS NULL",
            )
            .bind(next_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|e| AppError::Database(e.to_string()))?;
            cursor_next = row.and_then(|(b,)| b);
        }
    }

    // SSRF validation already completed prior to acquiring the row lock above.
    let username: Option<String> = match req.username {
        Some(Some(s)) => {
            let t = s.trim();
            if t.is_empty() {
                None
            } else {
                Some(validate_text_field("username", t, 1, 256, "INVALID_PROXY_CREDENTIALS")?)
            }
        }
        Some(None) => None,
        None => cur.get("username"),
    };
    let pw_enc: Option<String> = if req.clear_password.unwrap_or(false) {
        None
    } else {
        match req.password {
            Some(None) => None,
            Some(Some(ref p)) if p.is_empty() => None,
            Some(Some(ref p)) => {
                reject_nul_bytes("password", p)?;
                if p.chars().count() > 256 {
                    return Err(AppError::bad_request(
                        "INVALID_PROXY_CREDENTIALS",
                        "Proxy password must be at most 256 characters",
                    )
                    .into());
                }
                Some(encrypt_secret(state.aes_key_ref(), p)?)
            }
            None => cur.get("password_encrypted"),
        }
    };
    let max_accounts = req
        .max_accounts
        .map(|m| m.clamp(1, 100))
        .unwrap_or_else(|| cur.get("max_accounts"));
    let expires_at: Option<DateTime<Utc>> = match req.expires_at {
        Some(v) => v,
        None => cur.get("expires_at"),
    };
    let expiry_warn_days: i32 = req
        .expiry_warn_days
        .map(|d| d.clamp(1, 90))
        .unwrap_or_else(|| cur.get("expiry_warn_days"));

    let res = sqlx::query(
        r#"
        UPDATE proxies SET
            name = $2,
            protocol = $3,
            host = $4,
            port = $5,
            status = $6,
            username = $7,
            password_encrypted = $8,
            max_accounts = $9,
            fallback_mode = $10,
            backup_proxy_id = $11,
            expires_at = $12,
            expiry_warn_days = $13,
            updated_at = now()
        WHERE id = $1 AND deleted_at IS NULL
        "#,
    )
    .bind(proxy_id)
    .bind(&name)
    .bind(&protocol)
    .bind(&host)
    .bind(port)
    .bind(&status)
    .bind(&username)
    .bind(&pw_enc)
    .bind(max_accounts)
    .bind(&fallback_mode)
    .bind(backup_proxy_id)
    .bind(expires_at)
    .bind(expiry_warn_days)
    .execute(&mut *tx)
    .await
    .map_err(|e| map_pg_unique_or_db(e, "PROXY_ALREADY_EXISTS", "Proxy name already exists"))?;
    if res.rows_affected() == 0 {
        return Err(AppError::not_found("PROXY_NOT_FOUND", "Proxy not found").into());
    }

    let bound_active_oauth_accounts: i64 = if endpoint_changed {
        sqlx::query_scalar(
            "SELECT COUNT(*)::bigint FROM accounts WHERE proxy_id = $1 AND deleted_at IS NULL AND status = 'active' AND auth_type IN ('oauth', 'codex_pat', 'setup_token')",
        )
        .bind(proxy_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| AppError::Database(e.to_string()))?
    } else {
        0
    };

    tx.commit()
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    state.http_pool.evict_proxy(proxy_id);
    state.ws_pool.evict_proxy(proxy_id);
    state.ewma.reset_proxy(proxy_id);
    state
        .publish_invalidation_cluster(&InvalidationEvent::ProxyEvict { proxy_id })
        .await;
    state.reload_scheduler_snapshot().await;
    state.account_usage_l1.invalidate_all();
    state
        .publish_invalidation_cluster(&InvalidationEvent::Scheduler)
        .await;

    if endpoint_changed && bound_active_oauth_accounts > 0 {
        warn!(
            proxy_id,
            bound_active_oauth_accounts,
            "Proxy endpoint (host/port) changed while active OAuth accounts are bound"
        );
    }

    let ip = extract_real_ip_with_peer(&headers, state.cfg.trust_proxy_headers, peer);
    let mut audit_meta = json!({
            "name": name,
            "protocol": protocol,
            "host": host,
            "port": port,
            "status": status,
            "max_accounts": max_accounts,
            "fallback_mode": fallback_mode,
            "backup_proxy_id": backup_proxy_id,
    });
    if endpoint_changed
        && let Some(obj) = audit_meta.as_object_mut()
    {
        obj.insert("endpoint_changed".into(), json!(true));
        obj.insert(
            "bound_active_oauth_accounts".into(),
            json!(bound_active_oauth_accounts),
        );
    }
    audit_or_warn(
        &state,
        &user,
        "proxy.update",
        "proxy",
        Some(&proxy_id.to_string()),
        audit_meta,
        &ip,
    )
    .await;

    Ok(Json(json!({ "updated": true })))
}

/// Probe proxy exit IP quality profile: real exit IP, geo/ASN/ISP, Residential vs DC/Proxy signals,
/// OpenAI edge reachability & RTT latency (#7639), persisted into `proxies.last_*` columns.
fn build_probe_wreq_proxy(
    proxy_id: i64,
    protocol: &str,
    proxy_url: &str,
) -> Result<wreq::Proxy, AppError> {
    // BE-09: Never echo raw URL parser errors or proxy credentials back to API clients or logs.
    if proxy_url.chars().any(|c| c.is_control()) {
        warn!(proxy_id, protocol, "Invalid proxy URL configuration during probe");
        return Err(AppError::bad_request(
            "INVALID_PROXY_URL",
            "Invalid proxy URL configuration",
        ));
    }
    let wreq_proxy = wreq::Proxy::all(proxy_url).map_err(|_| {
        warn!(proxy_id, protocol, "Invalid proxy URL configuration during probe");
        AppError::bad_request("INVALID_PROXY_URL", "Invalid proxy URL configuration")
    })?;
    let parsed = url::Url::parse(proxy_url).map_err(|_| {
        warn!(proxy_id, protocol, "Invalid proxy URL configuration during probe");
        AppError::bad_request("INVALID_PROXY_URL", "Invalid proxy URL configuration")
    })?;
    if parsed.host_str().is_none() || parsed.port_or_known_default().is_none() {
        warn!(proxy_id, protocol, "Invalid proxy URL configuration during probe");
        return Err(AppError::bad_request(
            "INVALID_PROXY_URL",
            "Invalid proxy URL configuration",
        ));
    }
    Ok(wreq_proxy)
}

pub async fn probe_proxy(
    State(state): State<AppState>,
    user: AuthUser,
    OptionalPeerAddr(peer): OptionalPeerAddr,
    headers: HeaderMap,
    AppPath(proxy_id): AppPath<i64>,
) -> ApiResult<Json<serde_json::Value>> {
    user.require_admin()?;
    let client_ip = extract_real_ip_with_peer(&headers, state.cfg.trust_proxy_headers, peer);
    if !check_ip_rate_limit(
        &state.redis,
        "proxy_probe",
        &format!("{}:{}", user.user_id, client_ip),
        10,
        60,
    )
    .await
    .unwrap_or(true)
    {
        return Err(AppError::rate_limited(
            "PROXY_PROBE_RATE_LIMITED",
            "Too many proxy probe requests; try again shortly",
            Some(60),
        )
        .into());
    }
    let proxy = state
        .snapshots
        .load()
        .proxies
        .get(&proxy_id)
        .cloned()
        .ok_or_else(|| AppError::not_found("PROXY_NOT_FOUND", "Proxy not found"))?;
    let loopback_override_ip = if state.test_upstream_overrides.allow_loopback_proxy_probe {
        proxy
            .host
            .trim_matches(|c| c == '[' || c == ']')
            .parse::<std::net::IpAddr>()
            .ok()
            .filter(|ip| {
                *ip == std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)
                    || *ip == std::net::IpAddr::V6(std::net::Ipv6Addr::LOCALHOST)
            })
    } else {
        None
    };
    let Some(port_u16) = u16::try_from(proxy.port).ok().filter(|&p| p >= 1) else {
        warn!(proxy_id, protocol = %proxy.protocol, "Invalid proxy URL configuration during probe");
        return Err(
            AppError::bad_request("INVALID_PROXY_URL", "Invalid proxy URL configuration").into(),
        );
    };
    let resolved_ip = match loopback_override_ip {
        Some(ip) => ip,
        None => validate_outbound_host_ssrf(&proxy.host, port_u16).await?,
    };

    // Pin validated IP directly & disable redirects to eliminate DNS rebinding / redirect SSRF (R2-007)
    let mut pinned_proxy = (*proxy).clone();
    pinned_proxy.host = match resolved_ip {
        std::net::IpAddr::V6(v6) => format!("[{v6}]"),
        std::net::IpAddr::V4(v4) => v4.to_string(),
    };
    let proxy_url = pinned_proxy.to_proxy_url();
    let wreq_proxy = build_probe_wreq_proxy(proxy_id, &proxy.protocol, &proxy_url)?;
    let client = wreq::Client::builder()
        .proxy(wreq_proxy)
        .redirect(wreq::redirect::Policy::none())
        .connect_timeout(std::time::Duration::from_secs(6))
        .timeout(std::time::Duration::from_secs(8))
        .build()
        .map_err(|e| AppError::Internal(anyhow::anyhow!("Build probe client failed: {e}")))?;

    let started = std::time::Instant::now();
    let mut exit_ip: Option<String> = None;
    let mut country_code = String::new();
    let mut city = String::new();
    let mut asn_isp = String::new();
    let mut is_hosting = false;
    let mut is_proxy_flag = false;
    let mut is_mobile = false;
    let mut probe_ok = false;
    let mut latency_ms: i32 = 0;

    let primary_probe_url = state
        .test_upstream_overrides
        .proxy_probe_primary_url
        .as_deref()
        .unwrap_or("https://ipwho.is/");
    // NON-POOL-PROBE: isolated admin proxy diagnostic probe (does not share upstream account pool)
    if let Ok(resp) = client.get(primary_probe_url).send().await
        && resp.status().is_success()
        && let Ok(bytes) = read_response_bytes_bounded(resp, MAX_PROBE_BODY_BYTES, std::time::Duration::from_secs(6)).await
        && let Ok(v) = serde_json::from_slice::<serde_json::Value>(&bytes)
        && v.get("success").and_then(|b| b.as_bool()).unwrap_or(false)
    {
        probe_ok = true;
        latency_ms = started.elapsed().as_millis() as i32;
        exit_ip = v.get("ip").and_then(|s| s.as_str()).map(ToString::to_string);
        country_code = v.get("country_code").and_then(|s| s.as_str()).unwrap_or("").to_string();
        city = v.get("city").and_then(|s| s.as_str()).unwrap_or("").to_string();
        let isp = v.pointer("/connection/isp").and_then(|s| s.as_str()).unwrap_or("");
        let asn_num = v.pointer("/connection/asn").and_then(|n| n.as_i64());
        asn_isp = match asn_num {
            Some(n) if !isp.is_empty() => format!("AS{n} {isp}"),
            Some(n) => format!("AS{n}"),
            None => isp.to_string(),
        };
        let conn_type = v
            .pointer("/connection/type")
            .and_then(|s| s.as_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        is_hosting = conn_type.contains("hosting") || conn_type.contains("datacenter");
        is_mobile = conn_type.contains("mobile") || conn_type.contains("cellular");
    }

    if !probe_ok {
        let fb_start = std::time::Instant::now();
        let fallback_probe_url = state
            .test_upstream_overrides
            .proxy_probe_fallback_url
            .as_deref()
            .unwrap_or("https://ipapi.co/json/");
        // NON-POOL-PROBE: isolated admin proxy fallback diagnostic probe
        if let Ok(resp) = client.get(fallback_probe_url).send().await
            && resp.status().is_success()
            && let Ok(bytes) = read_response_bytes_bounded(resp, MAX_PROBE_BODY_BYTES, std::time::Duration::from_secs(6)).await
            && let Ok(v) = serde_json::from_slice::<serde_json::Value>(&bytes)
            && v.get("error").and_then(|b| b.as_bool()) != Some(true)
            && v.get("ip").and_then(|s| s.as_str()).is_some()
        {
            probe_ok = true;
            latency_ms = fb_start.elapsed().as_millis() as i32;
            exit_ip = v.get("ip").and_then(|s| s.as_str()).map(ToString::to_string);
            country_code = v.get("country_code").and_then(|s| s.as_str()).unwrap_or("").to_string();
            city = v
                .get("city")
                .and_then(|s| s.as_str())
                .filter(|s| !s.is_empty())
                .or_else(|| v.get("region").and_then(|s| s.as_str()))
                .unwrap_or("")
                .to_string();
            let asn = v.get("asn").and_then(|s| s.as_str()).unwrap_or("");
            let org = v.get("org").and_then(|s| s.as_str()).unwrap_or("");
            asn_isp = if !asn.is_empty() && !org.is_empty() {
                format!("{asn} {org}")
            } else if !org.is_empty() {
                org.to_string()
            } else {
                asn.to_string()
            };
            let org_l = org.to_ascii_lowercase();
            is_hosting = org_l.contains("amazon")
                || org_l.contains("google cloud")
                || org_l.contains("digitalocean")
                || org_l.contains("vultr")
                || org_l.contains("linode")
                || org_l.contains("hetzner")
                || org_l.contains("ovh")
                || org_l.contains("hosting")
                || org_l.contains("datacenter");
            is_proxy_flag = org_l.contains("vpn") || org_l.contains("proxy");
            is_mobile = org_l.contains("mobile") || org_l.contains("wireless");
        }
    }

    let oai_start = std::time::Instant::now();
    let openai_probe_url = state
        .test_upstream_overrides
        .proxy_probe_openai_url
        .as_deref()
        .unwrap_or("https://chatgpt.com/robots.txt");
    let openai_reachable = match tokio::time::timeout(
        std::time::Duration::from_secs(6),
        // NON-POOL-PROBE: isolated admin proxy reachability HEAD check
        client.head(openai_probe_url).send(),
    )
    .await
    {
        Ok(Ok(r)) => {
            if latency_ms == 0 {
                latency_ms = oai_start.elapsed().as_millis() as i32;
            }
            let code = r.status().as_u16();
            code < 500 && code != 403
        }
        _ => false,
    };

    let (score, grade, geo_summary) = if !probe_ok && !openai_reachable {
        (0i32, "F".to_string(), "代理不可达 / 连接超时".to_string())
    } else {
        let mut s: i32 = 100;
        if is_hosting {
            s -= 25;
        }
        if is_proxy_flag {
            s -= 35;
        }
        if latency_ms > 1500 {
            s -= 25;
        } else if latency_ms > 800 {
            s -= 15;
        } else if latency_ms > 400 {
            s -= 5;
        }
        if !openai_reachable {
            s -= 30;
        }
        s = s.clamp(0, 100);
        let g = if s >= 85 {
            "A"
        } else if s >= 70 {
            "B"
        } else if s >= 50 {
            "C"
        } else if s >= 25 {
            "D"
        } else {
            "F"
        };
        let ip_kind = if is_proxy_flag {
            "Proxy/VPN"
        } else if is_hosting {
            "DC/机房"
        } else if is_mobile {
            "Mobile"
        } else {
            "住宅/ISP"
        };
        let mut parts: Vec<String> = Vec::new();
        let loc = format!("{country_code} {city}").trim().to_string();
        if !loc.is_empty() {
            parts.push(loc);
        }
        if !asn_isp.is_empty() {
            parts.push(asn_isp.chars().take(36).collect());
        }
        parts.push(ip_kind.to_string());
        if !openai_reachable {
            parts.push("OpenAI受限".to_string());
        }
        (s, g.to_string(), parts.join(" · "))
    };

    sqlx::query(
        r#"
        UPDATE proxies SET
            last_exit_ip = $2,
            last_geo = $3,
            last_latency_ms = $4,
            last_quality_grade = $5,
            last_quality_score = $6,
            last_checked_at = now(),
            updated_at = now()
        WHERE id = $1 AND deleted_at IS NULL
        "#,
    )
    .bind(proxy_id)
    .bind(&exit_ip)
    .bind(&geo_summary)
    .bind(latency_ms)
    .bind(&grade)
    .bind(score)
    .execute(&state.db)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;

    debug!(
        proxy_id,
        proxy_name = %proxy.name,
        exit_ip = ?exit_ip,
        grade = %grade,
        score,
        latency_ms,
        openai_reachable,
        is_hosting,
        is_proxy_flag,
        geo = %geo_summary,
        "Completed proxy IP quality probe"
    );

    audit_or_warn(
        &state,
        &user,
        "proxy.probe",
        "proxy",
        Some(&proxy_id.to_string()),
        json!({ "grade": grade, "score": score, "openai_reachable": openai_reachable, "latency_ms": latency_ms }),
        &client_ip,
    )
    .await;

    Ok(Json(json!({
        "proxy_id": proxy_id,
        "reachable": probe_ok || openai_reachable,
        "openai_reachable": openai_reachable,
        "last_exit_ip": exit_ip,
        "last_geo": geo_summary,
        "last_latency_ms": latency_ms,
        "last_quality_grade": grade,
        "last_quality_score": score,
        "is_hosting": is_hosting,
        "is_proxy": is_proxy_flag,
        "checked_at": Utc::now(),
    })))
}

pub async fn delete_proxy(
    State(state): State<AppState>,
    user: AuthUser,
    OptionalPeerAddr(peer): OptionalPeerAddr,
    headers: HeaderMap,
    AppPath(proxy_id): AppPath<i64>,
) -> ApiResult<Json<serde_json::Value>> {
    user.require_admin()?;
    let mut tx = state
        .db
        .begin()
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    // Lock proxy row FOR UPDATE to serialize against concurrent account/backup-proxy binds (R2-009)
    let locked: Option<(i64,)> =
        sqlx::query_as("SELECT id FROM proxies WHERE id = $1 AND deleted_at IS NULL FOR UPDATE")
            .bind(proxy_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|e| AppError::Database(e.to_string()))?;
    if locked.is_none() {
        return Err(AppError::not_found("PROXY_NOT_FOUND", "Proxy not found").into());
    }

    let (bound_cnt,): (i64,) = sqlx::query_as(
        "SELECT COUNT(*) FROM accounts WHERE proxy_id = $1 AND deleted_at IS NULL",
    )
    .bind(proxy_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;
    if bound_cnt > 0 {
        return Err(AppError::conflict(
            "PROXY_IN_USE",
            format!("仍有 {bound_cnt} 个活跃 OpenAI 账号绑定此代理，请先在账号池切换其代理后再删除"),
        )
        .into());
    }
    let (backup_refs,): (i64,) = sqlx::query_as(
        "SELECT COUNT(*) FROM proxies WHERE backup_proxy_id = $1 AND deleted_at IS NULL",
    )
    .bind(proxy_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;
    if backup_refs > 0 {
        return Err(AppError::conflict(
            "PROXY_REFERENCED_AS_BACKUP",
            format!("仍有 {backup_refs} 个代理将其设为备用代理，请先解除引用后再删除"),
        )
        .into());
    }
    sqlx::query(
        "UPDATE proxies SET deleted_at = now(), status = 'disabled', updated_at = now() WHERE id = $1 AND deleted_at IS NULL",
    )
    .bind(proxy_id)
    .execute(&mut *tx)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;

    tx.commit()
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    state.http_pool.evict_proxy(proxy_id);
    state.ws_pool.evict_proxy(proxy_id);
    state
        .publish_invalidation_cluster(&InvalidationEvent::ProxyEvict { proxy_id })
        .await;
    state.reload_scheduler_snapshot().await;
    state.account_usage_l1.invalidate_all();
    state
        .publish_invalidation_cluster(&InvalidationEvent::Scheduler)
        .await;
    let ip = extract_real_ip_with_peer(&headers, state.cfg.trust_proxy_headers, peer);
    audit_or_warn(
        &state,
        &user,
        "proxy.delete",
        "proxy",
        Some(&proxy_id.to_string()),
        json!({ "proxy_id": proxy_id }),
        &ip,
    )
    .await;
    Ok(Json(json!({ "deleted": true })))
}

// =============================================================================
// OpenAI Accounts + OAuth PKCE + Proxy Binding Safety Lock
// =============================================================================

fn compute_account_7d_window_start(a: &AccountSnapshot, now: DateTime<Utc>) -> DateTime<Utc> {
    let default_start = now - Duration::days(7);
    let window_mins = a
        .extra
        .get("codex_7d_window_minutes")
        .and_then(|v| v.as_i64())
        .filter(|&m| m > 0 && m <= 60 * 24 * 30)
        .unwrap_or(7 * 24 * 60);
    let reset_based_start = a
        .extra
        .get("codex_7d_reset_at")
        .and_then(|v| v.as_str())
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.with_timezone(&Utc))
        .filter(|&r| r > now)
        .map(|r| r - Duration::minutes(window_mins));

    let min_bound = now - Duration::days(14);
    let mut start = reset_based_start.unwrap_or(default_start);
    if start < min_bound {
        start = min_bound;
    }
    if start > now {
        start = now;
    }

    if let Some(consumed_at) = a
        .extra
        .get("codex_last_reset_consumed_at")
        .and_then(|v| v.as_str())
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.with_timezone(&Utc))
        && consumed_at > start
        && consumed_at <= now
    {
        start = consumed_at;
    }
    start
}

fn default_local_usage_json() -> serde_json::Value {
    json!({
        "requests": 0,
        "total_tokens": 0,
        "real_tokens": 0,
        "cache_read_tokens": 0,
        "total_cost": "0",
    })
}

fn default_window_7d_usage_json(window_start: DateTime<Utc>) -> serde_json::Value {
    json!({
        "requests": 0,
        "total_tokens": 0,
        "real_tokens": 0,
        "cache_read_tokens": 0,
        "account_cost": "0",
        "actual_cost": "0",
        "total_cost": "0",
        "window_start": window_start.to_rfc3339(),
    })
}

#[derive(Debug, Default, Deserialize)]
pub struct ListAccountsQuery {
    #[serde(default)]
    pub include_local_90d: bool,
}

pub async fn list_accounts(
    State(state): State<AppState>,
    user: AuthUser,
    AppQuery(q): AppQuery<ListAccountsQuery>,
) -> ApiResult<Json<serde_json::Value>> {
    user.require_admin()?;
    let snap = state.snapshots.load();
    let settings = state.settings.load();
    let now = Utc::now();

    let ids: Vec<i64> = snap.accounts.iter().map(|a| a.id).collect();

    let conc_fut = async {
        get_account_concurrency_batch(&state.redis, &ids, now.timestamp())
            .await
            .unwrap_or_default()
    };

    // Singleflight-protected (20s TTL) per-account current 7d window usage (R2-054, R2-238).
    // Default path skips 90d full-partition scans and never writes DB failures into L1 cache.
    let usage_fut = async {
        if let Some(cached) = state.account_usage_l1.get(&()) {
            return cached;
        }
        let _sf_guard = state.account_usage_sf.lock().await;
        if let Some(cached) = state.account_usage_l1.get(&()) {
            return cached;
        }
        let upper_ts = now + Duration::seconds(60);
        let window_starts: Vec<DateTime<Utc>> = snap
            .accounts
            .iter()
            .map(|a| compute_account_7d_window_start(a, now))
            .collect();
        let window_start_map: HashMap<i64, DateTime<Utc>> = ids
            .iter()
            .copied()
            .zip(window_starts.iter().copied())
            .collect();

        let win_res = if ids.is_empty() {
            Ok(Vec::new())
        } else {
            let min_win_start = window_starts
                .iter()
                .copied()
                .min()
                .unwrap_or_else(|| now - Duration::days(7));
            sqlx::query(
                r#"
                WITH account_windows AS (
                    SELECT * FROM UNNEST($1::bigint[], $2::timestamptz[]) AS t(account_id, window_start)
                )
                SELECT l.account_id,
                       COUNT(*) AS requests,
                       COALESCE(SUM(l.total_tokens), 0)::bigint AS total_tokens,
                       COALESCE(SUM(l.input_tokens + l.output_tokens), 0)::bigint AS real_tokens,
                       COALESCE(SUM(l.cache_read_tokens), 0)::bigint AS cache_read_tokens,
                       COALESCE(SUM(l.account_cost), 0) AS account_cost,
                       COALESCE(SUM(l.actual_cost), 0) AS actual_cost,
                       COALESCE(SUM(l.total_cost), 0) AS total_cost
                FROM usage_logs l
                JOIN account_windows w ON w.account_id = l.account_id
                WHERE l.created_at >= $3 AND l.created_at <= $4
                  AND l.created_at >= w.window_start
                GROUP BY l.account_id
                "#,
            )
            .bind(&ids)
            .bind(&window_starts)
            .bind(min_win_start)
            .bind(upper_ts)
            .fetch_all(&state.db)
            .await
        };

        let mut map: HashMap<i64, serde_json::Value> = HashMap::with_capacity(ids.len());
        match win_res {
            Ok(win_rows) => {
                for r in win_rows {
                    let aid: i64 = r.get("account_id");
                    let ws = window_start_map
                        .get(&aid)
                        .copied()
                        .unwrap_or_else(|| now - Duration::days(7));
                    let reqs = r.get::<i64, _>("requests");
                    let total_tokens = r.get::<i64, _>("total_tokens");
                    let real_tokens = r.get::<i64, _>("real_tokens");
                    let cache_read_tokens = r.get::<i64, _>("cache_read_tokens");
                    let account_cost = r.get::<Decimal, _>("account_cost");
                    let actual_cost = r.get::<Decimal, _>("actual_cost");
                    let total_cost = r.get::<Decimal, _>("total_cost");
                    let entry = map.entry(aid).or_insert_with(|| json!({}));
                    entry["window_7d_usage"] = json!({
                        "requests": reqs,
                        "total_tokens": total_tokens,
                        "real_tokens": real_tokens,
                        "cache_read_tokens": cache_read_tokens,
                        "account_cost": account_cost,
                        "actual_cost": actual_cost,
                        "total_cost": total_cost,
                        "window_start": ws.to_rfc3339(),
                    });
                    // Populate compatible `local_usage` summary from the 7d window so callers
                    // do not pay for a 90d multi-partition scan unless explicitly requested.
                    entry["local_usage"] = json!({
                        "requests": reqs,
                        "total_tokens": total_tokens,
                        "real_tokens": real_tokens,
                        "cache_read_tokens": cache_read_tokens,
                        "total_cost": account_cost,
                    });
                }
                let arc_map = Arc::new(map);
                state.account_usage_l1.insert((), arc_map.clone());
                arc_map
            }
            Err(e) => {
                tracing::warn!("Failed to aggregate 7d window account usage summary: {e}");
                Arc::new(map)
            }
        }
    };

    let local_90d_fut = async {
        if !q.include_local_90d || ids.is_empty() {
            return None;
        }
        let since_90d = now - Duration::days(90);
        let upper_ts = now + Duration::seconds(60);
        match sqlx::query(
            r#"
            SELECT account_id,
                   COUNT(*) AS requests,
                   COALESCE(SUM(total_tokens), 0)::bigint AS total_tokens,
                   COALESCE(SUM(input_tokens + output_tokens), 0)::bigint AS real_tokens,
                   COALESCE(SUM(cache_read_tokens), 0)::bigint AS cache_read_tokens,
                   COALESCE(SUM(account_cost), 0) AS total_cost
            FROM usage_logs
            WHERE created_at >= $1 AND created_at <= $2
            GROUP BY account_id
            "#,
        )
        .bind(since_90d)
        .bind(upper_ts)
        .fetch_all(&state.db)
        .await
        {
            Ok(usage_rows) => {
                let mut m = HashMap::with_capacity(usage_rows.len());
                for r in usage_rows {
                    let aid: i64 = r.get("account_id");
                    m.insert(
                        aid,
                        json!({
                            "requests": r.get::<i64, _>("requests"),
                            "total_tokens": r.get::<i64, _>("total_tokens"),
                            "real_tokens": r.get::<i64, _>("real_tokens"),
                            "cache_read_tokens": r.get::<i64, _>("cache_read_tokens"),
                            "total_cost": r.get::<Decimal, _>("total_cost"),
                        }),
                    );
                }
                Some(m)
            }
            Err(e) => {
                tracing::warn!("Failed to aggregate 90d account usage summary: {e}");
                None
            }
        }
    };

    let (conc_map, usage_map, local_90d_map) = tokio::join!(conc_fut, usage_fut, local_90d_fut);

    let default_thr_5h = settings.quota_auto_pause.default_threshold_5h;
    let default_thr_7d = settings.quota_auto_pause.default_threshold_7d;
    let default_fp_mode = settings.codex_client.default_fingerprint_mode.as_str();

    let mut items: Vec<(u8, f64, String, serde_json::Value)> = Vec::with_capacity(snap.accounts.len());
    for a in &snap.accounts {
        let eval = evaluate_account_runtime(a, &settings.quota_auto_pause, now);
        let sort_tier = eval.status.sort_tier();
        let u7_sort = eval.effective_7d_percent.unwrap_or(0.0);
        let proxy_name = a
            .proxy_id
            .and_then(|pid| snap.proxies.get(&pid))
            .map(|p| p.name.clone());

        let raw_thr_5h = a.extra.get("auto_pause_5h_threshold").and_then(|v| v.as_f64());
        let raw_thr_7d = a.extra.get("auto_pause_7d_threshold").and_then(|v| v.as_f64());
        let eff_thr_5h = raw_thr_5h.unwrap_or(default_thr_5h);
        let eff_thr_7d = raw_thr_7d.unwrap_or(default_thr_7d);
        let raw_fp_mode = a
            .extra
            .get(CODEX_FINGERPRINT_MODE_KEY)
            .and_then(|v| v.as_str())
            .and_then(|s| CodexFingerprintMode::parse(Some(s)))
            .map(CodexFingerprintMode::as_str);
        let eff_fp_mode = effective_fingerprint_mode(a, default_fp_mode).as_str();
        let health = state.ewma.get(a.id);
        let eff_conc = health.effective_concurrency(a.concurrency, settings.scheduler.adaptive_concurrency_enabled);
        let oauth_email = a.credentials.get("email").and_then(|v| v.as_str());

        let cached_entry = usage_map.get(&a.id);
        let local_usage = if let Some(ref map_90d) = local_90d_map {
            map_90d
                .get(&a.id)
                .cloned()
                .unwrap_or_else(default_local_usage_json)
        } else {
            cached_entry
                .and_then(|v| v.get("local_usage"))
                .filter(|v| !v.is_null())
                .cloned()
                .unwrap_or_else(default_local_usage_json)
        };
        let window_7d_usage = cached_entry
            .and_then(|v| v.get("window_7d_usage"))
            .filter(|v| !v.is_null())
            .cloned()
            .unwrap_or_else(|| {
                default_window_7d_usage_json(compute_account_7d_window_start(a, now))
            });

        let health_metrics = json!({
            "rpm_1m": health.rpm_1m,
            "ttft_ms": health.ttft_ms_opt().map(|v| v.round() as i64),
            "error_rate": (health.error_rate * 1000.0).round() / 1000.0,
            "samples": health.samples,
            "overload_count": health.overload_count,
            "overload_streak": health.overload_streak,
            "effective_concurrency": eff_conc,
            "stream_timeout_10m": health.stream_timeout_10m,
            "forbidden_403_3h": health.forbidden_403_3h,
        });

        let mut dto = json!({
            "id": a.id,
            "name": a.name,
            "email": oauth_email,
            "auth_type": a.auth_type.as_str(),
            "plan_type": a.plan_type(),
            "status": a.status,
            "schedulable": a.schedulable,
            "codex_cli_only": a.codex_cli_only(),
            "codex_fingerprint_mode": raw_fp_mode,
            "effective_fingerprint_mode": eff_fp_mode,
            "default_fingerprint_mode": default_fp_mode,
            "runtime_status": eval.status,
            "sort_tier": sort_tier,
            "runtime_reason": eval.reason,
            "usage_5h_percent": eval.effective_5h_percent,
            "usage_7d_percent": eval.effective_7d_percent,
            "codex_5h_reset_at": a.extra.get("codex_5h_reset_at"),
            "codex_7d_reset_at": a.extra.get("codex_7d_reset_at"),
            "auto_pause_5h_threshold": raw_thr_5h,
            "auto_pause_7d_threshold": raw_thr_7d,
            "effective_pause_5h_threshold": eff_thr_5h,
            "effective_pause_7d_threshold": eff_thr_7d,
            "default_pause_5h_threshold": default_thr_5h,
            "default_pause_7d_threshold": default_thr_7d,
            "priority": a.priority,
            "concurrency_active": conc_map.get(&a.id).copied().unwrap_or(0),
            "concurrency": a.concurrency,
            "effective_concurrency": eff_conc,
            "health_metrics": health_metrics,
            "rate_multiplier": a.rate_multiplier,
            "proxy_id": a.proxy_id,
            "proxy_name": proxy_name,
            "group_ids": a.group_ids,
            "expires_at": a.expires_at,
            "rate_limit_reset_at": a.rate_limit_reset_at.filter(|r| *r > now),
            "auto_pause_on_expired": a.auto_pause_on_expired,
            "error_message": a.error_message,
            "local_usage": local_usage,
        });
        if let Some(obj) = dto.as_object_mut() {
            obj.insert(
                "overload_until".into(),
                json!(a.overload_until.filter(|t| *t > now)),
            );
            obj.insert(
                "temp_unschedulable_until".into(),
                json!(a.temp_unschedulable_until.filter(|t| *t > now)),
            );
            obj.insert(
                "codex_usage_updated_at".into(),
                a.extra
                    .get("codex_usage_updated_at")
                    .cloned()
                    .unwrap_or(serde_json::Value::Null),
            );
            obj.insert(
                "codex_credits".into(),
                a.extra
                    .get("codex_credits")
                    .cloned()
                    .unwrap_or(serde_json::Value::Null),
            );
            obj.insert(
                "codex_credits_has_credits".into(),
                a.extra
                    .get("codex_credits_has_credits")
                    .cloned()
                    .unwrap_or(serde_json::Value::Null),
            );
            obj.insert(
                "codex_credits_unlimited".into(),
                a.extra
                    .get("codex_credits_unlimited")
                    .cloned()
                    .unwrap_or(serde_json::Value::Null),
            );
            obj.insert(
                "codex_reset_credits_count".into(),
                a.extra
                    .get("codex_reset_credits_count")
                    .cloned()
                    .unwrap_or(serde_json::Value::Null),
            );
            obj.insert(
                "codex_reset_credits_next_expires_at".into(),
                a.extra
                    .get("codex_reset_credits_next_expires_at")
                    .cloned()
                    .unwrap_or(serde_json::Value::Null),
            );
            obj.insert(
                "codex_reset_credits_updated_at".into(),
                a.extra
                    .get("codex_reset_credits_updated_at")
                    .cloned()
                    .unwrap_or(serde_json::Value::Null),
            );
            obj.insert("window_7d_usage".into(), window_7d_usage);
        }
        items.push((sort_tier, u7_sort, a.name.clone(), dto));
    }

    items.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| b.1.total_cmp(&a.1))
            .then_with(|| a.2.cmp(&b.2))
    });

    let accounts: Vec<serde_json::Value> = items.into_iter().map(|x| x.3).collect();
    Ok(Json(json!({ "accounts": accounts })))
}

#[derive(Debug, Deserialize)]
pub struct CreateAccountReq {
    pub name: String,
    #[serde(default = "default_auth_type")]
    pub auth_type: String,
    pub credentials: serde_json::Value,
    #[serde(default)]
    pub extra: serde_json::Value,
    pub proxy_id: Option<i64>,
    #[serde(default = "default_priority")]
    pub priority: i32,
    #[serde(default = "default_acc_conc")]
    pub concurrency: i32,
    pub rate_multiplier: Option<Decimal>,
    #[serde(default)]
    pub group_ids: Vec<i64>,
    pub expires_at: Option<DateTime<Utc>>,
    /// Only takes effect for OpenAI OAuth accounts: restrict to Codex official clients only.
    #[serde(default)]
    pub codex_cli_only: bool,
}

fn default_auth_type() -> String {
    "apikey".to_string()
}
fn default_priority() -> i32 {
    1
}
fn default_acc_conc() -> i32 {
    5
}

fn parse_strict_auth_type(raw: &str) -> Result<AccountAuthType, AppError> {
    match raw.trim() {
        "apikey" => Ok(AccountAuthType::Apikey),
        "oauth" | "openai_oauth" => Ok(AccountAuthType::Oauth),
        "codex_pat" => Ok(AccountAuthType::CodexPat),
        "setup_token" => Ok(AccountAuthType::SetupToken),
        _ => Err(AppError::bad_request(
            "INVALID_AUTH_TYPE",
            "auth_type must be apikey, oauth, codex_pat, or setup_token",
        )),
    }
}

fn validate_model_mapping(v: &serde_json::Value) -> Result<(), AppError> {
    let Some(map) = v.as_object() else {
        return Err(AppError::bad_request(
            "INVALID_MODEL_MAPPING",
            "model_mapping must be an object",
        ));
    };
    if map.len() > 200 {
        return Err(AppError::bad_request(
            "INVALID_MODEL_MAPPING",
            "model_mapping cannot exceed 200 entries",
        ));
    }
    for (mk, mv) in map {
        if mk.trim().is_empty()
            || mk.chars().count() > 128
            || mv
                .as_str()
                .is_none_or(|s| s.trim().is_empty() || s.chars().count() > 128)
        {
            return Err(AppError::bad_request(
                "INVALID_MODEL_MAPPING",
                "model_mapping keys/values must be non-empty strings <= 128 chars",
            ));
        }
    }
    Ok(())
}

fn sanitize_account_extra(raw: &serde_json::Value) -> Result<serde_json::Map<String, serde_json::Value>, AppError> {
    let serialized = serde_json::to_string(raw).map_err(|e| {
        debug!(error = %e, "Failed to serialize account extra metadata");
        AppError::bad_request("INVALID_EXTRA", "Invalid account extra metadata")
    })?;
    if serialized.len() > MAX_EXTRA_JSON_BYTES {
        return Err(AppError::bad_request(
            "EXTRA_TOO_LARGE",
            format!("extra payload cannot exceed {MAX_EXTRA_JSON_BYTES} bytes"),
        ));
    }
    reject_nul_bytes("extra", &serialized)?;

    let mut clean = serde_json::Map::new();
    let Some(obj) = raw.as_object() else {
        return Ok(clean);
    };
    for (k, v) in obj {
        match k.as_str() {
            "codex_cli_only" => {
                if let Some(b) = v.as_bool() {
                    clean.insert(k.clone(), json!(b));
                } else {
                    return Err(AppError::bad_request("INVALID_EXTRA", "codex_cli_only must be boolean"));
                }
            }
            "auto_pause_5h_threshold" | "auto_pause_7d_threshold" => {
                let Some(num) = v.as_f64() else {
                    return Err(AppError::bad_request("INVALID_EXTRA", format!("{k} must be a number in 0..=100")));
                };
                if !num.is_finite() || !(0.0..=100.0).contains(&num) {
                    return Err(AppError::bad_request("INVALID_EXTRA", format!("{k} must be between 0 and 100")));
                }
                clean.insert(k.clone(), json!(num));
            }
            CODEX_FINGERPRINT_MODE_KEY => {
                let Some(s) = v.as_str() else {
                    return Err(AppError::bad_request("INVALID_FINGERPRINT_MODE", "codex_fingerprint_mode must be a string"));
                };
                let parsed = CodexFingerprintMode::parse(Some(s)).ok_or_else(|| {
                    AppError::bad_request(
                        "INVALID_FINGERPRINT_MODE",
                        "codex_fingerprint_mode must be off, device, session, or full",
                    )
                })?;
                clean.insert(k.clone(), json!(parsed.as_str()));
            }
            "codex_device_id" => {
                let Some(s) = v.as_str() else {
                    return Err(AppError::bad_request("INVALID_DEVICE_ID", "codex_device_id must be a string"));
                };
                let valid = validate_safe_device_id(s).ok_or_else(|| {
                    AppError::bad_request("INVALID_DEVICE_ID", "codex_device_id contains disallowed characters or invalid length")
                })?;
                clean.insert(k.clone(), json!(valid));
            }
            CODEX_OS_PROFILE_KEY => {
                let Some(s) = v.as_str() else {
                    return Err(AppError::bad_request("INVALID_EXTRA", "codex_os_profile must be a string"));
                };
                let valid = validate_safe_os_profile(s).ok_or_else(|| {
                    AppError::bad_request("INVALID_EXTRA", "codex_os_profile contains disallowed characters or invalid format")
                })?;
                clean.insert(k.clone(), json!(valid));
            }
            "model_mapping" => {
                validate_model_mapping(v)?;
                clean.insert(k.clone(), v.clone());
            }
            // Reject arbitrary unknown/reserved internal keys on account creation (R2-197)
            _ => {
                return Err(AppError::bad_request(
                    "UNKNOWN_EXTRA_KEY",
                    format!("Unsupported account extra key: {k}"),
                ));
            }
        }
    }
    Ok(clean)
}

pub async fn create_account(
    State(state): State<AppState>,
    user: AuthUser,
    OptionalPeerAddr(peer): OptionalPeerAddr,
    headers: HeaderMap,
    AppJson(req): AppJson<CreateAccountReq>,
) -> ApiResult<Json<serde_json::Value>> {
    user.require_admin()?;
    let acc_name = validate_text_field("name", &req.name, 1, 100, "INVALID_ACCOUNT_NAME")?;
    let auth_type = parse_strict_auth_type(&req.auth_type)?;
    let rate_multiplier = match req.rate_multiplier {
        Some(m) => validate_rate_multiplier(m)?,
        None => Decimal::ONE,
    };
    let group_ids = dedup_and_cap_ids(&req.group_ids, "group_ids")?;

    if !req.credentials.is_object() {
        return Err(AppError::bad_request("INVALID_CREDENTIALS", "credentials must be a JSON object").into());
    }
    let creds_str = serde_json::to_string(&req.credentials).map_err(|e| {
        debug!(error = %e, "Failed to serialize account credentials payload");
        AppError::bad_request("INVALID_CREDENTIALS", "Invalid account credentials payload")
    })?;
    if creds_str.len() > MAX_CREDS_JSON_BYTES {
        return Err(AppError::bad_request(
            "CREDENTIALS_TOO_LARGE",
            format!("credentials cannot exceed {MAX_CREDS_JSON_BYTES} bytes"),
        )
        .into());
    }
    reject_nul_bytes("credentials", &creds_str)?;
    if let Some(mm) = req.credentials.get("model_mapping") {
        validate_model_mapping(mm)?;
    }
    if let Some(base_url) = req.credentials.get("base_url").and_then(|v| v.as_str()) {
        validate_upstream_base_url(base_url).await?;
    }
    let creds_enc = encrypt_secret(state.aes_key_ref(), &creds_str)?;

    let mut extra_map = sanitize_account_extra(&req.extra)?;
    if req.codex_cli_only {
        extra_map.insert("codex_cli_only".into(), json!(true));
    }
    if auth_type.is_codex_oauth_like() {
        ensure_seed_in_extra(&mut extra_map);
        ensure_os_profile_in_extra(&mut extra_map);
    }
    let explicit_device_id = extra_map
        .get("codex_device_id")
        .and_then(|v| v.as_str())
        .map(ToString::to_string);
    let extra = serde_json::Value::Object(extra_map);

    let synced_expires = req.expires_at.or_else(|| {
        req.credentials
            .get("subscription_expires_at")
            .and_then(|v| v.as_str())
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|dt| dt.with_timezone(&Utc))
    });

    let mut tx = state
        .db
        .begin()
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    let mut proxy_max_accounts_warning = false;
    if let Some(pid) = req.proxy_id {
        let row: Option<(i64, i32)> = sqlx::query_as(
            "SELECT id, max_accounts FROM proxies WHERE id = $1 AND deleted_at IS NULL AND status = 'active' FOR SHARE",
        )
        .bind(pid)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;
        let Some((_, max_accounts)) = row else {
            return Err(AppError::bad_request(
                "PROXY_NOT_FOUND",
                "Target proxy does not exist or is disabled",
            )
            .into());
        };
        let active_bound: i64 = sqlx::query_scalar(
            "SELECT COUNT(*)::bigint FROM accounts WHERE proxy_id = $1 AND deleted_at IS NULL AND status = 'active'",
        )
        .bind(pid)
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;
        // Newly inserted accounts always start with DB default `status = 'active'` (CreateAccountReq has no status field).
        if active_bound >= max_accounts as i64 {
            proxy_max_accounts_warning = true;
            warn!(
                proxy_id = pid,
                active_bound,
                max_accounts,
                "Creating account on proxy that has reached or exceeded max_accounts"
            );
        }
    }

    if let Some(dev_id) = explicit_device_id.as_deref() {
        let dup_exists: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM accounts WHERE deleted_at IS NULL AND extra->>'codex_device_id' = $1)",
        )
        .bind(dev_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;
        if dup_exists {
            return Err(AppError::bad_request(
                "INVALID_DEVICE_ID",
                "codex_device_id is already assigned to another account",
            )
            .into());
        }
    }

    let r = sqlx::query(
        r#"
        INSERT INTO accounts (
            name, auth_type, credentials_encrypted, extra, proxy_id,
            priority, concurrency, rate_multiplier, expires_at, auto_pause_on_expired
        ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, TRUE)
        RETURNING id
        "#,
    )
    .bind(&acc_name)
    .bind(auth_type.as_str())
    .bind(&creds_enc)
    .bind(&extra)
    .bind(req.proxy_id)
    .bind(req.priority.clamp(1, 100))
    .bind(req.concurrency.clamp(1, 500))
    .bind(rate_multiplier)
    .bind(synced_expires)
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| map_pg_unique_or_db(e, "ACCOUNT_ALREADY_EXISTS", "Account already exists"))?;

    let account_id: i64 = r.get("id");
    if !group_ids.is_empty() {
        sqlx::query(
            r#"
            INSERT INTO account_groups (account_id, group_id)
            SELECT $1, g.id
            FROM groups g
            WHERE g.id = ANY($2) AND g.deleted_at IS NULL
            ON CONFLICT DO NOTHING
            "#,
        )
        .bind(account_id)
        .bind(&group_ids)
        .execute(&mut *tx)
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;
    }

    tx.commit()
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    state.reload_scheduler_snapshot().await;
    state.account_usage_l1.invalidate_all();
    state
        .publish_invalidation_cluster(&InvalidationEvent::Scheduler)
        .await;
    invalidate_models_everywhere(&state).await;

    let ip = extract_real_ip_with_peer(&headers, state.cfg.trust_proxy_headers, peer);
    let mut audit_detail = json!({
        "name": acc_name,
        "auth_type": auth_type.as_str(),
        "proxy_id": req.proxy_id,
    });
    if proxy_max_accounts_warning
        && let Some(obj) = audit_detail.as_object_mut()
    {
        obj.insert("proxy_max_accounts_warning".into(), json!(true));
    }
    audit_or_warn(
        &state,
        &user,
        "account.create",
        "account",
        Some(&account_id.to_string()),
        audit_detail,
        &ip,
    )
    .await;

    Ok(Json(json!({ "id": account_id })))
}

#[derive(Debug, Deserialize)]
pub struct UpdateAccountReq {
    pub name: Option<String>,
    pub priority: Option<i32>,
    pub concurrency: Option<i32>,
    pub rate_multiplier: Option<Decimal>,
    pub schedulable: Option<bool>,
    pub status: Option<String>,
    /// Tri-state proxy_id: omitted = unchanged, `null` = unbind, `id` = bind (R2-008!).
    #[serde(default, deserialize_with = "deserialize_some")]
    pub proxy_id: Option<Option<i64>>,
    /// Explicit safety lock required whenever changing an existing account's `proxy_id`!
    #[serde(default)]
    pub confirm_proxy_change: bool,
    pub group_ids: Option<Vec<i64>>,
    /// Toggle `extra.codex_cli_only` (only takes effect for OpenAI OAuth accounts).
    pub codex_cli_only: Option<bool>,
    /// Tri-state per-account 5h auto-pause threshold (`0` = disabled, `null` = inherit global default).
    #[serde(default, deserialize_with = "deserialize_some")]
    pub auto_pause_5h_threshold: Option<Option<f64>>,
    /// Tri-state per-account 7d auto-pause threshold (`0` = disabled, `null` = inherit global default).
    #[serde(default, deserialize_with = "deserialize_some")]
    pub auto_pause_7d_threshold: Option<Option<f64>>,
    /// Tri-state per-account Codex fingerprint convergence mode (`off` | `device` | `session` | `full`, `null` = inherit global default).
    #[serde(default, deserialize_with = "deserialize_some")]
    pub codex_fingerprint_mode: Option<Option<String>>,
    /// Tri-state expiration timestamp (`null` clears expiry, R2-197).
    #[serde(default, deserialize_with = "deserialize_some")]
    pub expires_at: Option<Option<DateTime<Utc>>>,
    pub auto_pause_on_expired: Option<bool>,
}

pub async fn update_account(
    State(state): State<AppState>,
    user: AuthUser,
    OptionalPeerAddr(peer): OptionalPeerAddr,
    headers: HeaderMap,
    AppPath(account_id): AppPath<i64>,
    AppJson(req): AppJson<UpdateAccountReq>,
) -> ApiResult<Json<serde_json::Value>> {
    user.require_admin()?;

    let clean_name = match req.name.as_deref() {
        Some(n) => Some(validate_text_field("name", n, 1, 100, "INVALID_ACCOUNT_NAME")?),
        None => None,
    };
    if let Some(ref st) = req.status
        && !matches!(st.as_str(), "active" | "disabled" | "error")
    {
        return Err(AppError::bad_request(
            "INVALID_STATUS",
            "Account status must be active, disabled, or error",
        )
        .into());
    }
    if let Some(m) = req.rate_multiplier {
        validate_rate_multiplier(m)?;
    }
    let deduped_gids = match &req.group_ids {
        Some(gids) => Some(dedup_and_cap_ids(gids, "group_ids")?),
        None => None,
    };

    let mut tx = state
        .db
        .begin()
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    // FOR NO KEY UPDATE avoids AB-BA FK lock conflict with concurrent update_group (R2-137)
    let existing = sqlx::query(
        "SELECT auth_type, credentials_encrypted, proxy_id, extra, expires_at, auto_pause_on_expired FROM accounts WHERE id = $1 AND deleted_at IS NULL FOR NO KEY UPDATE",
    )
    .bind(account_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?
    .ok_or_else(|| AppError::not_found("ACCOUNT_NOT_FOUND", "Account not found"))?;
    let auth_type_str: String = existing.get("auth_type");
    let creds_enc: String = existing.get("credentials_encrypted");
    let current_proxy: Option<i64> = existing.get("proxy_id");
    let mut next_extra: serde_json::Value = existing
        .get::<Option<serde_json::Value>, _>("extra")
        .unwrap_or_else(|| json!({}));
    if !next_extra.is_object() {
        next_extra = json!({});
    }
    // BE-23: Backfill missing `codex_fingerprint_seed` on existing OAuth accounts with the
    // deterministic legacy fallback UUID BEFORE applying any fingerprint mode update so live
    // accounts experience zero device-fingerprint mutation.
    if AccountAuthType::from_db(&auth_type_str).is_codex_oauth_like()
        && next_extra
            .get(CODEX_FINGERPRINT_SEED_KEY)
            .and_then(|v| v.as_str())
            .and_then(validate_canonical_uuid)
            .is_none()
        && let Ok(plain_creds) = decrypt_secret(state.aes_key_ref(), &creds_enc)
        && let Ok(creds_json) = serde_json::from_str::<serde_json::Value>(&plain_creds)
    {
        let chatgpt_uid = creds_json.get("chatgpt_user_id").and_then(|v| v.as_str());
        let chatgpt_aid = creds_json.get("chatgpt_account_id").and_then(|v| v.as_str());
        ensure_legacy_stable_seed_in_extra(&mut next_extra, chatgpt_uid, chatgpt_aid);
    }
    let mut fingerprint_changed = false;
    if let Some(obj) = next_extra.as_object_mut() {
        if let Some(flag) = req.codex_cli_only {
            obj.insert("codex_cli_only".into(), json!(flag));
        }
        if let Some(t5) = req.auto_pause_5h_threshold {
            match t5 {
                Some(v) => {
                    if !v.is_finite() || !(0.0..=100.0).contains(&v) {
                        return Err(AppError::bad_request(
                            "INVALID_QUOTA_THRESHOLD",
                            "auto_pause_5h_threshold must be between 0 and 100",
                        )
                        .into());
                    }
                    obj.insert("auto_pause_5h_threshold".into(), json!(v));
                }
                None => {
                    obj.remove("auto_pause_5h_threshold");
                }
            }
        }
        if let Some(t7) = req.auto_pause_7d_threshold {
            match t7 {
                Some(v) => {
                    if !v.is_finite() || !(0.0..=100.0).contains(&v) {
                        return Err(AppError::bad_request(
                            "INVALID_QUOTA_THRESHOLD",
                            "auto_pause_7d_threshold must be between 0 and 100",
                        )
                        .into());
                    }
                    obj.insert("auto_pause_7d_threshold".into(), json!(v));
                }
                None => {
                    obj.remove("auto_pause_7d_threshold");
                }
            }
        }
        if let Some(ref fp_mode_opt) = req.codex_fingerprint_mode {
            fingerprint_changed = true;
            match fp_mode_opt {
                Some(raw_mode) => {
                    let parsed = CodexFingerprintMode::parse(Some(raw_mode)).ok_or_else(|| {
                        AppError::bad_request(
                            "INVALID_FINGERPRINT_MODE",
                            "codex_fingerprint_mode must be off, device, session, or full",
                        )
                    })?;
                    obj.insert(CODEX_FINGERPRINT_MODE_KEY.into(), json!(parsed.as_str()));
                    if parsed.requires_seed() {
                        ensure_seed_in_extra(obj);
                    }
                }
                None => {
                    obj.remove(CODEX_FINGERPRINT_MODE_KEY);
                }
            }
        }
    }

    let mut proxy_changed = false;
    let next_proxy = match req.proxy_id {
        Some(target_proxy) if target_proxy != current_proxy => {
            if !req.confirm_proxy_change {
                return Err(AppError::bad_request(
                    "PROXY_CHANGE_CONFIRMATION_REQUIRED",
                    "Changing an OpenAI account's proxy_id risks upstream 401/ban; pass confirm_proxy_change: true to proceed",
                )
                .into());
            }
            if let Some(pid) = target_proxy {
                let exists: Option<(i64,)> = sqlx::query_as(
                    "SELECT id FROM proxies WHERE id = $1 AND deleted_at IS NULL AND status = 'active' FOR SHARE",
                )
                .bind(pid)
                .fetch_optional(&mut *tx)
                .await
                .map_err(|e| AppError::Database(e.to_string()))?;
                if exists.is_none() {
                    return Err(AppError::bad_request(
                        "PROXY_NOT_FOUND",
                        "Target proxy does not exist or is disabled",
                    )
                    .into());
                }
            }
            proxy_changed = true;
            target_proxy
        }
        _ => current_proxy,
    };

    let next_expires_at: Option<DateTime<Utc>> = match req.expires_at {
        Some(v) => v,
        None => existing.get("expires_at"),
    };
    let next_auto_pause_expired: bool = req
        .auto_pause_on_expired
        .unwrap_or_else(|| existing.get("auto_pause_on_expired"));

    sqlx::query(
        r#"
        UPDATE accounts SET
            name = COALESCE($2, name),
            priority = COALESCE($3, priority),
            concurrency = COALESCE($4, concurrency),
            rate_multiplier = COALESCE($5, rate_multiplier),
            schedulable = COALESCE($6, schedulable),
            status = COALESCE($7, status),
            proxy_id = $8,
            extra = $9,
            expires_at = $10,
            auto_pause_on_expired = $11,
            updated_at = now()
        WHERE id = $1 AND deleted_at IS NULL
        "#,
    )
    .bind(account_id)
    .bind(clean_name.as_deref())
    .bind(req.priority.map(|p| p.clamp(1, 100)))
    .bind(req.concurrency.map(|c| c.clamp(1, 500)))
    .bind(req.rate_multiplier)
    .bind(req.schedulable)
    .bind(&req.status)
    .bind(next_proxy)
    .bind(&next_extra)
    .bind(next_expires_at)
    .bind(next_auto_pause_expired)
    .execute(&mut *tx)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;

    if let Some(ref gids) = deduped_gids {
        sqlx::query("DELETE FROM account_groups WHERE account_id = $1")
            .bind(account_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| AppError::Database(e.to_string()))?;
        if !gids.is_empty() {
            sqlx::query(
                r#"
                INSERT INTO account_groups (account_id, group_id)
                SELECT $1, g.id
                FROM groups g
                WHERE g.id = ANY($2) AND g.deleted_at IS NULL
                ON CONFLICT DO NOTHING
                "#,
            )
            .bind(account_id)
            .bind(gids)
            .execute(&mut *tx)
            .await
            .map_err(|e| AppError::Database(e.to_string()))?;
        }
    }

    tx.commit()
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    let should_reset_ewma = req.status.as_deref() == Some("active")
        || req.schedulable == Some(true)
        || proxy_changed
        || fingerprint_changed;
    let is_disabled_update = req.status.as_deref() == Some("disabled");
    if should_reset_ewma || is_disabled_update {
        state.ewma.reset_account(account_id);
        state.http_pool.evict_account(account_id);
        state.ws_pool.evict_account(account_id);
        state
            .publish_invalidation_cluster(&InvalidationEvent::EwmaReset { account_id })
            .await;
    }
    state.reload_scheduler_snapshot().await;
    state.account_usage_l1.invalidate_all();
    state.quota_planner_l1.invalidate_all();
    state
        .publish_invalidation_cluster(&InvalidationEvent::Scheduler)
        .await;
    invalidate_models_everywhere(&state).await;

    let ip = extract_real_ip_with_peer(&headers, state.cfg.trust_proxy_headers, peer);
    audit_or_warn(
        &state,
        &user,
        "account.update",
        "account",
        Some(&account_id.to_string()),
        json!({
            "proxy_changed": proxy_changed,
            "prev_proxy": current_proxy,
            "next_proxy": next_proxy,
            "schedulable": req.schedulable,
            "status": req.status,
            "group_ids": deduped_gids,
            "codex_cli_only": req.codex_cli_only,
            "codex_fingerprint_mode": req.codex_fingerprint_mode,
        }),
        &ip,
    )
    .await;

    Ok(Json(json!({ "updated": true })))
}

/// Reset account runtime errors, rate-limit, overload & temp cooldown, restoring active schedulable state.
/// Refuses to silently override manually `disabled` or expired accounts (R2-135).
pub async fn reset_account_status(
    State(state): State<AppState>,
    user: AuthUser,
    OptionalPeerAddr(peer): OptionalPeerAddr,
    headers: HeaderMap,
    AppPath(account_id): AppPath<i64>,
) -> ApiResult<Json<serde_json::Value>> {
    user.require_admin()?;
    let cur = sqlx::query(
        "SELECT status, expires_at, auto_pause_on_expired FROM accounts WHERE id = $1 AND deleted_at IS NULL",
    )
    .bind(account_id)
    .fetch_optional(&state.db)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?
    .ok_or_else(|| AppError::not_found("ACCOUNT_NOT_FOUND", "Account not found"))?;

    let status: String = cur.get("status");
    let expires_at: Option<DateTime<Utc>> = cur.get("expires_at");
    let auto_pause_on_expired: bool = cur.get("auto_pause_on_expired");
    if status == "disabled" {
        return Err(AppError::conflict(
            "ACCOUNT_MANUALLY_DISABLED",
            "Account is manually disabled; enable it explicitly via account edit instead of status reset",
        )
        .into());
    }
    if auto_pause_on_expired && expires_at.is_some_and(|exp| exp <= Utc::now()) {
        return Err(AppError::conflict(
            "ACCOUNT_EXPIRED",
            "Account subscription has expired; update expires_at before resetting status",
        )
        .into());
    }

    sqlx::query(
        r#"
        UPDATE accounts SET
            status = 'active',
            schedulable = TRUE,
            error_message = NULL,
            rate_limited_at = NULL,
            rate_limit_reset_at = NULL,
            overload_until = NULL,
            temp_unschedulable_until = NULL,
            temp_unschedulable_reason = NULL,
            updated_at = now()
        WHERE id = $1 AND deleted_at IS NULL AND status <> 'disabled'
        "#,
    )
    .bind(account_id)
    .execute(&state.db)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;

    state.ewma.reset_account(account_id);
    state.http_pool.evict_account(account_id);
    state.ws_pool.evict_account(account_id);
    state
        .publish_invalidation_cluster(&InvalidationEvent::EwmaReset { account_id })
        .await;
    // BE-14: Synchronously reload local scheduler snapshot BEFORE evaluating `still_quota_paused`
    // so the check observes the newly cleared `status = 'active'` rather than stale `Error`.
    state.reload_scheduler_snapshot().await;
    let still_quota_paused = state
        .snapshots
        .load()
        .by_id
        .get(&account_id)
        .map(|a| {
            let settings = state.settings.load();
            matches!(
                evaluate_account_runtime(a, &settings.quota_auto_pause, Utc::now()).status,
                apicloud_core::domain::AccountRuntimeStatus::QuotaPaused
            )
        })
        .unwrap_or(false);
    state
        .publish_invalidation_cluster(&InvalidationEvent::Scheduler)
        .await;
    invalidate_models_everywhere(&state).await;

    let ip = extract_real_ip_with_peer(&headers, state.cfg.trust_proxy_headers, peer);
    audit_or_warn(
        &state,
        &user,
        "account.reset_status",
        "account",
        Some(&account_id.to_string()),
        json!({ "account_id": account_id, "quota_paused": still_quota_paused }),
        &ip,
    )
    .await;

    Ok(Json(json!({ "reset": true, "quota_paused": still_quota_paused })))
}

pub async fn delete_account(
    State(state): State<AppState>,
    user: AuthUser,
    OptionalPeerAddr(peer): OptionalPeerAddr,
    headers: HeaderMap,
    AppPath(account_id): AppPath<i64>,
) -> ApiResult<Json<serde_json::Value>> {
    user.require_admin()?;
    let mut tx = state
        .db
        .begin()
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    let res = sqlx::query(
        "UPDATE accounts SET deleted_at = now(), schedulable = FALSE, status = 'disabled', updated_at = now() WHERE id = $1 AND deleted_at IS NULL",
    )
    .bind(account_id)
    .execute(&mut *tx)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;
    if res.rows_affected() == 0 {
        return Err(AppError::not_found("ACCOUNT_NOT_FOUND", "Account not found").into());
    }
    sqlx::query("DELETE FROM account_groups WHERE account_id = $1")
        .bind(account_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    tx.commit()
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    if let Err(e) = cleanup_account_redis_keys(&state.redis, account_id).await {
        warn!(account_id, error = %e, "Failed to clean up Redis keys for deleted account");
    }
    state.http_pool.evict_account(account_id);
    state.ws_pool.evict_account(account_id);
    state.ewma.reset_account(account_id);
    state
        .publish_invalidation_cluster(&InvalidationEvent::EwmaReset { account_id })
        .await;
    state.reload_scheduler_snapshot().await;
    state.account_usage_l1.invalidate_all();
    state.quota_planner_l1.invalidate_all();
    state
        .publish_invalidation_cluster(&InvalidationEvent::Scheduler)
        .await;
    invalidate_models_everywhere(&state).await;

    let ip = extract_real_ip_with_peer(&headers, state.cfg.trust_proxy_headers, peer);
    audit_or_warn(
        &state,
        &user,
        "account.delete",
        "account",
        Some(&account_id.to_string()),
        json!({ "account_id": account_id }),
        &ip,
    )
    .await;
    Ok(Json(json!({ "deleted": true })))
}

/// Generate PKCE OAuth authorization URL for onboarding a ChatGPT OAuth subscription account.
/// Stores state in Redis bound to the initiating admin `user_id` (R2-014, R2-129).
pub async fn openai_oauth_url(
    State(state): State<AppState>,
    user: AuthUser,
    OptionalPeerAddr(peer): OptionalPeerAddr,
    headers: HeaderMap,
) -> ApiResult<Json<serde_json::Value>> {
    user.require_admin()?;
    let challenge = generate_pkce_auth_url_with_originator(
        None,
        Some(&state.settings.load().codex_client.canonical_originator),
    );
    store_oauth_pkce_state(
        &state.redis,
        &challenge.state,
        user.user_id,
        &challenge.code_verifier,
        &challenge.redirect_uri,
        1800,
    )
    .await?;
    let ip = extract_real_ip_with_peer(&headers, state.cfg.trust_proxy_headers, peer);
    audit_or_warn(
        &state,
        &user,
        "account.oauth_url",
        "account",
        None,
        json!({ "redirect_uri": challenge.redirect_uri }),
        &ip,
    )
    .await;
    Ok(Json(json!({
        "auth_url": challenge.auth_url,
        "state": challenge.state,
        "redirect_uri": challenge.redirect_uri,
    })))
}

#[derive(Debug, Deserialize)]
pub struct OAuthExchangeReq {
    pub name: String,
    pub code: String,
    pub state: String,
    pub proxy_id: Option<i64>,
    pub priority: Option<i32>,
    pub concurrency: Option<i32>,
    #[serde(default)]
    pub group_ids: Vec<i64>,
}

pub async fn openai_oauth_exchange(
    State(state): State<AppState>,
    user: AuthUser,
    OptionalPeerAddr(peer): OptionalPeerAddr,
    headers: HeaderMap,
    AppJson(req): AppJson<OAuthExchangeReq>,
) -> ApiResult<Json<serde_json::Value>> {
    user.require_admin()?;
    let acc_name = validate_text_field("name", &req.name, 1, 100, "INVALID_ACCOUNT_NAME")?;
    let auth_code = validate_text_field("code", &req.code, 4, 2048, "INVALID_OAUTH_CODE")?;
    let state_token = validate_text_field("state", &req.state, 4, 256, "INVALID_OAUTH_STATE")?;
    let group_ids = dedup_and_cap_ids(&req.group_ids, "group_ids")?;

    // Resolve and validate proxy fail-closed from DB BEFORE touching OAuth state (R2-009, R2-027)
    let proxy = if let Some(pid) = req.proxy_id {
        let p = state.load_active_proxy_from_db(pid).await?;
        Some(p)
    } else {
        None
    };

    // Verify PKCE state ownership via Redis (single source of truth; no stale local cache fallback)
    // and atomically consume via GETDEL BEFORE calling external token exchange to prevent replays!
    let (peek_actor_id, _, _) = peek_oauth_pkce_state(&state.redis, &state_token)
        .await?
        .ok_or_else(|| {
            AppError::bad_request("INVALID_OAUTH_STATE", "OAuth state expired or invalid")
        })?;
    if peek_actor_id != user.user_id {
        return Err(AppError::forbidden(
            "OAUTH_STATE_OWNER_MISMATCH",
            "OAuth state belongs to a different administrator session",
        )
        .into());
    }
    let (actor_id, verifier, redirect_uri) = consume_oauth_pkce_state(&state.redis, &state_token)
        .await?
        .ok_or_else(|| {
            AppError::bad_request("INVALID_OAUTH_STATE", "OAuth state already consumed or expired")
        })?;
    if actor_id != user.user_id {
        return Err(AppError::forbidden(
            "OAUTH_STATE_OWNER_MISMATCH",
            "OAuth state belongs to a different administrator session",
        )
        .into());
    }

    let seed = generate_fingerprint_seed();
    let os_profile = derive_os_profile_for_seed(&seed);
    let settings_now = state.settings.load_full();
    let tok_res = match state.test_upstream_overrides.oauth_token_url.as_deref() {
        Some(url) => {
            exchange_oauth_code_at_with_policy(
                &state.http_pool,
                0,
                proxy.as_ref(),
                &auth_code,
                &verifier,
                &redirect_uri,
                url,
                std::time::Duration::from_secs(20),
                Some(&settings_now.codex_client),
                Some(os_profile),
            )
            .await
        }
        None => {
            exchange_oauth_code_with_policy(
                &state.http_pool,
                0,
                proxy.as_ref(),
                &auth_code,
                &verifier,
                &redirect_uri,
                Some(&settings_now.codex_client),
                Some(os_profile),
            )
            .await
        }
    };
    let tok = match tok_res {
        Ok(t) => t,
        Err(e) => {
            state.http_pool.evict_account(0);
            return Err(e.into());
        }
    };

    let claims = tok
        .id_token
        .as_deref()
        .map(parse_id_token_claims)
        .unwrap_or_default();
    let (sub_plan, sub_exp) = match state.test_upstream_overrides.subscriptions_url.as_deref() {
        Some(url) => {
            fetch_subscription_expiry_at_with_profile(
                &state.http_pool,
                0,
                proxy.as_ref(),
                &tok.access_token,
                claims.chatgpt_account_id.as_deref(),
                url,
                std::time::Duration::from_secs(20),
                Some(&settings_now.codex_client),
                Some(os_profile),
            )
            .await
        }
        None => {
            fetch_subscription_expiry_with_profile(
                &state.http_pool,
                0,
                proxy.as_ref(),
                &tok.access_token,
                claims.chatgpt_account_id.as_deref(),
                Some(&settings_now.codex_client),
                Some(os_profile),
            )
            .await
        }
    }
    .unwrap_or((None, None));
    // Immediately evict temporary onboarding pool `account_id=0` so next onboarded account gets fresh TLS/H2 (R2-014)
    state.http_pool.evict_account(0);

    // Default to "unknown" (never silently promote to "pro" when subscription probe fails, R2-222)
    let plan_type = sub_plan
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            claims
                .plan_type
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .map(ToString::to_string)
        .unwrap_or_else(|| "unknown".into());
    let token_exp = Utc::now() + Duration::seconds(clamp_oauth_expires_in(tok.expires_in));
    let creds = json!({
        "access_token": tok.access_token,
        "refresh_token": tok.refresh_token,
        "id_token": tok.id_token,
        "token_expires_at": token_exp.to_rfc3339(),
        "email": claims.email,
        "chatgpt_account_id": claims.chatgpt_account_id,
        "chatgpt_user_id": claims.chatgpt_user_id,
        "plan_type": plan_type,
        "subscription_expires_at": sub_exp.map(|d| d.to_rfc3339()),
    });
    let creds_enc = encrypt_secret(state.aes_key_ref(), &creds.to_string())?;

    let mut initial_extra_map = serde_json::Map::new();
    initial_extra_map.insert(CODEX_FINGERPRINT_SEED_KEY.into(), json!(seed));
    initial_extra_map.insert(CODEX_OS_PROFILE_KEY.into(), json!(os_profile));
    initial_extra_map.insert("plan_type".into(), json!(plan_type));
    if let Some(exp) = sub_exp {
        initial_extra_map.insert("subscription_expires_at".into(), json!(exp.to_rfc3339()));
    }
    let initial_extra = serde_json::Value::Object(initial_extra_map);
    let mut tx = state
        .db
        .begin()
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;
    let r = sqlx::query(
        r#"
        INSERT INTO accounts (name, auth_type, credentials_encrypted, extra, proxy_id, priority, concurrency, expires_at, auto_pause_on_expired)
        VALUES ($1, 'oauth', $2, $3, $4, $5, $6, $7, TRUE)
        RETURNING id
        "#,
    )
    .bind(&acc_name)
    .bind(&creds_enc)
    .bind(&initial_extra)
    .bind(req.proxy_id)
    .bind(req.priority.unwrap_or(1).clamp(1, 100))
    .bind(req.concurrency.unwrap_or(5).clamp(1, 500))
    .bind(sub_exp)
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;

    let aid: i64 = r.get("id");
    if !group_ids.is_empty() {
        sqlx::query(
            r#"
            INSERT INTO account_groups (account_id, group_id)
            SELECT $1, g.id
            FROM groups g
            WHERE g.id = ANY($2) AND g.deleted_at IS NULL
            ON CONFLICT DO NOTHING
            "#,
        )
        .bind(aid)
        .bind(&group_ids)
        .execute(&mut *tx)
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;
    }
    let mut warnings: Vec<String> = Vec::new();
    if let Some(pid) = req.proxy_id {
        let px_cap: Option<i32> =
            sqlx::query_scalar("SELECT max_accounts FROM proxies WHERE id = $1 AND deleted_at IS NULL")
                .bind(pid)
                .fetch_optional(&mut *tx)
                .await
                .map_err(|e| AppError::Database(e.to_string()))?;
        let active_bound: i64 = sqlx::query_scalar(
            "SELECT COUNT(*)::bigint FROM accounts WHERE proxy_id = $1 AND deleted_at IS NULL AND status = 'active'",
        )
        .bind(pid)
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;
        if let Some(max_acc) = px_cap
            && active_bound > max_acc as i64
        {
            let msg = format!(
                "Proxy {pid} now has {active_bound} active accounts (exceeds max_accounts={max_acc})"
            );
            warn!(proxy_id = pid, active_bound, max_accounts = max_acc, "{msg}");
            warnings.push(msg);
        }
    }
    if let Some(cid) = claims.chatgpt_account_id.as_deref().filter(|s| !s.is_empty()) {
        // Best-effort non-blocking duplicate warning (credentials_encrypted cannot be SQL-queried).
        let dup_acc = state.snapshots.load().by_id.values().find_map(|a| {
            if a.id != aid
                && a.credentials
                    .get("chatgpt_account_id")
                    .and_then(|v| v.as_str())
                    == Some(cid)
            {
                Some((a.id, a.status.clone()))
            } else {
                None
            }
        });
        if let Some((existing_id, existing_status)) = dup_acc {
            let msg = format!(
                "chatgpt_account_id already exists on account #{existing_id} (status={existing_status})"
            );
            warn!(
                account_id = aid,
                existing_account_id = existing_id,
                existing_status = %existing_status,
                "{msg}"
            );
            warnings.push(msg);
        }
    }

    tx.commit()
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    state.reload_scheduler_snapshot().await;
    state.account_usage_l1.invalidate_all();
    state
        .publish_invalidation_cluster(&InvalidationEvent::Scheduler)
        .await;
    invalidate_models_everywhere(&state).await;

    let ip = extract_real_ip_with_peer(&headers, state.cfg.trust_proxy_headers, peer);
    let mut audit_detail = json!({ "name": acc_name, "plan_type": plan_type, "proxy_id": req.proxy_id });
    if !warnings.is_empty()
        && let Some(obj) = audit_detail.as_object_mut()
    {
        obj.insert("warnings".into(), json!(warnings));
    }
    audit_or_warn(
        &state,
        &user,
        "account.oauth_create",
        "account",
        Some(&aid.to_string()),
        audit_detail,
        &ip,
    )
    .await;
    let mut resp_json = json!({ "id": aid, "plan_type": plan_type, "subscription_expires_at": sub_exp });
    if !warnings.is_empty()
        && let Some(obj) = resp_json.as_object_mut()
    {
        obj.insert("warnings".into(), json!(warnings));
    }
    Ok(Json(resp_json))
}

/// Refresh OAuth quota snapshot (`/wham/usage`) + subscription expiry sync via unified `wreq` Firefox pool.
/// Enforces per-account singleflight, admin rate-limit, fail-closed active proxy check, and 401 token refresh retry (R2-023, R2-136, R2-237).
pub async fn refresh_account_quota(
    State(state): State<AppState>,
    user: AuthUser,
    OptionalPeerAddr(peer): OptionalPeerAddr,
    headers: HeaderMap,
    AppPath(account_id): AppPath<i64>,
) -> ApiResult<Json<serde_json::Value>> {
    user.require_admin()?;
    let client_ip = extract_real_ip_with_peer(&headers, state.cfg.trust_proxy_headers, peer);
    if !check_ip_rate_limit(
        &state.redis,
        "account_quota_refresh",
        &format!("{}:{}", user.user_id, client_ip),
        30,
        60,
    )
    .await
    .unwrap_or(true)
    {
        return Err(AppError::rate_limited(
            "QUOTA_REFRESH_RATE_LIMITED",
            "Too many quota refresh requests; try again shortly",
            Some(60),
        )
        .into());
    }

    // Per-account singleflight lock prevents concurrent out-of-order overwrites of `extra`/`expires_at` (R2-136).
    // Bound map growth when accounts are deleted or cycled (BE-20).
    if state.account_quota_refresh_sf.len() > 256 {
        state
            .account_quota_refresh_sf
            .retain(|_, v| Arc::strong_count(v) > 1);
    }
    let sf_lock = state
        .account_quota_refresh_sf
        .entry(account_id)
        .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
        .clone();
    let _sf_guard = sf_lock.lock().await;

    let mut ctx = prepare_oauth_probe_context(&state, account_id).await?;

    let fetch_wham = |tok: String, cid: Option<String>| {
        let http_pool = state.http_pool.clone();
        let proxy_ref = ctx.proxy.clone();
        let os_profile = ctx.os_profile.clone();
        let override_url = state.test_upstream_overrides.wham_usage_url.clone();
        let settings_now = state.settings.load_full();
        async move {
            match override_url.as_deref() {
                Some(url) => {
                    fetch_wham_usage_at_with_profile(
                        &http_pool,
                        account_id,
                        proxy_ref.as_ref(),
                        &tok,
                        cid.as_deref(),
                        url,
                        std::time::Duration::from_secs(20),
                        Some(&settings_now.codex_client),
                        os_profile.as_deref(),
                    )
                    .await
                }
                None => {
                    fetch_wham_usage_with_profile(
                        &http_pool,
                        account_id,
                        proxy_ref.as_ref(),
                        &tok,
                        cid.as_deref(),
                        Some(&settings_now.codex_client),
                        os_profile.as_deref(),
                    )
                    .await
                }
            }
        }
    };

    let quota = match fetch_wham(ctx.access_token.clone(), ctx.chatgpt_aid.clone()).await {
        Ok(q) => q,
        Err(first_err) if is_upstream_auth_error(&first_err) => {
            // Retry once on upstream 401 by refreshing OAuth token (R2-136)
            match state.refresh_and_persist_oauth_token(account_id).await {
                OAuthRefreshOutcome::Refreshed(fresh_token) => {
                    ctx.access_token = fresh_token;
                    if let Some(fresh_acc) = state.snapshots.load().by_id.get(&account_id) {
                        ctx.chatgpt_aid = fresh_acc
                            .credentials
                            .get("chatgpt_account_id")
                            .and_then(|v| v.as_str())
                            .map(ToString::to_string);
                    }
                    fetch_wham(ctx.access_token.clone(), ctx.chatgpt_aid.clone()).await?
                }
                _ => return Err(first_err.into()),
            }
        }
        Err(first_err) => return Err(first_err.into()),
    };

    let settings_sub = state.settings.load_full();
    let (sub_plan, sub_exp) = match state.test_upstream_overrides.subscriptions_url.as_deref() {
        Some(url) => {
            fetch_subscription_expiry_at_with_profile(
                &state.http_pool,
                account_id,
                ctx.proxy.as_ref(),
                &ctx.access_token,
                ctx.chatgpt_aid.as_deref(),
                url,
                std::time::Duration::from_secs(20),
                Some(&settings_sub.codex_client),
                ctx.os_profile.as_deref(),
            )
            .await
        }
        None => {
            fetch_subscription_expiry_with_profile(
                &state.http_pool,
                account_id,
                ctx.proxy.as_ref(),
                &ctx.access_token,
                ctx.chatgpt_aid.as_deref(),
                Some(&settings_sub.codex_client),
                ctx.os_profile.as_deref(),
            )
            .await
        }
    }
    .unwrap_or((None, None));

    // Persist refreshed `plan_type` & `subscription_expires_at` into `accounts.extra` (and `expires_at`
    // column via `update_account_codex_extra`) without rewriting `credentials_encrypted`, avoiding
    // lockless CAS-free races against concurrent single-use OAuth `refresh_token` rotation (R2-237).
    let mut patch = json!({
        "codex_5h_used_percent": quota.five_hour_used_percent,
        "codex_5h_reset_at": quota.five_hour_reset_at.map(|d| d.to_rfc3339()),
        "codex_7d_used_percent": quota.seven_day_used_percent,
        "codex_7d_reset_at": quota.seven_day_reset_at.map(|d| d.to_rfc3339()),
        "codex_7d_window_minutes": quota.seven_day_window_minutes,
        "codex_credits": quota.credits_balance,
        "codex_credits_has_credits": quota.credits_has_credits,
        "codex_credits_unlimited": quota.credits_unlimited,
        "codex_usage_updated_at": Utc::now().to_rfc3339(),
    });
    if let Some(obj) = patch.as_object_mut() {
        if let Some(new_plan) = sub_plan
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            obj.insert("plan_type".into(), json!(new_plan));
        }
        if let Some(exp) = sub_exp {
            obj.insert("subscription_expires_at".into(), json!(exp.to_rfc3339()));
        }
    }
    update_account_codex_extra(&state.db, account_id, patch, sub_exp).await?;
    // Synchronously reload local snapshot before invalidating usage L1 so immediate list_accounts never reads stale extra/window_start
    state.reload_scheduler_snapshot().await;
    state.account_usage_l1.invalidate_all();
    state.quota_planner_l1.invalidate_all();
    state
        .publish_invalidation_cluster(&InvalidationEvent::Scheduler)
        .await;

    audit_or_warn(
        &state,
        &user,
        "account.refresh_quota",
        "account",
        Some(&account_id.to_string()),
        json!({
            "five_hour_used_percent": quota.five_hour_used_percent,
            "seven_day_used_percent": quota.seven_day_used_percent,
            "credits_balance": quota.credits_balance,
            "plan_type": sub_plan,
        }),
        &client_ip,
    )
    .await;

    Ok(Json(json!({ "refreshed": true, "quota": quota })))
}

struct OAuthProbeContext {
    proxy: Option<apicloud_core::domain::ProxySnapshot>,
    access_token: String,
    chatgpt_aid: Option<String>,
    os_profile: Option<String>,
}

async fn prepare_oauth_probe_context(
    state: &AppState,
    account_id: i64,
) -> Result<OAuthProbeContext, AppError> {
    let snap = state.snapshots.load();
    let acc = snap
        .by_id
        .get(&account_id)
        .cloned()
        .ok_or_else(|| AppError::not_found("ACCOUNT_NOT_FOUND", "Account not found"))?;
    if !acc.auth_type.is_codex_oauth_like() {
        return Err(AppError::bad_request(
            "NOT_OAUTH_ACCOUNT",
            "Only OAuth/Codex accounts support quota probe",
        ));
    }

    let proxy = if let Some(pid) = acc.proxy_id {
        Some(state.load_active_proxy_from_db(pid).await?)
    } else {
        None
    };

    let mut access_token = acc
        .credentials
        .get("access_token")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let mut chatgpt_aid = acc
        .credentials
        .get("chatgpt_account_id")
        .and_then(|v| v.as_str())
        .map(ToString::to_string);

    let token_expiring = acc
        .credentials
        .get("token_expires_at")
        .and_then(|v| v.as_str())
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .is_some_and(|exp| exp.with_timezone(&Utc) <= Utc::now() + Duration::minutes(5));
    if (access_token.is_empty() || token_expiring)
        && let OAuthRefreshOutcome::Refreshed(fresh_token) =
            state.refresh_and_persist_oauth_token(account_id).await
    {
        access_token = fresh_token;
        if let Some(fresh_acc) = state.snapshots.load().by_id.get(&account_id) {
            chatgpt_aid = fresh_acc
                .credentials
                .get("chatgpt_account_id")
                .and_then(|v| v.as_str())
                .map(ToString::to_string);
        }
    }

    let os_profile = resolve_account_os_profile(&acc);
    Ok(OAuthProbeContext {
        proxy,
        access_token,
        chatgpt_aid,
        os_profile,
    })
}

fn is_upstream_auth_error(err: &AppError) -> bool {
    matches!(
        err,
        AppError::Api { code, .. }
            if matches!(
                code.as_str(),
                "WHAM_USAGE_UNAUTHORIZED"
                    | "WHAM_RESET_CREDITS_UNAUTHORIZED"
                    | "WHAM_RESET_CONSUME_UNAUTHORIZED"
            )
    )
}

async fn call_wham_reset_credits(
    state: &AppState,
    account_id: i64,
    ctx: &mut OAuthProbeContext,
) -> Result<apicloud_openai::oauth::ResetCreditsSnapshot, AppError> {
    let run_once = |tok: String, cid: Option<String>| {
        let http_pool = state.http_pool.clone();
        let proxy_ref = ctx.proxy.clone();
        let os_profile = ctx.os_profile.clone();
        let override_url = state.test_upstream_overrides.wham_reset_credits_url.clone();
        let settings_now = state.settings.load_full();
        async move {
            match override_url.as_deref() {
                Some(url) => {
                    fetch_wham_reset_credits_at_with_profile(
                        &http_pool,
                        account_id,
                        proxy_ref.as_ref(),
                        &tok,
                        cid.as_deref(),
                        url,
                        std::time::Duration::from_secs(20),
                        Some(&settings_now.codex_client),
                        os_profile.as_deref(),
                    )
                    .await
                }
                None => {
                    fetch_wham_reset_credits_with_profile(
                        &http_pool,
                        account_id,
                        proxy_ref.as_ref(),
                        &tok,
                        cid.as_deref(),
                        Some(&settings_now.codex_client),
                        os_profile.as_deref(),
                    )
                    .await
                }
            }
        }
    };

    match run_once(ctx.access_token.clone(), ctx.chatgpt_aid.clone()).await {
        Ok(res) => Ok(res),
        Err(first_err) if is_upstream_auth_error(&first_err) => {
            match state.refresh_and_persist_oauth_token(account_id).await {
                OAuthRefreshOutcome::Refreshed(fresh_token) => {
                    ctx.access_token = fresh_token;
                    if let Some(fresh_acc) = state.snapshots.load().by_id.get(&account_id) {
                        ctx.chatgpt_aid = fresh_acc
                            .credentials
                            .get("chatgpt_account_id")
                            .and_then(|v| v.as_str())
                            .map(ToString::to_string);
                    }
                    run_once(ctx.access_token.clone(), ctx.chatgpt_aid.clone()).await
                }
                _ => Err(first_err),
            }
        }
        Err(err) => Err(err),
    }
}

/// Query available upstream banked rate-limit reset credits (`/wham/rate-limit-reset-credits`).
pub async fn query_account_reset_credits(
    State(state): State<AppState>,
    user: AuthUser,
    OptionalPeerAddr(peer): OptionalPeerAddr,
    headers: HeaderMap,
    AppPath(account_id): AppPath<i64>,
) -> ApiResult<Json<serde_json::Value>> {
    user.require_admin()?;
    let client_ip = extract_real_ip_with_peer(&headers, state.cfg.trust_proxy_headers, peer);
    if !check_ip_rate_limit(
        &state.redis,
        "account_reset_credits_query",
        &format!("{}:{}", user.user_id, client_ip),
        30,
        60,
    )
    .await
    .unwrap_or(true)
    {
        return Err(AppError::rate_limited(
            "RESET_CREDITS_RATE_LIMITED",
            "Too many reset-credits requests; try again shortly",
            Some(60),
        )
        .into());
    }

    if state.account_quota_refresh_sf.len() > 256 {
        state
            .account_quota_refresh_sf
            .retain(|_, v| Arc::strong_count(v) > 1);
    }
    let sf_lock = state
        .account_quota_refresh_sf
        .entry(account_id)
        .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
        .clone();
    let _sf_guard = sf_lock.lock().await;

    let mut ctx = prepare_oauth_probe_context(&state, account_id).await?;
    let snap = call_wham_reset_credits(&state, account_id, &mut ctx).await?;

    let patch = json!({
        "codex_reset_credits_count": snap.available_count,
        "codex_reset_credits_next_expires_at": snap.next_expires_at.map(|d| d.to_rfc3339()),
        "codex_reset_credits_updated_at": Utc::now().to_rfc3339(),
    });
    update_account_codex_extra(&state.db, account_id, patch, None).await?;
    state.reload_scheduler_snapshot().await;
    state
        .publish_invalidation_cluster(&InvalidationEvent::Scheduler)
        .await;

    audit_or_warn(
        &state,
        &user,
        "account.query_reset_credits",
        "account",
        Some(&account_id.to_string()),
        json!({
            "available_count": snap.available_count,
            "next_expires_at": snap.next_expires_at,
        }),
        &client_ip,
    )
    .await;

    Ok(Json(json!({
        "queried": true,
        "available_count": snap.available_count,
        "next_expires_at": snap.next_expires_at,
        "credits": snap.credits,
    })))
}

async fn call_wham_reset_consume(
    state: &AppState,
    account_id: i64,
    ctx: &mut OAuthProbeContext,
    credit_id: Option<&str>,
    redeem_request_id: &str,
) -> Result<apicloud_openai::oauth::ResetCreditConsumeResult, AppError> {
    let run_consume = |tok: String, cid: Option<String>| {
        let http_pool = state.http_pool.clone();
        let proxy_ref = ctx.proxy.clone();
        let os_profile = ctx.os_profile.clone();
        let override_url = state
            .test_upstream_overrides
            .wham_reset_credits_consume_url
            .clone();
        let credit_id_opt = credit_id.map(ToString::to_string);
        let req_id = redeem_request_id.to_string();
        let settings_now = state.settings.load_full();
        async move {
            match override_url.as_deref() {
                Some(url) => {
                    consume_wham_reset_credit_at_with_profile(
                        &http_pool,
                        account_id,
                        proxy_ref.as_ref(),
                        &tok,
                        cid.as_deref(),
                        credit_id_opt.as_deref(),
                        &req_id,
                        url,
                        std::time::Duration::from_secs(20),
                        Some(&settings_now.codex_client),
                        os_profile.as_deref(),
                    )
                    .await
                }
                None => {
                    consume_wham_reset_credit_with_profile(
                        &http_pool,
                        account_id,
                        proxy_ref.as_ref(),
                        &tok,
                        cid.as_deref(),
                        credit_id_opt.as_deref(),
                        &req_id,
                        Some(&settings_now.codex_client),
                        os_profile.as_deref(),
                    )
                    .await
                }
            }
        }
    };

    match run_consume(ctx.access_token.clone(), ctx.chatgpt_aid.clone()).await {
        Ok(r) => Ok(r),
        Err(first_err) if is_upstream_auth_error(&first_err) => {
            match state.refresh_and_persist_oauth_token(account_id).await {
                OAuthRefreshOutcome::Refreshed(fresh_token) => {
                    ctx.access_token = fresh_token;
                    if let Some(fresh_acc) = state.snapshots.load().by_id.get(&account_id) {
                        ctx.chatgpt_aid = fresh_acc
                            .credentials
                            .get("chatgpt_account_id")
                            .and_then(|v| v.as_str())
                            .map(ToString::to_string);
                    }
                    run_consume(ctx.access_token.clone(), ctx.chatgpt_aid.clone()).await
                }
                _ => Err(first_err),
            }
        }
        Err(err) => Err(err),
    }
}

/// Consume one upstream banked rate-limit reset credit (`/wham/rate-limit-reset-credits/consume`),
/// immediately refreshing quota snapshot and clearing transient rate-limit/cooldown flags.
pub async fn consume_account_reset_credit(
    State(state): State<AppState>,
    user: AuthUser,
    OptionalPeerAddr(peer): OptionalPeerAddr,
    headers: HeaderMap,
    AppPath(account_id): AppPath<i64>,
) -> ApiResult<Json<serde_json::Value>> {
    user.require_admin()?;
    let client_ip = extract_real_ip_with_peer(&headers, state.cfg.trust_proxy_headers, peer);
    if !check_ip_rate_limit(
        &state.redis,
        "account_reset_credits_consume",
        &format!("{}:{}", user.user_id, client_ip),
        10,
        60,
    )
    .await
    .unwrap_or(true)
    {
        return Err(AppError::rate_limited(
            "RESET_CREDITS_RATE_LIMITED",
            "Too many reset-credits requests; try again shortly",
            Some(60),
        )
        .into());
    }

    if state.account_quota_refresh_sf.len() > 256 {
        state
            .account_quota_refresh_sf
            .retain(|_, v| Arc::strong_count(v) > 1);
    }
    let sf_lock = state
        .account_quota_refresh_sf
        .entry(account_id)
        .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
        .clone();
    let _sf_guard = sf_lock.lock().await;

    let mut ctx = prepare_oauth_probe_context(&state, account_id).await?;
    let current = call_wham_reset_credits(&state, account_id, &mut ctx).await?;

    if current.available_count <= 0 {
        let zero_patch = json!({
            "codex_reset_credits_count": 0,
            "codex_reset_credits_next_expires_at": serde_json::Value::Null,
            "codex_reset_credits_updated_at": Utc::now().to_rfc3339(),
        });
        let _ = update_account_codex_extra(&state.db, account_id, zero_patch, None).await;
        state.reload_scheduler_snapshot().await;
        state
            .publish_invalidation_cluster(&InvalidationEvent::Scheduler)
            .await;
        return Err(AppError::bad_request(
            "NO_RESET_CREDITS_AVAILABLE",
            "No available rate-limit reset credits for this account",
        )
        .into());
    }

    let selected_credit_id = current
        .credits
        .first()
        .map(|c| c.credit_id.as_str())
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let redeem_request_id = uuid::Uuid::new_v4().to_string();

    let consume_res = call_wham_reset_consume(
        &state,
        account_id,
        &mut ctx,
        selected_credit_id.as_deref(),
        &redeem_request_id,
    )
    .await?;

    let now = Utc::now();
    let settings_refresh = state.settings.load_full();
    // Best-effort refresh of live quota + remaining reset credits immediately after consuming
    let refreshed_quota = match state.test_upstream_overrides.wham_usage_url.as_deref() {
        Some(url) => {
            fetch_wham_usage_at_with_profile(
                &state.http_pool,
                account_id,
                ctx.proxy.as_ref(),
                &ctx.access_token,
                ctx.chatgpt_aid.as_deref(),
                url,
                std::time::Duration::from_secs(20),
                Some(&settings_refresh.codex_client),
                ctx.os_profile.as_deref(),
            )
            .await
            .ok()
        }
        None => fetch_wham_usage_with_profile(
            &state.http_pool,
            account_id,
            ctx.proxy.as_ref(),
            &ctx.access_token,
            ctx.chatgpt_aid.as_deref(),
            Some(&settings_refresh.codex_client),
            ctx.os_profile.as_deref(),
        )
        .await
        .ok(),
    };
    let refreshed_credits = call_wham_reset_credits(&state, account_id, &mut ctx)
        .await
        .ok();

    let next_count = refreshed_credits
        .as_ref()
        .map(|c| c.available_count)
        .unwrap_or_else(|| (current.available_count - 1).max(0));
    let next_exp = match refreshed_credits.as_ref() {
        Some(c) => c.next_expires_at,
        None => current.credits.iter().skip(1).find_map(|c| c.expires_at),
    };

    let mut patch = json!({
        "codex_reset_credits_count": next_count,
        "codex_reset_credits_next_expires_at": next_exp.map(|d| d.to_rfc3339()),
        "codex_reset_credits_updated_at": now.to_rfc3339(),
        "codex_last_reset_consumed_at": now.to_rfc3339(),
    });
    if let Some(ref q) = refreshed_quota {
        patch["codex_5h_used_percent"] = json!(q.five_hour_used_percent);
        patch["codex_5h_reset_at"] = json!(q.five_hour_reset_at.map(|d| d.to_rfc3339()));
        patch["codex_7d_used_percent"] = json!(q.seven_day_used_percent);
        patch["codex_7d_reset_at"] = json!(q.seven_day_reset_at.map(|d| d.to_rfc3339()));
        patch["codex_7d_window_minutes"] = json!(q.seven_day_window_minutes);
        patch["codex_credits"] = json!(q.credits_balance);
        patch["codex_credits_has_credits"] = json!(q.credits_has_credits);
        patch["codex_credits_unlimited"] = json!(q.credits_unlimited);
        patch["codex_usage_updated_at"] = json!(now.to_rfc3339());
    } else {
        // Optimistically clear 5h/7d utilization and stale reset timestamps if immediate follow-up probe transiently failed
        patch["codex_5h_used_percent"] = json!(0.0);
        patch["codex_5h_reset_at"] = serde_json::Value::Null;
        patch["codex_7d_used_percent"] = json!(0.0);
        patch["codex_7d_reset_at"] = serde_json::Value::Null;
        patch["codex_usage_updated_at"] = json!(now.to_rfc3339());
    }

    update_account_codex_extra(&state.db, account_id, patch, None).await?;

    // Clear transient rate-limit / overload / cooldown timestamps without overriding manually disabled accounts
    let _ = sqlx::query(
        r#"
        UPDATE accounts SET
            rate_limited_at = NULL,
            rate_limit_reset_at = NULL,
            overload_until = NULL,
            temp_unschedulable_until = NULL,
            temp_unschedulable_reason = NULL,
            updated_at = now()
        WHERE id = $1 AND deleted_at IS NULL AND status <> 'disabled'
        "#,
    )
    .bind(account_id)
    .execute(&state.db)
    .await;

    state.ewma.reset_account(account_id);
    state
        .publish_invalidation_cluster(&InvalidationEvent::EwmaReset { account_id })
        .await;
    state.reload_scheduler_snapshot().await;
    state.account_usage_l1.invalidate_all();
    state.quota_planner_l1.invalidate_all();
    state
        .publish_invalidation_cluster(&InvalidationEvent::Scheduler)
        .await;

    audit_or_warn(
        &state,
        &user,
        "account.consume_reset_credit",
        "account",
        Some(&account_id.to_string()),
        json!({
            "credit_id": consume_res.credit_id,
            "redeem_request_id": consume_res.redeem_request_id,
            "windows_reset": consume_res.windows_reset,
            "remaining_count": next_count,
            "quota_refreshed": refreshed_quota.is_some(),
        }),
        &client_ip,
    )
    .await;

    Ok(Json(json!({
        "consumed": true,
        "result": consume_res,
        "available_count": next_count,
        "next_expires_at": next_exp,
        "quota_refreshed": refreshed_quota.is_some(),
    })))
}

// =============================================================================
// Single-Source-of-Truth Runtime Settings & DB-Only Registration Domain Policy
// =============================================================================

fn merge_json_patch(base: &mut serde_json::Value, patch: serde_json::Value) {
    match (base, patch) {
        (serde_json::Value::Object(b), serde_json::Value::Object(p)) => {
            for (k, v) in p {
                merge_json_patch(b.entry(k).or_insert(serde_json::Value::Null), v);
            }
        }
        (b, p) => {
            *b = p;
        }
    }
}

fn validate_scheduler_settings(sc: &SchedulerSettings) -> Result<(), AppError> {
    for (name, val) in [
        ("weight_priority", sc.weight_priority),
        ("weight_load", sc.weight_load),
        ("weight_queue", sc.weight_queue),
        ("weight_error_rate", sc.weight_error_rate),
        ("weight_ttft", sc.weight_ttft),
        ("weight_reset", sc.weight_reset),
        ("weight_quota_headroom", sc.weight_quota_headroom),
        ("weight_upstream_cost", sc.weight_upstream_cost),
    ] {
        if !val.is_finite() || !(0.0..=100.0).contains(&val) {
            return Err(AppError::bad_request(
                "INVALID_SCHEDULER_WEIGHT",
                format!("{name} must be a finite number between 0 and 100"),
            ));
        }
    }
    if !(1..=8).contains(&sc.lb_top_k) {
        return Err(AppError::bad_request(
            "INVALID_SCHEDULER_TOP_K",
            "lb_top_k must be between 1 and 8",
        ));
    }
    if !sc.sticky_escape_ttft_ms.is_finite()
        || !(0.0..=300_000.0).contains(&sc.sticky_escape_ttft_ms)
    {
        return Err(AppError::bad_request(
            "INVALID_STICKY_TTFT",
            "sticky_escape_ttft_ms must be between 0 and 300000",
        ));
    }
    if !sc.sticky_escape_error_rate.is_finite() || !(0.0..=1.0).contains(&sc.sticky_escape_error_rate)
    {
        return Err(AppError::bad_request(
            "INVALID_STICKY_ERROR_RATE",
            "sticky_escape_error_rate must be between 0.0 and 1.0",
        ));
    }
    Ok(())
}

pub fn validate_runtime_settings(s: &mut RuntimeSettings) -> Result<(), AppError> {
    // 1. Registration domains
    let mut normalized_domains = Vec::new();
    for d in &s.registration.allowed_email_domains {
        let clean = normalize_and_validate_domain(d)?;
        if !normalized_domains.contains(&clean) {
            normalized_domains.push(clean);
        }
    }
    if normalized_domains.len() > 200 {
        return Err(AppError::bad_request(
            "TOO_MANY_DOMAINS",
            "allowed_email_domains cannot exceed 200 entries",
        ));
    }
    s.registration.allowed_email_domains = normalized_domains;

    // 2. Site name & curated monitor models (dedup + cap <= 64, R2-125, R2-259)
    s.site_name = validate_text_field("site_name", &s.site_name, 1, 64, "INVALID_SITE_NAME")?;
    let mut seen_models = HashSet::new();
    let mut clean_curated = Vec::with_capacity(s.curated_monitor_models.len().min(64));
    for m in &s.curated_monitor_models {
        reject_nul_bytes("curated_monitor_models", m)?;
        let trimmed = m.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.chars().count() > 128 {
            return Err(AppError::bad_request(
                "INVALID_CURATED_MODELS",
                "Each curated monitor model name must be at most 128 characters",
            ));
        }
        if seen_models.insert(trimmed.to_ascii_lowercase()) {
            if clean_curated.len() >= 64 {
                return Err(AppError::bad_request(
                    "INVALID_CURATED_MODELS",
                    "curated_monitor_models cannot exceed 64 models",
                ));
            }
            clean_curated.push(trimmed.to_string());
        }
    }
    s.curated_monitor_models = clean_curated;

    // 3. Log level allowlist
    let lvl = s.log_level.trim().to_ascii_lowercase();
    if !matches!(lvl.as_str(), "trace" | "debug" | "info" | "warn" | "error") {
        return Err(AppError::bad_request(
            "INVALID_LOG_LEVEL",
            "log_level must be one of trace, debug, info, warn, error",
        ));
    }
    s.log_level = lvl;

    // 4. Scheduler weights & bounds
    validate_scheduler_settings(&s.scheduler)?;
    s.scheduler.sticky_session_ttl_seconds = s.scheduler.sticky_session_ttl_seconds.clamp(30, 86_400);
    s.scheduler.sticky_session_max_waiting = s.scheduler.sticky_session_max_waiting.clamp(0, 1000);
    s.scheduler.sticky_session_wait_timeout_seconds =
        s.scheduler.sticky_session_wait_timeout_seconds.clamp(0, 600);
    s.scheduler.response_id_ttl_seconds = s.scheduler.response_id_ttl_seconds.clamp(60, 604_800);

    // 5. Quota auto-pause thresholds
    let qp = &mut s.quota_auto_pause;
    if !qp.default_threshold_5h.is_finite() || !(0.0..=100.0).contains(&qp.default_threshold_5h) {
        return Err(AppError::bad_request(
            "INVALID_QUOTA_THRESHOLD",
            "default_threshold_5h must be between 0 and 100",
        ));
    }
    if !qp.default_threshold_7d.is_finite() || !(0.0..=100.0).contains(&qp.default_threshold_7d) {
        return Err(AppError::bad_request(
            "INVALID_QUOTA_THRESHOLD",
            "default_threshold_7d must be between 0 and 100",
        ));
    }
    qp.stale_snapshot_seconds = qp.stale_snapshot_seconds.clamp(60, 86_400);

    // 6. Codex client policy, cooldowns & models cache bounds (R2-125)
    let parsed_fp = CodexFingerprintMode::parse(Some(&s.codex_client.default_fingerprint_mode))
        .ok_or_else(|| {
            AppError::bad_request(
                "INVALID_FINGERPRINT_MODE",
                "default_fingerprint_mode must be off, device, session, or full",
            )
        })?;
    s.codex_client.default_fingerprint_mode = parsed_fp.as_str().to_string();
    s.codex_client.canonical_client_version = validate_text_field(
        "canonical_client_version",
        &s.codex_client.canonical_client_version,
        1,
        64,
        "INVALID_CODEX_POLICY",
    )?;
    s.codex_client.canonical_originator = validate_text_field(
        "canonical_originator",
        &s.codex_client.canonical_originator,
        1,
        64,
        "INVALID_CODEX_POLICY",
    )?;
    s.codex_client.compact_fallback_model = validate_text_field(
        "compact_fallback_model",
        &s.codex_client.compact_fallback_model,
        1,
        128,
        "INVALID_CODEX_POLICY",
    )?;
    s.codex_client.first_output_timeout_seconds =
        s.codex_client.first_output_timeout_seconds.clamp(5, 900);
    s.codex_client.high_reasoning_first_output_timeout_seconds = s
        .codex_client
        .high_reasoning_first_output_timeout_seconds
        .clamp(10, 1800);
    s.codex_client.ws_ingress_max_conns_multiplier =
        s.codex_client.ws_ingress_max_conns_multiplier.clamp(1, 16);

    s.cooldowns.reachability_cooldown_seconds =
        s.cooldowns.reachability_cooldown_seconds.clamp(1, 3600);
    s.cooldowns.proxy_auth_cooldown_seconds =
        s.cooldowns.proxy_auth_cooldown_seconds.clamp(5, 86_400);
    s.cooldowns.rate_limit_429_default_seconds =
        s.cooldowns.rate_limit_429_default_seconds.clamp(1, 86_400);
    s.cooldowns.overload_529_default_seconds =
        s.cooldowns.overload_529_default_seconds.clamp(1, 86_400);
    s.cooldowns.retry_after_max_seconds = s.cooldowns.retry_after_max_seconds.clamp(1, 86_400);
    s.cooldowns.h2_fallback_error_threshold =
        s.cooldowns.h2_fallback_error_threshold.clamp(1, 100);
    s.cooldowns.h2_fallback_window_seconds =
        s.cooldowns.h2_fallback_window_seconds.clamp(10, 3600);
    s.cooldowns.h2_fallback_ttl_seconds = s.cooldowns.h2_fallback_ttl_seconds.clamp(10, 86_400);

    s.models_cache.ttl_seconds = s.models_cache.ttl_seconds.clamp(10, 86_400);
    s.models_cache.stale_while_revalidate_seconds =
        s.models_cache.stale_while_revalidate_seconds.clamp(0, 604_800);
    s.models_cache.min_codex_models = s.models_cache.min_codex_models.clamp(1, 100);
    s.models_cache.min_visible_codex_models = s.models_cache.min_visible_codex_models.clamp(1, 100);
    s.sanitize_clamped();
    Ok(())
}

pub async fn get_admin_settings(
    State(state): State<AppState>,
    user: AuthUser,
) -> ApiResult<Json<RuntimeSettings>> {
    user.require_admin()?;
    Ok(Json((*state.settings.load_full()).clone()))
}

pub async fn update_admin_settings(
    State(state): State<AppState>,
    user: AuthUser,
    OptionalPeerAddr(peer): OptionalPeerAddr,
    headers: HeaderMap,
    AppJson(patch): AppJson<serde_json::Value>,
) -> ApiResult<Json<RuntimeSettings>> {
    user.require_admin()?;
    if !patch.is_object() {
        return Err(AppError::bad_request(
            "INVALID_SETTINGS_PAYLOAD",
            "Settings update payload must be a JSON object",
        )
        .into());
    }

    let mut tx = state
        .db
        .begin()
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    // Advisory lock serializes cold-start settings row creation and concurrent patches (R2-125)
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(RUNTIME_SETTINGS_ADVISORY_LOCK_KEY)
        .execute(&mut *tx)
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    let existing_row: Option<(serde_json::Value,)> = sqlx::query_as(
        "SELECT value FROM settings WHERE key = 'runtime_settings' FOR UPDATE",
    )
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;

    let current: RuntimeSettings = match existing_row {
        Some((val,)) => serde_json::from_value(val).map_err(|e| {
            AppError::Internal(anyhow::anyhow!(
                "Corrupted runtime_settings in database (refusing silent reset): {e}"
            ))
        })?,
        None => RuntimeSettings::default(),
    };
    let prev_fp_mode = current.codex_client.default_fingerprint_mode.clone();
    let prev_models_cache = current.models_cache.clone();
    let prev_public_status = current.public_status_enabled;
    let prev_curated = current.curated_monitor_models.clone();

    let mut merged_val = serde_json::to_value(&current)
        .map_err(|e| AppError::Internal(anyhow::anyhow!("Serialize current settings: {e}")))?;
    merge_json_patch(&mut merged_val, patch);

    let mut next: RuntimeSettings = serde_json::from_value(merged_val).map_err(|e| {
        debug!(error = %e, "Failed to deserialize runtime settings payload");
        AppError::bad_request("INVALID_SETTINGS_PAYLOAD", "Invalid runtime settings payload")
    })?;
    validate_runtime_settings(&mut next)?;

    let serialized = serde_json::to_value(&next)
        .map_err(|e| AppError::Internal(anyhow::anyhow!("Serialize settings: {e}")))?;
    sqlx::query(
        r#"
        INSERT INTO settings (key, value, updated_by, updated_at)
        VALUES ('runtime_settings', $1, $2, now())
        ON CONFLICT (key) DO UPDATE SET
            value = EXCLUDED.value,
            updated_by = EXCLUDED.updated_by,
            updated_at = now()
        "#,
    )
    .bind(&serialized)
    .bind(user.user_id)
    .execute(&mut *tx)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;

    tx.commit()
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    (state.log_reloader)(&next.log_level);
    state.settings.store(Arc::new(next.clone()));
    if next.public_status_enabled != prev_public_status
        || next.curated_monitor_models != prev_curated
    {
        state.channel_monitor_l1.invalidate_all();
    }
    if next.codex_client.default_fingerprint_mode != prev_fp_mode {
        // Evict idle WS connections so new global fingerprint policy takes effect immediately (R2-060)
        state.ws_pool.evict_all();
    }
    let models_cache_changed = next.models_cache.ttl_seconds != prev_models_cache.ttl_seconds
        || next.models_cache.stale_while_revalidate_seconds
            != prev_models_cache.stale_while_revalidate_seconds
        || next.models_cache.min_codex_models != prev_models_cache.min_codex_models
        || next.models_cache.min_visible_codex_models
            != prev_models_cache.min_visible_codex_models;
    if models_cache_changed {
        invalidate_models_everywhere(&state).await;
    }
    state
        .publish_invalidation_cluster(&InvalidationEvent::Settings)
        .await;

    let ip = extract_real_ip_with_peer(&headers, state.cfg.trust_proxy_headers, peer);
    audit_or_warn(
        &state,
        &user,
        "settings.update",
        "settings",
        Some("runtime_settings"),
        json!({
            "registration_enabled": next.registration.enabled,
            "registration_domains": next.registration.allowed_email_domains,
            "public_status_enabled": next.public_status_enabled,
            "enforce_allowed_clients": next.codex_client.enforce_allowed_clients,
            "enforce_codex_cli_only": next.codex_client.enforce_codex_cli_only,
            "default_fingerprint_mode": next.codex_client.default_fingerprint_mode,
            "log_level": next.log_level,
            "weighted_enabled": next.scheduler.weighted_enabled,
        }),
        &ip,
    )
    .await;

    Ok(Json(next))
}

/// Dedicated Admin-only endpoint to edit DB-persisted registration email domain allowlist.
pub async fn update_registration_policy(
    State(state): State<AppState>,
    user: AuthUser,
    OptionalPeerAddr(peer): OptionalPeerAddr,
    headers: HeaderMap,
    AppJson(mut policy): AppJson<RegistrationPolicy>,
) -> ApiResult<Json<RegistrationPolicy>> {
    user.require_admin()?;
    let mut clean_domains = Vec::new();
    for d in &policy.allowed_email_domains {
        let norm = normalize_and_validate_domain(d)?;
        if !clean_domains.contains(&norm) {
            clean_domains.push(norm);
        }
    }
    if clean_domains.len() > 200 {
        return Err(AppError::bad_request(
            "TOO_MANY_DOMAINS",
            "allowed_email_domains cannot exceed 200 entries",
        )
        .into());
    }
    policy.allowed_email_domains = clean_domains;

    let mut tx = state
        .db
        .begin()
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(RUNTIME_SETTINGS_ADVISORY_LOCK_KEY)
        .execute(&mut *tx)
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    let existing_row: Option<(serde_json::Value,)> = sqlx::query_as(
        "SELECT value FROM settings WHERE key = 'runtime_settings' FOR UPDATE",
    )
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;

    let mut next: RuntimeSettings = match existing_row {
        Some((val,)) => serde_json::from_value(val).map_err(|e| {
            AppError::Internal(anyhow::anyhow!(
                "Corrupted runtime_settings in database (refusing silent reset): {e}"
            ))
        })?,
        None => RuntimeSettings::default(),
    };
    let old_domains = next.registration.allowed_email_domains.clone();
    next.registration = policy.clone();

    let serialized = serde_json::to_value(&next)
        .map_err(|e| AppError::Internal(anyhow::anyhow!("Serialize settings: {e}")))?;
    sqlx::query(
        r#"
        INSERT INTO settings (key, value, updated_by, updated_at)
        VALUES ('runtime_settings', $1, $2, now())
        ON CONFLICT (key) DO UPDATE SET
            value = EXCLUDED.value,
            updated_by = EXCLUDED.updated_by,
            updated_at = now()
        "#,
    )
    .bind(&serialized)
    .bind(user.user_id)
    .execute(&mut *tx)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;
    tx.commit()
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    state.settings.store(Arc::new(next));
    state
        .publish_invalidation_cluster(&InvalidationEvent::Settings)
        .await;

    let ip = extract_real_ip_with_peer(&headers, state.cfg.trust_proxy_headers, peer);
    audit_or_warn(
        &state,
        &user,
        "settings.update_registration_policy",
        "settings",
        Some("registration_policy"),
        json!({
            "old_domains": old_domains,
            "new_domains": policy.allowed_email_domains,
            "enabled": policy.enabled,
        }),
        &ip,
    )
    .await;

    Ok(Json(policy))
}

// =============================================================================
// Admin Usage, Error Logs & Audit Logs
// =============================================================================

fn normalize_filter_like(field: &str, raw: Option<&str>) -> Result<Option<String>, AppError> {
    if let Some(s) = raw {
        reject_nul_bytes(field, s)?;
    }
    Ok(normalize_opt_like(raw))
}

fn normalize_filter_exact(field: &str, raw: Option<&str>) -> Result<Option<String>, AppError> {
    if let Some(s) = raw {
        reject_nul_bytes(field, s)?;
    }
    Ok(normalize_opt_exact(raw))
}

pub async fn list_admin_usage(
    State(state): State<AppState>,
    user: AuthUser,
    AppQuery(q): AppQuery<PageQuery>,
) -> ApiResult<Json<serde_json::Value>> {
    user.require_admin()?;
    let (page, limit, offset) = safe_pagination(q.page, q.page_size, 100);

    let user_like = normalize_filter_like("user_q", q.user_q.as_deref())?;
    let key_like = normalize_filter_like("api_key_name", q.api_key_name.as_deref())?;
    let model_exact = normalize_filter_exact("model", q.model.as_deref())?;
    let account_like = normalize_filter_like("account_q", q.account_q.as_deref())?;
    let endpoint_exact = normalize_filter_exact("endpoint", q.endpoint.as_deref())?;
    // Default 30d enables PG partition pruning; unknown values return 400 (R2-138, R2-260)
    let since_days = parse_range_days_strict(q.range.as_deref(), Some(30))?;
    let now_ts = Utc::now();
    let since_ts = since_days.map(|d| now_ts - Duration::days(i64::from(d)));
    let upper_ts = now_ts + Duration::seconds(60);

    let needs_join_in_count =
        user_like.is_some() || key_like.is_some() || account_like.is_some();

    let count_fut = async {
        if !needs_join_in_count {
            // Fast path: prune unnecessary LEFT JOINs when no joined text filters are active (R2-053)
            if let Some(ts) = since_ts {
                sqlx::query_scalar::<_, i64>(
                    r#"
                    SELECT COUNT(*)::bigint
                    FROM usage_logs l
                    WHERE l.created_at >= $7
                      AND l.created_at <= $9
                      AND ($1::bigint IS NULL OR l.user_id = $1)
                      AND ($2::bigint IS NULL OR l.api_key_id = $2)
                      AND ($3::text IS NULL OR l.model = $3)
                      AND ($4::bigint IS NULL OR l.account_id = $4)
                      AND ($5::bigint IS NULL OR l.group_id = $5)
                      AND ($6::text IS NULL OR l.inbound_endpoint = $6)
                      AND ($8::bool IS NULL OR l.stream = $8)
                    "#,
                )
                .bind(q.user_id)
                .bind(q.api_key_id)
                .bind(&model_exact)
                .bind(q.account_id)
                .bind(q.group_id)
                .bind(&endpoint_exact)
                .bind(ts)
                .bind(q.stream)
                .bind(upper_ts)
                .fetch_one(&state.db)
                .await
            } else {
                sqlx::query_scalar::<_, i64>(
                    r#"
                    SELECT COUNT(*)::bigint
                    FROM usage_logs l
                    WHERE ($1::bigint IS NULL OR l.user_id = $1)
                      AND ($2::bigint IS NULL OR l.api_key_id = $2)
                      AND ($3::text IS NULL OR l.model = $3)
                      AND ($4::bigint IS NULL OR l.account_id = $4)
                      AND ($5::bigint IS NULL OR l.group_id = $5)
                      AND ($6::text IS NULL OR l.inbound_endpoint = $6)
                      AND ($7::bool IS NULL OR l.stream = $7)
                    "#,
                )
                .bind(q.user_id)
                .bind(q.api_key_id)
                .bind(&model_exact)
                .bind(q.account_id)
                .bind(q.group_id)
                .bind(&endpoint_exact)
                .bind(q.stream)
                .fetch_one(&state.db)
                .await
            }
        } else if let Some(ts) = since_ts {
            sqlx::query_scalar::<_, i64>(
                r#"
                SELECT COUNT(*)::bigint
                FROM usage_logs l
                LEFT JOIN users u ON u.id = l.user_id
                LEFT JOIN api_keys k ON k.id = l.api_key_id
                LEFT JOIN accounts a ON a.id = l.account_id
                WHERE l.created_at >= $11
                  AND l.created_at <= $12
                  AND ($1::bigint IS NULL OR l.user_id = $1)
                  AND ($2::text IS NULL OR u.email ILIKE $2 ESCAPE '\' OR u.username ILIKE $2 ESCAPE '\')
                  AND ($3::bigint IS NULL OR l.api_key_id = $3)
                  AND ($4::text IS NULL OR k.name ILIKE $4 ESCAPE '\')
                  AND ($5::text IS NULL OR l.model = $5)
                  AND ($6::bigint IS NULL OR l.account_id = $6)
                  AND ($7::text IS NULL OR a.name ILIKE $7 ESCAPE '\')
                  AND ($8::bigint IS NULL OR l.group_id = $8)
                  AND ($9::text IS NULL OR l.inbound_endpoint = $9)
                  AND ($10::bool IS NULL OR l.stream = $10)
                "#,
            )
            .bind(q.user_id)
            .bind(&user_like)
            .bind(q.api_key_id)
            .bind(&key_like)
            .bind(&model_exact)
            .bind(q.account_id)
            .bind(&account_like)
            .bind(q.group_id)
            .bind(&endpoint_exact)
            .bind(q.stream)
            .bind(ts)
            .bind(upper_ts)
            .fetch_one(&state.db)
            .await
        } else {
            sqlx::query_scalar::<_, i64>(
                r#"
                SELECT COUNT(*)::bigint
                FROM usage_logs l
                LEFT JOIN users u ON u.id = l.user_id
                LEFT JOIN api_keys k ON k.id = l.api_key_id
                LEFT JOIN accounts a ON a.id = l.account_id
                WHERE ($1::bigint IS NULL OR l.user_id = $1)
                  AND ($2::text IS NULL OR u.email ILIKE $2 ESCAPE '\' OR u.username ILIKE $2 ESCAPE '\')
                  AND ($3::bigint IS NULL OR l.api_key_id = $3)
                  AND ($4::text IS NULL OR k.name ILIKE $4 ESCAPE '\')
                  AND ($5::text IS NULL OR l.model = $5)
                  AND ($6::bigint IS NULL OR l.account_id = $6)
                  AND ($7::text IS NULL OR a.name ILIKE $7 ESCAPE '\')
                  AND ($8::bigint IS NULL OR l.group_id = $8)
                  AND ($9::text IS NULL OR l.inbound_endpoint = $9)
                  AND ($10::bool IS NULL OR l.stream = $10)
                "#,
            )
            .bind(q.user_id)
            .bind(&user_like)
            .bind(q.api_key_id)
            .bind(&key_like)
            .bind(&model_exact)
            .bind(q.account_id)
            .bind(&account_like)
            .bind(q.group_id)
            .bind(&endpoint_exact)
            .bind(q.stream)
            .fetch_one(&state.db)
            .await
        }
    };

    let rows_fut = async {
        if let Some(ts) = since_ts {
            sqlx::query(
                r#"
                SELECT l.id, l.request_id, l.user_id, u.email AS user_email, u.username, l.team_id,
                       l.api_key_id, k.name AS api_key_name,
                       l.account_id, a.name AS account_name,
                       l.group_id, g.name AS group_name,
                       l.model, l.inbound_endpoint, l.stream,
                       l.input_tokens, l.output_tokens, l.cache_read_tokens, l.total_tokens,
                       l.actual_cost, l.duration_ms, l.first_token_ms, l.created_at
                FROM usage_logs l
                LEFT JOIN users u ON u.id = l.user_id
                LEFT JOIN api_keys k ON k.id = l.api_key_id
                LEFT JOIN accounts a ON a.id = l.account_id
                LEFT JOIN groups g ON g.id = l.group_id
                WHERE l.created_at >= $11
                  AND l.created_at <= $14
                  AND ($1::bigint IS NULL OR l.user_id = $1)
                  AND ($2::text IS NULL OR u.email ILIKE $2 ESCAPE '\' OR u.username ILIKE $2 ESCAPE '\')
                  AND ($3::bigint IS NULL OR l.api_key_id = $3)
                  AND ($4::text IS NULL OR k.name ILIKE $4 ESCAPE '\')
                  AND ($5::text IS NULL OR l.model = $5)
                  AND ($6::bigint IS NULL OR l.account_id = $6)
                  AND ($7::text IS NULL OR a.name ILIKE $7 ESCAPE '\')
                  AND ($8::bigint IS NULL OR l.group_id = $8)
                  AND ($9::text IS NULL OR l.inbound_endpoint = $9)
                  AND ($10::bool IS NULL OR l.stream = $10)
                ORDER BY l.created_at DESC, l.id DESC
                LIMIT $12 OFFSET $13
                "#,
            )
            .bind(q.user_id)
            .bind(&user_like)
            .bind(q.api_key_id)
            .bind(&key_like)
            .bind(&model_exact)
            .bind(q.account_id)
            .bind(&account_like)
            .bind(q.group_id)
            .bind(&endpoint_exact)
            .bind(q.stream)
            .bind(ts)
            .bind(limit)
            .bind(offset)
            .bind(upper_ts)
            .fetch_all(&state.db)
            .await
        } else {
            sqlx::query(
                r#"
                SELECT l.id, l.request_id, l.user_id, u.email AS user_email, u.username, l.team_id,
                       l.api_key_id, k.name AS api_key_name,
                       l.account_id, a.name AS account_name,
                       l.group_id, g.name AS group_name,
                       l.model, l.inbound_endpoint, l.stream,
                       l.input_tokens, l.output_tokens, l.cache_read_tokens, l.total_tokens,
                       l.actual_cost, l.duration_ms, l.first_token_ms, l.created_at
                FROM usage_logs l
                LEFT JOIN users u ON u.id = l.user_id
                LEFT JOIN api_keys k ON k.id = l.api_key_id
                LEFT JOIN accounts a ON a.id = l.account_id
                LEFT JOIN groups g ON g.id = l.group_id
                WHERE ($1::bigint IS NULL OR l.user_id = $1)
                  AND ($2::text IS NULL OR u.email ILIKE $2 ESCAPE '\' OR u.username ILIKE $2 ESCAPE '\')
                  AND ($3::bigint IS NULL OR l.api_key_id = $3)
                  AND ($4::text IS NULL OR k.name ILIKE $4 ESCAPE '\')
                  AND ($5::text IS NULL OR l.model = $5)
                  AND ($6::bigint IS NULL OR l.account_id = $6)
                  AND ($7::text IS NULL OR a.name ILIKE $7 ESCAPE '\')
                  AND ($8::bigint IS NULL OR l.group_id = $8)
                  AND ($9::text IS NULL OR l.inbound_endpoint = $9)
                  AND ($10::bool IS NULL OR l.stream = $10)
                ORDER BY l.created_at DESC, l.id DESC
                LIMIT $11 OFFSET $12
                "#,
            )
            .bind(q.user_id)
            .bind(&user_like)
            .bind(q.api_key_id)
            .bind(&key_like)
            .bind(&model_exact)
            .bind(q.account_id)
            .bind(&account_like)
            .bind(q.group_id)
            .bind(&endpoint_exact)
            .bind(q.stream)
            .bind(limit)
            .bind(offset)
            .fetch_all(&state.db)
            .await
        }
    };

    let filter_opts_fut = async {
        if page != 1 {
            return Ok::<Option<serde_json::Value>, sqlx::Error>(None);
        }
        let cache_key = format!("admin:usage:{since_days:?}");
        if let Some(cached) = state.filter_options_l1.get(&cache_key) {
            return Ok(Some(cached));
        }
        if state.filter_options_sf.len() > 256 {
            state
                .filter_options_sf
                .retain(|_, v| Arc::strong_count(v) > 1);
        }
        let sf_lock = state
            .filter_options_sf
            .entry(cache_key.clone())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone();
        let _sf_guard = sf_lock.lock().await;
        if let Some(cached) = state.filter_options_l1.get(&cache_key) {
            return Ok(Some(cached));
        }
        let models_res = if let Some(ts) = since_ts {
            sqlx::query_scalar::<_, String>(
                "SELECT DISTINCT model FROM usage_logs WHERE created_at >= $1 AND created_at <= $2 ORDER BY model ASC LIMIT 100",
            )
            .bind(ts)
            .bind(upper_ts)
            .fetch_all(&state.db)
            .await
        } else {
            sqlx::query_scalar::<_, String>(
                "SELECT DISTINCT model FROM usage_logs ORDER BY model ASC LIMIT 100",
            )
            .fetch_all(&state.db)
            .await
        };
        match models_res {
            Ok(models) => {
                let opts = json!({ "models": models, "endpoints": KNOWN_INBOUND_ENDPOINTS });
                state.filter_options_l1.insert(cache_key, opts.clone());
                Ok(Some(opts))
            }
            Err(_) => Ok(Some(json!({
                "models": Vec::<String>::new(),
                "endpoints": KNOWN_INBOUND_ENDPOINTS,
            }))),
        }
    };

    let (total, rows, filter_options) = tokio::try_join!(count_fut, rows_fut, filter_opts_fut)
        .map_err(|e| AppError::Database(e.to_string()))?;

    let items: Vec<serde_json::Value> = rows
        .into_iter()
        .map(|r| {
            json!({
                "id": r.get::<uuid::Uuid, _>("id"),
                "request_id": r.get::<String, _>("request_id"),
                "user_id": r.get::<i64, _>("user_id"),
                "user_email": r.get::<Option<String>, _>("user_email"),
                "username": r.get::<Option<String>, _>("username"),
                "team_id": r.get::<Option<i64>, _>("team_id"),
                "api_key_id": r.get::<i64, _>("api_key_id"),
                "api_key_name": r.get::<Option<String>, _>("api_key_name"),
                "account_id": r.get::<i64, _>("account_id"),
                "account_name": r.get::<Option<String>, _>("account_name"),
                "group_id": r.get::<i64, _>("group_id"),
                "group_name": r.get::<Option<String>, _>("group_name"),
                "model": r.get::<String, _>("model"),
                "endpoint": r.get::<String, _>("inbound_endpoint"),
                "stream": r.get::<bool, _>("stream"),
                "input_tokens": r.get::<i64, _>("input_tokens"),
                "output_tokens": r.get::<i64, _>("output_tokens"),
                "cache_read_tokens": r.get::<i64, _>("cache_read_tokens"),
                "total_tokens": r.get::<i64, _>("total_tokens"),
                "actual_cost": r.get::<Decimal, _>("actual_cost"),
                "duration_ms": r.get::<i32, _>("duration_ms"),
                "first_token_ms": r.get::<Option<i32>, _>("first_token_ms"),
                "created_at": r.get::<DateTime<Utc>, _>("created_at"),
            })
        })
        .collect();

    let mut resp = json!({
        "items": items,
        "total": total,
        "page": page,
        "page_size": limit,
    });
    if let Some(opts) = filter_options {
        resp["filter_options"] = opts;
    }
    Ok(Json(resp))
}

fn default_admin_errors_page() -> i64 {
    1
}
fn default_admin_errors_page_size() -> i64 {
    20
}

#[derive(Debug, Deserialize)]
pub struct AdminErrorsQuery {
    #[serde(default = "default_admin_errors_page")]
    pub page: i64,
    #[serde(default = "default_admin_errors_page_size")]
    pub page_size: i64,
    pub range: Option<String>,
    pub model: Option<String>,
    pub endpoint: Option<String>,
    pub api_key_id: Option<i64>,
    pub api_key_name: Option<String>,
    pub user_id: Option<i64>,
    pub user_q: Option<String>,
    pub account_id: Option<i64>,
    pub account_q: Option<String>,
    pub has_account: Option<bool>,
    pub status_code: Option<i32>,
    pub count_in_sla: Option<bool>,
    pub error_category: Option<String>,
    pub request_id: Option<String>,
    pub q: Option<String>,
}

pub async fn list_admin_errors(
    State(state): State<AppState>,
    user: AuthUser,
    AppQuery(q): AppQuery<AdminErrorsQuery>,
) -> ApiResult<Json<serde_json::Value>> {
    user.require_admin()?;
    let (page, limit, offset) = safe_pagination(q.page, q.page_size, 100);
    let user_like = normalize_filter_like("user_q", q.user_q.as_deref())?;
    let key_like = normalize_filter_like("api_key_name", q.api_key_name.as_deref())?;
    let account_like = normalize_filter_like("account_q", q.account_q.as_deref())?;
    let model_exact = normalize_filter_exact("model", q.model.as_deref())?;
    let endpoint_exact = normalize_filter_exact("endpoint", q.endpoint.as_deref())?;
    let error_category_exact =
        normalize_filter_exact("error_category", q.error_category.as_deref())?;
    let request_id_like = normalize_filter_like("request_id", q.request_id.as_deref())?;
    let search_like = normalize_filter_like("q", q.q.as_deref())?;
    let since_days = parse_range_days_strict(q.range.as_deref(), Some(30))?;
    let now_ts = Utc::now();
    let since_ts = since_days.map(|d| now_ts - Duration::days(i64::from(d)));
    let upper_ts = now_ts + Duration::seconds(60);

    let needs_join_in_count = user_like.is_some()
        || key_like.is_some()
        || account_like.is_some()
        || search_like.is_some();

    let count_fut = async {
        if !needs_join_in_count {
            if let Some(ts) = since_ts {
                sqlx::query_scalar::<_, i64>(
                    r#"
                    SELECT COUNT(*)::bigint FROM ops_error_logs e
                    WHERE e.created_at >= $6
                      AND e.created_at <= $8
                      AND ($1::bigint IS NULL OR e.user_id = $1)
                      AND ($2::bigint IS NULL OR e.api_key_id = $2)
                      AND ($3::bigint IS NULL OR e.account_id = $3)
                      AND ($4::text IS NULL OR e.model = $4)
                      AND ($5::text IS NULL OR e.endpoint = $5)
                      AND ($7::int IS NULL OR e.status_code = $7)
                      AND ($9::bool IS NULL OR ($9 AND e.account_id IS NOT NULL) OR (NOT $9 AND e.account_id IS NULL))
                      AND ($10::bool IS NULL OR e.count_in_sla = $10)
                      AND ($11::text IS NULL OR e.error_category = $11)
                      AND ($12::text IS NULL OR e.request_id ILIKE $12 ESCAPE '\')
                    "#,
                )
                .bind(q.user_id)
                .bind(q.api_key_id)
                .bind(q.account_id)
                .bind(&model_exact)
                .bind(&endpoint_exact)
                .bind(ts)
                .bind(q.status_code)
                .bind(upper_ts)
                .bind(q.has_account)
                .bind(q.count_in_sla)
                .bind(&error_category_exact)
                .bind(&request_id_like)
                .fetch_one(&state.db)
                .await
            } else {
                sqlx::query_scalar::<_, i64>(
                    r#"
                    SELECT COUNT(*)::bigint FROM ops_error_logs e
                    WHERE ($1::bigint IS NULL OR e.user_id = $1)
                      AND ($2::bigint IS NULL OR e.api_key_id = $2)
                      AND ($3::bigint IS NULL OR e.account_id = $3)
                      AND ($4::text IS NULL OR e.model = $4)
                      AND ($5::text IS NULL OR e.endpoint = $5)
                      AND ($6::int IS NULL OR e.status_code = $6)
                      AND ($7::bool IS NULL OR ($7 AND e.account_id IS NOT NULL) OR (NOT $7 AND e.account_id IS NULL))
                      AND ($8::bool IS NULL OR e.count_in_sla = $8)
                      AND ($9::text IS NULL OR e.error_category = $9)
                      AND ($10::text IS NULL OR e.request_id ILIKE $10 ESCAPE '\')
                    "#,
                )
                .bind(q.user_id)
                .bind(q.api_key_id)
                .bind(q.account_id)
                .bind(&model_exact)
                .bind(&endpoint_exact)
                .bind(q.status_code)
                .bind(q.has_account)
                .bind(q.count_in_sla)
                .bind(&error_category_exact)
                .bind(&request_id_like)
                .fetch_one(&state.db)
                .await
            }
        } else if let Some(ts) = since_ts {
            sqlx::query_scalar::<_, i64>(
                r#"
                SELECT COUNT(*)::bigint FROM ops_error_logs e
                LEFT JOIN users u ON u.id = e.user_id
                LEFT JOIN api_keys k ON k.id = e.api_key_id
                LEFT JOIN accounts a ON a.id = e.account_id
                LEFT JOIN proxies p ON p.id = e.proxy_id
                WHERE e.created_at >= $9
                  AND e.created_at <= $11
                  AND ($1::bigint IS NULL OR e.user_id = $1)
                  AND ($2::text IS NULL OR u.email ILIKE $2 ESCAPE '\' OR u.username ILIKE $2 ESCAPE '\')
                  AND ($3::bigint IS NULL OR e.api_key_id = $3)
                  AND ($4::text IS NULL OR k.name ILIKE $4 ESCAPE '\')
                  AND ($5::bigint IS NULL OR e.account_id = $5)
                  AND ($6::text IS NULL OR a.name ILIKE $6 ESCAPE '\')
                  AND ($7::text IS NULL OR e.model = $7)
                  AND ($8::text IS NULL OR e.endpoint = $8)
                  AND ($10::int IS NULL OR e.status_code = $10)
                  AND ($12::bool IS NULL OR ($12 AND e.account_id IS NOT NULL) OR (NOT $12 AND e.account_id IS NULL))
                  AND ($13::bool IS NULL OR e.count_in_sla = $13)
                  AND ($14::text IS NULL OR e.error_category = $14)
                  AND ($15::text IS NULL OR e.request_id ILIKE $15 ESCAPE '\')
                  AND (
                    $16::text IS NULL
                    OR e.request_id ILIKE $16 ESCAPE '\'
                    OR e.internal_message ILIKE $16 ESCAPE '\'
                    OR e.user_safe_message ILIKE $16 ESCAPE '\'
                    OR COALESCE(e.cf_ray, '') ILIKE $16 ESCAPE '\'
                    OR COALESCE(e.client_ip, '') ILIKE $16 ESCAPE '\'
                    OR COALESCE(e.user_agent, '') ILIKE $16 ESCAPE '\'
                    OR COALESCE(u.email, '') ILIKE $16 ESCAPE '\'
                    OR COALESCE(u.username, '') ILIKE $16 ESCAPE '\'
                    OR COALESCE(k.name, '') ILIKE $16 ESCAPE '\'
                    OR COALESCE(a.name, '') ILIKE $16 ESCAPE '\'
                    OR COALESCE(p.name, '') ILIKE $16 ESCAPE '\'
                  )
                "#,
            )
            .bind(q.user_id)
            .bind(&user_like)
            .bind(q.api_key_id)
            .bind(&key_like)
            .bind(q.account_id)
            .bind(&account_like)
            .bind(&model_exact)
            .bind(&endpoint_exact)
            .bind(ts)
            .bind(q.status_code)
            .bind(upper_ts)
            .bind(q.has_account)
            .bind(q.count_in_sla)
            .bind(&error_category_exact)
            .bind(&request_id_like)
            .bind(&search_like)
            .fetch_one(&state.db)
            .await
        } else {
            sqlx::query_scalar::<_, i64>(
                r#"
                SELECT COUNT(*)::bigint FROM ops_error_logs e
                LEFT JOIN users u ON u.id = e.user_id
                LEFT JOIN api_keys k ON k.id = e.api_key_id
                LEFT JOIN accounts a ON a.id = e.account_id
                LEFT JOIN proxies p ON p.id = e.proxy_id
                WHERE ($1::bigint IS NULL OR e.user_id = $1)
                  AND ($2::text IS NULL OR u.email ILIKE $2 ESCAPE '\' OR u.username ILIKE $2 ESCAPE '\')
                  AND ($3::bigint IS NULL OR e.api_key_id = $3)
                  AND ($4::text IS NULL OR k.name ILIKE $4 ESCAPE '\')
                  AND ($5::bigint IS NULL OR e.account_id = $5)
                  AND ($6::text IS NULL OR a.name ILIKE $6 ESCAPE '\')
                  AND ($7::text IS NULL OR e.model = $7)
                  AND ($8::text IS NULL OR e.endpoint = $8)
                  AND ($9::int IS NULL OR e.status_code = $9)
                  AND ($10::bool IS NULL OR ($10 AND e.account_id IS NOT NULL) OR (NOT $10 AND e.account_id IS NULL))
                  AND ($11::bool IS NULL OR e.count_in_sla = $11)
                  AND ($12::text IS NULL OR e.error_category = $12)
                  AND ($13::text IS NULL OR e.request_id ILIKE $13 ESCAPE '\')
                  AND (
                    $14::text IS NULL
                    OR e.request_id ILIKE $14 ESCAPE '\'
                    OR e.internal_message ILIKE $14 ESCAPE '\'
                    OR e.user_safe_message ILIKE $14 ESCAPE '\'
                    OR COALESCE(e.cf_ray, '') ILIKE $14 ESCAPE '\'
                    OR COALESCE(e.client_ip, '') ILIKE $14 ESCAPE '\'
                    OR COALESCE(e.user_agent, '') ILIKE $14 ESCAPE '\'
                    OR COALESCE(u.email, '') ILIKE $14 ESCAPE '\'
                    OR COALESCE(u.username, '') ILIKE $14 ESCAPE '\'
                    OR COALESCE(k.name, '') ILIKE $14 ESCAPE '\'
                    OR COALESCE(a.name, '') ILIKE $14 ESCAPE '\'
                    OR COALESCE(p.name, '') ILIKE $14 ESCAPE '\'
                  )
                "#,
            )
            .bind(q.user_id)
            .bind(&user_like)
            .bind(q.api_key_id)
            .bind(&key_like)
            .bind(q.account_id)
            .bind(&account_like)
            .bind(&model_exact)
            .bind(&endpoint_exact)
            .bind(q.status_code)
            .bind(q.has_account)
            .bind(q.count_in_sla)
            .bind(&error_category_exact)
            .bind(&request_id_like)
            .bind(&search_like)
            .fetch_one(&state.db)
            .await
        }
    };

    let rows_fut = async {
        if let Some(ts) = since_ts {
            sqlx::query(
                r#"
                SELECT e.id, e.request_id, e.user_id, u.username AS username, u.email AS user_email,
                       e.team_id, t.name AS team_name,
                       e.api_key_id, k.name AS api_key_name,
                       e.group_id, g.name AS group_name,
                       e.account_id, a.name AS account_name,
                       e.proxy_id, p.name AS proxy_name,
                       e.model, e.endpoint, e.status_code, e.upstream_status_code,
                       e.error_phase, e.error_category, e.user_safe_category,
                       e.user_safe_message, e.internal_message,
                       e.duration_ms, e.client_ip, e.user_agent, e.cf_ray, e.created_at, e.count_in_sla
                FROM ops_error_logs e
                LEFT JOIN users u ON u.id = e.user_id
                LEFT JOIN teams t ON t.id = e.team_id
                LEFT JOIN api_keys k ON k.id = e.api_key_id
                LEFT JOIN groups g ON g.id = e.group_id
                LEFT JOIN accounts a ON a.id = e.account_id
                LEFT JOIN proxies p ON p.id = e.proxy_id
                WHERE e.created_at >= $9
                  AND e.created_at <= $13
                  AND ($1::bigint IS NULL OR e.user_id = $1)
                  AND ($2::text IS NULL OR u.email ILIKE $2 ESCAPE '\' OR u.username ILIKE $2 ESCAPE '\')
                  AND ($3::bigint IS NULL OR e.api_key_id = $3)
                  AND ($4::text IS NULL OR k.name ILIKE $4 ESCAPE '\')
                  AND ($5::bigint IS NULL OR e.account_id = $5)
                  AND ($6::text IS NULL OR a.name ILIKE $6 ESCAPE '\')
                  AND ($7::text IS NULL OR e.model = $7)
                  AND ($8::text IS NULL OR e.endpoint = $8)
                  AND ($10::int IS NULL OR e.status_code = $10)
                  AND ($14::bool IS NULL OR ($14 AND e.account_id IS NOT NULL) OR (NOT $14 AND e.account_id IS NULL))
                  AND ($15::bool IS NULL OR e.count_in_sla = $15)
                  AND ($16::text IS NULL OR e.error_category = $16)
                  AND ($17::text IS NULL OR e.request_id ILIKE $17 ESCAPE '\')
                  AND (
                    $18::text IS NULL
                    OR e.request_id ILIKE $18 ESCAPE '\'
                    OR e.internal_message ILIKE $18 ESCAPE '\'
                    OR e.user_safe_message ILIKE $18 ESCAPE '\'
                    OR COALESCE(e.cf_ray, '') ILIKE $18 ESCAPE '\'
                    OR COALESCE(e.client_ip, '') ILIKE $18 ESCAPE '\'
                    OR COALESCE(e.user_agent, '') ILIKE $18 ESCAPE '\'
                    OR COALESCE(u.email, '') ILIKE $18 ESCAPE '\'
                    OR COALESCE(u.username, '') ILIKE $18 ESCAPE '\'
                    OR COALESCE(k.name, '') ILIKE $18 ESCAPE '\'
                    OR COALESCE(a.name, '') ILIKE $18 ESCAPE '\'
                    OR COALESCE(p.name, '') ILIKE $18 ESCAPE '\'
                  )
                ORDER BY e.created_at DESC, e.id DESC
                LIMIT $11 OFFSET $12
                "#,
            )
            .bind(q.user_id)
            .bind(&user_like)
            .bind(q.api_key_id)
            .bind(&key_like)
            .bind(q.account_id)
            .bind(&account_like)
            .bind(&model_exact)
            .bind(&endpoint_exact)
            .bind(ts)
            .bind(q.status_code)
            .bind(limit)
            .bind(offset)
            .bind(upper_ts)
            .bind(q.has_account)
            .bind(q.count_in_sla)
            .bind(&error_category_exact)
            .bind(&request_id_like)
            .bind(&search_like)
            .fetch_all(&state.db)
            .await
        } else {
            sqlx::query(
                r#"
                SELECT e.id, e.request_id, e.user_id, u.username AS username, u.email AS user_email,
                       e.team_id, t.name AS team_name,
                       e.api_key_id, k.name AS api_key_name,
                       e.group_id, g.name AS group_name,
                       e.account_id, a.name AS account_name,
                       e.proxy_id, p.name AS proxy_name,
                       e.model, e.endpoint, e.status_code, e.upstream_status_code,
                       e.error_phase, e.error_category, e.user_safe_category,
                       e.user_safe_message, e.internal_message,
                       e.duration_ms, e.client_ip, e.user_agent, e.cf_ray, e.created_at, e.count_in_sla
                FROM ops_error_logs e
                LEFT JOIN users u ON u.id = e.user_id
                LEFT JOIN teams t ON t.id = e.team_id
                LEFT JOIN api_keys k ON k.id = e.api_key_id
                LEFT JOIN groups g ON g.id = e.group_id
                LEFT JOIN accounts a ON a.id = e.account_id
                LEFT JOIN proxies p ON p.id = e.proxy_id
                WHERE ($1::bigint IS NULL OR e.user_id = $1)
                  AND ($2::text IS NULL OR u.email ILIKE $2 ESCAPE '\' OR u.username ILIKE $2 ESCAPE '\')
                  AND ($3::bigint IS NULL OR e.api_key_id = $3)
                  AND ($4::text IS NULL OR k.name ILIKE $4 ESCAPE '\')
                  AND ($5::bigint IS NULL OR e.account_id = $5)
                  AND ($6::text IS NULL OR a.name ILIKE $6 ESCAPE '\')
                  AND ($7::text IS NULL OR e.model = $7)
                  AND ($8::text IS NULL OR e.endpoint = $8)
                  AND ($9::int IS NULL OR e.status_code = $9)
                  AND ($12::bool IS NULL OR ($12 AND e.account_id IS NOT NULL) OR (NOT $12 AND e.account_id IS NULL))
                  AND ($13::bool IS NULL OR e.count_in_sla = $13)
                  AND ($14::text IS NULL OR e.error_category = $14)
                  AND ($15::text IS NULL OR e.request_id ILIKE $15 ESCAPE '\')
                  AND (
                    $16::text IS NULL
                    OR e.request_id ILIKE $16 ESCAPE '\'
                    OR e.internal_message ILIKE $16 ESCAPE '\'
                    OR e.user_safe_message ILIKE $16 ESCAPE '\'
                    OR COALESCE(e.cf_ray, '') ILIKE $16 ESCAPE '\'
                    OR COALESCE(e.client_ip, '') ILIKE $16 ESCAPE '\'
                    OR COALESCE(e.user_agent, '') ILIKE $16 ESCAPE '\'
                    OR COALESCE(u.email, '') ILIKE $16 ESCAPE '\'
                    OR COALESCE(u.username, '') ILIKE $16 ESCAPE '\'
                    OR COALESCE(k.name, '') ILIKE $16 ESCAPE '\'
                    OR COALESCE(a.name, '') ILIKE $16 ESCAPE '\'
                    OR COALESCE(p.name, '') ILIKE $16 ESCAPE '\'
                  )
                ORDER BY e.created_at DESC, e.id DESC
                LIMIT $10 OFFSET $11
                "#,
            )
            .bind(q.user_id)
            .bind(&user_like)
            .bind(q.api_key_id)
            .bind(&key_like)
            .bind(q.account_id)
            .bind(&account_like)
            .bind(&model_exact)
            .bind(&endpoint_exact)
            .bind(q.status_code)
            .bind(limit)
            .bind(offset)
            .bind(q.has_account)
            .bind(q.count_in_sla)
            .bind(&error_category_exact)
            .bind(&request_id_like)
            .bind(&search_like)
            .fetch_all(&state.db)
            .await
        }
    };

    let (total, rows) = tokio::try_join!(count_fut, rows_fut)
        .map_err(|e| AppError::Database(e.to_string()))?;

    let items: Vec<serde_json::Value> = rows
        .into_iter()
        .map(|r| {
            json!({
                "id": r.get::<uuid::Uuid, _>("id"),
                "request_id": r.get::<String, _>("request_id"),
                "user_id": r.get::<Option<i64>, _>("user_id"),
                "username": r.get::<Option<String>, _>("username"),
                "user_email": r.get::<Option<String>, _>("user_email"),
                "team_id": r.get::<Option<i64>, _>("team_id"),
                "team_name": r.get::<Option<String>, _>("team_name"),
                "api_key_id": r.get::<Option<i64>, _>("api_key_id"),
                "api_key_name": r.get::<Option<String>, _>("api_key_name"),
                "group_id": r.get::<Option<i64>, _>("group_id"),
                "group_name": r.get::<Option<String>, _>("group_name"),
                "account_id": r.get::<Option<i64>, _>("account_id"),
                "account_name": r.get::<Option<String>, _>("account_name"),
                "proxy_id": r.get::<Option<i64>, _>("proxy_id"),
                "proxy_name": r.get::<Option<String>, _>("proxy_name"),
                "model": r.get::<Option<String>, _>("model"),
                "endpoint": r.get::<String, _>("endpoint"),
                "status_code": r.get::<i32, _>("status_code"),
                "upstream_status_code": r.get::<Option<i32>, _>("upstream_status_code"),
                "error_phase": r.get::<String, _>("error_phase"),
                "error_category": r.get::<String, _>("error_category"),
                "category": r.get::<String, _>("user_safe_category"),
                "user_safe_message": r.get::<String, _>("user_safe_message"),
                "internal_message": r.get::<String, _>("internal_message"),
                "duration_ms": r.get::<i32, _>("duration_ms"),
                "client_ip": r.get::<Option<String>, _>("client_ip"),
                "user_agent": r.get::<Option<String>, _>("user_agent"),
                "cf_ray": r.get::<Option<String>, _>("cf_ray"),
                "created_at": r.get::<DateTime<Utc>, _>("created_at"),
                "count_in_sla": r.get::<bool, _>("count_in_sla"),
            })
        })
        .collect();
    Ok(Json(json!({ "items": items, "total": total, "page": page, "page_size": limit })))
}

pub async fn list_audit_logs(
    State(state): State<AppState>,
    user: AuthUser,
    AppQuery(q): AppQuery<PageQuery>,
) -> ApiResult<Json<serde_json::Value>> {
    user.require_admin()?;
    let (page, limit, offset) = safe_pagination(q.page, q.page_size, 100);
    let actor_like = normalize_filter_like("user_q", q.user_q.as_deref())?;
    let action_like = normalize_filter_like("action", q.action.as_deref())?;
    let action_exact = normalize_filter_exact("endpoint", q.endpoint.as_deref())?;
    let since_days = parse_range_days_strict(q.range.as_deref(), Some(30))?;
    let since_ts = since_days.map(|d| Utc::now() - Duration::days(i64::from(d)));

    let count_fut = async {
        if let Some(ts) = since_ts {
            sqlx::query_scalar::<_, i64>(
                r#"
                SELECT COUNT(*)::bigint FROM audit_logs
                WHERE created_at >= $5
                  AND ($1::bigint IS NULL OR actor_user_id = $1)
                  AND ($2::text IS NULL OR actor_email ILIKE $2 ESCAPE '\')
                  AND ($3::text IS NULL OR action = $3)
                  AND ($4::text IS NULL OR action ILIKE $4 ESCAPE '\')
                "#,
            )
            .bind(q.user_id)
            .bind(&actor_like)
            .bind(&action_exact)
            .bind(&action_like)
            .bind(ts)
            .fetch_one(&state.db)
            .await
        } else {
            sqlx::query_scalar::<_, i64>(
                r#"
                SELECT COUNT(*)::bigint FROM audit_logs
                WHERE ($1::bigint IS NULL OR actor_user_id = $1)
                  AND ($2::text IS NULL OR actor_email ILIKE $2 ESCAPE '\')
                  AND ($3::text IS NULL OR action = $3)
                  AND ($4::text IS NULL OR action ILIKE $4 ESCAPE '\')
                "#,
            )
            .bind(q.user_id)
            .bind(&actor_like)
            .bind(&action_exact)
            .bind(&action_like)
            .fetch_one(&state.db)
            .await
        }
    };
    let rows_fut = async {
        if let Some(ts) = since_ts {
            sqlx::query(
                r#"
                SELECT id, actor_user_id, actor_email, action, target_type, target_id, detail, client_ip, created_at
                FROM audit_logs
                WHERE created_at >= $5
                  AND ($1::bigint IS NULL OR actor_user_id = $1)
                  AND ($2::text IS NULL OR actor_email ILIKE $2 ESCAPE '\')
                  AND ($3::text IS NULL OR action = $3)
                  AND ($4::text IS NULL OR action ILIKE $4 ESCAPE '\')
                ORDER BY created_at DESC, id DESC
                LIMIT $6 OFFSET $7
                "#,
            )
            .bind(q.user_id)
            .bind(&actor_like)
            .bind(&action_exact)
            .bind(&action_like)
            .bind(ts)
            .bind(limit)
            .bind(offset)
            .fetch_all(&state.db)
            .await
        } else {
            sqlx::query(
                r#"
                SELECT id, actor_user_id, actor_email, action, target_type, target_id, detail, client_ip, created_at
                FROM audit_logs
                WHERE ($1::bigint IS NULL OR actor_user_id = $1)
                  AND ($2::text IS NULL OR actor_email ILIKE $2 ESCAPE '\')
                  AND ($3::text IS NULL OR action = $3)
                  AND ($4::text IS NULL OR action ILIKE $4 ESCAPE '\')
                ORDER BY created_at DESC, id DESC
                LIMIT $5 OFFSET $6
                "#,
            )
            .bind(q.user_id)
            .bind(&actor_like)
            .bind(&action_exact)
            .bind(&action_like)
            .bind(limit)
            .bind(offset)
            .fetch_all(&state.db)
            .await
        }
    };

    let (total, rows) = tokio::try_join!(count_fut, rows_fut)
        .map_err(|e| AppError::Database(e.to_string()))?;

    let items: Vec<serde_json::Value> = rows
        .into_iter()
        .map(|r| {
            json!({
                "id": r.get::<i64, _>("id"),
                "actor_user_id": r.get::<Option<i64>, _>("actor_user_id"),
                "actor_email": r.get::<String, _>("actor_email"),
                "action": r.get::<String, _>("action"),
                "target_type": r.get::<String, _>("target_type"),
                "target_id": r.get::<Option<String>, _>("target_id"),
                "detail": r.get::<serde_json::Value, _>("detail"),
                "client_ip": r.get::<Option<String>, _>("client_ip"),
                "created_at": r.get::<DateTime<Utc>, _>("created_at"),
            })
        })
        .collect();
    Ok(Json(json!({ "items": items, "total": total, "page": page, "page_size": limit })))
}

#[cfg(test)]
mod model_allowlist_tests {
    use super::*;

    #[test]
    fn validate_model_allowlist_value_enforces_schema_dedup_and_bounds() {
        // Empty object defaults enabled=false, models=[]
        let empty = validate_model_allowlist_value(json!({})).unwrap();
        assert_eq!(empty, json!({ "enabled": false, "models": [] }));

        // Trims whitespace, skips empty, preserves order while deduplicating
        let clean = validate_model_allowlist_value(json!({
            "enabled": true,
            "models": ["  gpt-5.4 ", "", "   ", "gpt-5.4", "gpt-5*"]
        }))
        .unwrap();
        assert_eq!(
            clean,
            json!({ "enabled": true, "models": ["gpt-5.4", "gpt-5*"] })
        );

        // Non-object / bad enabled / bad models / non-string element rejected
        for bad in [
            json!("not-an-object"),
            json!([]),
            json!({ "enabled": "yes", "models": [] }),
            json!({ "enabled": true, "models": "gpt-5.4" }),
            json!({ "enabled": true, "models": [123] }),
            json!({ "enabled": true, "models": ["gpt\0bad"] }),
            json!({ "enabled": true, "models": ["a".repeat(129)] }),
        ] {
            assert!(
                validate_model_allowlist_value(bad).is_err(),
                "expected invalid model_allowlist to fail"
            );
        }

        // Exceeding MAX_ALLOWLIST_MODELS rejected
        let too_many: Vec<String> = (0..=MAX_ALLOWLIST_MODELS)
            .map(|i| format!("model-{i}"))
            .collect();
        assert!(
            validate_model_allowlist_value(json!({ "enabled": true, "models": too_many })).is_err()
        );
    }

    #[test]
    fn validate_runtime_settings_matches_sanitize_clamped_bounds_be12() {
        let mut dirty = RuntimeSettings::default();
        dirty.scheduler.weight_priority = -5.0;
        dirty.scheduler.weight_load = 999.0;
        dirty.scheduler.weight_queue = f64::NAN;
        dirty.scheduler.weight_error_rate = f64::INFINITY;
        dirty.scheduler.lb_top_k = 0;
        dirty.scheduler.sticky_session_ttl_seconds = 1;
        dirty.scheduler.sticky_session_max_waiting = 99_999;
        dirty.scheduler.sticky_session_wait_timeout_seconds = 99_999;
        dirty.scheduler.sticky_escape_ttft_ms = f64::NAN;
        dirty.scheduler.sticky_escape_error_rate = f64::INFINITY;
        dirty.scheduler.response_id_ttl_seconds = 1;
        dirty.quota_auto_pause.default_threshold_5h = f64::NAN;
        dirty.quota_auto_pause.default_threshold_7d = 200.0;
        dirty.quota_auto_pause.stale_snapshot_seconds = 1;
        dirty.cooldowns.reachability_cooldown_seconds = 0;
        dirty.cooldowns.proxy_auth_cooldown_seconds = 0;
        dirty.cooldowns.rate_limit_429_default_seconds = 0;
        dirty.cooldowns.overload_529_default_seconds = 0;
        dirty.cooldowns.retry_after_max_seconds = 0;
        dirty.cooldowns.h2_fallback_error_threshold = 0;
        dirty.cooldowns.h2_fallback_window_seconds = 5;
        dirty.cooldowns.h2_fallback_ttl_seconds = 1;
        dirty.codex_client.default_fingerprint_mode = "invalid".into();
        dirty.codex_client.canonical_client_version = "  \0  ".into();
        dirty.codex_client.canonical_originator = "a".repeat(80);
        dirty.codex_client.compact_fallback_model = "b".repeat(200);
        dirty.codex_client.first_output_timeout_seconds = 1;
        dirty.codex_client.high_reasoning_first_output_timeout_seconds = 9999;
        dirty.models_cache.ttl_seconds = 1;
        dirty.models_cache.stale_while_revalidate_seconds = u64::MAX;
        dirty.models_cache.min_codex_models = 0;
        dirty.models_cache.min_visible_codex_models = 999;
        dirty.curated_monitor_models = (0..80)
            .map(|i| format!("  gpt-model-{}\0 ", i % 70))
            .collect();
        dirty.registration.allowed_email_domains = {
            let mut v = vec![
                "".into(),
                "invalid domain".into(),
                "  Example.COM ".into(),
                "@example.com".into(),
            ];
            for i in 0..210 {
                v.push(format!("Domain-{i}.Example.Org"));
            }
            v
        };
        dirty.site_name = "  \0  ".into();
        dirty.log_level = "bogus".into();

        dirty.sanitize_clamped();
        assert_eq!(dirty.cooldowns.h2_fallback_window_seconds, 10);
        let after_sanitize = serde_json::to_value(&dirty).unwrap();

        validate_runtime_settings(&mut dirty).expect("sanitized settings must pass validation");
        let after_validate = serde_json::to_value(&dirty).unwrap();
        assert_eq!(
            after_sanitize, after_validate,
            "BE-12: validate_runtime_settings and sanitize_clamped must be 100% identical"
        );

        // Explicitly confirm h2_fallback_window_seconds < 10 clamps to 10 in validate_runtime_settings
        let mut h2_low = RuntimeSettings::default();
        h2_low.cooldowns.h2_fallback_window_seconds = 5;
        validate_runtime_settings(&mut h2_low).unwrap();
        assert_eq!(h2_low.cooldowns.h2_fallback_window_seconds, 10);
    }

    #[test]
    fn validate_model_mapping_rejects_oversize_and_empty_entries_be13() {
        assert!(validate_model_mapping(&json!({ "gpt-5": "gpt-5.4" })).is_ok());
        assert!(validate_model_mapping(&json!("not-object")).is_err());
        assert!(validate_model_mapping(&json!({ "": "gpt-5.4" })).is_err());
        assert!(validate_model_mapping(&json!({ "   ": "gpt-5.4" })).is_err());
        assert!(validate_model_mapping(&json!({ "gpt-5": "" })).is_err());
        assert!(validate_model_mapping(&json!({ "gpt-5": "   " })).is_err());
        assert!(validate_model_mapping(&json!({ "k".repeat(129): "v" })).is_err());
        assert!(validate_model_mapping(&json!({ "k": "v".repeat(129) })).is_err());
        let mut map = serde_json::Map::new();
        for i in 0..201 {
            map.insert(format!("m-{i}"), json!("target"));
        }
        assert!(validate_model_mapping(&serde_json::Value::Object(map)).is_err());
    }

    #[test]
    fn build_probe_wreq_proxy_redacts_invalid_urls_be09() {
        for bad_url in [
            // Fails wreq::Proxy::all directly (missing scheme / malformed bracketed host)
            "probe_secret_user:ProbeSuperSecretPass99!@127.0.0.1:8080",
            "http://probe_secret_user:ProbeSuperSecretPass99!@[::1",
            // Control chars rejected before WHATWG URL normalization can strip them
            "http://probe_secret_user:ProbeSuperSecretPass99!@127.0.0.1:8080/bad\nline",
            // Passes permissive http::Uri but rejected by strict url::Url parser
            "http://probe_secret_user:ProbeSuperSecretPass99%21@127.0.0.1:-1",
            "http://probe_secret_user:ProbeSuperSecretPass99%21@127.0.0.1:70000",
        ] {
            let err = build_probe_wreq_proxy(77_777, "http", bad_url)
                .expect_err("invalid proxy URL must be rejected");
            let msg = format!("{err}");
            assert_eq!(err.status_code(), 400);
            assert!(
                msg.contains("Invalid proxy URL configuration"),
                "unexpected error message: {msg}"
            );
            for (idx, secret) in [
                "probe_secret_user",
                "ProbeSuperSecretPass99",
                "127.0.0.1",
                "70000",
                ":-1",
            ]
            .iter()
            .enumerate()
            {
                assert!(
                    !msg.contains(secret),
                    "BE-09: error leaked forbidden token #{idx}: {msg}"
                );
            }
        }
        assert!(build_probe_wreq_proxy(1, "http", "http://127.0.0.1:8080").is_ok());
    }
}
