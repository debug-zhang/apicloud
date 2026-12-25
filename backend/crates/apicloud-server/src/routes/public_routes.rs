use apicloud_core::billing::evaluate_peak_multiplier;
use apicloud_core::crypto::mask_api_key;
use apicloud_core::error::AppError;
use apicloud_core::validation::{
    business_day_midnight_epoch, business_week_monday_midnight_epoch, effective_calendar_usage,
    effective_rolling_5h_usage,
};
use apicloud_redis::state::check_ip_rate_limit;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::IntoResponse;
use axum::Json;
use chrono::{DateTime, Duration, Utc};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use serde::Deserialize;
use serde_json::json;
use sqlx::Row;
use std::collections::HashMap;

use crate::auth::{OptionalPeerAddr, authenticate_api_key, extract_real_ip_with_peer};
use crate::http_error::ApiResult;
use crate::state::AppState;
use std::sync::atomic::Ordering;

#[derive(Debug, Deserialize)]
pub struct ChannelMonitorQuery {
    #[serde(default = "default_range")]
    pub range: String,
}

fn default_range() -> String {
    "3h".to_string()
}

/// Public/Unified Channel Availability Pulse Matrix + 6 KPIs + 3-State Errors + Inline Base Pricing.
/// Strictly allowlisted DTO: ZERO account emails, ZERO user info, ZERO proxy credentials!
pub async fn get_channel_monitor(
    State(state): State<AppState>,
    Query(q): Query<ChannelMonitorQuery>,
) -> ApiResult<impl IntoResponse> {
    let settings = state.settings.load();
    if !settings.public_status_enabled {
        return Err(AppError::forbidden("PUBLIC_STATUS_DISABLED", "Public status page is disabled").into());
    }
    let (resolved_range, window_secs, bucket_secs, bucket_count): (&str, i64, i64, usize) =
        match q.range.as_str() {
            "12h" => ("12h", 12 * 3600, 20 * 60, 36),
            "24h" => ("24h", 24 * 3600, 30 * 60, 48),
            "3d" => ("3d", 3 * 86400, 2 * 3600, 36),
            _ => ("3h", 3 * 3600, 5 * 60, 36),
        };

    let curated = &settings.curated_monitor_models;
    let pricing_rev = state.pricing_rev.load(Ordering::Relaxed);
    let cache_key = format!("{resolved_range}:v{pricing_rev}:{}", curated.join(","));

    if let Some(cached) = state.channel_monitor_l1.get(&cache_key) {
        return Ok((
            [(
                header::CACHE_CONTROL,
                HeaderValue::from_static("public, max-age=15, stale-while-revalidate=30"),
            )],
            Json(cached),
        ));
    }

    if state.channel_monitor_sf.len() > 128 {
        state
            .channel_monitor_sf
            .retain(|_, v| std::sync::Arc::strong_count(v) > 1);
    }
    let sf_lock = state
        .channel_monitor_sf
        .entry(cache_key.clone())
        .or_insert_with(|| std::sync::Arc::new(tokio::sync::Mutex::new(())))
        .clone();
    let _guard = sf_lock.lock().await;

    if let Some(cached) = state.channel_monitor_l1.get(&cache_key) {
        return Ok((
            [(
                header::CACHE_CONTROL,
                HeaderValue::from_static("public, max-age=15, stale-while-revalidate=30"),
            )],
            Json(cached),
        ));
    }

    let now = Utc::now();
    let since = now - Duration::seconds(window_secs);
    let now_bucket = now.timestamp() / bucket_secs;
    let start_bucket = now_bucket - (bucket_count as i64) + 1;

    type BucketStats = (i64, i64, i64, i64, f64, Option<f64>, Option<f64>);
    let mut succ_map: HashMap<(String, i64), BucketStats> = HashMap::new();
    let mut err_map: HashMap<(String, i64), i64> = HashMap::new();

    let is_3d_rollup = resolved_range == "3d";
    let err_since = if is_3d_rollup {
        let since_hour_ts = since.timestamp() - since.timestamp().rem_euclid(3600);
        DateTime::from_timestamp(since_hour_ts, 0).unwrap_or(since)
    } else {
        since
    };

    let err_cat_fut = sqlx::query(
        r#"
        SELECT COALESCE(model, 'unknown') AS model, error_category, status_code,
               COUNT(*) AS cnt, MAX(user_safe_message) AS sample_msg
        FROM ops_error_logs
        WHERE created_at >= $1 AND (model = ANY($2) OR model IS NULL)
        GROUP BY 1, 2, 3
        ORDER BY cnt DESC
        LIMIT 100
        "#,
    )
    .bind(err_since)
    .bind(curated)
    .fetch_all(&state.db);

    let err_cat_rows = if is_3d_rollup {
        let rollup_fut = sqlx::query(
            r#"
            SELECT model,
                   floor(extract(epoch from hour_bucket) / $2)::bigint AS bucket_idx,
                   GREATEST(COALESCE(SUM(request_count - error_count), 0), 0)::bigint AS reqs,
                   COALESCE(SUM(error_count), 0)::bigint AS errs,
                   COALESCE(SUM(input_tokens + output_tokens + cache_read_tokens + cache_creation_tokens), 0)::bigint AS total_tokens,
                   COALESCE(SUM(cache_read_tokens), 0)::bigint AS cache_read_tokens,
                   COALESCE(SUM(input_tokens + cache_read_tokens), 0)::bigint AS total_in_tokens,
                   COALESCE(SUM(ttft_sum_ms)::float8 / NULLIF(SUM(ttft_count), 0), 0)::float8 AS avg_ttft_ms
            FROM usage_rollups_hourly
            WHERE hour_bucket >= $1 AND model = ANY($3)
            GROUP BY 1, 2
            "#,
        )
        .bind(err_since)
        .bind(bucket_secs as f64)
        .bind(curated)
        .fetch_all(&state.db);

        let (rollup_rows, err_cat_rows) = tokio::try_join!(rollup_fut, err_cat_fut)
            .map_err(|e| AppError::Database(e.to_string()))?;

        for r in rollup_rows {
            let model: String = r.get("model");
            let b_idx: i64 = r.get("bucket_idx");
            let avg_t: f64 = r.get("avg_ttft_ms");
            // 3d rollup only stores hourly average TTFT — do not fabricate identical P50/P90 (F-031)
            succ_map.insert(
                (model.clone(), b_idx),
                (
                    r.get("reqs"),
                    r.get("total_tokens"),
                    r.get("cache_read_tokens"),
                    r.get("total_in_tokens"),
                    avg_t,
                    None,
                    None,
                ),
            );
            let errs: i64 = r.get("errs");
            if errs > 0 {
                err_map.insert((model, b_idx), errs);
            }
        }
        err_cat_rows
    } else {
        let rows_fut = sqlx::query(
            r#"
            SELECT model,
                   floor(extract(epoch from created_at) / $2)::bigint AS bucket_idx,
                   COUNT(*) AS reqs,
                   COALESCE(SUM(input_tokens + output_tokens + cache_read_tokens + cache_creation_tokens), 0)::bigint AS total_tokens,
                   COALESCE(SUM(cache_read_tokens), 0)::bigint AS cache_read_tokens,
                   COALESCE(SUM(input_tokens + cache_read_tokens), 0)::bigint AS total_in_tokens,
                   COALESCE(AVG(first_token_ms)::float8, 0) AS avg_ttft_ms,
                   COALESCE(percentile_cont(0.5) WITHIN GROUP (ORDER BY first_token_ms), 0)::float8 AS p50_ttft_ms,
                   COALESCE(percentile_cont(0.9) WITHIN GROUP (ORDER BY first_token_ms), 0)::float8 AS p90_ttft_ms
            FROM usage_logs
            WHERE created_at >= $1 AND model = ANY($3)
            GROUP BY 1, 2
            "#,
        )
        .bind(since)
        .bind(bucket_secs as f64)
        .bind(curated)
        .fetch_all(&state.db);

        let err_rows_fut = sqlx::query(
            r#"
            SELECT model,
                   floor(extract(epoch from created_at) / $2)::bigint AS bucket_idx,
                   COUNT(*) AS errs
            FROM ops_error_logs
            WHERE created_at >= $1 AND model = ANY($3)
            GROUP BY 1, 2
            "#,
        )
        .bind(since)
        .bind(bucket_secs as f64)
        .bind(curated)
        .fetch_all(&state.db);

        let (rows, err_rows, err_cat_rows) = tokio::try_join!(rows_fut, err_rows_fut, err_cat_fut)
            .map_err(|e| AppError::Database(e.to_string()))?;

        for r in rows {
            succ_map.insert(
                (r.get("model"), r.get("bucket_idx")),
                (
                    r.get("reqs"),
                    r.get("total_tokens"),
                    r.get("cache_read_tokens"),
                    r.get("total_in_tokens"),
                    r.get("avg_ttft_ms"),
                    Some(r.get("p50_ttft_ms")),
                    Some(r.get("p90_ttft_ms")),
                ),
            );
        }
        for r in err_rows {
            let m: Option<String> = r.get("model");
            if let Some(model) = m {
                err_map.insert((model, r.get("bucket_idx")), r.get("errs"));
            }
        }
        err_cat_rows
    };

    let mut total_success = 0i64;
    let mut total_errors = 0i64;
    let mut total_tokens_all = 0i64;
    let mut total_cache_read_all = 0i64;
    let mut total_in_all = 0i64;
    let mut ttft_sum_weighted = 0.0f64;

    let mut model_rows_json = Vec::with_capacity(curated.len());
    for model in curated {
        let mut m_succ = 0i64;
        let mut m_err = 0i64;
        let mut m_tokens = 0i64;
        let mut m_cache = 0i64;
        let mut m_in = 0i64;
        let mut m_ttft_avg_acc = 0.0f64;
        let mut m_ttft_p50_acc = 0.0f64;
        let mut m_ttft_p90_acc = 0.0f64;
        let mut m_ttft_buckets = 0i64;
        let mut timeline = Vec::with_capacity(bucket_count);

        for b in start_bucket..=now_bucket {
            let (s_reqs, toks, cache_r, tot_in, avg_t, p50_opt, p90_opt) = succ_map
                .get(&(model.clone(), b))
                .copied()
                .unwrap_or((0, 0, 0, 0, 0.0, None, None));
            let e_reqs = err_map.get(&(model.clone(), b)).copied().unwrap_or(0);
            let b_total = s_reqs + e_reqs;

            m_succ += s_reqs;
            m_err += e_reqs;
            m_tokens += toks;
            m_cache += cache_r;
            m_in += tot_in;
            if s_reqs > 0 {
                m_ttft_avg_acc += avg_t * (s_reqs as f64);
                m_ttft_p50_acc += p50_opt.unwrap_or(avg_t) * (s_reqs as f64);
                m_ttft_p90_acc += p90_opt.unwrap_or(avg_t) * (s_reqs as f64);
                m_ttft_buckets += s_reqs;
            }

            let state_kind = if b_total == 0 { "empty" } else { "active" };
            let success_rate = if b_total > 0 {
                (s_reqs as f64) / (b_total as f64)
            } else {
                1.0
            };
            let score = if b_total == 0 {
                None
            } else {
                Some(((success_rate * 100.0).round() as i32).clamp(0, 100))
            };
            let bucket_ts = DateTime::from_timestamp(b * bucket_secs, 0)
                .map(|d| d.to_rfc3339())
                .unwrap_or_default();

            timeline.push(json!({
                "ts": bucket_ts,
                "state": state_kind,
                "score": score,
                "requests": b_total,
                "errors": e_reqs,
                "success_rate": success_rate,
                "ttft_avg_ms": avg_t,
                "ttft_p50_ms": p50_opt,
            }));
        }

        total_success += m_succ;
        total_errors += m_err;
        total_tokens_all += m_tokens;
        total_cache_read_all += m_cache;
        total_in_all += m_in;
        if m_ttft_buckets > 0 {
            ttft_sum_weighted += if is_3d_rollup {
                m_ttft_avg_acc
            } else {
                m_ttft_p50_acc
            };
        }

        let m_total = m_succ + m_err;
        let m_succ_rate = if m_total > 0 {
            (m_succ as f64) / (m_total as f64)
        } else {
            1.0
        };
        let m_avg = if m_ttft_buckets > 0 {
            m_ttft_avg_acc / (m_ttft_buckets as f64)
        } else {
            0.0
        };
        let m_p50 = if is_3d_rollup {
            None
        } else if m_ttft_buckets > 0 {
            Some(m_ttft_p50_acc / (m_ttft_buckets as f64))
        } else {
            Some(0.0)
        };
        let m_p90 = if is_3d_rollup {
            None
        } else if m_ttft_buckets > 0 {
            Some(m_ttft_p90_acc / (m_ttft_buckets as f64))
        } else {
            Some(0.0)
        };
        let m_cache_rate = if m_in > 0 {
            (m_cache as f64) / (m_in as f64)
        } else {
            0.0
        };
        let mins = (window_secs as f64) / 60.0;

        model_rows_json.push(json!({
            "model": model,
            "requests": m_total,
            "success_count": m_succ,
            "error_count": m_err,
            "success_rate": m_succ_rate,
            "error_rate": 1.0 - m_succ_rate,
            "ttft_metric_kind": if is_3d_rollup { "avg" } else { "percentile" },
            "ttft_avg_ms": m_avg,
            "ttft_p50_ms": m_p50,
            "ttft_p90_ms": m_p90,
            "tokens_per_sec": (m_tokens as f64) / (window_secs as f64),
            "cache_rate": m_cache_rate,
            "cache_read_tokens": m_cache,
            "rpm": (m_total as f64) / mins,
            "timeline": timeline,
        }));
    }

    let grand_total = total_success + total_errors;
    let grand_success_rate = if grand_total > 0 {
        (total_success as f64) / (grand_total as f64)
    } else {
        1.0
    };
    let grand_p50 = if total_success > 0 {
        ttft_sum_weighted / (total_success as f64)
    } else {
        0.0
    };
    let grand_cache_rate = if total_in_all > 0 {
        (total_cache_read_all as f64) / (total_in_all as f64)
    } else {
        0.0
    };
    let mins = (window_secs as f64) / 60.0;

    // Inline base pricing table (eliminates extra RTT!)
    let million = Decimal::from(1_000_000);
    let pricing_json: Vec<serde_json::Value> = state
        .pricing
        .list_for_models(curated)
        .into_iter()
        .map(|c| {
            json!({
                "model": c.model,
                "input_per_1m": (c.input_cost_per_token * million).to_f64().unwrap_or(0.0),
                "output_per_1m": (c.output_cost_per_token * million).to_f64().unwrap_or(0.0),
                "cache_read_per_1m": (c.cache_read_cost_per_token * million).to_f64().unwrap_or(0.0),
                "cache_write_per_1m": (c.cache_creation_cost_per_token * million).to_f64().unwrap_or(0.0),
            })
        })
        .collect();

    let errors_breakdown: Vec<serde_json::Value> = err_cat_rows
        .into_iter()
        .map(|r| {
            json!({
                "model": r.get::<String, _>("model"),
                "category": r.get::<String, _>("error_category"),
                "status_code": r.get::<i32, _>("status_code"),
                "count": r.get::<i64, _>("cnt"),
                "message": r.get::<String, _>("sample_msg"),
            })
        })
        .collect();

    let payload = json!({
        "range": resolved_range,
        "ttft_metric_kind": if is_3d_rollup { "avg" } else { "percentile" },
        "observed_at": now.to_rfc3339(),
        "kpis": {
            "success_rate": grand_success_rate,
            "error_rate": 1.0 - grand_success_rate,
            "ttft_avg_ms": grand_p50,
            "ttft_p50_ms": if is_3d_rollup { json!(null) } else { json!(grand_p50) },
            "tokens_per_sec": (total_tokens_all as f64) / (window_secs as f64),
            "tpm": (total_tokens_all as f64) / mins,
            "cache_rate": grand_cache_rate,
            "cache_read_tokens": total_cache_read_all,
            "rpm": (grand_total as f64) / mins,
            "request_count": grand_total,
            "success_count": total_success,
            "error_count": total_errors,
        },
        "models": model_rows_json,
        "errors": errors_breakdown,
        "pricing": pricing_json,
    });
    state.channel_monitor_l1.insert(cache_key, payload.clone());

    Ok((
        [(
            header::CACHE_CONTROL,
            HeaderValue::from_static("public, max-age=15, stale-while-revalidate=30"),
        )],
        Json(payload),
    ))
}

