-- Add (team_id, hour_bucket DESC) index on usage_rollups_hourly to accelerate team-scoped multi-day rollup queries
CREATE INDEX IF NOT EXISTS idx_usage_rollups_hourly_team
    ON usage_rollups_hourly (team_id, hour_bucket DESC);
