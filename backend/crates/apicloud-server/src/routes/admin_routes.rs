use apicloud_core::config::{RegistrationPolicy, RuntimeSettings, SchedulerSettings};
use apicloud_core::crypto::{derive_hmac_subkey, encrypt_secret, hmac_sha256, mask_api_key};
use apicloud_core::domain::{AccountAuthType, ModelAllowlist};
use apicloud_core::error::AppError;
use apicloud_core::validation::{
    business_day_midnight_epoch, business_week_monday_midnight_epoch, effective_calendar_usage,
    effective_rolling_5h_usage, normalize_and_validate_domain, optional_limit_to_redis_micros,
    safe_pagination, validate_quota_limit,
};
use apicloud_db::repos::{
    record_audit_log, update_account_codex_extra,
};
use apicloud_openai::fingerprint::{
    CODEX_FINGERPRINT_MODE_KEY, CODEX_FINGERPRINT_SEED_KEY, CodexFingerprintMode,
    effective_fingerprint_mode, ensure_seed_in_extra, generate_fingerprint_seed,
};
use apicloud_openai::oauth::{
    exchange_oauth_code, fetch_subscription_expiry, fetch_wham_usage, generate_pkce_auth_url,
    parse_id_token_claims,
};
use apicloud_redis::cache::{InvalidationEvent, QuotaEntityKey, publish_invalidation};
use apicloud_redis::lua::{update_quota_limits_in_place, user_quota_key};
use apicloud_redis::state::{
    check_ip_rate_limit, delete_api_key_quota_cache, delete_user_quota_cache,
    get_account_concurrency_batch,
};
use apicloud_scheduler::quota_pause::evaluate_account_runtime;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::Json;
use chrono::{DateTime, Duration, Utc};
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::json;
use sqlx::Row;
use std::collections::HashMap;
use std::sync::Arc;
use tracing::{debug, warn};

const LAST_ADMIN_ADVISORY_LOCK_KEY: i64 = 73_819_201;

use crate::auth::{AuthUser, extract_real_ip};
use crate::http_error::ApiResult;
use crate::routes::member_routes::PageQuery;
use crate::state::AppState;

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
            (SELECT COUNT(*) FROM api_keys WHERE deleted_at IS NULL)::bigint AS keys_cnt,
            (SELECT COUNT(*) FROM groups WHERE deleted_at IS NULL)::bigint AS groups_cnt,
            (SELECT COUNT(*) FROM proxies WHERE deleted_at IS NULL)::bigint AS proxies_cnt
        "#,
    )
    .fetch_one(&state.db);

    let stats_fut = sqlx::query(
        r#"
        SELECT COUNT(*) AS requests,
               COALESCE(SUM(total_tokens), 0)::bigint AS total_tokens,
               COALESCE(SUM(input_tokens + output_tokens), 0)::bigint AS real_tokens,
               COALESCE(SUM(actual_cost), 0) AS actual_cost,
               COALESCE(AVG(first_token_ms)::float8, 0) AS avg_ttft_ms
        FROM usage_logs WHERE created_at >= now() - interval '24 hours'
        "#,
    )
    .fetch_one(&state.db);

    let errors_fut = sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM ops_error_logs WHERE created_at >= now() - interval '24 hours'",
    )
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
            "avg_ttft_ms": stats_24h.get::<f64, _>("avg_ttft_ms"),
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
               (SELECT COUNT(*) FROM team_members tm JOIN users u ON u.id = tm.user_id AND u.deleted_at IS NULL AND u.status <> 'disabled' WHERE tm.team_id = t.id AND tm.join_status = 'active') AS member_count,
               (SELECT COUNT(*) FROM team_members tm JOIN users u ON u.id = tm.user_id AND u.deleted_at IS NULL AND u.status <> 'disabled' WHERE tm.team_id = t.id AND tm.join_status = 'pending') AS pending_count,
               (SELECT COUNT(*) FROM team_members tm JOIN users u ON u.id = tm.user_id AND u.deleted_at IS NULL AND u.status <> 'disabled' WHERE tm.team_id = t.id AND tm.join_status = 'active' AND tm.team_role = 'tl') AS tl_count
        FROM teams t
        LEFT JOIN groups g ON g.id = t.default_group_id AND g.deleted_at IS NULL
        WHERE t.deleted_at IS NULL
        ORDER BY t.id ASC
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
    pub default_quota_7d: Option<Decimal>,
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
    headers: HeaderMap,
    Json(req): Json<CreateTeamReq>,
) -> ApiResult<Json<serde_json::Value>> {
    user.require_admin()?;
    let team_name = req.name.trim();
    if team_name.is_empty() || team_name.chars().count() > 100 {
        return Err(AppError::bad_request(
            "INVALID_TEAM_NAME",
            "Team name must be 1-100 characters",
        )
        .into());
    }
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
    if join_policy == "join_code"
        && req.join_code.as_deref().map(str::trim).filter(|s| !s.is_empty()).is_none()
    {
        return Err(AppError::bad_request(
            "JOIN_CODE_REQUIRED",
            "A non-empty join_code is required when join_policy is 'join_code'",
        )
        .into());
    }
    let q5 = validate_quota_limit(req.default_quota_5h)?;
    let q1 = validate_quota_limit(req.default_quota_1d)?;
    let q7 = validate_quota_limit(req.default_quota_7d.or(Some(Decimal::ZERO)))?;
    let qt = validate_quota_limit(req.default_quota_total)?;

    let mut tx = state
        .db
        .begin()
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    if let Some(dgid) = req.default_group_id {
        let exists: Option<(i64,)> =
            sqlx::query_as("SELECT id FROM groups WHERE id = $1 AND deleted_at IS NULL")
                .bind(dgid)
                .fetch_optional(&mut *tx)
                .await
                .map_err(|e| AppError::Database(e.to_string()))?;
        if exists.is_none() {
            return Err(AppError::bad_request(
                "GROUP_NOT_FOUND",
                "Target default routing group does not exist or has been deleted",
            )
            .into());
        }
    }

    let resolved_slug = req
        .slug
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase)
        .unwrap_or_else(|| {
            let uid = uuid::Uuid::now_v7().simple().to_string();
            format!("team-{}", &uid[..12])
        });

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
    .bind(team_name)
    .bind(&resolved_slug)
    .bind(req.description.trim())
    .bind(join_policy)
    .bind(req.inherit_default_quota_on_open_join)
    .bind(q5)
    .bind(q1)
    .bind(q7)
    .bind(qt)
    .bind(req.default_concurrency.clamp(1, 1000))
    .bind(req.default_rpm_limit)
    .bind(req.default_group_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;

    let team_id: i64 = row.get("id");

    if let Some(code) = req.join_code.as_deref().filter(|s| !s.trim().is_empty()) {
        let subkey = derive_hmac_subkey(&state.aes_key, "join_code");
        let hash = hmac_sha256(&subkey, &format!("team_join:{team_id}:{}", code.trim()));
        sqlx::query("UPDATE teams SET join_code_hash = $2 WHERE id = $1")
            .bind(team_id)
            .bind(&hash)
            .execute(&mut *tx)
            .await
            .map_err(|e| AppError::Database(e.to_string()))?;
    }

    for gid in &req.group_ids {
        sqlx::query(
            "INSERT INTO team_groups (team_id, group_id) SELECT $1, id FROM groups WHERE id = $2 AND deleted_at IS NULL ON CONFLICT DO NOTHING",
        )
        .bind(team_id)
        .bind(*gid)
        .execute(&mut *tx)
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;
    }
    if let Some(dgid) = req.default_group_id {
        sqlx::query(
            "INSERT INTO team_groups (team_id, group_id) SELECT $1, id FROM groups WHERE id = $2 AND deleted_at IS NULL ON CONFLICT DO NOTHING",
        )
        .bind(team_id)
        .bind(dgid)
        .execute(&mut *tx)
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;
    }

    tx.commit()
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    let ip = extract_real_ip(&headers, state.cfg.trust_proxy_headers);
    let _ = record_audit_log(
        &state.db,
        Some(user.user_id),
        &user.email,
        "team.create",
        "team",
        Some(&team_id.to_string()),
        json!({ "name": req.name, "join_policy": req.join_policy }),
        Some(&ip),
    )
    .await;

    Ok(Json(json!({ "id": team_id })))
}

#[derive(Debug, Deserialize)]
pub struct UpdateTeamReq {
    pub name: Option<String>,
    pub join_policy: Option<String>,
    pub join_code: Option<String>,
    #[serde(default, deserialize_with = "deserialize_some")]
    pub default_group_id: Option<Option<i64>>,
    pub group_ids: Option<Vec<i64>>,
    #[serde(default, deserialize_with = "deserialize_some")]
    pub default_quota_1d: Option<Option<Decimal>>,
    #[serde(default, deserialize_with = "deserialize_some")]
    pub default_quota_7d: Option<Option<Decimal>>,
    pub default_concurrency: Option<i32>,
    #[serde(default)]
    pub sync_existing_members: bool,
}

