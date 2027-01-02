use apicloud_core::config::RuntimeSettings;
use apicloud_core::crypto::decrypt_secret;
use apicloud_core::domain::{
    AccountAuthType, AccountSnapshot, ApiKeyAuthSnapshot, CodexModelsManifestConfig, GroupSnapshot,
    ModelAllowlist, ProxySnapshot, SystemRole,
};
use apicloud_core::error::{AppError, AppResult};
use apicloud_core::pricing::ModelPriceCard;
use apicloud_core::validation::{decimal_usd_to_micros, optional_limit_to_redis_micros};
use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use sqlx::{PgPool, Row};
use std::collections::HashMap;
use tracing::error;

/// Authoritative PG quota row used to hydrate Redis on CACHE_MISS.
#[derive(Debug, Clone)]
pub struct QuotaDbState {
    pub limit_5h: i64,
    pub limit_1d: i64,
    pub limit_7d: i64,
    pub limit_total: i64,
    pub usage_5h: i64,
    pub usage_1d: i64,
    pub usage_7d: i64,
    pub usage_total: i64,
    pub win_5h: i64,
    pub win_1d: i64,
    pub win_7d: i64,
    pub reset_at: i64,
}

pub async fn load_runtime_settings(pool: &PgPool) -> AppResult<RuntimeSettings> {
    let row: Option<(serde_json::Value,)> =
        sqlx::query_as("SELECT value FROM settings WHERE key = 'runtime_settings'")
            .fetch_optional(pool)
            .await
            .map_err(|e| AppError::Database(e.to_string()))?;

    let mut parsed = match row {
        Some((val,)) => match serde_json::from_value(val) {
            Ok(p) => p,
            Err(e) => {
                error!(error = %e, "Failed to deserialize runtime_settings from DB; falling back to safe defaults");
                RuntimeSettings::default()
            }
        },
        None => RuntimeSettings::default(),
    };
    // R2-252 / R2-125: Always clamp settings loaded from DB JSON
    parsed.sanitize_clamped();
    Ok(parsed)
}

pub async fn save_runtime_settings(
    pool: &PgPool,
    settings: &RuntimeSettings,
    updated_by: Option<i64>,
) -> AppResult<()> {
    let val = serde_json::to_value(settings)
        .map_err(|e| AppError::Internal(anyhow::anyhow!("Serialize settings: {e}")))?;
    sqlx::query(
        r#"
        INSERT INTO settings (key, value, updated_by, updated_at)
        VALUES ('runtime_settings', $1, $2, now())
        ON CONFLICT (key) DO UPDATE SET
            value = EXCLUDED.value,
            updated_by = EXCLUDED.updated_by,
            updated_at = now()
        "#,
    )
    .bind(val)
    .bind(updated_by)
    .execute(pool)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;
    Ok(())
}

pub async fn load_or_create_secret(pool: &PgPool, key: &str, generated: &str) -> AppResult<String> {
    let row: Option<(String,)> =
        sqlx::query_as("SELECT value FROM security_secrets WHERE key = $1")
            .bind(key)
            .fetch_optional(pool)
            .await
            .map_err(|e| AppError::Database(e.to_string()))?;
    if let Some((v,)) = row {
        return Ok(v);
    }
    sqlx::query(
        "INSERT INTO security_secrets (key, value) VALUES ($1, $2) ON CONFLICT (key) DO NOTHING",
    )
    .bind(key)
    .bind(generated)
    .execute(pool)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;
    let (v,): (String,) = sqlx::query_as("SELECT value FROM security_secrets WHERE key = $1")
        .bind(key)
        .fetch_one(pool)
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;
    Ok(v)
}

#[allow(clippy::too_many_arguments)]
pub async fn record_audit_log(
    pool: &PgPool,
    actor_user_id: Option<i64>,
    actor_email: &str,
    action: &str,
    target_type: &str,
    target_id: Option<&str>,
    detail: serde_json::Value,
    client_ip: Option<&str>,
) -> AppResult<()> {
    sqlx::query(
        r#"
        INSERT INTO audit_logs (actor_user_id, actor_email, action, target_type, target_id, detail, client_ip)
        VALUES ($1, $2, $3, $4, $5, $6, $7)
        "#,
    )
    .bind(actor_user_id)
    .bind(actor_email)
    .bind(action)
    .bind(target_type)
    .bind(target_id)
    .bind(detail)
    .bind(client_ip)
    .execute(pool)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;
    Ok(())
}

pub async fn load_model_pricing_overrides(pool: &PgPool) -> AppResult<Vec<ModelPriceCard>> {
    let rows = sqlx::query(
        r#"
        SELECT model, input_cost_per_token, output_cost_per_token,
               cache_read_cost_per_token, cache_creation_cost_per_token,
               long_context_threshold, long_context_input_multiplier,
               long_context_output_multiplier, priority_multiplier,
               ultrafast_multiplier, flex_multiplier
        FROM model_pricing
        "#,
    )
    .fetch_all(pool)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;

    let mut out = Vec::with_capacity(rows.len());
    for r in rows {
        out.push(ModelPriceCard {
            model: r.get("model"),
            input_cost_per_token: r.get("input_cost_per_token"),
            output_cost_per_token: r.get("output_cost_per_token"),
            cache_read_cost_per_token: r.get("cache_read_cost_per_token"),
            cache_creation_cost_per_token: r.get("cache_creation_cost_per_token"),
            long_context_threshold: r.get("long_context_threshold"),
            long_context_input_multiplier: r.get("long_context_input_multiplier"),
            long_context_output_multiplier: r.get("long_context_output_multiplier"),
            priority_multiplier: r.get("priority_multiplier"),
            ultrafast_multiplier: r.get("ultrafast_multiplier"),
            flex_multiplier: r.get("flex_multiplier"),
            max_input_tokens: None,
            max_output_tokens: None,
        });
    }
    Ok(out)
}

