-- =============================================================================
-- APICloud Migration 0004: Security Hardening (JWT token_version) & Perf Indexes
-- =============================================================================

ALTER TABLE users
    ADD COLUMN IF NOT EXISTS token_version INTEGER NOT NULL DEFAULT 1;

-- Track whether a user's quota_limit_7d = 0 is solely from initial registration
-- fail-closed default (vs explicitly configured by an administrator).
ALTER TABLE users
    ADD COLUMN IF NOT EXISTS quota_customized BOOLEAN NOT NULL DEFAULT FALSE;

-- High-frequency lookup & filtering indexes (F-083 / DB-11)
CREATE INDEX IF NOT EXISTS idx_usage_logs_request_id
    ON usage_logs (request_id);

CREATE INDEX IF NOT EXISTS idx_ops_error_logs_account_created
    ON ops_error_logs (account_id, created_at DESC);

CREATE INDEX IF NOT EXISTS idx_ops_error_logs_status_created
    ON ops_error_logs (status_code, created_at DESC);

CREATE INDEX IF NOT EXISTS idx_audit_logs_actor_created
    ON audit_logs (actor_user_id, created_at DESC);

CREATE INDEX IF NOT EXISTS idx_audit_logs_target
    ON audit_logs (target_type, target_id, created_at DESC);

CREATE INDEX IF NOT EXISTS idx_email_verifications_expires
    ON email_verifications (expires_at);
