use apicloud_core::crypto::hash_api_key;
use apicloud_core::domain::{ApiKeyAuthSnapshot, SystemRole, TeamRole};
use apicloud_core::error::{AppError, AppResult};
use apicloud_core::validation::ip_matches_acl_entry;
use apicloud_db::repos::load_api_key_auth_by_hash;
use argon2::password_hash::SaltString;
use argon2::{Argon2, PasswordHash, PasswordHasher, PasswordVerifier};
use axum::extract::{ConnectInfo, FromRequestParts};
use axum::http::HeaderMap;
use axum::http::request::Parts;
use chrono::{Duration, Utc};
use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Header, Validation, decode, encode};
use serde::{Deserialize, Serialize};
use sqlx::Row;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, LazyLock};
use tokio::sync::Semaphore;

use crate::http_error::HttpError;
use crate::state::AppState;

const JWT_ISSUER: &str = "apicloud";
const JWT_AUDIENCE: &str = "apicloud-web";
const MAX_ARGON2_CONCURRENCY: usize = 8;
static ARGON2_SEMAPHORE: LazyLock<Semaphore> =
    LazyLock::new(|| Semaphore::new(MAX_ARGON2_CONCURRENCY));
// Precomputed valid Argon2id dummy hash for timing-equalized unknown-email login checks (R2-011).
static DUMMY_PASSWORD_HASH: LazyLock<String> = LazyLock::new(|| {
    let salt = SaltString::from_b64("YXBpY2xvdWRkdW1teXNhbHQ").expect("valid dummy salt");
    Argon2::default()
        .hash_password(b"apicloud-dummy-password-for-timing", &salt)
        .expect("dummy hash")
        .to_string()
});

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JwtClaims {
    pub sub: i64,
    pub email: String,
    pub role: String,
    pub exp: usize,
    pub iat: usize,
    /// R2-128: Strictly required token_version (no default fallback to 1).
    pub tv: i32,
    pub iss: String,
    pub aud: String,
}

#[derive(Debug, Clone)]
pub struct AuthUser {
    pub user_id: i64,
    pub email: String,
    pub role: SystemRole,
    pub token_version: i32,
}

impl AuthUser {
    pub fn require_admin(&self) -> AppResult<()> {
        if self.role != SystemRole::Admin {
            return Err(AppError::forbidden(
                "ADMIN_REQUIRED",
                "Administrator privileges are required",
            ));
        }
        Ok(())
    }
}

pub fn hash_password(plain: &str) -> AppResult<String> {
    let salt = SaltString::generate(&mut argon2::password_hash::rand_core::OsRng);
    Argon2::default()
        .hash_password(plain.as_bytes(), &salt)
        .map(|h| h.to_string())
        .map_err(|e| AppError::Internal(anyhow::anyhow!("Password hash failed: {e}")))
}

pub fn verify_password(plain: &str, hash: &str) -> bool {
    let Ok(parsed) = PasswordHash::new(hash) else {
        return false;
    };
    Argon2::default()
        .verify_password(plain.as_bytes(), &parsed)
        .is_ok()
}

/// Offload Argon2id hashing to blocking thread pool under a concurrency semaphore (R2-011, R2-248).
pub async fn hash_password_async(plain: String) -> AppResult<String> {
    let _permit = ARGON2_SEMAPHORE
        .acquire()
        .await
        .map_err(|e| AppError::Internal(anyhow::anyhow!("Argon2 semaphore closed: {e}")))?;
    tokio::task::spawn_blocking(move || hash_password(&plain))
        .await
        .map_err(|e| AppError::Internal(anyhow::anyhow!("Argon2 join failed: {e}")))?
}

/// Offload Argon2id verification to blocking thread pool under a concurrency semaphore (R2-011).
pub async fn verify_password_async(plain: String, hash: String) -> AppResult<bool> {
    let _permit = ARGON2_SEMAPHORE
        .acquire()
        .await
        .map_err(|e| AppError::Internal(anyhow::anyhow!("Argon2 semaphore closed: {e}")))?;
    tokio::task::spawn_blocking(move || verify_password(&plain, &hash))
        .await
        .map_err(|e| AppError::Internal(anyhow::anyhow!("Argon2 join failed: {e}")))
}

/// Timing-equalized dummy Argon2 verification for non-existent accounts during login (R2-011).
pub async fn dummy_verify_password_async(plain: String) {
    let hash = DUMMY_PASSWORD_HASH.clone();
    let _ = verify_password_async(plain, hash).await;
}

