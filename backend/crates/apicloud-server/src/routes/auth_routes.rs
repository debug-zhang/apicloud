use apicloud_core::config::EmailVerificationMode;
use apicloud_core::crypto::{
    constant_time_eq, derive_hmac_subkey, generate_otp_6digits, hmac_sha256,
};
use apicloud_core::domain::SystemRole;
use apicloud_core::error::AppError;
use apicloud_core::validation::{
    business_day_midnight_epoch, business_week_monday_midnight_epoch, effective_calendar_usage,
    effective_rolling_5h_usage, reject_nul_bytes, validate_registration_email,
};
use apicloud_db::repos::record_audit_log;
use apicloud_redis::cache::InvalidationEvent;
use apicloud_redis::state::check_ip_rate_limit;
use axum::Json;
use axum::extract::State;
use axum::http::HeaderMap;
use chrono::{Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::Row;
use std::sync::LazyLock;
use tracing::{info, warn};

use crate::auth::{
    AuthUser, OptionalPeerAddr, dummy_verify_password_async, extract_real_ip_with_peer,
    hash_password_async, issue_jwt, verify_password_async,
};
use crate::http_error::{ApiResult, AppJson};
use crate::state::AppState;

pub async fn get_public_settings(
    State(state): State<AppState>,
) -> ApiResult<Json<serde_json::Value>> {
    let s = state.settings.load();
    // R2-148: Do not expose allowlisted email domains or monitor models when those features are disabled.
    let allowed_domains = if s.registration.enabled {
        s.registration.allowed_email_domains.clone()
    } else {
        Vec::new()
    };
    let monitor_models = if s.public_status_enabled {
        s.curated_monitor_models.clone()
    } else {
        Vec::new()
    };
    Ok(Json(json!({
        "site_name": s.site_name,
        "public_status_enabled": s.public_status_enabled,
        "registration_enabled": s.registration.enabled,
        "allowed_email_domains": allowed_domains,
        "curated_monitor_models": monitor_models,
    })))
}

#[derive(Debug, Deserialize)]
pub struct SendVerifyCodeReq {
    pub email: String,
    #[serde(default = "default_purpose")]
    pub purpose: String,
}

fn default_purpose() -> String {
    "register".to_string()
}

pub async fn send_verify_code(
    State(state): State<AppState>,
    OptionalPeerAddr(peer): OptionalPeerAddr,
    headers: HeaderMap,
    AppJson(req): AppJson<SendVerifyCodeReq>,
) -> ApiResult<Json<serde_json::Value>> {
    let client_ip = extract_real_ip_with_peer(&headers, state.cfg.trust_proxy_headers, peer);
    if !check_ip_rate_limit(&state.redis, "otp_send", &client_ip, 5, 600).await? {
        return Err(AppError::rate_limited(
            "OTP_RATE_LIMITED",
            "Too many verification code requests, please try again later",
            Some(60),
        )
        .into());
    }

    if req.purpose != "register" {
        return Err(AppError::bad_request(
            "INVALID_PURPOSE",
            "Only registration verification codes are supported",
        )
        .into());
    }

    let settings = state.settings.load();
    if !settings.registration.enabled {
        return Err(AppError::forbidden(
            "REGISTRATION_DISABLED",
            "Registration is currently disabled",
        )
        .into());
    }

    let email =
        validate_registration_email(&req.email, &settings.registration.allowed_email_domains)?;

    let exists: Option<(i64,)> = sqlx::query_as("SELECT id FROM users WHERE email = $1")
        .bind(&email)
        .fetch_optional(&state.db)
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;
    if exists.is_some() {
        return Err(AppError::conflict(
            "EMAIL_ALREADY_REGISTERED",
            "This email address has already been registered",
        )
        .into());
    }

    if state.cfg.email_verification_mode == EmailVerificationMode::Smtp
        && state.cfg.smtp.host.is_empty()
    {
        return Err(AppError::service_unavailable(
            apicloud_core::error::ErrorPhase::Internal,
            "SMTP_NOT_CONFIGURED",
            "Email delivery service is not configured yet",
            None,
        )
        .into());
    }

    // R2-248: Enforce per-email daily cap (10/day) in addition to 60s cooldown.
    if !check_ip_rate_limit(&state.redis, "otp_email_daily", &email, 10, 86_400).await? {
        return Err(AppError::rate_limited(
            "OTP_DAILY_LIMIT",
            "Daily verification code limit reached for this email address",
            Some(3600),
        )
        .into());
    }

    // R2-148: Tokenized 60s cooldown key using SET NX EX so failure rollback uses CAS (never deletes another request's key).
    let cd_key = format!("ratelimit:otp_email_cd:{email}");
    let cd_token = uuid::Uuid::new_v4().to_string();
    let cd_set: Option<String> = {
        let mut conn = state.redis.manager();
        redis::cmd("SET")
            .arg(&cd_key)
            .arg(&cd_token)
            .arg("NX")
            .arg("EX")
            .arg(60)
            .query_async(&mut conn)
            .await
            .map_err(|e| AppError::Redis(format!("OTP cooldown error: {e}")))?
    };
    if cd_set.is_none() {
        return Err(AppError::rate_limited(
            "OTP_COOLDOWN",
            "Please wait 60 seconds before requesting another code",
            Some(60),
        )
        .into());
    }

    let code = generate_otp_6digits();
    let otp_key = derive_hmac_subkey(state.aes_key_ref(), "otp");
    let code_hash = hmac_sha256(&otp_key, &format!("{}:{}:{}", email, req.purpose, code));
    let expires_at = Utc::now() + Duration::minutes(10);

    // R2-148 / R2-257: Persist OTP in PG FIRST (invalidating previous unconsumed OTPs for this email),
    // then deliver via SMTP; if SMTP fails, mark the newly created row consumed and CAS-release cooldown!
    let inserted_id: i64 = {
        let mut tx = state
            .db
            .begin()
            .await
            .map_err(|e| AppError::Database(e.to_string()))?;
        sqlx::query(
            "UPDATE email_verifications SET consumed_at = now() WHERE email = $1 AND purpose = $2 AND consumed_at IS NULL",
        )
        .bind(&email)
        .bind(&req.purpose)
        .execute(&mut *tx)
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;
        let id: i64 = sqlx::query_scalar(
            r#"
            INSERT INTO email_verifications (email, purpose, code_hash, expires_at, request_ip)
            VALUES ($1, $2, $3, $4, $5)
            RETURNING id
            "#,
        )
        .bind(&email)
        .bind(&req.purpose)
        .bind(&code_hash)
        .bind(expires_at)
        .bind(&client_ip)
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;
        tx.commit()
            .await
            .map_err(|e| AppError::Database(e.to_string()))?;
        id
    };

    match state.cfg.email_verification_mode {
        EmailVerificationMode::DevLog => {
            info!(email = %email, code = %code, purpose = %req.purpose, "DEV_LOG OTP verification code (non-production mode)");
        }
        EmailVerificationMode::Smtp => {
            if let Err(e) = send_smtp_otp(&state, &email, &code).await {
                let _ = sqlx::query(
                    "UPDATE email_verifications SET consumed_at = now() WHERE id = $1",
                )
                .bind(inserted_id)
                .execute(&state.db)
                .await;
                // CAS delete cooldown key only if our token still owns it
                let mut conn = state.redis.manager();
                let _: Result<i64, _> = OTP_COOLDOWN_DEL_SCRIPT
                    .key(&cd_key)
                    .arg(&cd_token)
                    .invoke_async(&mut conn)
                    .await;
                return Err(e.into());
            }
        }
    }

    Ok(Json(json!({
        "sent": true,
        "expires_in_seconds": 600
    })))
}

static OTP_COOLDOWN_DEL_SCRIPT: LazyLock<redis::Script> = LazyLock::new(|| {
    redis::Script::new(
        "if redis.call('GET', KEYS[1]) == ARGV[1] then return redis.call('DEL', KEYS[1]) else return 0 end",
    )
});

async fn send_smtp_otp(state: &AppState, to_email: &str, code: &str) -> Result<(), AppError> {
    use lettre::transport::smtp::authentication::Credentials;
    use lettre::{AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor};

    let from = state.cfg.smtp.from.clone();
    let email_msg = Message::builder()
        .from(
            from.parse()
                .map_err(|e| AppError::Internal(anyhow::anyhow!("Invalid SMTP_FROM: {e}")))?,
        )
        .to(to_email.parse().map_err(|e| {
            warn!(error = %e, "Invalid OTP recipient email address");
            AppError::bad_request("INVALID_EMAIL", "Invalid recipient email address")
        })?)
        .subject("APICloud Verification Code")
        .body(format!(
            "Your APICloud verification code is: {code}\n\nThis code expires in 10 minutes. Do not share it with anyone."
        ))
        .map_err(|e| AppError::Internal(anyhow::anyhow!("Build email failed: {e}")))?;

    // R2-056 / R2-265: Support implicit TLS (SMTPS port 465) via `relay()` as well as STARTTLS (`starttls_relay()`).
    let mut builder = if state.cfg.smtp.port == 465 {
        AsyncSmtpTransport::<Tokio1Executor>::relay(&state.cfg.smtp.host)
    } else {
        AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(&state.cfg.smtp.host)
    }
    .map_err(|e| AppError::Internal(anyhow::anyhow!("SMTP relay init failed: {e}")))?
    .port(state.cfg.smtp.port)
    .timeout(Some(std::time::Duration::from_secs(10)));

    if !state.cfg.smtp.username.is_empty() {
        builder = builder.credentials(Credentials::new(
            state.cfg.smtp.username.clone(),
            state.cfg.smtp.password.clone(),
        ));
    }

    let mailer = builder.build();
    // R2-248: Enforce hard 15s outer timeout around SMTP delivery.
    tokio::time::timeout(std::time::Duration::from_secs(15), mailer.send(email_msg))
        .await
        .map_err(|_| {
            AppError::gateway_timeout("SMTP_TIMEOUT", "Verification email delivery timed out")
        })?
        .map_err(|e| AppError::Internal(anyhow::anyhow!("SMTP send failed: {e}")))?;
    Ok(())
}

#[derive(Debug, Deserialize)]
pub struct RegisterReq {
    pub email: String,
    pub password: String,
    pub username: Option<String>,
    pub verification_code: String,
}

pub async fn register(
    State(state): State<AppState>,
    OptionalPeerAddr(peer): OptionalPeerAddr,
    headers: HeaderMap,
    AppJson(req): AppJson<RegisterReq>,
) -> ApiResult<Json<serde_json::Value>> {
    let client_ip = extract_real_ip_with_peer(&headers, state.cfg.trust_proxy_headers, peer);
    if !check_ip_rate_limit(&state.redis, "register", &client_ip, 5, 600).await? {
        return Err(AppError::rate_limited(
            "REGISTER_RATE_LIMITED",
            "Too many registration attempts, please try again later",
            Some(60),
        )
        .into());
    }

    let settings = state.settings.load();
    if !settings.registration.enabled {
        return Err(
            AppError::forbidden("REGISTRATION_DISABLED", "Registration is disabled").into(),
        );
    }

    let email =
        validate_registration_email(&req.email, &settings.registration.allowed_email_domains)?;

    // R2-248: Per-email rate limit on registration attempts.
    if !check_ip_rate_limit(&state.redis, "register_email", &email, 8, 600).await? {
        return Err(AppError::rate_limited(
            "REGISTER_RATE_LIMITED",
            "Too many registration attempts for this email",
            Some(60),
        )
        .into());
    }

    let pw_chars = req.password.chars().count();
    if !(8..=128).contains(&pw_chars) {
        return Err(AppError::bad_request(
            "WEAK_PASSWORD",
            "Password must be between 8 and 128 characters",
        )
        .into());
    }
    reject_nul_bytes("verification_code", &req.verification_code)?;

    let username = match req.username {
        Some(raw) => {
            let trimmed = raw.trim().to_string();
            if trimmed.is_empty() {
                email.split('@').next().unwrap_or("user").to_string()
            } else {
                let char_len = trimmed.chars().count();
                if char_len > 64 || trimmed.chars().any(|c| c.is_control()) {
                    return Err(AppError::bad_request(
                        "INVALID_USERNAME",
                        "Display name must be 1-64 printable characters",
                    )
                    .into());
                }
                trimmed
            }
        }
        None => email.split('@').next().unwrap_or("user").to_string(),
    };

    // R2-011 / R2-248: Pre-compute Argon2id hash OFF the async worker and OUTSIDE the FOR UPDATE transaction!
    let pw_hash = hash_password_async(req.password.clone()).await?;

    let mut tx = state
        .db
        .begin()
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    let row = sqlx::query(
        r#"
        SELECT id, code_hash, attempts, max_attempts, expires_at, consumed_at
        FROM email_verifications
        WHERE email = $1 AND purpose = 'register'
        ORDER BY created_at DESC LIMIT 1
        FOR UPDATE
        "#,
    )
    .bind(&email)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;

    let Some(r) = row else {
        return Err(AppError::bad_request(
            "OTP_REQUIRED",
            "Please request a verification code first",
        )
        .into());
    };
    let vid: i64 = r.get("id");
    let stored_hash: Vec<u8> = r.get("code_hash");
    let attempts: i32 = r.get("attempts");
    let max_attempts: i32 = r.get("max_attempts");
    let expires_at: chrono::DateTime<Utc> = r.get("expires_at");
    let consumed_at: Option<chrono::DateTime<Utc>> = r.get("consumed_at");

    if consumed_at.is_some() || expires_at <= Utc::now() {
        return Err(AppError::bad_request(
            "OTP_EXPIRED",
            "Verification code has expired or been used",
        )
        .into());
    }
    if attempts >= max_attempts {
        return Err(AppError::bad_request(
            "OTP_MAX_ATTEMPTS",
            "Too many failed verification attempts",
        )
        .into());
    }

    // R2-148: Strictly verify domain-separated OTP HMAC subkey (legacy fallback removed).
    let otp_key = derive_hmac_subkey(state.aes_key_ref(), "otp");
    let expected_hash = hmac_sha256(
        &otp_key,
        &format!("{email}:register:{}", req.verification_code.trim()),
    );
    if !constant_time_eq(&stored_hash, &expected_hash) {
        // R2-257: Propagate attempt-increment & commit failures explicitly instead of silently ignoring.
        sqlx::query(
            "UPDATE email_verifications SET attempts = attempts + 1 WHERE id = $1 AND attempts < max_attempts",
        )
        .bind(vid)
        .execute(&mut *tx)
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;
        tx.commit()
            .await
            .map_err(|e| AppError::Database(e.to_string()))?;
        return Err(AppError::bad_request("OTP_INVALID", "Invalid verification code").into());
    }

    let consumed = sqlx::query(
        "UPDATE email_verifications SET consumed_at = now() WHERE id = $1 AND consumed_at IS NULL",
    )
    .bind(vid)
    .execute(&mut *tx)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;
    if consumed.rows_affected() == 0 {
        return Err(AppError::bad_request("OTP_USED", "Verification code already used").into());
    }

    // New user starts as `pending_team` with `quota_limit_7d = 0`, `quota_customized = FALSE`, `initial_zero_lifted = FALSE` (R2-001).
    let inserted = sqlx::query(
        r#"
        INSERT INTO users (email, username, password_hash, role, status, quota_limit_7d, concurrency_limit, quota_customized, initial_zero_lifted)
        VALUES ($1, $2, $3, 'member', 'pending_team', 0, 5, FALSE, FALSE)
        RETURNING id, token_version
        "#,
    )
    .bind(&email)
    .bind(&username)
    .bind(&pw_hash)
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| {
        if e.to_string().contains("duplicate key") || e.to_string().contains("unique") {
            AppError::conflict(
                "EMAIL_ALREADY_REGISTERED",
                "This email address has already been registered",
            )
        } else {
            AppError::Database(e.to_string())
        }
    })?;

    let user_id: i64 = inserted.get("id");
    let token_version: i32 = inserted.get("token_version");
    tx.commit()
        .await
        .map_err(|e| AppError::Database(e.to_string()))?;

    // R2-129: Audit log user registration.
    if let Err(e) = record_audit_log(
        &state.db,
        Some(user_id),
        &email,
        "user.register",
        "user",
        Some(&user_id.to_string()),
        json!({ "email": email }),
        Some(&client_ip),
    )
    .await
    {
        warn!(user_id, error = %e, "Failed to record user.register audit log");
    }

    let token = issue_jwt(
        state.jwt_secret.as_str(),
        user_id,
        &email,
        SystemRole::Member,
        token_version,
        state.cfg.jwt_expire_hours,
    )?;

    // R2-088: Return complete `UserProfile` matching `/api/v1/auth/me`!
    let profile = load_user_profile_json(&state, user_id).await?;
    Ok(Json(json!({
        "token": token,
        "user": profile,
    })))
}

