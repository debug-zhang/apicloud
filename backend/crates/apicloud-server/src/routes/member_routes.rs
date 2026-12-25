use apicloud_core::crypto::{
    constant_time_eq, derive_hmac_subkey, generate_api_key, hmac_sha256, mask_api_key,
};
use apicloud_core::error::AppError;
use apicloud_core::validation::{
    business_day_midnight_epoch, business_week_monday_midnight_epoch, effective_calendar_usage,
    effective_rolling_5h_usage, normalize_and_validate_ip_acl_entry, safe_pagination,
    validate_quota_limit,
};
use apicloud_redis::cache::{InvalidationEvent, publish_invalidation};
use apicloud_redis::state::{check_ip_rate_limit, delete_api_key_quota_cache};
use axum::extract::{Path, Query, State};
use axum::Json;
use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::json;
use sqlx::Row;
use std::collections::HashSet;
use tracing::warn;

use crate::auth::{AuthUser, OptionalPeerAddr, extract_real_ip_with_peer};
use crate::http_error::ApiResult;
use crate::routes::auth_routes::load_user_profile_json;
use crate::state::AppState;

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
        if let Err(e) = apicloud_redis::lua::update_quota_limits_in_place(
            &state.redis,
            &apicloud_redis::lua::user_quota_key(user_id),
            apicloud_core::validation::optional_limit_to_redis_micros(q5)?,
            apicloud_core::validation::optional_limit_to_redis_micros(q1)?,
            apicloud_core::validation::optional_limit_to_redis_micros(q7)?,
            apicloud_core::validation::optional_limit_to_redis_micros(qt)?,
        )
        .await
        {
            warn!(user_id, error = %e, "Failed to sync user quota limits to Redis in-place");
        }
    }
    Ok(())
}

fn verify_team_join_code(aes_key: &[u8; 32], team_id: i64, provided: &str, stored: Option<&[u8]>) -> bool {
    let Some(stored_bytes) = stored else {
        return false;
    };
    let msg = format!("team_join:{team_id}:{provided}");
    let subkey = derive_hmac_subkey(aes_key, "join_code");
    let new_hash = hmac_sha256(&subkey, &msg);
    let legacy_hash = hmac_sha256(aes_key, &msg);
    constant_time_eq(stored_bytes, &new_hash) || constant_time_eq(stored_bytes, &legacy_hash)
}

#[derive(Debug, Deserialize)]
pub struct JoinTeamReq {
    pub team_id: i64,
    pub join_code: Option<String>,
}

