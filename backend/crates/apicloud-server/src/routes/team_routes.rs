use apicloud_core::crypto::mask_api_key;
use apicloud_core::error::AppError;
use apicloud_core::validation::{
    business_day_midnight_epoch, business_week_monday_midnight_epoch, effective_calendar_usage,
    effective_rolling_5h_usage, safe_pagination,
};
use apicloud_redis::state::get_account_concurrency_batch;
use apicloud_scheduler::quota_pause::evaluate_account_runtime;
use axum::extract::{Path, Query, State};
use axum::Json;
use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use serde_json::json;
use sqlx::Row;

use crate::auth::{AuthUser, require_team_lead_or_admin};
use crate::http_error::ApiResult;
use crate::routes::member_routes::PageQuery;
use crate::state::AppState;

// STRICTLY READ-ONLY Team Lead endpoints (`GET` only!).
// Every endpoint enforces `require_team_lead_or_admin(team_id)`:
// - Zero write endpoints for Team Lead
// - Other members' API keys are strictly masked (`sk-xxxx…yyyy`)
// - Pool health strictly anonymized (zero OAuth emails, zero proxy IPs/credentials, zero other teams' traffic)

pub async fn team_overview(
    State(state): State<AppState>,
    user: AuthUser,
    Path(team_id): Path<i64>,
) -> ApiResult<Json<serde_json::Value>> {
    require_team_lead_or_admin(&state, &user, team_id).await?;

    let team_fut = sqlx::query(
        "SELECT id, name, slug, description, join_policy FROM teams WHERE id = $1 AND deleted_at IS NULL",
    )
    .bind(team_id)
    .fetch_optional(&state.db);

    let member_cnt_fut = sqlx::query_scalar::<_, i64>(
        r#"
        SELECT COUNT(*)
        FROM team_members tm
        JOIN users u ON u.id = tm.user_id AND u.deleted_at IS NULL AND u.status <> 'disabled'
        WHERE tm.team_id = $1 AND tm.join_status = 'active'
        "#,
    )
    .bind(team_id)
    .fetch_one(&state.db);

    let stats_fut = sqlx::query(
        r#"
        SELECT COUNT(*) AS requests,
               COALESCE(SUM(total_tokens), 0)::bigint AS total_tokens,
               COALESCE(SUM(input_tokens + output_tokens), 0)::bigint AS real_tokens,
               COALESCE(SUM(actual_cost), 0) AS actual_cost
        FROM usage_logs
        WHERE team_id = $1 AND created_at >= now() - interval '24 hours'
        "#,
    )
    .bind(team_id)
    .fetch_one(&state.db);

    let errors_fut = sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM ops_error_logs WHERE team_id = $1 AND created_at >= now() - interval '24 hours'",
    )
    .bind(team_id)
    .fetch_one(&state.db);

    let (team_opt, member_count, stats_24h, errors_24h) =
        tokio::try_join!(team_fut, member_cnt_fut, stats_fut, errors_fut)
            .map_err(|e| AppError::Database(e.to_string()))?;

    let team = team_opt.ok_or_else(|| AppError::not_found("TEAM_NOT_FOUND", "Team not found"))?;

    Ok(Json(json!({
        "team": {
            "id": team.get::<i64, _>("id"),
            "name": team.get::<String, _>("name"),
            "slug": team.get::<String, _>("slug"),
            "description": team.get::<String, _>("description"),
            "join_policy": team.get::<String, _>("join_policy"),
        },
        "readonly": true,
        "member_count": member_count,
        "last_24h": {
            "requests": stats_24h.get::<i64, _>("requests"),
            "errors": errors_24h,
            "total_tokens": stats_24h.get::<i64, _>("total_tokens"),
            "real_tokens": stats_24h.get::<i64, _>("real_tokens"),
            "actual_cost": stats_24h.get::<Decimal, _>("actual_cost"),
        }
    })))
}

