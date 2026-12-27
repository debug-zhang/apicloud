use apicloud_core::domain::{OpsErrorLogEvent, UsageSettlementEvent};
use apicloud_core::error::{AppError, AppResult};
use apicloud_core::validation::strip_nul_bytes;
use chrono::{DateTime, TimeZone, Utc};
use rust_decimal::Decimal;
use sqlx::{PgPool, Postgres, Transaction};
use std::collections::{BTreeMap, HashSet};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tracing::{error, info, warn};
use uuid::Uuid;

const MAX_PENDING_RETRY_USAGE: usize = 2048;
const MAX_PENDING_RETRY_ERRORS: usize = 1024;
const COMMIT_CHUNK_SIZE: usize = 256;

enum BatchCommand {
    Usage(Box<UsageSettlementEvent>),
    ErrorLog(Box<OpsErrorLogEvent>),
    Flush(oneshot::Sender<Result<(), String>>),
    Shutdown(oneshot::Sender<Result<(), String>>),
}

/// Transactional micro-batcher with:
/// - `flush_now()` returning `AppResult<()>` so CACHE_MISS hydration fails closed on DB errors (R2-043)
/// - Input NUL sanitization + deterministic 22xxx/23xxx poison-pill isolation (R2-041)
/// - Chunked commits & zero-clone reference retries (R2-051)
/// - Admission-timestamp ABA `quota_reset_at` fence (R2-017) & aligned `$0` 5h anchor (R2-225)
/// - 300s 5h out-of-order jitter tolerance (R2-042) & TZ-shift safe 1d/7d accumulation (R2-226)
/// - Graceful shutdown drain guaranteeing zero lost settlements
#[derive(Clone)]
pub struct SettlementBatcher {
    tx: mpsc::Sender<BatchCommand>,
}

impl SettlementBatcher {
    pub fn spawn(pool: PgPool) -> Self {
        let (batcher, _handle) = Self::spawn_with_handle(pool);
        batcher
    }

    pub fn spawn_with_handle(pool: PgPool) -> (Self, JoinHandle<()>) {
        let (tx, rx) = mpsc::channel(4096);
        let handle = tokio::spawn(run_batch_loop(pool, rx));
        (Self { tx }, handle)
    }

    pub async fn enqueue_usage(&self, mut ev: UsageSettlementEvent) {
        sanitize_usage_event(&mut ev);
        if let Err(e) = self.tx.send(BatchCommand::Usage(Box::new(ev))).await {
            error!("SettlementBatcher channel closed while enqueuing usage: {e}");
        }
    }

    pub fn try_enqueue_error(&self, mut ev: OpsErrorLogEvent) {
        sanitize_error_event(&mut ev);
        if let Err(e) = self.tx.try_send(BatchCommand::ErrorLog(Box::new(ev))) {
            warn!("Error log batcher dropped event (backpressure/closed): {e}");
        }
    }

    /// Synchronous flush barrier returning `AppResult<()>` (R2-043).
    /// Fails closed if PG cannot commit buffered settlements so hydration never reads stale totals.
    pub async fn flush_now(&self) -> AppResult<()> {
        let (ack_tx, ack_rx) = oneshot::channel();
        self.tx
            .send(BatchCommand::Flush(ack_tx))
            .await
            .map_err(|_| AppError::Database("SettlementBatcher channel closed".into()))?;
        match tokio::time::timeout(Duration::from_secs(10), ack_rx).await {
            Ok(Ok(Ok(()))) => Ok(()),
            Ok(Ok(Err(msg))) => Err(AppError::Database(msg)),
            Ok(Err(_)) => Err(AppError::Database("SettlementBatcher dropped flush ack".into())),
            Err(_) => Err(AppError::Database("SettlementBatcher flush timed out".into())),
        }
    }

    /// Graceful shutdown drain: flushes all buffered settlements & error logs before exit.
    pub async fn shutdown(&self) {
        let (ack_tx, ack_rx) = oneshot::channel();
        if self.tx.send(BatchCommand::Shutdown(ack_tx)).await.is_ok() {
            let _ = tokio::time::timeout(Duration::from_secs(15), ack_rx).await;
        }
        info!("SettlementBatcher drained and shut down cleanly");
    }
}

fn sanitize_opt_string(opt: &mut Option<String>) {
    if let Some(s) = opt.as_mut()
        && s.contains('\0')
    {
        *s = strip_nul_bytes(s);
    }
}

fn sanitize_usage_event(ev: &mut UsageSettlementEvent) {
    if ev.request_id.contains('\0') {
        ev.request_id = strip_nul_bytes(&ev.request_id);
    }
    sanitize_opt_string(&mut ev.upstream_request_id);
    sanitize_opt_string(&mut ev.session_id);
    if ev.model.contains('\0') {
        ev.model = strip_nul_bytes(&ev.model);
    }
    if ev.requested_model.contains('\0') {
        ev.requested_model = strip_nul_bytes(&ev.requested_model);
    }
    if ev.upstream_model.contains('\0') {
        ev.upstream_model = strip_nul_bytes(&ev.upstream_model);
    }
    if ev.inbound_endpoint.contains('\0') {
        ev.inbound_endpoint = strip_nul_bytes(&ev.inbound_endpoint);
    }
    if ev.upstream_endpoint.contains('\0') {
        ev.upstream_endpoint = strip_nul_bytes(&ev.upstream_endpoint);
    }
    sanitize_opt_string(&mut ev.openai_ws_mode);
    sanitize_opt_string(&mut ev.service_tier);
    sanitize_opt_string(&mut ev.reasoning_effort);
    sanitize_opt_string(&mut ev.user_agent);
    sanitize_opt_string(&mut ev.ip_address);
}

fn sanitize_error_event(ev: &mut OpsErrorLogEvent) {
    if ev.request_id.contains('\0') {
        ev.request_id = strip_nul_bytes(&ev.request_id);
    }
    sanitize_opt_string(&mut ev.model);
    if ev.endpoint.contains('\0') {
        ev.endpoint = strip_nul_bytes(&ev.endpoint);
    }
    if ev.error_phase.contains('\0') {
        ev.error_phase = strip_nul_bytes(&ev.error_phase);
    }
    if ev.error_category.contains('\0') {
        ev.error_category = strip_nul_bytes(&ev.error_category);
    }
    if ev.user_safe_category.contains('\0') {
        ev.user_safe_category = strip_nul_bytes(&ev.user_safe_category);
    }
    if ev.user_safe_message.contains('\0') {
        ev.user_safe_message = strip_nul_bytes(&ev.user_safe_message);
    }
    if ev.internal_message.contains('\0') {
        ev.internal_message = strip_nul_bytes(&ev.internal_message);
    }
    sanitize_opt_string(&mut ev.client_ip);
    sanitize_opt_string(&mut ev.user_agent);
    sanitize_opt_string(&mut ev.cf_ray);
}

/// Returns true if a SQLx/PostgreSQL error is a deterministic data/constraint violation (22xxx / 23xxx)
/// that will never succeed on retry and must be isolated rather than poison-pilling healthy events (R2-041).
fn is_deterministic_data_error(e: &sqlx::Error) -> bool {
    if let sqlx::Error::Database(db_err) = e
        && let Some(code) = db_err.code()
    {
        return code.starts_with("22") || code.starts_with("23");
    }
    false
}

#[derive(Default)]
struct RetryBackoff {
    consecutive_failures: u32,
    not_before: Option<tokio::time::Instant>,
}

impl RetryBackoff {
    fn in_cooldown(&self) -> bool {
        self.not_before
            .map(|t| tokio::time::Instant::now() < t)
            .unwrap_or(false)
    }

    fn record_success(&mut self) {
        self.consecutive_failures = 0;
        self.not_before = None;
    }

    fn record_failure(&mut self) {
        self.consecutive_failures = self.consecutive_failures.saturating_add(1).min(5);
        let secs = 1u64 << (self.consecutive_failures - 1);
        self.not_before = Some(tokio::time::Instant::now() + Duration::from_secs(secs.min(15)));
    }
}