/// Self-service team join during onboarding (only when user does not yet belong to a team).
/// Respects team `join_policy` (`open` | `approval` | `join_code`) and `inherit_default_quota_on_open_join`.
pub async fn join_team(
    State(state): State<AppState>,
    OptionalPeerAddr(peer): OptionalPeerAddr,
    user: AuthUser,
    headers: axum::http::HeaderMap,
    Json(req): Json<JoinTeamReq>,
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
    {
        return Err(AppError::rate_limited(
            "TEAM_JOIN_RATE_LIMITED",
            "Too many team join attempts, please try again later",
            Some(60),
        )
        .into());
    }

    let mut tx = state
        .db
        .begin()
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    // Serialize concurrent join attempts per user to avoid unique constraint races & enforce status guard (F-002)
    let user_row = sqlx::query(
        "SELECT status, role, quota_customized FROM users WHERE id = $1 AND deleted_at IS NULL FOR UPDATE",
    )
    .bind(user.user_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?
    .ok_or_else(|| AppError::unauthorized("USER_NOT_FOUND", "User account no longer exists"))?;

    let prev_user_status: String = user_row.get("status");
    let user_role: String = user_row.get("role");
    let quota_customized: bool = user_row.get("quota_customized");
    if prev_user_status == "disabled" {
        return Err(AppError::forbidden("USER_DISABLED", "User account is disabled").into());
    }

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
            if !verify_team_join_code(&state.aes_key, req.team_id, provided, stored.as_deref()) {
                return Err(AppError::forbidden("INVALID_JOIN_CODE", "Invalid team join code").into());
            }
            ("active", "active", true)
        }
        "open" => {
            let inherit: bool = t.get("inherit_default_quota_on_open_join");
            ("active", "active", inherit)
        }
        // Default: "approval" — prevents cross-department unauthorized access
        _ => ("pending", "pending_team", false),
    };

    let existing: Option<(i64, String)> = sqlx::query_as(
        "SELECT team_id, join_status FROM team_members WHERE user_id = $1 FOR UPDATE",
    )
    .bind(user.user_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;

    if let Some((existing_team_id, existing_status)) = existing {
        if existing_status == "active" {
            return Err(AppError::conflict(
                "ALREADY_IN_TEAM",
                "You already belong to a team; contact an administrator to change teams",
            )
            .into());
        }
        if existing_team_id == req.team_id {
            tx.rollback().await.ok();
            let profile = load_user_profile_json(&state, user.user_id).await?;
            return Ok(Json(json!({
                "joined": true,
                "join_status": existing_status,
                "user": profile,
            })));
        }
    }

    // Super-admins bypass pending approval so they never self-lock their own status
    let effective_join_status = if user_role == "admin" { "active" } else { join_status };
    let effective_user_status = if user_role == "admin" { "active" } else { user_status };

    // Withdraw any previous pending join request before joining the newly selected team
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
        // Lift initial registration fail-closed quota_limit_7d = 0 ONLY if admin never customized quotas (F-079)
        let lift_initial_zero = prev_user_status == "pending_team" && !quota_customized;
        sqlx::query(
            r#"
            UPDATE users
            SET status = CASE WHEN role = 'admin' THEN status ELSE $2 END,
                quota_limit_7d = CASE WHEN $3 AND quota_limit_7d = 0 THEN NULL ELSE quota_limit_7d END,
                updated_at = now()
            WHERE id = $1
            "#,
        )
        .bind(user.user_id)
        .bind(effective_user_status)
        .bind(lift_initial_zero)
        .execute(&mut *tx)
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;
    } else {
        sqlx::query("UPDATE users SET status = $2, updated_at = now() WHERE id = $1")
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
    if let Err(e) = publish_invalidation(&state.redis, &InvalidationEvent::AuthAll).await {
        warn!(user_id = user.user_id, error = %e, "Failed to broadcast AuthAll after team join");
    }

    let _ = apicloud_db::repos::record_audit_log(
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
    .await;

    let profile = load_user_profile_json(&state, user.user_id).await?;
    Ok(Json(json!({
        "joined": true,
        "join_status": effective_join_status,
        "user": profile,
    })))
}

/// Self-service team switch from Profile Settings:
/// Leaves current team (revoking any previous TL role), disables API keys bound to pools not
/// accessible in the target team, records an audit log, and joins the target team according to its `join_policy`.
pub async fn switch_team(
    State(state): State<AppState>,
    OptionalPeerAddr(peer): OptionalPeerAddr,
    user: AuthUser,
    headers: axum::http::HeaderMap,
    Json(req): Json<JoinTeamReq>,
) -> ApiResult<Json<serde_json::Value>> {
    let ip = extract_real_ip_with_peer(&headers, state.cfg.trust_proxy_headers, peer);
    if !check_ip_rate_limit(&state.redis, "team_switch_ip", &ip, 20, 300).await?
        || !check_ip_rate_limit(
            &state.redis,
            "team_switch_user",
            &user.user_id.to_string(),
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

    let mut tx = state
        .db
        .begin()
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    // Serialize concurrent team switch attempts per user & enforce disabled guard (F-002)
    let user_row = sqlx::query(
        "SELECT status, role, quota_customized FROM users WHERE id = $1 AND deleted_at IS NULL FOR UPDATE",
    )
    .bind(user.user_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?
    .ok_or_else(|| AppError::unauthorized("USER_NOT_FOUND", "User account no longer exists"))?;

    let prev_user_status: String = user_row.get("status");
    let user_role: String = user_row.get("role");
    let quota_customized: bool = user_row.get("quota_customized");
    if prev_user_status == "disabled" {
        return Err(AppError::forbidden("USER_DISABLED", "User account is disabled").into());
    }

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
            if !verify_team_join_code(&state.aes_key, req.team_id, provided, stored.as_deref()) {
                return Err(AppError::forbidden("INVALID_JOIN_CODE", "Invalid team join code").into());
            }
            ("active", "active", true)
        }
        "open" => {
            let inherit: bool = t.get("inherit_default_quota_on_open_join");
            ("active", "active", inherit)
        }
        _ => ("pending", "pending_team", false),
    };

    // Super-admins join directly as active so switching to an approval team never self-locks
    let effective_join_status = if user_role == "admin" { "active" } else { join_status };
    let effective_user_status = if user_role == "admin" { "active" } else { user_status };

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
                return Err(AppError::bad_request(
                    "SAME_TEAM",
                    "You are already an active member of this team",
                )
                .into());
            }
            (Some(cur_tid), Some(cur_role.clone()))
        }
        None => (None, None),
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
    // Super-admins can access all pools, so only disable for non-admin users.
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

    // Security invariant (F-001 / P0):
    // 1. Switching to an approval team sets status='pending_team' (which blocks all inference via user_status != 'active'),
    //    WITHOUT wiping the user's existing quota_limit_7d to 0.
    // 2. Self-service team switching NEVER overwrites admin-customized quotas (quota_customized = TRUE)
    //    and NEVER lifts a non-initial quota_limit_7d = 0 to NULL (unlimited).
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
        // Lift initial registration fail-closed quota_limit_7d = 0 ONLY when user never had an active team
        // and admin never customized quotas (old_team_id.is_none() && prev_user_status == "pending_team" && !quota_customized).
        let lift_initial_zero =
            old_team_id.is_none() && prev_user_status == "pending_team" && !quota_customized;
        sqlx::query(
            r#"
            UPDATE users
            SET status = CASE WHEN role = 'admin' THEN status ELSE $2 END,
                quota_limit_7d = CASE WHEN $3 AND quota_limit_7d = 0 THEN NULL ELSE quota_limit_7d END,
                updated_at = now()
            WHERE id = $1
            "#,
        )
        .bind(user.user_id)
        .bind(effective_user_status)
        .bind(lift_initial_zero)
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
        if let Err(e) =
            publish_invalidation(&state.redis, &InvalidationEvent::AuthKey { key_hash_hex: hex_hash }).await
        {
            warn!(user_id = user.user_id, error = %e, "Failed to broadcast AuthKey invalidation on team switch");
        }
    }
    state.caches.invalidate_all_auth();
    if let Err(e) = publish_invalidation(&state.redis, &InvalidationEvent::AuthAll).await {
        warn!(user_id = user.user_id, error = %e, "Failed to broadcast AuthAll after team switch");
    }

    let _ = apicloud_db::repos::record_audit_log(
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
    .await;

    let profile = load_user_profile_json(&state, user.user_id).await?;
    Ok(Json(json!({
        "switched": true,
        "join_status": effective_join_status,
        "disabled_key_count": disabled_key_count,
        "user": profile,
    })))
}