pub async fn team_members(
    State(state): State<AppState>,
    user: AuthUser,
    Path(team_id): Path<i64>,
) -> ApiResult<Json<serde_json::Value>> {
    require_team_lead_or_admin(&state, &user, team_id).await?;

    let rows = sqlx::query(
        r#"
        SELECT u.id, u.email, u.username, u.status, u.concurrency_limit, u.rpm_limit,
               u.quota_limit_5h, u.quota_limit_1d, u.quota_limit_7d, u.quota_limit_total,
               u.usage_5h, u.usage_1d, u.usage_7d, u.usage_total,
               u.window_5h_start, u.window_1d_start, u.window_7d_start,
               u.last_active_at, tm.team_role, tm.join_status, tm.joined_at,
               (SELECT COUNT(*) FROM api_keys k WHERE k.user_id = u.id AND k.deleted_at IS NULL AND k.status = 'active') AS key_count
        FROM team_members tm
        JOIN users u ON u.id = tm.user_id AND u.deleted_at IS NULL
        WHERE tm.team_id = $1
        ORDER BY tm.team_role DESC, u.usage_7d DESC, u.email ASC
        LIMIT 500
        "#,
    )
    .bind(team_id)
    .fetch_all(&state.db)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;

    let now = Utc::now();
    let day_start = business_day_midnight_epoch(now, state.cfg.timezone);
    let week_start = business_week_monday_midnight_epoch(now, state.cfg.timezone);

    let items: Vec<serde_json::Value> = rows
        .into_iter()
        .map(|r| {
            let w1: Option<DateTime<Utc>> = r.get("window_1d_start");
            let w7: Option<DateTime<Utc>> = r.get("window_7d_start");
            json!({
                "user_id": r.get::<i64, _>("id"),
                "email": r.get::<String, _>("email"),
                "username": r.get::<String, _>("username"),
                "status": r.get::<String, _>("status"),
                "team_role": r.get::<String, _>("team_role"),
                "join_status": r.get::<String, _>("join_status"),
                "concurrency_limit": r.get::<i32, _>("concurrency_limit"),
                "rpm_limit": r.get::<Option<i32>, _>("rpm_limit"),
                "quota_limit_5h": r.get::<Option<Decimal>, _>("quota_limit_5h"),
                "quota_limit_1d": r.get::<Option<Decimal>, _>("quota_limit_1d"),
                "quota_limit_7d": r.get::<Option<Decimal>, _>("quota_limit_7d"),
                "quota_limit_total": r.get::<Option<Decimal>, _>("quota_limit_total"),
                "usage_5h": effective_rolling_5h_usage(
                    r.get::<Decimal, _>("usage_5h"),
                    r.get::<Option<DateTime<Utc>>, _>("window_5h_start"),
                    now,
                ),
                "usage_1d": effective_calendar_usage(r.get::<Decimal, _>("usage_1d"), w1, day_start),
                "usage_7d": effective_calendar_usage(r.get::<Decimal, _>("usage_7d"), w7, week_start),
                "usage_total": r.get::<Decimal, _>("usage_total"),
                "window_5h_start": r.get::<Option<DateTime<Utc>>, _>("window_5h_start"),
                "window_1d_start": w1,
                "window_7d_start": w7,
                "key_count": r.get::<i64, _>("key_count"),
                "last_active_at": r.get::<Option<DateTime<Utc>>, _>("last_active_at"),
                "joined_at": r.get::<DateTime<Utc>, _>("joined_at"),
            })
        })
        .collect();

    Ok(Json(json!({ "readonly": true, "members": items })))
}

/// All team members' API keys (strictly masked!) — replaces standalone `panel` AK table for Team TLs.
pub async fn team_keys(
    State(state): State<AppState>,
    user: AuthUser,
    Path(team_id): Path<i64>,
) -> ApiResult<Json<serde_json::Value>> {
    require_team_lead_or_admin(&state, &user, team_id).await?;

    let rows = sqlx::query(
        r#"
        SELECT k.id, k.name, k.key_prefix, k.key_last4, k.status,
               u.id AS user_id, u.email AS user_email, u.username,
               g.id AS group_id, g.name AS group_name,
               k.quota_limit, k.quota_used,
               k.rate_limit_5h, k.rate_limit_1d, k.rate_limit_7d,
               k.usage_5h, k.usage_1d, k.usage_7d,
               k.window_5h_start, k.window_1d_start, k.window_7d_start,
               k.last_used_at, k.created_at
        FROM api_keys k
        JOIN team_members tm ON tm.user_id = k.user_id AND tm.team_id = $1 AND tm.join_status = 'active'
        JOIN users u ON u.id = k.user_id AND u.deleted_at IS NULL
        JOIN groups g ON g.id = k.group_id AND g.deleted_at IS NULL
        WHERE k.deleted_at IS NULL
        ORDER BY k.usage_7d DESC, k.name ASC
        LIMIT 500
        "#,
    )
    .bind(team_id)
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

    Ok(Json(json!({ "readonly": true, "keys": items })))
}

