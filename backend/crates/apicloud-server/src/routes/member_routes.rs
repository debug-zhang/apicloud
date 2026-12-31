use apicloud_core::crypto::{
    constant_time_eq, decrypt_secret, derive_hmac_subkey, encrypt_secret, generate_api_key,
    hmac_sha256, mask_api_key,
};
use apicloud_core::error::AppError;
use apicloud_core::validation::{
    business_day_midnight_epoch, business_week_monday_midnight_epoch, effective_calendar_usage,
    effective_rolling_5h_usage, normalize_and_validate_ip_acl_entry,
    optional_limit_to_redis_micros, reject_nul_bytes, safe_pagination, validate_quota_limit,
};
use apicloud_db::repos::record_audit_log;
use apicloud_redis::cache::InvalidationEvent;
use apicloud_redis::state::{check_ip_rate_limit, delete_api_key_quota_cache};
use axum::Json;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, header};
use chrono::{DateTime, Duration, Utc};
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::json;
use sqlx::Row;
use std::collections::HashSet;
use std::sync::Arc;
use tokio::sync::Mutex;
use tracing::warn;

use crate::auth::{AuthUser, OptionalPeerAddr, extract_real_ip_with_peer};
use crate::http_error::{ApiResult, AppJson, AppPath, AppQuery};
use crate::routes::auth_routes::load_user_profile_json;
use crate::state::AppState;

const MAX_KEYS_PER_USER: i64 = 50;

/// Static low-cardinality endpoint list eliminating expensive `SELECT DISTINCT inbound_endpoint` full scans (R2-053).
pub const KNOWN_INBOUND_ENDPOINTS: &[&str] = &[
    "/v1/responses",
    "/v1/responses/compact",
    "/v1/chat/completions",
    "/v1/embeddings",
    "/v1/images/generations",
    "/v1/images/edits",
    "/v1/alpha/search",
];

/// List teams available for newly registered users to choose during onboarding.
pub async fn list_joinable_teams(
    State(state): State<AppState>,
    _user: AuthUser,
) -> ApiResult<Json<serde_json::Value>> {
    let rows = sqlx::query(
        r#"
        SELECT id, name, slug, description, join_policy
        FROM teams
        WHERE deleted_at IS NULL AND status = 'active' AND join_policy != 'closed'
        ORDER BY name ASC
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
                "join_policy": r.get::<String, _>("join_policy"),
            })
        })
        .collect();
    Ok(Json(json!({ "teams": items })))
}

async fn sync_user_quota_limits_to_redis(state: &AppState, user_id: i64) -> Result<(), AppError> {
    let row = sqlx::query(
        "SELECT quota_limit_5h, quota_limit_1d, quota_limit_7d, quota_limit_total FROM users WHERE id = $1 AND deleted_at IS NULL",
    )
    .bind(user_id)
    .fetch_optional(&state.db)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;

    if let Some(r) = row {
        let q5: Option<Decimal> = r.get("quota_limit_5h");
        let q1: Option<Decimal> = r.get("quota_limit_1d");
        let q7: Option<Decimal> = r.get("quota_limit_7d");
        let qt: Option<Decimal> = r.get("quota_limit_total");
        state
            .sync_user_quota_limits_in_place(
                user_id,
                optional_limit_to_redis_micros(q5)?,
                optional_limit_to_redis_micros(q1)?,
                optional_limit_to_redis_micros(q7)?,
                optional_limit_to_redis_micros(qt)?,
            )
            .await;
    }
    Ok(())
}

/// R2-148: Strictly verify domain-separated join-code HMAC subkey (no legacy raw-key fallback).
fn verify_team_join_code(
    aes_key: &[u8; 32],
    team_id: i64,
    provided: &str,
    stored: Option<&[u8]>,
) -> bool {
    let Some(stored_bytes) = stored else {
        return false;
    };
    let msg = format!("team_join:{team_id}:{provided}");
    let subkey = derive_hmac_subkey(aes_key, "join_code");
    let expected = hmac_sha256(&subkey, &msg);
    constant_time_eq(stored_bytes, &expected)
}

#[derive(Debug, Deserialize)]
pub struct JoinTeamReq {
    pub team_id: i64,
    pub join_code: Option<String>,
}

