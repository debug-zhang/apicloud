use apicloud_core::crypto::hash_api_key;
use apicloud_core::domain::{ApiKeyAuthSnapshot, SystemRole, TeamRole};
use apicloud_core::error::{AppError, AppResult};
use apicloud_core::validation::ip_matches_acl_entry;
use apicloud_db::repos::load_api_key_auth_by_hash;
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
    Argon2::default()
        .hash_password_with_salt(b"apicloud-dummy-password-for-timing", b"apiclouddummysalt")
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
    Argon2::default()
        .hash_password(plain.as_bytes())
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
    let key = EncodingKey::from_secret(secret.as_bytes())
        .map_err(|e| AppError::Internal(anyhow::anyhow!("JWT key invalid: {e}")))?;
    encode(&Header::new(Algorithm::HS256), &claims, &key)
        .map_err(|e| AppError::Internal(anyhow::anyhow!("JWT sign failed: {e}")))
}

pub fn verify_jwt(secret: &str, token: &str) -> AppResult<AuthUser> {
    let mut validation = Validation::new(Algorithm::HS256);
    validation.leeway = 5; // R2-128: tighten leeway from 60s default
    validation.validate_nbf = true;
    validation.set_required_spec_claims(&["exp", "iss", "aud"]);
    validation.set_issuer(&[JWT_ISSUER]);
    validation.set_audience(&[JWT_AUDIENCE]);
    let key = DecodingKey::from_secret(secret.as_bytes())
        .map_err(|_| AppError::unauthorized("INVALID_TOKEN", "Invalid or expired session token"))?;
    let data = decode::<JwtClaims>(token, &key, &validation)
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

/// Shared trusted-proxy peer check (BE-08, Nit-4):
/// Reused by both `extract_real_ip_with_peer`, CORS forwarded-header handling, and setup script origin resolution.
pub fn peer_is_trusted_proxy(trust_proxy_headers: bool, peer: Option<SocketAddr>) -> bool {
    let (trusted_cidrs, _) = cached_trusted_proxy_config();
    peer_is_trusted_proxy_with_cidrs(trust_proxy_headers, peer, trusted_cidrs)
}

pub(crate) fn peer_is_trusted_proxy_with_cidrs(
    trust_proxy_headers: bool,
    peer: Option<SocketAddr>,
    trusted_cidrs: &[String],
) -> bool {
    if !trust_proxy_headers {
        return false;
    }
    match peer {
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
        // Fail-closed: without peer ConnectInfo, never trust forwarded proxy headers.
        None => false,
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
    if peer_is_trusted_proxy_with_cidrs(trust_proxy, peer, trusted_cidrs) {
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

#[cfg(test)]
mod unit_tests {
    use super::*;
    use axum::http::{HeaderValue, Request, header};
    use std::net::Ipv4Addr;

    const TEST_SECRET: &str = "unit-test-jwt-secret-0123456789abcdef0123456789";

    #[test]
    fn require_admin_allows_admin_and_rejects_member() {
        let admin = AuthUser {
            user_id: 1,
            email: "admin@test.local".into(),
            role: SystemRole::Admin,
            token_version: 1,
        };
        assert!(admin.require_admin().is_ok());

        let member = AuthUser {
            user_id: 2,
            email: "member@test.local".into(),
            role: SystemRole::Member,
            token_version: 1,
        };
        let err = member.require_admin().unwrap_err();
        match err {
            AppError::Api { status, code, .. } => {
                assert_eq!(status, 403);
                assert_eq!(code, "ADMIN_REQUIRED");
            }
            other => panic!("expected 403 ADMIN_REQUIRED, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn password_hash_and_verify_sync_and_async_branches() {
        let hash = hash_password("StrongPass123!").expect("hash_password");
        assert!(verify_password("StrongPass123!", &hash));
        assert!(!verify_password("WrongPass123!", &hash));
        assert!(!verify_password("StrongPass123!", "not-a-valid-phc-string"));

        let async_hash = hash_password_async("AsyncPass456!".into())
            .await
            .expect("hash_password_async");
        assert!(
            verify_password_async("AsyncPass456!".into(), async_hash.clone())
                .await
                .unwrap()
        );
        assert!(
            !verify_password_async("WrongAsync".into(), async_hash)
                .await
                .unwrap()
        );
        assert!(
            !verify_password_async("anything".into(), "corrupt".into())
                .await
                .unwrap()
        );

        // Timing-equalized dummy check should complete cleanly without panicking.
        dummy_verify_password_async("nonexistent-user-pass".into()).await;

        // Frozen Argon2id PHC golden vector (RFC 9106 / OWASP m=19456,t=2,p=1) guarantees
        // future argon2 crate upgrades remain backward-compatible with persisted user hashes.
        const GOLDEN_PHC: &str =
            "$argon2id$v=19$m=19456,t=2,p=1$YXBpY2xvdWRkdW1teXNhbHQ$N9FiUwJZHMbzQ2ZHQS9T+yMXgB0LDNj2OdeJEzG3BGQ";
        assert_eq!(DUMMY_PASSWORD_HASH.as_str(), GOLDEN_PHC);
        assert!(verify_password("apicloud-dummy-password-for-timing", GOLDEN_PHC));
        assert!(!verify_password("apicloud-dummy-password-wrong", GOLDEN_PHC));
    }

    #[test]
    fn jwt_issue_verify_expiry_tamper_secret_and_claims_matrix() {
        let tok_admin =
            issue_jwt(TEST_SECRET, 42, "a@corp.dev", SystemRole::Admin, 7, 24).expect("issue");
        let parsed = verify_jwt(TEST_SECRET, &tok_admin).expect("verify");
        assert_eq!(parsed.user_id, 42);
        assert_eq!(parsed.email, "a@corp.dev");
        assert_eq!(parsed.role, SystemRole::Admin);
        assert_eq!(parsed.token_version, 7);

        // Clamped expire_hours (<=0 -> 1h, >8760 -> 8760h)
        let tok_zero_hr =
            issue_jwt(TEST_SECRET, 1, "m@corp.dev", SystemRole::Member, 1, 0).expect("issue 0h");
        assert_eq!(verify_jwt(TEST_SECRET, &tok_zero_hr).unwrap().role, SystemRole::Member);
        let tok_huge_hr =
            issue_jwt(TEST_SECRET, 1, "m@corp.dev", SystemRole::Member, 1, 99_999)
                .expect("issue huge");
        assert_eq!(verify_jwt(TEST_SECRET, &tok_huge_hr).unwrap().user_id, 1);

        // Wrong secret
        let err = verify_jwt("wrong-secret-0123456789abcdef", &tok_admin).unwrap_err();
        assert_eq!(err.status_code(), 401);

        // Tampered token signature/payload
        let mut parts: Vec<&str> = tok_admin.split('.').collect();
        assert_eq!(parts.len(), 3);
        let tampered_sig = format!("{}X", &parts[2][..parts[2].len() - 1]);
        parts[2] = &tampered_sig;
        assert_eq!(verify_jwt(TEST_SECRET, &parts.join(".")).unwrap_err().status_code(), 401);
        assert_eq!(verify_jwt(TEST_SECRET, "not.a.jwt").unwrap_err().status_code(), 401);

        let now = Utc::now().timestamp();

        let enc_key = EncodingKey::from_secret(TEST_SECRET.as_bytes()).unwrap();

        // Within 5s leeway (exp = now - 2s) -> accepted
        let near_claims = JwtClaims {
            sub: 9,
            email: "near@corp.dev".into(),
            role: "member".into(),
            exp: (now - 2) as usize,
            iat: (now - 100) as usize,
            tv: 2,
            iss: JWT_ISSUER.into(),
            aud: JWT_AUDIENCE.into(),
        };
        let near_tok = encode(&Header::new(Algorithm::HS256), &near_claims, &enc_key).unwrap();
        assert_eq!(verify_jwt(TEST_SECRET, &near_tok).unwrap().user_id, 9);

        // Beyond 5s leeway (exp = now - 15s, R2-128) -> rejected
        let expired_claims = JwtClaims {
            exp: (now - 15) as usize,
            ..near_claims.clone()
        };
        let expired_tok =
            encode(&Header::new(Algorithm::HS256), &expired_claims, &enc_key).unwrap();
        assert_eq!(verify_jwt(TEST_SECRET, &expired_tok).unwrap_err().status_code(), 401);

        // Wrong issuer
        let bad_iss = JwtClaims {
            exp: (now + 3600) as usize,
            iss: "other-issuer".into(),
            ..near_claims.clone()
        };
        let bad_iss_tok = encode(&Header::new(Algorithm::HS256), &bad_iss, &enc_key).unwrap();
        assert_eq!(verify_jwt(TEST_SECRET, &bad_iss_tok).unwrap_err().status_code(), 401);

        // Wrong audience
        let bad_aud = JwtClaims {
            exp: (now + 3600) as usize,
            aud: "other-aud".into(),
            ..near_claims.clone()
        };
        let bad_aud_tok = encode(&Header::new(Algorithm::HS256), &bad_aud, &enc_key).unwrap();
        assert_eq!(verify_jwt(TEST_SECRET, &bad_aud_tok).unwrap_err().status_code(), 401);

        // Wrong algorithm (HS384 rejected when validator requires HS256)
        let valid_claims = JwtClaims {
            exp: (now + 3600) as usize,
            ..near_claims
        };
        let hs384_tok = encode(&Header::new(Algorithm::HS384), &valid_claims, &enc_key).unwrap();
        assert_eq!(verify_jwt(TEST_SECRET, &hs384_tok).unwrap_err().status_code(), 401);

        // Missing required `tv` claim (R2-128) -> rejected
        let missing_tv = serde_json::json!({
            "sub": 1,
            "email": "u@corp.dev",
            "role": "member",
            "exp": (now + 3600) as usize,
            "iat": now as usize,
            "iss": JWT_ISSUER,
            "aud": JWT_AUDIENCE,
        });
        let missing_tv_tok =
            encode(&Header::new(Algorithm::HS256), &missing_tv, &enc_key).unwrap();
        assert_eq!(verify_jwt(TEST_SECRET, &missing_tv_tok).unwrap_err().status_code(), 401);
    }

    #[test]
    fn jwt_security_regressions_cve_2026_25537_alg_none_and_crit_header() {
        use apicloud_core::crypto::hmac_sha256;
        use base64::Engine as _;
        use base64::engine::general_purpose::URL_SAFE_NO_PAD;

        let secret_32 = &TEST_SECRET[..32];
        let secret_key: &[u8; 32] = secret_32.as_bytes().try_into().expect("32-byte ASCII secret");

        let now = Utc::now().timestamp();
        let sign_raw = |header_json: &serde_json::Value, payload_json: &serde_json::Value| -> String {
            let h = URL_SAFE_NO_PAD.encode(serde_json::to_vec(header_json).unwrap());
            let p = URL_SAFE_NO_PAD.encode(serde_json::to_vec(payload_json).unwrap());
            let signing_input = format!("{h}.{p}");
            let sig_bytes = hmac_sha256(secret_key, &signing_input);
            let sig = URL_SAFE_NO_PAD.encode(sig_bytes);
            format!("{signing_input}.{sig}")
        };

        let hs256_hdr = serde_json::json!({ "alg": "HS256", "typ": "JWT" });

        // Sanity check: manually constructed valid token passes verify_jwt
        let valid_payload = serde_json::json!({
            "sub": 77,
            "email": "ok@corp.dev",
            "role": "member",
            "exp": now + 3600,
            "iat": now,
            "tv": 3,
            "iss": JWT_ISSUER,
            "aud": JWT_AUDIENCE,
        });
        let valid_raw = sign_raw(&hs256_hdr, &valid_payload);
        assert_eq!(verify_jwt(secret_32, &valid_raw).unwrap().user_id, 77);

        // CVE-2026-25537 type confusion: non-numeric exp/nbf or wrong-type iss/aud/sub MUST be rejected
        let type_confused_payloads = [
            serde_json::json!({ "sub": 77, "email": "ok@corp.dev", "role": "member", "exp": "9999999999", "iat": now, "tv": 3, "iss": JWT_ISSUER, "aud": JWT_AUDIENCE }),
            serde_json::json!({ "sub": 77, "email": "ok@corp.dev", "role": "member", "exp": true, "iat": now, "tv": 3, "iss": JWT_ISSUER, "aud": JWT_AUDIENCE }),
            serde_json::json!({ "sub": 77, "email": "ok@corp.dev", "role": "member", "exp": null, "iat": now, "tv": 3, "iss": JWT_ISSUER, "aud": JWT_AUDIENCE }),
            serde_json::json!({ "sub": 77, "email": "ok@corp.dev", "role": "member", "exp": now + 3600, "nbf": "not-a-number", "iat": now, "tv": 3, "iss": JWT_ISSUER, "aud": JWT_AUDIENCE }),
            serde_json::json!({ "sub": 77, "email": "ok@corp.dev", "role": "member", "exp": now + 3600, "nbf": now + 60, "iat": now, "tv": 3, "iss": JWT_ISSUER, "aud": JWT_AUDIENCE }),
            serde_json::json!({ "sub": "77", "email": "ok@corp.dev", "role": "member", "exp": now + 3600, "iat": now, "tv": 3, "iss": JWT_ISSUER, "aud": JWT_AUDIENCE }),
            serde_json::json!({ "sub": 77, "email": "ok@corp.dev", "role": "member", "exp": now + 3600, "iat": now, "tv": 3, "iss": [JWT_ISSUER], "aud": JWT_AUDIENCE }),
            serde_json::json!({ "sub": 77, "email": "ok@corp.dev", "role": "member", "exp": now + 3600, "iat": now, "tv": 3, "iss": JWT_ISSUER, "aud": [JWT_AUDIENCE, "evil"] }),
            serde_json::json!({ "sub": 77, "email": "ok@corp.dev", "role": "member", "exp": now + 3600, "iat": now, "tv": 3, "iss": JWT_ISSUER, "aud": 12345 }),
        ];
        for (idx, payload) in type_confused_payloads.iter().enumerate() {
            let tok = sign_raw(&hs256_hdr, payload);
            assert_eq!(
                verify_jwt(secret_32, &tok).unwrap_err().status_code(),
                401,
                "type-confused JWT payload #{idx} must be rejected"
            );
        }

        // alg: none unsigned token MUST be rejected
        let alg_none_h = URL_SAFE_NO_PAD.encode(br#"{"alg":"none","typ":"JWT"}"#);
        let alg_none_p = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&valid_payload).unwrap());
        let alg_none_tok = format!("{alg_none_h}.{alg_none_p}.");
        assert_eq!(verify_jwt(secret_32, &alg_none_tok).unwrap_err().status_code(), 401);

        // RFC 7515 unknown critical (`crit`) header MUST be rejected
        let crit_hdr = serde_json::json!({
            "alg": "HS256",
            "typ": "JWT",
            "crit": ["exp", "x-unsupported-ext"],
            "x-unsupported-ext": true
        });
        let crit_tok = sign_raw(&crit_hdr, &valid_payload);
        assert_eq!(verify_jwt(secret_32, &crit_tok).unwrap_err().status_code(), 401);

        // Empty secret MUST fail closed on both issue and verify (jsonwebtoken 12)
        assert!(issue_jwt("", 77, "ok@corp.dev", SystemRole::Member, 1, 1).is_err());
        assert_eq!(verify_jwt("", &valid_raw).unwrap_err().status_code(), 401);
    }

    #[test]
    fn canonicalize_and_loopback_private_peer_matrix() {
        assert_eq!(
            canonicalize_ip(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1))),
            IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1))
        );
        let mapped: IpAddr = "::ffff:192.0.2.5".parse().unwrap();
        assert_eq!(canonicalize_ip(mapped), IpAddr::V4(Ipv4Addr::new(192, 0, 2, 5)));
        let pure_v6: IpAddr = "2001:db8::1".parse().unwrap();
        assert_eq!(canonicalize_ip(pure_v6), pure_v6);

        // Trusted loopback / private / link-local / CGNAT / ULA peers
        for (idx, trusted) in [
            "127.0.0.1",
            "127.255.255.254",
            "10.0.0.1",
            "172.16.0.1",
            "172.31.255.254",
            "192.168.1.1",
            "169.254.1.1",
            "100.64.0.1",
            "100.127.255.254",
            "::1",
            "fc00::1",
            "fd12:3456::1",
            "fe80::1",
            "::ffff:127.0.0.1",
            "::ffff:10.1.2.3",
        ]
        .iter()
        .enumerate()
        {
            let ip: IpAddr = trusted.parse().unwrap();
            assert!(
                is_loopback_or_private_peer(ip),
                "loopback/private peer #{idx} should be trusted"
            );
        }

        // Public peers must NOT be trusted implicitly
        for public in [
            "8.8.8.8",
            "1.1.1.1",
            "100.63.255.255",
            "100.128.0.1",
            "172.32.0.1",
            "203.0.113.10",
            "::ffff:203.0.113.10",
            "2606:4700:4700::1111",
        ] {
            let ip: IpAddr = public.parse().unwrap();
            assert!(!is_loopback_or_private_peer(ip), "{public} must NOT be trusted");
        }
    }

    #[test]
    fn extract_real_ip_default_empty_cidr_branches() {
        // When launched by subprocess test with custom env, skip default assertions
        if std::env::var("APICLOUD_TEST_SUBPROC_PROXY_CFG").is_ok() {
            return;
        }
        let mut hdrs = HeaderMap::new();
        hdrs.insert("x-real-ip", HeaderValue::from_static("198.51.100.10"));
        hdrs.insert("cf-connecting-ip", HeaderValue::from_static("198.51.100.20"));

        // trust_proxy=false ignores forwarded headers and uses canonicalized peer (or 127.0.0.1)
        let pub_peer: SocketAddr = "203.0.113.9:443".parse().unwrap();
        assert_eq!(extract_real_ip_with_peer(&hdrs, false, Some(pub_peer)), "203.0.113.9");
        assert_eq!(extract_real_ip_with_peer(&hdrs, false, None), "127.0.0.1");
        let mapped_pub: SocketAddr = "[::ffff:203.0.113.9]:443".parse().unwrap();
        assert_eq!(extract_real_ip_with_peer(&hdrs, false, Some(mapped_pub)), "203.0.113.9");

        // trust_proxy=true with PUBLIC direct peer MUST ignore spoofed X-Real-IP / CF-Connecting-IP (R2-002)
        assert_eq!(extract_real_ip_with_peer(&hdrs, true, Some(pub_peer)), "203.0.113.9");
        assert_eq!(extract_real_ip_with_peer(&hdrs, true, Some(mapped_pub)), "203.0.113.9");

        // trust_proxy=true with loopback/private/ULA peer trusts x-real-ip first, then cf-connecting-ip
        let loop_peer: SocketAddr = "127.0.0.1:8080".parse().unwrap();
        let priv_peer: SocketAddr = "10.0.0.2:8080".parse().unwrap();
        let ula_peer: SocketAddr = "[fd00::1]:8080".parse().unwrap();
        assert_eq!(extract_real_ip_with_peer(&hdrs, true, Some(loop_peer)), "198.51.100.10");
        assert_eq!(extract_real_ip_with_peer(&hdrs, true, Some(priv_peer)), "198.51.100.10");
        assert_eq!(extract_real_ip_with_peer(&hdrs, true, Some(ula_peer)), "198.51.100.10");

        // Multi-hop comma list picks first hop and canonicalizes IPv4-mapped IPv6
        let mut multi = HeaderMap::new();
        multi.insert(
            "x-real-ip",
            HeaderValue::from_static(" ::ffff:198.51.100.33 , 10.0.0.1 "),
        );
        assert_eq!(extract_real_ip_with_peer(&multi, true, Some(priv_peer)), "198.51.100.33");

        // Invalid x-real-ip falls back to valid cf-connecting-ip
        let mut fallback_cf = HeaderMap::new();
        fallback_cf.insert("x-real-ip", HeaderValue::from_static("not-an-ip"));
        fallback_cf.insert(
            "cf-connecting-ip",
            HeaderValue::from_static("198.51.100.44, 198.51.100.45"),
        );
        assert_eq!(
            extract_real_ip_with_peer(&fallback_cf, true, Some(priv_peer)),
            "198.51.100.44"
        );

        // Both headers invalid or absent -> fall back to peer IP
        let mut invalid = HeaderMap::new();
        invalid.insert("x-real-ip", HeaderValue::from_static("bad"));
        invalid.insert("cf-connecting-ip", HeaderValue::from_static("also-bad"));
        assert_eq!(extract_real_ip_with_peer(&invalid, true, Some(priv_peer)), "10.0.0.2");
        assert_eq!(extract_real_ip_with_peer(&HeaderMap::new(), true, Some(priv_peer)), "10.0.0.2");

        // peer=None fails closed and never trusts forwarded headers even when trust_proxy=true
        assert_eq!(extract_real_ip_with_peer(&hdrs, true, None), "127.0.0.1");
        assert_eq!(extract_real_ip_with_peer(&HeaderMap::new(), true, None), "127.0.0.1");
    }

    #[test]
    fn extract_real_ip_custom_trusted_proxy_cidrs_and_header_via_subprocess() {
        // Re-exec this exact test binary in a clean child process so the `OnceLock` in
        // `cached_trusted_proxy_config()` initializes with explicit TRUSTED_PROXY_CIDRS & PROXY_IP_HEADER!
        if std::env::var("APICLOUD_TEST_SUBPROC_PROXY_CFG").as_deref() == Ok("1") {
            let mut hdrs = HeaderMap::new();
            hdrs.insert("x-custom-client-ip", HeaderValue::from_static("198.51.100.77, 10.0.0.1"));
            hdrs.insert("x-real-ip", HeaderValue::from_static("198.51.100.88"));
            hdrs.insert("cf-connecting-ip", HeaderValue::from_static("198.51.100.99"));

            // Matching explicit CIDR peer (even though public!) IS trusted, and ONLY reads PROXY_IP_HEADER
            let allowed_peer: SocketAddr = "203.0.113.42:443".parse().unwrap();
            assert_eq!(
                extract_real_ip_with_peer(&hdrs, true, Some(allowed_peer)),
                "198.51.100.77"
            );

            // Private peer NOT in TRUSTED_PROXY_CIDRS must NOT be trusted (explicit CIDR overrides default private trust)
            let unlisted_priv: SocketAddr = "10.0.0.5:8080".parse().unwrap();
            assert_eq!(
                extract_real_ip_with_peer(&hdrs, true, Some(unlisted_priv)),
                "10.0.0.5"
            );

            // Configured header missing or invalid -> MUST NOT fall back to x-real-ip / cf-connecting-ip (R2-003)
            let mut without_custom = HeaderMap::new();
            without_custom.insert("x-real-ip", HeaderValue::from_static("198.51.100.88"));
            without_custom.insert("cf-connecting-ip", HeaderValue::from_static("198.51.100.99"));
            assert_eq!(
                extract_real_ip_with_peer(&without_custom, true, Some(allowed_peer)),
                "203.0.113.42"
            );

            let mut bad_custom = HeaderMap::new();
            bad_custom.insert("x-custom-client-ip", HeaderValue::from_static("invalid-ip"));
            bad_custom.insert("x-real-ip", HeaderValue::from_static("198.51.100.88"));
            assert_eq!(
                extract_real_ip_with_peer(&bad_custom, true, Some(allowed_peer)),
                "203.0.113.42"
            );

            // IPv6 CIDR peer match
            let allowed_v6: SocketAddr = "[2001:db8::9]:443".parse().unwrap();
            assert_eq!(
                extract_real_ip_with_peer(&hdrs, true, Some(allowed_v6)),
                "198.51.100.77"
            );
            return;
        }

        let exe = std::env::current_exe().expect("current_exe");
        let output = std::process::Command::new(exe)
            .arg("--exact")
            .arg("auth::unit_tests::extract_real_ip_custom_trusted_proxy_cidrs_and_header_via_subprocess")
            .arg("--nocapture")
            .env("APICLOUD_TEST_SUBPROC_PROXY_CFG", "1")
            .env("TRUSTED_PROXY_CIDRS", "203.0.113.0/24, 2001:db8::/32")
            .env("PROXY_IP_HEADER", "X-Custom-Client-IP")
            .output()
            .expect("spawn child test process");
        assert!(
            output.status.success(),
            "subprocess proxy config test failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn extract_api_key_from_headers_all_branches() {
        let mut h = HeaderMap::new();
        assert_eq!(extract_api_key_from_headers(&h), None);

        h.insert(header::AUTHORIZATION, HeaderValue::from_static("Bearer sk-upper-123"));
        assert_eq!(extract_api_key_from_headers(&h).as_deref(), Some("sk-upper-123"));

        // Lowercase bearer + surrounding whitespace
        h.insert(header::AUTHORIZATION, HeaderValue::from_static("bearer   sk-lower-456  "));
        h.insert("x-api-key", HeaderValue::from_static("sk-fallback-789"));
        assert_eq!(extract_api_key_from_headers(&h).as_deref(), Some("sk-lower-456"));

        // Empty bearer falls back to x-api-key
        h.insert(header::AUTHORIZATION, HeaderValue::from_static("Bearer    "));
        assert_eq!(extract_api_key_from_headers(&h).as_deref(), Some("sk-fallback-789"));

        // Non-bearer scheme falls back to x-api-key
        h.insert(header::AUTHORIZATION, HeaderValue::from_static("Basic dXNlcjpwYXNz"));
        assert_eq!(extract_api_key_from_headers(&h).as_deref(), Some("sk-fallback-789"));

        // Whitespace-only x-api-key -> None
        h.remove(header::AUTHORIZATION);
        h.insert("x-api-key", HeaderValue::from_static("   "));
        assert_eq!(extract_api_key_from_headers(&h), None);

        // Clean x-api-key
        h.insert("x-api-key", HeaderValue::from_static("  sk-header-only  "));
        assert_eq!(extract_api_key_from_headers(&h).as_deref(), Some("sk-header-only"));
    }

    #[tokio::test]
    async fn optional_peer_addr_extractor_with_and_without_connect_info() {
        let req_none = Request::builder().uri("/").body(()).unwrap();
        let (mut parts_none, _) = req_none.into_parts();
        let extracted_none = OptionalPeerAddr::from_request_parts(&mut parts_none, &())
            .await
            .unwrap();
        assert_eq!(extracted_none.0, None);

        let peer: SocketAddr = "198.51.100.5:54321".parse().unwrap();
        let mut req_some = Request::builder().uri("/").body(()).unwrap();
        req_some.extensions_mut().insert(ConnectInfo(peer));
        let (mut parts_some, _) = req_some.into_parts();
        let extracted_some = OptionalPeerAddr::from_request_parts(&mut parts_some, &())
            .await
            .unwrap();
        assert_eq!(extracted_some.0, Some(peer));
    }
}
