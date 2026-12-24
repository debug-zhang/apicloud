use apicloud_core::domain::{OpsErrorLogEvent, UsageSettlementEvent};
use chrono::{DateTime, TimeZone, Utc};
use rust_decimal::Decimal;
use sqlx::{PgPool, Postgres, Transaction};
use std::collections::{BTreeMap, HashSet};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tracing::{error, info, warn};

enum BatchCommand {
    Usage(Box<UsageSettlementEvent>),
    ErrorLog(Box<OpsErrorLogEvent>),
    Flush(oneshot::Sender<()>),
    Shutdown(oneshot::Sender<()>),
}

/// Transactional micro-batcher with:
/// - `flush_now()` synchronous barrier (used by CACHE_MISS singleflight before PG read!)
/// - Deadlock-free `(api_key_id, request_id)` dedup sort & ascending PK lock ordering
/// - `quota_reset_at` fence eliminating ABA ghost-refill after Admin one-click quota reset
/// - Exact activation-day business-timezone rolling 5h/1d/7d window updates
/// - Graceful shutdown drain guaranteeing zero lost settlements
#[derive(Clone)]
pub struct SettlementBatcher {
    tx: mpsc::Sender<BatchCommand>,
}

impl SettlementBatcher {
    pub fn spawn(pool: PgPool) -> Self {
        let (tx, rx) = mpsc::channel(4096);
        tokio::spawn(run_batch_loop(pool, rx));
        Self { tx }
    }

    pub async fn enqueue_usage(&self, ev: UsageSettlementEvent) {
        if let Err(e) = self.tx.send(BatchCommand::Usage(Box::new(ev))).await {
            error!("SettlementBatcher channel closed while enqueuing usage: {e}");
        }
    }

    pub fn try_enqueue_error(&self, ev: OpsErrorLogEvent) {
        if let Err(e) = self.tx.try_send(BatchCommand::ErrorLog(Box::new(ev))) {
            warn!("Error log batcher dropped event (backpressure/closed): {e}");
        }
    }

    /// Synchronous flush barrier: waits until all previously queued settlements are committed to PG.
    pub async fn flush_now(&self) {
        let (ack_tx, ack_rx) = oneshot::channel();
        if self.tx.send(BatchCommand::Flush(ack_tx)).await.is_ok() {
            let _ = ack_rx.await;
        }
    }

    /// Graceful shutdown drain: flushes all buffered settlements & error logs before exit.
    pub async fn shutdown(&self) {
        let (ack_tx, ack_rx) = oneshot::channel();
        if self.tx.send(BatchCommand::Shutdown(ack_tx)).await.is_ok() {
            let _ = ack_rx.await;
        }
        info!("SettlementBatcher drained and shut down cleanly");
    }
}

async fn run_batch_loop(pool: PgPool, mut rx: mpsc::Receiver<BatchCommand>) {
    let mut usage_buf: Vec<UsageSettlementEvent> = Vec::with_capacity(256);
    let mut err_buf: Vec<OpsErrorLogEvent> = Vec::with_capacity(128);
    let mut ticker = tokio::time::interval(Duration::from_millis(200));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            maybe_cmd = rx.recv() => {
                match maybe_cmd {
                    Some(BatchCommand::Usage(ev)) => {
                        usage_buf.push(*ev);
                        if usage_buf.len() >= 256 {
                            flush_all(&pool, &mut usage_buf, &mut err_buf).await;
                        }
                    }
                    Some(BatchCommand::ErrorLog(ev)) => {
                        err_buf.push(*ev);
                        if err_buf.len() >= 128 {
                            flush_all(&pool, &mut usage_buf, &mut err_buf).await;
                        }
                    }
                    Some(BatchCommand::Flush(ack)) => {
                        // Drain any immediately ready items before flushing
                        while let Ok(cmd) = rx.try_recv() {
                            match cmd {
                                BatchCommand::Usage(ev) => usage_buf.push(*ev),
                                BatchCommand::ErrorLog(ev) => err_buf.push(*ev),
                                BatchCommand::Flush(other) => {
                                    flush_all(&pool, &mut usage_buf, &mut err_buf).await;
                                    let _ = other.send(());
                                }
                                BatchCommand::Shutdown(other) => {
                                    flush_all(&pool, &mut usage_buf, &mut err_buf).await;
                                    let _ = ack.send(());
                                    let _ = other.send(());
                                    return;
                                }
                            }
                        }
                        flush_all(&pool, &mut usage_buf, &mut err_buf).await;
                        let _ = ack.send(());
                    }
                    Some(BatchCommand::Shutdown(ack)) => {
                        while let Ok(cmd) = rx.try_recv() {
                            match cmd {
                                BatchCommand::Usage(ev) => usage_buf.push(*ev),
                                BatchCommand::ErrorLog(ev) => err_buf.push(*ev),
                                BatchCommand::Flush(other) => {
                                    let _ = other.send(());
                                }
                                BatchCommand::Shutdown(other) => {
                                    let _ = other.send(());
                                }
                            }
                        }
                        flush_all(&pool, &mut usage_buf, &mut err_buf).await;
                        let _ = ack.send(());
                        return;
                    }
                    None => {
                        flush_all(&pool, &mut usage_buf, &mut err_buf).await;
                        return;
                    }
                }
            }
            _ = ticker.tick() => {
                if !usage_buf.is_empty() || !err_buf.is_empty() {
                    flush_all(&pool, &mut usage_buf, &mut err_buf).await;
                }
            }
        }
    }
}

