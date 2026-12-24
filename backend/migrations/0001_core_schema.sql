-- =============================================================================
-- APICloud PostgreSQL 19 Core Schema (Clean-Room, OpenAI-Only, Zero Real Money)
-- Strict FK Creation Order: groups -> teams -> team_groups -> users -> ...
-- =============================================================================

-- 1. Routing Groups / OpenAI Account Pools (created FIRST so teams can reference default_group_id)
CREATE TABLE IF NOT EXISTS groups (
    id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    name TEXT NOT NULL,
    description TEXT NOT NULL DEFAULT '',
    status TEXT NOT NULL DEFAULT 'active' CHECK (status IN ('active', 'disabled')),
    sort_order INT NOT NULL DEFAULT 0,
    rate_multiplier NUMERIC(10,4) NOT NULL DEFAULT 1.0000 CHECK (rate_multiplier > 0),
    peak_rate_enabled BOOLEAN NOT NULL DEFAULT FALSE,
    peak_start TEXT,
    peak_end TEXT,
    peak_rate_multiplier NUMERIC(10,4) NOT NULL DEFAULT 1.0000 CHECK (peak_rate_multiplier > 0),
    rpm_limit INT CHECK (rpm_limit IS NULL OR rpm_limit >= 0),
    long_context_pricing_enabled BOOLEAN NOT NULL DEFAULT TRUE,
    model_allowlist JSONB NOT NULL DEFAULT '{"enabled":false,"models":[]}'::jsonb,
    codex_models_manifest_config JSONB NOT NULL DEFAULT '{"enabled":false,"account_ids":[],"fallback_to_scheduler":true}'::jsonb,
    model_pricing_overrides JSONB NOT NULL DEFAULT '{}'::jsonb,
    allow_image_generation BOOLEAN NOT NULL DEFAULT FALSE,
    image_price_1k NUMERIC(20,8) NOT NULL DEFAULT 0.04000000,
    image_price_2k NUMERIC(20,8) NOT NULL DEFAULT 0.08000000,
    image_price_4k NUMERIC(20,8) NOT NULL DEFAULT 0.16000000,
    allow_alpha_search BOOLEAN NOT NULL DEFAULT FALSE,
    web_search_price_per_call NUMERIC(20,8) NOT NULL DEFAULT 0.01000000,
    allow_messages_dispatch BOOLEAN NOT NULL DEFAULT FALSE,
    messages_dispatch_model_config JSONB NOT NULL DEFAULT '{}'::jsonb,
    force_openai_fast BOOLEAN NOT NULL DEFAULT FALSE,
    force_openai_ultrafast BOOLEAN NOT NULL DEFAULT FALSE,
    free_openai_fast BOOLEAN NOT NULL DEFAULT FALSE,
    max_reasoning_effort TEXT,
    max_reasoning_effort_over_limit TEXT NOT NULL DEFAULT 'downgrade' CHECK (max_reasoning_effort_over_limit IN ('downgrade', 'deny')),
    reasoning_effort_mappings JSONB NOT NULL DEFAULT '{}'::jsonb,
    require_oauth_only BOOLEAN NOT NULL DEFAULT FALSE,
    policy_rev BIGINT NOT NULL DEFAULT 1,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    deleted_at TIMESTAMPTZ
);

CREATE UNIQUE INDEX IF NOT EXISTS idx_groups_name_active
    ON groups (name) WHERE deleted_at IS NULL;

-- 2. Teams (references groups(id))
CREATE TABLE IF NOT EXISTS teams (
    id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    name TEXT NOT NULL,
    slug TEXT NOT NULL,
    description TEXT NOT NULL DEFAULT '',
    status TEXT NOT NULL DEFAULT 'active' CHECK (status IN ('active', 'disabled')),
    join_policy TEXT NOT NULL DEFAULT 'approval' CHECK (join_policy IN ('approval', 'open', 'join_code', 'closed')),
    join_code_hash BYTEA,
    inherit_default_quota_on_open_join BOOLEAN NOT NULL DEFAULT FALSE,
    default_quota_5h NUMERIC(20,8) DEFAULT NULL CHECK (default_quota_5h IS NULL OR (default_quota_5h >= 0 AND default_quota_5h <= 10000000)),
    default_quota_1d NUMERIC(20,8) DEFAULT NULL CHECK (default_quota_1d IS NULL OR (default_quota_1d >= 0 AND default_quota_1d <= 10000000)),
    default_quota_7d NUMERIC(20,8) DEFAULT 0 CHECK (default_quota_7d IS NULL OR (default_quota_7d >= 0 AND default_quota_7d <= 10000000)),
    default_quota_total NUMERIC(20,8) DEFAULT NULL CHECK (default_quota_total IS NULL OR (default_quota_total >= 0 AND default_quota_total <= 10000000)),
    default_concurrency INT NOT NULL DEFAULT 5 CHECK (default_concurrency >= 1 AND default_concurrency <= 1000),
    default_rpm_limit INT DEFAULT NULL CHECK (default_rpm_limit IS NULL OR default_rpm_limit >= 0),
    default_group_id BIGINT REFERENCES groups(id) ON DELETE SET NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    deleted_at TIMESTAMPTZ
);