pub fn issue_jwt(
    secret: &str,
    user_id: i64,
    email: &str,
    role: SystemRole,
    token_version: i32,
    expire_hours: i64,
) -> AppResult<String> {
    let now = Utc::now();
    let exp = (now + Duration::hours(expire_hours.clamp(1, 8760))).timestamp() as usize;
    let claims = JwtClaims {
        sub: user_id,
        email: email.to_string(),
        role: role.as_str().to_string(),
        exp,
        iat: now.timestamp() as usize,
        tv: token_version,
        iss: JWT_ISSUER.to_string(),
        aud: JWT_AUDIENCE.to_string(),
    };
    encode(
        &Header::new(Algorithm::HS256),
        &claims,
        &EncodingKey::from_secret(secret.as_bytes()),
    )
    .map_err(|e| AppError::Internal(anyhow::anyhow!("JWT sign failed: {e}")))
}

pub fn verify_jwt(secret: &str, token: &str) -> AppResult<AuthUser> {
    let mut validation = Validation::new(Algorithm::HS256);
    validation.leeway = 5; // R2-128: tighten leeway from 60s default
    validation.set_issuer(&[JWT_ISSUER]);
    validation.set_audience(&[JWT_AUDIENCE]);
    let data = decode::<JwtClaims>(
        token,
        &DecodingKey::from_secret(secret.as_bytes()),
        &validation,
    )
    .map_err(|_| AppError::unauthorized("INVALID_TOKEN", "Invalid or expired session token"))?;

    Ok(AuthUser {
        user_id: data.claims.sub,
        email: data.claims.email,
        role: SystemRole::from_db(&data.claims.role),
        token_version: data.claims.tv,
    })
}

impl FromRequestParts<AppState> for AuthUser {
    type Rejection = HttpError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let auth_header = parts
            .headers
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| {
                HttpError(AppError::unauthorized(
                    "AUTH_REQUIRED",
                    "Missing Authorization header",
                ))
            })?;
        let token = auth_header
            .strip_prefix("Bearer ")
            .or_else(|| auth_header.strip_prefix("bearer "))
            .ok_or_else(|| {
                HttpError(AppError::unauthorized(
                    "INVALID_AUTH_SCHEME",
                    "Bearer token required",
                ))
            })?;
        let user = verify_jwt(state.jwt_secret.as_str(), token).map_err(HttpError)?;

        let (st, role_str, db_tv) =
            if let Some(cached) = state.caches.user_status_l1.get(&user.user_id) {
                cached
            } else {
                let status: Option<(String, String, i32)> = sqlx::query_as(
                    "SELECT status, role, token_version FROM users WHERE id = $1 AND deleted_at IS NULL",
                )
                .bind(user.user_id)
                .fetch_optional(&state.db)
                .await
                .map_err(|e| HttpError(AppError::Database(e.to_string())))?;

                let Some(triple) = status else {
                    return Err(HttpError(AppError::unauthorized(
                        "USER_NOT_FOUND",
                        "User account no longer exists",
                    )));
                };
                state
                    .caches
                    .user_status_l1
                    .insert(user.user_id, triple.clone());
                triple
            };

        let db_role = SystemRole::from_db(&role_str);
        if st == "disabled" {
            return Err(HttpError(AppError::forbidden(
                "USER_DISABLED",
                "User account is disabled",
            )));
        }
        // R2-019: Administrators must strictly be `active` (never `pending_team`).
        if db_role == SystemRole::Admin && st != "active" {
            return Err(HttpError(AppError::forbidden(
                "ADMIN_INACTIVE",
                "Administrator account is not active",
            )));
        }
        if user.token_version != db_tv {
            return Err(HttpError(AppError::unauthorized(
                "INVALID_TOKEN",
                "Session has been invalidated, please sign in again",
            )));
        }

        Ok(AuthUser {
            user_id: user.user_id,
            email: user.email,
            role: db_role,
            token_version: db_tv,
        })
    }
}