#[derive(Debug, Deserialize)]
pub struct KeyLookupReq {
    pub api_key: String,
    #[serde(default = "default_days")]
    pub days: i64,
}

fn default_days() -> i64 {
    7
}

/// Unauthenticated AK Self-Lookup (POST body only — key NEVER in URL query!).
/// Protected by strict per-IP rate limit (30 req/min) + L1 30s negative cache.
pub async fn public_key_lookup(
    State(state): State<AppState>,
    OptionalPeerAddr(peer): OptionalPeerAddr,
    headers: HeaderMap,
    Json(req): Json<KeyLookupReq>,
) -> ApiResult<Json<serde_json::Value>> {
    let client_ip = extract_real_ip_with_peer(&headers, state.cfg.trust_proxy_headers, peer);
    if !check_ip_rate_limit(&state.redis, "key_lookup", &client_ip, 30, 60).await? {
        return Err(AppError::rate_limited(
            "KEY_LOOKUP_RATE_LIMITED",
            "Too many lookup requests, please slow down",
            Some(30),
        )
        .into());
    }

    // Enforce active/valid key + permitted group so revoked/expired/cross-pool keys cannot query usage (SEC-20)
    let snap = authenticate_api_key(&state, req.api_key.trim(), &client_ip, true).await?;
    let days = req.days.clamp(1, 90);
    let mut data = build_key_usage_payload(&state, &snap, days).await?;
    // Do not expose cross-key user-level totals on unauthenticated public lookup (SEC-20)
    if let Some(obj) = data.as_object_mut() {
        obj.remove("user_quota");
    }
    Ok(Json(data))
}

