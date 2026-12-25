use apicloud_core::error::{AppError, AppResult};
use chrono::{Datelike, Utc};
use sqlx::PgPool;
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
            let detach_sql = format!("ALTER TABLE {parent} DETACH PARTITION {child} CONCURRENTLY");
            if let Err(e) = sqlx::query(&detach_sql).execute(pool).await {
                warn!(partition = %child, error = %e, "Failed to detach expired monthly partition");
                continue;
            }
            let drop_sql = format!("DROP TABLE IF EXISTS {child}");
            if let Err(e) = sqlx::query(&drop_sql).execute(pool).await {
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
    tokio::spawn(async move {
        let mut next_delay = Duration::from_secs(60);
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
                    next_delay = Duration::from_secs(12 * 3600);
                }
                Err(e) => {
                    warn!("Monthly partition check failed; retrying in 60s: {e}");
                    next_delay = Duration::from_secs(60);
                }
            }
        }
    })
}
