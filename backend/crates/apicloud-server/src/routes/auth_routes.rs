use apicloud_core::config::EmailVerificationMode;
use apicloud_core::crypto::{
    constant_time_eq, derive_hmac_subkey, generate_otp_6digits, hmac_sha256,
};
use apicloud_core::domain::SystemRole;
use apicloud_core::error::AppError;
use apicloud_core::validation::{
    business_day_midnight_epoch, business_week_monday_midnight_epoch, effective_calendar_usage,
    effective_rolling_5h_usage, validate_registration_email,
};
use apicloud_redis::cache::{InvalidationEvent, publish_invalidation};
use apicloud_redis::state::check_ip_rate_limit;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::Json;
use chrono::{Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::Row;
use tracing::{info, warn};

use crate::auth::{
    AuthUser, OptionalPeerAddr, extract_real_ip_with_peer, hash_password, issue_jwt,
    verify_password,
};
use crate::http_error::ApiResult;
use crate::state::AppState;

pub async fn get_public_settings(State(state): State<AppState>) -> ApiResult<Json<serde_json::Value>> {
    let s = state.settings.load();
    Ok(Json(json!({
        "site_name": s.site_name,
        "public_status_enabled": s.public_status_enabled,
        "registration_enabled": s.registration.enabled,
        "allowed_email_domains": s.registration.allowed_email_domains,
        "curated_monitor_models": s.curated_monitor_models,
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
    Json(req): Json<SendVerifyCodeReq>,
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

    // Always-enforced DB domain allowlist for registration (fail-closed if empty!)
    let email = validate_registration_email(&req.email, &settings.registration.allowed_email_domains)?;

    if req.purpose == "register" {
        // Unconditional full-table check: one account per email permanently!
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

    // Deliver first (before consuming cooldown or inserting DB row) so SMTP failure does not trap user in 60s cooldown (F-093)
    let code = generate_otp_6digits();
    match state.cfg.email_verification_mode {
        EmailVerificationMode::DevLog => {
            if !check_ip_rate_limit(&state.redis, "otp_email_cd", &email, 1, 60).await? {
                return Err(AppError::rate_limited(
                    "OTP_COOLDOWN",
                    "Please wait 60 seconds before requesting another code",
                    Some(60),
                )
                .into());
            }
            info!(email = %email, code = %code, purpose = %req.purpose, "DEV_LOG OTP verification code (non-production mode)");
        }
        EmailVerificationMode::Smtp => {
            if !check_ip_rate_limit(&state.redis, "otp_email_cd", &email, 1, 60).await? {
                return Err(AppError::rate_limited(
                    "OTP_COOLDOWN",
                    "Please wait 60 seconds before requesting another code",
                    Some(60),
                )
                .into());
            }
            if let Err(e) = send_smtp_otp(&state, &email, &code).await {
                // Release cooldown key on SMTP failure so user can retry immediately
                let mut conn = state.redis.manager();
                let _: Result<i64, _> = redis::cmd("DEL")
                    .arg(format!("ratelimit:otp_email_cd:{email}"))
                    .query_async(&mut conn)
                    .await;
                return Err(e.into());
            }
        }
    }

    let otp_key = derive_hmac_subkey(&state.aes_key, "otp");
    let code_hash = hmac_sha256(&otp_key, &format!("{}:{}:{}", email, req.purpose, code));
    let expires_at = Utc::now() + Duration::minutes(10);

    sqlx::query(
        r#"
        INSERT INTO email_verifications (email, purpose, code_hash, expires_at, request_ip)
        VALUES ($1, $2, $3, $4, $5)
        "#,
    )
    .bind(&email)
    .bind(&req.purpose)
    .bind(&code_hash)
    .bind(expires_at)
    .bind(&client_ip)
    .execute(&state.db)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;

    Ok(Json(json!({
        "sent": true,
        "expires_in_seconds": 600
    })))
}

async fn send_smtp_otp(state: &AppState, to_email: &str, code: &str) -> Result<(), AppError> {
    use lettre::transport::smtp::authentication::Credentials;
    use lettre::{AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor};

    let from = state.cfg.smtp.from.clone();
    let email_msg = Message::builder()
        .from(
            from.parse()
                .map_err(|e| AppError::Internal(anyhow::anyhow!("Invalid SMTP_FROM: {e}")))?,
        )
        .to(to_email
            .parse()
            .map_err(|e| AppError::bad_request("INVALID_EMAIL", format!("Invalid recipient: {e}")))?)
        .subject("APICloud Verification Code")
        .body(format!(
            "Your APICloud verification code is: {code}\n\nThis code expires in 10 minutes. Do not share it with anyone."
        ))
        .map_err(|e| AppError::Internal(anyhow::anyhow!("Build email failed: {e}")))?;

    let mut builder = AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(&state.cfg.smtp.host)
        .map_err(|e| AppError::Internal(anyhow::anyhow!("SMTP relay init failed: {e}")))?
        .port(state.cfg.smtp.port);

    if !state.cfg.smtp.username.is_empty() {
        builder = builder.credentials(Credentials::new(
            state.cfg.smtp.username.clone(),
            state.cfg.smtp.password.clone(),
        ));
    }

    let mailer = builder.build();
    mailer
        .send(email_msg)
        .await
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
    Json(req): Json<RegisterReq>,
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
        return Err(AppError::forbidden("REGISTRATION_DISABLED", "Registration is disabled").into());
    }

    // Strict always-on DB domain allowlist check + ASCII validation
    let email = validate_registration_email(&req.email, &settings.registration.allowed_email_domains)?;

    let pw_chars = req.password.chars().count();
    if !(8..=128).contains(&pw_chars) {
        return Err(AppError::bad_request(
            "WEAK_PASSWORD",
            "Password must be between 8 and 128 characters",
        )
        .into());
    }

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

    // Serialize OTP verification attempts with row lock (F-004)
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
        return Err(AppError::bad_request("OTP_REQUIRED", "Please request a verification code first").into());
    };
    let vid: i64 = r.get("id");
    let stored_hash: Vec<u8> = r.get("code_hash");
    let attempts: i32 = r.get("attempts");
    let max_attempts: i32 = r.get("max_attempts");
    let expires_at: chrono::DateTime<Utc> = r.get("expires_at");
    let consumed_at: Option<chrono::DateTime<Utc>> = r.get("consumed_at");

    if consumed_at.is_some() || expires_at <= Utc::now() {
        return Err(AppError::bad_request("OTP_EXPIRED", "Verification code has expired or been used").into());
    }
    if attempts >= max_attempts {
        return Err(AppError::bad_request("OTP_MAX_ATTEMPTS", "Too many failed verification attempts").into());
    }

    let otp_key = derive_hmac_subkey(&state.aes_key, "otp");
    let expected_hash = hmac_sha256(
        &otp_key,
        &format!("{email}:register:{}", req.verification_code.trim()),
    );
    // Legacy compatibility for in-flight OTPs issued right before upgrade
    let legacy_hash = hmac_sha256(
        &state.aes_key,
        &format!("{email}:register:{}", req.verification_code.trim()),
    );
    let hashes_match =
        constant_time_eq(&stored_hash, &expected_hash) || constant_time_eq(&stored_hash, &legacy_hash);
    if !hashes_match {
        let _ = sqlx::query(
            "UPDATE email_verifications SET attempts = attempts + 1 WHERE id = $1 AND attempts < max_attempts",
        )
        .bind(vid)
        .execute(&mut *tx)
        .await;
        let _ = tx.commit().await;
        return Err(AppError::bad_request("OTP_INVALID", "Invalid verification code").into());
    }

    let pw_hash = hash_password(&req.password)?;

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

    // Permanent single-account-per-email enforced by DB UNIQUE(email)
    // New user starts as `pending_team` with `quota_limit_7d = 0` (fail-closed!) and `quota_customized = FALSE`
    let inserted = sqlx::query(
        r#"
        INSERT INTO users (email, username, password_hash, role, status, quota_limit_7d, concurrency_limit, quota_customized)
        VALUES ($1, $2, $3, 'member', 'pending_team', 0, 5, FALSE)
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

    let token = issue_jwt(
        &state.jwt_secret,
        user_id,
        &email,
        SystemRole::Member,
        token_version,
        state.cfg.jwt_expire_hours,
    )?;

    Ok(Json(json!({
        "token": token,
        "user": {
            "id": user_id,
            "email": email,
            "username": username,
            "role": "member",
            "status": "pending_team",
            "team": null
        }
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
    Json(req): Json<LoginReq>,
) -> ApiResult<Json<serde_json::Value>> {
    let client_ip = extract_real_ip_with_peer(&headers, state.cfg.trust_proxy_headers, peer);
    let email = req.email.trim().to_ascii_lowercase();

    if !check_ip_rate_limit(&state.redis, "login_ip", &client_ip, 20, 300).await?
        || !check_ip_rate_limit(&state.redis, "login_email", &email, 10, 300).await?
    {
        return Err(AppError::rate_limited(
            "LOGIN_RATE_LIMITED",
            "Too many login attempts, please try again shortly",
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
        return Err(AppError::unauthorized("INVALID_CREDENTIALS", "Invalid email or password").into());
    };

    let pw_hash: String = r.get("password_hash");
    if !verify_password(&req.password, &pw_hash) {
        return Err(AppError::unauthorized("INVALID_CREDENTIALS", "Invalid email or password").into());
    }

    let status: String = r.get("status");
    if status == "disabled" {
        return Err(AppError::forbidden("USER_DISABLED", "Account has been disabled").into());
    }

    let user_id: i64 = r.get("id");
    let role_str: String = r.get("role");
    let role = SystemRole::from_db(&role_str);
    let token_version: i32 = r.get("token_version");

    let _ = sqlx::query("UPDATE users SET last_login_at = now() WHERE id = $1")
        .bind(user_id)
        .execute(&state.db)
        .await;

    let token = issue_jwt(
        &state.jwt_secret,
        user_id,
        &email,
        role,
        token_version,
        state.cfg.jwt_expire_hours,
    )?;

    let profile = load_user_profile_json(&state, user_id).await?;
    Ok(Json(json!({
        "token": token,
        "user": profile,
    })))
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
    user: AuthUser,
    Json(req): Json<UpdateProfileReq>,
) -> ApiResult<Json<serde_json::Value>> {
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
    user: AuthUser,
    Json(req): Json<ChangePasswordReq>,
) -> ApiResult<Json<serde_json::Value>> {
    let pw_chars = req.new_password.chars().count();
    if !(8..=128).contains(&pw_chars) {
        return Err(AppError::bad_request(
            "WEAK_PASSWORD",
            "New password must be between 8 and 128 characters",
        )
        .into());
    }
    let row: Option<(String,)> =
        sqlx::query_as("SELECT password_hash FROM users WHERE id = $1 AND deleted_at IS NULL")
            .bind(user.user_id)
            .fetch_optional(&state.db)
            .await
            .map_err(|e| AppError::Database(e.to_string()))?;
    let Some((pw_hash,)) = row else {
        return Err(AppError::unauthorized("USER_NOT_FOUND", "User account no longer exists").into());
    };
    if !verify_password(&req.current_password, &pw_hash) {
        return Err(AppError::unauthorized("WRONG_PASSWORD", "Current password is incorrect").into());
    }
    let next_hash = hash_password(&req.new_password)?;
    let updated: Option<(i32,)> = sqlx::query_as(
        "UPDATE users SET password_hash = $2, token_version = token_version + 1, updated_at = now() WHERE id = $1 AND deleted_at IS NULL RETURNING token_version",
    )
    .bind(user.user_id)
    .bind(&next_hash)
    .fetch_optional(&state.db)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;
    let Some((next_tv,)) = updated else {
        return Err(AppError::unauthorized("USER_NOT_FOUND", "User account no longer exists").into());
    };

    state.caches.invalidate_all_auth();
    if let Err(e) = publish_invalidation(&state.redis, &InvalidationEvent::AuthAll).await {
        warn!(user_id = user.user_id, error = %e, "Failed to broadcast AuthAll after password change");
    }

    let next_token = issue_jwt(
        &state.jwt_secret,
        user.user_id,
        &user.email,
        user.role,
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
    let r = sqlx::query(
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
    .fetch_one(&state.db)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;

    let team = r.get::<Option<i64>, _>("active_team_id").map(|tid| TeamMembershipDto {
        team_id: tid,
        team_name: r.get::<Option<String>, _>("team_name").unwrap_or_default(),
        team_slug: r.get::<Option<String>, _>("team_slug").unwrap_or_default(),
        team_role: r.get::<Option<String>, _>("team_role").unwrap_or_else(|| "member".into()),
        join_status: r.get::<Option<String>, _>("join_status").unwrap_or_else(|| "pending".into()),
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