pub async fn build_key_usage_payload(
    state: &AppState,
    snap: &apicloud_core::domain::ApiKeyAuthSnapshot,
    days: i64,
) -> Result<serde_json::Value, AppError> {
    let today_start_dt = DateTime::<Utc>::from_timestamp(
        business_day_midnight_epoch(Utc::now(), state.cfg.timezone),
        0,
    )
    .unwrap_or_else(Utc::now);

    let uk_fut = sqlx::query(
        r#"
        SELECT u.quota_limit_5h, u.quota_limit_1d, u.quota_limit_7d, u.quota_limit_total,
               u.usage_5h AS u_usage_5h, u.usage_1d AS u_usage_1d, u.usage_7d AS u_usage_7d, u.usage_total,
               u.window_5h_start AS u_window_5h_start, u.window_1d_start AS u_window_1d_start, u.window_7d_start AS u_window_7d_start,
               k.quota_limit, k.quota_used, k.rate_limit_5h, k.rate_limit_1d, k.rate_limit_7d,
               k.usage_5h AS k_usage_5h, k.usage_1d AS k_usage_1d, k.usage_7d AS k_usage_7d,
               k.window_5h_start AS k_window_5h_start, k.window_1d_start AS k_window_1d_start, k.window_7d_start AS k_window_7d_start
        FROM api_keys k
        JOIN users u ON u.id = k.user_id
        WHERE k.id = $1 AND u.id = $2
        "#,
    )
    .bind(snap.api_key_id)
    .bind(snap.user_id)
    .fetch_one(&state.db);

    let agg_fut = sqlx::query(
        r#"
        SELECT COUNT(*) FILTER (WHERE created_at >= $2)::bigint AS today_requests,
               COALESCE(SUM(input_tokens) FILTER (WHERE created_at >= $2), 0)::bigint AS today_input_tokens,
               COALESCE(SUM(output_tokens) FILTER (WHERE created_at >= $2), 0)::bigint AS today_output_tokens,
               COALESCE(SUM(cache_read_tokens) FILTER (WHERE created_at >= $2), 0)::bigint AS today_cache_read_tokens,
               COALESCE(SUM(total_tokens) FILTER (WHERE created_at >= $2), 0)::bigint AS today_total_tokens,
               COALESCE(SUM(total_cost) FILTER (WHERE created_at >= $2), 0) AS today_cost,
               COALESCE(SUM(actual_cost) FILTER (WHERE created_at >= $2), 0) AS today_actual_cost,
               COALESCE(AVG(duration_ms) FILTER (WHERE created_at >= $2)::float8, 0) AS avg_duration_ms,
               COUNT(*)::bigint AS total_requests,
               COALESCE(SUM(input_tokens), 0)::bigint AS total_input_tokens,
               COALESCE(SUM(output_tokens), 0)::bigint AS total_output_tokens,
               COALESCE(SUM(cache_read_tokens), 0)::bigint AS total_cache_read_tokens,
               COALESCE(SUM(total_tokens), 0)::bigint AS total_total_tokens,
               COALESCE(SUM(total_cost), 0) AS total_cost,
               COALESCE(SUM(actual_cost), 0) AS total_actual_cost
        FROM usage_logs
        WHERE api_key_id = $1 AND created_at >= now() - ($3 || ' days')::interval
        "#,
    )
    .bind(snap.api_key_id)
    .bind(today_start_dt)
    .bind(days)
    .fetch_one(&state.db);

    let daily_fut = sqlx::query(
        r#"
        SELECT to_char(date_trunc('day', created_at AT TIME ZONE $3), 'YYYY-MM-DD') AS day,
               COUNT(*) AS requests,
               COALESCE(SUM(input_tokens), 0)::bigint AS input_tokens,
               COALESCE(SUM(output_tokens), 0)::bigint AS output_tokens,
               COALESCE(SUM(cache_read_tokens), 0)::bigint AS cache_read_tokens,
               COALESCE(SUM(total_tokens), 0)::bigint AS total_tokens,
               COALESCE(SUM(total_cost), 0) AS cost,
               COALESCE(SUM(actual_cost), 0) AS actual_cost
        FROM usage_logs
        WHERE api_key_id = $1 AND created_at >= now() - ($2 || ' days')::interval
        GROUP BY 1 ORDER BY 1 DESC
        "#,
    )
    .bind(snap.api_key_id)
    .bind(days)
    .bind(state.cfg.timezone.name())
    .fetch_all(&state.db);

    let model_fut = sqlx::query(
        r#"
        SELECT model,
               COUNT(*) AS requests,
               COALESCE(SUM(input_tokens), 0)::bigint AS input_tokens,
               COALESCE(SUM(output_tokens), 0)::bigint AS output_tokens,
               COALESCE(SUM(cache_read_tokens), 0)::bigint AS cache_read_tokens,
               COALESCE(SUM(total_tokens), 0)::bigint AS total_tokens,
               COALESCE(SUM(total_cost), 0) AS cost,
               COALESCE(SUM(actual_cost), 0) AS actual_cost
        FROM usage_logs
        WHERE api_key_id = $1 AND created_at >= now() - ($2 || ' days')::interval
        GROUP BY model ORDER BY total_tokens DESC
        "#,
    )
    .bind(snap.api_key_id)
    .bind(days)
    .fetch_all(&state.db);

    let err_fut = sqlx::query(
        r#"
        SELECT id, request_id, model, endpoint, status_code,
               user_safe_category, user_safe_message, duration_ms, created_at
        FROM ops_error_logs
        WHERE api_key_id = $1 AND created_at >= now() - ($2 || ' days')::interval
        ORDER BY created_at DESC LIMIT 20
        "#,
    )
    .bind(snap.api_key_id)
    .bind(days)
    .fetch_all(&state.db);

    let (uk_row, agg_row, daily_rows, model_rows, err_rows) =
        tokio::try_join!(uk_fut, agg_fut, daily_fut, model_fut, err_fut)
            .map_err(|e| AppError::Database(e.to_string()))?;

    let now = Utc::now();
    let peak = evaluate_peak_multiplier(&snap.group, now, state.cfg.timezone);
    let eff_mult = (snap.group.rate_multiplier * peak).round_dp(4);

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
                "cost": r.get::<Decimal, _>("cost"),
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
                "cost": r.get::<Decimal, _>("cost"),
                "actual_cost": r.get::<Decimal, _>("actual_cost"),
            })
        })
        .collect();

    let errors: Vec<serde_json::Value> = err_rows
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

    let now_eff = Utc::now();
    let day_start = business_day_midnight_epoch(now_eff, state.cfg.timezone);
    let week_start = business_week_monday_midnight_epoch(now_eff, state.cfg.timezone);
    let uw1: Option<DateTime<Utc>> = uk_row.get("u_window_1d_start");
    let uw7: Option<DateTime<Utc>> = uk_row.get("u_window_7d_start");
    let kw1: Option<DateTime<Utc>> = uk_row.get("k_window_1d_start");
    let kw7: Option<DateTime<Utc>> = uk_row.get("k_window_7d_start");

    Ok(json!({
        "mode": "quota_limited",
        "isValid": snap.key_status == "active",
        "status": snap.key_status,
        "key_name": snap.key_name,
        "masked_key": mask_api_key(&snap.key_prefix, &snap.key_last4),
        "group_name": snap.group.name,
        "unit": "USD",
        "effective_rate_multiplier": eff_mult,
        "user_quota": {
            "limit_5h": uk_row.get::<Option<Decimal>, _>("quota_limit_5h"),
            "limit_1d": uk_row.get::<Option<Decimal>, _>("quota_limit_1d"),
            "limit_7d": uk_row.get::<Option<Decimal>, _>("quota_limit_7d"),
            "limit_total": uk_row.get::<Option<Decimal>, _>("quota_limit_total"),
            "usage_5h": effective_rolling_5h_usage(
                uk_row.get::<Decimal, _>("u_usage_5h"),
                uk_row.get::<Option<DateTime<Utc>>, _>("u_window_5h_start"),
                now_eff,
            ),
            "usage_1d": effective_calendar_usage(uk_row.get::<Decimal, _>("u_usage_1d"), uw1, day_start),
            "usage_7d": effective_calendar_usage(uk_row.get::<Decimal, _>("u_usage_7d"), uw7, week_start),
            "usage_total": uk_row.get::<Decimal, _>("usage_total"),
            "window_5h_start": uk_row.get::<Option<DateTime<Utc>>, _>("u_window_5h_start"),
            "window_1d_start": uw1,
            "window_7d_start": uw7,
        },
        "key_quota": {
            "quota_limit": uk_row.get::<Option<Decimal>, _>("quota_limit"),
            "quota_used": uk_row.get::<Decimal, _>("quota_used"),
            "limit_5h": uk_row.get::<Option<Decimal>, _>("rate_limit_5h"),
            "limit_1d": uk_row.get::<Option<Decimal>, _>("rate_limit_1d"),
            "limit_7d": uk_row.get::<Option<Decimal>, _>("rate_limit_7d"),
            "usage_5h": effective_rolling_5h_usage(
                uk_row.get::<Decimal, _>("k_usage_5h"),
                uk_row.get::<Option<DateTime<Utc>>, _>("k_window_5h_start"),
                now_eff,
            ),
            "usage_1d": effective_calendar_usage(uk_row.get::<Decimal, _>("k_usage_1d"), kw1, day_start),
            "usage_7d": effective_calendar_usage(uk_row.get::<Decimal, _>("k_usage_7d"), kw7, week_start),
            "window_5h_start": uk_row.get::<Option<DateTime<Utc>>, _>("k_window_5h_start"),
            "window_1d_start": kw1,
            "window_7d_start": kw7,
        },
        "usage": {
            "today": {
                "requests": agg_row.get::<i64, _>("today_requests"),
                "input_tokens": agg_row.get::<i64, _>("today_input_tokens"),
                "output_tokens": agg_row.get::<i64, _>("today_output_tokens"),
                "cache_read_tokens": agg_row.get::<i64, _>("today_cache_read_tokens"),
                "total_tokens": agg_row.get::<i64, _>("today_total_tokens"),
                "cost": agg_row.get::<Decimal, _>("today_cost"),
                "actual_cost": agg_row.get::<Decimal, _>("today_actual_cost"),
            },
            "total": {
                "requests": agg_row.get::<i64, _>("total_requests"),
                "input_tokens": agg_row.get::<i64, _>("total_input_tokens"),
                "output_tokens": agg_row.get::<i64, _>("total_output_tokens"),
                "cache_read_tokens": agg_row.get::<i64, _>("total_cache_read_tokens"),
                "total_tokens": agg_row.get::<i64, _>("total_total_tokens"),
                "cost": agg_row.get::<Decimal, _>("total_cost"),
                "actual_cost": agg_row.get::<Decimal, _>("total_actual_cost"),
            },
            "average_duration_ms": agg_row.get::<f64, _>("avg_duration_ms"),
        },
        "daily_usage": daily,
        "model_stats": models,
        "recent_errors": errors,
    }))
}