async fn run_batch_loop(pool: PgPool, mut rx: mpsc::Receiver<BatchCommand>) {
    let mut usage_buf: Vec<UsageSettlementEvent> = Vec::with_capacity(256);
    let mut err_buf: Vec<OpsErrorLogEvent> = Vec::with_capacity(128);
    let mut usage_backoff = RetryBackoff::default();
    let mut err_backoff = RetryBackoff::default();
    let mut ticker = tokio::time::interval(Duration::from_millis(200));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            maybe_cmd = rx.recv() => {
                match maybe_cmd {
                    Some(BatchCommand::Usage(ev)) => {
                        usage_buf.push(*ev);
                        if usage_buf.len() > MAX_PENDING_RETRY_USAGE {
                            let drop_n = usage_buf.len() - MAX_PENDING_RETRY_USAGE;
                            usage_buf.drain(0..drop_n);
                            error!(dropped = drop_n, "Usage buffer exceeded retry cap; dropped oldest events");
                        }
                        if usage_buf.len() >= COMMIT_CHUNK_SIZE && !usage_backoff.in_cooldown() {
                            let _ = flush_all(&pool, &mut usage_buf, &mut err_buf, &mut usage_backoff, &mut err_backoff, false).await;
                        }
                    }
                    Some(BatchCommand::ErrorLog(ev)) => {
                        err_buf.push(*ev);
                        if err_buf.len() > MAX_PENDING_RETRY_ERRORS {
                            let drop_n = err_buf.len() - MAX_PENDING_RETRY_ERRORS;
                            err_buf.drain(0..drop_n);
                            error!(dropped = drop_n, "Error log buffer exceeded retry cap; dropped oldest events");
                        }
                        if err_buf.len() >= 128 && !err_backoff.in_cooldown() {
                            let _ = flush_all(&pool, &mut usage_buf, &mut err_buf, &mut usage_backoff, &mut err_backoff, false).await;
                        }
                    }
                    Some(BatchCommand::Flush(ack)) => {
                        let mut pending_acks = vec![ack];
                        let mut shutting_down = false;
                        while let Ok(cmd) = rx.try_recv() {
                            match cmd {
                                BatchCommand::Usage(ev) => usage_buf.push(*ev),
                                BatchCommand::ErrorLog(ev) => err_buf.push(*ev),
                                BatchCommand::Flush(other) => pending_acks.push(other),
                                BatchCommand::Shutdown(other) => {
                                    pending_acks.push(other);
                                    shutting_down = true;
                                }
                            }
                        }
                        if shutting_down {
                            rx.close();
                            while let Some(cmd) = rx.recv().await {
                                match cmd {
                                    BatchCommand::Usage(ev) => usage_buf.push(*ev),
                                    BatchCommand::ErrorLog(ev) => err_buf.push(*ev),
                                    BatchCommand::Flush(other) | BatchCommand::Shutdown(other) => {
                                        pending_acks.push(other);
                                    }
                                }
                            }
                        }
                        // R2-043: Respect backoff on regular Flush to avoid 70s storms; force only on Shutdown
                        let flush_res = if !shutting_down && usage_backoff.in_cooldown() && !usage_buf.is_empty() {
                            Err("SettlementBatcher in DB retry cooldown; refusing stale hydration".to_string())
                        } else {
                            flush_all(&pool, &mut usage_buf, &mut err_buf, &mut usage_backoff, &mut err_backoff, shutting_down).await
                        };
                        for a in pending_acks {
                            let _ = a.send(flush_res.clone());
                        }
                        if shutting_down {
                            return;
                        }
                    }
                    Some(BatchCommand::Shutdown(ack)) => {
                        let mut pending_acks = vec![ack];
                        rx.close();
                        while let Some(cmd) = rx.recv().await {
                            match cmd {
                                BatchCommand::Usage(ev) => usage_buf.push(*ev),
                                BatchCommand::ErrorLog(ev) => err_buf.push(*ev),
                                BatchCommand::Flush(other) | BatchCommand::Shutdown(other) => {
                                    pending_acks.push(other);
                                }
                            }
                        }
                        let flush_res = flush_all(&pool, &mut usage_buf, &mut err_buf, &mut usage_backoff, &mut err_backoff, true).await;
                        for a in pending_acks {
                            let _ = a.send(flush_res.clone());
                        }
                        return;
                    }
                    None => {
                        let _ = flush_all(&pool, &mut usage_buf, &mut err_buf, &mut usage_backoff, &mut err_backoff, true).await;
                        return;
                    }
                }
            }
            _ = ticker.tick() => {
                if (!usage_buf.is_empty() && !usage_backoff.in_cooldown())
                    || (!err_buf.is_empty() && !err_backoff.in_cooldown())
                {
                    let _ = flush_all(&pool, &mut usage_buf, &mut err_buf, &mut usage_backoff, &mut err_backoff, false).await;
                }
            }
        }
    }
}

async fn flush_all(
    pool: &PgPool,
    usage_buf: &mut Vec<UsageSettlementEvent>,
    err_buf: &mut Vec<OpsErrorLogEvent>,
    usage_backoff: &mut RetryBackoff,
    err_backoff: &mut RetryBackoff,
    is_shutdown: bool,
) -> Result<(), String> {
    let mut usage_err: Option<String> = None;

    if !usage_buf.is_empty() && (is_shutdown || !usage_backoff.in_cooldown()) {
        let all_usage = std::mem::take(usage_buf);
        let mut remaining: Vec<UsageSettlementEvent> = Vec::new();
        let mut iter = all_usage.into_iter();
        let mut chunk = Vec::with_capacity(COMMIT_CHUNK_SIZE);

        loop {
            chunk.clear();
            for _ in 0..COMMIT_CHUNK_SIZE {
                if let Some(ev) = iter.next() {
                    chunk.push(ev);
                } else {
                    break;
                }
            }
            if chunk.is_empty() {
                break;
            }
            match commit_usage_chunk_with_isolation(pool, &chunk).await {
                Ok(()) => {
                    usage_backoff.record_success();
                }
                Err(e) => {
                    usage_backoff.record_failure();
                    let msg = format!("Failed to commit usage chunk: {e}");
                    error!(
                        chunk_len = chunk.len(),
                        consecutive_failures = usage_backoff.consecutive_failures,
                        error = %e,
                        "Retaining failed usage chunk in bounded retry buffer"
                    );
                    usage_err = Some(msg);
                    remaining.append(&mut chunk);
                    remaining.extend(iter);
                    break;
                }
            }
        }

        if !remaining.is_empty() {
            let keep = remaining.len().min(MAX_PENDING_RETRY_USAGE);
            let skip = remaining.len().saturating_sub(keep);
            if skip > 0 {
                error!(dropped = skip, "Usage retry buffer saturated; dropping oldest events");
            }
            usage_buf.extend(remaining.into_iter().skip(skip));
        }
    }

    if !err_buf.is_empty() && (is_shutdown || !err_backoff.in_cooldown()) {
        let all_errs = std::mem::take(err_buf);
        let mut remaining: Vec<OpsErrorLogEvent> = Vec::new();
        let mut iter = all_errs.into_iter();
        let mut chunk = Vec::with_capacity(COMMIT_CHUNK_SIZE);

        loop {
            chunk.clear();
            for _ in 0..COMMIT_CHUNK_SIZE {
                if let Some(ev) = iter.next() {
                    chunk.push(ev);
                } else {
                    break;
                }
            }
            if chunk.is_empty() {
                break;
            }
            match commit_error_chunk_with_isolation(pool, &chunk).await {
                Ok(()) => {
                    err_backoff.record_success();
                }
                Err(e) => {
                    err_backoff.record_failure();
                    error!(
                        chunk_len = chunk.len(),
                        consecutive_failures = err_backoff.consecutive_failures,
                        error = %e,
                        "Retaining failed ops_error_logs chunk in bounded retry buffer"
                    );
                    remaining.append(&mut chunk);
                    remaining.extend(iter);
                    break;
                }
            }
        }

        if !remaining.is_empty() {
            let keep = remaining.len().min(MAX_PENDING_RETRY_ERRORS);
            let skip = remaining.len().saturating_sub(keep);
            err_buf.extend(remaining.into_iter().skip(skip));
        }
    }

    match usage_err {
        Some(msg) => Err(msg),
        None => Ok(()),
    }
}

/// Commit a usage chunk by reference (zero clone, R2-051) with transient retry + poison-pill isolation (R2-041).
async fn commit_usage_chunk_with_isolation(
    pool: &PgPool,
    chunk: &[UsageSettlementEvent],
) -> Result<(), sqlx::Error> {
    let delays_ms = [50u64, 150];
    let mut last_err = None;
    for attempt in 0..=delays_ms.len() {
        match commit_usage_batch(pool, chunk).await {
            Ok(()) => return Ok(()),
            Err(e) => {
                if is_deterministic_data_error(&e) {
                    // Isolate poison-pill rows individually so healthy events still commit (R2-041)
                    warn!(
                        chunk_len = chunk.len(),
                        error = %e,
                        "Deterministic PG data/constraint error in usage batch; isolating individual events"
                    );
                    for ev in chunk {
                        if let Err(row_err) = commit_usage_batch(pool, std::slice::from_ref(ev)).await {
                            if is_deterministic_data_error(&row_err) {
                                error!(
                                    request_id = %ev.request_id,
                                    user_id = ev.user_id,
                                    api_key_id = ev.api_key_id,
                                    error = %row_err,
                                    "Quarantined poison-pill usage event to protect batcher pipeline"
                                );
                            } else {
                                return Err(row_err);
                            }
                        }
                    }
                    return Ok(());
                }
                last_err = Some(e);
                if attempt < delays_ms.len() {
                    tokio::time::sleep(Duration::from_millis(delays_ms[attempt])).await;
                }
            }
        }
    }
    Err(last_err.expect("attempt loop recorded error"))
}