pub async fn load_api_key_auth_by_hash(
    pool: &PgPool,
    key_hash: &[u8; 32],
) -> AppResult<Option<ApiKeyAuthSnapshot>> {
    let row = sqlx::query(
        r#"
        SELECT
            k.id AS api_key_id, k.key_prefix, k.key_last4, k.name AS key_name,
            k.status AS key_status, k.expires_at AS key_expires_at,
            k.quota_limit AS key_quota_limit, k.rate_limit_5h AS key_rate_limit_5h,
            k.rate_limit_1d AS key_rate_limit_1d, k.rate_limit_7d AS key_rate_limit_7d,
            k.ip_whitelist, k.ip_blacklist,
            u.id AS user_id, u.email AS user_email, u.role AS user_role, u.status AS user_status,
            u.concurrency_limit AS user_concurrency_limit, u.rpm_limit AS user_rpm_limit,
            u.quota_limit_5h AS user_quota_limit_5h, u.quota_limit_1d AS user_quota_limit_1d,
            u.quota_limit_7d AS user_quota_limit_7d, u.quota_limit_total AS user_quota_limit_total,
            CASE
                WHEN t.id IS NOT NULL AND (
                    EXISTS (SELECT 1 FROM team_groups tg WHERE tg.team_id = t.id AND tg.group_id = k.group_id)
                    OR (t.default_group_id IS NOT NULL AND t.default_group_id = k.group_id)
                ) THEN t.id
                WHEN u.role = 'admin' THEN NULL
                ELSE t.id
            END AS team_id,
            COALESCE(
                u.role = 'admin'
                OR tm.team_id IS NULL
                OR (t.id IS NOT NULL AND t.status = 'active'),
                FALSE
            ) AS team_active,
            COALESCE(
                u.role = 'admin'
                OR (
                    t.id IS NOT NULL
                    AND t.status = 'active'
                    AND (
                        EXISTS (SELECT 1 FROM team_groups tg WHERE tg.team_id = t.id AND tg.group_id = k.group_id)
                        OR (t.default_group_id IS NOT NULL AND t.default_group_id = k.group_id)
                    )
                ),
                FALSE
            ) AS group_permitted_for_team,
            g.id AS group_id, g.name AS group_name, g.status AS group_status,
            g.rate_multiplier, g.peak_rate_enabled, g.peak_start, g.peak_end, g.peak_rate_multiplier,
            g.rpm_limit AS group_rpm_limit, g.long_context_pricing_enabled,
            g.model_allowlist, g.codex_models_manifest_config, g.model_pricing_overrides,
            g.allow_image_generation, g.image_price_1k, g.image_price_2k, g.image_price_4k,
            g.allow_alpha_search, g.web_search_price_per_call,
            g.allow_messages_dispatch, g.messages_dispatch_model_config,
            g.force_openai_fast, g.force_openai_ultrafast, g.free_openai_fast,
            g.max_reasoning_effort, g.max_reasoning_effort_over_limit, g.reasoning_effort_mappings,
            g.require_oauth_only, g.policy_rev
        FROM api_keys k
        JOIN users u ON u.id = k.user_id AND u.deleted_at IS NULL
        JOIN groups g ON g.id = k.group_id AND g.deleted_at IS NULL
        LEFT JOIN team_members tm ON tm.user_id = u.id AND tm.join_status = 'active'
        LEFT JOIN teams t ON t.id = tm.team_id AND t.deleted_at IS NULL
        WHERE k.key_hash = $1 AND k.deleted_at IS NULL
        "#,
    )
    .bind(key_hash.as_slice())
    .fetch_optional(pool)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;

    let Some(r) = row else {
        return Ok(None);
    };

    let api_key_id: i64 = r.get("api_key_id");
    // Fail-closed on corrupted IP ACL JSON (F-019 / DB-04) so malformed rows can never bypass IP allowlists.
    let raw_whitelist: serde_json::Value = r.get("ip_whitelist");
    let ip_whitelist: Vec<String> = serde_json::from_value(raw_whitelist).map_err(|e| {
        error!(api_key_id, error = %e, "Corrupted api_keys.ip_whitelist JSON; failing closed");
        AppError::forbidden(
            "CORRUPTED_IP_ACL",
            "API key IP allowlist configuration is invalid",
        )
    })?;
    let raw_blacklist: serde_json::Value = r.get("ip_blacklist");
    let ip_blacklist: Vec<String> = serde_json::from_value(raw_blacklist).map_err(|e| {
        error!(api_key_id, error = %e, "Corrupted api_keys.ip_blacklist JSON; failing closed");
        AppError::forbidden(
            "CORRUPTED_IP_ACL",
            "API key IP blocklist configuration is invalid",
        )
    })?;
    let model_allowlist: ModelAllowlist = match serde_json::from_value(r.get("model_allowlist")) {
        Ok(v) => v,
        Err(e) => {
            // Fail closed on corrupted group model_allowlist JSON (CR-B-05).
            error!(api_key_id, error = %e, "Corrupted group model_allowlist JSON; failing closed");
            ModelAllowlist {
                enabled: true,
                models: Vec::new(),
            }
        }
    };
    let codex_manifest: CodexModelsManifestConfig =
        match serde_json::from_value(r.get("codex_models_manifest_config")) {
            Ok(v) => v,
            Err(e) => {
                error!(api_key_id, error = %e, "Corrupted group codex_models_manifest_config JSON; falling back to default");
                CodexModelsManifestConfig::default()
            }
        };

    let group = GroupSnapshot {
        id: r.get("group_id"),
        name: r.get("group_name"),
        status: r.get("group_status"),
        rate_multiplier: r.get("rate_multiplier"),
        peak_rate_enabled: r.get("peak_rate_enabled"),
        peak_start: r.get("peak_start"),
        peak_end: r.get("peak_end"),
        peak_rate_multiplier: r.get("peak_rate_multiplier"),
        rpm_limit: r.get("group_rpm_limit"),
        long_context_pricing_enabled: r.get("long_context_pricing_enabled"),
        model_allowlist,
        codex_models_manifest_config: codex_manifest,
        model_pricing_overrides: r.get("model_pricing_overrides"),
        allow_image_generation: r.get("allow_image_generation"),
        image_price_1k: r.get("image_price_1k"),
        image_price_2k: r.get("image_price_2k"),
        image_price_4k: r.get("image_price_4k"),
        allow_alpha_search: r.get("allow_alpha_search"),
        web_search_price_per_call: r.get("web_search_price_per_call"),
        allow_messages_dispatch: r.get("allow_messages_dispatch"),
        messages_dispatch_model_config: r.get("messages_dispatch_model_config"),
        force_openai_fast: r.get("force_openai_fast"),
        force_openai_ultrafast: r.get("force_openai_ultrafast"),
        free_openai_fast: r.get("free_openai_fast"),
        max_reasoning_effort: r.get("max_reasoning_effort"),
        max_reasoning_effort_over_limit: r.get("max_reasoning_effort_over_limit"),
        reasoning_effort_mappings: r.get("reasoning_effort_mappings"),
        require_oauth_only: r.get("require_oauth_only"),
        policy_rev: r.get("policy_rev"),
    };

    let user_role_str: String = r.get("user_role");
    Ok(Some(ApiKeyAuthSnapshot {
        api_key_id: r.get("api_key_id"),
        key_prefix: r.get("key_prefix"),
        key_last4: r.get("key_last4"),
        key_name: r.get("key_name"),
        key_status: r.get("key_status"),
        key_expires_at: r.get("key_expires_at"),
        key_quota_limit: r.get("key_quota_limit"),
        key_rate_limit_5h: r.get("key_rate_limit_5h"),
        key_rate_limit_1d: r.get("key_rate_limit_1d"),
        key_rate_limit_7d: r.get("key_rate_limit_7d"),
        ip_whitelist,
        ip_blacklist,
        user_id: r.get("user_id"),
        user_email: r.get("user_email"),
        user_role: SystemRole::from_db(&user_role_str),
        user_status: r.get("user_status"),
        user_concurrency_limit: r.get("user_concurrency_limit"),
        user_rpm_limit: r.get("user_rpm_limit"),
        user_quota_limit_5h: r.get("user_quota_limit_5h"),
        user_quota_limit_1d: r.get("user_quota_limit_1d"),
        user_quota_limit_7d: r.get("user_quota_limit_7d"),
        user_quota_limit_total: r.get("user_quota_limit_total"),
        team_id: r.get("team_id"),
        team_active: r.get("team_active"),
        group_permitted_for_team: r.get("group_permitted_for_team"),
        group,
    }))
}

pub async fn load_user_quota_state(pool: &PgPool, user_id: i64) -> AppResult<QuotaDbState> {
    let Some(r) = sqlx::query(
        r#"
        SELECT quota_limit_5h, quota_limit_1d, quota_limit_7d, quota_limit_total,
               usage_5h, usage_1d, usage_7d, usage_total,
               window_5h_start, window_1d_start, window_7d_start,
               CASE
                   WHEN quota_reset_at IS NULL
                     OR quota_reset_at = '-infinity'::timestamptz
                     OR quota_reset_at = 'infinity'::timestamptz
                   THEN 0::bigint
                   ELSE GREATEST(0, FLOOR(EXTRACT(EPOCH FROM quota_reset_at))::bigint)
               END AS reset_at_epoch
        FROM users WHERE id = $1 AND deleted_at IS NULL
        "#,
    )
    .bind(user_id)
    .fetch_optional(pool)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?
    else {
        return Err(AppError::unauthorized("USER_NOT_FOUND", "User account no longer exists"));
    };

    let w5: Option<DateTime<Utc>> = r.get("window_5h_start");
    let w1: Option<DateTime<Utc>> = r.get("window_1d_start");
    let w7: Option<DateTime<Utc>> = r.get("window_7d_start");
    Ok(QuotaDbState {
        limit_5h: optional_limit_to_redis_micros(r.get("quota_limit_5h"))?,
        limit_1d: optional_limit_to_redis_micros(r.get("quota_limit_1d"))?,
        limit_7d: optional_limit_to_redis_micros(r.get("quota_limit_7d"))?,
        limit_total: optional_limit_to_redis_micros(r.get("quota_limit_total"))?,
        usage_5h: decimal_usd_to_micros(r.get::<Decimal, _>("usage_5h"))?,
        usage_1d: decimal_usd_to_micros(r.get::<Decimal, _>("usage_1d"))?,
        usage_7d: decimal_usd_to_micros(r.get::<Decimal, _>("usage_7d"))?,
        usage_total: decimal_usd_to_micros(r.get::<Decimal, _>("usage_total"))?,
        win_5h: w5.map(|t| t.timestamp()).unwrap_or(0),
        win_1d: w1.map(|t| t.timestamp()).unwrap_or(0),
        win_7d: w7.map(|t| t.timestamp()).unwrap_or(0),
        reset_at: r.get::<i64, _>("reset_at_epoch"),
    })
}

