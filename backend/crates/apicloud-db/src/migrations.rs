use apicloud_core::error::{AppError, AppResult};
use sqlx::PgPool;
use tracing::info;

pub async fn run_migrations(pool: &PgPool) -> AppResult<()> {
    sqlx::migrate!("../../migrations")
        .run(pool)
        .await
        .map_err(|e| AppError::Database(format!("Migration failed: {e}")))?;
    info!("PostgreSQL migrations applied successfully");
    Ok(())
}