#[derive(Debug, Deserialize)]
pub struct LoginReq {
    pub email: String,
    pub password: String,
}

pub async fn login(
    State(state): State<AppState>,
    OptionalPeerAddr(peer): OptionalPeerAddr,
    headers: HeaderMap,
    AppJson(req): AppJson<LoginReq>,
) -> ApiResult<Json<serde_json::Value>> {
    let client_ip = extract_real_ip_with_peer(&headers, state.cfg.trust_proxy_headers, peer);
    let email = req.email.trim().to_ascii_lowercase();

    // R2-011 / R2-248: Guard against NUL bytes, control chars, and unbounded password/email sizes.
    if email.is_empty()
        || email.len() > 254
        || email.chars().any(|c| c.is_control())
        || req.password.is_empty()
        || req.password.len() > 256
    {
        return Err(
            AppError::unauthorized("INVALID_CREDENTIALS", "Invalid email or password").into(),
        );
    }

    // R2-011: Rate-limit by IP and by failed `(email, ip)` pairs so attackers cannot lock out a victim's email globally.
    if !check_ip_rate_limit(&state.redis, "login_ip", &client_ip, 30, 300).await? {
        return Err(AppError::rate_limited(
            "LOGIN_RATE_LIMITED",
            "Too many login attempts, please try again shortly",
            Some(60),
        )
        .into());
    }
    let fail_key = format!("ratelimit:login_fail:{client_ip}:{email}");
    let fail_count: i64 = {
        let mut conn = state.redis.manager();
        redis::cmd("GET")
            .arg(&fail_key)
            .query_async::<Option<i64>>(&mut conn)
            .await
            .unwrap_or(None)
            .unwrap_or(0)
    };
    if fail_count >= 10 {
        return Err(AppError::rate_limited(
            "LOGIN_RATE_LIMITED",
            "Too many failed login attempts, please try again in 5 minutes",
            Some(60),
        )
        .into());
    }

    let row = sqlx::query(
        r#"
        SELECT id, email, username, password_hash, role, status, token_version
        FROM users WHERE email = $1 AND deleted_at IS NULL
        "#,
    )
    .bind(&email)
    .fetch_optional(&state.db)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;

    let Some(r) = row else {
        // R2-011: Execute timing-equalized dummy Argon2 check for unknown emails.
        dummy_verify_password_async(req.password).await;
        increment_login_fail(&state, &fail_key).await;
        return Err(
            AppError::unauthorized("INVALID_CREDENTIALS", "Invalid email or password").into(),
        );
    };

    let pw_hash: String = r.get("password_hash");
    if !verify_password_async(req.password.clone(), pw_hash).await? {
        increment_login_fail(&state, &fail_key).await;
        return Err(
            AppError::unauthorized("INVALID_CREDENTIALS", "Invalid email or password").into(),
        );
    }

    let status: String = r.get("status");
    if status == "disabled" {
        return Err(AppError::forbidden("USER_DISABLED", "Account has been disabled").into());
    }

    let user_id: i64 = r.get("id");
    let role_str: String = r.get("role");
    let role = SystemRole::from_db(&role_str);
    // R2-019 / BE-21: Administrators must strictly be `active` (never `pending_team`) at login too.
    if role == SystemRole::Admin && status != "active" {
        return Err(AppError::forbidden(
            "ADMIN_INACTIVE",
            "Administrator account is not active",
        )
        .into());
    }
    let token_version: i32 = r.get("token_version");

    // Clear per-(ip, email) failure counter on successful login
    {
        let mut conn = state.redis.manager();
        let _: Result<i64, _> = redis::cmd("DEL").arg(&fail_key).query_async(&mut conn).await;
    }

    let _ = sqlx::query("UPDATE users SET last_login_at = now() WHERE id = $1")
        .bind(user_id)
        .execute(&state.db)
        .await;

    // R2-129: Audit log successful login.
    if let Err(e) = record_audit_log(
        &state.db,
        Some(user_id),
        &email,
        "user.login",
        "user",
        Some(&user_id.to_string()),
        json!({ "role": role.as_str() }),
        Some(&client_ip),
    )
    .await
    {
        warn!(user_id, error = %e, "Failed to record user.login audit log");
    }

    let token = issue_jwt(
        state.jwt_secret.as_str(),
        user_id,
        &email,
        role,
        token_version,
        state.cfg.jwt_expire_hours,
    )?;

    // R2-167: Flag default bootstrap administrator password so frontend displays a change-password banner.
    let must_change_password = role == SystemRole::Admin && req.password == "Admin123456!";

    let mut profile = load_user_profile_json(&state, user_id).await?;
    if let Some(obj) = profile.as_object_mut() {
        obj.insert(
            "must_change_password".into(),
            serde_json::Value::Bool(must_change_password),
        );
    }
    Ok(Json(json!({
        "token": token,
        "must_change_password": must_change_password,
        "user": profile,
    })))
}