/// Strictly verify that the team exists (404 if missing/deleted, R2-198) and the authenticated user
/// is either an Admin OR an active Team Lead (`team_role = 'tl'`, `join_status = 'active'`, `u.status = 'active'`, R2-139).
pub async fn require_team_lead_or_admin(
    state: &AppState,
    user: &AuthUser,
    team_id: i64,
) -> AppResult<()> {
    let team_exists: Option<String> = sqlx::query_scalar(
        "SELECT status FROM teams WHERE id = $1 AND deleted_at IS NULL",
    )
    .bind(team_id)
    .fetch_optional(&state.db)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;

    let Some(team_status) = team_exists else {
        return Err(AppError::not_found("TEAM_NOT_FOUND", "Team not found"));
    };

    if user.role == SystemRole::Admin {
        return Ok(());
    }

    if team_status != "active" {
        return Err(AppError::forbidden(
            "TEAM_DISABLED",
            "Team is not active",
        ));
    }

    let row = sqlx::query(
        r#"
        SELECT tm.team_role, tm.join_status
        FROM team_members tm
        JOIN teams t ON t.id = tm.team_id AND t.deleted_at IS NULL AND t.status = 'active'
        JOIN users u ON u.id = tm.user_id AND u.deleted_at IS NULL AND u.status = 'active'
        WHERE tm.team_id = $1 AND tm.user_id = $2
        "#,
    )
    .bind(team_id)
    .bind(user.user_id)
    .fetch_optional(&state.db)
    .await
    .map_err(|e| AppError::Database(e.to_string()))?;

    match row {
        Some(r) => {
            let role_str: String = r.get("team_role");
            let status_str: String = r.get("join_status");
            if TeamRole::from_db(&role_str) == TeamRole::Tl && status_str == "active" {
                Ok(())
            } else {
                Err(AppError::forbidden(
                    "TEAM_LEAD_REQUIRED",
                    "Team Lead privileges for this team are required",
                ))
            }
        }
        None => Err(AppError::forbidden(
            "TEAM_ACCESS_DENIED",
            "You do not have Team Lead access to this team",
        )),
    }
}

fn cached_trusted_proxy_config() -> &'static (Vec<String>, Option<String>) {
    static CFG: std::sync::OnceLock<(Vec<String>, Option<String>)> = std::sync::OnceLock::new();
    CFG.get_or_init(|| {
        let cidrs = std::env::var("TRUSTED_PROXY_CIDRS")
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .collect();
        let ip_hdr = std::env::var("PROXY_IP_HEADER")
            .ok()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty());
        (cidrs, ip_hdr)
    })
}

fn is_loopback_or_private_peer(ip: IpAddr) -> bool {
    match canonicalize_ip(ip) {
        IpAddr::V4(v4) => {
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || (v4.octets()[0] == 100 && (64..=127).contains(&v4.octets()[1]))
        }
        IpAddr::V6(v6) => {
            v6.is_loopback()
                || (v6.segments()[0] & 0xfe00) == 0xfc00
                || (v6.segments()[0] & 0xffc0) == 0xfe80
        }
    }
}

/// Extract trusted client IP (R2-002, R2-003):
/// - When `trust_proxy` is true:
///   * If `TRUSTED_PROXY_CIDRS` is set, TCP peer must match one of those CIDRs/IPs.
///   * If `TRUSTED_PROXY_CIDRS` is unset/empty, only loopback or private/ULA peer IPs are trusted
///     (prevents direct public clients from spoofing forwarded headers).
///   * If `PROXY_IP_HEADER` is configured, reads ONLY that single authoritative header;
///     otherwise reads `x-real-ip` first, falling back to `cf-connecting-ip`.
/// - Otherwise returns the real TCP peer IP from `ConnectInfo<SocketAddr>`.
pub fn extract_real_ip_with_peer(
    headers: &HeaderMap,
    trust_proxy: bool,
    peer: Option<SocketAddr>,
) -> String {
    let (trusted_cidrs, configured_hdr) = cached_trusted_proxy_config();
    let peer_is_trusted = match peer {
        Some(addr) => {
            let canon = canonicalize_ip(addr.ip());
            if trusted_cidrs.is_empty() {
                is_loopback_or_private_peer(canon)
            } else {
                let peer_ip = canon.to_string();
                trusted_cidrs
                    .iter()
                    .any(|cidr| ip_matches_acl_entry(&peer_ip, cidr))
            }
        }
        // Without peer ConnectInfo (oneshot tests), allow header when trust_proxy is enabled
        None => true,
    };

    if trust_proxy && peer_is_trusted {
        if let Some(single_hdr) = configured_hdr.as_deref() {
            if let Some(v) = headers.get(single_hdr).and_then(|h| h.to_str().ok()) {
                let candidate = v.split(',').next().unwrap_or("").trim();
                if let Ok(ip) = candidate.parse::<IpAddr>() {
                    return canonicalize_ip(ip).to_string();
                }
            }
        } else {
            for hdr in ["x-real-ip", "cf-connecting-ip"] {
                if let Some(v) = headers.get(hdr).and_then(|h| h.to_str().ok()) {
                    let candidate = v.split(',').next().unwrap_or("").trim();
                    if let Ok(ip) = candidate.parse::<IpAddr>() {
                        return canonicalize_ip(ip).to_string();
                    }
                }
            }
        }
    }
    if let Some(addr) = peer {
        return canonicalize_ip(addr.ip()).to_string();
    }
    "127.0.0.1".to_string()
}