/// Aggregated single-RTT member dashboard (profile + quotas + today/total + daily trend + model breakdown).
pub async fn get_member_dashboard(
    State(state): State<AppState>,
    user: AuthUser,
) -> ApiResult<Json<serde_json::Value>> {
    let today_start_dt = DateTime::<Utc>::from_timestamp(
        business_day_midnight_epoch(Utc::now(), state.cfg.timezone),
        0,
    )
    .unwrap_or_else(Utc::now);

    let profile_fut = load_user_profile_json(&state, user.user_id);

    // Partition-pruned today query (F-083 / DB-21) + 90-day bounded totals (with authoritative usage_total from profile)
    let today_fut = async {
        sqlx::query(
            r#"
            SELECT COUNT(*)::bigint AS today_requests,
                   COALESCE(SUM(input_tokens), 0)::bigint AS today_input_tokens,
                   COALESCE(SUM(output_tokens), 0)::bigint AS today_output_tokens,
                   COALESCE(SUM(cache_read_tokens), 0)::bigint AS today_cache_read_tokens,
                   COALESCE(SUM(total_tokens), 0)::bigint AS today_total_tokens,
                   COALESCE(SUM(actual_cost), 0) AS today_actual_cost,
                   COALESCE(AVG(duration_ms)::float8, 0) AS avg_duration_ms
            FROM usage_logs
            WHERE user_id = $1 AND created_at >= $2
            "#,
        )
        .bind(user.user_id)
        .bind(today_start_dt)
        .fetch_one(&state.db)
        .await
        .map_err(|e| AppError::Database(e.to_string()))
    };

    let total_fut = async {
        sqlx::query(
            r#"
            SELECT COUNT(*)::bigint AS total_requests,
                   COALESCE(SUM(input_tokens), 0)::bigint AS total_input_tokens,
                   COALESCE(SUM(output_tokens), 0)::bigint AS total_output_tokens,
                   COALESCE(SUM(cache_read_tokens), 0)::bigint AS total_cache_read_tokens,
                   COALESCE(SUM(total_tokens), 0)::bigint AS total_total_tokens,
                   COALESCE(SUM(actual_cost), 0) AS total_actual_cost
            FROM usage_logs
            WHERE user_id = $1 AND created_at >= now() - interval '90 days'
            "#,
        )
        .bind(user.user_id)
        .fetch_one(&state.db)
        .await
        .map_err(|e| AppError::Database(e.to_string()))
    };

    let daily_fut = async {
        sqlx::query(
            r#"
            SELECT to_char(date_trunc('day', created_at AT TIME ZONE $2), 'YYYY-MM-DD') AS day,
                   COUNT(*) AS requests,
                   COALESCE(SUM(input_tokens), 0)::bigint AS input_tokens,
                   COALESCE(SUM(output_tokens), 0)::bigint AS output_tokens,
                   COALESCE(SUM(cache_read_tokens), 0)::bigint AS cache_read_tokens,
                   COALESCE(SUM(total_tokens), 0)::bigint AS total_tokens,
                   COALESCE(SUM(actual_cost), 0) AS actual_cost
            FROM usage_logs
            WHERE user_id = $1 AND created_at >= now() - interval '30 days'
            GROUP BY 1 ORDER BY 1 DESC
            "#,
        )
        .bind(user.user_id)
        .bind(state.cfg.timezone.name())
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
            WHERE user_id = $1 AND created_at >= now() - interval '30 days'
            GROUP BY model ORDER BY total_tokens DESC
            "#,
        )
        .bind(user.user_id)
        .fetch_all(&state.db)
        .await
        .map_err(|e| AppError::Database(e.to_string()))
    };

    let (profile, today_row, total_row, daily_rows, model_rows) =
        tokio::try_join!(profile_fut, today_fut, total_fut, daily_fut, model_fut)?;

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

    let profile_usage_total = profile
        .pointer("/quota/usage_total")
        .cloned()
        .unwrap_or_else(|| json!(total_row.get::<Decimal, _>("total_actual_cost")));

    Ok(Json(json!({
        "profile": profile,
        "today": {
            "requests": today_row.get::<i64, _>("today_requests"),
            "input_tokens": today_row.get::<i64, _>("today_input_tokens"),
            "output_tokens": today_row.get::<i64, _>("today_output_tokens"),
            "cache_read_tokens": today_row.get::<i64, _>("today_cache_read_tokens"),
            "total_tokens": today_row.get::<i64, _>("today_total_tokens"),
            "actual_cost": today_row.get::<Decimal, _>("today_actual_cost"),
            "avg_duration_ms": today_row.get::<f64, _>("avg_duration_ms"),
        },
        "total": {
            "requests": total_row.get::<i64, _>("total_requests"),
            "input_tokens": total_row.get::<i64, _>("total_input_tokens"),
            "output_tokens": total_row.get::<i64, _>("total_output_tokens"),
            "cache_read_tokens": total_row.get::<i64, _>("total_cache_read_tokens"),
            "total_tokens": total_row.get::<i64, _>("total_total_tokens"),
            "actual_cost": profile_usage_total,
        },
        "daily_usage": daily,
        "model_stats": models,
    })))
}