pub async fn load_api_key_quota_state(pool: &PgPool, api_key_id: i64) -> AppResult<QuotaDbState> {
    let Some(r) = sqlx::query(
        r#"
        SELECT k.rate_limit_5h, k.rate_limit_1d, k.rate_limit_7d, k.quota_limit,
               k.usage_5h, k.usage_1d, k.usage_7d, k.quota_used,
               k.window_5h_start, k.window_1d_start, k.window_7d_start,
               CASE
                   WHEN k.quota_reset_at IS NULL
                     OR k.quota_reset_at = '-infinity'::timestamptz
                     OR k.quota_reset_at = 'infinity'::timestamptz
                   THEN 0::bigint
                   ELSE GREATEST(0, FLOOR(EXTRACT(EPOCH FROM k.quota_reset_at))::bigint)
               END AS reset_at_epoch
        FROM api_keys k
        JOIN users u ON u.id = k.user_id AND u.deleted_at IS NULL
        WHERE k.id = $1 AND k.deleted_at IS NULL
        "#,
    )
    .bind(api_key_id)
    .fetch_optional(pool)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?
    else {
        return Err(AppError::unauthorized("INVALID_API_KEY", "API key no longer exists"));
    };

    let w5: Option<DateTime<Utc>> = r.get("window_5h_start");
    let w1: Option<DateTime<Utc>> = r.get("window_1d_start");
    let w7: Option<DateTime<Utc>> = r.get("window_7d_start");
    Ok(QuotaDbState {
        limit_5h: optional_limit_to_redis_micros(r.get("rate_limit_5h"))?,
        limit_1d: optional_limit_to_redis_micros(r.get("rate_limit_1d"))?,
        limit_7d: optional_limit_to_redis_micros(r.get("rate_limit_7d"))?,
        limit_total: optional_limit_to_redis_micros(r.get("quota_limit"))?,
        usage_5h: decimal_usd_to_micros(r.get::<Decimal, _>("usage_5h"))?,
        usage_1d: decimal_usd_to_micros(r.get::<Decimal, _>("usage_1d"))?,
        usage_7d: decimal_usd_to_micros(r.get::<Decimal, _>("usage_7d"))?,
        usage_total: decimal_usd_to_micros(r.get::<Decimal, _>("quota_used"))?,
        win_5h: w5.map(|t| t.timestamp()).unwrap_or(0),
        win_1d: w1.map(|t| t.timestamp()).unwrap_or(0),
        win_7d: w7.map(|t| t.timestamp()).unwrap_or(0),
        reset_at: r.get::<i64, _>("reset_at_epoch"),
    })
}

/// Load all active OpenAI accounts + group bindings + proxies for lock-free ArcSwap scheduler snapshot.
pub async fn load_scheduler_pool_data(
    pool: &PgPool,
    aes_key: &[u8; 32],
) -> AppResult<(Vec<AccountSnapshot>, HashMap<i64, ProxySnapshot>)> {
    let proxy_rows = sqlx::query(
        r#"
        SELECT id, name, protocol, host, port, username, password_encrypted, status, fallback_mode, backup_proxy_id
        FROM proxies WHERE deleted_at IS NULL
        "#,
    )
    .fetch_all(pool)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;

    let mut proxies = HashMap::with_capacity(proxy_rows.len());
    for r in proxy_rows {
        let proxy_id: i64 = r.get("id");
        let enc_pw: Option<String> = r.get("password_encrypted");
        let mut status: String = r.get("status");
        let password_plain = match enc_pw {
            Some(s) => match decrypt_secret(aes_key, &s) {
                Ok(plain) => Some(plain),
                Err(e) => {
                    // R2-143: Fail-closed if proxy password fails decryption instead of dialing unauthenticated
                    error!(proxy_id, error = %e, "Failed to decrypt proxy password; marking proxy disabled in snapshot");
                    status = "error".to_string();
                    None
                }
            },
            None => None,
        };
        let p = ProxySnapshot {
            id: proxy_id,
            name: r.get("name"),
            protocol: r.get("protocol"),
            host: r.get("host"),
            port: r.get("port"),
            username: r.get("username"),
            password_plain,
            status,
            fallback_mode: r.get("fallback_mode"),
            backup_proxy_id: r.get("backup_proxy_id"),
        };
        proxies.insert(p.id, p);
    }

    let ag_rows: Vec<(i64, i64)> = sqlx::query_as(
        r#"
        SELECT ag.account_id, ag.group_id
        FROM account_groups ag
        JOIN accounts a ON a.id = ag.account_id AND a.deleted_at IS NULL
        JOIN groups g ON g.id = ag.group_id AND g.deleted_at IS NULL
        "#,
    )
    .fetch_all(pool)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;
    let mut groups_by_acc: HashMap<i64, Vec<i64>> = HashMap::new();
    for (aid, gid) in ag_rows {
        groups_by_acc.entry(aid).or_default().push(gid);
    }

    let acc_rows = sqlx::query(
        r#"
        SELECT id, name, auth_type, status, error_message, credentials_encrypted, extra,
               proxy_id, priority, concurrency, load_factor, rate_multiplier, schedulable,
               expires_at, auto_pause_on_expired, rate_limit_reset_at, overload_until,
               temp_unschedulable_until, temp_unschedulable_reason, parent_account_id, quota_dimension
        FROM accounts WHERE deleted_at IS NULL
        ORDER BY id ASC
        "#,
    )
    .fetch_all(pool)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;

    let mut accounts = Vec::with_capacity(acc_rows.len());
    for r in acc_rows {
        let id: i64 = r.get("id");
        let enc_creds: String = r.get("credentials_encrypted");
        let (credentials, credential_error) = match decrypt_secret(aes_key, &enc_creds) {
            Ok(creds_str) => match serde_json::from_str(&creds_str) {
                Ok(v) => (v, None),
                Err(e) => {
                    error!(account_id = id, error = %e, "Failed to parse decrypted account credentials JSON; marking errored in snapshot");
                    (
                        serde_json::json!({}),
                        Some("Account credentials JSON is corrupted".to_string()),
                    )
                }
            },
            Err(e) => {
                error!(account_id = id, error = %e, "Failed to decrypt account credentials; marking errored in snapshot");
                (
                    serde_json::json!({}),
                    Some("Account credentials decryption failed".to_string()),
                )
            }
        };
        let auth_type_str: String = r.get("auth_type");

        accounts.push(AccountSnapshot {
            id,
            name: r.get("name"),
            auth_type: AccountAuthType::from_db(&auth_type_str),
            status: r.get("status"),
            error_message: r.get("error_message"),
            credentials,
            extra: r.get("extra"),
            proxy_id: r.get("proxy_id"),
            priority: r.get("priority"),
            concurrency: r.get("concurrency"),
            load_factor: r.get("load_factor"),
            rate_multiplier: r.get("rate_multiplier"),
            schedulable: r.get::<bool, _>("schedulable") && credential_error.is_none(),
            expires_at: r.get("expires_at"),
            auto_pause_on_expired: r.get("auto_pause_on_expired"),
            rate_limit_reset_at: r.get("rate_limit_reset_at"),
            overload_until: r.get("overload_until"),
            temp_unschedulable_until: r.get("temp_unschedulable_until"),
            temp_unschedulable_reason: r.get("temp_unschedulable_reason"),
            parent_account_id: r.get("parent_account_id"),
            quota_dimension: r.get("quota_dimension"),
            group_ids: groups_by_acc.remove(&id).unwrap_or_default(),
            credential_error,
        });
    }

    Ok((accounts, proxies))
}

/// Auto-pause accounts whose `expires_at <= now()` (prevents Lingmo-style expired account catalog poisoning).
pub async fn auto_pause_expired_accounts(pool: &PgPool) -> AppResult<u64> {
    let res = sqlx::query(
        r#"
        UPDATE accounts
        SET schedulable = FALSE, updated_at = now()
        WHERE deleted_at IS NULL
          AND schedulable = TRUE
          AND auto_pause_on_expired = TRUE
          AND expires_at IS NOT NULL
          AND expires_at <= now()
        "#,
    )
    .execute(pool)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;
    Ok(res.rows_affected())
}

pub async fn set_account_temp_unschedulable(
    pool: &PgPool,
    account_id: i64,
    until: DateTime<Utc>,
    reason: &str,
) -> AppResult<()> {
    sqlx::query(
        r#"
        UPDATE accounts
        SET temp_unschedulable_until = GREATEST(COALESCE(temp_unschedulable_until, $2), $2),
            temp_unschedulable_reason = $3,
            updated_at = now()
        WHERE id = $1 AND deleted_at IS NULL
        "#,
    )
    .bind(account_id)
    .bind(until)
    .bind(reason)
    .execute(pool)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;
    Ok(())
}

pub async fn set_account_rate_limited(
    pool: &PgPool,
    account_id: i64,
    reset_at: DateTime<Utc>,
) -> AppResult<()> {
    sqlx::query(
        r#"
        UPDATE accounts
        SET rate_limited_at = now(),
            rate_limit_reset_at = GREATEST(COALESCE(rate_limit_reset_at, $2), $2),
            updated_at = now()
        WHERE id = $1 AND deleted_at IS NULL
        "#,
    )
    .bind(account_id)
    .bind(reset_at)
    .execute(pool)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;
    Ok(())
}

