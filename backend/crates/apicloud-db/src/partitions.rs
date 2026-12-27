use apicloud_core::error::{AppError, AppResult};
use chrono::{Datelike, Utc};
use sqlx::{AssertSqlSafe, PgPool};
use std::time::Duration;
use tokio::task::JoinHandle;
use tracing::{info, warn};

pub async fn ensure_partitions(pool: &PgPool, months_ahead: i32) -> AppResult<()> {
    sqlx::query("SELECT ensure_monthly_partitions($1)")
        .bind(months_ahead)
        .execute(pool)
        .await
        .map_err(|e| AppError::Database(format!("ensure_monthly_partitions failed: {e}")))?;
    Ok(())
}

/// Detach & drop monthly partitions strictly older than `retention_months` (R2-212).
/// Validates partition table names with strict `YYYY_MM` format before issuing DDL.
pub async fn prune_expired_partitions(pool: &PgPool, retention_months: i32) -> AppResult<usize> {
    if retention_months < 2 {
        return Ok(0);
    }
    let now = Utc::now();
    let total_months = now.year() * 12 + (now.month() as i32 - 1) - retention_months;
    let cutoff_year = total_months.div_euclid(12);
    let cutoff_month = total_months.rem_euclid(12) + 1;
    let cutoff_suffix = format!("{cutoff_year:04}_{cutoff_month:02}");

    let mut dropped = 0usize;
    for parent in ["usage_logs", "ops_error_logs"] {
        let prefix = format!("{parent}_");
        let children: Vec<(String,)> = sqlx::query_as(
            r#"
            SELECT c.relname::text
            FROM pg_inherits i
            JOIN pg_class p ON p.oid = i.inhparent
            JOIN pg_class c ON c.oid = i.inhrelid
            WHERE p.relname = $1
            "#,
        )
        .bind(parent)
        .fetch_all(pool)
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

        for (child,) in children {
            let Some(suffix) = child.strip_prefix(&prefix) else {
                continue;
            };
            // Only touch strictly formatted YYYY_MM partitions (never *_default)
            let bytes = suffix.as_bytes();
            let valid = bytes.len() == 7
                && bytes[4] == b'_'
                && bytes[0..4].iter().all(|b| b.is_ascii_digit())
                && bytes[5..7].iter().all(|b| b.is_ascii_digit());
            if !valid || suffix >= cutoff_suffix.as_str() {
                continue;
            }
            // SAFETY(SqlSafeStr): `parent` is a static literal in ["usage_logs", "ops_error_logs"]
            // and `child` is strictly validated as `{parent}_YYYY_MM` ASCII digits above.
            let detach_sql = format!("ALTER TABLE {parent} DETACH PARTITION {child}");
            let detach_res: Result<(), sqlx::Error> = async {
                let mut tx = pool.begin().await?;
                sqlx::query("SET LOCAL lock_timeout = '2s'")
                    .execute(&mut *tx)
                    .await?;
                sqlx::query(AssertSqlSafe(detach_sql)).execute(&mut *tx).await?;
                tx.commit().await?;
                Ok(())
            }
            .await;
            if let Err(e) = detach_res {
                warn!(partition = %child, error = %e, "Failed to detach expired monthly partition");
                continue;
            }
            let drop_sql = format!("DROP TABLE IF EXISTS {child}");
            if let Err(e) = sqlx::query(AssertSqlSafe(drop_sql)).execute(pool).await {
                warn!(partition = %child, error = %e, "Failed to drop detached monthly partition");
            } else {
                info!(partition = %child, retention_months, "Pruned expired monthly partition");
                dropped += 1;
            }
        }
    }
    Ok(dropped)
}

/// Background partition maintainer keeping partitions 2 months ahead with fast retry on errors,
/// O(1) default-partition spill detection (R2-045), and optional retention pruning (R2-212).
pub fn spawn_partition_maintainer(pool: PgPool) -> JoinHandle<()> {
    let retention_months: i32 = std::env::var("PARTITION_RETENTION_MONTHS")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(12)
        .clamp(3, 60);
    spawn_partition_maintainer_with_delays(
        pool,
        Duration::from_secs(60),
        Duration::from_secs(12 * 3600),
        Duration::from_secs(60),
        retention_months,
    )
}

