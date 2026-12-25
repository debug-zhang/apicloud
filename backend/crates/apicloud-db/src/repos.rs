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
                    OR t.default_group_id = k.group_id
                ) THEN t.id
                WHEN u.role = 'admin' THEN NULL
                ELSE t.id
            END AS team_id,
            (
                u.role = 'admin'
                OR tm.team_id IS NULL
                OR (t.id IS NOT NULL AND t.status = 'active')
            ) AS team_active,
            (
                u.role = 'admin'
                OR (
                    t.id IS NOT NULL
                    AND t.status = 'active'
                    AND (
                        EXISTS (SELECT 1 FROM team_groups tg WHERE tg.team_id = t.id AND tg.group_id = k.group_id)
                        OR t.default_group_id = k.group_id
                    )
                )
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
pub async fn update_account_codex_extra(
    pool: &PgPool,
    account_id: i64,
    patch: serde_json::Value,
    subscription_expires_at: Option<DateTime<Utc>>,
) -> AppResult<()> {
    sqlx::query(
        r#"
        UPDATE accounts
        SET extra = COALESCE(extra, '{}'::jsonb) || $2::jsonb,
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
