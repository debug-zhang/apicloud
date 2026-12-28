-- Partial indexes on partitioned `ops_error_logs` to accelerate high-frequency
-- account-pool diagnostics (`account_id IS NOT NULL`) and SLA-counted aggregations (`count_in_sla = TRUE`).
CREATE INDEX IF NOT EXISTS idx_ops_error_logs_has_account_created
    ON ops_error_logs (created_at DESC, id DESC)
    WHERE account_id IS NOT NULL;

CREATE INDEX IF NOT EXISTS idx_ops_error_logs_sla_created
    ON ops_error_logs (created_at DESC)
    WHERE count_in_sla = TRUE;