fn spawn_partition_maintainer_with_delays(
    pool: PgPool,
    initial_delay: Duration,
    ok_delay: Duration,
    err_delay: Duration,
    retention_months: i32,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut next_delay = initial_delay;
        loop {
            tokio::time::sleep(next_delay).await;
            match ensure_partitions(&pool, 2).await {
                Ok(()) => {
                    info!("Monthly partitions verified (2 months ahead)");
                    // R2-045: Use O(1) EXISTS instead of full-table COUNT(*) on DEFAULT partitions
                    if let Ok((has_usage_def, has_err_def)) = sqlx::query_as::<_, (bool, bool)>(
                        "SELECT EXISTS(SELECT 1 FROM usage_logs_default LIMIT 1), EXISTS(SELECT 1 FROM ops_error_logs_default LIMIT 1)",
                    )
                    .fetch_one(&pool)
                    .await
                        && (has_usage_def || has_err_def)
                    {
                        warn!(
                            usage_logs_default_nonempty = has_usage_def,
                            ops_error_logs_default_nonempty = has_err_def,
                            "Rows detected in PostgreSQL DEFAULT fallback partition(s)"
                        );
                    }
                    if let Err(e) = prune_expired_partitions(&pool, retention_months).await {
                        warn!("Expired partition retention sweep error: {e}");
                    }
                    next_delay = ok_delay;
                }
                Err(e) => {
                    warn!("Monthly partition check failed; retrying in 60s: {e}");
                    next_delay = err_delay;
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{closed_db_pool, db_serial_lock, test_db_pool};
    use chrono::TimeZone;
    use uuid::Uuid;

    #[tokio::test]
    async fn test_ensure_partitions_cross_year_utc_tz_immunity_concurrency_and_errors() {
        let _guard = db_serial_lock().lock().await;
        let pool = test_db_pool().await;

        // 1. Cross-month & cross-year creation (14 months ahead spans next Jan/Feb) + idempotent skip
        ensure_partitions(&pool, 0).await.unwrap();
        ensure_partitions(&pool, 14).await.unwrap();
        ensure_partitions(&pool, 14).await.unwrap();

        let now = Utc::now();
        let next_year_jan = format!("{:04}_01", now.year() + 1);
        let usage_part = format!("usage_logs_{next_year_jan}");
        let err_part = format!("ops_error_logs_{next_year_jan}");
        let reg_u: Option<String> = sqlx::query_scalar("SELECT to_regclass($1)::text")
            .bind(&usage_part)
            .fetch_one(&pool)
            .await
            .unwrap();
        let reg_e: Option<String> = sqlx::query_scalar("SELECT to_regclass($1)::text")
            .bind(&err_part)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert!(reg_u.is_some(), "expected cross-year partition {usage_part}");
        assert!(reg_e.is_some(), "expected cross-year partition {err_part}");

        // 2. R2-045 regression: negative UTC offset + DST session timezone must produce exact UTC month bounds
        let mut conn = pool.acquire().await.unwrap();
        sqlx::query("SET TIME ZONE 'America/New_York'")
            .execute(&mut *conn)
            .await
            .unwrap();
        sqlx::query("SELECT ensure_monthly_partitions(15)")
            .execute(&mut *conn)
            .await
            .unwrap();
        sqlx::query("SET TIME ZONE 'UTC'")
            .execute(&mut *conn)
            .await
            .unwrap();

        let bound_expr: String = sqlx::query_scalar(
            "SELECT pg_get_expr(relpartbound, oid) FROM pg_class WHERE relname = $1",
        )
        .bind(&usage_part)
        .fetch_one(&mut *conn)
        .await
        .unwrap();
        let expected_start = format!("{:04}-01-01 00:00:00+00", now.year() + 1);
        let expected_end = format!("{:04}-02-01 00:00:00+00", now.year() + 1);
        assert!(
            bound_expr.contains(&expected_start) && bound_expr.contains(&expected_end),
            "UTC partition bounds drifted under America/New_York: {bound_expr}"
        );
        drop(conn);

        // 3. R2-144 regression: 10 concurrent cold-start calls serialize cleanly via advisory lock
        let mut futs = Vec::new();
        for _ in 0..10 {
            let p = pool.clone();
            futs.push(tokio::spawn(async move { ensure_partitions(&p, 15).await }));
        }
        for f in futs {
            f.await.unwrap().unwrap();
        }

        // 4. Default partition spill causes ensure_partitions to error cleanly on overlapping future month
        let far_year = now.year() + 4;
        let spill_id = Uuid::now_v7();
        let spill_ts = Utc.with_ymd_and_hms(far_year, 6, 15, 0, 0, 0).unwrap();
        sqlx::query(
            r#"
            INSERT INTO usage_logs (
                id, request_id, user_id, api_key_id, account_id, group_id,
                model, requested_model, upstream_model, inbound_endpoint, upstream_endpoint, created_at
            ) VALUES ($1, 'req_spill', 1, 1, 1, 1, 'gpt-5.4', 'gpt-5.4', 'gpt-5.4', '/v1/responses', '/v1/responses', $2)
            "#,
        )
        .bind(spill_id)
        .bind(spill_ts)
        .execute(&pool)
        .await
        .unwrap();
        let spill_err = ensure_partitions(&pool, 60).await;
        // Clean up spill row immediately regardless of assertion outcome
        sqlx::query("DELETE FROM usage_logs_default WHERE id = $1")
            .bind(spill_id)
            .execute(&pool)
            .await
            .unwrap();
        assert!(
            spill_err.is_err(),
            "ensure_partitions must fail when usage_logs_default contains a row overlapping target month"
        );

        // 5. Closed pool error branch
        let closed = closed_db_pool().await;
        assert!(ensure_partitions(&closed, 2).await.is_err());
    }

    #[tokio::test]
    async fn test_prune_expired_partitions_retention_boundaries_and_non_yyyymm_skip() {
        let _guard = db_serial_lock().lock().await;
        let pool = test_db_pool().await;

        // retention_months < 2 returns Ok(0) immediately
        assert_eq!(prune_expired_partitions(&pool, 0).await.unwrap(), 0);
        assert_eq!(prune_expired_partitions(&pool, 1).await.unwrap(), 0);
        assert_eq!(prune_expired_partitions(&pool, -5).await.unwrap(), 0);

        // Compute exact cutoff suffix for retention_months = 12
        let retention = 12i32;
        let now = Utc::now();
        let total_months = now.year() * 12 + (now.month() as i32 - 1) - retention;
        let cutoff_year = total_months.div_euclid(12);
        let cutoff_month = total_months.rem_euclid(12) + 1;
        let cutoff_suffix = format!("{cutoff_year:04}_{cutoff_month:02}");
        let cutoff_start = Utc
            .with_ymd_and_hms(cutoff_year, cutoff_month as u32, 1, 0, 0, 0)
            .unwrap();
        let (next_y, next_m) = if cutoff_month == 12 {
            (cutoff_year + 1, 1u32)
        } else {
            (cutoff_year, (cutoff_month + 1) as u32)
        };
        let cutoff_end = Utc.with_ymd_and_hms(next_y, next_m, 1, 0, 0, 0).unwrap();

        // Create:
        // (a) ancient expired partitions (2020_01) -> MUST be pruned
        // (b) exact cutoff partition -> MUST NOT be pruned (strictly older only)
        // (c) non-YYYY_MM custom partition name (2019_legacy) -> MUST be skipped
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS usage_logs_2020_01 PARTITION OF usage_logs FOR VALUES FROM ('2020-01-01 00:00:00+00') TO ('2020-02-01 00:00:00+00')",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS ops_error_logs_2020_01 PARTITION OF ops_error_logs FOR VALUES FROM ('2020-01-01 00:00:00+00') TO ('2020-02-01 00:00:00+00')",
        )
        .execute(&pool)
        .await
        .unwrap();
        let cutoff_table = format!("usage_logs_{cutoff_suffix}");
        let cutoff_ddl = format!(
            "CREATE TABLE IF NOT EXISTS {cutoff_table} PARTITION OF usage_logs FOR VALUES FROM ('{}') TO ('{}')",
            cutoff_start.to_rfc3339(),
            cutoff_end.to_rfc3339(),
        );
        sqlx::query(AssertSqlSafe(cutoff_ddl)).execute(&pool).await.unwrap();
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS usage_logs_legacy_keep PARTITION OF usage_logs FOR VALUES FROM ('2019-01-01 00:00:00+00') TO ('2019-02-01 00:00:00+00')",
        )
        .execute(&pool)
        .await
        .unwrap();

        let dropped = prune_expired_partitions(&pool, retention).await.unwrap();
        assert!(dropped >= 2, "expected at least 2 ancient partitions dropped, got {dropped}");

        // Ancient partitions gone
        let u2020: Option<String> = sqlx::query_scalar("SELECT to_regclass('usage_logs_2020_01')::text")
            .fetch_one(&pool)
            .await
            .unwrap();
        let e2020: Option<String> = sqlx::query_scalar("SELECT to_regclass('ops_error_logs_2020_01')::text")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert!(u2020.is_none());
        assert!(e2020.is_none());

        // Cutoff, legacy non-YYYY_MM, and *_default MUST all survive
        for keep in [
            cutoff_table.as_str(),
            "usage_logs_legacy_keep",
            "usage_logs_default",
            "ops_error_logs_default",
        ] {
            let exists: Option<String> = sqlx::query_scalar("SELECT to_regclass($1)::text")
                .bind(keep)
                .fetch_one(&pool)
                .await
                .unwrap();
            assert!(exists.is_some(), "partition {keep} must NOT be pruned");
        }

        // Clean up temporary test partitions
        let _ = sqlx::query("DROP TABLE IF EXISTS usage_logs_legacy_keep")
            .execute(&pool)
            .await;
        let _ = sqlx::query(AssertSqlSafe(format!("DROP TABLE IF EXISTS {cutoff_table}")))
            .execute(&pool)
            .await;

        // Closed pool error branch
        let closed = closed_db_pool().await;
        assert!(prune_expired_partitions(&closed, 12).await.is_err());
    }

    #[tokio::test]
    async fn test_spawn_partition_maintainer_lifecycle_ok_default_spill_and_error_retry() {
        let _guard = db_serial_lock().lock().await;
        let pool = test_db_pool().await;

        // 1. Public wrapper smoke + abort
        let pub_handle = spawn_partition_maintainer(pool.clone());
        tokio::task::yield_now().await;
        assert!(!pub_handle.is_finished());
        pub_handle.abort();
        let _ = pub_handle.await;

        // 2. Fast-delay Ok path with temporary ancient partition + temporary usage_logs_default row
        //    (covers ensure_partitions Ok, O(1) EXISTS default spill warn, and prune_expired_partitions sweep!)
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS usage_logs_2019_06 PARTITION OF usage_logs FOR VALUES FROM ('2019-06-01 00:00:00+00') TO ('2019-07-01 00:00:00+00')",
        )
        .execute(&pool)
        .await
        .unwrap();
        let spill_id = Uuid::now_v7();
        let spill_ts = Utc.with_ymd_and_hms(2018, 1, 15, 0, 0, 0).unwrap();
        sqlx::query(
            r#"
            INSERT INTO usage_logs (
                id, request_id, user_id, api_key_id, account_id, group_id,
                model, requested_model, upstream_model, inbound_endpoint, upstream_endpoint, created_at
            ) VALUES ($1, 'req_maint_def', 1, 1, 1, 1, 'gpt-5.4', 'gpt-5.4', 'gpt-5.4', '/v1/responses', '/v1/responses', $2)
            "#,
        )
        .bind(spill_id)
        .bind(spill_ts)
        .execute(&pool)
        .await
        .unwrap();

        let ok_handle = spawn_partition_maintainer_with_delays(
            pool.clone(),
            Duration::from_millis(5),
            Duration::from_secs(60),
            Duration::from_millis(50),
            12,
        );
        // Poll deterministically until usage_logs_2019_06 has been pruned by the maintainer loop
        let mut pruned = false;
        for _ in 0..100 {
            let reg: Option<String> =
                sqlx::query_scalar("SELECT to_regclass('usage_logs_2019_06')::text")
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            if reg.is_none() {
                pruned = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        ok_handle.abort();
        let _ = ok_handle.await;
        sqlx::query("DELETE FROM usage_logs_default WHERE id = $1")
            .bind(spill_id)
            .execute(&pool)
            .await
            .unwrap();
        assert!(pruned, "partition maintainer must prune ancient partition 2019_06");

        // 3. Error retry branch on closed pool
        let closed = closed_db_pool().await;
        let err_handle = spawn_partition_maintainer_with_delays(
            closed,
            Duration::from_millis(5),
            Duration::from_secs(60),
            Duration::from_millis(20),
            12,
        );
        for _ in 0..3 {
            assert!(!err_handle.is_finished(), "maintainer must keep retrying on DB errors");
            // POLL-LOOP: verify maintainer loop stays alive across repeated DB error retries
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(!err_handle.is_finished(), "maintainer must keep retrying on DB errors");
        err_handle.abort();
        let _ = err_handle.await;

        // 4. Lock-timeout safe skip branch in prune_expired_partitions (when parent table is locked >2s)
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS usage_logs_2019_07 PARTITION OF usage_logs FOR VALUES FROM ('2019-07-01 00:00:00+00') TO ('2019-08-01 00:00:00+00')",
        )
        .execute(&pool)
        .await
        .unwrap();
        let mut lock_tx = pool.begin().await.unwrap();
        sqlx::query("LOCK TABLE usage_logs IN ACCESS SHARE MODE")
            .execute(&mut *lock_tx)
            .await
            .unwrap();
        let dropped_locked = prune_expired_partitions(&pool, 12).await.unwrap();
        lock_tx.rollback().await.unwrap();
        assert_eq!(dropped_locked, 0, "lock_timeout=2s must skip locked partition safely without hanging");
        // Now lock is released -> subsequent prune cleanly detaches & drops it!
        let dropped_after = prune_expired_partitions(&pool, 12).await.unwrap();
        assert!(dropped_after >= 1);
    }
}
