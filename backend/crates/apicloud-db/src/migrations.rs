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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{closed_db_pool, test_db_pool};

    #[tokio::test]
    async fn test_run_migrations_idempotent_schema_and_error_branch() {
        let pool = test_db_pool().await;
        // Repeated execution must be strictly idempotent
        run_migrations(&pool).await.unwrap();
        run_migrations(&pool).await.unwrap();

        // Verify core tables from 0001..0005 exist
        let tables: Vec<String> = sqlx::query_scalar(
            "SELECT table_name FROM information_schema.tables WHERE table_schema = 'public'",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        for required in [
            "groups",
            "teams",
            "team_groups",
            "users",
            "email_verifications",
            "team_members",
            "proxies",
            "accounts",
            "account_groups",
            "api_keys",
            "usage_logs",
            "usage_billing_dedup",
            "usage_rollups_hourly",
            "ops_error_logs",
            "model_pricing",
            "settings",
            "audit_logs",
            "security_secrets",
        ] {
            assert!(
                tables.iter().any(|t| t == required),
                "expected table {required} after migrations"
            );
        }

        // Verify 0004 & 0005 columns & constraints exist
        let has_initial_zero: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM information_schema.columns WHERE table_name='users' AND column_name='initial_zero_lifted')",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(has_initial_zero);

        let has_nonneg_chk: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM pg_constraint WHERE conname='chk_groups_image_price_1k_nonneg')",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(has_nonneg_chk);

        let has_key_encrypted: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM information_schema.columns WHERE table_name='api_keys' AND column_name='key_encrypted')",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(has_key_encrypted);

        // Error branch on closed pool
        let closed = closed_db_pool().await;
        let err = run_migrations(&closed).await.unwrap_err();
        assert!(matches!(err, AppError::Database(ref m) if m.contains("Migration failed")));
    }
}
