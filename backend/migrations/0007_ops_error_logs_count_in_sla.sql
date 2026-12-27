-- Persist SLA classification on ops_error_logs so intermediate failover hops stay visible
-- to administrators without polluting public monitor, user error views, or rollup rebuilds (BE-15).
ALTER TABLE ops_error_logs
    ADD COLUMN IF NOT EXISTS count_in_sla BOOLEAN NOT NULL DEFAULT TRUE;