pub async fn set_account_overload(
    pool: &PgPool,
    account_id: i64,
    until: DateTime<Utc>,
) -> AppResult<()> {
    sqlx::query(
        r#"
        UPDATE accounts
        SET overload_until = GREATEST(COALESCE(overload_until, $2), $2),
            updated_at = now()
        WHERE id = $1 AND deleted_at IS NULL
        "#,
    )
    .bind(account_id)
    .bind(until)
    .execute(pool)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;
    Ok(())
}

pub async fn set_account_error(pool: &PgPool, account_id: i64, message: &str) -> AppResult<()> {
    sqlx::query(
        r#"
        UPDATE accounts
        SET status = 'error', schedulable = FALSE, error_message = $2, updated_at = now()
        WHERE id = $1 AND deleted_at IS NULL
        "#,
    )
    .bind(account_id)
    .bind(message)
    .execute(pool)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;
    Ok(())
}

/// Update Codex 5h/7d snapshot in `accounts.extra` (and sync `expires_at` if subscription_expires_at present).
/// Deep-merges `codex_extra_limits` (bounded to 8 deterministic C-collated keys) in PostgreSQL so
/// stale in-memory snapshots or mixed HTTP/WS delta updates never clobber sibling model families.
pub async fn update_account_codex_extra(
    pool: &PgPool,
    account_id: i64,
    patch: serde_json::Value,
    subscription_expires_at: Option<DateTime<Utc>>,
) -> AppResult<()> {
    sqlx::query(
        r#"
        UPDATE accounts
        SET extra = CASE
                WHEN ($2::jsonb ? 'codex_extra_limits')
                     AND jsonb_typeof($2::jsonb -> 'codex_extra_limits') = 'object'
                THEN (
                    CASE WHEN jsonb_typeof(extra) = 'object' THEN extra ELSE '{}'::jsonb END
                    || $2::jsonb
                ) || jsonb_build_object(
                    'codex_extra_limits',
                    COALESCE(
                        (
                            SELECT jsonb_object_agg(k, v)
                            FROM (
                                SELECT k, v
                                FROM jsonb_each(
                                    CASE
                                        WHEN jsonb_typeof(extra) = 'object'
                                             AND jsonb_typeof(extra -> 'codex_extra_limits') = 'object'
                                        THEN (extra -> 'codex_extra_limits') || ($2::jsonb -> 'codex_extra_limits')
                                        ELSE ($2::jsonb -> 'codex_extra_limits')
                                    END
                                ) AS merged(k, v)
                                ORDER BY k COLLATE "C" ASC
                                LIMIT 8
                            ) bounded
                        ),
                        '{}'::jsonb
                    )
                )
                ELSE (
                    CASE WHEN jsonb_typeof(extra) = 'object' THEN extra ELSE '{}'::jsonb END
                    || $2::jsonb
                )
            END,
            expires_at = COALESCE($3, expires_at),
            updated_at = now()
        WHERE id = $1 AND deleted_at IS NULL
        "#,
    )
    .bind(account_id)
    .bind(patch)
    .bind(subscription_expires_at)
    .execute(pool)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;
    Ok(())
}

/// Periodically prune expired OTP rows (>24h) and aged billing dedup rows (>7d) in bounded batches (R2-052).
pub async fn cleanup_stale_tables(pool: &PgPool) -> AppResult<(u64, u64)> {
    let otp_res = sqlx::query(
        r#"
        DELETE FROM email_verifications
        WHERE id IN (
            SELECT id FROM email_verifications
            WHERE expires_at < now() - interval '24 hours'
            LIMIT 5000
        )
        "#,
    )
    .execute(pool)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;

    let dedup_res = sqlx::query(
        r#"
        DELETE FROM usage_billing_dedup
        WHERE ctid IN (
            SELECT ctid FROM usage_billing_dedup
            WHERE settled_at < now() - interval '7 days'
            LIMIT 5000
        )
        "#,
    )
    .execute(pool)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;

    Ok((otp_res.rows_affected(), dedup_res.rows_affected()))
}