static LOGIN_FAIL_INCR_SCRIPT: LazyLock<redis::Script> = LazyLock::new(|| {
    redis::Script::new(
        "local c = redis.call('INCR', KEYS[1]); if c == 1 or redis.call('TTL', KEYS[1]) < 0 then redis.call('EXPIRE', KEYS[1], 300) end; return c",
    )
});

async fn increment_login_fail(state: &AppState, fail_key: &str) {
    let mut conn = state.redis.manager();
    let _: Result<i64, _> = LOGIN_FAIL_INCR_SCRIPT
        .key(fail_key)
        .invoke_async(&mut conn)
        .await;
}

/// Server-side session revocation incrementing `token_version` and broadcasting `AuthAll` (R2-015).
pub async fn logout(
    State(state): State<AppState>,
    OptionalPeerAddr(peer): OptionalPeerAddr,
    headers: HeaderMap,
    user: AuthUser,
) -> ApiResult<Json<serde_json::Value>> {
    let client_ip = extract_real_ip_with_peer(&headers, state.cfg.trust_proxy_headers, peer);
    sqlx::query(
        "UPDATE users SET token_version = token_version + 1, updated_at = now() WHERE id = $1 AND deleted_at IS NULL",
    )
    .bind(user.user_id)
    .execute(&state.db)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;

    state.caches.invalidate_all_auth();
    state
        .publish_invalidation_cluster(&InvalidationEvent::AuthAll)
        .await;

    if let Err(e) = record_audit_log(
        &state.db,
        Some(user.user_id),
        &user.email,
        "user.logout",
        "user",
        Some(&user.user_id.to_string()),
        json!({}),
        Some(&client_ip),
    )
    .await
    {
        warn!(user_id = user.user_id, error = %e, "Failed to record user.logout audit log");
    }

    Ok(Json(json!({ "logged_out": true })))
}