pub async fn update_team(
    State(state): State<AppState>,
    user: AuthUser,
    headers: HeaderMap,
    Path(team_id): Path<i64>,
    Json(req): Json<UpdateTeamReq>,
) -> ApiResult<Json<serde_json::Value>> {
    user.require_admin()?;
    let mut tx = state
        .db
        .begin()
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    let cur = sqlx::query(
        r#"
        SELECT name, join_policy, join_code_hash, default_group_id, default_quota_1d, default_quota_7d, default_concurrency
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

    let name: String = match req.name.as_deref().map(str::trim) {
        Some(n) if !n.is_empty() && n.chars().count() <= 100 => n.to_string(),
        Some(_) => {
            return Err(AppError::bad_request(
                "INVALID_TEAM_NAME",
                "Team name must be 1-100 characters",
            )
            .into());
        }
        None => cur.get("name"),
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
    let existing_join_code_hash: Option<Vec<u8>> = cur.get("join_code_hash");
    let next_join_code_hash: Option<Vec<u8>> = if join_policy == "join_code" {
        if let Some(code) = req.join_code.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            let subkey = derive_hmac_subkey(&state.aes_key, "join_code");
            Some(hmac_sha256(&subkey, &format!("team_join:{team_id}:{code}")))
        } else if existing_join_code_hash.is_some() {
            existing_join_code_hash
        } else {
            return Err(AppError::bad_request(
                "JOIN_CODE_REQUIRED",
                "A non-empty join_code is required when join_policy is 'join_code'",
            )
            .into());
        }
    } else {
        None
    };
    let prev_default_group_id: Option<i64> = cur.get("default_group_id");
    // F-043: if group_ids is updated without an explicit default_group_id, drop prev_default_group_id
    // if it was removed from group_ids so it is never resurrected back into team_groups.
    let default_group_id: Option<i64> = match req.default_group_id {
        Some(v) => v,
        None => match (&req.group_ids, prev_default_group_id) {
            (Some(gids), Some(prev)) if !gids.contains(&prev) => None,
            _ => prev_default_group_id,
        },
    };
    if let Some(gid) = default_group_id {
        let exists: Option<(i64,)> =
            sqlx::query_as("SELECT id FROM groups WHERE id = $1 AND deleted_at IS NULL")
                .bind(gid)
                .fetch_optional(&mut *tx)
                .await
                .map_err(|e| AppError::Database(e.to_string()))?;
        if exists.is_none() {
            return Err(AppError::bad_request(
                "GROUP_NOT_FOUND",
                "Target default routing group does not exist or has been deleted",
            )
            .into());
        }
    }
    let q1 = match req.default_quota_1d {
        Some(v) => validate_quota_limit(v)?,
        None => cur.get("default_quota_1d"),
    };
    let q7 = match req.default_quota_7d {
        Some(v) => validate_quota_limit(v)?,
        None => cur.get("default_quota_7d"),
    };
    let conc = req
        .default_concurrency
        .map(|v| v.clamp(1, 1000))
        .unwrap_or_else(|| cur.get("default_concurrency"));

    sqlx::query(
        r#"
        UPDATE teams SET
            name = $2,
            join_policy = $3,
            join_code_hash = $4,
            default_group_id = $5,
            default_quota_1d = $6,
            default_quota_7d = $7,
            default_concurrency = $8,
            updated_at = now()
        WHERE id = $1 AND deleted_at IS NULL
        "#,
    )
    .bind(team_id)
    .bind(&name)
    .bind(&join_policy)
    .bind(&next_join_code_hash)
    .bind(default_group_id)
    .bind(q1)
    .bind(q7)
    .bind(conc)
    .execute(&mut *tx)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;

    let group_changed = prev_default_group_id != default_group_id || req.group_ids.is_some();
    if let Some(ref gids) = req.group_ids {
        sqlx::query("DELETE FROM team_groups WHERE team_id = $1")
            .bind(team_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| AppError::Database(e.to_string()))?;
        for gid in gids {
            sqlx::query(
                "INSERT INTO team_groups (team_id, group_id) SELECT $1, id FROM groups WHERE id = $2 AND deleted_at IS NULL ON CONFLICT DO NOTHING",
            )
            .bind(team_id)
            .bind(*gid)
            .execute(&mut *tx)
            .await
            .map_err(|e| AppError::Database(e.to_string()))?;
        }
    } else if group_changed
        && let Some(prev_gid) = prev_default_group_id
    {
        // Only replace the previous default group so auxiliary team_groups bindings are preserved
        sqlx::query("DELETE FROM team_groups WHERE team_id = $1 AND group_id = $2")
            .bind(team_id)
            .bind(prev_gid)
            .execute(&mut *tx)
            .await
            .map_err(|e| AppError::Database(e.to_string()))?;
    }
    if let Some(gid) = default_group_id {
        sqlx::query(
            "INSERT INTO team_groups (team_id, group_id) VALUES ($1, $2) ON CONFLICT DO NOTHING",
        )
        .bind(team_id)
        .bind(gid)
        .execute(&mut *tx)
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;
    }
    if group_changed {
        // Disable non-admin members' active keys that are bound to groups no longer permitted by this team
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

    let mut synced_members: Vec<(i64, Option<Decimal>, Option<Decimal>)> = Vec::new();
    if req.sync_existing_members {
        let rows = sqlx::query(
            r#"
            UPDATE users u SET
                quota_limit_1d = $2,
                quota_limit_7d = $3,
                concurrency_limit = $4,
                quota_customized = FALSE,
                updated_at = now()
            FROM team_members tm
            WHERE tm.user_id = u.id
              AND tm.team_id = $1
              AND tm.join_status = 'active'
              AND u.role != 'admin'
              AND u.deleted_at IS NULL
            RETURNING u.id, u.quota_limit_5h, u.quota_limit_total
            "#,
        )
        .bind(team_id)
        .bind(q1)
        .bind(q7)
        .bind(conc)
        .fetch_all(&mut *tx)
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;
        for r in rows {
            synced_members.push((
                r.get::<i64, _>("id"),
                r.get::<Option<Decimal>, _>("quota_limit_5h"),
                r.get::<Option<Decimal>, _>("quota_limit_total"),
            ));
        }
    }

    tx.commit()
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    if !synced_members.is_empty() {
        let q1_m = optional_limit_to_redis_micros(q1)?;
        let q7_m = optional_limit_to_redis_micros(q7)?;
        for (uid, q5, qt) in &synced_members {
            if let Err(e) = update_quota_limits_in_place(
                &state.redis,
                &user_quota_key(*uid),
                optional_limit_to_redis_micros(*q5)?,
                q1_m,
                q7_m,
                optional_limit_to_redis_micros(*qt)?,
            )
            .await
            {
                warn!(user_id = *uid, error = %e, "Failed to update Redis quota limits in place during team sync");
            }
        }
    }
    if !synced_members.is_empty() || group_changed {
        state.caches.invalidate_all_auth();
        if let Err(e) = publish_invalidation(&state.redis, &InvalidationEvent::AuthAll).await {
            warn!(error = %e, "Failed to publish AuthAll invalidation after update_team");
        }
    }

    let ip = extract_real_ip(&headers, state.cfg.trust_proxy_headers);
    let _ = record_audit_log(
        &state.db,
        Some(user.user_id),
        &user.email,
        "team.update",
        "team",
        Some(&team_id.to_string()),
        json!({
            "join_policy": join_policy,
            "default_quota_1d": q1,
            "default_quota_7d": q7,
            "default_concurrency": conc,
            "sync_existing_members": req.sync_existing_members,
            "synced_member_count": synced_members.len(),
        }),
        Some(&ip),
    )
    .await;

    Ok(Json(json!({
        "updated": true,
        "synced_member_count": synced_members.len(),
    })))
}

pub async fn delete_team(
    State(state): State<AppState>,
    user: AuthUser,
    headers: HeaderMap,
    Path(team_id): Path<i64>,
) -> ApiResult<Json<serde_json::Value>> {
    user.require_admin()?;
    let mut tx = state
        .db
        .begin()
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    let res = sqlx::query(
        "UPDATE teams SET deleted_at = now(), status = 'disabled', updated_at = now() WHERE id = $1 AND deleted_at IS NULL",
    )
    .bind(team_id)
    .execute(&mut *tx)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;
    if res.rows_affected() == 0 {
        return Err(AppError::not_found("TEAM_NOT_FOUND", "Team not found").into());
    }

    // F-008: disable non-admin members' active API keys atomically when their team is deleted
    // so they cannot retain cross-pool access if they later join another team.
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

    // Release active/pending members so they are not trapped in a deleted ghost team,
    // while strictly preserving `disabled` status for banned users.
    sqlx::query(
        r#"
        UPDATE users u
        SET status = CASE
                WHEN u.status = 'disabled' THEN 'disabled'
                WHEN u.role = 'member' THEN 'pending_team'
                ELSE u.status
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
    if let Err(e) = publish_invalidation(&state.redis, &InvalidationEvent::AuthAll).await {
        warn!(error = %e, "Failed to publish AuthAll invalidation after delete_team");
    }
    let ip = extract_real_ip(&headers, state.cfg.trust_proxy_headers);
    let _ = record_audit_log(
        &state.db,
        Some(user.user_id),
        &user.email,
        "team.delete",
        "team",
        Some(&team_id.to_string()),
        json!({ "team_id": team_id, "disabled_keys": disabled_keys }),
        Some(&ip),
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
    headers: HeaderMap,
    Path((team_id, member_user_id)): Path<(i64, i64)>,
    Json(req): Json<SetTeamRoleReq>,
) -> ApiResult<Json<serde_json::Value>> {
    user.require_admin()?;
    if req.team_role != "member" && req.team_role != "tl" {
        return Err(AppError::bad_request("INVALID_TEAM_ROLE", "team_role must be 'member' or 'tl'").into());
    }
    let res = sqlx::query(
        "UPDATE team_members SET team_role = $3 WHERE team_id = $1 AND user_id = $2",
    )
    .bind(team_id)
    .bind(member_user_id)
    .bind(&req.team_role)
    .execute(&state.db)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;
    if res.rows_affected() == 0 {
        return Err(AppError::not_found("MEMBER_NOT_FOUND", "User is not a member of this team").into());
    }
    let ip = extract_real_ip(&headers, state.cfg.trust_proxy_headers);
    let _ = record_audit_log(
        &state.db,
        Some(user.user_id),
        &user.email,
        "team.set_member_role",
        "team_member",
        Some(&format!("{team_id}:{member_user_id}")),
        json!({ "team_role": req.team_role }),
        Some(&ip),
    )
    .await;
    Ok(Json(json!({ "updated": true, "team_role": req.team_role })))
}

pub async fn approve_team_member(
    State(state): State<AppState>,
    user: AuthUser,
    headers: HeaderMap,
    Path((team_id, member_user_id)): Path<(i64, i64)>,
) -> ApiResult<Json<serde_json::Value>> {
    user.require_admin()?;
    let mut tx = state
        .db
        .begin()
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    // F-009: verify target team exists & is not deleted before mutating membership
    let t = sqlx::query(
        r#"
        SELECT default_quota_5h, default_quota_1d, default_quota_7d, default_quota_total,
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

    // F-009: verify target user is not deleted or disabled before activating membership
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
        return Err(AppError::bad_request(
            "USER_DISABLED",
            "Cannot approve a disabled user into a team",
        )
        .into());
    }

    let res = sqlx::query(
        "UPDATE team_members SET join_status = 'active' WHERE team_id = $1 AND user_id = $2",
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
        // Preserve admin-customized or super-admin limits; only clear pending_team status
        sqlx::query(
            r#"
            UPDATE users SET
                status = CASE WHEN status = 'pending_team' THEN 'active' ELSE status END,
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

    // Sync merged effective limits in-place to Redis quota cache
    if let Some(ur) = updated_row {
        let eff_q5: Option<Decimal> = ur.get("quota_limit_5h");
        let eff_q1: Option<Decimal> = ur.get("quota_limit_1d");
        let eff_q7: Option<Decimal> = ur.get("quota_limit_7d");
        let eff_qt: Option<Decimal> = ur.get("quota_limit_total");
        if let Err(e) = update_quota_limits_in_place(
            &state.redis,
            &user_quota_key(member_user_id),
            optional_limit_to_redis_micros(eff_q5)?,
            optional_limit_to_redis_micros(eff_q1)?,
            optional_limit_to_redis_micros(eff_q7)?,
            optional_limit_to_redis_micros(eff_qt)?,
        )
        .await
        {
            warn!(user_id = member_user_id, error = %e, "Failed to update Redis quota limits in place on approve");
        }
    }
    state.caches.invalidate_all_auth();
    if let Err(e) = publish_invalidation(&state.redis, &InvalidationEvent::AuthAll).await {
        warn!(error = %e, "Failed to publish AuthAll invalidation after approve_team_member");
    }
    let ip = extract_real_ip(&headers, state.cfg.trust_proxy_headers);
    let _ = record_audit_log(
        &state.db,
        Some(user.user_id),
        &user.email,
        "team.approve_member",
        "user",
        Some(&member_user_id.to_string()),
        json!({ "team_id": team_id }),
        Some(&ip),
    )
    .await;

    Ok(Json(json!({ "approved": true })))
}

#[derive(Debug, Deserialize)]
pub struct SetSystemRoleReq {
    pub role: String,
}

/// Promote a user to super-admin or demote an admin back to regular member.
/// Safeguards: cannot demote yourself, and cannot demote the last active super-admin.
pub async fn set_user_system_role(
    State(state): State<AppState>,
    user: AuthUser,
    headers: HeaderMap,
    Path(target_user_id): Path<i64>,
    Json(req): Json<SetSystemRoleReq>,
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
        return Err(AppError::bad_request(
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

    // F-006: serialize concurrent last-admin demotion/disable/delete checks across transactions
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
    let old_role: String = r.get("role");
    let current_status: String = r.get("status");

    if next_role == "admin" && current_status == "disabled" {
        return Err(AppError::bad_request(
            "USER_DISABLED",
            "Cannot promote a disabled user to administrator",
        )
        .into());
    }

    if old_role == "admin" && next_role != "admin" {
        let (active_admins,): (i64,) = sqlx::query_as(
            "SELECT COUNT(*)::bigint FROM users WHERE role = 'admin' AND status = 'active' AND deleted_at IS NULL",
        )
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;
        if active_admins <= 1 {
            return Err(AppError::bad_request(
                "LAST_ADMIN_REQUIRED",
                "Cannot demote the last active administrator",
            )
            .into());
        }
    }

    let has_active_team: bool = if next_role != "admin" {
        sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*)::bigint FROM team_members tm JOIN teams t ON t.id = tm.team_id AND t.deleted_at IS NULL WHERE tm.user_id = $1 AND tm.join_status = 'active'",
        )
        .bind(target_user_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| AppError::Database(e.to_string()))?
            > 0
    } else {
        true
    };

    let next_status = if next_role == "admin" && current_status == "pending_team" {
        "active"
    } else if next_role != "admin" && current_status == "active" && !has_active_team {
        "pending_team"
    } else {
        current_status.as_str()
    };

    sqlx::query(
        r#"
        UPDATE users
        SET role = $2,
            status = $3,
            updated_at = now()
        WHERE id = $1 AND deleted_at IS NULL
        "#,
    )
    .bind(target_user_id)
    .bind(next_role)
    .bind(next_status)
    .execute(&mut *tx)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;

    // When demoting an admin to regular member, disable any active API keys bound to pools
    // outside their current active team (or all active keys if they have no active team).
    if old_role == "admin" && next_role != "admin" {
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
                  JOIN teams t ON t.id = tm.team_id AND t.deleted_at IS NULL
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

    state.caches.invalidate_all_auth();
    let _ = publish_invalidation(&state.redis, &InvalidationEvent::AuthAll).await;

    let ip = extract_real_ip(&headers, state.cfg.trust_proxy_headers);
    let _ = record_audit_log(
        &state.db,
        Some(user.user_id),
        &user.email,
        "user.role_update",
        "user",
        Some(&target_user_id.to_string()),
        json!({
            "target_email": target_email,
            "old_role": old_role,
            "new_role": next_role,
        }),
        Some(&ip),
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
    headers: HeaderMap,
    Path(target_user_id): Path<i64>,
    Json(req): Json<UpdateUserQuotaReq>,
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

    let mut tx = state
        .db
        .begin()
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    if req.status.is_some() {
        // F-006: serialize concurrent last-admin status transitions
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
    if let Some(ref next_status) = req.status
        && target_role == "admin"
        && next_status != "active"
    {
        if target_user_id == user.user_id {
            return Err(AppError::bad_request(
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
                return Err(AppError::bad_request(
                    "LAST_ADMIN_REQUIRED",
                    "Cannot disable the last active administrator",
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
        Some(v) => v.map(|n| n.clamp(0, 100_000)),
        None => cur.get("rpm_limit"),
    };

    let touched_quota = req.quota_limit_5h.is_some()
        || req.quota_limit_1d.is_some()
        || req.quota_limit_7d.is_some()
        || req.quota_limit_total.is_some()
        || req.concurrency_limit.is_some()
        || req.rpm_limit.is_some();
    let bump_token_version = req.status.as_deref() == Some("disabled");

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
    .bind(&req.notes)
    .bind(touched_quota)
    .bind(bump_token_version)
    .execute(&mut *tx)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;

    tx.commit()
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    // In-place Lua limit update (preserves live Redis usage hash!)
    if let Err(e) = update_quota_limits_in_place(
        &state.redis,
        &user_quota_key(target_user_id),
        optional_limit_to_redis_micros(q5)?,
        optional_limit_to_redis_micros(q1)?,
        optional_limit_to_redis_micros(q7)?,
        optional_limit_to_redis_micros(qt)?,
    )
    .await
    {
        warn!(user_id = target_user_id, error = %e, "Failed to update Redis quota limits in place");
    }

    state.caches.invalidate_all_auth();
    if let Err(e) = publish_invalidation(&state.redis, &InvalidationEvent::AuthAll).await {
        warn!(error = %e, "Failed to publish AuthAll invalidation after update_user_quota");
    }

    let ip = extract_real_ip(&headers, state.cfg.trust_proxy_headers);
    let _ = record_audit_log(
        &state.db,
        Some(user.user_id),
        &user.email,
        "user.update_quota",
        "user",
        Some(&target_user_id.to_string()),
        json!({ "q5": q5, "q1": q1, "q7": q7, "qt": qt, "concurrency": req.concurrency_limit }),
        Some(&ip),
    )
    .await;

    Ok(Json(json!({ "updated": true })))
}

/// Atomic one-click user quota window reset with `quota_reset_at = NOW()` ABA fence!
pub async fn reset_user_quota(
    State(state): State<AppState>,
    user: AuthUser,
    headers: HeaderMap,
    Path(target_user_id): Path<i64>,
) -> ApiResult<Json<serde_json::Value>> {
    user.require_admin()?;
    // F-082: hold per-user quota write lock and flush pending async usage batch before reset
    let qlock = state.caches.quota_lock(QuotaEntityKey::User(target_user_id));
    let _guard = qlock.write().await;
    state.batcher.flush_now().await;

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
    if let Err(e) = publish_invalidation(&state.redis, &InvalidationEvent::AuthAll).await {
        warn!(error = %e, "Failed to publish AuthAll invalidation after reset_user_quota");
    }

    let ip = extract_real_ip(&headers, state.cfg.trust_proxy_headers);
    let _ = record_audit_log(
        &state.db,
        Some(user.user_id),
        &user.email,
        "user.reset_quota",
        "user",
        Some(&target_user_id.to_string()),
        json!({}),
        Some(&ip),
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
    headers: HeaderMap,
    Path(target_user_id): Path<i64>,
    Json(req): Json<ReassignUserTeamReq>,
) -> ApiResult<Json<serde_json::Value>> {
    user.require_admin()?;
    if req.team_role != "member" && req.team_role != "tl" {
        return Err(AppError::bad_request("INVALID_TEAM_ROLE", "team_role must be 'member' or 'tl'").into());
    }
    if let Some(new_tid) = req.team_id {
        let team_exists: Option<(i64,)> =
            sqlx::query_as("SELECT id FROM teams WHERE id = $1 AND deleted_at IS NULL")
                .bind(new_tid)
                .fetch_optional(&state.db)
                .await
                .map_err(|e| AppError::Database(e.to_string()))?;
        if team_exists.is_none() {
            return Err(AppError::not_found("TEAM_NOT_FOUND", "Target team not found").into());
        }
    }
    let mut tx = state
        .db
        .begin()
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    // Lock target user row to avoid concurrent status/team races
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

    // F-044: never grant an active team membership to a disabled user
    if target_status == "disabled" && req.team_id.is_some() {
        return Err(AppError::bad_request(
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

    if let Some(new_tid) = req.team_id {
        sqlx::query(
            "INSERT INTO team_members (team_id, user_id, team_role, join_status) VALUES ($1, $2, $3, 'active')",
        )
        .bind(new_tid)
        .bind(target_user_id)
        .bind(&req.team_role)
        .execute(&mut *tx)
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

        // Apply the target team's default quota & concurrency limits only when not admin and not admin-customized
        // (never reactivate a disabled user).
        let team_defaults = sqlx::query(
            "SELECT default_quota_5h, default_quota_1d, default_quota_7d, default_quota_total, default_concurrency, default_rpm_limit FROM teams WHERE id = $1 AND deleted_at IS NULL",
        )
        .bind(new_tid)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

        if let Some(td) = team_defaults && target_role != "admin" && !quota_customized {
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
            sqlx::query("UPDATE users SET status = 'active', updated_at = now() WHERE id = $1 AND status = 'pending_team'")
                .bind(target_user_id)
                .execute(&mut *tx)
                .await
                .map_err(|e| AppError::Database(e.to_string()))?;
        }

        if req.migrate_keys_to_default_group {
            let default_gid: Option<(Option<i64>,)> =
                sqlx::query_as("SELECT default_group_id FROM teams WHERE id = $1 AND deleted_at IS NULL")
                    .bind(new_tid)
                    .fetch_optional(&mut *tx)
                    .await
                    .map_err(|e| AppError::Database(e.to_string()))?;
            if let Some((Some(dgid),)) = default_gid {
                affected_hashes = sqlx::query_as(
                    "UPDATE api_keys SET group_id = $2, updated_at = now() WHERE user_id = $1 AND deleted_at IS NULL RETURNING key_hash",
                )
                .bind(target_user_id)
                .bind(dgid)
                .fetch_all(&mut *tx)
                .await
                .map_err(|e| AppError::Database(e.to_string()))?;
            } else if target_role != "admin" {
                // F-005: target team has no default_group_id -> MUST disable active keys outside new team's pools!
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
        } else if target_role != "admin" {
            // Atomically disable keys bound to old team's exclusive groups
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
        // Removed from all teams -> disable all active keys for non-admin; never unban disabled users
        sqlx::query(
            "UPDATE users SET status = 'pending_team', updated_at = now() WHERE id = $1 AND role != 'admin' AND status <> 'disabled'",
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

    // Sync updated user quota limits into Redis `quota:user:{uid}` in place
    if let Ok(Some(ur)) = sqlx::query(
        "SELECT quota_limit_5h, quota_limit_1d, quota_limit_7d, quota_limit_total FROM users WHERE id = $1 AND deleted_at IS NULL",
    )
    .bind(target_user_id)
    .fetch_optional(&state.db)
    .await
    {
        let _ = update_quota_limits_in_place(
            &state.redis,
            &user_quota_key(target_user_id),
            optional_limit_to_redis_micros(ur.get::<Option<Decimal>, _>("quota_limit_5h"))?,
            optional_limit_to_redis_micros(ur.get::<Option<Decimal>, _>("quota_limit_1d"))?,
            optional_limit_to_redis_micros(ur.get::<Option<Decimal>, _>("quota_limit_7d"))?,
            optional_limit_to_redis_micros(ur.get::<Option<Decimal>, _>("quota_limit_total"))?,
        )
        .await;
    }

    // Invalidate all auth cache entries for this user's keys (including retained active keys whose team_id changed)
    let _ = affected_hashes;
    state.caches.invalidate_all_auth();
    let _ = publish_invalidation(&state.redis, &InvalidationEvent::AuthAll).await;

    let ip = extract_real_ip(&headers, state.cfg.trust_proxy_headers);
    let _ = record_audit_log(
        &state.db,
        Some(user.user_id),
        &user.email,
        "user.reassign_team",
        "user",
        Some(&target_user_id.to_string()),
        json!({ "team_id": req.team_id, "keys_affected": affected_hashes.len() }),
        Some(&ip),
    )
    .await;

    Ok(Json(json!({ "updated": true, "keys_affected": affected_hashes.len() })))
}

/// Soft-delete a user account, remove team membership, and revoke all owned API keys.
/// Safeguards: cannot delete self, and cannot delete the last active super-admin.
pub async fn delete_user(
    State(state): State<AppState>,
    user: AuthUser,
    headers: HeaderMap,
    Path(target_user_id): Path<i64>,
) -> ApiResult<Json<serde_json::Value>> {
    user.require_admin()?;
    if target_user_id == user.user_id {
        return Err(AppError::bad_request(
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

    // F-006: serialize concurrent last-admin delete checks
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
            return Err(AppError::bad_request(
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

    let revoked_keys = sqlx::query(
        "UPDATE api_keys SET status = 'disabled', deleted_at = now(), updated_at = now() WHERE user_id = $1 AND deleted_at IS NULL",
    )
    .bind(target_user_id)
    .execute(&mut *tx)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?
    .rows_affected();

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

    state.caches.invalidate_all_auth();
    let _ = publish_invalidation(&state.redis, &InvalidationEvent::AuthAll).await;

    let ip = extract_real_ip(&headers, state.cfg.trust_proxy_headers);
    let _ = record_audit_log(
        &state.db,
        Some(user.user_id),
        &user.email,
        "user.delete",
        "user",
        Some(&target_user_id.to_string()),
        json!({
            "email": target_email,
            "role": target_role,
            "revoked_key_count": revoked_keys,
        }),
        Some(&ip),
    )
    .await;

    Ok(Json(json!({
        "deleted": true,
        "revoked_key_count": revoked_keys,
    })))
}

// =============================================================================
// Global API Keys Overview & One-Click Atomic Reset
// =============================================================================

pub async fn list_all_keys(
    State(state): State<AppState>,
    user: AuthUser,
) -> ApiResult<Json<serde_json::Value>> {
    user.require_admin()?;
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
        ORDER BY k.usage_7d DESC, k.id ASC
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

pub async fn reset_key_quota(
    State(state): State<AppState>,
    user: AuthUser,
    headers: HeaderMap,
    Path(key_id): Path<i64>,
) -> ApiResult<Json<serde_json::Value>> {
    user.require_admin()?;
    // F-082: hold per-key quota write lock and flush pending async usage batch before reset
    let qlock = state.caches.quota_lock(QuotaEntityKey::ApiKey(key_id));
    let _guard = qlock.write().await;
    state.batcher.flush_now().await;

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
    let _ = publish_invalidation(&state.redis, &InvalidationEvent::AuthKey { key_hash_hex: hex_h }).await;

    let ip = extract_real_ip(&headers, state.cfg.trust_proxy_headers);
    let _ = record_audit_log(
        &state.db,
        Some(user.user_id),
        &user.email,
        "api_key.reset_quota",
        "api_key",
        Some(&key_id.to_string()),
        json!({}),
        Some(&ip),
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
               g.allow_image_generation, g.allow_alpha_search, g.allow_messages_dispatch,
               g.force_openai_fast, g.force_openai_ultrafast, g.free_openai_fast,
               g.require_oauth_only, g.policy_rev, g.created_at,
               (SELECT COUNT(*) FROM account_groups ag JOIN accounts a ON a.id = ag.account_id AND a.deleted_at IS NULL WHERE ag.group_id = g.id) AS account_count,
               COALESCE((SELECT array_agg(ag.account_id ORDER BY ag.account_id) FROM account_groups ag JOIN accounts a ON a.id = ag.account_id AND a.deleted_at IS NULL WHERE ag.group_id = g.id), ARRAY[]::BIGINT[]) AS account_ids
        FROM groups g WHERE g.deleted_at IS NULL
        ORDER BY g.sort_order ASC, g.id ASC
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
                "allow_messages_dispatch": r.get::<bool, _>("allow_messages_dispatch"),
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
    pub long_context_pricing_enabled: Option<bool>,
    pub allow_image_generation: Option<bool>,
    pub allow_alpha_search: Option<bool>,
    pub allow_messages_dispatch: Option<bool>,
    pub model_allowlist: Option<serde_json::Value>,
    pub require_oauth_only: Option<bool>,
}

fn validate_model_allowlist_value(raw: serde_json::Value) -> Result<serde_json::Value, AppError> {
    let parsed: ModelAllowlist = serde_json::from_value(raw).map_err(|e| {
        AppError::bad_request(
            "INVALID_MODEL_ALLOWLIST",
            format!("model_allowlist must be {{ enabled: bool, models: string[] }}: {e}"),
        )
    })?;
    serde_json::to_value(parsed)
        .map_err(|e| AppError::Internal(anyhow::anyhow!("Serialize model_allowlist: {e}")))
}

pub async fn create_group(
    State(state): State<AppState>,
    user: AuthUser,
    headers: HeaderMap,
    Json(req): Json<UpsertGroupReq>,
) -> ApiResult<Json<serde_json::Value>> {
    user.require_admin()?;
    let gname = req.name.trim();
    if gname.is_empty() || gname.chars().count() > 100 {
        return Err(AppError::bad_request("INVALID_GROUP_NAME", "Group name must be 1-100 characters").into());
    }
    if let Some(m) = req.rate_multiplier
        && m < Decimal::ZERO
    {
        return Err(AppError::bad_request("INVALID_MULTIPLIER", "rate_multiplier must be >= 0").into());
    }
    let validated_allowlist = match req.model_allowlist {
        Some(raw) => Some(validate_model_allowlist_value(raw)?),
        None => None,
    };
    let r = sqlx::query(
        r#"
        INSERT INTO groups (
            name, description, rate_multiplier, long_context_pricing_enabled,
            allow_image_generation, allow_alpha_search, allow_messages_dispatch,
            model_allowlist, require_oauth_only
        ) VALUES ($1, $2, COALESCE($3, 1.0), COALESCE($4, true), COALESCE($5, false), COALESCE($6, false), COALESCE($7, false), COALESCE($8, '{"enabled":false,"models":[]}'::jsonb), COALESCE($9, false))
        RETURNING id
        "#,
    )
    .bind(gname)
    .bind(req.description.trim())
    .bind(req.rate_multiplier)
    .bind(req.long_context_pricing_enabled)
    .bind(req.allow_image_generation)
    .bind(req.allow_alpha_search)
    .bind(req.allow_messages_dispatch)
    .bind(&validated_allowlist)
    .bind(req.require_oauth_only)
    .fetch_one(&state.db)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;

    let id: i64 = r.get("id");
    state.caches.invalidate_all_auth();
    state.models_l1.invalidate_all();
    let _ = publish_invalidation(&state.redis, &InvalidationEvent::AuthAll).await;
    let _ = publish_invalidation(&state.redis, &InvalidationEvent::ModelsCache).await;
    let ip = extract_real_ip(&headers, state.cfg.trust_proxy_headers);
    let _ = record_audit_log(
        &state.db,
        Some(user.user_id),
        &user.email,
        "group.create",
        "group",
        Some(&id.to_string()),
        json!({ "name": gname, "rate_multiplier": req.rate_multiplier }),
        Some(&ip),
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
    pub allow_messages_dispatch: Option<bool>,
    pub model_allowlist: Option<serde_json::Value>,
    pub require_oauth_only: Option<bool>,
    /// When present, replaces the exact set of OpenAI accounts bound to this routing group.
    pub account_ids: Option<Vec<i64>>,
}

pub async fn update_group(
    State(state): State<AppState>,
    user: AuthUser,
    headers: HeaderMap,
    Path(group_id): Path<i64>,
    Json(req): Json<UpdateGroupReq>,
) -> ApiResult<Json<serde_json::Value>> {
    user.require_admin()?;
    let mut tx = state
        .db
        .begin()
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    let cur = sqlx::query(
        r#"
        SELECT name, description, status, rate_multiplier, rpm_limit,
               long_context_pricing_enabled, allow_image_generation,
               allow_alpha_search, allow_messages_dispatch, model_allowlist, require_oauth_only
        FROM groups
        WHERE id = $1 AND deleted_at IS NULL
        FOR UPDATE
        "#,
    )
    .bind(group_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?
    .ok_or_else(|| AppError::not_found("GROUP_NOT_FOUND", "Group not found"))?;

    let name: String = match req.name.as_deref().map(str::trim) {
        Some(n) if !n.is_empty() && n.chars().count() <= 100 => n.to_string(),
        Some(_) => {
            return Err(AppError::bad_request("INVALID_GROUP_NAME", "Group name must be 1-100 characters").into());
        }
        None => cur.get("name"),
    };
    let description: String = req
        .description
        .as_deref()
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|| cur.get("description"));
    let status: String = match req.status.as_deref() {
        Some(s @ ("active" | "disabled")) => s.to_string(),
        Some(_) => {
            return Err(AppError::bad_request("INVALID_STATUS", "status must be active or disabled").into());
        }
        None => cur.get("status"),
    };
    let rate_multiplier: Decimal = match req.rate_multiplier {
        Some(m) if m >= Decimal::ZERO => m,
        Some(_) => {
            return Err(AppError::bad_request("INVALID_MULTIPLIER", "rate_multiplier must be >= 0").into());
        }
        None => cur.get("rate_multiplier"),
    };
    let rpm_limit: Option<i32> = match req.rpm_limit {
        Some(Some(v)) if v > 0 => Some(v),
        Some(_) => None,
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
    let allow_msg: bool = req
        .allow_messages_dispatch
        .unwrap_or_else(|| cur.get("allow_messages_dispatch"));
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
            allow_messages_dispatch = $10,
            model_allowlist = $11,
            require_oauth_only = $12,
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
    .bind(allow_msg)
    .bind(&model_allowlist)
    .bind(req_oauth)
    .execute(&mut *tx)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;

    if let Some(account_ids) = &req.account_ids {
        sqlx::query("DELETE FROM account_groups WHERE group_id = $1")
            .bind(group_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| AppError::Database(e.to_string()))?;
        for aid in account_ids {
            sqlx::query(
                r#"
                INSERT INTO account_groups (account_id, group_id)
                SELECT id, $2 FROM accounts WHERE id = $1 AND deleted_at IS NULL
                ON CONFLICT DO NOTHING
                "#,
            )
            .bind(*aid)
            .bind(group_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| AppError::Database(e.to_string()))?;
        }
    }

    tx.commit()
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    state.reload_scheduler_snapshot().await;
    state.caches.invalidate_all_auth();
    state.models_l1.invalidate_all();
    let _ = publish_invalidation(&state.redis, &InvalidationEvent::Scheduler).await;
    let _ = publish_invalidation(&state.redis, &InvalidationEvent::AuthAll).await;
    let _ = publish_invalidation(&state.redis, &InvalidationEvent::ModelsCache).await;

    let ip = extract_real_ip(&headers, state.cfg.trust_proxy_headers);
    let _ = record_audit_log(
        &state.db,
        Some(user.user_id),
        &user.email,
        "group.update",
        "group",
        Some(&group_id.to_string()),
        json!({
            "name": name,
            "status": status,
            "rate_multiplier": rate_multiplier,
            "rpm_limit": rpm_limit,
            "account_ids": req.account_ids,
        }),
        Some(&ip),
    )
    .await;

    Ok(Json(json!({ "updated": true })))
}

pub async fn delete_group(
    State(state): State<AppState>,
    user: AuthUser,
    headers: HeaderMap,
    Path(group_id): Path<i64>,
) -> ApiResult<Json<serde_json::Value>> {
    user.require_admin()?;
    let mut tx = state
        .db
        .begin()
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    let res = sqlx::query("UPDATE groups SET deleted_at = now(), status = 'disabled', updated_at = now() WHERE id = $1 AND deleted_at IS NULL")
        .bind(group_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;
    if res.rows_affected() == 0 {
        return Err(AppError::not_found("GROUP_NOT_FOUND", "Group not found").into());
    }
    // Disable active API keys bound to this deleted group so no ghost active keys remain
    sqlx::query(
        "UPDATE api_keys SET status = 'disabled', updated_at = now() WHERE group_id = $1 AND deleted_at IS NULL AND status = 'active'",
    )
    .bind(group_id)
    .execute(&mut *tx)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;
    // Cascade-clean join tables and dangling team default_group_id so zero ghost group badges remain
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

    state.reload_scheduler_snapshot().await;
    state.caches.invalidate_all_auth();
    state.models_l1.invalidate_all();
    let _ = publish_invalidation(&state.redis, &InvalidationEvent::Scheduler).await;
    let _ = publish_invalidation(&state.redis, &InvalidationEvent::AuthAll).await;
    let _ = publish_invalidation(&state.redis, &InvalidationEvent::ModelsCache).await;
    let ip = extract_real_ip(&headers, state.cfg.trust_proxy_headers);
    let _ = record_audit_log(
        &state.db,
        Some(user.user_id),
        &user.email,
        "group.delete",
        "group",
        Some(&group_id.to_string()),
        json!({ "group_id": group_id }),
        Some(&ip),
    )
    .await;
    Ok(Json(json!({ "deleted": true })))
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
    Json(req): Json<SimulateSchedulerReq>,
) -> ApiResult<Json<serde_json::Value>> {
    user.require_admin()?;
    let settings = state.settings.load();
    let cfg = req.scheduler.as_ref().unwrap_or(&settings.scheduler);
    let snap = state.snapshots.load();
    let ids: Vec<i64> = snap
        .by_group
        .get(&req.group_id)
        .map(|l| l.iter().map(|a| a.id).collect())
        .unwrap_or_default();
    let conc_map = get_account_concurrency_batch(&state.redis, &ids, Utc::now().timestamp())
        .await
        .unwrap_or_default();
    let preview = state
        .scheduler
        .preview_group_probabilities(req.group_id, &conc_map, cfg, &settings.quota_auto_pause);
    Ok(Json(json!({
        "group_id": req.group_id,
        "weights": cfg,
        "accounts": preview,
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
        SELECT p.id, p.name, p.protocol, p.host, p.port, p.username, p.status,
               p.max_accounts,
               p.expires_at, p.expiry_warn_days, p.fallback_mode, p.backup_proxy_id,
               p.last_exit_ip, p.last_geo, p.last_latency_ms, p.last_quality_grade,
               p.last_quality_score, p.last_checked_at, p.created_at,
               (SELECT COUNT(*) FROM accounts a WHERE a.proxy_id = p.id AND a.deleted_at IS NULL) AS account_count
        FROM proxies p WHERE p.deleted_at IS NULL
        ORDER BY p.id ASC
        "#,
    )
    .fetch_all(&state.db)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;

    let items: Vec<serde_json::Value> = rows
        .into_iter()
        .map(|r| {
            let acc_cnt: i64 = r.get("account_count");
            let max_acc: i32 = r.get("max_accounts");
            json!({
                "id": r.get::<i64, _>("id"),
                "name": r.get::<String, _>("name"),
                "protocol": r.get::<String, _>("protocol"),
                "host": r.get::<String, _>("host"),
                "port": r.get::<i32, _>("port"),
                "username": r.get::<Option<String>, _>("username"),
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
    #[serde(default, deserialize_with = "deserialize_some")]
    pub username: Option<Option<String>>,
    pub password: Option<String>,
    pub clear_password: Option<bool>,
    pub max_accounts: Option<i32>,
}

fn default_proto() -> String {
    "http".to_string()
}
fn default_fallback() -> String {
    "none".to_string()
}

fn is_forbidden_proxy_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            let oct = v4.octets();
            let is_this_net = oct[0] == 0; // 0.0.0.0/8 (RFC 1122)
            let is_cgnat = oct[0] == 100 && (oct[1] & 0xc0) == 64; // 100.64.0.0/10 (RFC 6598)
            let is_ietf_proto = oct[0] == 192 && oct[1] == 0 && oct[2] == 0; // 192.0.0.0/24
            let is_doc1 = oct[0] == 192 && oct[1] == 0 && oct[2] == 2; // 192.0.2.0/24
            let is_bench = oct[0] == 198 && (oct[1] & 0xfe) == 18; // 198.18.0.0/15
            let is_doc2 = oct[0] == 198 && oct[1] == 51 && oct[2] == 100; // 198.51.100.0/24
            let is_doc3 = oct[0] == 203 && oct[1] == 0 && oct[2] == 113; // 203.0.113.0/24
            let is_reserved_e = oct[0] >= 240; // 240.0.0.0/4 (reserved + broadcast)
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                || is_this_net
                || is_cgnat
                || is_ietf_proto
                || is_doc1
                || is_bench
                || is_doc2
                || is_doc3
                || is_reserved_e
        }
        std::net::IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_forbidden_proxy_ip(std::net::IpAddr::V4(v4));
            }
            let seg = v6.segments();
            // NAT64 well-known prefix 64:ff9b::/96 (RFC 6052)
            if seg[0] == 0x0064 && seg[1] == 0xff9b && seg[2] == 0 && seg[3] == 0 && seg[4] == 0 && seg[5] == 0 {
                let embedded = std::net::Ipv4Addr::new(
                    (seg[6] >> 8) as u8,
                    (seg[6] & 0xff) as u8,
                    (seg[7] >> 8) as u8,
                    (seg[7] & 0xff) as u8,
                );
                return is_forbidden_proxy_ip(std::net::IpAddr::V4(embedded));
            }
            // Deprecated IPv4-compatible ::/96 (excluding :: and ::1 already caught below)
            let is_v4_compat = seg[0..6].iter().all(|&s| s == 0);
            // 6to4 2002::/16 (embeds IPv4 in seg[1..=2])
            let is_6to4 = seg[0] == 0x2002;
            // Documentation 2001:db8::/32
            let is_doc_v6 = seg[0] == 0x2001 && seg[1] == 0x0db8;
            // Teredo 2001::/32
            let is_teredo = seg[0] == 0x2001 && seg[1] == 0x0000;
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (seg[0] & 0xfe00) == 0xfc00 // ULA fc00::/7
                || (seg[0] & 0xffc0) == 0xfe80 // link-local fe80::/10
                || is_v4_compat
                || is_6to4
                || is_doc_v6
                || is_teredo
        }
    }
}

/// Reject loopback, private RFC1918, CGNAT, link-local, special/reserved IPv4/IPv6 ranges,
/// internal hostnames, and DNS names resolving to any non-public IP range to prevent SSRF (F-010).
/// Returns the first validated public IP so callers like `probe_proxy` can connect directly
/// without DNS rebinding TOCTOU.
async fn validate_proxy_host_ssrf(host: &str, port: u16) -> Result<std::net::IpAddr, AppError> {
    let h = host
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if h.is_empty()
        || h == "localhost"
        || h.ends_with(".localhost")
        || h.ends_with(".local")
        || h.ends_with(".internal")
        || h == "metadata.google.internal"
    {
        return Err(AppError::bad_request(
            "FORBIDDEN_PROXY_HOST",
            "Proxy host cannot point to loopback or internal metadata addresses",
        ));
    }
    if let Ok(ip) = h.parse::<std::net::IpAddr>() {
        if is_forbidden_proxy_ip(ip) {
            return Err(AppError::bad_request(
                "FORBIDDEN_PROXY_HOST",
                "Proxy host cannot point to private, loopback, CGNAT, reserved, or link-local IP ranges",
            ));
        }
        return Ok(ip);
    }
    // Single-label hostnames (e.g. "redis", "postgres") are internal container/LAN services
    if !h.contains('.') {
        return Err(AppError::bad_request(
            "FORBIDDEN_PROXY_HOST",
            "Proxy host must be a public IP address or fully-qualified domain name",
        ));
    }
    let resolved = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        tokio::net::lookup_host((h.as_str(), port)),
    )
    .await
    .map_err(|_| {
        AppError::bad_request("PROXY_HOST_DNS_TIMEOUT", "Proxy host DNS resolution timed out")
    })?
    .map_err(|_| {
        AppError::bad_request(
            "PROXY_HOST_UNRESOLVABLE",
            "Proxy host domain could not be resolved",
        )
    })?;
    let mut first_public: Option<std::net::IpAddr> = None;
    for addr in resolved {
        let ip = addr.ip();
        if is_forbidden_proxy_ip(ip) {
            return Err(AppError::bad_request(
                "FORBIDDEN_PROXY_HOST",
                "Proxy host domain resolves to a private, loopback, reserved, or link-local IP address",
            ));
        }
        if first_public.is_none() {
            first_public = Some(ip);
        }
    }
    first_public.ok_or_else(|| {
        AppError::bad_request(
            "PROXY_HOST_UNRESOLVABLE",
            "Proxy host domain returned no IP addresses",
        )
    })
}

pub async fn create_proxy(
    State(state): State<AppState>,
    user: AuthUser,
    headers: HeaderMap,
    Json(req): Json<CreateProxyReq>,
) -> ApiResult<Json<serde_json::Value>> {
    user.require_admin()?;
    let name = req.name.trim();
    if name.is_empty() || name.chars().count() > 100 {
        return Err(AppError::bad_request(
            "INVALID_PROXY_NAME",
            "Proxy name must be 1-100 characters",
        )
        .into());
    }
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
    let fallback_mode = match req.fallback_mode.trim() {
        m @ ("none" | "backup_proxy" | "direct") => m,
        _ => {
            return Err(AppError::bad_request(
                "INVALID_FALLBACK_MODE",
                "fallback_mode must be none, backup_proxy, or direct",
            )
            .into());
        }
    };
    if !(1..=65535).contains(&req.port) {
        return Err(AppError::bad_request(
            "INVALID_PROXY_PORT",
            "Proxy port must be between 1 and 65535",
        )
        .into());
    }
    if let Some(backup_id) = req.backup_proxy_id {
        let exists: Option<(i64,)> =
            sqlx::query_as("SELECT id FROM proxies WHERE id = $1 AND deleted_at IS NULL")
                .bind(backup_id)
                .fetch_optional(&state.db)
                .await
                .map_err(|e| AppError::Database(e.to_string()))?;
        if exists.is_none() {
            return Err(AppError::bad_request(
                "BACKUP_PROXY_NOT_FOUND",
                "backup_proxy_id does not exist or has been deleted",
            )
            .into());
        }
    }
    validate_proxy_host_ssrf(&req.host, req.port as u16).await?;
    let pw_enc = match req.password.as_deref().filter(|s| !s.is_empty()) {
        Some(p) => Some(encrypt_secret(&state.aes_key, p)?),
        None => None,
    };
    let max_accounts = req.max_accounts.unwrap_or(5).clamp(1, 100);
    let r = sqlx::query(
        r#"
        INSERT INTO proxies (name, protocol, host, port, username, password_encrypted, max_accounts, expires_at, fallback_mode, backup_proxy_id)
        VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
        RETURNING id
        "#,
    )
    .bind(name)
    .bind(protocol)
    .bind(req.host.trim())
    .bind(req.port)
    .bind(&req.username)
    .bind(&pw_enc)
    .bind(max_accounts)
    .bind(req.expires_at)
    .bind(fallback_mode)
    .bind(req.backup_proxy_id)
    .fetch_one(&state.db)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;

    let id: i64 = r.get("id");
    state.reload_scheduler_snapshot().await;
    let _ = publish_invalidation(&state.redis, &InvalidationEvent::Scheduler).await;
    let ip = extract_real_ip(&headers, state.cfg.trust_proxy_headers);
    let _ = record_audit_log(
        &state.db,
        Some(user.user_id),
        &user.email,
        "proxy.create",
        "proxy",
        Some(&id.to_string()),
        json!({ "name": name, "protocol": protocol, "host": req.host.trim(), "port": req.port, "max_accounts": max_accounts }),
        Some(&ip),
    )
    .await;
    Ok(Json(json!({ "id": id })))
}

pub async fn update_proxy(
    State(state): State<AppState>,
    user: AuthUser,
    headers: HeaderMap,
    Path(proxy_id): Path<i64>,
    Json(req): Json<UpdateProxyReq>,
) -> ApiResult<Json<serde_json::Value>> {
    user.require_admin()?;
    let cur = sqlx::query(
        r#"
        SELECT name, protocol, host, port, username, password_encrypted, max_accounts
        FROM proxies
        WHERE id = $1 AND deleted_at IS NULL
        "#,
    )
    .bind(proxy_id)
    .fetch_optional(&state.db)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?
    .ok_or_else(|| AppError::not_found("PROXY_NOT_FOUND", "Proxy not found"))?;

    let name = req
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| cur.get("name"));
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
    let host = req
        .host
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| cur.get("host"));
    let port = match req.port {
        Some(p) if (1..=65535).contains(&p) => p,
        Some(_) => {
            return Err(AppError::bad_request(
                "INVALID_PROXY_PORT",
                "Proxy port must be between 1 and 65535",
            )
            .into());
        }
        None => cur.get("port"),
    };
    validate_proxy_host_ssrf(&host, port as u16).await?;
    let username: Option<String> = match req.username {
        Some(v) => v.and_then(|s| {
            let t = s.trim();
            if t.is_empty() { None } else { Some(t.to_string()) }
        }),
        None => cur.get("username"),
    };
    let pw_enc: Option<String> = if req.clear_password.unwrap_or(false) {
        None
    } else if let Some(p) = req.password.as_deref().filter(|s| !s.is_empty()) {
        Some(encrypt_secret(&state.aes_key, p)?)
    } else {
        cur.get("password_encrypted")
    };
    let max_accounts = req
        .max_accounts
        .map(|m| m.clamp(1, 100))
        .unwrap_or_else(|| cur.get("max_accounts"));

    sqlx::query(
        r#"
        UPDATE proxies SET
            name = $2,
            protocol = $3,
            host = $4,
            port = $5,
            username = $6,
            password_encrypted = $7,
            max_accounts = $8,
            updated_at = now()
        WHERE id = $1 AND deleted_at IS NULL
        "#,
    )
    .bind(proxy_id)
    .bind(&name)
    .bind(&protocol)
    .bind(&host)
    .bind(port)
    .bind(&username)
    .bind(&pw_enc)
    .bind(max_accounts)
    .execute(&state.db)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;

    state.http_pool.evict_proxy(proxy_id);
    state.ws_pool.evict_proxy(proxy_id);
    state.reload_scheduler_snapshot().await;
    let _ = publish_invalidation(&state.redis, &InvalidationEvent::Scheduler).await;

    let ip = extract_real_ip(&headers, state.cfg.trust_proxy_headers);
    let _ = record_audit_log(
        &state.db,
        Some(user.user_id),
        &user.email,
        "proxy.update",
        "proxy",
        Some(&proxy_id.to_string()),
        json!({ "name": name, "protocol": protocol, "host": host, "port": port, "max_accounts": max_accounts }),
        Some(&ip),
    )
    .await;

    Ok(Json(json!({ "updated": true })))
}

/// Probe proxy exit IP quality profile: real exit IP, geo/ASN/ISP, Residential vs DC/Proxy signals,
/// OpenAI edge reachability & RTT latency (#7639), persisted into `proxies.last_*` columns.
pub async fn probe_proxy(
    State(state): State<AppState>,
    user: AuthUser,
    headers: HeaderMap,
    Path(proxy_id): Path<i64>,
) -> ApiResult<Json<serde_json::Value>> {
    user.require_admin()?;
    let client_ip = extract_real_ip(&headers, state.cfg.trust_proxy_headers);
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
    let resolved_ip = validate_proxy_host_ssrf(&proxy.host, proxy.port as u16).await?;

    // F-010: pin validated IP directly in the probe proxy URL to eliminate DNS rebinding TOCTOU
    let mut pinned_proxy = (*proxy).clone();
    pinned_proxy.host = match resolved_ip {
        std::net::IpAddr::V6(v6) => format!("[{v6}]"),
        std::net::IpAddr::V4(v4) => v4.to_string(),
    };
    let proxy_url = pinned_proxy.to_proxy_url();
    let wreq_proxy = wreq::Proxy::all(&proxy_url)
        .map_err(|e| AppError::bad_request("INVALID_PROXY_URL", format!("Invalid proxy URL: {e}")))?;
    let client = wreq::Client::builder()
        .proxy(wreq_proxy)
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

    // Primary HTTPS IP intelligence probe (ipwho.is over TLS)
    if let Ok(resp) = client.get("https://ipwho.is/").send().await
        && resp.status().is_success()
        && let Ok(v) = resp.json::<serde_json::Value>().await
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

    // Fallback to HTTPS ipapi.co if ipwho.is unavailable (no plaintext HTTP fallback)
    if !probe_ok {
        let fb_start = std::time::Instant::now();
        if let Ok(resp) = client.get("https://ipapi.co/json/").send().await
            && resp.status().is_success()
            && let Ok(v) = resp.json::<serde_json::Value>().await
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

    // Lightweight OpenAI edge reachability check
    let oai_start = std::time::Instant::now();
    let openai_reachable = match tokio::time::timeout(
        std::time::Duration::from_secs(6),
        client.head("https://chatgpt.com/robots.txt").send(),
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
    headers: HeaderMap,
    Path(proxy_id): Path<i64>,
) -> ApiResult<Json<serde_json::Value>> {
    user.require_admin()?;
    let (bound_cnt,): (i64,) = sqlx::query_as(
        "SELECT COUNT(*) FROM accounts WHERE proxy_id = $1 AND deleted_at IS NULL",
    )
    .bind(proxy_id)
    .fetch_one(&state.db)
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
    .fetch_one(&state.db)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;
    if backup_refs > 0 {
        return Err(AppError::conflict(
            "PROXY_REFERENCED_AS_BACKUP",
            format!("仍有 {backup_refs} 个代理将其设为备用代理，请先解除引用后再删除"),
        )
        .into());
    }
    let res = sqlx::query(
        "UPDATE proxies SET deleted_at = now(), status = 'disabled', updated_at = now() WHERE id = $1 AND deleted_at IS NULL",
    )
    .bind(proxy_id)
    .execute(&state.db)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;
    if res.rows_affected() == 0 {
        return Err(AppError::not_found("PROXY_NOT_FOUND", "Proxy not found").into());
    }
    state.http_pool.evict_proxy(proxy_id);
    state.ws_pool.evict_proxy(proxy_id);
    state.reload_scheduler_snapshot().await;
    let _ = publish_invalidation(&state.redis, &InvalidationEvent::Scheduler).await;
    let ip = extract_real_ip(&headers, state.cfg.trust_proxy_headers);
    let _ = record_audit_log(
        &state.db,
        Some(user.user_id),
        &user.email,
        "proxy.delete",
        "proxy",
        Some(&proxy_id.to_string()),
        json!({ "proxy_id": proxy_id }),
        Some(&ip),
    )
    .await;
    Ok(Json(json!({ "deleted": true })))
}

// =============================================================================
// OpenAI Accounts + OAuth PKCE + Proxy Binding Safety Lock
// =============================================================================

pub async fn list_accounts(
    State(state): State<AppState>,
    user: AuthUser,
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

    // Cached (20s TTL) bounded 90-day local relay tokens per account, fetched in parallel with Redis concurrency
    let usage_fut = async {
        if let Some(cached) = state.account_usage_l1.get(&()) {
            return cached;
        }
        let usage_res = sqlx::query(
            r#"
            SELECT account_id,
                   COUNT(*) AS requests,
                   COALESCE(SUM(total_tokens), 0)::bigint AS total_tokens,
                   COALESCE(SUM(input_tokens + output_tokens), 0)::bigint AS real_tokens,
                   COALESCE(SUM(cache_read_tokens), 0)::bigint AS cache_read_tokens,
                   COALESCE(SUM(total_cost), 0) AS total_cost
            FROM usage_logs
            WHERE created_at >= now() - interval '90 days'
            GROUP BY account_id
            "#,
        )
        .fetch_all(&state.db)
        .await;

        match usage_res {
            Ok(usage_rows) => {
                let mut map: HashMap<i64, serde_json::Value> =
                    HashMap::with_capacity(usage_rows.len());
                for r in usage_rows {
                    let aid: i64 = r.get("account_id");
                    map.insert(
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
                let arc_map = Arc::new(map);
                state.account_usage_l1.insert((), arc_map.clone());
                arc_map
            }
            Err(e) => {
                tracing::warn!("Failed to aggregate account usage summary: {e}");
                Arc::new(HashMap::new())
            }
        }
    };

    let (conc_map, usage_map) = tokio::join!(conc_fut, usage_fut);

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
        let eff_thr_5h = raw_thr_5h.unwrap_or(settings.quota_auto_pause.default_threshold_5h);
        let eff_thr_7d = raw_thr_7d.unwrap_or(settings.quota_auto_pause.default_threshold_7d);
        let raw_fp_mode = a
            .extra
            .get(CODEX_FINGERPRINT_MODE_KEY)
            .and_then(|v| v.as_str())
            .and_then(|s| CodexFingerprintMode::parse(Some(s)))
            .map(CodexFingerprintMode::as_str);
        let eff_fp_mode = effective_fingerprint_mode(a, &settings.codex_client.default_fingerprint_mode).as_str();
        let health = state.ewma.get(a.id);
        let eff_conc = health.effective_concurrency(a.concurrency, settings.scheduler.adaptive_concurrency_enabled);
        let oauth_email = a.credentials.get("email").and_then(|v| v.as_str());

        let dto = json!({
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
            "priority": a.priority,
            "concurrency_active": conc_map.get(&a.id).copied().unwrap_or(0),
            "concurrency": a.concurrency,
            "effective_concurrency": eff_conc,
            "health_metrics": {
                "rpm_1m": health.rpm_1m,
                "ttft_ms": health.ttft_ms.round() as i64,
                "error_rate": (health.error_rate * 1000.0).round() / 1000.0,
                "samples": health.samples,
                "overload_count": health.overload_count,
                "overload_streak": health.overload_streak,
                "effective_concurrency": eff_conc,
            },
            "rate_multiplier": a.rate_multiplier,
            "proxy_id": a.proxy_id,
            "proxy_name": proxy_name,
            "group_ids": a.group_ids,
            "expires_at": a.expires_at,
            "auto_pause_on_expired": a.auto_pause_on_expired,
            "error_message": a.error_message,
            "local_usage": usage_map.get(&a.id).cloned().unwrap_or_else(|| json!({
                "requests": 0, "total_tokens": 0, "real_tokens": 0, "cache_read_tokens": 0, "total_cost": "0"
            })),
        });
        items.push((sort_tier, u7_sort, a.name.clone(), dto));
    }

    // Exact 3-tier panel sorting: tier ASC -> 7d usage DESC -> name ASC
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
    2
}
fn default_acc_conc() -> i32 {
    3
}

pub async fn create_account(
    State(state): State<AppState>,
    user: AuthUser,
    headers: HeaderMap,
    Json(req): Json<CreateAccountReq>,
) -> ApiResult<Json<serde_json::Value>> {
    user.require_admin()?;
    let acc_name = req.name.trim();
    if acc_name.is_empty() || acc_name.chars().count() > 100 {
        return Err(AppError::bad_request(
            "INVALID_ACCOUNT_NAME",
            "Account name must be 1-100 characters",
        )
        .into());
    }
    if let Some(pid) = req.proxy_id {
        let exists: Option<(i64,)> =
            sqlx::query_as("SELECT id FROM proxies WHERE id = $1 AND deleted_at IS NULL")
                .bind(pid)
                .fetch_optional(&state.db)
                .await
                .map_err(|e| AppError::Database(e.to_string()))?;
        if exists.is_none() {
            return Err(AppError::bad_request(
                "PROXY_NOT_FOUND",
                "Target proxy does not exist or has been deleted",
            )
            .into());
        }
    }
    let creds_str = serde_json::to_string(&req.credentials)
        .map_err(|e| AppError::bad_request("INVALID_CREDENTIALS", e.to_string()))?;
    let creds_enc = encrypt_secret(&state.aes_key, &creds_str)?;

    // Auto-sync subscription_expires_at into expires_at if present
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

    let mut extra = if req.extra.is_object() {
        req.extra.clone()
    } else {
        json!({})
    };
    if let Some(obj) = extra.as_object_mut()
        && req.codex_cli_only
    {
        obj.insert("codex_cli_only".into(), json!(true));
    }

    let r = sqlx::query(
        r#"
        INSERT INTO accounts (
            name, auth_type, credentials_encrypted, extra, proxy_id,
            priority, concurrency, expires_at, auto_pause_on_expired
        ) VALUES ($1, $2, $3, COALESCE($4, '{}'::jsonb), $5, $6, $7, $8, TRUE)
        RETURNING id
        "#,
    )
    .bind(acc_name)
    .bind(AccountAuthType::from_db(&req.auth_type).as_str())
    .bind(&creds_enc)
    .bind(&extra)
    .bind(req.proxy_id)
    .bind(req.priority.clamp(1, 100))
    .bind(req.concurrency.clamp(1, 500))
    .bind(synced_expires)
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;

    let account_id: i64 = r.get("id");
    for gid in &req.group_ids {
        sqlx::query(
            "INSERT INTO account_groups (account_id, group_id) SELECT $1, id FROM groups WHERE id = $2 AND deleted_at IS NULL ON CONFLICT DO NOTHING",
        )
        .bind(account_id)
        .bind(*gid)
        .execute(&mut *tx)
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;
    }

    tx.commit()
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    state.reload_scheduler_snapshot().await;
    state.models_l1.invalidate_all();
    let _ = publish_invalidation(&state.redis, &InvalidationEvent::Scheduler).await;
    let _ = publish_invalidation(&state.redis, &InvalidationEvent::ModelsCache).await;

    let ip = extract_real_ip(&headers, state.cfg.trust_proxy_headers);
    let _ = record_audit_log(
        &state.db,
        Some(user.user_id),
        &user.email,
        "account.create",
        "account",
        Some(&account_id.to_string()),
        json!({ "name": acc_name, "auth_type": req.auth_type, "proxy_id": req.proxy_id }),
        Some(&ip),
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
    /// Present when caller intends to change `proxy_id` (`Some(None)` clears proxy; `Some(Some(id))` sets it)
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
}

pub async fn update_account(
    State(state): State<AppState>,
    user: AuthUser,
    headers: HeaderMap,
    Path(account_id): Path<i64>,
    Json(req): Json<UpdateAccountReq>,
) -> ApiResult<Json<serde_json::Value>> {
    user.require_admin()?;

    if let Some(ref st) = req.status
        && !matches!(st.as_str(), "active" | "disabled" | "error")
    {
        return Err(AppError::bad_request(
            "INVALID_STATUS",
            "Account status must be active, disabled, or error",
        )
        .into());
    }
    if let Some(m) = req.rate_multiplier
        && m < Decimal::ZERO
    {
        return Err(AppError::bad_request("INVALID_MULTIPLIER", "rate_multiplier must be >= 0").into());
    }

    let mut tx = state
        .db
        .begin()
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    let existing = sqlx::query(
        "SELECT proxy_id, extra FROM accounts WHERE id = $1 AND deleted_at IS NULL FOR UPDATE",
    )
    .bind(account_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?
    .ok_or_else(|| AppError::not_found("ACCOUNT_NOT_FOUND", "Account not found"))?;
    let current_proxy: Option<i64> = existing.get("proxy_id");
    let mut next_extra: serde_json::Value = existing
        .get::<Option<serde_json::Value>, _>("extra")
        .unwrap_or_else(|| json!({}));
    if !next_extra.is_object() {
        next_extra = json!({});
    }
    if let Some(obj) = next_extra.as_object_mut() {
        if let Some(flag) = req.codex_cli_only {
            obj.insert("codex_cli_only".into(), json!(flag));
        }
        if let Some(t5) = req.auto_pause_5h_threshold {
            match t5 {
                Some(v) => {
                    obj.insert("auto_pause_5h_threshold".into(), json!(v.clamp(0.0, 100.0)));
                }
                None => {
                    obj.remove("auto_pause_5h_threshold");
                }
            }
        }
        if let Some(t7) = req.auto_pause_7d_threshold {
            match t7 {
                Some(v) => {
                    obj.insert("auto_pause_7d_threshold".into(), json!(v.clamp(0.0, 100.0)));
                }
                None => {
                    obj.remove("auto_pause_7d_threshold");
                }
            }
        }
        if let Some(fp_mode_opt) = req.codex_fingerprint_mode {
            match fp_mode_opt {
                Some(raw_mode) => {
                    let parsed = CodexFingerprintMode::parse(Some(&raw_mode)).ok_or_else(|| {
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
                let exists: Option<(i64,)> =
                    sqlx::query_as("SELECT id FROM proxies WHERE id = $1 AND deleted_at IS NULL")
                        .bind(pid)
                        .fetch_optional(&mut *tx)
                        .await
                        .map_err(|e| AppError::Database(e.to_string()))?;
                if exists.is_none() {
                    return Err(AppError::bad_request(
                        "PROXY_NOT_FOUND",
                        "Target proxy does not exist or has been deleted",
                    )
                    .into());
                }
            }
            proxy_changed = true;
            target_proxy
        }
        _ => current_proxy,
    };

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
            updated_at = now()
        WHERE id = $1 AND deleted_at IS NULL
        "#,
    )
    .bind(account_id)
    .bind(req.name.as_deref().map(str::trim).filter(|s| !s.is_empty()))
    .bind(req.priority.map(|p| p.clamp(1, 100)))
    .bind(req.concurrency.map(|c| c.clamp(1, 500)))
    .bind(req.rate_multiplier)
    .bind(req.schedulable)
    .bind(&req.status)
    .bind(next_proxy)
    .bind(&next_extra)
    .execute(&mut *tx)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;

    if let Some(gids) = &req.group_ids {
        sqlx::query("DELETE FROM account_groups WHERE account_id = $1")
            .bind(account_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| AppError::Database(e.to_string()))?;
        for gid in gids {
            sqlx::query(
                "INSERT INTO account_groups (account_id, group_id) SELECT $1, id FROM groups WHERE id = $2 AND deleted_at IS NULL ON CONFLICT DO NOTHING",
            )
            .bind(account_id)
            .bind(*gid)
            .execute(&mut *tx)
            .await
            .map_err(|e| AppError::Database(e.to_string()))?;
        }
    }

    tx.commit()
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    if proxy_changed {
        state.http_pool.evict_account(account_id);
        state.ws_pool.evict_account(account_id);
    }
    state.reload_scheduler_snapshot().await;
    state.models_l1.invalidate_all();
    let _ = publish_invalidation(&state.redis, &InvalidationEvent::Scheduler).await;
    let _ = publish_invalidation(&state.redis, &InvalidationEvent::ModelsCache).await;

    let ip = extract_real_ip(&headers, state.cfg.trust_proxy_headers);
    let _ = record_audit_log(
        &state.db,
        Some(user.user_id),
        &user.email,
        "account.update",
        "account",
        Some(&account_id.to_string()),
        json!({ "proxy_changed": proxy_changed, "prev_proxy": current_proxy, "next_proxy": next_proxy, "schedulable": req.schedulable }),
        Some(&ip),
    )
    .await;

    Ok(Json(json!({ "updated": true })))
}

/// Reset account runtime errors, rate-limit, overload & temp cooldown, restoring active schedulable state.
pub async fn reset_account_status(
    State(state): State<AppState>,
    user: AuthUser,
    headers: HeaderMap,
    Path(account_id): Path<i64>,
) -> ApiResult<Json<serde_json::Value>> {
    user.require_admin()?;
    let res = sqlx::query(
        r#"
        UPDATE accounts SET
            status = 'active',
            schedulable = TRUE,
            error_message = NULL,
            rate_limit_reset_at = NULL,
            overload_until = NULL,
            temp_unschedulable_until = NULL,
            temp_unschedulable_reason = NULL,
            updated_at = now()
        WHERE id = $1 AND deleted_at IS NULL
        "#,
    )
    .bind(account_id)
    .execute(&state.db)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;

    if res.rows_affected() == 0 {
        return Err(AppError::not_found("ACCOUNT_NOT_FOUND", "Account not found").into());
    }

    state.ewma.reset_account(account_id);
    state.reload_scheduler_snapshot().await;
    state.models_l1.invalidate_all();
    let _ = publish_invalidation(&state.redis, &InvalidationEvent::EwmaReset { account_id }).await;
    let _ = publish_invalidation(&state.redis, &InvalidationEvent::Scheduler).await;
    let _ = publish_invalidation(&state.redis, &InvalidationEvent::ModelsCache).await;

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

    let ip = extract_real_ip(&headers, state.cfg.trust_proxy_headers);
    let _ = record_audit_log(
        &state.db,
        Some(user.user_id),
        &user.email,
        "account.reset_status",
        "account",
        Some(&account_id.to_string()),
        json!({ "account_id": account_id, "quota_paused": still_quota_paused }),
        Some(&ip),
    )
    .await;

    Ok(Json(json!({ "reset": true, "quota_paused": still_quota_paused })))
}

pub async fn delete_account(
    State(state): State<AppState>,
    user: AuthUser,
    headers: HeaderMap,
    Path(account_id): Path<i64>,
) -> ApiResult<Json<serde_json::Value>> {
    user.require_admin()?;
    let res = sqlx::query(
        "UPDATE accounts SET deleted_at = now(), schedulable = FALSE, status = 'disabled', updated_at = now() WHERE id = $1 AND deleted_at IS NULL",
    )
    .bind(account_id)
    .execute(&state.db)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;
    if res.rows_affected() == 0 {
        return Err(AppError::not_found("ACCOUNT_NOT_FOUND", "Account not found").into());
    }
    state.http_pool.evict_account(account_id);
    state.ws_pool.evict_account(account_id);
    state.reload_scheduler_snapshot().await;
    state.models_l1.invalidate_all();
    let _ = publish_invalidation(&state.redis, &InvalidationEvent::Scheduler).await;
    let _ = publish_invalidation(&state.redis, &InvalidationEvent::ModelsCache).await;
    let ip = extract_real_ip(&headers, state.cfg.trust_proxy_headers);
    let _ = record_audit_log(
        &state.db,
        Some(user.user_id),
        &user.email,
        "account.delete",
        "account",
        Some(&account_id.to_string()),
        json!({ "account_id": account_id }),
        Some(&ip),
    )
    .await;
    Ok(Json(json!({ "deleted": true })))
}

/// Generate PKCE OAuth authorization URL for onboarding a ChatGPT OAuth subscription account.
pub async fn openai_oauth_url(
    State(state): State<AppState>,
    user: AuthUser,
) -> ApiResult<Json<serde_json::Value>> {
    user.require_admin()?;
    let challenge = generate_pkce_auth_url(None);
    state.oauth_states.insert(
        challenge.state.clone(),
        (challenge.code_verifier.clone(), challenge.redirect_uri.clone()),
    );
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
    headers: HeaderMap,
    Json(req): Json<OAuthExchangeReq>,
) -> ApiResult<Json<serde_json::Value>> {
    user.require_admin()?;
    let acc_name = req.name.trim();
    if acc_name.is_empty() || acc_name.chars().count() > 100 {
        return Err(AppError::bad_request(
            "INVALID_ACCOUNT_NAME",
            "Account name must be 1-100 characters",
        )
        .into());
    }
    if let Some(pid) = req.proxy_id {
        let exists: Option<(i64,)> =
            sqlx::query_as("SELECT id FROM proxies WHERE id = $1 AND deleted_at IS NULL")
                .bind(pid)
                .fetch_optional(&state.db)
                .await
                .map_err(|e| AppError::Database(e.to_string()))?;
        if exists.is_none() {
            return Err(AppError::bad_request(
                "PROXY_NOT_FOUND",
                "Target proxy does not exist or has been deleted",
            )
            .into());
        }
    }
    let (verifier, redirect_uri) = state
        .oauth_states
        .remove(&req.state)
        .ok_or_else(|| AppError::bad_request("INVALID_OAUTH_STATE", "OAuth state expired or invalid"))?;

    let snap = state.snapshots.load();
    let proxy = req.proxy_id.and_then(|pid| snap.proxies.get(&pid).cloned());
    let tok = exchange_oauth_code(
        &state.http_pool,
        0,
        proxy.as_deref(),
        req.code.trim(),
        &verifier,
        &redirect_uri,
    )
    .await?;

    let claims = tok
        .id_token
        .as_deref()
        .map(parse_id_token_claims)
        .unwrap_or_default();
    let (sub_plan, sub_exp) = fetch_subscription_expiry(
        &state.http_pool,
        0,
        proxy.as_deref(),
        &tok.access_token,
        claims.chatgpt_account_id.as_deref(),
    )
    .await
    .unwrap_or((None, None));

    let plan_type = sub_plan.or(claims.plan_type).unwrap_or_else(|| "pro".into());
    let token_exp = Utc::now() + Duration::seconds(tok.expires_in.unwrap_or(3600));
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
    let creds_enc = encrypt_secret(&state.aes_key, &creds.to_string())?;

    let initial_extra = json!({
        CODEX_FINGERPRINT_SEED_KEY: generate_fingerprint_seed(),
    });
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
    .bind(acc_name)
    .bind(&creds_enc)
    .bind(&initial_extra)
    .bind(req.proxy_id)
    .bind(req.priority.unwrap_or(2).clamp(1, 100))
    .bind(req.concurrency.unwrap_or(3).clamp(1, 500))
    .bind(sub_exp)
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;

    let aid: i64 = r.get("id");
    for gid in &req.group_ids {
        sqlx::query(
            "INSERT INTO account_groups (account_id, group_id) SELECT $1, id FROM groups WHERE id = $2 AND deleted_at IS NULL ON CONFLICT DO NOTHING",
        )
        .bind(aid)
        .bind(*gid)
        .execute(&mut *tx)
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;
    }
    tx.commit()
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    state.reload_scheduler_snapshot().await;
    state.models_l1.invalidate_all();
    let _ = publish_invalidation(&state.redis, &InvalidationEvent::Scheduler).await;
    let _ = publish_invalidation(&state.redis, &InvalidationEvent::ModelsCache).await;
    let ip = extract_real_ip(&headers, state.cfg.trust_proxy_headers);
    let _ = record_audit_log(
        &state.db,
        Some(user.user_id),
        &user.email,
        "account.oauth_create",
        "account",
        Some(&aid.to_string()),
        json!({ "name": acc_name, "plan_type": plan_type, "proxy_id": req.proxy_id }),
        Some(&ip),
    )
    .await;
    Ok(Json(json!({ "id": aid, "plan_type": plan_type, "subscription_expires_at": sub_exp })))
}

/// Refresh OAuth quota snapshot (`/wham/usage`) + subscription expiry sync via unified `wreq` Firefox pool.
pub async fn refresh_account_quota(
    State(state): State<AppState>,
    user: AuthUser,
    Path(account_id): Path<i64>,
) -> ApiResult<Json<serde_json::Value>> {
    user.require_admin()?;
    let snap = state.snapshots.load();
    let acc = snap
        .by_id
        .get(&account_id)
        .cloned()
        .ok_or_else(|| AppError::not_found("ACCOUNT_NOT_FOUND", "Account not found"))?;
    if !acc.auth_type.is_codex_oauth_like() {
        return Err(AppError::bad_request("NOT_OAUTH_ACCOUNT", "Only OAuth/Codex accounts support quota probe").into());
    }
    let proxy = acc.proxy_id.and_then(|pid| snap.proxies.get(&pid).cloned());
    let mut access_token = acc
        .credentials
        .get("access_token")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    // Auto-refresh & persist token if missing or expiring within 5 minutes
    let token_expiring = acc
        .credentials
        .get("token_expires_at")
        .and_then(|v| v.as_str())
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .is_some_and(|exp| exp.with_timezone(&Utc) <= Utc::now() + Duration::minutes(5));
    if (access_token.is_empty() || token_expiring)
        && let Some(fresh_token) = state.refresh_and_persist_oauth_token(account_id).await?
    {
        access_token = fresh_token;
    }
    let chatgpt_aid = acc.credentials.get("chatgpt_account_id").and_then(|v| v.as_str());
    let quota = fetch_wham_usage(
        &state.http_pool,
        account_id,
        proxy.as_deref(),
        &access_token,
        chatgpt_aid,
    )
    .await?;
    let (_plan, sub_exp) = fetch_subscription_expiry(
        &state.http_pool,
        account_id,
        proxy.as_deref(),
        &access_token,
        chatgpt_aid,
    )
    .await
    .unwrap_or((None, None));

    let patch = json!({
        "codex_5h_used_percent": quota.five_hour_used_percent,
        "codex_5h_reset_at": quota.five_hour_reset_at.map(|d| d.to_rfc3339()),
        "codex_7d_used_percent": quota.seven_day_used_percent,
        "codex_7d_reset_at": quota.seven_day_reset_at.map(|d| d.to_rfc3339()),
        "codex_7d_window_minutes": quota.seven_day_window_minutes,
        "codex_credits": quota.credits_balance,
        "codex_usage_updated_at": Utc::now().to_rfc3339(),
    });
    update_account_codex_extra(&state.db, account_id, patch, sub_exp).await?;
    state.reload_scheduler_snapshot().await;

    Ok(Json(json!({ "refreshed": true, "quota": quota })))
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

fn validate_runtime_settings(s: &mut RuntimeSettings) -> Result<(), AppError> {
    // 1. Registration domains
    let mut normalized_domains = Vec::new();
    for d in &s.registration.allowed_email_domains {
        let clean = normalize_and_validate_domain(d)?;
        if !normalized_domains.contains(&clean) {
            normalized_domains.push(clean);
        }
    }
    s.registration.allowed_email_domains = normalized_domains;

    // 2. Log level allowlist
    let lvl = s.log_level.trim().to_ascii_lowercase();
    if !matches!(lvl.as_str(), "trace" | "debug" | "info" | "warn" | "error") {
        return Err(AppError::bad_request(
            "INVALID_LOG_LEVEL",
            "log_level must be one of trace, debug, info, warn, error",
        ));
    }
    s.log_level = lvl;

    // 3. Scheduler weights & bounds (F-040)
    let sc = &mut s.scheduler;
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
    if !sc.sticky_escape_ttft_ms.is_finite() || sc.sticky_escape_ttft_ms < 0.0 {
        return Err(AppError::bad_request(
            "INVALID_STICKY_TTFT",
            "sticky_escape_ttft_ms must be >= 0",
        ));
    }
    if !sc.sticky_escape_error_rate.is_finite() || !(0.0..=1.0).contains(&sc.sticky_escape_error_rate) {
        return Err(AppError::bad_request(
            "INVALID_STICKY_ERROR_RATE",
            "sticky_escape_error_rate must be between 0.0 and 1.0",
        ));
    }
    sc.sticky_session_ttl_seconds = sc.sticky_session_ttl_seconds.clamp(30, 86_400);
    sc.sticky_session_max_waiting = sc.sticky_session_max_waiting.clamp(0, 1000);
    sc.sticky_session_wait_timeout_seconds = sc.sticky_session_wait_timeout_seconds.clamp(0, 600);
    sc.response_id_ttl_seconds = sc.response_id_ttl_seconds.clamp(60, 604_800);

    // 4. Quota auto-pause thresholds (F-040)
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

    // 5. Codex client policy & cooldown bounds
    let parsed_fp = CodexFingerprintMode::parse(Some(&s.codex_client.default_fingerprint_mode))
        .ok_or_else(|| {
            AppError::bad_request(
                "INVALID_FINGERPRINT_MODE",
                "default_fingerprint_mode must be off, device, session, or full",
            )
        })?;
    s.codex_client.default_fingerprint_mode = parsed_fp.as_str().to_string();
    s.codex_client.first_output_timeout_seconds =
        s.codex_client.first_output_timeout_seconds.clamp(5, 900);
    s.codex_client.high_reasoning_first_output_timeout_seconds = s
        .codex_client
        .high_reasoning_first_output_timeout_seconds
        .clamp(10, 1800);
    s.cooldowns.reachability_cooldown_seconds =
        s.cooldowns.reachability_cooldown_seconds.clamp(1, 3600);
    s.cooldowns.proxy_auth_cooldown_seconds =
        s.cooldowns.proxy_auth_cooldown_seconds.clamp(5, 86_400);
    s.cooldowns.rate_limit_429_default_seconds =
        s.cooldowns.rate_limit_429_default_seconds.clamp(1, 86_400);
    s.cooldowns.overload_529_default_seconds =
        s.cooldowns.overload_529_default_seconds.clamp(1, 86_400);
    s.cooldowns.retry_after_max_seconds = s.cooldowns.retry_after_max_seconds.clamp(1, 86_400);
    s.models_cache.ttl_seconds = s.models_cache.ttl_seconds.clamp(10, 86_400);
    s.models_cache.stale_while_revalidate_seconds =
        s.models_cache.stale_while_revalidate_seconds.clamp(10, 604_800);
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
    headers: HeaderMap,
    Json(patch): Json<serde_json::Value>,
) -> ApiResult<Json<RuntimeSettings>> {
    user.require_admin()?;
    if !patch.is_object() {
        return Err(AppError::bad_request(
            "INVALID_SETTINGS_PAYLOAD",
            "Settings update payload must be a JSON object",
        )
        .into());
    }

    // F-029: merge partial or full patch inside a locked PG transaction to prevent lost updates
    let mut tx = state
        .db
        .begin()
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    let existing_row: Option<(serde_json::Value,)> = sqlx::query_as(
        "SELECT value FROM settings WHERE key = 'runtime_settings' FOR UPDATE",
    )
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;

    let current: RuntimeSettings = match existing_row {
        Some((val,)) => serde_json::from_value(val).unwrap_or_default(),
        None => RuntimeSettings::default(),
    };
    let mut merged_val = serde_json::to_value(&current)
        .map_err(|e| AppError::Internal(anyhow::anyhow!("Serialize current settings: {e}")))?;
    merge_json_patch(&mut merged_val, patch);

    let mut next: RuntimeSettings = serde_json::from_value(merged_val).map_err(|e| {
        AppError::bad_request("INVALID_SETTINGS_PAYLOAD", format!("Invalid settings fields: {e}"))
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
    state.channel_monitor_l1.invalidate_all();
    state.channel_monitor_sf.clear();
    let _ = publish_invalidation(&state.redis, &InvalidationEvent::Settings).await;

    let ip = extract_real_ip(&headers, state.cfg.trust_proxy_headers);
    let _ = record_audit_log(
        &state.db,
        Some(user.user_id),
        &user.email,
        "settings.update",
        "settings",
        Some("runtime_settings"),
        json!({
            "registration_domains": next.registration.allowed_email_domains,
            "log_level": next.log_level,
            "weighted_enabled": next.scheduler.weighted_enabled,
        }),
        Some(&ip),
    )
    .await;

    Ok(Json(next))
}

/// Dedicated Admin-only endpoint to edit DB-persisted registration email domain allowlist.
pub async fn update_registration_policy(
    State(state): State<AppState>,
    user: AuthUser,
    headers: HeaderMap,
    Json(mut policy): Json<RegistrationPolicy>,
) -> ApiResult<Json<RegistrationPolicy>> {
    user.require_admin()?;
    let mut clean_domains = Vec::new();
    for d in &policy.allowed_email_domains {
        let norm = normalize_and_validate_domain(d)?;
        if !clean_domains.contains(&norm) {
            clean_domains.push(norm);
        }
    }
    policy.allowed_email_domains = clean_domains;

    let mut tx = state
        .db
        .begin()
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;
    let existing_row: Option<(serde_json::Value,)> = sqlx::query_as(
        "SELECT value FROM settings WHERE key = 'runtime_settings' FOR UPDATE",
    )
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;

    let mut next: RuntimeSettings = match existing_row {
        Some((val,)) => serde_json::from_value(val).unwrap_or_default(),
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
    let _ = publish_invalidation(&state.redis, &InvalidationEvent::Settings).await;

    let ip = extract_real_ip(&headers, state.cfg.trust_proxy_headers);
    let _ = record_audit_log(
        &state.db,
        Some(user.user_id),
        &user.email,
        "settings.update_registration_policy",
        "settings",
        Some("registration_policy"),
        json!({
            "old_domains": old_domains,
            "new_domains": policy.allowed_email_domains,
            "enabled": policy.enabled,
        }),
        Some(&ip),
    )
    .await;

    Ok(Json(policy))
}

// =============================================================================
// Admin Usage, Error Logs & Audit Logs
// =============================================================================

pub async fn list_admin_usage(
    State(state): State<AppState>,
    user: AuthUser,
    Query(q): Query<PageQuery>,
) -> ApiResult<Json<serde_json::Value>> {
    user.require_admin()?;
    let (page, limit, offset) = safe_pagination(q.page, q.page_size, 100);

    let user_like = crate::routes::member_routes::normalize_opt_like(q.user_q.as_deref());
    let key_like = crate::routes::member_routes::normalize_opt_like(q.api_key_name.as_deref());
    let model_exact = crate::routes::member_routes::normalize_opt_exact(q.model.as_deref());
    let account_like = crate::routes::member_routes::normalize_opt_like(q.account_q.as_deref());
    let endpoint_exact = crate::routes::member_routes::normalize_opt_exact(q.endpoint.as_deref());
    let since_days = crate::routes::member_routes::range_to_interval_days(q.range.as_deref());
    let since_ts = since_days.map(|d| Utc::now() - Duration::days(i64::from(d)));

    let count_fut = async {
        if let Some(ts) = since_ts {
            sqlx::query_scalar::<_, i64>(
                r#"
                SELECT COUNT(*)::bigint
                FROM usage_logs l
                LEFT JOIN users u ON u.id = l.user_id
                LEFT JOIN api_keys k ON k.id = l.api_key_id
                LEFT JOIN accounts a ON a.id = l.account_id
                WHERE l.created_at >= $11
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
                ORDER BY l.created_at DESC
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
                ORDER BY l.created_at DESC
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
        let cache_key = format!("admin:{since_days:?}");
        if let Some(cached) = state.filter_options_l1.get(&cache_key) {
            return Ok(Some(cached));
        }
        let (models_res, endpoints_res) = if let Some(ts) = since_ts {
            let models_fut = sqlx::query_scalar::<_, String>(
                "SELECT DISTINCT model FROM usage_logs WHERE created_at >= $1 ORDER BY model ASC LIMIT 100",
            )
            .bind(ts)
            .fetch_all(&state.db);
            let endpoints_fut = sqlx::query_scalar::<_, String>(
                "SELECT DISTINCT inbound_endpoint FROM usage_logs WHERE created_at >= $1 ORDER BY inbound_endpoint ASC LIMIT 50",
            )
            .bind(ts)
            .fetch_all(&state.db);
            tokio::join!(models_fut, endpoints_fut)
        } else {
            let models_fut = sqlx::query_scalar::<_, String>(
                "SELECT DISTINCT model FROM usage_logs ORDER BY model ASC LIMIT 100",
            )
            .fetch_all(&state.db);
            let endpoints_fut = sqlx::query_scalar::<_, String>(
                "SELECT DISTINCT inbound_endpoint FROM usage_logs ORDER BY inbound_endpoint ASC LIMIT 50",
            )
            .fetch_all(&state.db);
            tokio::join!(models_fut, endpoints_fut)
        };
        match (models_res, endpoints_res) {
            (Ok(models), Ok(endpoints)) => {
                let opts = json!({ "models": models, "endpoints": endpoints });
                state.filter_options_l1.insert(cache_key, opts.clone());
                Ok(Some(opts))
            }
            (models_res, endpoints_res) => Ok(Some(json!({
                "models": models_res.unwrap_or_default(),
                "endpoints": endpoints_res.unwrap_or_default(),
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

pub async fn list_admin_errors(
    State(state): State<AppState>,
    user: AuthUser,
    Query(q): Query<PageQuery>,
) -> ApiResult<Json<serde_json::Value>> {
    user.require_admin()?;
    let (page, limit, offset) = safe_pagination(q.page, q.page_size, 100);
    let model_exact = crate::routes::member_routes::normalize_opt_exact(q.model.as_deref());
    let endpoint_exact = crate::routes::member_routes::normalize_opt_exact(q.endpoint.as_deref());
    // Default 30d window enables PostgreSQL partition pruning unless caller explicitly passes range=all
    let since_ts = match q.range.as_deref() {
        Some("all") => None,
        other => {
            let days = crate::routes::member_routes::range_to_interval_days(other).unwrap_or(30);
            Some(Utc::now() - Duration::days(i64::from(days)))
        }
    };

    let count_fut = async {
        if let Some(ts) = since_ts {
            sqlx::query_scalar::<_, i64>(
                r#"
                SELECT COUNT(*)::bigint FROM ops_error_logs
                WHERE created_at >= $6
                  AND ($1::bigint IS NULL OR user_id = $1)
                  AND ($2::bigint IS NULL OR api_key_id = $2)
                  AND ($3::bigint IS NULL OR account_id = $3)
                  AND ($4::text IS NULL OR model = $4)
                  AND ($5::text IS NULL OR endpoint = $5)
                "#,
            )
            .bind(q.user_id)
            .bind(q.api_key_id)
            .bind(q.account_id)
            .bind(&model_exact)
            .bind(&endpoint_exact)
            .bind(ts)
            .fetch_one(&state.db)
            .await
        } else {
            sqlx::query_scalar::<_, i64>(
                r#"
                SELECT COUNT(*)::bigint FROM ops_error_logs
                WHERE ($1::bigint IS NULL OR user_id = $1)
                  AND ($2::bigint IS NULL OR api_key_id = $2)
                  AND ($3::bigint IS NULL OR account_id = $3)
                  AND ($4::text IS NULL OR model = $4)
                  AND ($5::text IS NULL OR endpoint = $5)
                "#,
            )
            .bind(q.user_id)
            .bind(q.api_key_id)
            .bind(q.account_id)
            .bind(&model_exact)
            .bind(&endpoint_exact)
            .fetch_one(&state.db)
            .await
        }
    };

    let rows_fut = async {
        if let Some(ts) = since_ts {
            sqlx::query(
                r#"
                SELECT id, request_id, user_id, team_id, api_key_id, account_id, proxy_id,
                       model, endpoint, status_code, upstream_status_code,
                       error_phase, error_category, user_safe_message, internal_message,
                       duration_ms, client_ip, cf_ray, created_at
                FROM ops_error_logs
                WHERE created_at >= $6
                  AND ($1::bigint IS NULL OR user_id = $1)
                  AND ($2::bigint IS NULL OR api_key_id = $2)
                  AND ($3::bigint IS NULL OR account_id = $3)
                  AND ($4::text IS NULL OR model = $4)
                  AND ($5::text IS NULL OR endpoint = $5)
                ORDER BY created_at DESC
                LIMIT $7 OFFSET $8
                "#,
            )
            .bind(q.user_id)
            .bind(q.api_key_id)
            .bind(q.account_id)
            .bind(&model_exact)
            .bind(&endpoint_exact)
            .bind(ts)
            .bind(limit)
            .bind(offset)
            .fetch_all(&state.db)
            .await
        } else {
            sqlx::query(
                r#"
                SELECT id, request_id, user_id, team_id, api_key_id, account_id, proxy_id,
                       model, endpoint, status_code, upstream_status_code,
                       error_phase, error_category, user_safe_message, internal_message,
                       duration_ms, client_ip, cf_ray, created_at
                FROM ops_error_logs
                WHERE ($1::bigint IS NULL OR user_id = $1)
                  AND ($2::bigint IS NULL OR api_key_id = $2)
                  AND ($3::bigint IS NULL OR account_id = $3)
                  AND ($4::text IS NULL OR model = $4)
                  AND ($5::text IS NULL OR endpoint = $5)
                ORDER BY created_at DESC
                LIMIT $6 OFFSET $7
                "#,
            )
            .bind(q.user_id)
            .bind(q.api_key_id)
            .bind(q.account_id)
            .bind(&model_exact)
            .bind(&endpoint_exact)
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
                "id": r.get::<uuid::Uuid, _>("id"),
                "request_id": r.get::<String, _>("request_id"),
                "user_id": r.get::<Option<i64>, _>("user_id"),
                "team_id": r.get::<Option<i64>, _>("team_id"),
                "api_key_id": r.get::<Option<i64>, _>("api_key_id"),
                "account_id": r.get::<Option<i64>, _>("account_id"),
                "proxy_id": r.get::<Option<i64>, _>("proxy_id"),
                "model": r.get::<Option<String>, _>("model"),
                "endpoint": r.get::<String, _>("endpoint"),
                "status_code": r.get::<i32, _>("status_code"),
                "upstream_status_code": r.get::<Option<i32>, _>("upstream_status_code"),
                "error_phase": r.get::<String, _>("error_phase"),
                "error_category": r.get::<String, _>("error_category"),
                "user_safe_message": r.get::<String, _>("user_safe_message"),
                "internal_message": r.get::<String, _>("internal_message"),
                "duration_ms": r.get::<i32, _>("duration_ms"),
                "client_ip": r.get::<Option<String>, _>("client_ip"),
                "cf_ray": r.get::<Option<String>, _>("cf_ray"),
                "created_at": r.get::<DateTime<Utc>, _>("created_at"),
            })
        })
        .collect();
    Ok(Json(json!({ "items": items, "total": total, "page": page, "page_size": limit })))
}

pub async fn list_audit_logs(
    State(state): State<AppState>,
    user: AuthUser,
    Query(q): Query<PageQuery>,
) -> ApiResult<Json<serde_json::Value>> {
    user.require_admin()?;
    let (page, limit, offset) = safe_pagination(q.page, q.page_size, 100);

    let count_fut = sqlx::query_scalar::<_, i64>("SELECT COUNT(*)::bigint FROM audit_logs")
        .fetch_one(&state.db);
    let rows_fut = sqlx::query(
        r#"
        SELECT id, actor_user_id, actor_email, action, target_type, target_id, detail, client_ip, created_at
        FROM audit_logs ORDER BY created_at DESC LIMIT $1 OFFSET $2
        "#,
    )
    .bind(limit)
    .bind(offset)
    .fetch_all(&state.db);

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