const CODEX_SETUP_SCRIPT_TEMPLATE: &str =
    include_str!("../../assets/codex-apicloud-setup.sh");

/// `GET /codex-apicloud-setup.sh` — dynamically serves the macOS/Linux Codex CLI one-click setup script
/// with the current deployment's origin and `/v1` base URL injected.
pub async fn serve_codex_setup_script(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> impl IntoResponse {
    // Prefer explicitly configured PUBLIC_BASE_URL to prevent X-Forwarded-Host tampering (SEC-21)
    let origin = if let Some(configured) = state.cfg.public_base_url.as_deref()
        && (configured.starts_with("https://") || configured.starts_with("http://"))
        && configured.len() <= 260
        && configured.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':' | b'_' | b'/' | b'[' | b']')
        })
    {
        configured.trim_end_matches('/').to_string()
    } else {
        let trust = state.cfg.trust_proxy_headers;
        let raw_host = if trust {
            headers
                .get("x-forwarded-host")
                .or_else(|| headers.get(header::HOST))
        } else {
            headers.get(header::HOST)
        }
        .and_then(|v| v.to_str().ok())
        .map(|s| s.split(',').next().unwrap_or("").trim())
        .unwrap_or("localhost:8080");

        let safe_host = if !raw_host.is_empty()
            && raw_host.len() <= 253
            && raw_host.bytes().all(|b| {
                b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':' | b'_' | b'[' | b']')
            })
        {
            raw_host
        } else {
            "localhost:8080"
        };

        let raw_proto = if trust {
            headers
                .get("x-forwarded-proto")
                .and_then(|v| v.to_str().ok())
                .map(|s| s.split(',').next().unwrap_or("").trim().to_ascii_lowercase())
        } else {
            None
        };

        let proto = match raw_proto.as_deref() {
            Some("http") => "http",
            Some("https") => "https",
            _ => {
                if safe_host.starts_with("localhost") || safe_host.starts_with("127.0.0.1") {
                    "http"
                } else {
                    "https"
                }
            }
        };
        format!("{proto}://{safe_host}")
    };
    let base_url = format!("{origin}/v1");

    let body = CODEX_SETUP_SCRIPT_TEMPLATE
        .replace("__APICLOUD_ORIGIN__", &origin)
        .replace("__APICLOUD_BASE_URL__", &base_url);

    let mut resp_headers = HeaderMap::new();
    resp_headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/x-shellscript; charset=utf-8"),
    );
    resp_headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store"),
    );
    (StatusCode::OK, resp_headers, body)
}