pub async fn me(
    State(state): State<AppState>,
    user: AuthUser,
) -> ApiResult<Json<serde_json::Value>> {
    let profile = load_user_profile_json(&state, user.user_id).await?;
    Ok(Json(profile))
}

#[derive(Debug, Deserialize)]
pub struct UpdateProfileReq {
    pub username: String,
}

pub async fn update_profile(
    State(state): State<AppState>,
    OptionalPeerAddr(peer): OptionalPeerAddr,
    headers: HeaderMap,
    user: AuthUser,
    AppJson(req): AppJson<UpdateProfileReq>,
) -> ApiResult<Json<serde_json::Value>> {
    let client_ip = extract_real_ip_with_peer(&headers, state.cfg.trust_proxy_headers, peer);
    let username = req.username.trim();
    let char_len = username.chars().count();
    if char_len == 0 || char_len > 64 || username.chars().any(|c| c.is_control()) {
        return Err(AppError::bad_request(
            "INVALID_USERNAME",
            "Display name must be between 1 and 64 printable characters",
        )
        .into());
    }
    sqlx::query(
        "UPDATE users SET username = $2, updated_at = now() WHERE id = $1 AND deleted_at IS NULL",
    )
    .bind(user.user_id)
    .bind(username)
    .execute(&state.db)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;

    if let Err(e) = record_audit_log(
        &state.db,
        Some(user.user_id),
        &user.email,
        "user.update_profile",
        "user",
        Some(&user.user_id.to_string()),
        json!({ "username": username }),
        Some(&client_ip),
    )
    .await
    {
        warn!(user_id = user.user_id, error = %e, "Failed to record user.update_profile audit log");
    }

    let profile = load_user_profile_json(&state, user.user_id).await?;
    Ok(Json(profile))
}