pub async fn team_usage_logs(
    State(state): State<AppState>,
    user: AuthUser,
    Path(team_id): Path<i64>,
    Query(q): Query<PageQuery>,
) -> ApiResult<Json<serde_json::Value>> {
    require_team_lead_or_admin(&state, &user, team_id).await?;
    let (page, limit, offset) = safe_pagination(q.page, q.page_size, 100);

    let user_like = crate::routes::member_routes::normalize_opt_like(q.user_q.as_deref());
    let key_like = crate::routes::member_routes::normalize_opt_like(q.api_key_name.as_deref());
    let model_exact = crate::routes::member_routes::normalize_opt_exact(q.model.as_deref());
    let endpoint_exact = crate::routes::member_routes::normalize_opt_exact(q.endpoint.as_deref());
    let since_days = crate::routes::member_routes::range_to_interval_days(q.range.as_deref());
    let since_ts = since_days.map(|d| Utc::now() - chrono::Duration::days(i64::from(d)));

    let need_join = user_like.is_some() || key_like.is_some();

    let count_fut = async {
        match (since_ts, need_join) {
            (Some(ts), false) => {
                sqlx::query_scalar::<_, i64>(
                    r#"
                    SELECT COUNT(*)::bigint
                    FROM usage_logs l
                    WHERE l.team_id = $1
                      AND l.created_at >= $2
                      AND ($3::bigint IS NULL OR l.user_id = $3)
                      AND ($4::bigint IS NULL OR l.api_key_id = $4)
                      AND ($5::text IS NULL OR l.model = $5)
                      AND ($6::text IS NULL OR l.inbound_endpoint = $6)
                      AND ($7::bool IS NULL OR l.stream = $7)
                    "#,
                )
                .bind(team_id)
                .bind(ts)
                .bind(q.user_id)
                .bind(q.api_key_id)
                .bind(&model_exact)
                .bind(&endpoint_exact)
                .bind(q.stream)
                .fetch_one(&state.db)
                .await
            }
            (Some(ts), true) => {
                sqlx::query_scalar::<_, i64>(
                    r#"
                    SELECT COUNT(*)::bigint
                    FROM usage_logs l
                    LEFT JOIN users u ON u.id = l.user_id
                    LEFT JOIN api_keys k ON k.id = l.api_key_id
                    WHERE l.team_id = $1
                      AND l.created_at >= $2
                      AND ($3::bigint IS NULL OR l.user_id = $3)
                      AND ($4::text IS NULL OR u.email ILIKE $4 ESCAPE '\' OR u.username ILIKE $4 ESCAPE '\')
                      AND ($5::bigint IS NULL OR l.api_key_id = $5)
                      AND ($6::text IS NULL OR k.name ILIKE $6 ESCAPE '\')
                      AND ($7::text IS NULL OR l.model = $7)
                      AND ($8::text IS NULL OR l.inbound_endpoint = $8)
                      AND ($9::bool IS NULL OR l.stream = $9)
                    "#,
                )
                .bind(team_id)
                .bind(ts)
                .bind(q.user_id)
                .bind(&user_like)
                .bind(q.api_key_id)
                .bind(&key_like)
                .bind(&model_exact)
                .bind(&endpoint_exact)
                .bind(q.stream)
                .fetch_one(&state.db)
                .await
            }
            (None, false) => {
                sqlx::query_scalar::<_, i64>(
                    r#"
                    SELECT COUNT(*)::bigint
                    FROM usage_logs l
                    WHERE l.team_id = $1
                      AND ($2::bigint IS NULL OR l.user_id = $2)
                      AND ($3::bigint IS NULL OR l.api_key_id = $3)
                      AND ($4::text IS NULL OR l.model = $4)
                      AND ($5::text IS NULL OR l.inbound_endpoint = $5)
                      AND ($6::bool IS NULL OR l.stream = $6)
                    "#,
                )
                .bind(team_id)
                .bind(q.user_id)
                .bind(q.api_key_id)
                .bind(&model_exact)
                .bind(&endpoint_exact)
                .bind(q.stream)
                .fetch_one(&state.db)
                .await
            }
            (None, true) => {
                sqlx::query_scalar::<_, i64>(
                    r#"
                    SELECT COUNT(*)::bigint
                    FROM usage_logs l
                    LEFT JOIN users u ON u.id = l.user_id
                    LEFT JOIN api_keys k ON k.id = l.api_key_id
                    WHERE l.team_id = $1
                      AND ($2::bigint IS NULL OR l.user_id = $2)
                      AND ($3::text IS NULL OR u.email ILIKE $3 ESCAPE '\' OR u.username ILIKE $3 ESCAPE '\')
                      AND ($4::bigint IS NULL OR l.api_key_id = $4)
                      AND ($5::text IS NULL OR k.name ILIKE $5 ESCAPE '\')
                      AND ($6::text IS NULL OR l.model = $6)
                      AND ($7::text IS NULL OR l.inbound_endpoint = $7)
                      AND ($8::bool IS NULL OR l.stream = $8)
                    "#,
                )
                .bind(team_id)
                .bind(q.user_id)
                .bind(&user_like)
                .bind(q.api_key_id)
                .bind(&key_like)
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
                SELECT l.id, l.request_id, l.user_id, u.email AS user_email, u.username,
                       l.api_key_id, k.name AS api_key_name,
                       l.group_id, g.name AS group_name,
                       l.model, l.inbound_endpoint, l.stream,
                       l.input_tokens, l.output_tokens, l.cache_read_tokens, l.total_tokens,
                       l.actual_cost, l.duration_ms, l.first_token_ms, l.created_at
                FROM usage_logs l
                LEFT JOIN users u ON u.id = l.user_id
                LEFT JOIN api_keys k ON k.id = l.api_key_id
                LEFT JOIN groups g ON g.id = l.group_id
                WHERE l.team_id = $1
                  AND l.created_at >= $2
                  AND ($3::bigint IS NULL OR l.user_id = $3)
                  AND ($4::text IS NULL OR u.email ILIKE $4 ESCAPE '\' OR u.username ILIKE $4 ESCAPE '\')
                  AND ($5::bigint IS NULL OR l.api_key_id = $5)
                  AND ($6::text IS NULL OR k.name ILIKE $6 ESCAPE '\')
                  AND ($7::text IS NULL OR l.model = $7)
                  AND ($8::text IS NULL OR l.inbound_endpoint = $8)
                  AND ($9::bool IS NULL OR l.stream = $9)
                ORDER BY l.created_at DESC
                LIMIT $10 OFFSET $11
                "#,
            )
            .bind(team_id)
            .bind(ts)
            .bind(q.user_id)
            .bind(&user_like)
            .bind(q.api_key_id)
            .bind(&key_like)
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
                SELECT l.id, l.request_id, l.user_id, u.email AS user_email, u.username,
                       l.api_key_id, k.name AS api_key_name,
                       l.group_id, g.name AS group_name,
                       l.model, l.inbound_endpoint, l.stream,
                       l.input_tokens, l.output_tokens, l.cache_read_tokens, l.total_tokens,
                       l.actual_cost, l.duration_ms, l.first_token_ms, l.created_at
                FROM usage_logs l
                LEFT JOIN users u ON u.id = l.user_id
                LEFT JOIN api_keys k ON k.id = l.api_key_id
                LEFT JOIN groups g ON g.id = l.group_id
                WHERE l.team_id = $1
                  AND ($2::bigint IS NULL OR l.user_id = $2)
                  AND ($3::text IS NULL OR u.email ILIKE $3 ESCAPE '\' OR u.username ILIKE $3 ESCAPE '\')
                  AND ($4::bigint IS NULL OR l.api_key_id = $4)
                  AND ($5::text IS NULL OR k.name ILIKE $5 ESCAPE '\')
                  AND ($6::text IS NULL OR l.model = $6)
                  AND ($7::text IS NULL OR l.inbound_endpoint = $7)
                  AND ($8::bool IS NULL OR l.stream = $8)
                ORDER BY l.created_at DESC
                LIMIT $9 OFFSET $10
                "#,
            )
            .bind(team_id)
            .bind(q.user_id)
            .bind(&user_like)
            .bind(q.api_key_id)
            .bind(&key_like)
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
        let cache_key = format!("team:{team_id}:{since_days:?}");
        if let Some(cached) = state.filter_options_l1.get(&cache_key) {
            return Ok(Some(cached));
        }
        let (models_res, endpoints_res) = if let Some(ts) = since_ts {
            let m = sqlx::query_scalar::<_, String>(
                "SELECT DISTINCT model FROM usage_logs WHERE team_id = $1 AND created_at >= $2 ORDER BY model ASC LIMIT 100",
            )
            .bind(team_id)
            .bind(ts)
            .fetch_all(&state.db);
            let e = sqlx::query_scalar::<_, String>(
                "SELECT DISTINCT inbound_endpoint FROM usage_logs WHERE team_id = $1 AND created_at >= $2 ORDER BY inbound_endpoint ASC LIMIT 50",
            )
            .bind(team_id)
            .bind(ts)
            .fetch_all(&state.db);
            tokio::join!(m, e)
        } else {
            let m = sqlx::query_scalar::<_, String>(
                "SELECT DISTINCT model FROM usage_logs WHERE team_id = $1 ORDER BY model ASC LIMIT 100",
            )
            .bind(team_id)
            .fetch_all(&state.db);
            let e = sqlx::query_scalar::<_, String>(
                "SELECT DISTINCT inbound_endpoint FROM usage_logs WHERE team_id = $1 ORDER BY inbound_endpoint ASC LIMIT 50",
            )
            .bind(team_id)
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
                "user_id": r.get::<i64, _>("user_id"),
                "user_email": r.get::<Option<String>, _>("user_email"),
                "username": r.get::<Option<String>, _>("username"),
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
        "readonly": true,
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

pub async fn team_error_logs(
    State(state): State<AppState>,
    user: AuthUser,
    Path(team_id): Path<i64>,
    Query(q): Query<PageQuery>,
) -> ApiResult<Json<serde_json::Value>> {
    require_team_lead_or_admin(&state, &user, team_id).await?;
    let (page, limit, offset) = safe_pagination(q.page, q.page_size, 100);
    let model_exact = crate::routes::member_routes::normalize_opt_exact(q.model.as_deref());
    let endpoint_exact = crate::routes::member_routes::normalize_opt_exact(q.endpoint.as_deref());
    let since_days = match q.range.as_deref().map(str::trim) {
        Some("all") => None,
        Some(_) => crate::routes::member_routes::range_to_interval_days(q.range.as_deref()).or(Some(30)),
        None => Some(30),
    };
    let since_ts = since_days.map(|d| Utc::now() - chrono::Duration::days(i64::from(d)));

    let (total, rows) = if let Some(ts) = since_ts {
        let count_fut = sqlx::query_scalar::<_, i64>(
            r#"
            SELECT COUNT(*)::bigint
            FROM ops_error_logs
            WHERE team_id = $1 AND created_at >= $2
              AND ($3::bigint IS NULL OR user_id = $3)
              AND ($4::bigint IS NULL OR api_key_id = $4)
              AND ($5::text IS NULL OR model = $5)
              AND ($6::text IS NULL OR endpoint = $6)
            "#,
        )
        .bind(team_id)
        .bind(ts)
        .bind(q.user_id)
        .bind(q.api_key_id)
        .bind(&model_exact)
        .bind(&endpoint_exact)
        .fetch_one(&state.db);
        let rows_fut = sqlx::query(
            r#"
            SELECT e.id, e.request_id, e.user_id, u.email AS user_email, e.api_key_id,
                   e.model, e.endpoint, e.status_code, e.user_safe_category, e.user_safe_message,
                   e.duration_ms, e.created_at
            FROM ops_error_logs e
            LEFT JOIN users u ON u.id = e.user_id
            WHERE e.team_id = $1 AND e.created_at >= $2
              AND ($3::bigint IS NULL OR e.user_id = $3)
              AND ($4::bigint IS NULL OR e.api_key_id = $4)
              AND ($5::text IS NULL OR e.model = $5)
              AND ($6::text IS NULL OR e.endpoint = $6)
            ORDER BY e.created_at DESC
            LIMIT $7 OFFSET $8
            "#,
        )
        .bind(team_id)
        .bind(ts)
        .bind(q.user_id)
        .bind(q.api_key_id)
        .bind(&model_exact)
        .bind(&endpoint_exact)
        .bind(limit)
        .bind(offset)
        .fetch_all(&state.db);
        tokio::try_join!(count_fut, rows_fut).map_err(|e| AppError::Database(e.to_string()))?
    } else {
        let count_fut = sqlx::query_scalar::<_, i64>(
            r#"
            SELECT COUNT(*)::bigint
            FROM ops_error_logs
            WHERE team_id = $1
              AND ($2::bigint IS NULL OR user_id = $2)
              AND ($3::bigint IS NULL OR api_key_id = $3)
              AND ($4::text IS NULL OR model = $4)
              AND ($5::text IS NULL OR endpoint = $5)
            "#,
        )
        .bind(team_id)
        .bind(q.user_id)
        .bind(q.api_key_id)
        .bind(&model_exact)
        .bind(&endpoint_exact)
        .fetch_one(&state.db);
        let rows_fut = sqlx::query(
            r#"
            SELECT e.id, e.request_id, e.user_id, u.email AS user_email, e.api_key_id,
                   e.model, e.endpoint, e.status_code, e.user_safe_category, e.user_safe_message,
                   e.duration_ms, e.created_at
            FROM ops_error_logs e
            LEFT JOIN users u ON u.id = e.user_id
            WHERE e.team_id = $1
              AND ($2::bigint IS NULL OR e.user_id = $2)
              AND ($3::bigint IS NULL OR e.api_key_id = $3)
              AND ($4::text IS NULL OR e.model = $4)
              AND ($5::text IS NULL OR e.endpoint = $5)
            ORDER BY e.created_at DESC
            LIMIT $6 OFFSET $7
            "#,
        )
        .bind(team_id)
        .bind(q.user_id)
        .bind(q.api_key_id)
        .bind(&model_exact)
        .bind(&endpoint_exact)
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
                "user_id": r.get::<Option<i64>, _>("user_id"),
                "user_email": r.get::<Option<String>, _>("user_email"),
                "api_key_id": r.get::<Option<i64>, _>("api_key_id"),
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

    Ok(Json(json!({ "readonly": true, "items": items, "total": total, "page": page, "page_size": limit })))
}

/// Strictly anonymized pool health for Team TL:
/// ZERO upstream OAuth emails, ZERO proxy IPs/credentials, ZERO other teams' usage!
pub async fn team_pools_health(
    State(state): State<AppState>,
    user: AuthUser,
    Path(team_id): Path<i64>,
) -> ApiResult<Json<serde_json::Value>> {
    require_team_lead_or_admin(&state, &user, team_id).await?;

    let group_rows = sqlx::query(
        r#"
        SELECT DISTINCT g.id, g.name, g.rate_multiplier
        FROM teams t
        LEFT JOIN team_groups tg ON tg.team_id = t.id
        JOIN groups g ON (g.id = tg.group_id OR g.id = t.default_group_id) AND g.deleted_at IS NULL AND g.status = 'active'
        WHERE t.id = $1
        ORDER BY g.id ASC
        "#,
    )
    .bind(team_id)
    .fetch_all(&state.db)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;

    let snap = state.snapshots.load();
    let settings = state.settings.load();
    let now = Utc::now();

    let mut all_ids = Vec::new();
    for g in &group_rows {
        let gid: i64 = g.get("id");
        if let Some(accs) = snap.by_group.get(&gid) {
            for a in accs {
                all_ids.push(a.id);
            }
        }
    }
    let conc_map = get_account_concurrency_batch(&state.redis, &all_ids, now.timestamp())
        .await
        .unwrap_or_default();

    let mut pools = Vec::new();
    for g in group_rows {
        let gid: i64 = g.get("id");
        let mut nodes = Vec::new();
        if let Some(accs) = snap.by_group.get(&gid) {
            for (idx, a) in accs.iter().enumerate() {
                let eval = evaluate_account_runtime(a, &settings.quota_auto_pause, now);
                nodes.push(json!({
                    "alias": format!("Node-{}", idx + 1),
                    "runtime_status": eval.status,
                    "sort_tier": eval.status.sort_tier(),
                    "reason": eval.reason,
                    "usage_5h_percent": eval.effective_5h_percent,
                    "usage_7d_percent": eval.effective_7d_percent,
                    "concurrency_active": conc_map.get(&a.id).copied().unwrap_or(0),
                    "concurrency_limit": a.concurrency,
                }));
            }
        }
        pools.push(json!({
            "group_id": gid,
            "group_name": g.get::<String, _>("name"),
            "rate_multiplier": g.get::<Decimal, _>("rate_multiplier"),
            "nodes": nodes,
        }));
    }

    Ok(Json(json!({ "readonly": true, "pools": pools })))
}