CREATE UNIQUE INDEX IF NOT EXISTS idx_teams_name_active
    ON teams (name) WHERE deleted_at IS NULL;
CREATE UNIQUE INDEX IF NOT EXISTS idx_teams_slug_active
    ON teams (slug) WHERE deleted_at IS NULL;

-- 3. Team <-> Group M:N bindings
CREATE TABLE IF NOT EXISTS team_groups (
    team_id BIGINT NOT NULL REFERENCES teams(id) ON DELETE CASCADE,
    group_id BIGINT NOT NULL REFERENCES groups(id) ON DELETE CASCADE,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (team_id, group_id)
);

-- 4. Users (Zero real money; strict ASCII email + unconditional full-table UNIQUE(email))
CREATE TABLE IF NOT EXISTS users (
    id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    email TEXT NOT NULL UNIQUE,
    username TEXT NOT NULL,
    password_hash TEXT NOT NULL,
    role TEXT NOT NULL DEFAULT 'member' CHECK (role IN ('admin', 'member')),
    status TEXT NOT NULL DEFAULT 'pending_team' CHECK (status IN ('active', 'pending_team', 'disabled')),
    quota_limit_5h NUMERIC(20,8) DEFAULT NULL CHECK (quota_limit_5h IS NULL OR (quota_limit_5h >= 0 AND quota_limit_5h <= 10000000)),
    quota_limit_1d NUMERIC(20,8) DEFAULT NULL CHECK (quota_limit_1d IS NULL OR (quota_limit_1d >= 0 AND quota_limit_1d <= 10000000)),
    quota_limit_7d NUMERIC(20,8) DEFAULT 0 CHECK (quota_limit_7d IS NULL OR (quota_limit_7d >= 0 AND quota_limit_7d <= 10000000)),
    quota_limit_total NUMERIC(20,8) DEFAULT NULL CHECK (quota_limit_total IS NULL OR (quota_limit_total >= 0 AND quota_limit_total <= 10000000)),
    usage_5h NUMERIC(20,8) NOT NULL DEFAULT 0,
    usage_1d NUMERIC(20,8) NOT NULL DEFAULT 0,
    usage_7d NUMERIC(20,8) NOT NULL DEFAULT 0,
    usage_total NUMERIC(20,8) NOT NULL DEFAULT 0,
    window_5h_start TIMESTAMPTZ,
    window_1d_start TIMESTAMPTZ,
    window_7d_start TIMESTAMPTZ,
    quota_reset_at TIMESTAMPTZ NOT NULL DEFAULT '-infinity',
    concurrency_limit INT NOT NULL DEFAULT 5 CHECK (concurrency_limit >= 1 AND concurrency_limit <= 1000),
    rpm_limit INT DEFAULT NULL CHECK (rpm_limit IS NULL OR rpm_limit >= 0),
    totp_secret_encrypted TEXT,
    totp_enabled BOOLEAN NOT NULL DEFAULT FALSE,
    notes TEXT NOT NULL DEFAULT '',
    last_login_at TIMESTAMPTZ,
    last_active_at TIMESTAMPTZ,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    deleted_at TIMESTAMPTZ,
    CONSTRAINT users_strict_ascii_email CHECK (
        email = lower(email)
        AND email NOT LIKE '%..%'
        AND email ~ '^[a-z0-9](?:[a-z0-9._-]{0,62}[a-z0-9])?@[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?(?:\.[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?)+$'
    )
);