#[derive(Debug, Deserialize)]
pub struct ChangePasswordReq {
    pub current_password: String,
    pub new_password: String,
}

pub async fn change_password(
    State(state): State<AppState>,
    OptionalPeerAddr(peer): OptionalPeerAddr,
    headers: HeaderMap,
    user: AuthUser,
    AppJson(req): AppJson<ChangePasswordReq>,
) -> ApiResult<Json<serde_json::Value>> {
    let client_ip = extract_real_ip_with_peer(&headers, state.cfg.trust_proxy_headers, peer);

    // R2-011: Per-user rate limit on password change and upper bound on current_password length.
    if !check_ip_rate_limit(
        &state.redis,
        "change_password",
        &user.user_id.to_string(),
        10,
        600,
    )
    .await?
    {
        return Err(AppError::rate_limited(
            "PASSWORD_CHANGE_RATE_LIMITED",
            "Too many password change attempts, please try again later",
            Some(60),
        )
        .into());
    }
    if req.current_password.len() > 256 {
        return Err(
            AppError::unauthorized("WRONG_PASSWORD", "Current password is incorrect").into(),
        );
    }

    let pw_chars = req.new_password.chars().count();
    if !(8..=128).contains(&pw_chars) {
        return Err(AppError::bad_request(
            "WEAK_PASSWORD",
            "New password must be between 8 and 128 characters",
        )
        .into());
    }

    let row: Option<(String, String)> = sqlx::query_as(
        "SELECT password_hash, status FROM users WHERE id = $1 AND deleted_at IS NULL",
    )
    .bind(user.user_id)
    .fetch_optional(&state.db)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;
    let Some((pw_hash, cur_status)) = row else {
        return Err(
            AppError::unauthorized("USER_NOT_FOUND", "User account no longer exists").into(),
        );
    };
    if cur_status == "disabled" {
        return Err(AppError::forbidden("USER_DISABLED", "Account has been disabled").into());
    }
    if !verify_password_async(req.current_password, pw_hash.clone()).await? {
        return Err(
            AppError::unauthorized("WRONG_PASSWORD", "Current password is incorrect").into(),
        );
    }

    let next_hash = hash_password_async(req.new_password).await?;

    // R2-257: Atomic CAS on `password_hash` + `status != 'disabled'` returning fresh DB `role` & `token_version`!
    let updated: Option<(String, i32)> = sqlx::query_as(
        r#"
        UPDATE users
        SET password_hash = $2, token_version = token_version + 1, updated_at = now()
        WHERE id = $1 AND deleted_at IS NULL AND status != 'disabled' AND password_hash = $3
        RETURNING role, token_version
        "#,
    )
    .bind(user.user_id)
    .bind(&next_hash)
    .bind(&pw_hash)
    .fetch_optional(&state.db)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;
    let Some((fresh_role_str, next_tv)) = updated else {
        return Err(AppError::conflict(
            "PASSWORD_CHANGED_CONCURRENTLY",
            "Password or account status changed concurrently; please retry",
        )
        .into());
    };

    state.caches.invalidate_all_auth();
    state
        .publish_invalidation_cluster(&InvalidationEvent::AuthAll)
        .await;

    if let Err(e) = record_audit_log(
        &state.db,
        Some(user.user_id),
        &user.email,
        "user.change_password",
        "user",
        Some(&user.user_id.to_string()),
        json!({}),
        Some(&client_ip),
    )
    .await
    {
        warn!(user_id = user.user_id, error = %e, "Failed to record user.change_password audit log");
    }

    let next_token = issue_jwt(
        state.jwt_secret.as_str(),
        user.user_id,
        &user.email,
        SystemRole::from_db(&fresh_role_str),
        next_tv,
        state.cfg.jwt_expire_hours,
    )?;
    Ok(Json(json!({ "updated": true, "token": next_token })))
}