fn canonicalize_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(IpAddr::V6(v6)),
        IpAddr::V4(v4) => IpAddr::V4(v4),
    }
}

/// Optional peer extractor that never fails in oneshot tests without ConnectInfo.
#[derive(Debug, Clone, Copy)]
pub struct OptionalPeerAddr(pub Option<SocketAddr>);

impl<S: Send + Sync> FromRequestParts<S> for OptionalPeerAddr {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        let addr = parts.extensions.get::<ConnectInfo<SocketAddr>>().map(|c| c.0);
        Ok(Self(addr))
    }
}

/// Extract plaintext API key from `Authorization: Bearer sk-...` or `x-api-key`.
pub fn extract_api_key_from_headers(headers: &HeaderMap) -> Option<String> {
    if let Some(auth) = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        && let Some(k) = auth
            .strip_prefix("Bearer ")
            .or_else(|| auth.strip_prefix("bearer "))
    {
        let trimmed = k.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    if let Some(k) = headers.get("x-api-key").and_then(|v| v.to_str().ok()) {
        let trimmed = k.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    None
}

/// Authenticate API key via L1 moka -> L1 Negative Cache -> PostgreSQL.
/// Enforces key status, expiry, user status, team active status, group status, and IP ACL (R2-142).
pub async fn authenticate_api_key(
    state: &AppState,
    raw_key: &str,
    client_ip: &str,
    enforce_active_for_inference: bool,
) -> AppResult<Arc<ApiKeyAuthSnapshot>> {
    let key_hash = hash_api_key(raw_key);

    if state.caches.auth_negative_l1.get(&key_hash).is_some() {
        return Err(AppError::unauthorized("INVALID_API_KEY", "Invalid API key"));
    }

    let snap = if let Some(cached) = state.caches.auth_l1.get(&key_hash) {
        cached
    } else {
        match load_api_key_auth_by_hash(&state.db, &key_hash).await? {
            Some(found) => {
                let arc = Arc::new(found);
                state.caches.auth_l1.insert(key_hash, arc.clone());
                arc
            }
            None => {
                state.caches.auth_negative_l1.insert(key_hash, ());
                return Err(AppError::unauthorized("INVALID_API_KEY", "Invalid API key"));
            }
        }
    };

    if snap.user_status != "active" {
        return Err(AppError::forbidden(
            "USER_INACTIVE",
            "User account is not active",
        ));
    }

    if !snap.ip_blacklist.is_empty()
        && snap
            .ip_blacklist
            .iter()
            .any(|rule| ip_matches_acl_entry(client_ip, rule))
    {
        return Err(AppError::forbidden("IP_BLOCKED", "Client IP is blocked"));
    }
    if !snap.ip_whitelist.is_empty()
        && !snap
            .ip_whitelist
            .iter()
            .any(|rule| ip_matches_acl_entry(client_ip, rule))
    {
        return Err(AppError::forbidden(
            "IP_NOT_ALLOWED",
            "Client IP is not in API key allowlist",
        ));
    }

    if enforce_active_for_inference {
        if snap.key_status != "active" {
            return Err(AppError::forbidden(
                "API_KEY_INACTIVE",
                format!("API key status is {}", snap.key_status),
            ));
        }
        if let Some(exp) = snap.key_expires_at
            && exp <= Utc::now()
        {
            return Err(AppError::forbidden(
                "API_KEY_EXPIRED",
                "API key has expired",
            ));
        }
        if snap.group.status != "active" {
            return Err(AppError::forbidden(
                "GROUP_DISABLED",
                "Routing group is disabled",
            ));
        }
        if snap.user_role != SystemRole::Admin && !snap.team_active {
            return Err(AppError::forbidden(
                "TEAM_INACTIVE",
                "Your team is currently disabled",
            ));
        }
        if !snap.group_permitted_for_team {
            return Err(AppError::forbidden(
                "GROUP_NOT_PERMITTED",
                "API key routing group is not permitted for your current team",
            ));
        }
    }

    Ok(snap)
}