/// Self-service team join during onboarding (R2-001, R2-021, R2-025, R2-139, R2-247).
pub async fn join_team(
    State(state): State<AppState>,
    OptionalPeerAddr(peer): OptionalPeerAddr,
    user: AuthUser,
    headers: axum::http::HeaderMap,
    AppJson(req): AppJson<JoinTeamReq>,
) -> ApiResult<Json<serde_json::Value>> {
    let ip = extract_real_ip_with_peer(&headers, state.cfg.trust_proxy_headers, peer);
    if !check_ip_rate_limit(&state.redis, "team_join_ip", &ip, 20, 300).await?
        || !check_ip_rate_limit(
            &state.redis,
            "team_join_user",
            &user.user_id.to_string(),
            10,
            300,
        )
        .await?
        || !check_ip_rate_limit(
            &state.redis,
            "team_code_team",
            &format!("{}:{ip}", req.team_id),
            10,
            300,
        )
        .await?
    {
        return Err(AppError::rate_limited(
            "TEAM_JOIN_RATE_LIMITED",
            "Too many team join attempts, please try again later",
            Some(60),
        )
        .into());
    }
    if let Some(ref jc) = req.join_code {
        reject_nul_bytes("join_code", jc)?;
    }

    let mut tx = state
        .db
        .begin()
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    // R2-021: Canonical lock ordering `teams -> users -> team_members -> api_keys` eliminates AB-BA deadlocks!
    let team = sqlx::query(
        r#"
        SELECT id, join_policy, join_code_hash, inherit_default_quota_on_open_join,
               default_quota_5h, default_quota_1d, default_quota_7d, default_quota_total,
               default_concurrency, default_rpm_limit
        FROM teams
        WHERE id = $1 AND deleted_at IS NULL AND status = 'active'
        FOR SHARE
        "#,
    )
    .bind(req.team_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;

    let Some(t) = team else {
        return Err(AppError::not_found("TEAM_NOT_FOUND", "Team not found").into());
    };

    let user_row = sqlx::query(
        "SELECT status, role, quota_customized, initial_zero_lifted FROM users WHERE id = $1 AND deleted_at IS NULL FOR UPDATE",
    )
    .bind(user.user_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?
    .ok_or_else(|| AppError::unauthorized("USER_NOT_FOUND", "User account no longer exists"))?;

    let prev_user_status: String = user_row.get("status");
    let user_role: String = user_row.get("role");
    let quota_customized: bool = user_row.get("quota_customized");
    let initial_zero_lifted: bool = user_row.get("initial_zero_lifted");
    if prev_user_status == "disabled" {
        return Err(AppError::forbidden("USER_DISABLED", "User account is disabled").into());
    }

    // R2-247: Check existing team membership BEFORE verifying join_code to eliminate join-code oracle!
    let existing: Option<(i64, String)> = sqlx::query_as(
        "SELECT team_id, join_status FROM team_members WHERE user_id = $1 FOR UPDATE",
    )
    .bind(user.user_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;

    if let Some((_, ref existing_status)) = existing
        && existing_status == "active"
    {
        return Err(AppError::conflict(
            "ALREADY_IN_TEAM",
            "You already belong to a team; use team switching to change teams",
        )
        .into());
    }

    let policy: String = t.get("join_policy");
    let (join_status, user_status, should_inherit_quota) = match policy.as_str() {
        "closed" => {
            return Err(AppError::forbidden(
                "TEAM_CLOSED",
                "This team does not accept self-service join requests",
            )
            .into());
        }
        "join_code" => {
            let stored: Option<Vec<u8>> = t.get("join_code_hash");
            let provided = req.join_code.as_deref().unwrap_or("").trim();
            if !verify_team_join_code(state.aes_key_ref(), req.team_id, provided, stored.as_deref())
            {
                tx.rollback().await.ok();
                if let Err(e) = record_audit_log(
                    &state.db,
                    Some(user.user_id),
                    &user.email,
                    "team.join_code_failed",
                    "team",
                    Some(&req.team_id.to_string()),
                    json!({ "endpoint": "join_team" }),
                    Some(&ip),
                )
                .await
                {
                    warn!(error = %e, "Failed to record team.join_code_failed audit log");
                }
                return Err(
                    AppError::forbidden("INVALID_JOIN_CODE", "Invalid team join code").into(),
                );
            }
            ("active", "active", true)
        }
        "open" => {
            let inherit: bool = t.get("inherit_default_quota_on_open_join");
            ("active", "active", inherit)
        }
        _ => ("pending", "pending_team", false),
    };

    let effective_join_status = if user_role == "admin" {
        "active"
    } else {
        join_status
    };
    let effective_user_status = if user_role == "admin" {
        "active"
    } else {
        user_status
    };

    // R2-025: Return idempotently ONLY if already in same team with the SAME effective join_status!
    // If team switched from `approval` -> `open`/`join_code`, allow pending applicant to promote to `active`.
    if let Some((existing_team_id, existing_status)) = existing
        && existing_team_id == req.team_id
        && existing_status == effective_join_status
    {
        tx.rollback().await.ok();
        let profile = load_user_profile_json(&state, user.user_id).await?;
        return Ok(Json(json!({
            "joined": true,
            "join_status": existing_status,
            "user": profile,
        })));
    }

    sqlx::query("DELETE FROM team_members WHERE user_id = $1 AND join_status = 'pending'")
        .bind(user.user_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    sqlx::query(
        r#"
        INSERT INTO team_members (team_id, user_id, team_role, join_status)
        VALUES ($1, $2, 'member', $3)
        "#,
    )
    .bind(req.team_id)
    .bind(user.user_id)
    .bind(effective_join_status)
    .execute(&mut *tx)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;

    // P0 R2-001 + R2-139:
    // - Use `initial_zero_lifted` (never reset a previously lifted/blocked member's $0 quota to NULL!).
    // - Never overwrite admin quotas or customized member quotas.
    if should_inherit_quota && user_role != "admin" && !quota_customized {
        sqlx::query(
            r#"
            UPDATE users SET
                status = $2,
                quota_limit_5h = $3,
                quota_limit_1d = $4,
                quota_limit_7d = $5,
                quota_limit_total = $6,
                concurrency_limit = $7,
                rpm_limit = $8,
                initial_zero_lifted = TRUE,
                updated_at = now()
            WHERE id = $1 AND role != 'admin'
            "#,
        )
        .bind(user.user_id)
        .bind(effective_user_status)
        .bind(t.get::<Option<Decimal>, _>("default_quota_5h"))
        .bind(t.get::<Option<Decimal>, _>("default_quota_1d"))
        .bind(t.get::<Option<Decimal>, _>("default_quota_7d"))
        .bind(t.get::<Option<Decimal>, _>("default_quota_total"))
        .bind(t.get::<i32, _>("default_concurrency"))
        .bind(t.get::<Option<i32>, _>("default_rpm_limit"))
        .execute(&mut *tx)
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;
    } else if effective_join_status == "active" {
        // Lift initial registration fail-closed $0 ONLY ONCE for brand-new uncustomized accounts!
        let lift_first_time = !initial_zero_lifted
            && !quota_customized
            && prev_user_status == "pending_team"
            && user_role != "admin";
        let team_default_7d: Option<Decimal> = t.get("default_quota_7d");
        sqlx::query(
            r#"
            UPDATE users
            SET status = CASE WHEN role = 'admin' THEN status ELSE $2 END,
                quota_limit_7d = CASE WHEN role != 'admin' AND $3 AND quota_limit_7d = 0 THEN $4 ELSE quota_limit_7d END,
                initial_zero_lifted = CASE WHEN role != 'admin' AND $3 THEN TRUE ELSE initial_zero_lifted END,
                updated_at = now()
            WHERE id = $1
            "#,
        )
        .bind(user.user_id)
        .bind(effective_user_status)
        .bind(lift_first_time)
        .bind(team_default_7d)
        .execute(&mut *tx)
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;
    } else {
        sqlx::query(
            "UPDATE users SET status = CASE WHEN role = 'admin' THEN status ELSE $2 END, updated_at = now() WHERE id = $1",
        )
        .bind(user.user_id)
        .bind(effective_user_status)
        .execute(&mut *tx)
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;
    }

    tx.commit()
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    sync_user_quota_limits_to_redis(&state, user.user_id).await?;
    state.caches.invalidate_all_auth();
    state
        .publish_invalidation_cluster(&InvalidationEvent::AuthAll)
        .await;

    if let Err(e) = record_audit_log(
        &state.db,
        Some(user.user_id),
        &user.email,
        "team.join",
        "user",
        Some(&user.user_id.to_string()),
        json!({
            "team_id": req.team_id,
            "join_status": effective_join_status,
        }),
        Some(&ip),
    )
    .await
    {
        warn!(user_id = user.user_id, error = %e, "Failed to record team.join audit log");
    }

    let profile = load_user_profile_json(&state, user.user_id).await?;
    Ok(Json(json!({
        "joined": true,
        "join_status": effective_join_status,
        "user": profile,
    })))
}

/// Self-service team switch from Profile Settings (R2-001, R2-021, R2-139, R2-247).
pub async fn switch_team(
    State(state): State<AppState>,
    OptionalPeerAddr(peer): OptionalPeerAddr,
    user: AuthUser,
    headers: axum::http::HeaderMap,
    AppJson(req): AppJson<JoinTeamReq>,
) -> ApiResult<Json<serde_json::Value>> {
    let ip = extract_real_ip_with_peer(&headers, state.cfg.trust_proxy_headers, peer);
    if !check_ip_rate_limit(&state.redis, "team_join_ip", &ip, 20, 300).await?
        || !check_ip_rate_limit(
            &state.redis,
            "team_join_user",
            &user.user_id.to_string(),
            10,
            300,
        )
        .await?
        || !check_ip_rate_limit(
            &state.redis,
            "team_code_team",
            &format!("{}:{ip}", req.team_id),
            10,
            300,
        )
        .await?
    {
        return Err(AppError::rate_limited(
            "TEAM_SWITCH_RATE_LIMITED",
            "Too many team switch attempts, please try again later",
            Some(60),
        )
        .into());
    }
    if let Some(ref jc) = req.join_code {
        reject_nul_bytes("join_code", jc)?;
    }

    let mut tx = state
        .db
        .begin()
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    // R2-021: Lock `teams` FIRST, then `users`, then `team_members`, then `api_keys`!
    let team = sqlx::query(
        r#"
        SELECT id, name, join_policy, join_code_hash, inherit_default_quota_on_open_join,
               default_group_id, default_quota_5h, default_quota_1d, default_quota_7d,
               default_quota_total, default_concurrency, default_rpm_limit
        FROM teams
        WHERE id = $1 AND deleted_at IS NULL AND status = 'active'
        FOR SHARE
        "#,
    )
    .bind(req.team_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;

    let Some(t) = team else {
        return Err(AppError::not_found("TEAM_NOT_FOUND", "Team not found").into());
    };

    let user_row = sqlx::query(
        "SELECT status, role, quota_customized, initial_zero_lifted FROM users WHERE id = $1 AND deleted_at IS NULL FOR UPDATE",
    )
    .bind(user.user_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?
    .ok_or_else(|| AppError::unauthorized("USER_NOT_FOUND", "User account no longer exists"))?;

    let prev_user_status: String = user_row.get("status");
    let user_role: String = user_row.get("role");
    let quota_customized: bool = user_row.get("quota_customized");
    let initial_zero_lifted: bool = user_row.get("initial_zero_lifted");
    if prev_user_status == "disabled" {
        return Err(AppError::forbidden("USER_DISABLED", "User account is disabled").into());
    }

    // R2-247: Check SAME_TEAM BEFORE verifying join_code to eliminate join-code oracle!
    let existing: Option<(i64, String, String)> = sqlx::query_as(
        "SELECT team_id, join_status, team_role FROM team_members WHERE user_id = $1 FOR UPDATE",
    )
    .bind(user.user_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;

    let (old_team_id, old_team_role) = match existing {
        Some((cur_tid, ref cur_status, ref cur_role)) => {
            if cur_tid == req.team_id && cur_status == "active" {
                return Err(AppError::conflict(
                    "SAME_TEAM",
                    "You are already an active member of this team",
                )
                .into());
            }
            (Some(cur_tid), Some(cur_role.clone()))
        }
        None => (None, None),
    };

    let policy: String = t.get("join_policy");
    let (join_status, user_status, should_inherit_quota) = match policy.as_str() {
        "closed" => {
            return Err(AppError::forbidden(
                "TEAM_CLOSED",
                "This team does not accept self-service join requests",
            )
            .into());
        }
        "join_code" => {
            let stored: Option<Vec<u8>> = t.get("join_code_hash");
            let provided = req.join_code.as_deref().unwrap_or("").trim();
            if !verify_team_join_code(state.aes_key_ref(), req.team_id, provided, stored.as_deref())
            {
                tx.rollback().await.ok();
                if let Err(e) = record_audit_log(
                    &state.db,
                    Some(user.user_id),
                    &user.email,
                    "team.join_code_failed",
                    "team",
                    Some(&req.team_id.to_string()),
                    json!({ "endpoint": "switch_team" }),
                    Some(&ip),
                )
                .await
                {
                    warn!(error = %e, "Failed to record team.join_code_failed audit log");
                }
                return Err(
                    AppError::forbidden("INVALID_JOIN_CODE", "Invalid team join code").into(),
                );
            }
            ("active", "active", true)
        }
        "open" => {
            let inherit: bool = t.get("inherit_default_quota_on_open_join");
            ("active", "active", inherit)
        }
        _ => ("pending", "pending_team", false),
    };

    let effective_join_status = if user_role == "admin" {
        "active"
    } else {
        join_status
    };
    let effective_user_status = if user_role == "admin" {
        "active"
    } else {
        user_status
    };

    sqlx::query("DELETE FROM team_members WHERE user_id = $1")
        .bind(user.user_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    sqlx::query(
        r#"
        INSERT INTO team_members (team_id, user_id, team_role, join_status)
        VALUES ($1, $2, 'member', $3)
        "#,
    )
    .bind(req.team_id)
    .bind(user.user_id)
    .bind(effective_join_status)
    .execute(&mut *tx)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;

    // Disable keys bound to groups not permitted by the new team (or all keys if pending approval).
    let disabled_key_hashes: Vec<Vec<u8>> = if user_role == "admin" {
        Vec::new()
    } else if effective_join_status == "active" {
        sqlx::query_scalar(
            r#"
            UPDATE api_keys k
            SET status = 'disabled', updated_at = now()
            WHERE k.user_id = $1
              AND k.deleted_at IS NULL
              AND k.status = 'active'
              AND NOT EXISTS (
                  SELECT 1 FROM team_groups tg WHERE tg.team_id = $2 AND tg.group_id = k.group_id
                  UNION ALL
                  SELECT 1 FROM teams t2 WHERE t2.id = $2 AND t2.default_group_id = k.group_id
              )
            RETURNING k.key_hash
            "#,
        )
        .bind(user.user_id)
        .bind(req.team_id)
        .fetch_all(&mut *tx)
        .await
        .map_err(|e| AppError::Database(e.to_string()))?
    } else {
        sqlx::query_scalar(
            r#"
            UPDATE api_keys k
            SET status = 'disabled', updated_at = now()
            WHERE k.user_id = $1 AND k.deleted_at IS NULL AND k.status = 'active'
            RETURNING k.key_hash
            "#,
        )
        .bind(user.user_id)
        .fetch_all(&mut *tx)
        .await
        .map_err(|e| AppError::Database(e.to_string()))?
    };

    // P0 R2-001 + R2-139: Strictly guard against $0 -> NULL privilege escalation using `initial_zero_lifted`!
    if should_inherit_quota && user_role != "admin" && !quota_customized {
        sqlx::query(
            r#"
            UPDATE users SET
                status = $2,
                quota_limit_5h = $3,
                quota_limit_1d = $4,
                quota_limit_7d = $5,
                quota_limit_total = $6,
                concurrency_limit = $7,
                rpm_limit = $8,
                initial_zero_lifted = TRUE,
                updated_at = now()
            WHERE id = $1 AND role != 'admin'
            "#,
        )
        .bind(user.user_id)
        .bind(effective_user_status)
        .bind(t.get::<Option<Decimal>, _>("default_quota_5h"))
        .bind(t.get::<Option<Decimal>, _>("default_quota_1d"))
        .bind(t.get::<Option<Decimal>, _>("default_quota_7d"))
        .bind(t.get::<Option<Decimal>, _>("default_quota_total"))
        .bind(t.get::<i32, _>("default_concurrency"))
        .bind(t.get::<Option<i32>, _>("default_rpm_limit"))
        .execute(&mut *tx)
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;
    } else if effective_join_status == "pending" {
        sqlx::query(
            r#"
            UPDATE users SET
                status = 'pending_team',
                updated_at = now()
            WHERE id = $1 AND role != 'admin'
            "#,
        )
        .bind(user.user_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;
    } else {
        let lift_first_time = !initial_zero_lifted
            && old_team_id.is_none()
            && prev_user_status == "pending_team"
            && !quota_customized
            && user_role != "admin";
        let team_default_7d: Option<Decimal> = t.get("default_quota_7d");
        sqlx::query(
            r#"
            UPDATE users
            SET status = CASE WHEN role = 'admin' THEN status ELSE $2 END,
                quota_limit_7d = CASE WHEN role != 'admin' AND $3 AND quota_limit_7d = 0 THEN $4 ELSE quota_limit_7d END,
                initial_zero_lifted = CASE WHEN role != 'admin' AND $3 THEN TRUE ELSE initial_zero_lifted END,
                updated_at = now()
            WHERE id = $1
            "#,
        )
        .bind(user.user_id)
        .bind(effective_user_status)
        .bind(lift_first_time)
        .bind(team_default_7d)
        .execute(&mut *tx)
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;
    }

    tx.commit()
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    sync_user_quota_limits_to_redis(&state, user.user_id).await?;
    let disabled_key_count = disabled_key_hashes.len();
    for h in disabled_key_hashes {
        let hex_hash = hex::encode(h);
        state.caches.invalidate_auth_key_hex(&hex_hash);
        state
            .publish_invalidation_cluster(&InvalidationEvent::AuthKey {
                key_hash_hex: hex_hash,
            })
            .await;
    }
    state.caches.invalidate_all_auth();
    state
        .publish_invalidation_cluster(&InvalidationEvent::AuthAll)
        .await;

    if let Err(e) = record_audit_log(
        &state.db,
        Some(user.user_id),
        &user.email,
        "team.switch",
        "user",
        Some(&user.user_id.to_string()),
        json!({
            "old_team_id": old_team_id,
            "old_team_role": old_team_role,
            "new_team_id": req.team_id,
            "join_status": effective_join_status,
            "disabled_key_count": disabled_key_count,
        }),
        Some(&ip),
    )
    .await
    {
        warn!(user_id = user.user_id, error = %e, "Failed to record team.switch audit log");
    }

    let profile = load_user_profile_json(&state, user.user_id).await?;
    Ok(Json(json!({
        "switched": true,
        "join_status": effective_join_status,
        "disabled_key_count": disabled_key_count,
        "user": profile,
    })))
}

/// Aggregated single-RTT member dashboard (R2-054, R2-097, R2-238).
pub async fn get_member_dashboard(
    State(state): State<AppState>,
    user: AuthUser,
) -> ApiResult<Json<serde_json::Value>> {
    let now = Utc::now();
    let today_start_dt =
        DateTime::<Utc>::from_timestamp(business_day_midnight_epoch(now, state.cfg.timezone), 0)
            .unwrap_or(now);
    let local_today = now.with_timezone(&state.cfg.timezone).date_naive();
    let since_30d_dt = {
        let d = local_today - Duration::days(29);
        let anchor = d
            .and_hms_opt(12, 0, 0)
            .map(|ndt| DateTime::<Utc>::from_naive_utc_and_offset(ndt, Utc))
            .unwrap_or_else(|| now - Duration::days(30));
        DateTime::<Utc>::from_timestamp(business_day_midnight_epoch(anchor, state.cfg.timezone), 0)
            .unwrap_or_else(|| now - Duration::days(30))
    };
    let since_90d_dt = now - Duration::days(90);
    let upper_ts = now + Duration::seconds(60);

    let profile_fut = load_user_profile_json(&state, user.user_id);

    // R2-054: Single consolidated scan of 90-day usage_logs covering BOTH today & 90d summary!
    let summary_fut = async {
        sqlx::query(
            r#"
            SELECT COUNT(*) FILTER (WHERE created_at >= $2)::bigint AS today_requests,
                   COALESCE(SUM(input_tokens) FILTER (WHERE created_at >= $2), 0)::bigint AS today_input_tokens,
                   COALESCE(SUM(output_tokens) FILTER (WHERE created_at >= $2), 0)::bigint AS today_output_tokens,
                   COALESCE(SUM(cache_read_tokens) FILTER (WHERE created_at >= $2), 0)::bigint AS today_cache_read_tokens,
                   COALESCE(SUM(total_tokens) FILTER (WHERE created_at >= $2), 0)::bigint AS today_total_tokens,
                   COALESCE(SUM(actual_cost) FILTER (WHERE created_at >= $2), 0) AS today_actual_cost,
                   AVG(duration_ms) FILTER (WHERE created_at >= $2)::float8 AS avg_duration_ms,
                   AVG(first_token_ms) FILTER (WHERE created_at >= $2)::float8 AS avg_ttft_ms,
                   COUNT(*)::bigint AS total_requests,
                   COALESCE(SUM(input_tokens), 0)::bigint AS total_input_tokens,
                   COALESCE(SUM(output_tokens), 0)::bigint AS total_output_tokens,
                   COALESCE(SUM(cache_read_tokens), 0)::bigint AS total_cache_read_tokens,
                   COALESCE(SUM(total_tokens), 0)::bigint AS total_total_tokens,
                   COALESCE(SUM(actual_cost), 0) AS total_actual_cost_90d
            FROM usage_logs
            WHERE user_id = $1 AND created_at >= $3 AND created_at <= $4
            "#,
        )
        .bind(user.user_id)
        .bind(today_start_dt)
        .bind(since_90d_dt)
        .bind(upper_ts)
        .fetch_one(&state.db)
        .await
        .map_err(|e| AppError::Database(e.to_string()))
    };

    let daily_fut = async {
        sqlx::query(
            r#"
            SELECT to_char(date_trunc('day', created_at AT TIME ZONE $3), 'YYYY-MM-DD') AS day,
                   COUNT(*) AS requests,
                   COALESCE(SUM(input_tokens), 0)::bigint AS input_tokens,
                   COALESCE(SUM(output_tokens), 0)::bigint AS output_tokens,
                   COALESCE(SUM(cache_read_tokens), 0)::bigint AS cache_read_tokens,
                   COALESCE(SUM(total_tokens), 0)::bigint AS total_tokens,
                   COALESCE(SUM(actual_cost), 0) AS actual_cost
            FROM usage_logs
            WHERE user_id = $1 AND created_at >= $2 AND created_at <= $4
            GROUP BY 1 ORDER BY 1 DESC
            "#,
        )
        .bind(user.user_id)
        .bind(since_30d_dt)
        .bind(state.cfg.timezone.name())
        .bind(upper_ts)
        .fetch_all(&state.db)
        .await
        .map_err(|e| AppError::Database(e.to_string()))
    };

    let model_fut = async {
        sqlx::query(
            r#"
            SELECT model,
                   COUNT(*) AS requests,
                   COALESCE(SUM(input_tokens), 0)::bigint AS input_tokens,
                   COALESCE(SUM(output_tokens), 0)::bigint AS output_tokens,
                   COALESCE(SUM(cache_read_tokens), 0)::bigint AS cache_read_tokens,
                   COALESCE(SUM(total_tokens), 0)::bigint AS total_tokens,
                   COALESCE(SUM(actual_cost), 0) AS actual_cost
            FROM usage_logs
            WHERE user_id = $1 AND created_at >= $2 AND created_at <= $3
            GROUP BY model ORDER BY total_tokens DESC
            "#,
        )
        .bind(user.user_id)
        .bind(since_30d_dt)
        .bind(upper_ts)
        .fetch_all(&state.db)
        .await
        .map_err(|e| AppError::Database(e.to_string()))
    };

    let (profile, summary_row, daily_rows, model_rows) =
        tokio::try_join!(profile_fut, summary_fut, daily_fut, model_fut)?;

    let daily: Vec<serde_json::Value> = daily_rows
        .into_iter()
        .map(|r| {
            json!({
                "date": r.get::<String, _>("day"),
                "requests": r.get::<i64, _>("requests"),
                "input_tokens": r.get::<i64, _>("input_tokens"),
                "output_tokens": r.get::<i64, _>("output_tokens"),
                "cache_read_tokens": r.get::<i64, _>("cache_read_tokens"),
                "total_tokens": r.get::<i64, _>("total_tokens"),
                "actual_cost": r.get::<Decimal, _>("actual_cost"),
            })
        })
        .collect();

    let models: Vec<serde_json::Value> = model_rows
        .into_iter()
        .map(|r| {
            json!({
                "model": r.get::<String, _>("model"),
                "requests": r.get::<i64, _>("requests"),
                "input_tokens": r.get::<i64, _>("input_tokens"),
                "output_tokens": r.get::<i64, _>("output_tokens"),
                "cache_read_tokens": r.get::<i64, _>("cache_read_tokens"),
                "total_tokens": r.get::<i64, _>("total_tokens"),
                "actual_cost": r.get::<Decimal, _>("actual_cost"),
            })
        })
        .collect();

    let total_cost_90d = summary_row.get::<Decimal, _>("total_actual_cost_90d");
    let lifetime_cost = profile
        .pointer("/quota/usage_total")
        .cloned()
        .unwrap_or_else(|| json!(total_cost_90d));

    Ok(Json(json!({
        "profile": profile,
        "today": {
            "requests": summary_row.get::<i64, _>("today_requests"),
            "input_tokens": summary_row.get::<i64, _>("today_input_tokens"),
            "output_tokens": summary_row.get::<i64, _>("today_output_tokens"),
            "cache_read_tokens": summary_row.get::<i64, _>("today_cache_read_tokens"),
            "total_tokens": summary_row.get::<i64, _>("today_total_tokens"),
            "actual_cost": summary_row.get::<Decimal, _>("today_actual_cost"),
            "avg_duration_ms": summary_row.get::<Option<f64>, _>("avg_duration_ms"),
            "avg_ttft_ms": summary_row.get::<Option<f64>, _>("avg_ttft_ms"),
        },
        // R2-097 / R2-238: Consistent 90d window metrics + explicit lifetime_cost separation!
        "total": {
            "window_days": 90,
            "requests": summary_row.get::<i64, _>("total_requests"),
            "input_tokens": summary_row.get::<i64, _>("total_input_tokens"),
            "output_tokens": summary_row.get::<i64, _>("total_output_tokens"),
            "cache_read_tokens": summary_row.get::<i64, _>("total_cache_read_tokens"),
            "total_tokens": summary_row.get::<i64, _>("total_total_tokens"),
            "actual_cost": total_cost_90d,
            "lifetime_cost": lifetime_cost,
        },
        "daily_usage": daily,
        "model_stats": models,
    })))
}

/// List routing groups allowed for the current user's active team (R2-139: enforces `t.status = 'active'`).
pub async fn list_member_groups(
    State(state): State<AppState>,
    user: AuthUser,
) -> ApiResult<Json<serde_json::Value>> {
    let rows = if user.role == apicloud_core::domain::SystemRole::Admin {
        sqlx::query(
            "SELECT id, name, description, rate_multiplier FROM groups WHERE deleted_at IS NULL AND status = 'active' ORDER BY sort_order ASC, id ASC",
        )
        .fetch_all(&state.db)
        .await
    } else {
        sqlx::query(
            r#"
            SELECT DISTINCT g.id, g.name, g.description, g.rate_multiplier
            FROM team_members tm
            JOIN teams t ON t.id = tm.team_id AND t.deleted_at IS NULL AND t.status = 'active'
            LEFT JOIN team_groups tg ON tg.team_id = t.id
            JOIN groups g ON (g.id = tg.group_id OR g.id = t.default_group_id)
                AND g.deleted_at IS NULL AND g.status = 'active'
            WHERE tm.user_id = $1 AND tm.join_status = 'active'
            ORDER BY g.id ASC
            "#,
        )
        .bind(user.user_id)
        .fetch_all(&state.db)
        .await
    }
    .map_err(|e| AppError::Database(e.to_string()))?;

    let items: Vec<serde_json::Value> = rows
        .into_iter()
        .map(|r| {
            json!({
                "id": r.get::<i64, _>("id"),
                "name": r.get::<String, _>("name"),
                "description": r.get::<String, _>("description"),
                "rate_multiplier": r.get::<Decimal, _>("rate_multiplier"),
            })
        })
        .collect();

    Ok(Json(json!({ "groups": items })))
}

pub async fn list_member_keys(
    State(state): State<AppState>,
    user: AuthUser,
) -> ApiResult<(HeaderMap, Json<serde_json::Value>)> {
    // Use a single REPEATABLE READ READ ONLY transaction so personal quota and per-key
    // usage counters come from the exact same PostgreSQL MVCC snapshot (preventing skew
    // where a single key's usage appears higher than the user's overall usage).
    let mut tx = state
        .db
        .begin()
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .execute(&mut *tx)
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    let user_row_opt = sqlx::query(
        r#"
        SELECT quota_limit_5h, quota_limit_1d, quota_limit_7d, quota_limit_total,
               usage_5h, usage_1d, usage_7d, usage_total,
               window_5h_start, window_1d_start, window_7d_start,
               concurrency_limit, rpm_limit
        FROM users
        WHERE id = $1 AND deleted_at IS NULL
        "#,
    )
    .bind(user.user_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;

    let Some(user_row) = user_row_opt else {
        return Err(AppError::unauthorized(
            "USER_NOT_FOUND",
            "User account no longer exists",
        )
        .into());
    };

    let rows = sqlx::query(
        r#"
        SELECT k.id, k.name, k.key_prefix, k.key_last4, k.key_encrypted, k.group_id, g.name AS group_name,
               g.rate_multiplier, k.status, k.quota_limit, k.quota_used,
               k.rate_limit_5h, k.rate_limit_1d, k.rate_limit_7d,
               k.usage_5h, k.usage_1d, k.usage_7d,
               k.window_5h_start, k.window_1d_start, k.window_7d_start,
               k.expires_at, k.ip_whitelist, k.ip_blacklist, k.last_used_at, k.created_at
        FROM api_keys k
        JOIN groups g ON g.id = k.group_id AND g.deleted_at IS NULL
        WHERE k.user_id = $1 AND k.deleted_at IS NULL
        ORDER BY k.created_at DESC, k.id DESC
        LIMIT 500
        "#,
    )
    .bind(user.user_id)
    .fetch_all(&mut *tx)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;

    tx.commit()
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    let now = Utc::now();
    let day_start = business_day_midnight_epoch(now, state.cfg.timezone);
    let week_start = business_week_monday_midnight_epoch(now, state.cfg.timezone);

    let uw1: Option<DateTime<Utc>> = user_row.get("window_1d_start");
    let uw7: Option<DateTime<Utc>> = user_row.get("window_7d_start");
    let quota = json!({
        "limit_5h": user_row.get::<Option<Decimal>, _>("quota_limit_5h"),
        "limit_1d": user_row.get::<Option<Decimal>, _>("quota_limit_1d"),
        "limit_7d": user_row.get::<Option<Decimal>, _>("quota_limit_7d"),
        "limit_total": user_row.get::<Option<Decimal>, _>("quota_limit_total"),
        "usage_5h": effective_rolling_5h_usage(
            user_row.get::<Decimal, _>("usage_5h"),
            user_row.get::<Option<DateTime<Utc>>, _>("window_5h_start"),
            now,
        ),
        "usage_1d": effective_calendar_usage(user_row.get::<Decimal, _>("usage_1d"), uw1, day_start),
        "usage_7d": effective_calendar_usage(user_row.get::<Decimal, _>("usage_7d"), uw7, week_start),
        "usage_total": user_row.get::<Decimal, _>("usage_total"),
        "window_5h_start": user_row.get::<Option<DateTime<Utc>>, _>("window_5h_start"),
        "window_1d_start": uw1,
        "window_7d_start": uw7,
    });
    let concurrency_limit: i32 = user_row.get("concurrency_limit");
    let rpm_limit: Option<i32> = user_row.get("rpm_limit");

    let items: Vec<serde_json::Value> = rows
        .into_iter()
        .map(|r| {
            let key_id: i64 = r.get("id");
            let prefix: String = r.get("key_prefix");
            let last4: String = r.get("key_last4");
            let key_encrypted: Option<String> = r.get("key_encrypted");
            let plaintext_key = key_encrypted.and_then(|enc| {
                match decrypt_secret(state.aes_key_ref(), &enc) {
                    Ok(plain) => Some(plain),
                    Err(e) => {
                        warn!(
                            user_id = user.user_id,
                            key_id,
                            error = %e,
                            "Failed to decrypt stored API key plaintext; falling back to masked display"
                        );
                        None
                    }
                }
            });
            let w1: Option<DateTime<Utc>> = r.get("window_1d_start");
            let w7: Option<DateTime<Utc>> = r.get("window_7d_start");
            json!({
                "id": key_id,
                "name": r.get::<String, _>("name"),
                "key": plaintext_key,
                "masked_key": mask_api_key(&prefix, &last4),
                "group_id": r.get::<i64, _>("group_id"),
                "group_name": r.get::<String, _>("group_name"),
                "rate_multiplier": r.get::<Decimal, _>("rate_multiplier"),
                "status": r.get::<String, _>("status"),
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
                "expires_at": r.get::<Option<DateTime<Utc>>, _>("expires_at"),
                "ip_whitelist": r.get::<serde_json::Value, _>("ip_whitelist"),
                "ip_blacklist": r.get::<serde_json::Value, _>("ip_blacklist"),
                "last_used_at": r.get::<Option<DateTime<Utc>>, _>("last_used_at"),
                "created_at": r.get::<DateTime<Utc>, _>("created_at"),
            })
        })
        .collect();

    let mut resp_headers = HeaderMap::new();
    resp_headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    Ok((
        resp_headers,
        Json(json!({
            "keys": items,
            "quota": quota,
            "concurrency_limit": concurrency_limit,
            "rpm_limit": rpm_limit,
        })),
    ))
}

#[derive(Debug, Deserialize)]
pub struct CreateKeyReq {
    pub name: String,
    pub group_id: Option<i64>,
    pub quota_limit: Option<Decimal>,
    pub rate_limit_5h: Option<Decimal>,
    pub rate_limit_1d: Option<Decimal>,
    pub rate_limit_7d: Option<Decimal>,
    pub expires_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub ip_whitelist: Vec<String>,
    #[serde(default)]
    pub ip_blacklist: Vec<String>,
}

/// Create a new user API key inside an atomic locked transaction (R2-005, R2-022, R2-129, R2-140, R2-198, R2-244).
pub async fn create_member_key(
    State(state): State<AppState>,
    OptionalPeerAddr(peer): OptionalPeerAddr,
    headers: axum::http::HeaderMap,
    user: AuthUser,
    AppJson(req): AppJson<CreateKeyReq>,
) -> ApiResult<(HeaderMap, Json<serde_json::Value>)> {
    let ip = extract_real_ip_with_peer(&headers, state.cfg.trust_proxy_headers, peer);
    if !check_ip_rate_limit(
        &state.redis,
        "key_create",
        &user.user_id.to_string(),
        20,
        600,
    )
    .await?
    {
        return Err(AppError::rate_limited(
            "KEY_CREATE_RATE_LIMITED",
            "Too many API key creations, please try again later",
            Some(60),
        )
        .into());
    }

    let name = req.name.trim();
    let name_chars = name.chars().count();
    if name_chars == 0 || name_chars > 80 || name.chars().any(|c| c.is_control()) {
        return Err(AppError::bad_request(
            "INVALID_KEY_NAME",
            "Key name must be 1-80 printable characters",
        )
        .into());
    }
    if let Some(exp) = req.expires_at
        && exp <= Utc::now()
    {
        return Err(AppError::bad_request(
            "INVALID_EXPIRES_AT",
            "API key expiration must be in the future",
        )
        .into());
    }
    const MAX_IP_ACL_ENTRIES: usize = 64;
    if req.ip_whitelist.len() > MAX_IP_ACL_ENTRIES || req.ip_blacklist.len() > MAX_IP_ACL_ENTRIES {
        return Err(AppError::bad_request(
            "IP_ACL_TOO_LARGE",
            "IP whitelist and blacklist may contain at most 64 entries each",
        )
        .into());
    }
    let mut clean_whitelist = Vec::new();
    let mut wl_set = HashSet::new();
    for raw in &req.ip_whitelist {
        let norm = normalize_and_validate_ip_acl_entry(raw)?;
        if wl_set.insert(norm.clone()) {
            clean_whitelist.push(norm);
        }
    }
    let mut clean_blacklist = Vec::new();
    let mut bl_set = HashSet::new();
    for raw in &req.ip_blacklist {
        let norm = normalize_and_validate_ip_acl_entry(raw)?;
        if wl_set.contains(&norm) {
            return Err(AppError::bad_request(
                "IP_ACL_CONFLICT",
                format!("IP entry '{norm}' cannot appear in both whitelist and blacklist"),
            )
            .into());
        }
        if bl_set.insert(norm.clone()) {
            clean_blacklist.push(norm);
        }
    }

    let quota_limit = validate_quota_limit(req.quota_limit)?;
    let rl_5h = validate_quota_limit(req.rate_limit_5h)?;
    let rl_1d = validate_quota_limit(req.rate_limit_1d)?;
    let rl_7d = validate_quota_limit(req.rate_limit_7d)?;

    // R2-022 / R2-244: Perform all authorization, active-user, cap, and group-membership checks
    // atomically inside a single transaction under row locks to eliminate TOCTOU races!
    let mut tx = state
        .db
        .begin()
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    // Canonical lock ordering: lock `teams` (FOR SHARE) BEFORE `users` (FOR UPDATE)
    // to eliminate AB-BA deadlocks with update_team / delete_team!
    let locked_team: Option<(i64, Option<i64>)> = sqlx::query_as(
        r#"
        SELECT tm.team_id, t.default_group_id
        FROM team_members tm
        JOIN teams t ON t.id = tm.team_id AND t.deleted_at IS NULL AND t.status = 'active'
        WHERE tm.user_id = $1 AND tm.join_status = 'active'
        FOR SHARE OF t
        "#,
    )
    .bind(user.user_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;

    let u_row = sqlx::query(
        "SELECT status, role FROM users WHERE id = $1 AND deleted_at IS NULL FOR UPDATE",
    )
    .bind(user.user_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?
    .ok_or_else(|| AppError::unauthorized("USER_NOT_FOUND", "User account no longer exists"))?;

    let db_status: String = u_row.get("status");
    let db_role: String = u_row.get("role");
    if db_status != "active" {
        return Err(AppError::forbidden(
            "USER_INACTIVE",
            "Your account must be active (and approved into a team) before creating API keys",
        )
        .into());
    }

    // R2-005 / R2-022: Enforce per-user active API key cap.
    let existing_keys: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM api_keys WHERE user_id = $1 AND deleted_at IS NULL",
    )
    .bind(user.user_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;
    if existing_keys >= MAX_KEYS_PER_USER {
        return Err(AppError::conflict(
            "KEY_LIMIT_REACHED",
            format!("You may hold at most {MAX_KEYS_PER_USER} API keys; please delete unused keys first"),
        )
        .into());
    }

    let target_group_id = if db_role == "admin" {
        match req.group_id {
            Some(gid) => {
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
                        "Selected routing group does not exist or is disabled",
                    )
                    .into());
                }
                gid
            }
            None => {
                // R2-198: Propagate real DB errors instead of masking them as NO_ACTIVE_GROUP!
                let opt: Option<(i64,)> = sqlx::query_as(
                    "SELECT id FROM groups WHERE deleted_at IS NULL AND status = 'active' ORDER BY sort_order ASC, id ASC LIMIT 1 FOR SHARE",
                )
                .fetch_optional(&mut *tx)
                .await
                .map_err(|e| AppError::Database(e.to_string()))?;
                let Some((gid,)) = opt else {
                    return Err(AppError::bad_request(
                        "NO_ACTIVE_GROUP",
                        "No active routing group available",
                    )
                    .into());
                };
                gid
            }
        }
    } else {
        let Some((team_id, default_gid)) = locked_team else {
            return Err(AppError::forbidden(
                "TEAM_REQUIRED",
                "You must join an active team before creating API keys",
            )
            .into());
        };
        // Re-verify active team membership under row lock AFTER acquiring `users FOR UPDATE`
        // (preserving canonical lock order `teams -> users -> team_members -> groups`, preventing
        // cross-pool TOCTOU if `switch_team` / `admin_assign_team_member` committed concurrently).
        let current_team_id: Option<i64> = sqlx::query_scalar(
            "SELECT team_id FROM team_members WHERE user_id = $1 AND join_status = 'active' FOR SHARE",
        )
        .bind(user.user_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;
        if current_team_id != Some(team_id) {
            return Err(AppError::conflict(
                "TEAM_CHANGED_CONCURRENTLY",
                "Your team membership changed concurrently; please refresh and retry",
            )
            .into());
        }
        let gid = req.group_id.or(default_gid).ok_or_else(|| {
            AppError::bad_request("GROUP_REQUIRED", "Your team has no routing pool assigned yet")
        })?;

        let allowed: Option<(i64,)> = sqlx::query_as(
            r#"
            SELECT g.id FROM groups g
            LEFT JOIN team_groups tg ON tg.group_id = g.id AND tg.team_id = $1
            JOIN teams t ON t.id = $1
            WHERE g.id = $2 AND g.deleted_at IS NULL AND g.status = 'active'
              AND (tg.team_id IS NOT NULL OR t.default_group_id = g.id)
            FOR SHARE OF g
            "#,
        )
        .bind(team_id)
        .bind(gid)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;
        if allowed.is_none() {
            return Err(AppError::forbidden(
                "GROUP_NOT_ALLOWED",
                "Selected routing pool is not assigned to your team",
            )
            .into());
        }
        gid
    };

    let (plaintext, key_hash, key_prefix, key_last4) = generate_api_key(&state.cfg.api_key_prefix);
    let key_encrypted = encrypt_secret(state.aes_key_ref(), &plaintext)?;

    let r = sqlx::query(
        r#"
        INSERT INTO api_keys (
            user_id, group_id, name, key_hash, key_prefix, key_last4, key_encrypted,
            quota_limit, rate_limit_5h, rate_limit_1d, rate_limit_7d,
            expires_at, ip_whitelist, ip_blacklist
        ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)
        RETURNING id, created_at
        "#,
    )
    .bind(user.user_id)
    .bind(target_group_id)
    .bind(name)
    .bind(key_hash.as_slice())
    .bind(&key_prefix)
    .bind(&key_last4)
    .bind(&key_encrypted)
    .bind(quota_limit)
    .bind(rl_5h)
    .bind(rl_1d)
    .bind(rl_7d)
    .bind(req.expires_at)
    .bind(json!(clean_whitelist))
    .bind(json!(clean_blacklist))
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;

    let key_id: i64 = r.get("id");
    let created_at: DateTime<Utc> = r.get("created_at");
    tx.commit()
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    // R2-129: Audit log API key creation.
    if let Err(e) = record_audit_log(
        &state.db,
        Some(user.user_id),
        &user.email,
        "api_key.create",
        "api_key",
        Some(&key_id.to_string()),
        json!({ "key_id": key_id, "name": name, "group_id": target_group_id }),
        Some(&ip),
    )
    .await
    {
        warn!(user_id = user.user_id, key_id, error = %e, "Failed to record api_key.create audit log");
    }

    let mut resp_headers = HeaderMap::new();
    resp_headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    Ok((
        resp_headers,
        Json(json!({
            "id": key_id,
            "name": name,
            "key": plaintext,
            "masked_key": mask_api_key(&key_prefix, &key_last4),
            "group_id": target_group_id,
            "created_at": created_at,
        })),
    ))
}

pub async fn delete_member_key(
    State(state): State<AppState>,
    OptionalPeerAddr(peer): OptionalPeerAddr,
    headers: axum::http::HeaderMap,
    user: AuthUser,
    AppPath(key_id): AppPath<i64>,
) -> ApiResult<Json<serde_json::Value>> {
    let row: Option<(Vec<u8>,)> = sqlx::query_as(
        "UPDATE api_keys SET deleted_at = now(), status = 'disabled', key_encrypted = NULL, updated_at = now() WHERE id = $1 AND user_id = $2 AND deleted_at IS NULL RETURNING key_hash",
    )
    .bind(key_id)
    .bind(user.user_id)
    .fetch_optional(&state.db)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;

    let Some((hash_bytes,)) = row else {
        return Err(AppError::not_found("KEY_NOT_FOUND", "API key not found").into());
    };
    let hash_hex = hex::encode(hash_bytes);
    state.caches.invalidate_auth_key_hex(&hash_hex);
    if let Err(e) = delete_api_key_quota_cache(&state.redis, key_id).await {
        warn!(key_id, error = %e, "Failed to delete Redis quota cache for deleted API key");
    }
    state
        .publish_invalidation_cluster(&InvalidationEvent::AuthKey {
            key_hash_hex: hash_hex,
        })
        .await;
    let ip = extract_real_ip_with_peer(&headers, state.cfg.trust_proxy_headers, peer);
    if let Err(e) = record_audit_log(
        &state.db,
        Some(user.user_id),
        &user.email,
        "api_key.delete",
        "api_key",
        Some(&key_id.to_string()),
        json!({ "key_id": key_id }),
        Some(&ip),
    )
    .await
    {
        warn!(user_id = user.user_id, key_id, error = %e, "Failed to record api_key.delete audit log");
    }
    Ok(Json(json!({ "deleted": true })))
}

#[derive(Debug, Deserialize)]
pub struct PageQuery {
    #[serde(default = "default_page")]
    pub page: i64,
    #[serde(default = "default_page_size")]
    pub page_size: i64,
    pub range: Option<String>,
    pub model: Option<String>,
    pub endpoint: Option<String>,
    pub stream: Option<bool>,
    pub api_key_id: Option<i64>,
    pub api_key_name: Option<String>,
    pub user_id: Option<i64>,
    pub user_q: Option<String>,
    pub account_id: Option<i64>,
    pub account_q: Option<String>,
    pub has_account: Option<bool>,
    pub group_id: Option<i64>,
    pub status_code: Option<i32>,
    pub request_id: Option<String>,
    pub error_category: Option<String>,
    pub action: Option<String>,
}

pub fn normalize_opt_like(val: Option<&str>) -> Option<String> {
    val.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            let capped: String = s.chars().take(128).collect();
            format!(
                "%{}%",
                capped
                    .replace('\\', "\\\\")
                    .replace('%', "\\%")
                    .replace('_', "\\_")
            )
        })
}

pub fn normalize_opt_exact(val: Option<&str>) -> Option<String> {
    val.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

pub fn range_to_interval_days(range: Option<&str>) -> Option<i32> {
    match range.map(str::trim) {
        Some("24h") | Some("1d") => Some(1),
        Some("7d") => Some(7),
        Some("30d") => Some(30),
        Some("90d") => Some(90),
        _ => None,
    }
}

/// R2-138 / R2-260: Strict `range` whitelist validation returning `400` on invalid values
/// instead of silently falling back to an unbounded full-partition scan!
pub fn parse_range_days_strict(
    range: Option<&str>,
    default_days: Option<i32>,
) -> Result<Option<i32>, AppError> {
    let Some(raw) = range.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(default_days);
    };
    reject_nul_bytes("range", raw)?;
    match raw {
        "24h" | "1d" => Ok(Some(1)),
        "7d" => Ok(Some(7)),
        "30d" => Ok(Some(30)),
        "90d" => Ok(Some(90)),
        "all" => Ok(None),
        _ => Err(AppError::bad_request(
            "INVALID_RANGE",
            "Allowed range values are: 24h, 7d, 30d, 90d, all",
        )),
    }
}

fn default_page() -> i64 {
    1
}
fn default_page_size() -> i64 {
    20
}

pub async fn list_member_usage(
    State(state): State<AppState>,
    user: AuthUser,
    AppQuery(q): AppQuery<PageQuery>,
) -> ApiResult<Json<serde_json::Value>> {
    let (page, limit, offset) = safe_pagination(q.page, q.page_size, 100);

    if let Some(ref s) = q.model {
        reject_nul_bytes("model", s)?;
    }
    if let Some(ref s) = q.endpoint {
        reject_nul_bytes("endpoint", s)?;
    }
    if let Some(ref s) = q.api_key_name {
        reject_nul_bytes("api_key_name", s)?;
    }

    let model_exact = normalize_opt_exact(q.model.as_deref());
    let endpoint_exact = normalize_opt_exact(q.endpoint.as_deref());
    let key_name_like = normalize_opt_like(q.api_key_name.as_deref());
    let since_days = parse_range_days_strict(q.range.as_deref(), Some(30))?;
    let now_ts = Utc::now();
    let since_ts = since_days.map(|d| now_ts - chrono::Duration::days(i64::from(d)));
    let upper_ts = now_ts + chrono::Duration::seconds(60);

    let count_fut = async {
        match (since_ts, &key_name_like) {
            (Some(ts), None) => {
                sqlx::query_scalar::<_, i64>(
                    r#"
                    SELECT COUNT(*)::bigint
                    FROM usage_logs l
                    WHERE l.user_id = $1
                      AND l.created_at >= $2
                      AND l.created_at <= $7
                      AND ($3::bigint IS NULL OR l.api_key_id = $3)
                      AND ($4::text IS NULL OR l.model = $4)
                      AND ($5::text IS NULL OR l.inbound_endpoint = $5)
                      AND ($6::bool IS NULL OR l.stream = $6)
                    "#,
                )
                .bind(user.user_id)
                .bind(ts)
                .bind(q.api_key_id)
                .bind(&model_exact)
                .bind(&endpoint_exact)
                .bind(q.stream)
                .bind(upper_ts)
                .fetch_one(&state.db)
                .await
            }
            (Some(ts), Some(kl)) => {
                sqlx::query_scalar::<_, i64>(
                    r#"
                    SELECT COUNT(*)::bigint
                    FROM usage_logs l
                    LEFT JOIN api_keys k ON k.id = l.api_key_id
                    WHERE l.user_id = $1
                      AND l.created_at >= $2
                      AND l.created_at <= $8
                      AND ($3::bigint IS NULL OR l.api_key_id = $3)
                      AND k.name ILIKE $4 ESCAPE '\'
                      AND ($5::text IS NULL OR l.model = $5)
                      AND ($6::text IS NULL OR l.inbound_endpoint = $6)
                      AND ($7::bool IS NULL OR l.stream = $7)
                    "#,
                )
                .bind(user.user_id)
                .bind(ts)
                .bind(q.api_key_id)
                .bind(kl)
                .bind(&model_exact)
                .bind(&endpoint_exact)
                .bind(q.stream)
                .bind(upper_ts)
                .fetch_one(&state.db)
                .await
            }
            (None, None) => {
                sqlx::query_scalar::<_, i64>(
                    r#"
                    SELECT COUNT(*)::bigint
                    FROM usage_logs l
                    WHERE l.user_id = $1
                      AND ($2::bigint IS NULL OR l.api_key_id = $2)
                      AND ($3::text IS NULL OR l.model = $3)
                      AND ($4::text IS NULL OR l.inbound_endpoint = $4)
                      AND ($5::bool IS NULL OR l.stream = $5)
                    "#,
                )
                .bind(user.user_id)
                .bind(q.api_key_id)
                .bind(&model_exact)
                .bind(&endpoint_exact)
                .bind(q.stream)
                .fetch_one(&state.db)
                .await
            }
            (None, Some(kl)) => {
                sqlx::query_scalar::<_, i64>(
                    r#"
                    SELECT COUNT(*)::bigint
                    FROM usage_logs l
                    LEFT JOIN api_keys k ON k.id = l.api_key_id
                    WHERE l.user_id = $1
                      AND ($2::bigint IS NULL OR l.api_key_id = $2)
                      AND k.name ILIKE $3 ESCAPE '\'
                      AND ($4::text IS NULL OR l.model = $4)
                      AND ($5::text IS NULL OR l.inbound_endpoint = $5)
                      AND ($6::bool IS NULL OR l.stream = $6)
                    "#,
                )
                .bind(user.user_id)
                .bind(q.api_key_id)
                .bind(kl)
                .bind(&model_exact)
                .bind(&endpoint_exact)
                .bind(q.stream)
                .fetch_one(&state.db)
                .await
            }
        }
    };

    let rows_fut = async {
        if let Some(ts) = since_ts {
            sqlx::query(
                r#"
                SELECT l.id, l.request_id, l.api_key_id, k.name AS api_key_name,
                       l.group_id, g.name AS group_name,
                       l.model, l.inbound_endpoint, l.stream,
                       l.input_tokens, l.output_tokens, l.cache_read_tokens, l.total_tokens,
                       l.actual_cost, l.duration_ms, l.first_token_ms, l.created_at
                FROM usage_logs l
                LEFT JOIN api_keys k ON k.id = l.api_key_id
                LEFT JOIN groups g ON g.id = l.group_id
                WHERE l.user_id = $1
                  AND l.created_at >= $2
                  AND l.created_at <= $10
                  AND ($3::bigint IS NULL OR l.api_key_id = $3)
                  AND ($4::text IS NULL OR k.name ILIKE $4 ESCAPE '\')
                  AND ($5::text IS NULL OR l.model = $5)
                  AND ($6::text IS NULL OR l.inbound_endpoint = $6)
                  AND ($7::bool IS NULL OR l.stream = $7)
                ORDER BY l.created_at DESC, l.id DESC
                LIMIT $8 OFFSET $9
                "#,
            )
            .bind(user.user_id)
            .bind(ts)
            .bind(q.api_key_id)
            .bind(&key_name_like)
            .bind(&model_exact)
            .bind(&endpoint_exact)
            .bind(q.stream)
            .bind(limit)
            .bind(offset)
            .bind(upper_ts)
            .fetch_all(&state.db)
            .await
        } else {
            sqlx::query(
                r#"
                SELECT l.id, l.request_id, l.api_key_id, k.name AS api_key_name,
                       l.group_id, g.name AS group_name,
                       l.model, l.inbound_endpoint, l.stream,
                       l.input_tokens, l.output_tokens, l.cache_read_tokens, l.total_tokens,
                       l.actual_cost, l.duration_ms, l.first_token_ms, l.created_at
                FROM usage_logs l
                LEFT JOIN api_keys k ON k.id = l.api_key_id
                LEFT JOIN groups g ON g.id = l.group_id
                WHERE l.user_id = $1
                  AND ($2::bigint IS NULL OR l.api_key_id = $2)
                  AND ($3::text IS NULL OR k.name ILIKE $3 ESCAPE '\')
                  AND ($4::text IS NULL OR l.model = $4)
                  AND ($5::text IS NULL OR l.inbound_endpoint = $5)
                  AND ($6::bool IS NULL OR l.stream = $6)
                ORDER BY l.created_at DESC, l.id DESC
                LIMIT $7 OFFSET $8
                "#,
            )
            .bind(user.user_id)
            .bind(q.api_key_id)
            .bind(&key_name_like)
            .bind(&model_exact)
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
        let cache_key = format!("member:{}:{since_days:?}", user.user_id);
        if let Some(cached) = state.filter_options_l1.get(&cache_key) {
            return Ok(Some(cached));
        }
        if state.filter_options_sf.len() > 256 {
            state
                .filter_options_sf
                .retain(|_, v| Arc::strong_count(v) > 1);
        }
        let sf = state
            .filter_options_sf
            .entry(cache_key.clone())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone();
        let _g = sf.lock().await;
        if let Some(cached) = state.filter_options_l1.get(&cache_key) {
            return Ok(Some(cached));
        }
        let models = if let Some(ts) = since_ts {
            sqlx::query_scalar::<_, String>(
                "SELECT DISTINCT model FROM usage_logs WHERE user_id = $1 AND created_at >= $2 AND created_at <= $3 ORDER BY model ASC LIMIT 100",
            )
            .bind(user.user_id)
            .bind(ts)
            .bind(upper_ts)
            .fetch_all(&state.db)
            .await
            .unwrap_or_default()
        } else {
            sqlx::query_scalar::<_, String>(
                "SELECT DISTINCT model FROM usage_logs WHERE user_id = $1 ORDER BY model ASC LIMIT 100",
            )
            .bind(user.user_id)
            .fetch_all(&state.db)
            .await
            .unwrap_or_default()
        };
        let opts = json!({ "models": models, "endpoints": KNOWN_INBOUND_ENDPOINTS });
        state.filter_options_l1.insert(cache_key, opts.clone());
        Ok(Some(opts))
    };

    let (total, rows, filter_options) = tokio::try_join!(count_fut, rows_fut, filter_opts_fut)
        .map_err(|e| AppError::Database(e.to_string()))?;

    let items: Vec<serde_json::Value> = rows
        .into_iter()
        .map(|r| {
            json!({
                "id": r.get::<uuid::Uuid, _>("id"),
                "request_id": r.get::<String, _>("request_id"),
                "api_key_id": r.get::<i64, _>("api_key_id"),
                "api_key_name": r.get::<Option<String>, _>("api_key_name"),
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

/// Strictly sanitized member error logs with full filter support & deterministic pagination (R2-138, R2-260).
pub async fn list_member_errors(
    State(state): State<AppState>,
    user: AuthUser,
    AppQuery(q): AppQuery<PageQuery>,
) -> ApiResult<Json<serde_json::Value>> {
    let (page, limit, offset) = safe_pagination(q.page, q.page_size, 50);
    if let Some(ref s) = q.model {
        reject_nul_bytes("model", s)?;
    }
    if let Some(ref s) = q.endpoint {
        reject_nul_bytes("endpoint", s)?;
    }
    if let Some(ref s) = q.request_id {
        reject_nul_bytes("request_id", s)?;
    }
    if let Some(ref s) = q.error_category {
        reject_nul_bytes("error_category", s)?;
    }
    let model_exact = normalize_opt_exact(q.model.as_deref());
    let endpoint_exact = normalize_opt_exact(q.endpoint.as_deref());
    let request_id_like = normalize_opt_like(q.request_id.as_deref());
    let error_category_exact = normalize_opt_exact(q.error_category.as_deref());
    let since_days = parse_range_days_strict(q.range.as_deref(), Some(7))?;
    let now_ts = Utc::now();
    let since_ts = since_days.map(|d| now_ts - chrono::Duration::days(i64::from(d)));
    let upper_ts = now_ts + chrono::Duration::seconds(60);

    let (total, rows) = if let Some(ts) = since_ts {
        let count_fut = sqlx::query_scalar::<_, i64>(
            r#"
            SELECT COUNT(*)::bigint
            FROM ops_error_logs e
            WHERE e.user_id = $1 AND e.created_at >= $2 AND e.created_at <= $6 AND e.count_in_sla = TRUE
              AND ($3::bigint IS NULL OR e.api_key_id = $3)
              AND ($4::text IS NULL OR e.model = $4)
              AND ($5::text IS NULL OR e.endpoint = $5)
              AND ($7::int IS NULL OR e.status_code = $7)
              AND ($8::text IS NULL OR e.request_id ILIKE $8 ESCAPE '\')
              AND ($9::text IS NULL OR e.error_category = $9)
            "#,
        )
        .bind(user.user_id)
        .bind(ts)
        .bind(q.api_key_id)
        .bind(&model_exact)
        .bind(&endpoint_exact)
        .bind(upper_ts)
        .bind(q.status_code)
        .bind(&request_id_like)
        .bind(&error_category_exact)
        .fetch_one(&state.db);
        let rows_fut = sqlx::query(
            r#"
            SELECT e.id, e.request_id, e.api_key_id, k.name AS api_key_name,
                   e.group_id, g.name AS group_name,
                   e.model, e.endpoint, e.status_code, e.error_phase, e.error_category,
                   e.user_safe_category, e.user_safe_message, e.duration_ms,
                   e.client_ip, e.user_agent, e.created_at
            FROM ops_error_logs e
            LEFT JOIN api_keys k ON k.id = e.api_key_id
            LEFT JOIN groups g ON g.id = e.group_id
            WHERE e.user_id = $1 AND e.created_at >= $2 AND e.created_at <= $8 AND e.count_in_sla = TRUE
              AND ($3::bigint IS NULL OR e.api_key_id = $3)
              AND ($4::text IS NULL OR e.model = $4)
              AND ($5::text IS NULL OR e.endpoint = $5)
              AND ($9::int IS NULL OR e.status_code = $9)
              AND ($10::text IS NULL OR e.request_id ILIKE $10 ESCAPE '\')
              AND ($11::text IS NULL OR e.error_category = $11)
            ORDER BY e.created_at DESC, e.id DESC
            LIMIT $6 OFFSET $7
            "#,
        )
        .bind(user.user_id)
        .bind(ts)
        .bind(q.api_key_id)
        .bind(&model_exact)
        .bind(&endpoint_exact)
        .bind(limit)
        .bind(offset)
        .bind(upper_ts)
        .bind(q.status_code)
        .bind(&request_id_like)
        .bind(&error_category_exact)
        .fetch_all(&state.db);
        tokio::try_join!(count_fut, rows_fut).map_err(|e| AppError::Database(e.to_string()))?
    } else {
        let count_fut = sqlx::query_scalar::<_, i64>(
            r#"
            SELECT COUNT(*)::bigint
            FROM ops_error_logs e
            WHERE e.user_id = $1 AND e.count_in_sla = TRUE
              AND ($2::bigint IS NULL OR e.api_key_id = $2)
              AND ($3::text IS NULL OR e.model = $3)
              AND ($4::text IS NULL OR e.endpoint = $4)
              AND ($5::int IS NULL OR e.status_code = $5)
              AND ($6::text IS NULL OR e.request_id ILIKE $6 ESCAPE '\')
              AND ($7::text IS NULL OR e.error_category = $7)
            "#,
        )
        .bind(user.user_id)
        .bind(q.api_key_id)
        .bind(&model_exact)
        .bind(&endpoint_exact)
        .bind(q.status_code)
        .bind(&request_id_like)
        .bind(&error_category_exact)
        .fetch_one(&state.db);
        let rows_fut = sqlx::query(
            r#"
            SELECT e.id, e.request_id, e.api_key_id, k.name AS api_key_name,
                   e.group_id, g.name AS group_name,
                   e.model, e.endpoint, e.status_code, e.error_phase, e.error_category,
                   e.user_safe_category, e.user_safe_message, e.duration_ms,
                   e.client_ip, e.user_agent, e.created_at
            FROM ops_error_logs e
            LEFT JOIN api_keys k ON k.id = e.api_key_id
            LEFT JOIN groups g ON g.id = e.group_id
            WHERE e.user_id = $1 AND e.count_in_sla = TRUE
              AND ($2::bigint IS NULL OR e.api_key_id = $2)
              AND ($3::text IS NULL OR e.model = $3)
              AND ($4::text IS NULL OR e.endpoint = $4)
              AND ($7::int IS NULL OR e.status_code = $7)
              AND ($8::text IS NULL OR e.request_id ILIKE $8 ESCAPE '\')
              AND ($9::text IS NULL OR e.error_category = $9)
            ORDER BY e.created_at DESC, e.id DESC
            LIMIT $5 OFFSET $6
            "#,
        )
        .bind(user.user_id)
        .bind(q.api_key_id)
        .bind(&model_exact)
        .bind(&endpoint_exact)
        .bind(limit)
        .bind(offset)
        .bind(q.status_code)
        .bind(&request_id_like)
        .bind(&error_category_exact)
        .fetch_all(&state.db);
        tokio::try_join!(count_fut, rows_fut).map_err(|e| AppError::Database(e.to_string()))?
    };

    let items: Vec<serde_json::Value> = rows
        .into_iter()
        .map(|r| {
            json!({
                "id": r.get::<uuid::Uuid, _>("id"),
                "request_id": r.get::<String, _>("request_id"),
                "api_key_id": r.get::<Option<i64>, _>("api_key_id"),
                "api_key_name": r.get::<Option<String>, _>("api_key_name"),
                "group_id": r.get::<Option<i64>, _>("group_id"),
                "group_name": r.get::<Option<String>, _>("group_name"),
                "model": r.get::<Option<String>, _>("model"),
                "endpoint": r.get::<String, _>("endpoint"),
                "status_code": r.get::<i32, _>("status_code"),
                "error_phase": r.get::<String, _>("error_phase"),
                "error_category": r.get::<String, _>("error_category"),
                "category": r.get::<String, _>("user_safe_category"),
                "message": r.get::<String, _>("user_safe_message"),
                "duration_ms": r.get::<i32, _>("duration_ms"),
                "client_ip": r.get::<Option<String>, _>("client_ip"),
                "user_agent": r.get::<Option<String>, _>("user_agent"),
                "created_at": r.get::<DateTime<Utc>, _>("created_at"),
            })
        })
        .collect();

    Ok(Json(
        json!({ "items": items, "total": total, "page": page, "page_size": limit }),
    ))
}