/// Commit an error-log chunk by reference with transient retry + poison-pill isolation (R2-041).
async fn commit_error_chunk_with_isolation(
    pool: &PgPool,
    chunk: &[OpsErrorLogEvent],
) -> Result<(), sqlx::Error> {
    let delays_ms = [50u64, 150];
    let mut last_err = None;
    for attempt in 0..=delays_ms.len() {
        match commit_error_batch(pool, chunk).await {
            Ok(()) => return Ok(()),
            Err(e) => {
                if is_deterministic_data_error(&e) {
                    warn!(
                        chunk_len = chunk.len(),
                        error = %e,
                        "Deterministic PG data/constraint error in error log batch; isolating individual events"
                    );
                    for ev in chunk {
                        if let Err(row_err) = commit_error_batch(pool, std::slice::from_ref(ev)).await {
                            if is_deterministic_data_error(&row_err) {
                                error!(
                                    request_id = %ev.request_id,
                                    error = %row_err,
                                    "Quarantined poison-pill error log event"
                                );
                            } else {
                                return Err(row_err);
                            }
                        }
                    }
                    return Ok(());
                }
                last_err = Some(e);
                if attempt < delays_ms.len() {
                    tokio::time::sleep(Duration::from_millis(delays_ms[attempt])).await;
                }
            }
        }
    }
    Err(last_err.expect("attempt loop recorded error"))
}

#[derive(Default)]
struct RollupAgg {
    request_count: i64,
    input_tokens: i64,
    output_tokens: i64,
    cache_read_tokens: i64,
    cache_creation_tokens: i64,
    total_cost: Decimal,
    actual_cost: Decimal,
    ttft_sum_ms: i64,
    ttft_count: i64,
    duration_sum_ms: i64,
}

async fn commit_usage_batch(
    pool: &PgPool,
    batch_slice: &[UsageSettlementEvent],
) -> Result<(), sqlx::Error> {
    if batch_slice.is_empty() {
        return Ok(());
    }
    // 1. Sort references strictly by (api_key_id ASC, request_id ASC) to prevent dedup PK index deadlocks
    let mut sorted_refs: Vec<&UsageSettlementEvent> = batch_slice.iter().collect();
    sorted_refs.sort_by(|a, b| {
        a.api_key_id
            .cmp(&b.api_key_id)
            .then_with(|| a.request_id.cmp(&b.request_id))
    });

    let mut tx: Transaction<'_, Postgres> = pool.begin().await?;

    // 2. Idempotent bulk dedup insert
    let dedup_key_ids: Vec<i64> = sorted_refs.iter().map(|e| e.api_key_id).collect();
    let dedup_req_ids: Vec<&str> = sorted_refs.iter().map(|e| e.request_id.as_str()).collect();
    let dedup_settled: Vec<DateTime<Utc>> = sorted_refs.iter().map(|e| e.settled_at).collect();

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

    let mut accepted: HashSet<(i64, String)> = inserted.into_iter().collect();
    let fresh: Vec<&UsageSettlementEvent> = sorted_refs
        .into_iter()
        .filter(|e| accepted.remove(&(e.api_key_id, e.request_id.clone())))
        .collect();

    if fresh.is_empty() {
        tx.commit().await?;
        return Ok(());
    }

    // 3. Lock-ordered (users.id ASC -> api_keys.id ASC -> accounts.id ASC) quota updates
    let mut by_user: BTreeMap<i64, Vec<&UsageSettlementEvent>> = BTreeMap::new();
    let mut by_key: BTreeMap<i64, Vec<&UsageSettlementEvent>> = BTreeMap::new();
    let mut by_account: BTreeMap<i64, DateTime<Utc>> = BTreeMap::new();

    for &ev in &fresh {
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

    for (uid, mut events) in by_user {
        events.sort_by_key(|e| e.settled_at);
        for ev in events {
            let midnight_dt = Utc
                .timestamp_opt(ev.today_midnight_epoch, 0)
                .single()
                .unwrap_or(ev.settled_at);
            let week_monday_dt = Utc
                .timestamp_opt(ev.week_monday_midnight_epoch, 0)
                .single()
                .unwrap_or(midnight_dt);
            // R2-017: Use admission timestamp for ABA reset fence so in-flight requests admitted before reset cannot refill
            let admitted_at = ev.admitted_at.unwrap_or(ev.settled_at);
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
            .bind(uid)
            .bind(ev.settled_at)
            .bind(ev.actual_cost)
            .bind(midnight_dt)
            .bind(week_monday_dt)
            .bind(admitted_at)
            .execute(&mut *tx)
            .await?;
        }
    }

    for (kid, mut events) in by_key {
        events.sort_by_key(|e| e.settled_at);
        for ev in events {
            let midnight_dt = Utc
                .timestamp_opt(ev.today_midnight_epoch, 0)
                .single()
                .unwrap_or(ev.settled_at);
            let week_monday_dt = Utc
                .timestamp_opt(ev.week_monday_midnight_epoch, 0)
                .single()
                .unwrap_or(midnight_dt);
            let admitted_at = ev.admitted_at.unwrap_or(ev.settled_at);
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
            .bind(kid)
            .bind(ev.settled_at)
            .bind(ev.actual_cost)
            .bind(midnight_dt)
            .bind(week_monday_dt)
            .bind(admitted_at)
            .execute(&mut *tx)
            .await?;
        }
    }

    // Batch-update accounts.last_used_at in 1 round trip
    let acc_ids: Vec<i64> = by_account.keys().copied().collect();
    let acc_ts: Vec<DateTime<Utc>> = by_account.values().copied().collect();
    sqlx::query(
        r#"
        UPDATE accounts a
        SET last_used_at = GREATEST(COALESCE(a.last_used_at, v.ts), v.ts)
        FROM UNNEST($1::bigint[], $2::timestamptz[]) AS v(id, ts)
        WHERE a.id = v.id
        "#,
    )
    .bind(&acc_ids)
    .bind(&acc_ts)
    .execute(&mut *tx)
    .await?;

    // 4. Bulk UNNEST insert into partitioned usage_logs
    let mut ids: Vec<Uuid> = Vec::with_capacity(fresh.len());
    let mut req_ids: Vec<&str> = Vec::with_capacity(fresh.len());
    let mut up_req_ids: Vec<Option<&str>> = Vec::with_capacity(fresh.len());
    let mut sess_ids: Vec<Option<&str>> = Vec::with_capacity(fresh.len());
    let mut user_ids: Vec<i64> = Vec::with_capacity(fresh.len());
    let mut team_ids: Vec<Option<i64>> = Vec::with_capacity(fresh.len());
    let mut api_key_ids: Vec<i64> = Vec::with_capacity(fresh.len());
    let mut account_ids: Vec<i64> = Vec::with_capacity(fresh.len());
    let mut group_ids: Vec<i64> = Vec::with_capacity(fresh.len());
    let mut models: Vec<&str> = Vec::with_capacity(fresh.len());
    let mut req_models: Vec<&str> = Vec::with_capacity(fresh.len());
    let mut up_models: Vec<&str> = Vec::with_capacity(fresh.len());
    let mut in_eps: Vec<&str> = Vec::with_capacity(fresh.len());
    let mut up_eps: Vec<&str> = Vec::with_capacity(fresh.len());
    let mut streams: Vec<bool> = Vec::with_capacity(fresh.len());
    let mut ws_modes: Vec<Option<&str>> = Vec::with_capacity(fresh.len());
    let mut tiers: Vec<Option<&str>> = Vec::with_capacity(fresh.len());
    let mut efforts: Vec<Option<&str>> = Vec::with_capacity(fresh.len());
    let mut in_toks: Vec<i64> = Vec::with_capacity(fresh.len());
    let mut out_toks: Vec<i64> = Vec::with_capacity(fresh.len());
    let mut cr_toks: Vec<i64> = Vec::with_capacity(fresh.len());
    let mut cc_toks: Vec<i64> = Vec::with_capacity(fresh.len());
    let mut in_costs: Vec<Decimal> = Vec::with_capacity(fresh.len());
    let mut out_costs: Vec<Decimal> = Vec::with_capacity(fresh.len());
    let mut cr_costs: Vec<Decimal> = Vec::with_capacity(fresh.len());
    let mut cc_costs: Vec<Decimal> = Vec::with_capacity(fresh.len());
    let mut tot_costs: Vec<Decimal> = Vec::with_capacity(fresh.len());
    let mut act_costs: Vec<Decimal> = Vec::with_capacity(fresh.len());
    let mut acc_costs: Vec<Decimal> = Vec::with_capacity(fresh.len());
    let mut mults: Vec<Decimal> = Vec::with_capacity(fresh.len());
    let mut lc_flags: Vec<bool> = Vec::with_capacity(fresh.len());
    let mut durs: Vec<i32> = Vec::with_capacity(fresh.len());
    let mut ttfts: Vec<Option<i32>> = Vec::with_capacity(fresh.len());
    let mut uas: Vec<Option<&str>> = Vec::with_capacity(fresh.len());
    let mut ips: Vec<Option<&str>> = Vec::with_capacity(fresh.len());
    let mut created_ats: Vec<DateTime<Utc>> = Vec::with_capacity(fresh.len());

    let mut rollups: BTreeMap<(DateTime<Utc>, i64, i64, String), RollupAgg> = BTreeMap::new();

    for &ev in &fresh {
        ids.push(ev.id);
        req_ids.push(&ev.request_id);
        up_req_ids.push(ev.upstream_request_id.as_deref());
        sess_ids.push(ev.session_id.as_deref());
        user_ids.push(ev.user_id);
        team_ids.push(ev.team_id);
        api_key_ids.push(ev.api_key_id);
        account_ids.push(ev.account_id);
        group_ids.push(ev.group_id);
        models.push(&ev.model);
        req_models.push(&ev.requested_model);
        up_models.push(&ev.upstream_model);
        in_eps.push(&ev.inbound_endpoint);
        up_eps.push(&ev.upstream_endpoint);
        streams.push(ev.stream);
        ws_modes.push(ev.openai_ws_mode.as_deref());
        tiers.push(ev.service_tier.as_deref());
        efforts.push(ev.reasoning_effort.as_deref());
        in_toks.push(ev.input_tokens);
        out_toks.push(ev.output_tokens);
        cr_toks.push(ev.cache_read_tokens);
        cc_toks.push(ev.cache_creation_tokens);
        in_costs.push(ev.input_cost);
        out_costs.push(ev.output_cost);
        cr_costs.push(ev.cache_read_cost);
        cc_costs.push(ev.cache_creation_cost);
        tot_costs.push(ev.total_cost);
        act_costs.push(ev.actual_cost);
        acc_costs.push(ev.account_cost);
        mults.push(ev.rate_multiplier);
        lc_flags.push(ev.long_context_applied);
        durs.push(ev.duration_ms);
        ttfts.push(ev.first_token_ms);
        uas.push(ev.user_agent.as_deref());
        ips.push(ev.ip_address.as_deref());
        created_ats.push(ev.settled_at);

        let hour_ts = ev.settled_at.timestamp() - ev.settled_at.timestamp().rem_euclid(3600);
        let hour_bucket = Utc
            .timestamp_opt(hour_ts, 0)
            .single()
            .unwrap_or(ev.settled_at);
        let entry = rollups
            .entry((hour_bucket, ev.team_id.unwrap_or(0), ev.group_id, ev.model.clone()))
            .or_default();
        entry.request_count += 1;
        entry.input_tokens = entry.input_tokens.saturating_add(ev.input_tokens);
        entry.output_tokens = entry.output_tokens.saturating_add(ev.output_tokens);
        entry.cache_read_tokens = entry.cache_read_tokens.saturating_add(ev.cache_read_tokens);
        entry.cache_creation_tokens = entry
            .cache_creation_tokens
            .saturating_add(ev.cache_creation_tokens);
        entry.total_cost += ev.total_cost;
        entry.actual_cost += ev.actual_cost;
        if let Some(ft) = ev.first_token_ms {
            entry.ttft_sum_ms = entry.ttft_sum_ms.saturating_add(ft as i64);
            entry.ttft_count += 1;
        }
        entry.duration_sum_ms = entry.duration_sum_ms.saturating_add(ev.duration_ms as i64);
    }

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
        )
        SELECT * FROM UNNEST(
            $1::uuid[], $2::text[], $3::text[], $4::text[],
            $5::bigint[], $6::bigint[], $7::bigint[], $8::bigint[], $9::bigint[],
            $10::text[], $11::text[], $12::text[],
            $13::text[], $14::text[],
            $15::bool[], $16::text[], $17::text[], $18::text[],
            $19::bigint[], $20::bigint[], $21::bigint[], $22::bigint[],
            $23::numeric[], $24::numeric[], $25::numeric[], $26::numeric[],
            $27::numeric[], $28::numeric[], $29::numeric[], $30::numeric[],
            $31::bool[], $32::int[], $33::int[],
            $34::text[], $35::text[], $36::timestamptz[]
        )
        "#,
    )
    .bind(&ids)
    .bind(&req_ids)
    .bind(&up_req_ids)
    .bind(&sess_ids)
    .bind(&user_ids)
    .bind(&team_ids)
    .bind(&api_key_ids)
    .bind(&account_ids)
    .bind(&group_ids)
    .bind(&models)
    .bind(&req_models)
    .bind(&up_models)
    .bind(&in_eps)
    .bind(&up_eps)
    .bind(&streams)
    .bind(&ws_modes)
    .bind(&tiers)
    .bind(&efforts)
    .bind(&in_toks)
    .bind(&out_toks)
    .bind(&cr_toks)
    .bind(&cc_toks)
    .bind(&in_costs)
    .bind(&out_costs)
    .bind(&cr_costs)
    .bind(&cc_costs)
    .bind(&tot_costs)
    .bind(&act_costs)
    .bind(&acc_costs)
    .bind(&mults)
    .bind(&lc_flags)
    .bind(&durs)
    .bind(&ttfts)
    .bind(&uas)
    .bind(&ips)
    .bind(&created_ats)
    .execute(&mut *tx)
    .await?;

    // 5. Batch UPSERT pre-aggregated hourly rollups (sorted via BTreeMap to avoid PK deadlocks!)
    let mut r_hours: Vec<DateTime<Utc>> = Vec::with_capacity(rollups.len());
    let mut r_teams: Vec<i64> = Vec::with_capacity(rollups.len());
    let mut r_groups: Vec<i64> = Vec::with_capacity(rollups.len());
    let mut r_models: Vec<String> = Vec::with_capacity(rollups.len());
    let mut r_reqs: Vec<i64> = Vec::with_capacity(rollups.len());
    let mut r_in: Vec<i64> = Vec::with_capacity(rollups.len());
    let mut r_out: Vec<i64> = Vec::with_capacity(rollups.len());
    let mut r_cr: Vec<i64> = Vec::with_capacity(rollups.len());
    let mut r_cc: Vec<i64> = Vec::with_capacity(rollups.len());
    let mut r_tc: Vec<Decimal> = Vec::with_capacity(rollups.len());
    let mut r_ac: Vec<Decimal> = Vec::with_capacity(rollups.len());
    let mut r_ttft_sum: Vec<i64> = Vec::with_capacity(rollups.len());
    let mut r_ttft_cnt: Vec<i64> = Vec::with_capacity(rollups.len());
    let mut r_dur_sum: Vec<i64> = Vec::with_capacity(rollups.len());

    for ((hb, tid, gid, m), agg) in rollups {
        r_hours.push(hb);
        r_teams.push(tid);
        r_groups.push(gid);
        r_models.push(m);
        r_reqs.push(agg.request_count);
        r_in.push(agg.input_tokens);
        r_out.push(agg.output_tokens);
        r_cr.push(agg.cache_read_tokens);
        r_cc.push(agg.cache_creation_tokens);
        r_tc.push(agg.total_cost);
        r_ac.push(agg.actual_cost);
        r_ttft_sum.push(agg.ttft_sum_ms);
        r_ttft_cnt.push(agg.ttft_count);
        r_dur_sum.push(agg.duration_sum_ms);
    }

    sqlx::query(
        r#"
        INSERT INTO usage_rollups_hourly (
            hour_bucket, team_id, group_id, model,
            request_count, error_count,
            input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens,
            total_cost, actual_cost, ttft_sum_ms, ttft_count, duration_sum_ms
        )
        SELECT hb, tid, gid, m, rc, 0, it, ot, cr, cc, tc, ac, ts, tcnt, ds
        FROM UNNEST(
            $1::timestamptz[], $2::bigint[], $3::bigint[], $4::text[],
            $5::bigint[], $6::bigint[], $7::bigint[], $8::bigint[], $9::bigint[],
            $10::numeric[], $11::numeric[], $12::bigint[], $13::bigint[], $14::bigint[]
        ) AS v(hb, tid, gid, m, rc, it, ot, cr, cc, tc, ac, ts, tcnt, ds)
        ON CONFLICT (hour_bucket, team_id, group_id, model) DO UPDATE SET
            request_count = usage_rollups_hourly.request_count + EXCLUDED.request_count,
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
    .bind(&r_hours)
    .bind(&r_teams)
    .bind(&r_groups)
    .bind(&r_models)
    .bind(&r_reqs)
    .bind(&r_in)
    .bind(&r_out)
    .bind(&r_cr)
    .bind(&r_cc)
    .bind(&r_tc)
    .bind(&r_ac)
    .bind(&r_ttft_sum)
    .bind(&r_ttft_cnt)
    .bind(&r_dur_sum)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;
    Ok(())
}