/// List routing groups allowed for the current user's active team (or all active groups for Admin).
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
            JOIN teams t ON t.id = tm.team_id AND t.deleted_at IS NULL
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
) -> ApiResult<Json<serde_json::Value>> {
    let rows = sqlx::query(
        r#"
        SELECT k.id, k.name, k.key_prefix, k.key_last4, k.group_id, g.name AS group_name,
               g.rate_multiplier, k.status, k.quota_limit, k.quota_used,
               k.rate_limit_5h, k.rate_limit_1d, k.rate_limit_7d,
               k.usage_5h, k.usage_1d, k.usage_7d,
               k.window_5h_start, k.window_1d_start, k.window_7d_start,
               k.expires_at, k.ip_whitelist, k.ip_blacklist, k.last_used_at, k.created_at
        FROM api_keys k
        JOIN groups g ON g.id = k.group_id AND g.deleted_at IS NULL
        WHERE k.user_id = $1 AND k.deleted_at IS NULL
        ORDER BY k.created_at DESC
        LIMIT 500
        "#,
    )
    .bind(user.user_id)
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

    Ok(Json(json!({ "keys": items })))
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

/// Create a new user API key.
/// Strictly blocks users without an active team (`403 TEAM_REQUIRED`) and returns plaintext ONCE.
pub async fn create_member_key(
    State(state): State<AppState>,
    user: AuthUser,
    Json(req): Json<CreateKeyReq>,
) -> ApiResult<Json<serde_json::Value>> {
    let name = req.name.trim();
    let name_chars = name.chars().count();
    if name_chars == 0 || name_chars > 80 {
        return Err(AppError::bad_request("INVALID_KEY_NAME", "Key name must be 1-80 characters").into());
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
    if req.ip_whitelist.len() > 64 || req.ip_blacklist.len() > 64 {
        return Err(AppError::bad_request(
            "IP_ACL_TOO_LARGE",
            "IP whitelist and blacklist may contain at most 64 entries each",
        )
        .into());
    }
    let mut clean_whitelist = Vec::with_capacity(req.ip_whitelist.len());
    let mut wl_set = HashSet::new();
    for raw in &req.ip_whitelist {
        let norm = normalize_and_validate_ip_acl_entry(raw)?;
        if wl_set.insert(norm.clone()) {
            clean_whitelist.push(norm);
        }
    }
    let mut clean_blacklist = Vec::with_capacity(req.ip_blacklist.len());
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

    let target_group_id = if user.role == apicloud_core::domain::SystemRole::Admin {
        match req.group_id {
            Some(gid) => {
                let exists: Option<(i64,)> = sqlx::query_as(
                    "SELECT id FROM groups WHERE id = $1 AND deleted_at IS NULL AND status = 'active'",
                )
                .bind(gid)
                .fetch_optional(&state.db)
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
                let (gid,): (i64,) = sqlx::query_as(
                    "SELECT id FROM groups WHERE deleted_at IS NULL AND status = 'active' ORDER BY sort_order ASC, id ASC LIMIT 1",
                )
                .fetch_one(&state.db)
                .await
                .map_err(|_| AppError::bad_request("NO_ACTIVE_GROUP", "No active routing group available"))?;
                gid
            }
        }
    } else {
        // Non-admin member MUST belong to an active team!
        let tm = sqlx::query(
            r#"
            SELECT tm.team_id, t.default_group_id
            FROM team_members tm
            JOIN teams t ON t.id = tm.team_id AND t.deleted_at IS NULL AND t.status = 'active'
            WHERE tm.user_id = $1 AND tm.join_status = 'active'
            "#,
        )
        .bind(user.user_id)
        .fetch_optional(&state.db)
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

        let Some(tm_row) = tm else {
            return Err(AppError::forbidden(
                "TEAM_REQUIRED",
                "You must join an active team before creating API keys",
            )
            .into());
        };
        let team_id: i64 = tm_row.get("team_id");
        let default_gid: Option<i64> = tm_row.get("default_group_id");
        let gid = req.group_id.or(default_gid).ok_or_else(|| {
            AppError::bad_request("GROUP_REQUIRED", "Your team has no routing pool assigned yet")
        })?;

        // Verify requested group belongs to the member's team
        let allowed: Option<(i64,)> = sqlx::query_as(
            r#"
            SELECT g.id FROM groups g
            LEFT JOIN team_groups tg ON tg.group_id = g.id AND tg.team_id = $1
            JOIN teams t ON t.id = $1
            WHERE g.id = $2 AND g.deleted_at IS NULL AND g.status = 'active'
              AND (tg.team_id IS NOT NULL OR t.default_group_id = g.id)
            "#,
        )
        .bind(team_id)
        .bind(gid)
        .fetch_optional(&state.db)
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

    let r = sqlx::query(
        r#"
        INSERT INTO api_keys (
            user_id, group_id, name, key_hash, key_prefix, key_last4,
            quota_limit, rate_limit_5h, rate_limit_1d, rate_limit_7d,
            expires_at, ip_whitelist, ip_blacklist
        ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)
        RETURNING id, created_at
        "#,
    )
    .bind(user.user_id)
    .bind(target_group_id)
    .bind(name)
    .bind(key_hash.as_slice())
    .bind(&key_prefix)
    .bind(&key_last4)
    .bind(quota_limit)
    .bind(rl_5h)
    .bind(rl_1d)
    .bind(rl_7d)
    .bind(req.expires_at)
    .bind(json!(clean_whitelist))
    .bind(json!(clean_blacklist))
    .fetch_one(&state.db)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;

    Ok(Json(json!({
        "id": r.get::<i64, _>("id"),
        "name": name,
        "key": plaintext, // Shown ONCE at creation!
        "masked_key": mask_api_key(&key_prefix, &key_last4),
        "group_id": target_group_id,
        "created_at": r.get::<DateTime<Utc>, _>("created_at"),
    })))
}

pub async fn delete_member_key(
    State(state): State<AppState>,
    OptionalPeerAddr(peer): OptionalPeerAddr,
    headers: axum::http::HeaderMap,
    user: AuthUser,
    Path(key_id): Path<i64>,
) -> ApiResult<Json<serde_json::Value>> {
    let row: Option<(Vec<u8>,)> = sqlx::query_as(
        "UPDATE api_keys SET deleted_at = now(), status = 'disabled', updated_at = now() WHERE id = $1 AND user_id = $2 AND deleted_at IS NULL RETURNING key_hash",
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
    if let Err(e) =
        publish_invalidation(&state.redis, &InvalidationEvent::AuthKey { key_hash_hex: hash_hex }).await
    {
        warn!(key_id, error = %e, "Failed to broadcast AuthKey invalidation after key deletion");
    }
    let ip = extract_real_ip_with_peer(&headers, state.cfg.trust_proxy_headers, peer);
    let _ = apicloud_db::repos::record_audit_log(
        &state.db,
        Some(user.user_id),
        &user.email,
        "api_key.delete",
        "api_key",
        Some(&key_id.to_string()),
        json!({ "key_id": key_id }),
        Some(&ip),
    )
    .await;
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
    pub group_id: Option<i64>,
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

fn default_page() -> i64 {
    1
}
fn default_page_size() -> i64 {
    20
}

pub async fn list_member_usage(
    State(state): State<AppState>,
    user: AuthUser,
    Query(q): Query<PageQuery>,
) -> ApiResult<Json<serde_json::Value>> {
    let (page, limit, offset) = safe_pagination(q.page, q.page_size, 100);

    let model_exact = normalize_opt_exact(q.model.as_deref());
    let endpoint_exact = normalize_opt_exact(q.endpoint.as_deref());
    let key_name_like = normalize_opt_like(q.api_key_name.as_deref());
    let since_days = range_to_interval_days(q.range.as_deref());
    let since_ts = since_days.map(|d| Utc::now() - chrono::Duration::days(i64::from(d)));

    // Split bounded vs unbounded queries so PostgreSQL preserves partition pruning on `created_at >= $n`
    // and skip `LEFT JOIN api_keys` in COUNT(*) when `key_name_like` is None (F-083).
    let count_fut = async {
        match (since_ts, &key_name_like) {
            (Some(ts), None) => {
                sqlx::query_scalar::<_, i64>(
                    r#"
                    SELECT COUNT(*)::bigint
                    FROM usage_logs l
                    WHERE l.user_id = $1
                      AND l.created_at >= $2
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
                  AND ($3::bigint IS NULL OR l.api_key_id = $3)
                  AND ($4::text IS NULL OR k.name ILIKE $4 ESCAPE '\')
                  AND ($5::text IS NULL OR l.model = $5)
                  AND ($6::text IS NULL OR l.inbound_endpoint = $6)
                  AND ($7::bool IS NULL OR l.stream = $7)
                ORDER BY l.created_at DESC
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
                ORDER BY l.created_at DESC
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
        let (models_res, endpoints_res) = if let Some(ts) = since_ts {
            let m = sqlx::query_scalar::<_, String>(
                "SELECT DISTINCT model FROM usage_logs WHERE user_id = $1 AND created_at >= $2 ORDER BY model ASC LIMIT 100",
            )
            .bind(user.user_id)
            .bind(ts)
            .fetch_all(&state.db);
            let e = sqlx::query_scalar::<_, String>(
                "SELECT DISTINCT inbound_endpoint FROM usage_logs WHERE user_id = $1 AND created_at >= $2 ORDER BY inbound_endpoint ASC LIMIT 50",
            )
            .bind(user.user_id)
            .bind(ts)
            .fetch_all(&state.db);
            tokio::join!(m, e)
        } else {
            let m = sqlx::query_scalar::<_, String>(
                "SELECT DISTINCT model FROM usage_logs WHERE user_id = $1 ORDER BY model ASC LIMIT 100",
            )
            .bind(user.user_id)
            .fetch_all(&state.db);
            let e = sqlx::query_scalar::<_, String>(
                "SELECT DISTINCT inbound_endpoint FROM usage_logs WHERE user_id = $1 ORDER BY inbound_endpoint ASC LIMIT 50",
            )
            .bind(user.user_id)
            .fetch_all(&state.db);
            tokio::join!(m, e)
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

/// Strictly sanitized member error logs (zero account/proxy/upstream leakage).
pub async fn list_member_errors(
    State(state): State<AppState>,
    user: AuthUser,
    Query(q): Query<PageQuery>,
) -> ApiResult<Json<serde_json::Value>> {
    let (page, limit, offset) = safe_pagination(q.page, q.page_size, 50);
    let since_days = match q.range.as_deref().map(str::trim) {
        Some("all") => None,
        Some(_) => range_to_interval_days(q.range.as_deref()).or(Some(7)),
        None => Some(7),
    };
    let since_ts = since_days.map(|d| Utc::now() - chrono::Duration::days(i64::from(d)));

    let (total, rows) = if let Some(ts) = since_ts {
        let count_fut = sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*)::bigint FROM ops_error_logs WHERE user_id = $1 AND created_at >= $2",
        )
        .bind(user.user_id)
        .bind(ts)
        .fetch_one(&state.db);
        let rows_fut = sqlx::query(
            r#"
            SELECT id, request_id, model, endpoint, status_code,
                   user_safe_category, user_safe_message, duration_ms, created_at
            FROM ops_error_logs
            WHERE user_id = $1 AND created_at >= $2
            ORDER BY created_at DESC
            LIMIT $3 OFFSET $4
            "#,
        )
        .bind(user.user_id)
        .bind(ts)
        .bind(limit)
        .bind(offset)
        .fetch_all(&state.db);
        tokio::try_join!(count_fut, rows_fut).map_err(|e| AppError::Database(e.to_string()))?
    } else {
        let count_fut = sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*)::bigint FROM ops_error_logs WHERE user_id = $1",
        )
        .bind(user.user_id)
        .fetch_one(&state.db);
        let rows_fut = sqlx::query(
            r#"
            SELECT id, request_id, model, endpoint, status_code,
                   user_safe_category, user_safe_message, duration_ms, created_at
            FROM ops_error_logs
            WHERE user_id = $1
            ORDER BY created_at DESC
            LIMIT $2 OFFSET $3
            "#,
        )
        .bind(user.user_id)
        .bind(limit)
        .bind(offset)
        .fetch_all(&state.db);
        tokio::try_join!(count_fut, rows_fut).map_err(|e| AppError::Database(e.to_string()))?
    };

    let items: Vec<serde_json::Value> = rows
        .into_iter()
        .map(|r| {
            json!({
                "id": r.get::<uuid::Uuid, _>("id"),
                "request_id": r.get::<String, _>("request_id"),
                "model": r.get::<Option<String>, _>("model"),
                "endpoint": r.get::<String, _>("endpoint"),
                "status_code": r.get::<i32, _>("status_code"),
                "category": r.get::<String, _>("user_safe_category"),
                "message": r.get::<String, _>("user_safe_message"),
                "duration_ms": r.get::<i32, _>("duration_ms"),
                "created_at": r.get::<DateTime<Utc>, _>("created_at"),
            })
        })
        .collect();

    Ok(Json(json!({ "items": items, "total": total, "page": page, "page_size": limit })))
}