#[derive(Debug, Serialize)]
pub struct TeamMembershipDto {
    pub team_id: i64,
    pub team_name: String,
    pub team_slug: String,
    pub team_role: String,
    pub join_status: String,
    pub default_group_id: Option<i64>,
}

pub async fn load_user_profile_json(
    state: &AppState,
    user_id: i64,
) -> Result<serde_json::Value, AppError> {
    // R2-143: Use `fetch_optional` so concurrent soft-delete returns clean 401 instead of 500 RowNotFound.
    let r_opt = sqlx::query(
        r#"
        SELECT u.id, u.email, u.username, u.role, u.status,
               u.quota_limit_5h, u.quota_limit_1d, u.quota_limit_7d, u.quota_limit_total,
               u.usage_5h, u.usage_1d, u.usage_7d, u.usage_total,
               u.window_5h_start, u.window_1d_start, u.window_7d_start,
               u.concurrency_limit, u.rpm_limit, u.last_login_at, u.created_at,
               tm.team_id, tm.team_role, tm.join_status,
               t.id AS active_team_id, t.name AS team_name, t.slug AS team_slug, t.default_group_id
        FROM users u
        LEFT JOIN team_members tm ON tm.user_id = u.id
        LEFT JOIN teams t ON t.id = tm.team_id AND t.deleted_at IS NULL
        WHERE u.id = $1 AND u.deleted_at IS NULL
        "#,
    )
    .bind(user_id)
    .fetch_optional(&state.db)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;

    let Some(r) = r_opt else {
        return Err(AppError::unauthorized(
            "USER_NOT_FOUND",
            "User account no longer exists",
        ));
    };

    let team = r
        .get::<Option<i64>, _>("active_team_id")
        .map(|tid| TeamMembershipDto {
            team_id: tid,
            team_name: r.get::<Option<String>, _>("team_name").unwrap_or_default(),
            team_slug: r.get::<Option<String>, _>("team_slug").unwrap_or_default(),
            team_role: r
                .get::<Option<String>, _>("team_role")
                .unwrap_or_else(|| "member".into()),
            join_status: r
                .get::<Option<String>, _>("join_status")
                .unwrap_or_else(|| "pending".into()),
            default_group_id: r.get("default_group_id"),
        });

    let now = Utc::now();
    let day_start = business_day_midnight_epoch(now, state.cfg.timezone);
    let week_start = business_week_monday_midnight_epoch(now, state.cfg.timezone);
    let w1: Option<chrono::DateTime<Utc>> = r.get("window_1d_start");
    let w7: Option<chrono::DateTime<Utc>> = r.get("window_7d_start");

    Ok(json!({
        "id": r.get::<i64, _>("id"),
        "email": r.get::<String, _>("email"),
        "username": r.get::<String, _>("username"),
        "role": r.get::<String, _>("role"),
        "status": r.get::<String, _>("status"),
        "concurrency_limit": r.get::<i32, _>("concurrency_limit"),
        "rpm_limit": r.get::<Option<i32>, _>("rpm_limit"),
        "quota": {
            "limit_5h": r.get::<Option<rust_decimal::Decimal>, _>("quota_limit_5h"),
            "limit_1d": r.get::<Option<rust_decimal::Decimal>, _>("quota_limit_1d"),
            "limit_7d": r.get::<Option<rust_decimal::Decimal>, _>("quota_limit_7d"),
            "limit_total": r.get::<Option<rust_decimal::Decimal>, _>("quota_limit_total"),
            "usage_5h": effective_rolling_5h_usage(
                r.get::<rust_decimal::Decimal, _>("usage_5h"),
                r.get::<Option<chrono::DateTime<Utc>>, _>("window_5h_start"),
                now,
            ),
            "usage_1d": effective_calendar_usage(r.get::<rust_decimal::Decimal, _>("usage_1d"), w1, day_start),
            "usage_7d": effective_calendar_usage(r.get::<rust_decimal::Decimal, _>("usage_7d"), w7, week_start),
            "usage_total": r.get::<rust_decimal::Decimal, _>("usage_total"),
            "window_5h_start": r.get::<Option<chrono::DateTime<Utc>>, _>("window_5h_start"),
            "window_1d_start": w1,
            "window_7d_start": w7,
        },
        "team": team,
        "last_login_at": r.get::<Option<chrono::DateTime<Utc>>, _>("last_login_at"),
        "created_at": r.get::<chrono::DateTime<Utc>, _>("created_at"),
    }))
}