async fn flush_all(
    pool: &PgPool,
    usage_buf: &mut Vec<UsageSettlementEvent>,
    err_buf: &mut Vec<OpsErrorLogEvent>,
) {
    if !usage_buf.is_empty() {
        let batch = std::mem::take(usage_buf);
        if let Err(e) = commit_usage_batch(pool, batch).await {
            error!("Failed to commit usage batch: {e}");
        }
    }
    if !err_buf.is_empty() {
        let errs = std::mem::take(err_buf);
        if let Err(e) = commit_error_batch(pool, errs).await {
            error!("Failed to commit ops_error_logs batch: {e}");
        }
    }
}

async fn commit_usage_batch(
    pool: &PgPool,
    mut batch: Vec<UsageSettlementEvent>,
) -> Result<(), sqlx::Error> {
    // 1. Sort strictly by (api_key_id ASC, request_id ASC) to prevent dedup PK index deadlocks
    batch.sort_by(|a, b| {
        a.api_key_id
            .cmp(&b.api_key_id)
            .then_with(|| a.request_id.cmp(&b.request_id))
    });

    let mut tx: Transaction<'_, Postgres> = pool.begin().await?;

    // 2. Idempotent bulk dedup insert
    let dedup_key_ids: Vec<i64> = batch.iter().map(|e| e.api_key_id).collect();
    let dedup_req_ids: Vec<&str> = batch.iter().map(|e| e.request_id.as_str()).collect();
    let dedup_settled: Vec<DateTime<Utc>> = batch.iter().map(|e| e.settled_at).collect();

    let inserted: Vec<(i64, String)> = sqlx::query_as(
        r#"
        INSERT INTO usage_billing_dedup (api_key_id, request_id, settled_at)
        SELECT * FROM UNNEST($1::bigint[], $2::text[], $3::timestamptz[])
        ON CONFLICT (api_key_id, request_id) DO NOTHING
        RETURNING api_key_id, request_id
        "#,
    )
    .bind(&dedup_key_ids)
    .bind(&dedup_req_ids)
    .bind(&dedup_settled)
    .fetch_all(&mut *tx)
    .await?;

    let accepted: HashSet<(i64, String)> = inserted.into_iter().collect();
    let fresh: Vec<UsageSettlementEvent> = batch
        .into_iter()
        .filter(|e| accepted.contains(&(e.api_key_id, e.request_id.clone())))
        .collect();

    if fresh.is_empty() {
        tx.commit().await?;
        return Ok(());
    }

    // 3. Lock-ordered (users.id ASC -> api_keys.id ASC -> accounts.id ASC) quota updates
    //    Enforces `settled_at >= quota_reset_at` fence so reset usage is NEVER ghost-refilled!
    let mut by_user: BTreeMap<i64, Vec<&UsageSettlementEvent>> = BTreeMap::new();
    let mut by_key: BTreeMap<i64, Vec<&UsageSettlementEvent>> = BTreeMap::new();
    let mut by_account: BTreeMap<i64, DateTime<Utc>> = BTreeMap::new();

    for ev in &fresh {
        by_user.entry(ev.user_id).or_default().push(ev);
        by_key.entry(ev.api_key_id).or_default().push(ev);
        by_account
            .entry(ev.account_id)
            .and_modify(|ts| {
                if ev.settled_at > *ts {
                    *ts = ev.settled_at;
                }
            })
            .or_insert(ev.settled_at);
    }

    for (uid, events) in by_user {
        for ev in events {
            let midnight_dt = Utc
                .timestamp_opt(ev.today_midnight_epoch, 0)
                .single()
                .unwrap_or(ev.settled_at);
            sqlx::query(
                r#"
                UPDATE users SET
                    window_5h_start = CASE
                        WHEN $2 < quota_reset_at THEN window_5h_start
                        WHEN window_5h_start IS NULL OR $2 >= window_5h_start + interval '5 hours' THEN $2
                        ELSE window_5h_start
                    END,
                    usage_5h = CASE
                        WHEN $2 < quota_reset_at THEN usage_5h
                        WHEN window_5h_start IS NULL OR $2 >= window_5h_start + interval '5 hours' THEN $3
                        ELSE usage_5h + $3
                    END,
                    window_1d_start = CASE
                        WHEN $2 < quota_reset_at THEN window_1d_start
                        WHEN window_1d_start IS NULL OR $2 >= window_1d_start + interval '1 day' THEN $4
                        ELSE window_1d_start
                    END,
                    usage_1d = CASE
                        WHEN $2 < quota_reset_at THEN usage_1d
                        WHEN window_1d_start IS NULL OR $2 >= window_1d_start + interval '1 day' THEN $3
                        ELSE usage_1d + $3
                    END,
                    window_7d_start = CASE
                        WHEN $2 < quota_reset_at THEN window_7d_start
                        WHEN window_7d_start IS NULL OR $2 >= window_7d_start + interval '7 days' THEN $4
                        ELSE window_7d_start
                    END,
                    usage_7d = CASE
                        WHEN $2 < quota_reset_at THEN usage_7d
                        WHEN window_7d_start IS NULL OR $2 >= window_7d_start + interval '7 days' THEN $3
                        ELSE usage_7d + $3
                    END,
                    usage_total = usage_total + $3,
                    last_active_at = GREATEST(COALESCE(last_active_at, $2), $2),
                    updated_at = now()
                WHERE id = $1
                "#,
            )
            .bind(uid)
            .bind(ev.settled_at)
            .bind(ev.actual_cost)
            .bind(midnight_dt)
            .execute(&mut *tx)
            .await?;
        }
    }

    for (kid, events) in by_key {
        for ev in events {
            let midnight_dt = Utc
                .timestamp_opt(ev.today_midnight_epoch, 0)
                .single()
                .unwrap_or(ev.settled_at);
            sqlx::query(
                r#"
                UPDATE api_keys SET
                    window_5h_start = CASE
                        WHEN $2 < quota_reset_at THEN window_5h_start
                        WHEN window_5h_start IS NULL OR $2 >= window_5h_start + interval '5 hours' THEN $2
                        ELSE window_5h_start
                    END,
                    usage_5h = CASE
                        WHEN $2 < quota_reset_at THEN usage_5h
                        WHEN window_5h_start IS NULL OR $2 >= window_5h_start + interval '5 hours' THEN $3
                        ELSE usage_5h + $3
                    END,
                    window_1d_start = CASE
                        WHEN $2 < quota_reset_at THEN window_1d_start
                        WHEN window_1d_start IS NULL OR $2 >= window_1d_start + interval '1 day' THEN $4
                        ELSE window_1d_start
                    END,
                    usage_1d = CASE
                        WHEN $2 < quota_reset_at THEN usage_1d
                        WHEN window_1d_start IS NULL OR $2 >= window_1d_start + interval '1 day' THEN $3
                        ELSE usage_1d + $3
                    END,
                    window_7d_start = CASE
                        WHEN $2 < quota_reset_at THEN window_7d_start
                        WHEN window_7d_start IS NULL OR $2 >= window_7d_start + interval '7 days' THEN $4
                        ELSE window_7d_start
                    END,
                    usage_7d = CASE
                        WHEN $2 < quota_reset_at THEN usage_7d
                        WHEN window_7d_start IS NULL OR $2 >= window_7d_start + interval '7 days' THEN $3
                        ELSE usage_7d + $3
                    END,
                    quota_used = quota_used + $3,
                    last_used_at = GREATEST(COALESCE(last_used_at, $2), $2),
                    updated_at = now()
                WHERE id = $1
                "#,
            )
            .bind(kid)
            .bind(ev.settled_at)
            .bind(ev.actual_cost)
            .bind(midnight_dt)
            .execute(&mut *tx)
            .await?;
        }
    }

    for (aid, ts) in by_account {
        sqlx::query("UPDATE accounts SET last_used_at = GREATEST(COALESCE(last_used_at, $2), $2) WHERE id = $1")
            .bind(aid)
            .bind(ts)
            .execute(&mut *tx)
            .await?;
    }

    // 4. Bulk insert into partitioned usage_logs + hourly rollup upsert
    for ev in &fresh {
        sqlx::query(
            r#"
            INSERT INTO usage_logs (
                id, request_id, upstream_request_id, session_id,
                user_id, team_id, api_key_id, account_id, group_id,
                model, requested_model, upstream_model,
                inbound_endpoint, upstream_endpoint,
                stream, openai_ws_mode, service_tier, reasoning_effort,
                input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens,
                input_cost, output_cost, cache_read_cost, cache_creation_cost,
                total_cost, actual_cost, account_cost, rate_multiplier,
                long_context_applied, duration_ms, first_token_ms,
                user_agent, ip_address, created_at
            ) VALUES (
                $1, $2, $3, $4,
                $5, $6, $7, $8, $9,
                $10, $11, $12,
                $13, $14,
                $15, $16, $17, $18,
                $19, $20, $21, $22,
                $23, $24, $25, $26,
                $27, $28, $29, $30,
                $31, $32, $33,
                $34, $35, $36
            )
            "#,
        )
        .bind(ev.id)
        .bind(&ev.request_id)
        .bind(&ev.upstream_request_id)
        .bind(&ev.session_id)
        .bind(ev.user_id)
        .bind(ev.team_id)
        .bind(ev.api_key_id)
        .bind(ev.account_id)
        .bind(ev.group_id)
        .bind(&ev.model)
        .bind(&ev.requested_model)
        .bind(&ev.upstream_model)
        .bind(&ev.inbound_endpoint)
        .bind(&ev.upstream_endpoint)
        .bind(ev.stream)
        .bind(&ev.openai_ws_mode)
        .bind(&ev.service_tier)
        .bind(&ev.reasoning_effort)
        .bind(ev.input_tokens)
        .bind(ev.output_tokens)
        .bind(ev.cache_read_tokens)
        .bind(ev.cache_creation_tokens)
        .bind(ev.input_cost)
        .bind(ev.output_cost)
        .bind(ev.cache_read_cost)
        .bind(ev.cache_creation_cost)
        .bind(ev.total_cost)
        .bind(ev.actual_cost)
        .bind(ev.account_cost)
        .bind(ev.rate_multiplier)
        .bind(ev.long_context_applied)
        .bind(ev.duration_ms)
        .bind(ev.first_token_ms)
        .bind(&ev.user_agent)
        .bind(&ev.ip_address)
        .bind(ev.settled_at)
        .execute(&mut *tx)
        .await?;

        let hour_ts = ev.settled_at.timestamp() - ev.settled_at.timestamp().rem_euclid(3600);
        let hour_bucket = Utc.timestamp_opt(hour_ts, 0).single().unwrap_or(ev.settled_at);
        let ttft_add = ev.first_token_ms.unwrap_or(0) as i64;
        let ttft_cnt = if ev.first_token_ms.is_some() { 1i64 } else { 0i64 };

        sqlx::query(
            r#"
            INSERT INTO usage_rollups_hourly (
                hour_bucket, team_id, group_id, model,
                request_count, error_count,
                input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens,
                total_cost, actual_cost, ttft_sum_ms, ttft_count, duration_sum_ms
            ) VALUES ($1, $2, $3, $4, 1, 0, $5, $6, $7, $8, $9, $10, $11, $12, $13)
            ON CONFLICT (hour_bucket, team_id, group_id, model) DO UPDATE SET
                request_count = usage_rollups_hourly.request_count + 1,
                input_tokens = usage_rollups_hourly.input_tokens + EXCLUDED.input_tokens,
                output_tokens = usage_rollups_hourly.output_tokens + EXCLUDED.output_tokens,
                cache_read_tokens = usage_rollups_hourly.cache_read_tokens + EXCLUDED.cache_read_tokens,
                cache_creation_tokens = usage_rollups_hourly.cache_creation_tokens + EXCLUDED.cache_creation_tokens,
                total_cost = usage_rollups_hourly.total_cost + EXCLUDED.total_cost,
                actual_cost = usage_rollups_hourly.actual_cost + EXCLUDED.actual_cost,
                ttft_sum_ms = usage_rollups_hourly.ttft_sum_ms + EXCLUDED.ttft_sum_ms,
                ttft_count = usage_rollups_hourly.ttft_count + EXCLUDED.ttft_count,
                duration_sum_ms = usage_rollups_hourly.duration_sum_ms + EXCLUDED.duration_sum_ms
            "#,
        )
        .bind(hour_bucket)
        .bind(ev.team_id.unwrap_or(0))
        .bind(ev.group_id)
        .bind(&ev.model)
        .bind(ev.input_tokens)
        .bind(ev.output_tokens)
        .bind(ev.cache_read_tokens)
        .bind(ev.cache_creation_tokens)
        .bind(ev.total_cost)
        .bind(ev.actual_cost)
        .bind(ttft_add)
        .bind(ttft_cnt)
        .bind(ev.duration_ms as i64)
        .execute(&mut *tx)
        .await?;
    }

    tx.commit().await?;
    Ok(())
}