-- 5. Email Verifications (OTP for registration / password reset)
CREATE TABLE IF NOT EXISTS email_verifications (
    id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    email TEXT NOT NULL,
    purpose TEXT NOT NULL CHECK (purpose IN ('register', 'reset_password')),
    code_hash BYTEA NOT NULL,
    attempts INT NOT NULL DEFAULT 0,
    max_attempts INT NOT NULL DEFAULT 5,
    expires_at TIMESTAMPTZ NOT NULL,
    consumed_at TIMESTAMPTZ,
    request_ip TEXT,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX IF NOT EXISTS idx_email_verifications_lookup
    ON email_verifications (email, purpose, created_at DESC);

-- 6. Team Members & Team Lead (TL) Assignments
CREATE TABLE IF NOT EXISTS team_members (
    team_id BIGINT NOT NULL REFERENCES teams(id) ON DELETE CASCADE,
    user_id BIGINT NOT NULL UNIQUE REFERENCES users(id) ON DELETE CASCADE,
    team_role TEXT NOT NULL DEFAULT 'member' CHECK (team_role IN ('member', 'tl')),
    join_status TEXT NOT NULL DEFAULT 'active' CHECK (join_status IN ('active', 'pending')),
    joined_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (team_id, user_id)
);

CREATE INDEX IF NOT EXISTS idx_team_members_team_role
    ON team_members (team_id, team_role, join_status);

-- 7. Static Proxies / IPs
CREATE TABLE IF NOT EXISTS proxies (
    id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    name TEXT NOT NULL,
    protocol TEXT NOT NULL DEFAULT 'http' CHECK (protocol IN ('http', 'https', 'socks5', 'socks5h')),
    host TEXT NOT NULL,
    port INT NOT NULL CHECK (port >= 1 AND port <= 65535),
    username TEXT,
    password_encrypted TEXT,
    status TEXT NOT NULL DEFAULT 'active' CHECK (status IN ('active', 'disabled', 'expired')),
    expires_at TIMESTAMPTZ,
    expiry_warn_days INT NOT NULL DEFAULT 7,
    fallback_mode TEXT NOT NULL DEFAULT 'none' CHECK (fallback_mode IN ('none', 'proxy', 'direct')),
    backup_proxy_id BIGINT REFERENCES proxies(id) ON DELETE SET NULL,
    last_exit_ip TEXT,
    last_geo TEXT,
    last_latency_ms INT,
    last_quality_grade TEXT,
    last_quality_score INT,
    last_checked_at TIMESTAMPTZ,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    deleted_at TIMESTAMPTZ
);

-- 8. Pure OpenAI Upstream Accounts
CREATE TABLE IF NOT EXISTS accounts (
    id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    name TEXT NOT NULL,
    notes TEXT NOT NULL DEFAULT '',
    auth_type TEXT NOT NULL DEFAULT 'oauth' CHECK (auth_type IN ('oauth', 'apikey', 'codex_pat', 'setup_token')),
    status TEXT NOT NULL DEFAULT 'active' CHECK (status IN ('active', 'disabled', 'error', 'expired')),
    error_message TEXT,
    credentials_encrypted TEXT NOT NULL,
    extra JSONB NOT NULL DEFAULT '{}'::jsonb,
    proxy_id BIGINT REFERENCES proxies(id) ON DELETE SET NULL,
    priority INT NOT NULL DEFAULT 2,
    concurrency INT NOT NULL DEFAULT 6 CHECK (concurrency >= 1 AND concurrency <= 500),
    load_factor NUMERIC(10,4) NOT NULL DEFAULT 1.0000,
    rate_multiplier NUMERIC(10,4) NOT NULL DEFAULT 1.0000,
    schedulable BOOLEAN NOT NULL DEFAULT TRUE,
    expires_at TIMESTAMPTZ,
    auto_pause_on_expired BOOLEAN NOT NULL DEFAULT TRUE,
    rate_limited_at TIMESTAMPTZ,
    rate_limit_reset_at TIMESTAMPTZ,
    overload_until TIMESTAMPTZ,
    temp_unschedulable_until TIMESTAMPTZ,
    temp_unschedulable_reason TEXT,
    parent_account_id BIGINT REFERENCES accounts(id) ON DELETE CASCADE,
    quota_dimension TEXT NOT NULL DEFAULT 'global' CHECK (quota_dimension IN ('global', 'spark')),
    last_used_at TIMESTAMPTZ,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    deleted_at TIMESTAMPTZ
);

CREATE INDEX IF NOT EXISTS idx_accounts_active_sched
    ON accounts (status, schedulable, priority) WHERE deleted_at IS NULL;
CREATE INDEX IF NOT EXISTS idx_accounts_proxy_id
    ON accounts (proxy_id) WHERE deleted_at IS NULL;

-- 9. Account <-> Group M:N bindings
CREATE TABLE IF NOT EXISTS account_groups (
    account_id BIGINT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    group_id BIGINT NOT NULL REFERENCES groups(id) ON DELETE CASCADE,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (account_id, group_id)
);

CREATE INDEX IF NOT EXISTS idx_account_groups_group
    ON account_groups (group_id);

-- 10. User API Keys (irreversible SHA-256 key_hash; optional sub-limits + quota_reset_at fence)
CREATE TABLE IF NOT EXISTS api_keys (
    id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    user_id BIGINT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    group_id BIGINT NOT NULL REFERENCES groups(id) ON DELETE RESTRICT,
    name TEXT NOT NULL,
    key_hash BYTEA NOT NULL UNIQUE,
    key_prefix TEXT NOT NULL,
    key_last4 TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'active' CHECK (status IN ('active', 'disabled', 'expired', 'quota_exhausted')),
    quota_limit NUMERIC(20,8) DEFAULT NULL CHECK (quota_limit IS NULL OR (quota_limit >= 0 AND quota_limit <= 10000000)),
    quota_used NUMERIC(20,8) NOT NULL DEFAULT 0,
    rate_limit_5h NUMERIC(20,8) DEFAULT NULL CHECK (rate_limit_5h IS NULL OR (rate_limit_5h >= 0 AND rate_limit_5h <= 10000000)),
    rate_limit_1d NUMERIC(20,8) DEFAULT NULL CHECK (rate_limit_1d IS NULL OR (rate_limit_1d >= 0 AND rate_limit_1d <= 10000000)),
    rate_limit_7d NUMERIC(20,8) DEFAULT NULL CHECK (rate_limit_7d IS NULL OR (rate_limit_7d >= 0 AND rate_limit_7d <= 10000000)),
    usage_5h NUMERIC(20,8) NOT NULL DEFAULT 0,
    usage_1d NUMERIC(20,8) NOT NULL DEFAULT 0,
    usage_7d NUMERIC(20,8) NOT NULL DEFAULT 0,
    window_5h_start TIMESTAMPTZ,
    window_1d_start TIMESTAMPTZ,
    window_7d_start TIMESTAMPTZ,
    quota_reset_at TIMESTAMPTZ NOT NULL DEFAULT '-infinity',
    expires_at TIMESTAMPTZ,
    ip_whitelist JSONB NOT NULL DEFAULT '[]'::jsonb,
    ip_blacklist JSONB NOT NULL DEFAULT '[]'::jsonb,
    last_used_at TIMESTAMPTZ,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    deleted_at TIMESTAMPTZ
);

CREATE INDEX IF NOT EXISTS idx_api_keys_user_id ON api_keys (user_id) WHERE deleted_at IS NULL;
CREATE INDEX IF NOT EXISTS idx_api_keys_group_id ON api_keys (group_id) WHERE deleted_at IS NULL;

-- 11. Usage Logs (Monthly Range Partitioned; UUIDv7 PK for partition pruning; immutable team_id snapshot)
CREATE TABLE IF NOT EXISTS usage_logs (
    id UUID NOT NULL DEFAULT uuidv7(),
    request_id TEXT NOT NULL,
    upstream_request_id TEXT,
    session_id TEXT,
    user_id BIGINT NOT NULL,
    team_id BIGINT,
    api_key_id BIGINT NOT NULL,
    account_id BIGINT NOT NULL,
    group_id BIGINT NOT NULL,
    model TEXT NOT NULL,
    requested_model TEXT NOT NULL,
    upstream_model TEXT NOT NULL,
    inbound_endpoint TEXT NOT NULL,
    upstream_endpoint TEXT NOT NULL,
    stream BOOLEAN NOT NULL DEFAULT FALSE,
    openai_ws_mode TEXT,
    service_tier TEXT,
    reasoning_effort TEXT,
    input_tokens BIGINT NOT NULL DEFAULT 0,
    output_tokens BIGINT NOT NULL DEFAULT 0,
    cache_read_tokens BIGINT NOT NULL DEFAULT 0,
    cache_creation_tokens BIGINT NOT NULL DEFAULT 0,
    total_tokens BIGINT GENERATED ALWAYS AS (input_tokens + output_tokens + cache_read_tokens + cache_creation_tokens) STORED,
    input_cost NUMERIC(20,8) NOT NULL DEFAULT 0,
    output_cost NUMERIC(20,8) NOT NULL DEFAULT 0,
    cache_read_cost NUMERIC(20,8) NOT NULL DEFAULT 0,
    cache_creation_cost NUMERIC(20,8) NOT NULL DEFAULT 0,
    total_cost NUMERIC(20,8) NOT NULL DEFAULT 0,
    actual_cost NUMERIC(20,8) NOT NULL DEFAULT 0,
    account_cost NUMERIC(20,8) NOT NULL DEFAULT 0,
    rate_multiplier NUMERIC(10,4) NOT NULL DEFAULT 1.0000,
    long_context_applied BOOLEAN NOT NULL DEFAULT FALSE,
    duration_ms INT NOT NULL DEFAULT 0,
    first_token_ms INT,
    user_agent TEXT,
    ip_address TEXT,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (id, created_at)
) PARTITION BY RANGE (created_at);

CREATE INDEX IF NOT EXISTS idx_usage_logs_user_created ON usage_logs (user_id, created_at DESC);
CREATE INDEX IF NOT EXISTS idx_usage_logs_team_created ON usage_logs (team_id, created_at DESC);
CREATE INDEX IF NOT EXISTS idx_usage_logs_key_created ON usage_logs (api_key_id, created_at DESC);
CREATE INDEX IF NOT EXISTS idx_usage_logs_account_created ON usage_logs (account_id, created_at DESC);
CREATE INDEX IF NOT EXISTS idx_usage_logs_model_created ON usage_logs (model, created_at DESC);

CREATE TABLE IF NOT EXISTS usage_logs_default PARTITION OF usage_logs DEFAULT;

-- 12. Billing Idempotency Dedup Narrow Table (PK order matches batch insert sort order)
CREATE TABLE IF NOT EXISTS usage_billing_dedup (
    api_key_id BIGINT NOT NULL,
    request_id TEXT NOT NULL,
    settled_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (api_key_id, request_id)
);

CREATE INDEX IF NOT EXISTS idx_usage_billing_dedup_settled ON usage_billing_dedup (settled_at);

-- 13. Hourly Usage Rollups (immutable team_id snapshot, powers sub-5ms charts & pulse matrix)
CREATE TABLE IF NOT EXISTS usage_rollups_hourly (
    hour_bucket TIMESTAMPTZ NOT NULL,
    team_id BIGINT NOT NULL DEFAULT 0,
    group_id BIGINT NOT NULL,
    model TEXT NOT NULL,
    request_count BIGINT NOT NULL DEFAULT 0,
    error_count BIGINT NOT NULL DEFAULT 0,
    input_tokens BIGINT NOT NULL DEFAULT 0,
    output_tokens BIGINT NOT NULL DEFAULT 0,
    cache_read_tokens BIGINT NOT NULL DEFAULT 0,
    cache_creation_tokens BIGINT NOT NULL DEFAULT 0,
    total_cost NUMERIC(20,8) NOT NULL DEFAULT 0,
    actual_cost NUMERIC(20,8) NOT NULL DEFAULT 0,
    ttft_sum_ms BIGINT NOT NULL DEFAULT 0,
    ttft_count BIGINT NOT NULL DEFAULT 0,
    duration_sum_ms BIGINT NOT NULL DEFAULT 0,
    PRIMARY KEY (hour_bucket, team_id, group_id, model)
);

CREATE INDEX IF NOT EXISTS idx_usage_rollups_hourly_model ON usage_rollups_hourly (model, hour_bucket DESC);

-- 14. Operational Error Logs (Monthly Range Partitioned; UUIDv7 PK; indexed by api_key_id & team_id)
CREATE TABLE IF NOT EXISTS ops_error_logs (
    id UUID NOT NULL DEFAULT uuidv7(),
    request_id TEXT NOT NULL,
    user_id BIGINT,
    team_id BIGINT,
    api_key_id BIGINT,
    group_id BIGINT,
    account_id BIGINT,
    proxy_id BIGINT,
    model TEXT,
    endpoint TEXT NOT NULL,
    status_code INT NOT NULL,
    upstream_status_code INT,
    error_phase TEXT NOT NULL,
    error_category TEXT NOT NULL,
    user_safe_category TEXT NOT NULL,
    user_safe_message TEXT NOT NULL,
    internal_message TEXT NOT NULL,
    duration_ms INT NOT NULL DEFAULT 0,
    client_ip TEXT,
    user_agent TEXT,
    cf_ray TEXT,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (id, created_at)
) PARTITION BY RANGE (created_at);

CREATE INDEX IF NOT EXISTS idx_ops_error_logs_key_created ON ops_error_logs (api_key_id, created_at DESC);
CREATE INDEX IF NOT EXISTS idx_ops_error_logs_team_created ON ops_error_logs (team_id, created_at DESC);
CREATE INDEX IF NOT EXISTS idx_ops_error_logs_user_created ON ops_error_logs (user_id, created_at DESC);
CREATE INDEX IF NOT EXISTS idx_ops_error_logs_model_created ON ops_error_logs (model, created_at DESC);

CREATE TABLE IF NOT EXISTS ops_error_logs_default PARTITION OF ops_error_logs DEFAULT;

-- 15. Model Pricing Overrides, Runtime Settings (Single Source of Truth), Audit Logs & Security Secrets
CREATE TABLE IF NOT EXISTS model_pricing (
    model TEXT PRIMARY KEY,
    input_cost_per_token NUMERIC(20,12) NOT NULL DEFAULT 0,
    output_cost_per_token NUMERIC(20,12) NOT NULL DEFAULT 0,
    cache_read_cost_per_token NUMERIC(20,12) NOT NULL DEFAULT 0,
    cache_creation_cost_per_token NUMERIC(20,12) NOT NULL DEFAULT 0,
    long_context_threshold BIGINT,
    long_context_input_multiplier NUMERIC(10,4) NOT NULL DEFAULT 2.0,
    long_context_output_multiplier NUMERIC(10,4) NOT NULL DEFAULT 1.5,
    priority_multiplier NUMERIC(10,4) NOT NULL DEFAULT 2.0,
    ultrafast_multiplier NUMERIC(10,4) NOT NULL DEFAULT 2.0,
    flex_multiplier NUMERIC(10,4) NOT NULL DEFAULT 0.5,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE IF NOT EXISTS settings (
    key TEXT PRIMARY KEY,
    value JSONB NOT NULL,
    updated_by BIGINT REFERENCES users(id) ON DELETE SET NULL,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE IF NOT EXISTS audit_logs (
    id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    actor_user_id BIGINT REFERENCES users(id) ON DELETE SET NULL,
    actor_email TEXT NOT NULL,
    action TEXT NOT NULL,
    target_type TEXT NOT NULL,
    target_id TEXT,
    detail JSONB NOT NULL DEFAULT '{}'::jsonb,
    client_ip TEXT,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX IF NOT EXISTS idx_audit_logs_created ON audit_logs (created_at DESC);

CREATE TABLE IF NOT EXISTS security_secrets (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- Helper function to pre-create monthly partitions safely ahead of time
CREATE OR REPLACE FUNCTION ensure_monthly_partitions(months_ahead INT DEFAULT 2)
RETURNS VOID LANGUAGE plpgsql AS $$
DECLARE
    m INT;
    start_ts TIMESTAMPTZ;
    end_ts TIMESTAMPTZ;
    suffix TEXT;
    usage_part TEXT;
    err_part TEXT;
BEGIN
    SET LOCAL lock_timeout = '2s';
    FOR m IN 0..GREATEST(months_ahead, 0) LOOP
        start_ts := date_trunc('month', now() AT TIME ZONE 'UTC') AT TIME ZONE 'UTC' + (m || ' months')::interval;
        end_ts := start_ts + interval '1 month';
        suffix := to_char(start_ts AT TIME ZONE 'UTC', 'YYYY_MM');
        usage_part := 'usage_logs_' || suffix;
        err_part := 'ops_error_logs_' || suffix;

        IF to_regclass(usage_part) IS NULL THEN
            EXECUTE format(
                'CREATE TABLE IF NOT EXISTS %I PARTITION OF usage_logs FOR VALUES FROM (%L) TO (%L)',
                usage_part, start_ts, end_ts
            );
        END IF;

        IF to_regclass(err_part) IS NULL THEN
            EXECUTE format(
                'CREATE TABLE IF NOT EXISTS %I PARTITION OF ops_error_logs FOR VALUES FROM (%L) TO (%L)',
                err_part, start_ts, end_ts
            );
        END IF;
    END LOOP;
END;
$$;

SELECT ensure_monthly_partitions(2);