/// Rebuild `usage_rollups_hourly` from authoritative `usage_logs` and `ops_error_logs` over `[since, until)` (R2-261).
pub async fn rebuild_hourly_rollups(
    pool: &PgPool,
    since: DateTime<Utc>,
    until: DateTime<Utc>,
) -> AppResult<u64> {
    let mut tx = pool
        .begin()
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;
    sqlx::query(
        "DELETE FROM usage_rollups_hourly WHERE hour_bucket >= $1 AND hour_bucket < $2",
    )
    .bind(since)
    .bind(until)
    .execute(&mut *tx)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;

    let inserted = sqlx::query(
        r#"
        WITH usage_agg AS (
            SELECT date_trunc('hour', created_at AT TIME ZONE 'UTC') AT TIME ZONE 'UTC' AS hour_bucket,
                   COALESCE(team_id, 0) AS team_id,
                   group_id,
                   model,
                   COUNT(*)::bigint AS request_count,
                   0::bigint AS error_count,
                   COALESCE(SUM(input_tokens), 0)::bigint AS input_tokens,
                   COALESCE(SUM(output_tokens), 0)::bigint AS output_tokens,
                   COALESCE(SUM(cache_read_tokens), 0)::bigint AS cache_read_tokens,
                   COALESCE(SUM(cache_creation_tokens), 0)::bigint AS cache_creation_tokens,
                   COALESCE(SUM(total_cost), 0) AS total_cost,
                   COALESCE(SUM(actual_cost), 0) AS actual_cost,
                   COALESCE(SUM(CASE WHEN first_token_ms IS NOT NULL THEN first_token_ms::bigint ELSE 0 END), 0)::bigint AS ttft_sum_ms,
                   COUNT(first_token_ms)::bigint AS ttft_count,
                   COALESCE(SUM(duration_ms::bigint), 0)::bigint AS duration_sum_ms
            FROM usage_logs
            WHERE created_at >= $1 AND created_at < $2
            GROUP BY 1, 2, 3, 4
        ),
        err_agg AS (
            SELECT date_trunc('hour', created_at AT TIME ZONE 'UTC') AT TIME ZONE 'UTC' AS hour_bucket,
                   COALESCE(team_id, 0) AS team_id,
                   group_id,
                   model,
                   COUNT(*)::bigint AS error_count
            FROM ops_error_logs
            WHERE created_at >= $1 AND created_at < $2
              AND group_id IS NOT NULL AND model IS NOT NULL
              AND count_in_sla = TRUE
            GROUP BY 1, 2, 3, 4
        ),
        merged AS (
            SELECT COALESCE(u.hour_bucket, e.hour_bucket) AS hour_bucket,
                   COALESCE(u.team_id, e.team_id) AS team_id,
                   COALESCE(u.group_id, e.group_id) AS group_id,
                   COALESCE(u.model, e.model) AS model,
                   COALESCE(u.request_count, 0) + COALESCE(e.error_count, 0) AS request_count,
                   COALESCE(e.error_count, 0) AS error_count,
                   COALESCE(u.input_tokens, 0) AS input_tokens,
                   COALESCE(u.output_tokens, 0) AS output_tokens,
                   COALESCE(u.cache_read_tokens, 0) AS cache_read_tokens,
                   COALESCE(u.cache_creation_tokens, 0) AS cache_creation_tokens,
                   COALESCE(u.total_cost, 0) AS total_cost,
                   COALESCE(u.actual_cost, 0) AS actual_cost,
                   COALESCE(u.ttft_sum_ms, 0) AS ttft_sum_ms,
                   COALESCE(u.ttft_count, 0) AS ttft_count,
                   COALESCE(u.duration_sum_ms, 0) AS duration_sum_ms
            FROM usage_agg u
            FULL OUTER JOIN err_agg e
              ON u.hour_bucket = e.hour_bucket
             AND u.team_id = e.team_id
             AND u.group_id = e.group_id
             AND u.model = e.model
        )
        INSERT INTO usage_rollups_hourly (
            hour_bucket, team_id, group_id, model,
            request_count, error_count,
            input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens,
            total_cost, actual_cost, ttft_sum_ms, ttft_count, duration_sum_ms
        )
        SELECT hour_bucket, team_id, group_id, model,
               request_count, error_count,
               input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens,
               total_cost, actual_cost, ttft_sum_ms, ttft_count, duration_sum_ms
        FROM merged
        ON CONFLICT (hour_bucket, team_id, group_id, model) DO UPDATE SET
            request_count = EXCLUDED.request_count,
            error_count = EXCLUDED.error_count,
            input_tokens = EXCLUDED.input_tokens,
            output_tokens = EXCLUDED.output_tokens,
            cache_read_tokens = EXCLUDED.cache_read_tokens,
            cache_creation_tokens = EXCLUDED.cache_creation_tokens,
            total_cost = EXCLUDED.total_cost,
            actual_cost = EXCLUDED.actual_cost,
            ttft_sum_ms = EXCLUDED.ttft_sum_ms,
            ttft_count = EXCLUDED.ttft_count,
            duration_sum_ms = EXCLUDED.duration_sum_ms
        "#,
    )
    .bind(since)
    .bind(until)
    .execute(&mut *tx)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;

    tx.commit()
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;
    Ok(inserted.rows_affected())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{
        closed_db_pool, db_serial_lock, seed_basic_entities, test_db_pool, unique_tag,
    };
    use apicloud_core::crypto::{derive_aes_key, encrypt_secret, generate_api_key};
    use chrono::Duration as ChronoDuration;
    use std::str::FromStr;
    use uuid::Uuid;

    #[tokio::test]
    async fn test_runtime_settings_secrets_audit_and_pricing_overrides() {
        let _guard = db_serial_lock().lock().await;
        let pool = test_db_pool().await;
        let tag = unique_tag("repo_cfg");

        // 1. RuntimeSettings: missing row -> defaults; save extreme values -> clamped on load; corrupted JSON -> defaults
        let prev_setting: Option<(serde_json::Value,)> =
            sqlx::query_as("SELECT value FROM settings WHERE key = 'runtime_settings'")
                .fetch_optional(&pool)
                .await
                .unwrap();

        sqlx::query("DELETE FROM settings WHERE key = 'runtime_settings'")
            .execute(&pool)
            .await
            .unwrap();
        let def = load_runtime_settings(&pool).await.unwrap();
        assert_eq!(def.site_name, "APICloud");

        let mut extreme = RuntimeSettings::default();
        extreme.scheduler.lb_top_k = 999;
        extreme.scheduler.sticky_session_ttl_seconds = 0;
        extreme.curated_monitor_models = vec!["gpt-5.4".into(), "GPT-5.4".into(), "  ".into()];
        save_runtime_settings(&pool, &extreme, None).await.unwrap();
        let loaded = load_runtime_settings(&pool).await.unwrap();
        assert_eq!(loaded.scheduler.lb_top_k, 8);
        assert_eq!(loaded.scheduler.sticky_session_ttl_seconds, 30);
        assert_eq!(loaded.curated_monitor_models, vec!["gpt-5.4".to_string()]);

        // Corrupted JSON type falls back safely to defaults
        sqlx::query("UPDATE settings SET value = '\"corrupted_string\"'::jsonb WHERE key = 'runtime_settings'")
            .execute(&pool)
            .await
            .unwrap();
        let recovered = load_runtime_settings(&pool).await.unwrap();
        assert_eq!(recovered.site_name, "APICloud");

        // Restore original settings row if present
        if let Some((orig,)) = prev_setting {
            sqlx::query("UPDATE settings SET value = $1 WHERE key = 'runtime_settings'")
                .bind(orig)
                .execute(&pool)
                .await
                .unwrap();
        }

        // 2. load_or_create_secret: first insert wins, subsequent calls & concurrent races return same value
        let sec_key = format!("test_secret_{tag}");
        let v1 = load_or_create_secret(&pool, &sec_key, "gen-value-1")
            .await
            .unwrap();
        assert_eq!(v1, "gen-value-1");
        let v2 = load_or_create_secret(&pool, &sec_key, "gen-value-2")
            .await
            .unwrap();
        assert_eq!(v2, "gen-value-1");
        sqlx::query("DELETE FROM security_secrets WHERE key = $1")
            .bind(&sec_key)
            .execute(&pool)
            .await
            .unwrap();

        // 3. record_audit_log
        record_audit_log(
            &pool,
            None,
            "sys@test.example.com",
            &format!("action_{tag}"),
            "system",
            Some("42"),
            serde_json::json!({"ok": true}),
            Some("198.51.100.9"),
        )
        .await
        .unwrap();
        let audit_cnt: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM audit_logs WHERE action = $1")
                .bind(format!("action_{tag}"))
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(audit_cnt, 1);

        // 4. load_model_pricing_overrides
        let model_name = format!("model-override-{tag}");
        sqlx::query(
            r#"
            INSERT INTO model_pricing (
                model, input_cost_per_token, output_cost_per_token,
                cache_read_cost_per_token, cache_creation_cost_per_token,
                long_context_threshold
            ) VALUES ($1, 0.0000025, 0.0000100, 0.0000005, 0.0000030, 128000)
            "#,
        )
        .bind(&model_name)
        .execute(&pool)
        .await
        .unwrap();
        let cards = load_model_pricing_overrides(&pool).await.unwrap();
        let found = cards.iter().find(|c| c.model == model_name).unwrap();
        assert_eq!(found.long_context_threshold, Some(128_000));
        sqlx::query("DELETE FROM model_pricing WHERE model = $1")
            .bind(&model_name)
            .execute(&pool)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn test_load_api_key_auth_cross_pool_isolation_admin_and_corrupted_json_fail_closed() {
        let pool = test_db_pool().await;
        let tag = unique_tag("auth_iso");
        let seed = seed_basic_entities(&pool, &tag).await;

        // 1. Unknown hash -> Ok(None)
        assert!(load_api_key_auth_by_hash(&pool, &[0u8; 32]).await.unwrap().is_none());

        // 2. Normal active member in active team with permitted group
        let snap = load_api_key_auth_by_hash(&pool, &seed.key_hash)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(snap.api_key_id, seed.api_key_id);
        assert_eq!(snap.user_id, seed.user_id);
        assert_eq!(snap.team_id, Some(seed.team_id));
        assert!(snap.team_active);
        assert!(snap.group_permitted_for_team);
        assert_eq!(snap.user_role, SystemRole::Member);

        // 3. Cross-pool privilege escalation check: key pointing to unbound group -> group_permitted_for_team == false
        let other_group: i64 =
            sqlx::query_scalar("INSERT INTO groups (name) VALUES ($1) RETURNING id")
                .bind(format!("other_grp_{tag}"))
                .fetch_one(&pool)
                .await
                .unwrap();
        let (_f2, hash2, pref2, last2) = generate_api_key("sk-");
        let _k2: i64 = sqlx::query_scalar(
            "INSERT INTO api_keys (user_id, group_id, name, key_hash, key_prefix, key_last4) VALUES ($1, $2, 'cross', $3, $4, $5) RETURNING id",
        )
        .bind(seed.user_id)
        .bind(other_group)
        .bind(hash2.as_slice())
        .bind(&pref2)
        .bind(&last2)
        .fetch_one(&pool)
        .await
        .unwrap();
        let cross_snap = load_api_key_auth_by_hash(&pool, &hash2).await.unwrap().unwrap();
        assert!(!cross_snap.group_permitted_for_team, "unbound group must be denied for member");
        assert!(cross_snap.team_active);

        // 3b. SQL three-valued NULL panic regression (#238/#240): active team with default_group_id = NULL
        //     and no matching team_groups row MUST return Ok(Some(...)) with group_permitted_for_team == false (never NULL panic!)
        sqlx::query("UPDATE teams SET default_group_id = NULL WHERE id = $1")
            .bind(seed.team_id)
            .execute(&pool)
            .await
            .unwrap();
        let null_default_snap = load_api_key_auth_by_hash(&pool, &hash2).await.unwrap().unwrap();
        assert!(null_default_snap.team_active);
        assert!(
            !null_default_snap.group_permitted_for_team,
            "default_group_id = NULL with no team_groups match must evaluate to false, never SQL NULL panic"
        );
        sqlx::query("UPDATE teams SET default_group_id = $2 WHERE id = $1")
            .bind(seed.team_id)
            .bind(seed.group_id)
            .execute(&pool)
            .await
            .unwrap();

        // 4. R2-142: Disabled team denies member key
        sqlx::query("UPDATE teams SET status = 'disabled' WHERE id = $1")
            .bind(seed.team_id)
            .execute(&pool)
            .await
            .unwrap();
        let disabled_team_snap = load_api_key_auth_by_hash(&pool, &seed.key_hash)
            .await
            .unwrap()
            .unwrap();
        assert!(!disabled_team_snap.team_active);
        assert!(!disabled_team_snap.group_permitted_for_team);
        sqlx::query("UPDATE teams SET status = 'active' WHERE id = $1")
            .bind(seed.team_id)
            .execute(&pool)
            .await
            .unwrap();

        // 5. Admin bypasses team binding (team_id = None when group unbound, permitted = true)
        let admin_email = format!("adm.{}@test.example.com", tag.to_ascii_lowercase().replace('_', "."));
        let admin_id: i64 = sqlx::query_scalar(
            "INSERT INTO users (email, username, password_hash, role, status) VALUES ($1, 'adm', 'h', 'admin', 'active') RETURNING id",
        )
        .bind(&admin_email)
        .fetch_one(&pool)
        .await
        .unwrap();
        let (_fa, hasha, prefa, lasta) = generate_api_key("sk-");
        sqlx::query(
            "INSERT INTO api_keys (user_id, group_id, name, key_hash, key_prefix, key_last4) VALUES ($1, $2, 'adm_k', $3, $4, $5)",
        )
        .bind(admin_id)
        .bind(other_group)
        .bind(hasha.as_slice())
        .bind(&prefa)
        .bind(&lasta)
        .execute(&pool)
        .await
        .unwrap();
        let adm_snap = load_api_key_auth_by_hash(&pool, &hasha).await.unwrap().unwrap();
        assert_eq!(adm_snap.user_role, SystemRole::Admin);
        assert_eq!(adm_snap.team_id, None);
        assert!(adm_snap.team_active);
        assert!(adm_snap.group_permitted_for_team);

        // 6. F-019 / DB-04: Corrupted ip_whitelist & ip_blacklist JSON MUST fail closed!
        sqlx::query("UPDATE api_keys SET ip_whitelist = '{}'::jsonb WHERE id = $1")
            .bind(seed.api_key_id)
            .execute(&pool)
            .await
            .unwrap();
        let err_wl = load_api_key_auth_by_hash(&pool, &seed.key_hash)
            .await
            .unwrap_err();
        assert!(matches!(err_wl, AppError::Api { code, .. } if code == "CORRUPTED_IP_ACL"));

        sqlx::query("UPDATE api_keys SET ip_whitelist = '[]'::jsonb, ip_blacklist = '{}'::jsonb WHERE id = $1")
            .bind(seed.api_key_id)
            .execute(&pool)
            .await
            .unwrap();
        let err_bl = load_api_key_auth_by_hash(&pool, &seed.key_hash)
            .await
            .unwrap_err();
        assert!(matches!(err_bl, AppError::Api { code, .. } if code == "CORRUPTED_IP_ACL"));
        sqlx::query("UPDATE api_keys SET ip_blacklist = '[]'::jsonb WHERE id = $1")
            .bind(seed.api_key_id)
            .execute(&pool)
            .await
            .unwrap();

        // 7. CR-B-05: Corrupted group model_allowlist fails closed (enabled=true, models=[]);
        //    corrupted codex_models_manifest_config safely falls back to default
        sqlx::query(
            "UPDATE groups SET model_allowlist = '\"broken\"'::jsonb, codex_models_manifest_config = '\"broken\"'::jsonb WHERE id = $1",
        )
        .bind(seed.group_id)
        .execute(&pool)
        .await
        .unwrap();
        let corrupt_grp_snap = load_api_key_auth_by_hash(&pool, &seed.key_hash)
            .await
            .unwrap()
            .unwrap();
        assert!(corrupt_grp_snap.group.model_allowlist.enabled);
        assert!(corrupt_grp_snap.group.model_allowlist.models.is_empty());
        assert!(!corrupt_grp_snap.group.model_allowlist.allows("gpt-5.4"));
        assert!(!corrupt_grp_snap.group.codex_models_manifest_config.enabled);

        // 8. Soft-deleted key returns Ok(None)
        sqlx::query("UPDATE api_keys SET deleted_at = now() WHERE id = $1")
            .bind(seed.api_key_id)
            .execute(&pool)
            .await
            .unwrap();
        assert!(load_api_key_auth_by_hash(&pool, &seed.key_hash).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn test_quota_states_scheduler_pool_fail_closed_and_account_mutations() {
        let _guard = db_serial_lock().lock().await;
        let pool = test_db_pool().await;
        let tag = unique_tag("sched_mut");
        let seed = seed_basic_entities(&pool, &tag).await;

        // 1. load_user_quota_state & load_api_key_quota_state (normal, -infinity reset_at -> 0, finite reset_at -> epoch, missing -> 401)
        let uq0 = load_user_quota_state(&pool, seed.user_id).await.unwrap();
        assert_eq!(uq0.reset_at, 0);
        assert_eq!(uq0.limit_5h, -1);
        assert_eq!(uq0.limit_7d, 10_000_000_000); // $100

        let reset_ts = Utc::now();
        sqlx::query(
            "UPDATE users SET quota_reset_at = $2, usage_1d = 1.25, window_1d_start = $2 WHERE id = $1",
        )
        .bind(seed.user_id)
        .bind(reset_ts)
        .execute(&pool)
        .await
        .unwrap();
        let uq1 = load_user_quota_state(&pool, seed.user_id).await.unwrap();
        assert_eq!(uq1.reset_at, reset_ts.timestamp());
        assert_eq!(uq1.usage_1d, 125_000_000);
        assert_eq!(uq1.win_1d, reset_ts.timestamp());

        let kq0 = load_api_key_quota_state(&pool, seed.api_key_id).await.unwrap();
        assert_eq!(kq0.reset_at, 0);
        assert_eq!(kq0.limit_total, -1);

        assert!(load_user_quota_state(&pool, -999_999).await.is_err());
        assert!(load_api_key_quota_state(&pool, -999_999).await.is_err());

        // 2. load_scheduler_pool_data: normal + no-password proxy + R2-143 bad proxy pw + R2-150 bad account creds/JSON
        let _no_pw_proxy: i64 = sqlx::query_scalar(
            "INSERT INTO proxies (name, protocol, host, port, status) VALUES ($1, 'http', '203.0.113.11', 8081, 'active') RETURNING id",
        )
        .bind(format!("nopw_{tag}"))
        .fetch_one(&pool)
        .await
        .unwrap();
        let bad_pw_proxy: i64 = sqlx::query_scalar(
            "INSERT INTO proxies (name, protocol, host, port, password_encrypted, status) VALUES ($1, 'http', '203.0.113.12', 8082, 'v1:corrupted!!!', 'active') RETURNING id",
        )
        .bind(format!("badpw_{tag}"))
        .fetch_one(&pool)
        .await
        .unwrap();
        let bad_enc_acc: i64 = sqlx::query_scalar(
            "INSERT INTO accounts (name, auth_type, status, credentials_encrypted) VALUES ($1, 'apikey', 'active', 'v1:badcipher') RETURNING id",
        )
        .bind(format!("badenc_{tag}"))
        .fetch_one(&pool)
        .await
        .unwrap();
        let non_json_cipher = encrypt_secret(&seed.aes_key, "not-valid-json").unwrap();
        let bad_json_acc: i64 = sqlx::query_scalar(
            "INSERT INTO accounts (name, auth_type, status, credentials_encrypted) VALUES ($1, 'apikey', 'active', $2) RETURNING id",
        )
        .bind(format!("badjson_{tag}"))
        .bind(&non_json_cipher)
        .fetch_one(&pool)
        .await
        .unwrap();

        let (accounts, proxies) = load_scheduler_pool_data(&pool, &seed.aes_key).await.unwrap();
        let p_ok = proxies.get(&seed.proxy_id).unwrap();
        assert_eq!(p_ok.password_plain.as_deref(), Some("proxy-pass-123"));
        assert_eq!(p_ok.status, "active");

        let p_bad = proxies.get(&bad_pw_proxy).unwrap();
        assert_eq!(p_bad.status, "error", "R2-143: failed proxy decrypt must fail closed");
        assert!(p_bad.password_plain.is_none());

        let a_ok = accounts.iter().find(|a| a.id == seed.account_id).unwrap();
        assert!(a_ok.schedulable);
        assert!(a_ok.credential_error.is_none());
        assert!(a_ok.group_ids.contains(&seed.group_id));

        let a_bad_enc = accounts.iter().find(|a| a.id == bad_enc_acc).unwrap();
        assert!(!a_bad_enc.schedulable);
        assert!(a_bad_enc.credential_error.is_some());

        let a_bad_json = accounts.iter().find(|a| a.id == bad_json_acc).unwrap();
        assert!(!a_bad_json.schedulable);
        assert!(a_bad_json.credential_error.is_some());

        // 3. Account state mutators: GREATEST monotonicity + auto_pause_expired_accounts + extra JSONB merge
        let t_later = Utc::now() + ChronoDuration::seconds(600);
        let t_earlier = Utc::now() + ChronoDuration::seconds(60);

        set_account_temp_unschedulable(&pool, seed.account_id, t_later, "reason_1")
            .await
            .unwrap();
        set_account_temp_unschedulable(&pool, seed.account_id, t_earlier, "reason_2")
            .await
            .unwrap();
        let temp_until: DateTime<Utc> =
            sqlx::query_scalar("SELECT temp_unschedulable_until FROM accounts WHERE id = $1")
                .bind(seed.account_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(temp_until >= t_later - ChronoDuration::seconds(1));

        set_account_rate_limited(&pool, seed.account_id, t_later).await.unwrap();
        set_account_rate_limited(&pool, seed.account_id, t_earlier).await.unwrap();
        let rl_reset: DateTime<Utc> =
            sqlx::query_scalar("SELECT rate_limit_reset_at FROM accounts WHERE id = $1")
                .bind(seed.account_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(rl_reset >= t_later - ChronoDuration::seconds(1));

        set_account_overload(&pool, seed.account_id, t_later).await.unwrap();
        set_account_overload(&pool, seed.account_id, t_earlier).await.unwrap();
        let ov_until: DateTime<Utc> =
            sqlx::query_scalar("SELECT overload_until FROM accounts WHERE id = $1")
                .bind(seed.account_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(ov_until >= t_later - ChronoDuration::seconds(1));

        let exp_past = Utc::now() - ChronoDuration::seconds(60);
        update_account_codex_extra(
            &pool,
            seed.account_id,
            serde_json::json!({"codex_5h_used": 42}),
            Some(exp_past),
        )
        .await
        .unwrap();
        update_account_codex_extra(
            &pool,
            seed.account_id,
            serde_json::json!({"codex_7d_used": 10}),
            None,
        )
        .await
        .unwrap();
        let extra_val: serde_json::Value =
            sqlx::query_scalar("SELECT extra FROM accounts WHERE id = $1")
                .bind(seed.account_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(extra_val.get("codex_5h_used").and_then(|v| v.as_i64()), Some(42));
        assert_eq!(extra_val.get("codex_7d_used").and_then(|v| v.as_i64()), Some(10));

        // Second-level JSONB merge for `codex_extra_limits` preserves sibling families across
        // stale snapshots / mixed HTTP+WS writes and caps deterministically at 8 families.
        update_account_codex_extra(
            &pool,
            seed.account_id,
            serde_json::json!({
                "codex_extra_limits": {
                    "codex-bengalfox": { "primary_used_percent": 35.0 }
                }
            }),
            None,
        )
        .await
        .unwrap();
        update_account_codex_extra(
            &pool,
            seed.account_id,
            serde_json::json!({
                "codex_extra_limits": {
                    "codex-spark": { "primary_used_percent": 15.0 }
                }
            }),
            None,
        )
        .await
        .unwrap();
        let merged_extra: serde_json::Value =
            sqlx::query_scalar("SELECT extra FROM accounts WHERE id = $1")
                .bind(seed.account_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(
            merged_extra.pointer("/codex_extra_limits/codex-bengalfox/primary_used_percent").and_then(|v| v.as_f64()),
            Some(35.0)
        );
        assert_eq!(
            merged_extra.pointer("/codex_extra_limits/codex-spark/primary_used_percent").and_then(|v| v.as_f64()),
            Some(15.0)
        );
        let mut overflow_fams = serde_json::Map::new();
        for i in 0..8 {
            overflow_fams.insert(format!("fam-{i:02}"), serde_json::json!({ "primary_used_percent": i as f64 }));
        }
        update_account_codex_extra(
            &pool,
            seed.account_id,
            serde_json::json!({ "codex_extra_limits": overflow_fams }),
            None,
        )
        .await
        .unwrap();
        let capped_extra: serde_json::Value =
            sqlx::query_scalar("SELECT extra FROM accounts WHERE id = $1")
                .bind(seed.account_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        let capped_obj = capped_extra["codex_extra_limits"].as_object().unwrap();
        assert_eq!(capped_obj.len(), 8, "codex_extra_limits must be bounded to 8 families in PG");
        assert!(capped_obj.contains_key("codex-bengalfox"));
        assert!(capped_obj.contains_key("codex-spark"));
        assert!(capped_obj.contains_key("fam-00"));
        assert!(!capped_obj.contains_key("fam-07"));

        // Non-object historical dirty `extra` / `codex_extra_limits`, empty `{}`, and C-collated `-` vs `_` ordering:
        sqlx::query("UPDATE accounts SET extra = '[]'::jsonb WHERE id = $1")
            .bind(seed.account_id)
            .execute(&pool)
            .await
            .unwrap();
        update_account_codex_extra(
            &pool,
            seed.account_id,
            serde_json::json!({ "codex_extra_limits": {} }),
            None,
        )
        .await
        .unwrap();
        let empty_obj_extra: serde_json::Value =
            sqlx::query_scalar("SELECT extra FROM accounts WHERE id = $1")
                .bind(seed.account_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(empty_obj_extra["codex_extra_limits"], serde_json::json!({}));

        sqlx::query(
            r#"UPDATE accounts SET extra = jsonb_build_object('codex_extra_limits', '"bad"'::jsonb) WHERE id = $1"#,
        )
            .bind(seed.account_id)
            .execute(&pool)
            .await
            .unwrap();
        // ASCII C collation: '-' (0x2D) sorts strictly before '_' (0x5F), matching Rust BTreeMap.
        update_account_codex_extra(
            &pool,
            seed.account_id,
            serde_json::json!({
                "codex_extra_limits": {
                    "codex-z": { "primary_used_percent": 1.0 },
                    "codex_a": { "primary_used_percent": 2.0 },
                    "codex-0": { "primary_used_percent": 3.0 },
                    "codex-1": { "primary_used_percent": 4.0 },
                    "codex-2": { "primary_used_percent": 5.0 },
                    "codex-3": { "primary_used_percent": 6.0 },
                    "codex-4": { "primary_used_percent": 7.0 },
                    "codex-5": { "primary_used_percent": 8.0 },
                    "codex-6": { "primary_used_percent": 9.0 }
                }
            }),
            None,
        )
        .await
        .unwrap();
        let c_order_extra: serde_json::Value =
            sqlx::query_scalar("SELECT extra FROM accounts WHERE id = $1")
                .bind(seed.account_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        let c_obj = c_order_extra["codex_extra_limits"].as_object().unwrap();
        assert_eq!(c_obj.len(), 8);
        assert!(c_obj.contains_key("codex-z"), "COLLATE C must keep '-' (0x2D) ahead of '_' (0x5F)");
        assert!(!c_obj.contains_key("codex_a"), "COLLATE C must evict '_' (0x5F) after 8 '-' keys");

        // Expired account gets auto-paused
        let paused = auto_pause_expired_accounts(&pool).await.unwrap();
        assert!(paused >= 1);
        let sched_after: bool =
            sqlx::query_scalar("SELECT schedulable FROM accounts WHERE id = $1")
                .bind(seed.account_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(!sched_after);

        set_account_error(&pool, seed.account_id, "oauth revoked").await.unwrap();
        let (st, msg): (String, Option<String>) =
            sqlx::query_as("SELECT status, error_message FROM accounts WHERE id = $1")
                .bind(seed.account_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(st, "error");
        assert_eq!(msg.as_deref(), Some("oauth revoked"));

        // Soft-delete test bad proxies/accounts so they don't pollute subsequent tests
        let _ = sqlx::query("UPDATE accounts SET deleted_at = now() WHERE id IN ($1, $2)")
            .bind(bad_enc_acc)
            .bind(bad_json_acc)
            .execute(&pool)
            .await;
        let _ = sqlx::query("UPDATE proxies SET deleted_at = now() WHERE id = $1")
            .bind(bad_pw_proxy)
            .execute(&pool)
            .await;
    }

    #[tokio::test]
    async fn test_cleanup_stale_tables_and_rebuild_hourly_rollups_idempotent_r2_261() {
        let _guard = db_serial_lock().lock().await;
        let pool = test_db_pool().await;
        let tag = unique_tag("rollup_clean");
        let seed = seed_basic_entities(&pool, &tag).await;

        // 1. cleanup_stale_tables (R2-052): deletes >24h OTP & >7d dedup while preserving recent rows
        let old_email = format!("old.{}@test.example.com", tag.to_ascii_lowercase().replace('_', "."));
        let new_email = format!("new.{}@test.example.com", tag.to_ascii_lowercase().replace('_', "."));
        sqlx::query(
            "INSERT INTO email_verifications (email, purpose, code_hash, expires_at) VALUES ($1, 'register', $2, now() - interval '30 hours')",
        )
        .bind(&old_email)
        .bind(&[1u8; 32][..])
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO email_verifications (email, purpose, code_hash, expires_at) VALUES ($1, 'register', $2, now() + interval '10 minutes')",
        )
        .bind(&new_email)
        .bind(&[2u8; 32][..])
        .execute(&pool)
        .await
        .unwrap();

        sqlx::query(
            "INSERT INTO usage_billing_dedup (api_key_id, request_id, settled_at) VALUES ($1, $2, now() - interval '10 days')",
        )
        .bind(seed.api_key_id)
        .bind(format!("dedup_old_{tag}"))
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO usage_billing_dedup (api_key_id, request_id, settled_at) VALUES ($1, $2, now() - interval '1 hour')",
        )
        .bind(seed.api_key_id)
        .bind(format!("dedup_new_{tag}"))
        .execute(&pool)
        .await
        .unwrap();

        let (otp_del, dedup_del) = cleanup_stale_tables(&pool).await.unwrap();
        assert!(otp_del >= 1);
        assert!(dedup_del >= 1);
        let new_otp_alive: bool =
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM email_verifications WHERE email = $1)")
                .bind(&new_email)
                .fetch_one(&pool)
                .await
                .unwrap();
        let new_dedup_alive: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM usage_billing_dedup WHERE api_key_id = $1 AND request_id = $2)",
        )
        .bind(seed.api_key_id)
        .bind(format!("dedup_new_{tag}"))
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(new_otp_alive);
        assert!(new_dedup_alive);

        // 2. rebuild_hourly_rollups (R2-261): pick an isolated historical hour window
        let win_start = chrono::DateTime::parse_from_rfc3339("2025-05-01T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let win_end = win_start + ChronoDuration::hours(1);
        let t_in = win_start + ChronoDuration::minutes(15);

        // Pre-seed a stale corrupted rollup row in this hour -> rebuild must delete & replace it!
        sqlx::query(
            "INSERT INTO usage_rollups_hourly (hour_bucket, team_id, group_id, model, request_count, error_count) VALUES ($1, $2, $3, 'stale-model', 999, 999) ON CONFLICT DO NOTHING",
        )
        .bind(win_start)
        .bind(seed.team_id)
        .bind(seed.group_id)
        .execute(&pool)
        .await
        .unwrap();

        // Bucket A: BOTH usage_logs (2 rows) & ops_error_logs (1 row)
        for i in 0..2 {
            sqlx::query(
                r#"
                INSERT INTO usage_logs (
                    id, request_id, user_id, team_id, api_key_id, account_id, group_id,
                    model, requested_model, upstream_model, inbound_endpoint, upstream_endpoint,
                    input_tokens, output_tokens, total_cost, actual_cost, duration_ms, first_token_ms, created_at
                ) VALUES ($1, $2, $3, $4, $5, $6, $7, 'gpt-both', 'gpt-both', 'gpt-both', '/v1/responses', '/v1/responses', 100, 50, 0.02, 0.02, 100, 20, $8)
                "#,
            )
            .bind(Uuid::now_v7())
            .bind(format!("rb_u_{tag}_{i}"))
            .bind(seed.user_id)
            .bind(seed.team_id)
            .bind(seed.api_key_id)
            .bind(seed.account_id)
            .bind(seed.group_id)
            .bind(t_in)
            .execute(&pool)
            .await
            .unwrap();
        }
        sqlx::query(
            r#"
            INSERT INTO ops_error_logs (
                id, request_id, user_id, team_id, api_key_id, group_id, account_id, model,
                endpoint, status_code, error_phase, error_category, user_safe_category, user_safe_message, internal_message, created_at
            ) VALUES ($1, $2, $3, $4, $5, $6, $7, 'gpt-both', '/v1/responses', 502, 'upstream', '5xx', 'err', 'err', 'err', $8)
            "#,
        )
        .bind(Uuid::now_v7())
        .bind(format!("rb_e_both_{tag}"))
        .bind(seed.user_id)
        .bind(seed.team_id)
        .bind(seed.api_key_id)
        .bind(seed.group_id)
        .bind(seed.account_id)
        .bind(t_in)
        .execute(&pool)
        .await
        .unwrap();

        // Bucket B: ONLY ops_error_logs with team_id = NULL (maps to team_id = 0)
        sqlx::query(
            r#"
            INSERT INTO ops_error_logs (
                id, request_id, group_id, model,
                endpoint, status_code, error_phase, error_category, user_safe_category, user_safe_message, internal_message, created_at
            ) VALUES ($1, $2, $3, 'gpt-err-only', '/v1/responses', 503, 'upstream', '5xx', 'err', 'err', 'err', $4)
            "#,
        )
        .bind(Uuid::now_v7())
        .bind(format!("rb_e_only_{tag}"))
        .bind(seed.group_id)
        .bind(t_in)
        .execute(&pool)
        .await
        .unwrap();

        // Run rebuild TWICE to prove strict idempotency
        let n1 = rebuild_hourly_rollups(&pool, win_start, win_end).await.unwrap();
        let n2 = rebuild_hourly_rollups(&pool, win_start, win_end).await.unwrap();
        assert_eq!(n1, n2);
        assert!(n1 >= 2);

        // Stale row was cleared
        let stale_exists: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM usage_rollups_hourly WHERE hour_bucket = $1 AND model = 'stale-model')",
        )
        .bind(win_start)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(!stale_exists);

        // Verify Bucket A exact aggregation (2 usage + 1 error = 3 requests, 1 error, 200 in, 100 out, $0.04)
        let row_a = sqlx::query(
            "SELECT request_count, error_count, input_tokens, output_tokens, actual_cost, ttft_sum_ms, ttft_count, duration_sum_ms FROM usage_rollups_hourly WHERE hour_bucket = $1 AND team_id = $2 AND group_id = $3 AND model = 'gpt-both'",
        )
        .bind(win_start)
        .bind(seed.team_id)
        .bind(seed.group_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row_a.get::<i64, _>("request_count"), 3);
        assert_eq!(row_a.get::<i64, _>("error_count"), 1);
        assert_eq!(row_a.get::<i64, _>("input_tokens"), 200);
        assert_eq!(row_a.get::<i64, _>("output_tokens"), 100);
        assert_eq!(row_a.get::<Decimal, _>("actual_cost"), Decimal::from_str("0.04").unwrap());
        assert_eq!(row_a.get::<i64, _>("ttft_sum_ms"), 40);
        assert_eq!(row_a.get::<i64, _>("ttft_count"), 2);
        assert_eq!(row_a.get::<i64, _>("duration_sum_ms"), 200);

        // Verify Bucket B (error-only, team_id = 0)
        let (rc_b, ec_b): (i64, i64) = sqlx::query_as(
            "SELECT request_count, error_count FROM usage_rollups_hourly WHERE hour_bucket = $1 AND team_id = 0 AND group_id = $2 AND model = 'gpt-err-only'",
        )
        .bind(win_start)
        .bind(seed.group_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!((rc_b, ec_b), (1, 1));

        // Empty range returns 0
        let empty_start = chrono::DateTime::parse_from_rfc3339("2022-01-01T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(
            rebuild_hourly_rollups(&pool, empty_start, empty_start + ChronoDuration::hours(1))
                .await
                .unwrap(),
            0
        );

        // Clean up test rows in default partitions for 2025-05-01
        let _ = sqlx::query("DELETE FROM usage_logs WHERE created_at >= $1 AND created_at < $2")
            .bind(win_start)
            .bind(win_end)
            .execute(&pool)
            .await;
        let _ = sqlx::query("DELETE FROM ops_error_logs WHERE created_at >= $1 AND created_at < $2")
            .bind(win_start)
            .bind(win_end)
            .execute(&pool)
            .await;
        let _ = sqlx::query("DELETE FROM usage_rollups_hourly WHERE hour_bucket = $1")
            .bind(win_start)
            .execute(&pool)
            .await;
    }

    #[tokio::test]
    async fn test_repos_database_error_branches_on_closed_pool() {
        let closed = closed_db_pool().await;
        let key = derive_aes_key("k");
        let now = Utc::now();

        assert!(load_runtime_settings(&closed).await.is_err());
        assert!(save_runtime_settings(&closed, &RuntimeSettings::default(), None).await.is_err());
        assert!(load_or_create_secret(&closed, "k", "v").await.is_err());
        assert!(record_audit_log(&closed, None, "a@b.c", "act", "t", None, serde_json::json!({}), None).await.is_err());
        assert!(load_model_pricing_overrides(&closed).await.is_err());
        assert!(load_api_key_auth_by_hash(&closed, &[0u8; 32]).await.is_err());
        assert!(load_user_quota_state(&closed, 1).await.is_err());
        assert!(load_api_key_quota_state(&closed, 1).await.is_err());
        assert!(load_scheduler_pool_data(&closed, &key).await.is_err());
        assert!(auto_pause_expired_accounts(&closed).await.is_err());
        assert!(set_account_temp_unschedulable(&closed, 1, now, "r").await.is_err());
        assert!(set_account_rate_limited(&closed, 1, now).await.is_err());
        assert!(set_account_overload(&closed, 1, now).await.is_err());
        assert!(set_account_error(&closed, 1, "e").await.is_err());
        assert!(update_account_codex_extra(&closed, 1, serde_json::json!({}), None).await.is_err());
        assert!(cleanup_stale_tables(&closed).await.is_err());
        assert!(rebuild_hourly_rollups(&closed, now, now + ChronoDuration::hours(1)).await.is_err());
    }
}