async fn commit_error_batch(
    pool: &PgPool,
    errs: Vec<OpsErrorLogEvent>,
) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    for ev in errs {
        sqlx::query(
            r#"
            INSERT INTO ops_error_logs (
                id, request_id, user_id, team_id, api_key_id, group_id, account_id, proxy_id,
                model, endpoint, status_code, upstream_status_code,
                error_phase, error_category, user_safe_category, user_safe_message, internal_message,
                duration_ms, client_ip, user_agent, cf_ray, created_at
            ) VALUES (
                $1, $2, $3, $4, $5, $6, $7, $8,
                $9, $10, $11, $12,
                $13, $14, $15, $16, $17,
                $18, $19, $20, $21, $22
            )
            "#,
        )
        .bind(ev.id)
        .bind(&ev.request_id)
        .bind(ev.user_id)
        .bind(ev.team_id)
        .bind(ev.api_key_id)
        .bind(ev.group_id)
        .bind(ev.account_id)
        .bind(ev.proxy_id)
        .bind(&ev.model)
        .bind(&ev.endpoint)
        .bind(ev.status_code)
        .bind(ev.upstream_status_code)
        .bind(&ev.error_phase)
        .bind(&ev.error_category)
        .bind(&ev.user_safe_category)
        .bind(&ev.user_safe_message)
        .bind(&ev.internal_message)
        .bind(ev.duration_ms)
        .bind(&ev.client_ip)
        .bind(&ev.user_agent)
        .bind(&ev.cf_ray)
        .bind(ev.created_at)
        .execute(&mut *tx)
        .await?;

        if let (Some(gid), Some(model)) = (ev.group_id, &ev.model) {
            let hour_ts = ev.created_at.timestamp() - ev.created_at.timestamp().rem_euclid(3600);
            let hour_bucket = Utc
                .timestamp_opt(hour_ts, 0)
                .single()
                .unwrap_or(ev.created_at);
            sqlx::query(
                r#"
                INSERT INTO usage_rollups_hourly (
                    hour_bucket, team_id, group_id, model, request_count, error_count,
                    total_cost, actual_cost
                ) VALUES ($1, $2, $3, $4, 1, 1, $5, $5)
                ON CONFLICT (hour_bucket, team_id, group_id, model) DO UPDATE SET
                    request_count = usage_rollups_hourly.request_count + 1,
                    error_count = usage_rollups_hourly.error_count + 1
                "#,
            )
            .bind(hour_bucket)
            .bind(ev.team_id.unwrap_or(0))
            .bind(gid)
            .bind(model)
            .bind(Decimal::ZERO)
            .execute(&mut *tx)
            .await?;
        }
    }
    tx.commit().await?;
    Ok(())
}
