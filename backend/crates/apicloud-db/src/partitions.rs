use apicloud_core::error::{AppError, AppResult};
use sqlx::PgPool;
use std::time::Duration;
use tracing::{info, warn};

pub async fn ensure_partitions(pool: &PgPool, months_ahead: i32) -> AppResult<()> {
    sqlx::query("SELECT ensure_monthly_partitions($1)")
        .bind(months_ahead)
        .execute(pool)
        .await
        .map_err(|e| AppError::Database(format!("ensure_monthly_partitions failed: {e}")))?;
    Ok(())
}

/// Background partition maintainer keeping partitions 2 months ahead with fast retry on errors
/// and default-partition spill detection (F-072).
pub fn spawn_partition_maintainer(pool: PgPool) {
    tokio::spawn(async move {
        let mut next_delay = Duration::from_secs(60);
        loop {
            tokio::time::sleep(next_delay).await;
            match ensure_partitions(&pool, 2).await {
                Ok(()) => {
                    info!("Monthly partitions verified (2 months ahead)");
                    // Warn if any rows ever spilled into DEFAULT partitions
                    if let Ok((usage_def, err_def)) = sqlx::query_as::<_, (i64, i64)>(
                        "SELECT (SELECT COUNT(*) FROM usage_logs_default)::bigint, (SELECT COUNT(*) FROM ops_error_logs_default)::bigint",
                    )
                    .fetch_one(&pool)
                    .await
                        && (usage_def > 0 || err_def > 0)
                    {
                        warn!(
                            usage_logs_default = usage_def,
                            ops_error_logs_default = err_def,
                            "Rows detected in PostgreSQL DEFAULT fallback partition(s)"
                        );
                    }
                    next_delay = Duration::from_secs(12 * 3600);
                }
                Err(e) => {
                    warn!("Monthly partition check failed; retrying in 60s: {e}");
                    next_delay = Duration::from_secs(60);
                }
            }
        }
    });
}
