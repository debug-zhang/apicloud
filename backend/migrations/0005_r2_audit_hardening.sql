-- 0005_r2_audit_hardening.sql
-- Round 2 full-stack audit hardening migration (additive & idempotent, lock_timeout guarded).
-- Covers: R2-001 (initial_zero_lifted), R2-045 (UTC-safe partitions), R2-053/R2-210 (index hygiene),
--         R2-144 (advisory lock for concurrent cold-start), R2-211 (lock_timeout), R2-227 (non-negative price CHECKs).

SET LOCAL lock_timeout = '5s';

-- 1. R2-001: Dedicated flag tracking whether a brand-new user's initial $0 onboarding lock has ever been lifted.
--    Once TRUE (or once the user has ever joined a team / had non-zero or unlimited quota), subsequent
--    switch-team -> join-team flows can NEVER reset an admin-imposed $0 7d quota to NULL.
ALTER TABLE users
    ADD COLUMN IF NOT EXISTS initial_zero_lifted BOOLEAN NOT NULL DEFAULT FALSE;

UPDATE users
SET initial_zero_lifted = TRUE
WHERE initial_zero_lifted = FALSE
  AND (
      role = 'admin'
      OR quota_limit_7d IS NULL
      OR quota_limit_7d > 0
      OR EXISTS (SELECT 1 FROM team_members tm WHERE tm.user_id = users.id)
  );

-- 2. R2-227: Ensure fixed image & search prices cannot be negative.
DO $$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM pg_constraint WHERE conname = 'chk_groups_image_price_1k_nonneg') THEN
        ALTER TABLE groups ADD CONSTRAINT chk_groups_image_price_1k_nonneg CHECK (image_price_1k >= 0);
    END IF;
    IF NOT EXISTS (SELECT 1 FROM pg_constraint WHERE conname = 'chk_groups_image_price_2k_nonneg') THEN
        ALTER TABLE groups ADD CONSTRAINT chk_groups_image_price_2k_nonneg CHECK (image_price_2k >= 0);
    END IF;
    IF NOT EXISTS (SELECT 1 FROM pg_constraint WHERE conname = 'chk_groups_image_price_4k_nonneg') THEN
        ALTER TABLE groups ADD CONSTRAINT chk_groups_image_price_4k_nonneg CHECK (image_price_4k >= 0);
    END IF;
    IF NOT EXISTS (SELECT 1 FROM pg_constraint WHERE conname = 'chk_groups_web_search_price_nonneg') THEN
        ALTER TABLE groups ADD CONSTRAINT chk_groups_web_search_price_nonneg CHECK (web_search_price_per_call >= 0);
    END IF;
END $$;

-- 3. R2-045 & R2-144: Rewrite ensure_monthly_partitions to be strictly UTC-deterministic (immune to negative-UTC/DST)
--    and serialized across multi-replica cold starts via pg_advisory_xact_lock.
CREATE OR REPLACE FUNCTION ensure_monthly_partitions(months_ahead INT DEFAULT 2)
RETURNS void LANGUAGE plpgsql AS $$
DECLARE
    base_utc  TIMESTAMP;
    start_ts  TIMESTAMPTZ;
    end_ts    TIMESTAMPTZ;
    suffix    TEXT;
    m         INT;
BEGIN
    PERFORM pg_advisory_xact_lock(741852963);
    SET LOCAL lock_timeout = '3s';
    base_utc := date_trunc('month', now() AT TIME ZONE 'UTC');
    FOR m IN 0..GREATEST(months_ahead, 0) LOOP
        start_ts := (base_utc + make_interval(months => m)) AT TIME ZONE 'UTC';
        end_ts   := (base_utc + make_interval(months => m + 1)) AT TIME ZONE 'UTC';
        suffix   := to_char(base_utc + make_interval(months => m), 'YYYY_MM');

        IF to_regclass('usage_logs_' || suffix) IS NULL THEN
            EXECUTE format(
                'CREATE TABLE IF NOT EXISTS %I PARTITION OF usage_logs FOR VALUES FROM (%L) TO (%L)',
                'usage_logs_' || suffix, start_ts, end_ts
            );
        END IF;
        IF to_regclass('ops_error_logs_' || suffix) IS NULL THEN
            EXECUTE format(
                'CREATE TABLE IF NOT EXISTS %I PARTITION OF ops_error_logs FOR VALUES FROM (%L) TO (%L)',
                'ops_error_logs_' || suffix, start_ts, end_ts
            );
        END IF;
    END LOOP;
END;
$$;

-- 4. R2-210 & R2-053: Drop verified zero-hit / redundant indexes and add missing FK & query indexes.
DROP INDEX IF EXISTS idx_usage_logs_request_id;
DROP INDEX IF EXISTS idx_ops_error_logs_status_created;
DROP INDEX IF EXISTS idx_audit_logs_actor_created;
DROP INDEX IF EXISTS idx_audit_logs_target;
DROP INDEX IF EXISTS idx_accounts_active_sched;
DROP INDEX IF EXISTS idx_team_members_team_role;

CREATE INDEX IF NOT EXISTS idx_team_groups_group_id ON team_groups(group_id);
CREATE INDEX IF NOT EXISTS idx_teams_default_group_id ON teams(default_group_id) WHERE deleted_at IS NULL;
CREATE INDEX IF NOT EXISTS idx_proxies_backup_proxy_id ON proxies(backup_proxy_id)
    WHERE deleted_at IS NULL AND backup_proxy_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_accounts_parent_account_id ON accounts(parent_account_id)
    WHERE deleted_at IS NULL AND parent_account_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_accounts_expiry_sweep ON accounts(expires_at)
    WHERE deleted_at IS NULL AND schedulable = TRUE AND auto_pause_on_expired = TRUE AND expires_at IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_usage_logs_group_created ON usage_logs(group_id, created_at DESC);