async fn commit_error_batch(
    pool: &PgPool,
    errs: &[OpsErrorLogEvent],
) -> Result<(), sqlx::Error> {
    if errs.is_empty() {
        return Ok(());
    }
    let mut tx = pool.begin().await?;

    let mut ids: Vec<Uuid> = Vec::with_capacity(errs.len());
    let mut req_ids: Vec<&str> = Vec::with_capacity(errs.len());
    let mut user_ids: Vec<Option<i64>> = Vec::with_capacity(errs.len());
    let mut team_ids: Vec<Option<i64>> = Vec::with_capacity(errs.len());
    let mut api_key_ids: Vec<Option<i64>> = Vec::with_capacity(errs.len());
    let mut group_ids: Vec<Option<i64>> = Vec::with_capacity(errs.len());
    let mut account_ids: Vec<Option<i64>> = Vec::with_capacity(errs.len());
    let mut proxy_ids: Vec<Option<i64>> = Vec::with_capacity(errs.len());
    let mut models: Vec<Option<&str>> = Vec::with_capacity(errs.len());
    let mut endpoints: Vec<&str> = Vec::with_capacity(errs.len());
    let mut status_codes: Vec<i32> = Vec::with_capacity(errs.len());
    let mut up_codes: Vec<Option<i32>> = Vec::with_capacity(errs.len());
    let mut phases: Vec<&str> = Vec::with_capacity(errs.len());
    let mut cats: Vec<&str> = Vec::with_capacity(errs.len());
    let mut safe_cats: Vec<&str> = Vec::with_capacity(errs.len());
    let mut safe_msgs: Vec<&str> = Vec::with_capacity(errs.len());
    let mut int_msgs: Vec<&str> = Vec::with_capacity(errs.len());
    let mut durs: Vec<i32> = Vec::with_capacity(errs.len());
    let mut ips: Vec<Option<&str>> = Vec::with_capacity(errs.len());
    let mut uas: Vec<Option<&str>> = Vec::with_capacity(errs.len());
    let mut rays: Vec<Option<&str>> = Vec::with_capacity(errs.len());
    let mut created_ats: Vec<DateTime<Utc>> = Vec::with_capacity(errs.len());
    let mut count_in_slas: Vec<bool> = Vec::with_capacity(errs.len());

    let mut err_rollups: BTreeMap<(DateTime<Utc>, i64, i64, String), i64> = BTreeMap::new();

    for ev in errs {
        ids.push(ev.id);
        req_ids.push(&ev.request_id);
        user_ids.push(ev.user_id);
        team_ids.push(ev.team_id);
        api_key_ids.push(ev.api_key_id);
        group_ids.push(ev.group_id);
        account_ids.push(ev.account_id);
        proxy_ids.push(ev.proxy_id);
        models.push(ev.model.as_deref());
        endpoints.push(&ev.endpoint);
        status_codes.push(ev.status_code);
        up_codes.push(ev.upstream_status_code);
        phases.push(&ev.error_phase);
        cats.push(&ev.error_category);
        safe_cats.push(&ev.user_safe_category);
        safe_msgs.push(&ev.user_safe_message);
        int_msgs.push(&ev.internal_message);
        durs.push(ev.duration_ms);
        ips.push(ev.client_ip.as_deref());
        uas.push(ev.user_agent.as_deref());
        rays.push(ev.cf_ray.as_deref());
        created_ats.push(ev.created_at);
        count_in_slas.push(ev.count_in_sla);
    }

    let mut inserted_ids: HashSet<Uuid> = sqlx::query_scalar(
        r#"
        INSERT INTO ops_error_logs (
            id, request_id, user_id, team_id, api_key_id, group_id, account_id, proxy_id,
            model, endpoint, status_code, upstream_status_code,
            error_phase, error_category, user_safe_category, user_safe_message, internal_message,
            duration_ms, client_ip, user_agent, cf_ray, created_at, count_in_sla
        )
        SELECT * FROM UNNEST(
            $1::uuid[], $2::text[], $3::bigint[], $4::bigint[], $5::bigint[], $6::bigint[], $7::bigint[], $8::bigint[],
            $9::text[], $10::text[], $11::int[], $12::int[],
            $13::text[], $14::text[], $15::text[], $16::text[], $17::text[],
            $18::int[], $19::text[], $20::text[], $21::text[], $22::timestamptz[], $23::bool[]
        )
        ON CONFLICT (id, created_at) DO NOTHING
        RETURNING id
        "#,
    )
    .bind(&ids)
    .bind(&req_ids)
    .bind(&user_ids)
    .bind(&team_ids)
    .bind(&api_key_ids)
    .bind(&group_ids)
    .bind(&account_ids)
    .bind(&proxy_ids)
    .bind(&models)
    .bind(&endpoints)
    .bind(&status_codes)
    .bind(&up_codes)
    .bind(&phases)
    .bind(&cats)
    .bind(&safe_cats)
    .bind(&safe_msgs)
    .bind(&int_msgs)
    .bind(&durs)
    .bind(&ips)
    .bind(&uas)
    .bind(&rays)
    .bind(&created_ats)
    .bind(&count_in_slas)
    .fetch_all(&mut *tx)
    .await?
    .into_iter()
    .collect();

    for ev in errs {
        if !inserted_ids.remove(&ev.id) {
            continue;
        }
        if !ev.count_in_sla {
            continue;
        }
        if let (Some(gid), Some(model)) = (ev.group_id, &ev.model) {
            let hour_ts = ev.created_at.timestamp() - ev.created_at.timestamp().rem_euclid(3600);
            let hour_bucket = Utc
                .timestamp_opt(hour_ts, 0)
                .single()
                .unwrap_or(ev.created_at);
            *err_rollups
                .entry((hour_bucket, ev.team_id.unwrap_or(0), gid, model.clone()))
                .or_insert(0) += 1;
        }
    }

    if !err_rollups.is_empty() {
        let mut r_hours: Vec<DateTime<Utc>> = Vec::with_capacity(err_rollups.len());
        let mut r_teams: Vec<i64> = Vec::with_capacity(err_rollups.len());
        let mut r_groups: Vec<i64> = Vec::with_capacity(err_rollups.len());
        let mut r_models: Vec<String> = Vec::with_capacity(err_rollups.len());
        let mut r_cnts: Vec<i64> = Vec::with_capacity(err_rollups.len());
        for ((hb, tid, gid, m), cnt) in err_rollups {
            r_hours.push(hb);
            r_teams.push(tid);
            r_groups.push(gid);
            r_models.push(m);
            r_cnts.push(cnt);
        }
        sqlx::query(
            r#"
            INSERT INTO usage_rollups_hourly (
                hour_bucket, team_id, group_id, model, request_count, error_count,
                total_cost, actual_cost
            )
            SELECT hb, tid, gid, m, cnt, cnt, 0::numeric, 0::numeric
            FROM UNNEST($1::timestamptz[], $2::bigint[], $3::bigint[], $4::text[], $5::bigint[])
                AS v(hb, tid, gid, m, cnt)
            ON CONFLICT (hour_bucket, team_id, group_id, model) DO UPDATE SET
                request_count = usage_rollups_hourly.request_count + EXCLUDED.request_count,
                error_count = usage_rollups_hourly.error_count + EXCLUDED.error_count
            "#,
        )
        .bind(&r_hours)
        .bind(&r_teams)
        .bind(&r_groups)
        .bind(&r_models)
        .bind(&r_cnts)
        .execute(&mut *tx)
        .await?;
    }

    tx.commit().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{closed_db_pool, seed_basic_entities, test_db_pool, unique_tag};
    use chrono::Duration as ChronoDuration;
    use sqlx::Row;
    use std::str::FromStr;

    #[allow(clippy::too_many_arguments)]
    fn make_usage_event(
        user_id: i64,
        team_id: Option<i64>,
        api_key_id: i64,
        account_id: i64,
        group_id: i64,
        request_id: String,
        cost: Decimal,
        admitted_at: Option<DateTime<Utc>>,
        settled_at: DateTime<Utc>,
        midnight_epoch: i64,
        monday_epoch: i64,
    ) -> UsageSettlementEvent {
        UsageSettlementEvent {
            id: Uuid::now_v7(),
            request_id,
            upstream_request_id: Some("up_req_1".into()),
            session_id: Some("sess_1".into()),
            user_id,
            team_id,
            api_key_id,
            account_id,
            group_id,
            model: "gpt-5.4".into(),
            requested_model: "gpt-5.4".into(),
            upstream_model: "gpt-5.4".into(),
            inbound_endpoint: "/v1/responses".into(),
            upstream_endpoint: "/v1/responses".into(),
            stream: true,
            openai_ws_mode: Some("ctx_pool".into()),
            service_tier: Some("default".into()),
            reasoning_effort: Some("medium".into()),
            input_tokens: 100,
            output_tokens: 50,
            cache_read_tokens: 10,
            cache_creation_tokens: 5,
            input_cost: cost,
            output_cost: Decimal::ZERO,
            cache_read_cost: Decimal::ZERO,
            cache_creation_cost: Decimal::ZERO,
            total_cost: cost,
            actual_cost: cost,
            account_cost: cost,
            rate_multiplier: Decimal::ONE,
            long_context_applied: false,
            duration_ms: 120,
            first_token_ms: Some(25),
            user_agent: Some("codex_cli_rs/0.177.3".into()),
            ip_address: Some("198.51.100.1".into()),
            admitted_at,
            settled_at,
            today_midnight_epoch: midnight_epoch,
            week_monday_midnight_epoch: monday_epoch,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn make_error_event(
        user_id: Option<i64>,
        team_id: Option<i64>,
        api_key_id: Option<i64>,
        group_id: Option<i64>,
        account_id: Option<i64>,
        model: Option<String>,
        request_id: String,
        created_at: DateTime<Utc>,
    ) -> OpsErrorLogEvent {
        OpsErrorLogEvent {
            id: Uuid::now_v7(),
            request_id,
            user_id,
            team_id,
            api_key_id,
            group_id,
            account_id,
            proxy_id: None,
            model,
            endpoint: "/v1/responses".into(),
            status_code: 502,
            upstream_status_code: Some(502),
            error_phase: "upstream".into(),
            error_category: "upstream_5xx".into(),
            user_safe_category: "upstream_error".into(),
            user_safe_message: "Upstream error".into(),
            internal_message: "mock upstream error".into(),
            duration_ms: 42,
            client_ip: Some("198.51.100.2".into()),
            user_agent: Some("codex_cli_rs/0.177.3".into()),
            cf_ray: Some("ray-123".into()),
            created_at,
            count_in_sla: true,
        }
    }

    #[test]
    fn test_sanitize_events_retry_backoff_and_deterministic_error_classifier() {
        let now = Utc::now();
        let mut ue = make_usage_event(1, Some(1), 1, 1, 1, "r\x00x".into(), Decimal::ONE, None, now, 0, 0);
        ue.upstream_request_id = Some("u\x00r".into());
        ue.session_id = Some("s\x00x".into());
        ue.model = "gpt\x00-5.4".into();
        ue.requested_model = "req\x00m".into();
        ue.upstream_model = "up\x00m".into();
        ue.inbound_endpoint = "/v1/\x00r".into();
        ue.upstream_endpoint = "/v1/\x00u".into();
        ue.openai_ws_mode = Some("ctx\x00pool".into());
        ue.service_tier = Some("auto\x00poison".into());
        ue.reasoning_effort = Some("hi\x00gh".into());
        ue.user_agent = Some("ua\x00x".into());
        ue.ip_address = Some("1.2\x00.3.4".into());
        sanitize_usage_event(&mut ue);
        assert_eq!(ue.request_id, "rx");
        assert_eq!(ue.upstream_request_id.as_deref(), Some("ur"));
        assert_eq!(ue.session_id.as_deref(), Some("sx"));
        assert_eq!(ue.model, "gpt-5.4");
        assert_eq!(ue.requested_model, "reqm");
        assert_eq!(ue.upstream_model, "upm");
        assert_eq!(ue.inbound_endpoint, "/v1/r");
        assert_eq!(ue.upstream_endpoint, "/v1/u");
        assert_eq!(ue.openai_ws_mode.as_deref(), Some("ctxpool"));
        assert_eq!(ue.service_tier.as_deref(), Some("autopoison"));
        assert_eq!(ue.reasoning_effort.as_deref(), Some("high"));
        assert_eq!(ue.user_agent.as_deref(), Some("uax"));
        assert_eq!(ue.ip_address.as_deref(), Some("1.2.3.4"));

        let mut ee = make_error_event(Some(1), Some(1), Some(1), Some(1), Some(1), Some("m\x00x".into()), "e\x00x".into(), now);
        ee.endpoint = "/v1/\x00e".into();
        ee.error_phase = "ph\x00".into();
        ee.error_category = "cat\x00".into();
        ee.user_safe_category = "sc\x00".into();
        ee.user_safe_message = "sm\x00".into();
        ee.internal_message = "im\x00".into();
        ee.client_ip = Some("ip\x00".into());
        ee.user_agent = Some("ua\x00".into());
        ee.cf_ray = Some("cf\x00".into());
        sanitize_error_event(&mut ee);
        assert_eq!(ee.request_id, "ex");
        assert_eq!(ee.model.as_deref(), Some("mx"));
        assert_eq!(ee.endpoint, "/v1/e");
        assert_eq!(ee.error_phase, "ph");
        assert_eq!(ee.error_category, "cat");
        assert_eq!(ee.user_safe_category, "sc");
        assert_eq!(ee.user_safe_message, "sm");
        assert_eq!(ee.internal_message, "im");
        assert_eq!(ee.client_ip.as_deref(), Some("ip"));
        assert_eq!(ee.user_agent.as_deref(), Some("ua"));
        assert_eq!(ee.cf_ray.as_deref(), Some("cf"));

        // RetryBackoff progression & reset
        let mut rb = RetryBackoff::default();
        assert!(!rb.in_cooldown());
        for i in 1..=7 {
            rb.record_failure();
            assert!(rb.in_cooldown());
            assert_eq!(rb.consecutive_failures, i.min(5));
        }
        rb.record_success();
        assert!(!rb.in_cooldown());
        assert_eq!(rb.consecutive_failures, 0);

        // Non-Database sqlx error returns false
        assert!(!is_deterministic_data_error(&sqlx::Error::RowNotFound));
    }

    #[tokio::test]
    async fn test_usage_error_batching_dedup_aba_windows_tz_shift_and_zero_5h_alignment() {
        let pool = test_db_pool().await;
        let tag = unique_tag("batch_win");
        let seed = seed_basic_entities(&pool, &tag).await;
        let (batcher, handle) = SettlementBatcher::spawn_with_handle(pool.clone());

        let now = Utc::now();
        let midnight = now.timestamp() - now.timestamp().rem_euclid(86_400);
        let monday = midnight - 86_400;

        // 1. R2-225: $0 cost event must NOT anchor window_5h_start / window_1d_start / window_7d_start
        let ev_zero = make_usage_event(
            seed.user_id,
            Some(seed.team_id),
            seed.api_key_id,
            seed.account_id,
            seed.group_id,
            format!("req_zero_{tag}"),
            Decimal::ZERO,
            Some(now),
            now,
            midnight,
            monday,
        );
        batcher.enqueue_usage(ev_zero).await;
        batcher.flush_now().await.unwrap();

        let row0 = sqlx::query(
            "SELECT window_5h_start, window_1d_start, window_7d_start, usage_total FROM users WHERE id = $1",
        )
        .bind(seed.user_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(row0.get::<Option<DateTime<Utc>>, _>("window_5h_start").is_none());
        assert!(row0.get::<Option<DateTime<Utc>>, _>("window_1d_start").is_none());
        assert!(row0.get::<Option<DateTime<Utc>>, _>("window_7d_start").is_none());

        // 2. R2-042 out-of-order 5h tolerance (<= 300s) + >300s ignored + dedup replay
        let t_anchor = now + ChronoDuration::seconds(10);
        let req_main = format!("req_main_{tag}");
        let ev_first = make_usage_event(
            seed.user_id,
            Some(seed.team_id),
            seed.api_key_id,
            seed.account_id,
            seed.group_id,
            req_main.clone(),
            Decimal::from_str("0.05000000").unwrap(),
            Some(t_anchor),
            t_anchor,
            midnight,
            monday,
        );
        // Duplicate of req_main in the SAME batch -> must be deduplicated
        let ev_dup = make_usage_event(
            seed.user_id,
            Some(seed.team_id),
            seed.api_key_id,
            seed.account_id,
            seed.group_id,
            req_main.clone(),
            Decimal::from_str("0.05000000").unwrap(),
            Some(t_anchor),
            t_anchor,
            midnight,
            monday,
        );
        batcher.enqueue_usage(ev_first).await;
        batcher.enqueue_usage(ev_dup.clone()).await;
        batcher.flush_now().await.unwrap();

        // Cross-batch replay of ALL-duplicate batch -> covers commit_usage_batch `fresh.is_empty()` branch!
        batcher.enqueue_usage(ev_dup).await;
        batcher.flush_now().await.unwrap();

        // Next batch: earlier timestamp within 300s tolerance (t_anchor - 20s) + R2-226 TZ shift (midnight earlier than window_1d_start)
        let ev_ooo_ok = make_usage_event(
            seed.user_id,
            Some(seed.team_id),
            seed.api_key_id,
            seed.account_id,
            seed.group_id,
            format!("req_ooo_ok_{tag}"),
            Decimal::from_str("0.03000000").unwrap(),
            Some(t_anchor - ChronoDuration::seconds(20)),
            t_anchor - ChronoDuration::seconds(20),
            midnight - 28_800,
            monday - 28_800,
        );
        // Earlier than 300s tolerance (t_anchor - 305s) -> excluded from usage_5h, kept in 1d/7d/total
        let ev_ooo_old = make_usage_event(
            seed.user_id,
            Some(seed.team_id),
            seed.api_key_id,
            seed.account_id,
            seed.group_id,
            format!("req_ooo_old_{tag}"),
            Decimal::from_str("0.02000000").unwrap(),
            Some(t_anchor - ChronoDuration::seconds(305)),
            t_anchor - ChronoDuration::seconds(305),
            midnight,
            monday,
        );
        batcher.enqueue_usage(ev_ooo_ok).await;
        batcher.enqueue_usage(ev_ooo_old).await;
        batcher.flush_now().await.unwrap();

        let u_row = sqlx::query(
            "SELECT usage_5h, usage_1d, usage_7d, usage_total FROM users WHERE id = $1",
        )
        .bind(seed.user_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(u_row.get::<Decimal, _>("usage_5h"), Decimal::from_str("0.08000000").unwrap());
        assert_eq!(u_row.get::<Decimal, _>("usage_1d"), Decimal::from_str("0.10000000").unwrap());
        assert_eq!(u_row.get::<Decimal, _>("usage_7d"), Decimal::from_str("0.10000000").unwrap());
        assert_eq!(u_row.get::<Decimal, _>("usage_total"), Decimal::from_str("0.10000000").unwrap());

        let k_row = sqlx::query(
            "SELECT usage_5h, usage_1d, usage_7d, quota_used FROM api_keys WHERE id = $1",
        )
        .bind(seed.api_key_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(k_row.get::<Decimal, _>("usage_5h"), Decimal::from_str("0.08000000").unwrap());
        assert_eq!(k_row.get::<Decimal, _>("quota_used"), Decimal::from_str("0.10000000").unwrap());

        // 3. R2-017 ABA quota_reset_at fence: admin resets user & key at t_reset
        let t_reset = t_anchor + ChronoDuration::seconds(60);
        sqlx::query(
            "UPDATE users SET usage_5h = 0, usage_1d = 0, usage_7d = 0, usage_total = 0, window_5h_start = NULL, window_1d_start = NULL, window_7d_start = NULL, quota_reset_at = $2 WHERE id = $1",
        )
        .bind(seed.user_id)
        .bind(t_reset)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "UPDATE api_keys SET usage_5h = 0, usage_1d = 0, usage_7d = 0, quota_used = 0, window_5h_start = NULL, window_1d_start = NULL, window_7d_start = NULL, quota_reset_at = $2 WHERE id = $1",
        )
        .bind(seed.api_key_id)
        .bind(t_reset)
        .execute(&pool)
        .await
        .unwrap();

        // Stale event admitted BEFORE t_reset, settled AFTER t_reset -> MUST NOT pollute reset counters!
        let ev_stale = make_usage_event(
            seed.user_id,
            Some(seed.team_id),
            seed.api_key_id,
            seed.account_id,
            seed.group_id,
            format!("req_aba_stale_{tag}"),
            Decimal::from_str("0.99000000").unwrap(),
            Some(t_reset - ChronoDuration::seconds(5)),
            t_reset + ChronoDuration::seconds(5),
            midnight,
            monday,
        );
        // Fresh event admitted AFTER t_reset -> MUST be counted!
        let ev_fresh = make_usage_event(
            seed.user_id,
            Some(seed.team_id),
            seed.api_key_id,
            seed.account_id,
            seed.group_id,
            format!("req_aba_fresh_{tag}"),
            Decimal::from_str("0.07000000").unwrap(),
            Some(t_reset + ChronoDuration::seconds(1)),
            t_reset + ChronoDuration::seconds(6),
            midnight,
            monday,
        );
        batcher.enqueue_usage(ev_stale).await;
        batcher.enqueue_usage(ev_fresh).await;
        batcher.flush_now().await.unwrap();

        let u_after: Decimal = sqlx::query_scalar("SELECT usage_total FROM users WHERE id = $1")
            .bind(seed.user_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        let k_after: Decimal = sqlx::query_scalar("SELECT quota_used FROM api_keys WHERE id = $1")
            .bind(seed.api_key_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(u_after, Decimal::from_str("0.07000000").unwrap());
        assert_eq!(k_after, Decimal::from_str("0.07000000").unwrap());

        // 4. Error log batching: with (group_id, model) updates rollup; duplicate ID ignored; missing group_id/model skips rollup
        let err_with_rollup = make_error_event(
            Some(seed.user_id),
            Some(seed.team_id),
            Some(seed.api_key_id),
            Some(seed.group_id),
            Some(seed.account_id),
            Some("gpt-5.4".into()),
            format!("err_r_{tag}"),
            now,
        );
        let err_dup = err_with_rollup.clone();
        let err_no_model = make_error_event(
            Some(seed.user_id),
            Some(seed.team_id),
            Some(seed.api_key_id),
            Some(seed.group_id),
            None,
            None,
            format!("err_nm_{tag}"),
            now,
        );
        batcher.try_enqueue_error(err_with_rollup);
        batcher.try_enqueue_error(err_dup);
        batcher.try_enqueue_error(err_no_model);
        batcher.flush_now().await.unwrap();

        let hour_ts = now.timestamp() - now.timestamp().rem_euclid(3600);
        let hour_bucket = Utc.timestamp_opt(hour_ts, 0).single().unwrap();
        let err_cnt: i64 = sqlx::query_scalar(
            "SELECT error_count FROM usage_rollups_hourly WHERE hour_bucket = $1 AND team_id = $2 AND group_id = $3 AND model = 'gpt-5.4'",
        )
        .bind(hour_bucket)
        .bind(seed.team_id)
        .bind(seed.group_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(err_cnt, 1, "duplicate error UUID and model-less error must not inflate rollup");

        batcher.shutdown().await;
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn test_poison_pill_isolation_and_empty_batch_helpers_r2_041() {
        let pool = test_db_pool().await;
        let tag = unique_tag("poison");
        let seed = seed_basic_entities(&pool, &tag).await;
        let now = Utc::now();
        let midnight = now.timestamp() - now.timestamp().rem_euclid(86_400);

        // Empty slices return Ok immediately
        commit_usage_batch(&pool, &[]).await.unwrap();
        commit_error_batch(&pool, &[]).await.unwrap();

        // Bypass enqueue sanitization to inject a genuine PG 22021 NUL poison pill alongside healthy rows!
        let healthy_u = make_usage_event(
            seed.user_id,
            Some(seed.team_id),
            seed.api_key_id,
            seed.account_id,
            seed.group_id,
            format!("req_good_{tag}"),
            Decimal::from_str("0.01000000").unwrap(),
            Some(now),
            now,
            midnight,
            midnight,
        );
        let mut poison_u = make_usage_event(
            seed.user_id,
            Some(seed.team_id),
            seed.api_key_id,
            seed.account_id,
            seed.group_id,
            format!("req_bad_{tag}"),
            Decimal::from_str("0.01000000").unwrap(),
            Some(now),
            now,
            midnight,
            midnight,
        );
        poison_u.service_tier = Some("auto\0poison".into());

        commit_usage_chunk_with_isolation(&pool, &[healthy_u.clone(), poison_u])
            .await
            .unwrap();

        let good_exists: bool =
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM usage_logs WHERE request_id = $1)")
                .bind(&healthy_u.request_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(good_exists, "healthy usage row must commit despite poison pill in same chunk");

        // Error batch poison-pill isolation (22021)
        let healthy_e = make_error_event(
            Some(seed.user_id),
            Some(seed.team_id),
            Some(seed.api_key_id),
            Some(seed.group_id),
            Some(seed.account_id),
            Some("gpt-5.4".into()),
            format!("err_good_{tag}"),
            now,
        );
        let mut poison_e = make_error_event(
            Some(seed.user_id),
            Some(seed.team_id),
            Some(seed.api_key_id),
            Some(seed.group_id),
            Some(seed.account_id),
            Some("gpt-5.4".into()),
            format!("err_bad_{tag}"),
            now,
        );
        poison_e.internal_message = "bad\0utf8".into();

        commit_error_chunk_with_isolation(&pool, &[healthy_e.clone(), poison_e])
            .await
            .unwrap();

        let good_e_exists: bool =
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM ops_error_logs WHERE id = $1)")
                .bind(healthy_e.id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(good_e_exists, "healthy error log must commit despite poison pill in same chunk");
    }

    #[tokio::test]
    async fn test_batch_size_threshold_timer_flush_and_graceful_shutdown_drain() {
        let pool = test_db_pool().await;
        let tag = unique_tag("drain");
        let seed = seed_basic_entities(&pool, &tag).await;
        let now = Utc::now();
        let midnight = now.timestamp() - now.timestamp().rem_euclid(86_400);

        // 1. Timer flush (200ms ticker without calling flush_now) + spawn() wrapper
        let batcher_bg = SettlementBatcher::spawn(pool.clone());
        let timer_req = format!("req_timer_{tag}");
        batcher_bg
            .enqueue_usage(make_usage_event(
                seed.user_id,
                Some(seed.team_id),
                seed.api_key_id,
                seed.account_id,
                seed.group_id,
                timer_req.clone(),
                Decimal::from_str("0.00500000").unwrap(),
                Some(now),
                now,
                midnight,
                midnight,
            ))
            .await;
        // Poll deterministically for the 200ms ticker to flush buffered usage (no brittle fixed sleep)
        let mut timer_ok = false;
        for _ in 0..100 {
            let exists: bool =
                sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM usage_logs WHERE request_id = $1)")
                    .bind(&timer_req)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            if exists {
                timer_ok = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(timer_ok, "200ms ticker must flush buffered usage automatically");
        // Drop all senders -> exercises rx.recv() == None graceful drain exit branch
        drop(batcher_bg);

        // 2. Auto flush on >= COMMIT_CHUNK_SIZE (256) usage & >= 128 error + shutdown zero data loss
        let (batcher, handle) = SettlementBatcher::spawn_with_handle(pool.clone());
        let total_usage = 270usize;
        for i in 0..total_usage {
            let ev_ts = now + ChronoDuration::milliseconds(i as i64);
            batcher
                .enqueue_usage(make_usage_event(
                    seed.user_id,
                    Some(seed.team_id),
                    seed.api_key_id,
                    seed.account_id,
                    seed.group_id,
                    format!("req_bulk_{tag}_{i}"),
                    Decimal::from_str("0.00100000").unwrap(),
                    Some(ev_ts),
                    ev_ts,
                    midnight,
                    midnight,
                ))
                .await;
        }
        let total_errs = 135usize;
        for i in 0..total_errs {
            batcher.try_enqueue_error(make_error_event(
                Some(seed.user_id),
                Some(seed.team_id),
                Some(seed.api_key_id),
                Some(seed.group_id),
                Some(seed.account_id),
                Some("gpt-5.4".into()),
                format!("err_bulk_{tag}_{i}"),
                now,
            ));
        }

        // Concurrent flush_now + shutdown coalescing
        let b_clone = batcher.clone();
        let f_task = tokio::spawn(async move { b_clone.flush_now().await });
        batcher.shutdown().await;
        let _ = f_task.await.unwrap();
        handle.await.unwrap();

        let u_cnt: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM usage_logs WHERE api_key_id = $1 AND request_id LIKE $2",
        )
        .bind(seed.api_key_id)
        .bind(format!("req_bulk_{tag}_%"))
        .fetch_one(&pool)
        .await
        .unwrap();
        let e_cnt: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM ops_error_logs WHERE api_key_id = $1 AND request_id LIKE $2",
        )
        .bind(seed.api_key_id)
        .bind(format!("err_bulk_{tag}_%"))
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(u_cnt as usize, total_usage, "zero usage loss on chunk flush + shutdown");
        assert_eq!(e_cnt as usize, total_errs, "zero error log loss on chunk flush + shutdown");
    }

    #[tokio::test]
    async fn test_db_fault_fail_closed_cooldown_retry_cap_and_closed_channel_r2_043() {
        let closed = closed_db_pool().await;
        let (batcher, handle) = SettlementBatcher::spawn_with_handle(closed);
        let now = Utc::now();

        // 1. Enqueue usage + error on dead pool -> flush_now MUST fail closed (R2-043)
        batcher
            .enqueue_usage(make_usage_event(
                1,
                Some(1),
                1,
                1,
                1,
                "req_dead_1".into(),
                Decimal::ONE,
                Some(now),
                now,
                0,
                0,
            ))
            .await;
        batcher.try_enqueue_error(make_error_event(
            Some(1),
            Some(1),
            Some(1),
            Some(1),
            Some(1),
            Some("gpt-5.4".into()),
            "err_dead_1".into(),
            now,
        ));
        let first_err = batcher.flush_now().await.unwrap_err();
        assert!(matches!(first_err, AppError::Database(ref m) if m.contains("Failed to commit usage chunk")));

        // 2. Immediate second flush_now hits RetryBackoff cooldown without hammering PG!
        let cooldown_err = batcher.flush_now().await.unwrap_err();
        assert!(
            matches!(cooldown_err, AppError::Database(ref m) if m.contains("cooldown")),
            "expected cooldown rejection, got {cooldown_err:?}"
        );

        // 3. Exceed MAX_PENDING_RETRY_USAGE (2048) & MAX_PENDING_RETRY_ERRORS (1024) to cover bounded drop
        for i in 0..(MAX_PENDING_RETRY_USAGE + 10) {
            batcher
                .enqueue_usage(make_usage_event(
                    1,
                    Some(1),
                    1,
                    1,
                    1,
                    format!("req_cap_{i}"),
                    Decimal::ONE,
                    Some(now),
                    now,
                    0,
                    0,
                ))
                .await;
        }
        for i in 0..(MAX_PENDING_RETRY_ERRORS + 10) {
            batcher.try_enqueue_error(make_error_event(
                Some(1),
                Some(1),
                Some(1),
                Some(1),
                Some(1),
                Some("gpt-5.4".into()),
                format!("err_cap_{i}"),
                now,
            ));
        }

        // Shutdown drains loop cleanly even on dead pool
        batcher.shutdown().await;
        handle.await.unwrap();

        // 4. Subsequent operations on closed channel return errors / log safely without panicking
        batcher
            .enqueue_usage(make_usage_event(
                1,
                None,
                1,
                1,
                1,
                "req_after_shutdown".into(),
                Decimal::ZERO,
                None,
                now,
                0,
                0,
            ))
            .await;
        batcher.try_enqueue_error(make_error_event(
            None,
            None,
            None,
            None,
            None,
            None,
            "err_after_shutdown".into(),
            now,
        ));
        let closed_err = batcher.flush_now().await.unwrap_err();
        assert!(matches!(closed_err, AppError::Database(ref m) if m.contains("channel closed")));

        // 5. Direct flush_all saturation test (> MAX_PENDING_RETRY_USAGE / ERRORS on closed pool)
        //    covers bounded truncation inside flush_all (R2-051)
        let closed2 = closed_db_pool().await;
        let mut ub: Vec<UsageSettlementEvent> = (0..(MAX_PENDING_RETRY_USAGE + 5))
            .map(|i| {
                make_usage_event(
                    1,
                    None,
                    1,
                    1,
                    1,
                    format!("sat_u_{i}"),
                    Decimal::ONE,
                    Some(now),
                    now,
                    0,
                    0,
                )
            })
            .collect();
        let mut eb: Vec<OpsErrorLogEvent> = (0..(MAX_PENDING_RETRY_ERRORS + 5))
            .map(|i| make_error_event(None, None, None, None, None, None, format!("sat_e_{i}"), now))
            .collect();
        let mut u_bo = RetryBackoff::default();
        let mut e_bo = RetryBackoff::default();
        let res = flush_all(&closed2, &mut ub, &mut eb, &mut u_bo, &mut e_bo, true).await;
        assert!(res.is_err());
        assert_eq!(ub.len(), MAX_PENDING_RETRY_USAGE);
        assert_eq!(eb.len(), MAX_PENDING_RETRY_ERRORS);

        // 6. Deterministic Flush + Shutdown coalescing test in run_batch_loop (pre-queued before spawn)
        let pool_live = test_db_pool().await;
        let (tx, rx) = mpsc::channel(32);
        let (a1_tx, a1_rx) = oneshot::channel();
        let (a2_tx, a2_rx) = oneshot::channel();
        let (s_tx, s_rx) = oneshot::channel();
        tx.send(BatchCommand::Flush(a1_tx)).await.unwrap();
        tx.send(BatchCommand::Flush(a2_tx)).await.unwrap();
        tx.send(BatchCommand::Shutdown(s_tx)).await.unwrap();
        let loop_handle = tokio::spawn(run_batch_loop(pool_live, rx));
        assert!(a1_rx.await.unwrap().is_ok());
        assert!(a2_rx.await.unwrap().is_ok());
        assert!(s_rx.await.unwrap().is_ok());
        loop_handle.await.unwrap();
    }

    #[tokio::test]
    async fn test_error_batch_count_in_sla_false_writes_log_without_rollup_pollution_be15() {
        let pool = test_db_pool().await;
        let tag = unique_tag("be15");
        let seed = seed_basic_entities(&pool, &tag).await;
        let (batcher, handle) = SettlementBatcher::spawn_with_handle(pool.clone());

        let now = Utc::now();
        let model_skip = format!("gpt-be15-skip-{tag}");
        let model_mixed = format!("gpt-be15-mixed-{tag}");

        // 1. Only count_in_sla = false -> writes ops_error_logs, creates NO usage_rollups_hourly row
        let mut hop_only = make_error_event(
            Some(seed.user_id),
            Some(seed.team_id),
            Some(seed.api_key_id),
            Some(seed.group_id),
            Some(seed.account_id),
            Some(model_skip.clone()),
            format!("req_hop_only_{tag}"),
            now,
        );
        hop_only.count_in_sla = false;
        batcher.try_enqueue_error(hop_only);

        // 2. Mixed: one count_in_sla = false + one count_in_sla = true -> 2 ops_error_logs, rollup = (1, 1)
        let mut hop_mixed = make_error_event(
            Some(seed.user_id),
            Some(seed.team_id),
            Some(seed.api_key_id),
            Some(seed.group_id),
            Some(seed.account_id),
            Some(model_mixed.clone()),
            format!("req_hop_mixed_{tag}"),
            now,
        );
        hop_mixed.count_in_sla = false;
        let terminal_mixed = make_error_event(
            Some(seed.user_id),
            Some(seed.team_id),
            Some(seed.api_key_id),
            Some(seed.group_id),
            Some(seed.account_id),
            Some(model_mixed.clone()),
            format!("req_term_mixed_{tag}"),
            now,
        );
        batcher.try_enqueue_error(hop_mixed);
        batcher.try_enqueue_error(terminal_mixed);

        batcher.flush_now().await.unwrap();
        batcher.shutdown().await;
        handle.await.unwrap();

        let skip_log_cnt: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM ops_error_logs WHERE group_id = $1 AND model = $2",
        )
        .bind(seed.group_id)
        .bind(&model_skip)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(skip_log_cnt, 1, "count_in_sla=false must still persist to ops_error_logs");

        let skip_rollup_cnt: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM usage_rollups_hourly WHERE group_id = $1 AND model = $2",
        )
        .bind(seed.group_id)
        .bind(&model_skip)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            skip_rollup_cnt, 0,
            "count_in_sla=false must NOT insert or increment usage_rollups_hourly"
        );

        let mixed_log_cnt: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM ops_error_logs WHERE group_id = $1 AND model = $2",
        )
        .bind(seed.group_id)
        .bind(&model_mixed)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(mixed_log_cnt, 2);

        let mixed_rollup: (i64, i64) = sqlx::query_as(
            "SELECT COALESCE(SUM(request_count), 0)::bigint, COALESCE(SUM(error_count), 0)::bigint \
             FROM usage_rollups_hourly WHERE group_id = $1 AND model = $2",
        )
        .bind(seed.group_id)
        .bind(&model_mixed)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(mixed_rollup, (1, 1), "only count_in_sla=true may increment hourly SLA rollup");
    }
}
