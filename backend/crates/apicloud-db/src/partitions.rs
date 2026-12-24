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

/// Background daily partition maintainer keeping partitions 2 months ahead so writes
/// never spill into the DEFAULT fallback partition.
pub fn spawn_partition_maintainer(pool: PgPool) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(12 * 3600));
        loop {
            interval.tick().await;
            match ensure_partitions(&pool, 2).await {
                Ok(()) => info!("Monthly partitions verified (2 months ahead)"),
                Err(e) => warn!("Monthly partition check failed: {e}"),
            }
        }
    });
}
