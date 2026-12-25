use apicloud_core::crypto::{generate_api_key, hmac_sha256, mask_api_key};
use apicloud_core::error::AppError;
use apicloud_core::validation::{
    business_day_midnight_epoch, business_week_monday_midnight_epoch, effective_calendar_usage,
    validate_quota_limit,
};
use apicloud_redis::cache::{InvalidationEvent, publish_invalidation};
use axum::extract::{Path, Query, State};
use axum::Json;
use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::json;
use sqlx::Row;

use crate::auth::AuthUser;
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
        let _ = apicloud_redis::lua::update_quota_limits_in_place(
            &state.redis,
            &apicloud_redis::lua::user_quota_key(user_id),
            apicloud_core::validation::optional_limit_to_redis_micros(q5)?,
            apicloud_core::validation::optional_limit_to_redis_micros(q1)?,
            apicloud_core::validation::optional_limit_to_redis_micros(q7)?,
            apicloud_core::validation::optional_limit_to_redis_micros(qt)?,
        )
        .await;
    }
    Ok(())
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
    user: AuthUser,
    headers: axum::http::HeaderMap,
    Json(req): Json<JoinTeamReq>,
) -> ApiResult<Json<serde_json::Value>> {
    let team = sqlx::query(
        r#"
        SELECT id, join_policy, join_code_hash, inherit_default_quota_on_open_join,
               default_quota_5h, default_quota_1d, default_quota_7d, default_quota_total,
               default_concurrency, default_rpm_limit
        FROM teams
        WHERE id = $1 AND deleted_at IS NULL AND status = 'active'
        "#,
    )
    .bind(req.team_id)
    .fetch_optional(&state.db)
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
            let provided_hash = hmac_sha256(&state.aes_key, &format!("team_join:{}:{provided}", req.team_id));
            if stored.as_deref() != Some(provided_hash.as_slice()) {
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

    let mut tx = state
        .db
        .begin()
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    // Serialize concurrent join attempts per user to avoid unique constraint races
    let (prev_user_status, user_role): (String, String) = sqlx::query_as(
        "SELECT status, role FROM users WHERE id = $1 AND deleted_at IS NULL FOR UPDATE",
    )
    .bind(user.user_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;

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

    if should_inherit_quota && user_role != "admin" {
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
        // Lift initial fail-closed quota_limit_7d = 0 when activating into an open team
        // that does not inherit default quotas.
        let lift_pending_zero = prev_user_status == "pending_team";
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
        .bind(lift_pending_zero)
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
    let _ = publish_invalidation(&state.redis, &InvalidationEvent::AuthAll).await;

    let ip = crate::auth::extract_real_ip(&headers, state.cfg.trust_proxy_headers);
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
    user: AuthUser,
    headers: axum::http::HeaderMap,
    Json(req): Json<JoinTeamReq>,
) -> ApiResult<Json<serde_json::Value>> {
    let team = sqlx::query(
        r#"
        SELECT id, name, join_policy, join_code_hash, inherit_default_quota_on_open_join,
               default_group_id, default_quota_5h, default_quota_1d, default_quota_7d,
               default_quota_total, default_concurrency, default_rpm_limit
        FROM teams
        WHERE id = $1 AND deleted_at IS NULL AND status = 'active'
        "#,
    )
    .bind(req.team_id)
    .fetch_optional(&state.db)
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
            let provided_hash =
                hmac_sha256(&state.aes_key, &format!("team_join:{}:{provided}", req.team_id));
            if stored.as_deref() != Some(provided_hash.as_slice()) {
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

    let mut tx = state
        .db
        .begin()
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    // Serialize concurrent team switch attempts per user to prevent unique constraint races
    let (prev_user_status, user_role): (String, String) = sqlx::query_as(
        "SELECT status, role FROM users WHERE id = $1 AND deleted_at IS NULL FOR UPDATE",
    )
    .bind(user.user_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;

    // Super-admins join directly as active so switching to an approval team never self-locks quota_limit_7d = 0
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

    if should_inherit_quota && user_role != "admin" {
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
                quota_limit_7d = 0,
                updated_at = now()
            WHERE id = $1 AND role != 'admin'
            "#,
        )
        .bind(user.user_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;
    } else {
        // If user was previously in pending_team (fail-closed quota_limit_7d = 0), lift the 0-cap
        // when activating into an open team that does not explicitly inherit default quotas.
        let lift_pending_zero = prev_user_status == "pending_team";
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
        .bind(lift_pending_zero)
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
        let _ = publish_invalidation(&state.redis, &InvalidationEvent::AuthKey { key_hash_hex: hex_hash }).await;
    }
    state.caches.invalidate_all_auth();
    let _ = publish_invalidation(&state.redis, &InvalidationEvent::AuthAll).await;

    let ip = crate::auth::extract_real_ip(&headers, state.cfg.trust_proxy_headers);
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

    let summary_fut = async {
        sqlx::query(
            r#"
            SELECT COUNT(*) FILTER (WHERE created_at >= $2)::bigint AS today_requests,
                   COALESCE(SUM(input_tokens) FILTER (WHERE created_at >= $2), 0)::bigint AS today_input_tokens,
                   COALESCE(SUM(output_tokens) FILTER (WHERE created_at >= $2), 0)::bigint AS today_output_tokens,
                   COALESCE(SUM(cache_read_tokens) FILTER (WHERE created_at >= $2), 0)::bigint AS today_cache_read_tokens,
                   COALESCE(SUM(total_tokens) FILTER (WHERE created_at >= $2), 0)::bigint AS today_total_tokens,
                   COALESCE(SUM(actual_cost) FILTER (WHERE created_at >= $2), 0) AS today_actual_cost,
                   COALESCE(AVG(duration_ms) FILTER (WHERE created_at >= $2)::float8, 0) AS avg_duration_ms,
                   COUNT(*)::bigint AS total_requests,
                   COALESCE(SUM(input_tokens), 0)::bigint AS total_input_tokens,
                   COALESCE(SUM(output_tokens), 0)::bigint AS total_output_tokens,
                   COALESCE(SUM(cache_read_tokens), 0)::bigint AS total_cache_read_tokens,
                   COALESCE(SUM(total_tokens), 0)::bigint AS total_total_tokens,
                   COALESCE(SUM(actual_cost), 0) AS total_actual_cost
            FROM usage_logs
            WHERE user_id = $1
            "#,
        )
        .bind(user.user_id)
        .bind(today_start_dt)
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

    Ok(Json(json!({
        "profile": profile,
        "today": {
            "requests": summary_row.get::<i64, _>("today_requests"),
            "input_tokens": summary_row.get::<i64, _>("today_input_tokens"),
            "output_tokens": summary_row.get::<i64, _>("today_output_tokens"),
            "cache_read_tokens": summary_row.get::<i64, _>("today_cache_read_tokens"),
            "total_tokens": summary_row.get::<i64, _>("today_total_tokens"),
            "actual_cost": summary_row.get::<Decimal, _>("today_actual_cost"),
            "avg_duration_ms": summary_row.get::<f64, _>("avg_duration_ms"),
        },
        "total": {
            "requests": summary_row.get::<i64, _>("total_requests"),
            "input_tokens": summary_row.get::<i64, _>("total_input_tokens"),
            "output_tokens": summary_row.get::<i64, _>("total_output_tokens"),
            "cache_read_tokens": summary_row.get::<i64, _>("total_cache_read_tokens"),
            "total_tokens": summary_row.get::<i64, _>("total_total_tokens"),
            "actual_cost": summary_row.get::<Decimal, _>("total_actual_cost"),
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
        JOIN groups g ON g.id = k.group_id
        WHERE k.user_id = $1 AND k.deleted_at IS NULL
        ORDER BY k.created_at DESC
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
                "usage_5h": r.get::<Decimal, _>("usage_5h"),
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
    if name.is_empty() || name.len() > 80 {
        return Err(AppError::bad_request("INVALID_KEY_NAME", "Key name must be 1-80 characters").into());
    }

    let quota_limit = validate_quota_limit(req.quota_limit)?;
    let rl_5h = validate_quota_limit(req.rate_limit_5h)?;
    let rl_1d = validate_quota_limit(req.rate_limit_1d)?;
    let rl_7d = validate_quota_limit(req.rate_limit_7d)?;

    let target_group_id = if user.role == apicloud_core::domain::SystemRole::Admin {
        match req.group_id {
            Some(gid) => gid,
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
    .bind(json!(req.ip_whitelist))
    .bind(json!(req.ip_blacklist))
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
    let _ = publish_invalidation(&state.redis, &InvalidationEvent::AuthKey { key_hash_hex: hash_hex }).await;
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
            format!(
                "%{}%",
                s.replace('\\', "\\\\")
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
    let page = q.page.max(1);
    let limit = q.page_size.clamp(1, 100);
    let offset = (page - 1) * limit;

    let model_exact = normalize_opt_exact(q.model.as_deref());
    let endpoint_exact = normalize_opt_exact(q.endpoint.as_deref());
    let key_name_like = normalize_opt_like(q.api_key_name.as_deref());
    let since_days = range_to_interval_days(q.range.as_deref());

    let count_fut = sqlx::query_scalar::<_, i64>(
        r#"
        SELECT COUNT(*)::bigint
        FROM usage_logs l
        LEFT JOIN api_keys k ON k.id = l.api_key_id
        WHERE l.user_id = $1
          AND ($2::bigint IS NULL OR l.api_key_id = $2)
          AND ($3::text IS NULL OR k.name ILIKE $3 ESCAPE '\')
          AND ($4::text IS NULL OR l.model = $4)
          AND ($5::text IS NULL OR l.inbound_endpoint = $5)
          AND ($6::bool IS NULL OR l.stream = $6)
          AND ($7::int IS NULL OR l.created_at >= now() - ($7 || ' days')::interval)
        "#,
    )
    .bind(user.user_id)
    .bind(q.api_key_id)
    .bind(&key_name_like)
    .bind(&model_exact)
    .bind(&endpoint_exact)
    .bind(q.stream)
    .bind(since_days)
    .fetch_one(&state.db);

    let rows_fut = sqlx::query(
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
          AND ($7::int IS NULL OR l.created_at >= now() - ($7 || ' days')::interval)
        ORDER BY l.created_at DESC
        LIMIT $8 OFFSET $9
        "#,
    )
    .bind(user.user_id)
    .bind(q.api_key_id)
    .bind(&key_name_like)
    .bind(&model_exact)
    .bind(&endpoint_exact)
    .bind(q.stream)
    .bind(since_days)
    .bind(limit)
    .bind(offset)
    .fetch_all(&state.db);

    let filter_opts_fut = async {
        if page != 1 {
            return Ok::<Option<serde_json::Value>, sqlx::Error>(None);
        }
        let cache_key = format!("member:{}:{since_days:?}", user.user_id);
        if let Some(cached) = state.filter_options_l1.get(&cache_key) {
            return Ok(Some(cached));
        }
        let models_fut = sqlx::query_scalar::<_, String>(
            "SELECT DISTINCT model FROM usage_logs WHERE user_id = $1 AND ($2::int IS NULL OR created_at >= now() - ($2 || ' days')::interval) ORDER BY model ASC LIMIT 100",
        )
        .bind(user.user_id)
        .bind(since_days)
        .fetch_all(&state.db);
        let endpoints_fut = sqlx::query_scalar::<_, String>(
            "SELECT DISTINCT inbound_endpoint FROM usage_logs WHERE user_id = $1 AND ($2::int IS NULL OR created_at >= now() - ($2 || ' days')::interval) ORDER BY inbound_endpoint ASC LIMIT 50",
        )
        .bind(user.user_id)
        .bind(since_days)
        .fetch_all(&state.db);
        let (models_res, endpoints_res) = tokio::join!(models_fut, endpoints_fut);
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
    let page = q.page.max(1);
    let limit = q.page_size.clamp(1, 50);
    let offset = (page - 1) * limit;
    let days = match q.range.as_deref() {
        Some("24h") => 1,
        Some("30d") => 30,
        _ => 7,
    };

    let (total,): (i64,) = sqlx::query_as(
        "SELECT COUNT(*)::bigint FROM ops_error_logs WHERE user_id = $1 AND created_at >= now() - ($2 || ' days')::interval",
    )
    .bind(user.user_id)
    .bind(days)
    .fetch_one(&state.db)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;

    let rows = sqlx::query(
        r#"
        SELECT id, request_id, model, endpoint, status_code,
               user_safe_category, user_safe_message, duration_ms, created_at
        FROM ops_error_logs
        WHERE user_id = $1 AND created_at >= now() - ($2 || ' days')::interval
        ORDER BY created_at DESC
        LIMIT $3 OFFSET $4
        "#,
    )
    .bind(user.user_id)
    .bind(days)
    .bind(limit)
    .bind(offset)
    .fetch_all(&state.db)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;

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
