-- Add standalone created_at DESC indexes on partitioned log tables
-- Eliminates sequential scans on time-windowed admin/public queries (channel-monitor, overview, usage/error lists)
CREATE INDEX IF NOT EXISTS idx_usage_logs_created_at ON usage_logs (created_at DESC);
CREATE INDEX IF NOT EXISTS idx_ops_error_logs_created_at ON ops_error_logs (created_at DESC);
