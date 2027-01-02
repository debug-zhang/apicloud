use apicloud_core::config::CodexClientPolicy;
use apicloud_core::domain::ProxySnapshot;
use apicloud_core::error::{AppError, AppResult, ErrorPhase};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, TimeDelta, Utc};
use rand::Rng;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fmt;
use std::time::Duration;
use tracing::warn;

use crate::pool::{UpstreamClientPool, read_response_text_bounded};

pub const OPENAI_OAUTH_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
pub const OPENAI_OAUTH_AUTHORIZE_URL: &str = "https://auth.openai.com/oauth/authorize";
pub const OPENAI_OAUTH_TOKEN_URL: &str = "https://auth.openai.com/oauth/token";
pub const OPENAI_OAUTH_DEFAULT_REDIRECT_URI: &str = "http://localhost:1455/auth/callback";
pub const CHATGPT_WHAM_USAGE_URL: &str = "https://chatgpt.com/backend-api/wham/usage";
pub const CHATGPT_WHAM_RESET_CREDITS_URL: &str =
    "https://chatgpt.com/backend-api/wham/rate-limit-reset-credits";
pub const CHATGPT_WHAM_RESET_CREDITS_CONSUME_URL: &str =
    "https://chatgpt.com/backend-api/wham/rate-limit-reset-credits/consume";
pub const CHATGPT_SUBSCRIPTIONS_URL: &str = "https://chatgpt.com/backend-api/subscriptions";
pub const CHATGPT_ACCOUNTS_CHECK_URL: &str =
    "https://chatgpt.com/backend-api/accounts/check/v4-2023-04-27";

const OAUTH_REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
const OAUTH_MAX_BODY_BYTES: usize = 512 * 1024; // 512 KiB (R2-121)
const MIN_OAUTH_EXPIRES_IN_SECS: i64 = 60;
const MAX_OAUTH_EXPIRES_IN_SECS: i64 = 86_400 * 365;

pub const DEFAULT_CODEX_OS_PROFILE: &str = "(Ubuntu 22.04; x86_64) xterm-256color";

/// Reason for initiating an OpenAI OAuth token refresh (sent in refresh request JSON body).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OAuthRefreshReason {
    ProactiveExpiry,
    UnauthorizedRecovery,
    Scheduled,
    Forced,
}

impl OAuthRefreshReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ProactiveExpiry => "proactive_expiry",
            Self::UnauthorizedRecovery => "unauthorized_recovery",
            Self::Scheduled => "scheduled",
            Self::Forced => "forced",
        }
    }
}

/// Build canonical Codex OAuth client headers (`version`, `originator`, `User-Agent`)
/// from runtime `CodexClientPolicy` and an optional account-scoped `codex_os_profile`.
/// Invalid/missing profiles safely fall back to `DEFAULT_CODEX_OS_PROFILE`.
pub fn build_codex_oauth_client_headers_for_profile(
    codex_cfg: Option<&CodexClientPolicy>,
    os_profile: Option<&str>,
) -> [(&'static str, String); 3] {
    let defaults = CodexClientPolicy::default();
    let version = codex_cfg
        .map(|c| c.canonical_client_version.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or(&defaults.canonical_client_version)
        .to_string();
    let originator = codex_cfg
        .map(|c| c.canonical_originator.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or(&defaults.canonical_originator)
        .to_string();
    let profile = os_profile
        .and_then(crate::fingerprint::validate_safe_os_profile)
        .unwrap_or_else(|| DEFAULT_CODEX_OS_PROFILE.to_string());
    let user_agent = format!("{originator}/{version} {profile}");
    [
        ("version", version),
        ("originator", originator),
        ("User-Agent", user_agent),
    ]
}

/// Build canonical Codex OAuth client headers (`version`, `originator`, `User-Agent`)
/// from runtime `CodexClientPolicy` (falling back to policy defaults when `None` or blank).
pub fn build_codex_oauth_client_headers(
    codex_cfg: Option<&CodexClientPolicy>,
) -> [(&'static str, String); 3] {
    build_codex_oauth_client_headers_for_profile(codex_cfg, None)
}

fn with_codex_wham_headers_for_profile(
    mut req: wreq::RequestBuilder,
    access_token: &str,
    chatgpt_account_id: Option<&str>,
    include_account_header: bool,
    codex_cfg: Option<&CodexClientPolicy>,
    os_profile: Option<&str>,
    cookie_header: Option<&str>,
) -> wreq::RequestBuilder {
    req = req
        .header("Authorization", format!("Bearer {access_token}"))
        .header("Accept", "application/json");
    for (k, v) in build_codex_oauth_client_headers_for_profile(codex_cfg, os_profile) {
        req = req.header(k, v);
    }
    if include_account_header
        && let Some(cid) = chatgpt_account_id
        && !cid.is_empty()
    {
        req = req.header("chatgpt-account-id", cid);
    }
    if let Some(cookie) = cookie_header
        && !cookie.is_empty()
    {
        req = req.header("Cookie", cookie);
    }
    req
}

#[allow(dead_code)]
fn with_codex_wham_headers(
    req: wreq::RequestBuilder,
    access_token: &str,
    chatgpt_account_id: Option<&str>,
    include_account_header: bool,
    codex_cfg: Option<&CodexClientPolicy>,
) -> wreq::RequestBuilder {
    with_codex_wham_headers_for_profile(
        req,
        access_token,
        chatgpt_account_id,
        include_account_header,
        codex_cfg,
        None,
        None,
    )
}

/// Record HTTP/2 protocol failures, evict only the affected `(account_id, proxy_id)` client,
/// and return a credential-redacted `.source()` error chain for safe logging on OAuth/WHAM errors.
fn handle_oauth_transport_error(
    pool: &UpstreamClientPool,
    account_id: i64,
    proxy: Option<&ProxySnapshot>,
    err: &(dyn std::error::Error + 'static),
) -> (bool, String) {
    pool.handle_transport_error(account_id, proxy.map(|p| p.id), err, None)
}

/// Enforce that `*_at` OAuth endpoint overrides either match the exact official URL constant
/// or target a strict loopback IP literal (`127.0.0.1` or `[::1]`) over `http`/`https`,
/// preventing any non-loopback SSRF, DNS resolution ambiguity, or endpoint hijacking (BE-21).
fn validate_oauth_endpoint_url(endpoint_url: &str, official_url: &str) -> AppResult<()> {
    if endpoint_url == official_url {
        return Ok(());
    }
    let parsed = url::Url::parse(endpoint_url).map_err(|_| {
        AppError::bad_request("INVALID_OAUTH_ENDPOINT", "Invalid OAuth endpoint URL")
    })?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(AppError::bad_request(
            "FORBIDDEN_OAUTH_ENDPOINT",
            "OAuth endpoint override must use http or https",
        ));
    }
    let is_strict_loopback = match parsed.host() {
        Some(url::Host::Ipv4(ip)) => ip == std::net::Ipv4Addr::LOCALHOST,
        Some(url::Host::Ipv6(ip)) => ip == std::net::Ipv6Addr::LOCALHOST,
        _ => false,
    };
    if !is_strict_loopback {
        return Err(AppError::bad_request(
            "FORBIDDEN_OAUTH_ENDPOINT",
            "OAuth endpoint override must match official URL or strict loopback IP literal (127.0.0.1 / [::1])",
        ));
    }
    Ok(())
}

/// Clamp upstream `expires_in` seconds safely so negative/zero values never cause refresh storms
/// and huge values never panic `chrono::Duration::seconds` (R2-237).
pub fn clamp_oauth_expires_in(raw: Option<i64>) -> i64 {
    raw.unwrap_or(3600)
        .clamp(MIN_OAUTH_EXPIRES_IN_SECS, MAX_OAUTH_EXPIRES_IN_SECS)
}

#[derive(Clone, Serialize, Deserialize)]
pub struct PkceAuthChallenge {
    pub auth_url: String,
    pub state: String,
    pub code_verifier: String,
    pub redirect_uri: String,
}

impl fmt::Debug for PkceAuthChallenge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PkceAuthChallenge")
            .field("redirect_uri", &self.redirect_uri)
            .field("state", &"<redacted>")
            .field("code_verifier", &"<redacted>")
            .finish()
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct OAuthTokenResponse {
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: Option<String>,
    #[serde(default)]
    pub id_token: Option<String>,
    #[serde(default)]
    pub expires_in: Option<i64>,
    #[serde(default)]
    pub token_type: Option<String>,
}

impl fmt::Debug for OAuthTokenResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OAuthTokenResponse")
            .field("access_token", &"<redacted>")
            .field(
                "refresh_token",
                &self.refresh_token.as_ref().map(|_| "<redacted>"),
            )
            .field("id_token", &self.id_token.as_ref().map(|_| "<redacted>"))
            .field("expires_in", &self.expires_in)
            .field("token_type", &self.token_type)
            .finish()
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct IdTokenClaims {
    pub email: Option<String>,
    pub chatgpt_account_id: Option<String>,
    pub chatgpt_user_id: Option<String>,
    pub plan_type: Option<String>,
    pub iss: Option<String>,
    pub aud_valid: bool,
    pub exp: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CodexQuotaSnapshot {
    pub five_hour_used_percent: Option<f64>,
    pub five_hour_reset_at: Option<DateTime<Utc>>,
    pub seven_day_used_percent: Option<f64>,
    pub seven_day_reset_at: Option<DateTime<Utc>>,
    pub seven_day_window_minutes: Option<i64>,
    pub plan_type: Option<String>,
    pub subscription_expires_at: Option<DateTime<Utc>>,
    pub credits_balance: Option<f64>,
    pub credits_has_credits: Option<bool>,
    pub credits_unlimited: Option<bool>,
    pub raw: serde_json::Value,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ResetCreditItem {
    pub credit_id: String,
    pub status: String,
    pub granted_at: Option<DateTime<Utc>>,
    pub expires_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ResetCreditsSnapshot {
    pub available_count: i64,
    pub credits: Vec<ResetCreditItem>,
    pub next_expires_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ResetCreditConsumeResult {
    pub credit_id: String,
    pub redeem_request_id: String,
    pub code: Option<String>,
    pub windows_reset: Option<i64>,
}

/// Generate PKCE S256 OpenAI OAuth authorization URL with optional custom `originator`.
pub fn generate_pkce_auth_url_with_originator(
    redirect_uri: Option<&str>,
    originator: Option<&str>,
) -> PkceAuthChallenge {
    let mut verifier_bytes = [0u8; 48];
    let mut state_bytes = [0u8; 24];
    rand::rng().fill_bytes(&mut verifier_bytes);
    rand::rng().fill_bytes(&mut state_bytes);

    let code_verifier = URL_SAFE_NO_PAD.encode(verifier_bytes);
    let state = URL_SAFE_NO_PAD.encode(state_bytes);

    let mut hasher = Sha256::new();
    hasher.update(code_verifier.as_bytes());
    let challenge = URL_SAFE_NO_PAD.encode(hasher.finalize());

    let redir = redirect_uri
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(OPENAI_OAUTH_DEFAULT_REDIRECT_URI)
        .to_string();
    let orig = originator
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("codex_cli_rs");

    let mut url = url::Url::parse(OPENAI_OAUTH_AUTHORIZE_URL).expect("valid authorize URL");
    url.query_pairs_mut()
        .append_pair("response_type", "code")
        .append_pair("client_id", OPENAI_OAUTH_CLIENT_ID)
        .append_pair("redirect_uri", &redir)
        .append_pair(
            "scope",
            "openid profile email offline_access api.connectors.read api.connectors.invoke",
        )
        .append_pair("code_challenge", &challenge)
        .append_pair("code_challenge_method", "S256")
        .append_pair("state", &state)
        .append_pair("id_token_add_organizations", "true")
        .append_pair("codex_cli_simplified_flow", "true")
        .append_pair("originator", orig);

    PkceAuthChallenge {
        auth_url: url.to_string(),
        state,
        code_verifier,
        redirect_uri: redir,
    }
}

/// Generate PKCE S256 OpenAI OAuth authorization URL.
pub fn generate_pkce_auth_url(redirect_uri: Option<&str>) -> PkceAuthChallenge {
    generate_pkce_auth_url_with_originator(redirect_uri, None)
}

/// Decode JWT payload claims from OpenAI `id_token` with basic `iss`/`aud`/`exp` checks (R2-124, R2-219).
pub fn parse_id_token_claims(id_token: &str) -> IdTokenClaims {
    let Some(payload_b64) = id_token.split('.').nth(1) else {
        return IdTokenClaims::default();
    };
    // R2-124: Strip optional base64url `=` padding before decoding.
    let trimmed_b64 = payload_b64.trim().trim_end_matches('=');
    let Ok(bytes) = URL_SAFE_NO_PAD.decode(trimmed_b64) else {
        return IdTokenClaims::default();
    };
    let Ok(val) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return IdTokenClaims::default();
    };

    let iss = val
        .get("iss")
        .and_then(|v| v.as_str())
        .map(ToString::to_string);
    // R2-219: Validate `iss` if present (must be auth.openai.com).
    if let Some(ref issuer) = iss {
        let norm = issuer.trim_end_matches('/');
        if norm != "https://auth.openai.com" {
            return IdTokenClaims::default();
        }
    }
    // R2-219: Validate `aud` matches OPENAI_OAUTH_CLIENT_ID when present.
    let aud_valid = match val.get("aud") {
        Some(serde_json::Value::String(s)) => s == OPENAI_OAUTH_CLIENT_ID,
        Some(serde_json::Value::Array(arr)) => arr
            .iter()
            .any(|v| v.as_str() == Some(OPENAI_OAUTH_CLIENT_ID)),
        None => true,
        _ => false,
    };
    if !aud_valid {
        return IdTokenClaims::default();
    }
    let exp = val.get("exp").and_then(|v| v.as_i64());

    let auth_obj = val.get("https://api.openai.com/auth");
    IdTokenClaims {
        email: val
            .get("email")
            .and_then(|v| v.as_str())
            .map(ToString::to_string),
        chatgpt_account_id: auth_obj
            .and_then(|o| o.get("chatgpt_account_id"))
            .and_then(|v| v.as_str())
            .map(ToString::to_string),
        chatgpt_user_id: auth_obj
            .and_then(|o| o.get("chatgpt_user_id"))
            .and_then(|v| v.as_str())
            .map(ToString::to_string),
        plan_type: auth_obj
            .and_then(|o| o.get("chatgpt_plan_type"))
            .and_then(|v| v.as_str())
            .map(ToString::to_string),
        iss,
        aud_valid,
        exp,
    }
}

/// Check if an OAuth token error response indicates a permanent grant rejection vs transient failure (R2-124).
pub fn is_permanent_oauth_refresh_rejection(status: http::StatusCode, body_text: &str) -> bool {
    if !matches!(status.as_u16(), 400 | 401 | 403) {
        return false;
    }
    let lower = body_text.to_ascii_lowercase();
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(body_text) {
        let code = v
            .get("error")
            .and_then(|e| e.as_str().or_else(|| e.get("code").and_then(|c| c.as_str())))
            .unwrap_or("")
            .to_ascii_lowercase();
        if matches!(
            code.as_str(),
            "invalid_grant"
                | "invalid_token"
                | "invalid_request"
                | "unauthorized_client"
                | "access_denied"
                | "account_deactivated"
                | "refresh_token_reused"
                | "refresh_token_expired"
                | "refresh_token_invalidated"
        ) {
            return true;
        }
    }
    lower.contains("invalid_grant")
        || lower.contains("refresh_token_reused")
        || lower.contains("refresh_token_expired")
        || lower.contains("refresh_token_invalidated")
        || lower.contains("account_deactivated")
        || (status.as_u16() == 401 && !lower.contains("temporarily"))
}

/// Exchange OAuth authorization code using the account's unified `wreq` Firefox client (`auth.openai.com`).
pub async fn exchange_oauth_code(
    pool: &UpstreamClientPool,
    account_id: i64,
    proxy: Option<&ProxySnapshot>,
    code: &str,
    code_verifier: &str,
    redirect_uri: &str,
) -> AppResult<OAuthTokenResponse> {
    exchange_oauth_code_with_policy(
        pool,
        account_id,
        proxy,
        code,
        code_verifier,
        redirect_uri,
        None,
        None,
    )
    .await
}

/// Exchange OAuth authorization code with explicit runtime `CodexClientPolicy` and OS profile.
#[allow(clippy::too_many_arguments)]
pub async fn exchange_oauth_code_with_policy(
    pool: &UpstreamClientPool,
    account_id: i64,
    proxy: Option<&ProxySnapshot>,
    code: &str,
    code_verifier: &str,
    redirect_uri: &str,
    codex_cfg: Option<&CodexClientPolicy>,
    os_profile: Option<&str>,
) -> AppResult<OAuthTokenResponse> {
    exchange_oauth_code_at_with_policy(
        pool,
        account_id,
        proxy,
        code,
        code_verifier,
        redirect_uri,
        OPENAI_OAUTH_TOKEN_URL,
        OAUTH_REQUEST_TIMEOUT,
        codex_cfg,
        os_profile,
    )
    .await
}

#[doc(hidden)]
#[allow(clippy::too_many_arguments)]
pub async fn exchange_oauth_code_at(
    pool: &UpstreamClientPool,
    account_id: i64,
    proxy: Option<&ProxySnapshot>,
    code: &str,
    code_verifier: &str,
    redirect_uri: &str,
    token_url: &str,
    timeout: Duration,
) -> AppResult<OAuthTokenResponse> {
    exchange_oauth_code_at_with_policy(
        pool,
        account_id,
        proxy,
        code,
        code_verifier,
        redirect_uri,
        token_url,
        timeout,
        None,
        None,
    )
    .await
}

#[doc(hidden)]
#[allow(clippy::too_many_arguments)]
pub async fn exchange_oauth_code_at_with_policy(
    pool: &UpstreamClientPool,
    account_id: i64,
    proxy: Option<&ProxySnapshot>,
    code: &str,
    code_verifier: &str,
    redirect_uri: &str,
    token_url: &str,
    timeout: Duration,
    codex_cfg: Option<&CodexClientPolicy>,
    os_profile: Option<&str>,
) -> AppResult<OAuthTokenResponse> {
    validate_oauth_endpoint_url(token_url, OPENAI_OAUTH_TOKEN_URL)?;
    let guard = pool.acquire_oauth_client(account_id, proxy)?;
    let form = [
        ("grant_type", "authorization_code"),
        ("client_id", OPENAI_OAUTH_CLIENT_ID),
        ("code", code),
        ("code_verifier", code_verifier),
        ("redirect_uri", redirect_uri),
    ];
    let mut req = guard
        .client()
        .post(token_url)
        .header("Accept", "application/json")
        .form(&form);
    for (k, v) in build_codex_oauth_client_headers_for_profile(codex_cfg, os_profile) {
        req = req.header(k, v);
    }
    let resp = tokio::time::timeout(timeout, req.send())
        .await
        .map_err(|_| {
            AppError::gateway_timeout("OAUTH_EXCHANGE_TIMEOUT", "OAuth token exchange timed out")
        })?
        .map_err(|e| {
            let (h2_recorded, safe_err) = handle_oauth_transport_error(pool, account_id, proxy, &e);
            warn!(account_id, h2_recorded, error = %safe_err, "OAuth token exchange network error");
            AppError::service_unavailable(
                ErrorPhase::Upstream,
                "OAUTH_EXCHANGE_TRANSPORT_ERROR",
                "OAuth token exchange failed due to upstream network error",
                Some(10),
            )
        })?;
    let status = resp.status();
    let text = read_response_text_bounded(resp, OAUTH_MAX_BODY_BYTES, timeout).await?;
    if !status.is_success() {
        return Err(AppError::bad_request(
            "OAUTH_EXCHANGE_FAILED",
            format!(
                "OAuth exchange failed ({status}): {}",
                sanitize_oauth_error(&text)
            ),
        ));
    }
    let tok: OAuthTokenResponse = serde_json::from_str(&text)
        .map_err(|e| AppError::Internal(anyhow::anyhow!("Invalid OAuth token JSON: {e}")))?;
    // R2-219: Reject obviously expired freshly-exchanged id_token (allow 300s clock skew).
    if let Some(ref idt) = tok.id_token {
        let claims = parse_id_token_claims(idt);
        if let Some(exp) = claims.exp
            && exp + 300 < Utc::now().timestamp()
        {
            return Err(AppError::bad_request(
                "OAUTH_ID_TOKEN_EXPIRED",
                "OAuth id_token is already expired",
            ));
        }
    }
    Ok(tok)
}

/// Refresh OpenAI OAuth access token via the SAME unified `(account_id, proxy_id)` `wreq` Firefox client.
/// Distinguishes permanent rejection (`OAUTH_REFRESH_REJECTED`) from transient 429/5xx/network errors (`OAUTH_REFRESH_TRANSIENT`) (R2-124).
pub async fn refresh_oauth_token(
    pool: &UpstreamClientPool,
    account_id: i64,
    proxy: Option<&ProxySnapshot>,
    refresh_token: &str,
) -> AppResult<OAuthTokenResponse> {
    refresh_oauth_token_with_policy(
        pool,
        account_id,
        proxy,
        refresh_token,
        None,
        None,
        OAuthRefreshReason::UnauthorizedRecovery,
    )
    .await
}

/// Refresh OpenAI OAuth access token with explicit runtime `CodexClientPolicy`, OS profile, and refresh reason.
pub async fn refresh_oauth_token_with_policy(
    pool: &UpstreamClientPool,
    account_id: i64,
    proxy: Option<&ProxySnapshot>,
    refresh_token: &str,
    codex_cfg: Option<&CodexClientPolicy>,
    os_profile: Option<&str>,
    refresh_reason: OAuthRefreshReason,
) -> AppResult<OAuthTokenResponse> {
    refresh_oauth_token_at_with_policy(
        pool,
        account_id,
        proxy,
        refresh_token,
        OPENAI_OAUTH_TOKEN_URL,
        OAUTH_REQUEST_TIMEOUT,
        codex_cfg,
        os_profile,
        refresh_reason,
    )
    .await
}

#[doc(hidden)]
pub async fn refresh_oauth_token_at(
    pool: &UpstreamClientPool,
    account_id: i64,
    proxy: Option<&ProxySnapshot>,
    refresh_token: &str,
    token_url: &str,
    timeout: Duration,
) -> AppResult<OAuthTokenResponse> {
    refresh_oauth_token_at_with_policy(
        pool,
        account_id,
        proxy,
        refresh_token,
        token_url,
        timeout,
        None,
        None,
        OAuthRefreshReason::UnauthorizedRecovery,
    )
    .await
}

#[doc(hidden)]
#[allow(clippy::too_many_arguments)]
pub async fn refresh_oauth_token_at_with_policy(
    pool: &UpstreamClientPool,
    account_id: i64,
    proxy: Option<&ProxySnapshot>,
    refresh_token: &str,
    token_url: &str,
    timeout: Duration,
    codex_cfg: Option<&CodexClientPolicy>,
    os_profile: Option<&str>,
    refresh_reason: OAuthRefreshReason,
) -> AppResult<OAuthTokenResponse> {
    validate_oauth_endpoint_url(token_url, OPENAI_OAUTH_TOKEN_URL)?;
    let guard = pool.acquire_oauth_client(account_id, proxy)?;
    let body = serde_json::json!({
        "client_id": OPENAI_OAUTH_CLIENT_ID,
        "grant_type": "refresh_token",
        "refresh_token": refresh_token,
        // R2-124: Include offline_access to preserve refresh token rotation.
        "scope": "openid profile email offline_access",
        "refresh_reason": refresh_reason.as_str(),
    });
    let mut req = guard
        .client()
        .post(token_url)
        .header("Accept", "application/json")
        .json(&body);
    for (k, v) in build_codex_oauth_client_headers_for_profile(codex_cfg, os_profile) {
        req = req.header(k, v);
    }
    let resp = tokio::time::timeout(timeout, req.send())
        .await
        .map_err(|_| {
            AppError::service_unavailable(
                ErrorPhase::Upstream,
                "OAUTH_REFRESH_TRANSIENT",
                "OAuth refresh timed out",
                Some(30),
            )
        })?
        .map_err(|e| {
            let (h2_recorded, safe_err) = handle_oauth_transport_error(pool, account_id, proxy, &e);
            warn!(account_id, h2_recorded, error = %safe_err, "OAuth token refresh transport error");
            AppError::service_unavailable(
                ErrorPhase::Upstream,
                "OAUTH_REFRESH_TRANSIENT",
                "OAuth token refresh failed due to upstream network error",
                Some(30),
            )
        })?;
    let status = resp.status();
    let text = read_response_text_bounded(resp, OAUTH_MAX_BODY_BYTES, timeout)
        .await
        .map_err(|_| {
            AppError::service_unavailable(
                ErrorPhase::Upstream,
                "OAUTH_REFRESH_TRANSIENT",
                "OAuth refresh response read failed",
                Some(30),
            )
        })?;
    if !status.is_success() {
        let msg = format!(
            "OAuth refresh failed ({status}): {}",
            sanitize_oauth_error(&text)
        );
        if is_permanent_oauth_refresh_rejection(status, &text) {
            return Err(AppError::unauthorized("OAUTH_REFRESH_REJECTED", msg));
        }
        return Err(AppError::service_unavailable(
            ErrorPhase::Upstream,
            "OAUTH_REFRESH_TRANSIENT",
            msg,
            Some(30),
        ));
    }
    serde_json::from_str(&text)
        .map_err(|e| AppError::Internal(anyhow::anyhow!("Invalid refresh response: {e}")))
}

/// Fetch live 5h/7d quota & credits from `chatgpt.com/backend-api/wham/usage` via `wreq` Firefox client.
pub async fn fetch_wham_usage(
    pool: &UpstreamClientPool,
    account_id: i64,
    proxy: Option<&ProxySnapshot>,
    access_token: &str,
    chatgpt_account_id: Option<&str>,
) -> AppResult<CodexQuotaSnapshot> {
    fetch_wham_usage_with_policy(pool, account_id, proxy, access_token, chatgpt_account_id, None)
        .await
}

/// Fetch live 5h/7d quota & credits from `chatgpt.com/backend-api/wham/usage` with explicit runtime `CodexClientPolicy`.
pub async fn fetch_wham_usage_with_policy(
    pool: &UpstreamClientPool,
    account_id: i64,
    proxy: Option<&ProxySnapshot>,
    access_token: &str,
    chatgpt_account_id: Option<&str>,
    codex_cfg: Option<&CodexClientPolicy>,
) -> AppResult<CodexQuotaSnapshot> {
    fetch_wham_usage_with_profile(
        pool,
        account_id,
        proxy,
        access_token,
        chatgpt_account_id,
        codex_cfg,
        None,
    )
    .await
}

/// Fetch live 5h/7d quota & credits from `chatgpt.com/backend-api/wham/usage` with explicit policy and OS profile.
pub async fn fetch_wham_usage_with_profile(
    pool: &UpstreamClientPool,
    account_id: i64,
    proxy: Option<&ProxySnapshot>,
    access_token: &str,
    chatgpt_account_id: Option<&str>,
    codex_cfg: Option<&CodexClientPolicy>,
    os_profile: Option<&str>,
) -> AppResult<CodexQuotaSnapshot> {
    fetch_wham_usage_at_with_profile(
        pool,
        account_id,
        proxy,
        access_token,
        chatgpt_account_id,
        CHATGPT_WHAM_USAGE_URL,
        OAUTH_REQUEST_TIMEOUT,
        codex_cfg,
        os_profile,
    )
    .await
}

#[doc(hidden)]
#[allow(clippy::too_many_arguments)]
pub async fn fetch_wham_usage_at(
    pool: &UpstreamClientPool,
    account_id: i64,
    proxy: Option<&ProxySnapshot>,
    access_token: &str,
    chatgpt_account_id: Option<&str>,
    wham_url: &str,
    timeout: Duration,
) -> AppResult<CodexQuotaSnapshot> {
    fetch_wham_usage_at_with_policy(
        pool,
        account_id,
        proxy,
        access_token,
        chatgpt_account_id,
        wham_url,
        timeout,
        None,
    )
    .await
}

#[doc(hidden)]
#[allow(clippy::too_many_arguments)]
pub async fn fetch_wham_usage_at_with_policy(
    pool: &UpstreamClientPool,
    account_id: i64,
    proxy: Option<&ProxySnapshot>,
    access_token: &str,
    chatgpt_account_id: Option<&str>,
    wham_url: &str,
    timeout: Duration,
    codex_cfg: Option<&CodexClientPolicy>,
) -> AppResult<CodexQuotaSnapshot> {
    fetch_wham_usage_at_with_profile(
        pool,
        account_id,
        proxy,
        access_token,
        chatgpt_account_id,
        wham_url,
        timeout,
        codex_cfg,
        None,
    )
    .await
}

#[doc(hidden)]
#[allow(clippy::too_many_arguments)]
pub async fn fetch_wham_usage_at_with_profile(
    pool: &UpstreamClientPool,
    account_id: i64,
    proxy: Option<&ProxySnapshot>,
    access_token: &str,
    chatgpt_account_id: Option<&str>,
    wham_url: &str,
    timeout: Duration,
    codex_cfg: Option<&CodexClientPolicy>,
    os_profile: Option<&str>,
) -> AppResult<CodexQuotaSnapshot> {
    validate_oauth_endpoint_url(wham_url, CHATGPT_WHAM_USAGE_URL)?;
    let proxy_id = proxy.map(|p| p.id);
    let cookie_hdr = pool.infra_cookie_header_for_request_with_affinity(
        account_id,
        proxy_id,
        wham_url,
        Some("__wham__"),
    );
    let guard = pool.acquire_oauth_client(account_id, proxy)?;
    let req = with_codex_wham_headers_for_profile(
        guard.client().get(wham_url),
        access_token,
        chatgpt_account_id,
        true,
        codex_cfg,
        os_profile,
        cookie_hdr.as_deref(),
    );
    let resp = tokio::time::timeout(timeout, req.send())
        .await
        .map_err(|_| {
            AppError::gateway_timeout("WHAM_USAGE_TIMEOUT", "wham/usage request timed out")
        })?
        .map_err(|e| {
            let (h2_recorded, safe_err) = handle_oauth_transport_error(pool, account_id, proxy, &e);
            warn!(account_id, h2_recorded, error = %safe_err, "wham/usage transport error");
            AppError::service_unavailable(
                ErrorPhase::Upstream,
                "WHAM_USAGE_TRANSPORT_ERROR",
                "Failed to reach upstream usage endpoint",
                Some(30),
            )
        })?;
    pool.record_infra_cookies_from_response_with_affinity(
        account_id,
        proxy_id,
        wham_url,
        resp.headers(),
        Some("__wham__"),
    );
    let status = resp.status();
    let text = read_response_text_bounded(resp, 1024 * 1024, timeout).await?;
    if !status.is_success() {
        let detail = sanitize_oauth_error(&text);
        if status.as_u16() == 401 {
            return Err(AppError::service_unavailable(
                ErrorPhase::Upstream,
                "WHAM_USAGE_UNAUTHORIZED",
                format!("wham/usage failed ({status}): {detail}"),
                Some(30),
            ));
        }
        return Err(AppError::service_unavailable(
            ErrorPhase::Upstream,
            "WHAM_USAGE_HTTP_ERROR",
            format!("wham/usage failed ({status}): {detail}"),
            Some(30),
        ));
    }
    let raw: serde_json::Value = serde_json::from_str(&text)
        .map_err(|e| AppError::Internal(anyhow::anyhow!("Invalid wham/usage JSON: {e}")))?;

    let mut snap = CodexQuotaSnapshot {
        plan_type: raw
            .get("plan_type")
            .and_then(|v| v.as_str())
            .map(ToString::to_string),
        credits_balance: raw
            .pointer("/credits/balance")
            .and_then(|v| v.as_f64().or_else(|| v.as_str()?.parse().ok()))
            .filter(|f| f.is_finite()),
        credits_has_credits: raw
            .pointer("/credits/has_credits")
            .and_then(|v| v.as_bool()),
        credits_unlimited: raw
            .pointer("/credits/unlimited")
            .and_then(|v| v.as_bool()),
        raw: raw.clone(),
        ..Default::default()
    };

    let now = Utc::now();
    for (idx, ptr) in ["/rate_limit/primary_window", "/rate_limit/secondary_window"]
        .iter()
        .enumerate()
    {
        if let Some(win) = raw.pointer(ptr) {
            let used = win
                .get("used_percent")
                .and_then(|v| v.as_f64())
                .filter(|f| f.is_finite())
                .map(|f| f.clamp(0.0, 100.0));
            let mins = win
                .get("limit_window_seconds")
                .and_then(|v| v.as_i64())
                .map(|s| (s / 60).clamp(1, 60 * 24 * 365));
            // R2-237: Clamp reset_after_seconds and use TimeDelta::try_seconds to prevent chrono panics.
            let reset_at = win
                .get("reset_at")
                .and_then(|v| v.as_i64())
                .and_then(|ts| DateTime::from_timestamp(ts, 0))
                .or_else(|| {
                    win.get("reset_after_seconds")
                        .and_then(|v| v.as_i64())
                        .and_then(|s| TimeDelta::try_seconds(s.clamp(0, 86_400 * 365)))
                        .map(|d| now + d)
                });

            let is_short = match mins {
                Some(m) => m <= 360,
                None => idx == 0,
            };
            if is_short {
                if snap.five_hour_used_percent.is_none() {
                    snap.five_hour_used_percent = used;
                    snap.five_hour_reset_at = reset_at;
                }
            } else if snap.seven_day_used_percent.is_none() {
                snap.seven_day_used_percent = used;
                snap.seven_day_reset_at = reset_at;
                snap.seven_day_window_minutes = mins;
            }
        }
    }

    Ok(snap)
}

fn parse_upstream_timestamp(val: Option<&serde_json::Value>) -> Option<DateTime<Utc>> {
    let v = val?;
    let from_positive_secs = |secs: i64| -> Option<DateTime<Utc>> {
        if secs <= 0 {
            return None;
        }
        if secs > 10_000_000_000 {
            return DateTime::from_timestamp_millis(secs);
        }
        DateTime::from_timestamp(secs, 0)
    };
    if let Some(secs) = v.as_i64() {
        return from_positive_secs(secs);
    }
    if let Some(f) = v.as_f64().filter(|f| f.is_finite() && *f > 0.0) {
        return from_positive_secs(f as i64);
    }
    if let Some(s) = v.as_str() {
        let trimmed = s.trim();
        if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
            return Some(dt.with_timezone(&Utc));
        }
        if let Ok(secs) = trimmed.parse::<i64>() {
            return from_positive_secs(secs);
        }
        if let Ok(f) = trimmed.parse::<f64>()
            && f.is_finite()
            && f > 0.0
        {
            return from_positive_secs(f as i64);
        }
    }
    None
}

fn is_reset_credit_available(status: &str, expires_at: Option<DateTime<Utc>>, now: DateTime<Utc>) -> bool {
    let norm = status.trim().to_ascii_lowercase();
    let status_ok = matches!(norm.as_str(), "" | "available" | "active" | "unused");
    status_ok && expires_at.is_none_or(|exp| exp > now)
}

/// Fetch banked rate-limit reset credits from `chatgpt.com/backend-api/wham/rate-limit-reset-credits`.
pub async fn fetch_wham_reset_credits(
    pool: &UpstreamClientPool,
    account_id: i64,
    proxy: Option<&ProxySnapshot>,
    access_token: &str,
    chatgpt_account_id: Option<&str>,
) -> AppResult<ResetCreditsSnapshot> {
    fetch_wham_reset_credits_with_policy(
        pool,
        account_id,
        proxy,
        access_token,
        chatgpt_account_id,
        None,
    )
    .await
}

/// Fetch banked rate-limit reset credits with explicit runtime `CodexClientPolicy`.
pub async fn fetch_wham_reset_credits_with_policy(
    pool: &UpstreamClientPool,
    account_id: i64,
    proxy: Option<&ProxySnapshot>,
    access_token: &str,
    chatgpt_account_id: Option<&str>,
    codex_cfg: Option<&CodexClientPolicy>,
) -> AppResult<ResetCreditsSnapshot> {
    fetch_wham_reset_credits_with_profile(
        pool,
        account_id,
        proxy,
        access_token,
        chatgpt_account_id,
        codex_cfg,
        None,
    )
    .await
}

/// Fetch banked rate-limit reset credits with explicit runtime `CodexClientPolicy` and OS profile.
pub async fn fetch_wham_reset_credits_with_profile(
    pool: &UpstreamClientPool,
    account_id: i64,
    proxy: Option<&ProxySnapshot>,
    access_token: &str,
    chatgpt_account_id: Option<&str>,
    codex_cfg: Option<&CodexClientPolicy>,
    os_profile: Option<&str>,
) -> AppResult<ResetCreditsSnapshot> {
    fetch_wham_reset_credits_at_with_profile(
        pool,
        account_id,
        proxy,
        access_token,
        chatgpt_account_id,
        CHATGPT_WHAM_RESET_CREDITS_URL,
        OAUTH_REQUEST_TIMEOUT,
        codex_cfg,
        os_profile,
    )
    .await
}

#[doc(hidden)]
#[allow(clippy::too_many_arguments)]
pub async fn fetch_wham_reset_credits_at(
    pool: &UpstreamClientPool,
    account_id: i64,
    proxy: Option<&ProxySnapshot>,
    access_token: &str,
    chatgpt_account_id: Option<&str>,
    reset_credits_url: &str,
    timeout: Duration,
) -> AppResult<ResetCreditsSnapshot> {
    fetch_wham_reset_credits_at_with_policy(
        pool,
        account_id,
        proxy,
        access_token,
        chatgpt_account_id,
        reset_credits_url,
        timeout,
        None,
    )
    .await
}

#[doc(hidden)]
#[allow(clippy::too_many_arguments)]
pub async fn fetch_wham_reset_credits_at_with_policy(
    pool: &UpstreamClientPool,
    account_id: i64,
    proxy: Option<&ProxySnapshot>,
    access_token: &str,
    chatgpt_account_id: Option<&str>,
    reset_credits_url: &str,
    timeout: Duration,
    codex_cfg: Option<&CodexClientPolicy>,
) -> AppResult<ResetCreditsSnapshot> {
    fetch_wham_reset_credits_at_with_profile(
        pool,
        account_id,
        proxy,
        access_token,
        chatgpt_account_id,
        reset_credits_url,
        timeout,
        codex_cfg,
        None,
    )
    .await
}

#[doc(hidden)]
#[allow(clippy::too_many_arguments)]
pub async fn fetch_wham_reset_credits_at_with_profile(
    pool: &UpstreamClientPool,
    account_id: i64,
    proxy: Option<&ProxySnapshot>,
    access_token: &str,
    chatgpt_account_id: Option<&str>,
    reset_credits_url: &str,
    timeout: Duration,
    codex_cfg: Option<&CodexClientPolicy>,
    os_profile: Option<&str>,
) -> AppResult<ResetCreditsSnapshot> {
    validate_oauth_endpoint_url(reset_credits_url, CHATGPT_WHAM_RESET_CREDITS_URL)?;
    let proxy_id = proxy.map(|p| p.id);
    let cookie_hdr = pool.infra_cookie_header_for_request_with_affinity(
        account_id,
        proxy_id,
        reset_credits_url,
        Some("__wham__"),
    );
    let guard = pool.acquire_oauth_client(account_id, proxy)?;
    let req = with_codex_wham_headers_for_profile(
        guard.client().get(reset_credits_url),
        access_token,
        chatgpt_account_id,
        true,
        codex_cfg,
        os_profile,
        cookie_hdr.as_deref(),
    );
    let resp = tokio::time::timeout(timeout, req.send())
        .await
        .map_err(|_| {
            AppError::gateway_timeout(
                "WHAM_RESET_CREDITS_TIMEOUT",
                "wham/rate-limit-reset-credits request timed out",
            )
        })?
        .map_err(|e| {
            let (h2_recorded, safe_err) = handle_oauth_transport_error(pool, account_id, proxy, &e);
            warn!(account_id, h2_recorded, error = %safe_err, "wham/rate-limit-reset-credits transport error");
            AppError::service_unavailable(
                ErrorPhase::Upstream,
                "WHAM_RESET_CREDITS_TRANSPORT_ERROR",
                "Failed to reach upstream reset credits endpoint",
                Some(30),
            )
        })?;
    pool.record_infra_cookies_from_response_with_affinity(
        account_id,
        proxy_id,
        reset_credits_url,
        resp.headers(),
        Some("__wham__"),
    );
    let status = resp.status();
    let text = read_response_text_bounded(resp, OAUTH_MAX_BODY_BYTES, timeout).await?;
    if !status.is_success() {
        let detail = sanitize_oauth_error(&text);
        if status.as_u16() == 401 {
            return Err(AppError::service_unavailable(
                ErrorPhase::Upstream,
                "WHAM_RESET_CREDITS_UNAUTHORIZED",
                format!("wham/rate-limit-reset-credits failed ({status}): {detail}"),
                Some(30),
            ));
        }
        return Err(AppError::service_unavailable(
            ErrorPhase::Upstream,
            "WHAM_RESET_CREDITS_HTTP_ERROR",
            format!("wham/rate-limit-reset-credits failed ({status}): {detail}"),
            Some(30),
        ));
    }
    let raw: serde_json::Value = serde_json::from_str(&text).map_err(|e| {
        AppError::Internal(anyhow::anyhow!(
            "Invalid wham/rate-limit-reset-credits JSON: {e}"
        ))
    })?;

    let now = Utc::now();
    let raw_items = raw
        .get("credits")
        .or_else(|| raw.get("items"))
        .or_else(|| raw.get("data"))
        .and_then(|v| v.as_array());

    let mut available_items: Vec<ResetCreditItem> = Vec::new();
    if let Some(arr) = raw_items {
        for item in arr.iter().take(100) {
            let cid = item
                .get("credit_id")
                .or_else(|| item.get("id"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .unwrap_or("")
                .to_string();
            let st = item
                .get("status")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .unwrap_or("available")
                .to_string();
            let granted_at = parse_upstream_timestamp(item.get("granted_at"));
            let expires_at = parse_upstream_timestamp(
                item.get("expires_at").or_else(|| item.get("expires_at_ts")),
            );
            if is_reset_credit_available(&st, expires_at, now) {
                available_items.push(ResetCreditItem {
                    credit_id: cid,
                    status: if st.is_empty() {
                        "available".to_string()
                    } else {
                        st
                    },
                    granted_at,
                    expires_at,
                });
            }
        }
    }

    // Sort FIFO by earliest expiration so consuming prefers credits expiring soonest
    available_items.sort_by(|a, b| match (a.expires_at, b.expires_at) {
        (Some(ea), Some(eb)) => ea.cmp(&eb),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => a.credit_id.cmp(&b.credit_id),
    });

    let explicit_available = raw
        .get("available_count")
        .or_else(|| raw.get("remaining_count"))
        .and_then(|v| v.as_i64())
        .map(|n| n.max(0));

    let available_count = match explicit_available {
        Some(n) => {
            // When `raw_items` is non-empty and not truncated (< 100), prevent stale upstream
            // `available_count > 0` from contradicting all-expired / non-available parsed items.
            if let Some(arr) = raw_items
                && !arr.is_empty()
                && arr.len() < 100
            {
                let parsed_len = available_items.len() as i64;
                if n > parsed_len {
                    warn!(
                        account_id,
                        explicit_available = n,
                        parsed_available = parsed_len,
                        raw_items_len = arr.len(),
                        "wham/rate-limit-reset-credits available_count exceeds non-truncated available items; clamping"
                    );
                }
                n.min(parsed_len)
            } else {
                n
            }
        }
        None if raw_items.is_some() => available_items.len() as i64,
        None => raw
            .get("count")
            .and_then(|v| v.as_i64())
            .map(|n| n.max(0))
            .unwrap_or(0),
    };
    let next_expires_at = available_items.iter().find_map(|c| c.expires_at);

    Ok(ResetCreditsSnapshot {
        available_count,
        credits: available_items,
        next_expires_at,
    })
}

/// Consume one banked rate-limit reset credit via `POST /backend-api/wham/rate-limit-reset-credits/consume`.
pub async fn consume_wham_reset_credit(
    pool: &UpstreamClientPool,
    account_id: i64,
    proxy: Option<&ProxySnapshot>,
    access_token: &str,
    chatgpt_account_id: Option<&str>,
    credit_id: Option<&str>,
    redeem_request_id: &str,
) -> AppResult<ResetCreditConsumeResult> {
    consume_wham_reset_credit_with_policy(
        pool,
        account_id,
        proxy,
        access_token,
        chatgpt_account_id,
        credit_id,
        redeem_request_id,
        None,
    )
    .await
}

/// Consume one banked rate-limit reset credit with explicit runtime `CodexClientPolicy`.
#[allow(clippy::too_many_arguments)]
pub async fn consume_wham_reset_credit_with_policy(
    pool: &UpstreamClientPool,
    account_id: i64,
    proxy: Option<&ProxySnapshot>,
    access_token: &str,
    chatgpt_account_id: Option<&str>,
    credit_id: Option<&str>,
    redeem_request_id: &str,
    codex_cfg: Option<&CodexClientPolicy>,
) -> AppResult<ResetCreditConsumeResult> {
    consume_wham_reset_credit_with_profile(
        pool,
        account_id,
        proxy,
        access_token,
        chatgpt_account_id,
        credit_id,
        redeem_request_id,
        codex_cfg,
        None,
    )
    .await
}

/// Consume one banked rate-limit reset credit with explicit runtime `CodexClientPolicy` and OS profile.
#[allow(clippy::too_many_arguments)]
pub async fn consume_wham_reset_credit_with_profile(
    pool: &UpstreamClientPool,
    account_id: i64,
    proxy: Option<&ProxySnapshot>,
    access_token: &str,
    chatgpt_account_id: Option<&str>,
    credit_id: Option<&str>,
    redeem_request_id: &str,
    codex_cfg: Option<&CodexClientPolicy>,
    os_profile: Option<&str>,
) -> AppResult<ResetCreditConsumeResult> {
    consume_wham_reset_credit_at_with_profile(
        pool,
        account_id,
        proxy,
        access_token,
        chatgpt_account_id,
        credit_id,
        redeem_request_id,
        CHATGPT_WHAM_RESET_CREDITS_CONSUME_URL,
        OAUTH_REQUEST_TIMEOUT,
        codex_cfg,
        os_profile,
    )
    .await
}

#[doc(hidden)]
#[allow(clippy::too_many_arguments)]
pub async fn consume_wham_reset_credit_at(
    pool: &UpstreamClientPool,
    account_id: i64,
    proxy: Option<&ProxySnapshot>,
    access_token: &str,
    chatgpt_account_id: Option<&str>,
    credit_id: Option<&str>,
    redeem_request_id: &str,
    consume_url: &str,
    timeout: Duration,
) -> AppResult<ResetCreditConsumeResult> {
    consume_wham_reset_credit_at_with_policy(
        pool,
        account_id,
        proxy,
        access_token,
        chatgpt_account_id,
        credit_id,
        redeem_request_id,
        consume_url,
        timeout,
        None,
    )
    .await
}

#[doc(hidden)]
#[allow(clippy::too_many_arguments)]
pub async fn consume_wham_reset_credit_at_with_policy(
    pool: &UpstreamClientPool,
    account_id: i64,
    proxy: Option<&ProxySnapshot>,
    access_token: &str,
    chatgpt_account_id: Option<&str>,
    credit_id: Option<&str>,
    redeem_request_id: &str,
    consume_url: &str,
    timeout: Duration,
    codex_cfg: Option<&CodexClientPolicy>,
) -> AppResult<ResetCreditConsumeResult> {
    consume_wham_reset_credit_at_with_profile(
        pool,
        account_id,
        proxy,
        access_token,
        chatgpt_account_id,
        credit_id,
        redeem_request_id,
        consume_url,
        timeout,
        codex_cfg,
        None,
    )
    .await
}

#[doc(hidden)]
#[allow(clippy::too_many_arguments)]
pub async fn consume_wham_reset_credit_at_with_profile(
    pool: &UpstreamClientPool,
    account_id: i64,
    proxy: Option<&ProxySnapshot>,
    access_token: &str,
    chatgpt_account_id: Option<&str>,
    credit_id: Option<&str>,
    redeem_request_id: &str,
    consume_url: &str,
    timeout: Duration,
    codex_cfg: Option<&CodexClientPolicy>,
    os_profile: Option<&str>,
) -> AppResult<ResetCreditConsumeResult> {
    validate_oauth_endpoint_url(consume_url, CHATGPT_WHAM_RESET_CREDITS_CONSUME_URL)?;
    let proxy_id = proxy.map(|p| p.id);
    let cookie_hdr = pool.infra_cookie_header_for_request_with_affinity(
        account_id,
        proxy_id,
        consume_url,
        Some("__wham__"),
    );
    let guard = pool.acquire_oauth_client(account_id, proxy)?;
    let mut payload = serde_json::Map::new();
    let trimmed_cid = credit_id.map(str::trim).filter(|s| !s.is_empty());
    if let Some(cid) = trimmed_cid {
        payload.insert("credit_id".into(), serde_json::Value::String(cid.to_string()));
    }
    payload.insert(
        "redeem_request_id".into(),
        serde_json::Value::String(redeem_request_id.to_string()),
    );

    let req = with_codex_wham_headers_for_profile(
        guard
            .client()
            .post(consume_url)
            .json(&serde_json::Value::Object(payload)),
        access_token,
        chatgpt_account_id,
        true,
        codex_cfg,
        os_profile,
        cookie_hdr.as_deref(),
    );

    let resp = tokio::time::timeout(timeout, req.send())
        .await
        .map_err(|_| {
            AppError::gateway_timeout(
                "WHAM_RESET_CONSUME_TIMEOUT",
                "wham/rate-limit-reset-credits/consume request timed out",
            )
        })?
        .map_err(|e| {
            let (h2_recorded, safe_err) = handle_oauth_transport_error(pool, account_id, proxy, &e);
            warn!(account_id, h2_recorded, error = %safe_err, "wham/rate-limit-reset-credits/consume transport error");
            AppError::service_unavailable(
                ErrorPhase::Upstream,
                "WHAM_RESET_CONSUME_TRANSPORT_ERROR",
                "Failed to reach upstream reset credit consume endpoint",
                Some(30),
            )
        })?;
    pool.record_infra_cookies_from_response_with_affinity(
        account_id,
        proxy_id,
        consume_url,
        resp.headers(),
        Some("__wham__"),
    );
    let status = resp.status();
    let text = read_response_text_bounded(resp, OAUTH_MAX_BODY_BYTES, timeout).await?;
    if !status.is_success() {
        let detail = sanitize_oauth_error(&text);
        if status.as_u16() == 401 {
            return Err(AppError::service_unavailable(
                ErrorPhase::Upstream,
                "WHAM_RESET_CONSUME_UNAUTHORIZED",
                format!("wham/rate-limit-reset-credits/consume failed ({status}): {detail}"),
                Some(30),
            ));
        }
        return Err(AppError::service_unavailable(
            ErrorPhase::Upstream,
            "WHAM_RESET_CONSUME_HTTP_ERROR",
            format!("wham/rate-limit-reset-credits/consume failed ({status}): {detail}"),
            Some(30),
        ));
    }

    let val: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
    Ok(ResetCreditConsumeResult {
        credit_id: trimmed_cid.unwrap_or("").to_string(),
        redeem_request_id: redeem_request_id.to_string(),
        code: val
            .get("code")
            .and_then(|v| v.as_str())
            .map(ToString::to_string),
        windows_reset: val.get("windows_reset").and_then(|v| v.as_i64()),
    })
}

/// Fetch subscription expiry timestamp & plan type from `chatgpt.com/backend-api/subscriptions`.
pub async fn fetch_subscription_expiry(
    pool: &UpstreamClientPool,
    account_id: i64,
    proxy: Option<&ProxySnapshot>,
    access_token: &str,
    chatgpt_account_id: Option<&str>,
) -> AppResult<(Option<String>, Option<DateTime<Utc>>)> {
    fetch_subscription_expiry_with_policy(
        pool,
        account_id,
        proxy,
        access_token,
        chatgpt_account_id,
        None,
    )
    .await
}

/// Fetch subscription expiry timestamp & plan type with explicit runtime `CodexClientPolicy`.
pub async fn fetch_subscription_expiry_with_policy(
    pool: &UpstreamClientPool,
    account_id: i64,
    proxy: Option<&ProxySnapshot>,
    access_token: &str,
    chatgpt_account_id: Option<&str>,
    codex_cfg: Option<&CodexClientPolicy>,
) -> AppResult<(Option<String>, Option<DateTime<Utc>>)> {
    fetch_subscription_expiry_with_profile(
        pool,
        account_id,
        proxy,
        access_token,
        chatgpt_account_id,
        codex_cfg,
        None,
    )
    .await
}

/// Fetch subscription expiry timestamp & plan type with explicit runtime `CodexClientPolicy` and OS profile.
pub async fn fetch_subscription_expiry_with_profile(
    pool: &UpstreamClientPool,
    account_id: i64,
    proxy: Option<&ProxySnapshot>,
    access_token: &str,
    chatgpt_account_id: Option<&str>,
    codex_cfg: Option<&CodexClientPolicy>,
    os_profile: Option<&str>,
) -> AppResult<(Option<String>, Option<DateTime<Utc>>)> {
    fetch_subscription_expiry_at_with_profile(
        pool,
        account_id,
        proxy,
        access_token,
        chatgpt_account_id,
        CHATGPT_SUBSCRIPTIONS_URL,
        OAUTH_REQUEST_TIMEOUT,
        codex_cfg,
        os_profile,
    )
    .await
}

#[doc(hidden)]
#[allow(clippy::too_many_arguments)]
pub async fn fetch_subscription_expiry_at(
    pool: &UpstreamClientPool,
    account_id: i64,
    proxy: Option<&ProxySnapshot>,
    access_token: &str,
    chatgpt_account_id: Option<&str>,
    subscriptions_url: &str,
    timeout: Duration,
) -> AppResult<(Option<String>, Option<DateTime<Utc>>)> {
    fetch_subscription_expiry_at_with_policy(
        pool,
        account_id,
        proxy,
        access_token,
        chatgpt_account_id,
        subscriptions_url,
        timeout,
        None,
    )
    .await
}

#[doc(hidden)]
#[allow(clippy::too_many_arguments)]
pub async fn fetch_subscription_expiry_at_with_policy(
    pool: &UpstreamClientPool,
    account_id: i64,
    proxy: Option<&ProxySnapshot>,
    access_token: &str,
    chatgpt_account_id: Option<&str>,
    subscriptions_url: &str,
    timeout: Duration,
    codex_cfg: Option<&CodexClientPolicy>,
) -> AppResult<(Option<String>, Option<DateTime<Utc>>)> {
    fetch_subscription_expiry_at_with_profile(
        pool,
        account_id,
        proxy,
        access_token,
        chatgpt_account_id,
        subscriptions_url,
        timeout,
        codex_cfg,
        None,
    )
    .await
}

#[doc(hidden)]
#[allow(clippy::too_many_arguments)]
pub async fn fetch_subscription_expiry_at_with_profile(
    pool: &UpstreamClientPool,
    account_id: i64,
    proxy: Option<&ProxySnapshot>,
    access_token: &str,
    chatgpt_account_id: Option<&str>,
    subscriptions_url: &str,
    timeout: Duration,
    codex_cfg: Option<&CodexClientPolicy>,
    os_profile: Option<&str>,
) -> AppResult<(Option<String>, Option<DateTime<Utc>>)> {
    validate_oauth_endpoint_url(subscriptions_url, CHATGPT_SUBSCRIPTIONS_URL)?;
    let proxy_id = proxy.map(|p| p.id);
    let cookie_hdr = pool.infra_cookie_header_for_request_with_affinity(
        account_id,
        proxy_id,
        subscriptions_url,
        Some("__wham__"),
    );
    let guard = pool.acquire_oauth_client(account_id, proxy)?;
    let mut url = url::Url::parse(subscriptions_url).expect("valid subscriptions URL");
    // R2-124: Properly percent-encode account_id query parameter.
    if let Some(cid) = chatgpt_account_id
        && !cid.is_empty()
    {
        url.query_pairs_mut().append_pair("account_id", cid);
    }
    let req = with_codex_wham_headers_for_profile(
        guard.client().get(url.as_str()),
        access_token,
        chatgpt_account_id,
        false,
        codex_cfg,
        os_profile,
        cookie_hdr.as_deref(),
    );
    let resp = tokio::time::timeout(timeout, req.send())
        .await
        .map_err(|_| {
            AppError::gateway_timeout("SUBSCRIPTIONS_TIMEOUT", "subscriptions fetch timed out")
        })?
        .map_err(|e| {
            let (h2_recorded, safe_err) = handle_oauth_transport_error(pool, account_id, proxy, &e);
            warn!(account_id, h2_recorded, error = %safe_err, "subscriptions fetch transport error");
            AppError::service_unavailable(
                ErrorPhase::Upstream,
                "SUBSCRIPTIONS_TRANSPORT_ERROR",
                "Failed to reach upstream subscriptions endpoint",
                Some(30),
            )
        })?;
    pool.record_infra_cookies_from_response_with_affinity(
        account_id,
        proxy_id,
        url.as_str(),
        resp.headers(),
        Some("__wham__"),
    );
    if !resp.status().is_success() {
        return Ok((None, None));
    }
    let text = read_response_text_bounded(resp, OAUTH_MAX_BODY_BYTES, timeout)
        .await
        .unwrap_or_default();
    let val: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
    let plan = val
        .get("plan_type")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let expires = val
        .get("active_until")
        .and_then(|v| v.as_str())
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.with_timezone(&Utc));
    Ok((plan, expires))
}

fn sanitize_oauth_error(raw: &str) -> String {
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(raw) {
        let code = v
            .get("error")
            .and_then(|e| {
                e.as_str()
                    .or_else(|| e.get("code").and_then(|c| c.as_str()))
            })
            .unwrap_or("");
        let desc = v
            .get("error_description")
            .and_then(|d| d.as_str())
            .or_else(|| v.pointer("/error/message").and_then(|m| m.as_str()))
            .unwrap_or("");
        if !code.is_empty() && !desc.is_empty() {
            return clip(&format!("{code}: {desc}"), 180);
        }
        if !code.is_empty() {
            return clip(code, 180);
        }
        if !desc.is_empty() {
            return clip(desc, 180);
        }
    }
    "upstream rejected request".to_string()
}

fn clip(s: &str, max: usize) -> String {
    let mut chars = s.chars();
    let prefix: String = chars.by_ref().take(max).collect();
    if chars.next().is_some() {
        format!("{prefix}...")
    } else {
        prefix
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clip_handles_multibyte_utf8_safely() {
        let zh = "代理返回错误：访问受限，请检查账号状态与网络配置！";
        let out = clip(zh, 6);
        assert_eq!(out, "代理返回错误...");
        assert_eq!(clip("short", 10), "short");
    }

    #[test]
    fn permanent_vs_transient_oauth_refresh_classification() {
        assert!(is_permanent_oauth_refresh_rejection(
            http::StatusCode::BAD_REQUEST,
            r#"{"error":"invalid_grant"}"#
        ));
        assert!(!is_permanent_oauth_refresh_rejection(
            http::StatusCode::TOO_MANY_REQUESTS,
            r#"{"error":"rate_limit_exceeded"}"#
        ));
        assert!(!is_permanent_oauth_refresh_rejection(
            http::StatusCode::SERVICE_UNAVAILABLE,
            "upstream unavailable"
        ));
    }

    #[test]
    fn clamp_expires_in_bounds() {
        assert_eq!(clamp_oauth_expires_in(Some(-10)), 60);
        assert_eq!(clamp_oauth_expires_in(Some(0)), 60);
        assert_eq!(clamp_oauth_expires_in(Some(i64::MAX)), 86_400 * 365);
    }

    #[tokio::test]
    async fn oauth_endpoint_override_guard_allows_official_and_strict_loopback_only() {
        // Exact official constant and strict loopback IP literals (127.0.0.1 / [::1]) pass (BE-21)
        assert!(validate_oauth_endpoint_url(OPENAI_OAUTH_TOKEN_URL, OPENAI_OAUTH_TOKEN_URL).is_ok());
        assert!(validate_oauth_endpoint_url("http://127.0.0.1:18080/oauth/token", OPENAI_OAUTH_TOKEN_URL).is_ok());
        assert!(validate_oauth_endpoint_url("http://[::1]:18080/oauth/token", OPENAI_OAUTH_TOKEN_URL).is_ok());
        assert!(validate_oauth_endpoint_url("https://127.0.0.1:8443/oauth/token", OPENAI_OAUTH_TOKEN_URL).is_ok());
        assert!(validate_oauth_endpoint_url("https://[::1]:8443/oauth/token", OPENAI_OAUTH_TOKEN_URL).is_ok());

        // Non-loopback, localhost domain (BE-21), spoofed official prefix, private/metadata IPs, bad schemes rejected
        for bad in [
            "not-a-url",
            "ftp://127.0.0.1/token",
            "file:///etc/passwd",
            "http://localhost:18080/oauth/token",
            "https://localhost:8443/oauth/token",
            "https://evil.example.com/oauth/token",
            "https://auth.openai.com.evil.com/oauth/token",
            "https://auth.openai.com/other",
            "http://169.254.169.254/latest/meta-data",
            "http://10.0.0.1/oauth/token",
            "http://127.0.0.2/oauth/token",
            "http://0.0.0.0:8080/oauth/token",
            "http://localhost.evil.com/oauth/token",
        ] {
            assert!(
                validate_oauth_endpoint_url(bad, OPENAI_OAUTH_TOKEN_URL).is_err(),
                "must reject non-loopback/invalid OAuth endpoint: {bad}"
            );
        }

        // All 4 `*_at` entry points fail closed before dialing any non-loopback target
        let pool = UpstreamClientPool::new();
        let to = Duration::from_secs(1);
        assert!(matches!(
            exchange_oauth_code_at(&pool, 1, None, "c", "v", "http://localhost/cb", "https://evil.example.com/t", to).await.unwrap_err(),
            AppError::Api { ref code, status: 400, .. } if code == "FORBIDDEN_OAUTH_ENDPOINT"
        ));
        assert!(matches!(
            refresh_oauth_token_at(&pool, 1, None, "rt", "http://169.254.169.254/t", to).await.unwrap_err(),
            AppError::Api { ref code, status: 400, .. } if code == "FORBIDDEN_OAUTH_ENDPOINT"
        ));
        assert!(matches!(
            fetch_wham_usage_at(&pool, 1, None, "at", None, "https://evil.example.com/u", to).await.unwrap_err(),
            AppError::Api { ref code, status: 400, .. } if code == "FORBIDDEN_OAUTH_ENDPOINT"
        ));
        assert!(matches!(
            fetch_subscription_expiry_at(&pool, 1, None, "at", None, "https://evil.example.com/s", to).await.unwrap_err(),
            AppError::Api { ref code, status: 400, .. } if code == "FORBIDDEN_OAUTH_ENDPOINT"
        ));
        assert!(matches!(
            fetch_wham_reset_credits_at(&pool, 1, None, "at", None, "https://evil.example.com/rc", to).await.unwrap_err(),
            AppError::Api { ref code, status: 400, .. } if code == "FORBIDDEN_OAUTH_ENDPOINT"
        ));
        assert!(matches!(
            consume_wham_reset_credit_at(&pool, 1, None, "at", None, Some("rc_1"), "req-1", "https://evil.example.com/rcc", to).await.unwrap_err(),
            AppError::Api { ref code, status: 400, .. } if code == "FORBIDDEN_OAUTH_ENDPOINT"
        ));
    }

    #[test]
    fn test_build_codex_oauth_client_headers_defaults_and_override() {
        let def = CodexClientPolicy::default();
        let h_default = build_codex_oauth_client_headers(None);
        assert_eq!(h_default[0], ("version", def.canonical_client_version.clone()));
        assert_eq!(h_default[1], ("originator", def.canonical_originator.clone()));
        assert_eq!(
            h_default[2],
            (
                "User-Agent",
                format!(
                    "{}/{} (Ubuntu 22.04; x86_64) xterm-256color",
                    def.canonical_originator, def.canonical_client_version
                )
            )
        );

        let custom = CodexClientPolicy {
            canonical_client_version: "0.199.0".into(),
            canonical_originator: "custom_codex".into(),
            ..Default::default()
        };
        let h_custom = build_codex_oauth_client_headers(Some(&custom));
        assert_eq!(h_custom[0], ("version", "0.199.0".to_string()));
        assert_eq!(h_custom[1], ("originator", "custom_codex".to_string()));
        assert_eq!(
            h_custom[2],
            (
                "User-Agent",
                "custom_codex/0.199.0 (Ubuntu 22.04; x86_64) xterm-256color".to_string()
            )
        );

        // Blank fields safely fall back to defaults
        let blank = CodexClientPolicy {
            canonical_client_version: "   ".into(),
            canonical_originator: "".into(),
            ..Default::default()
        };
        let h_blank = build_codex_oauth_client_headers(Some(&blank));
        assert_eq!(h_blank, h_default);
    }

    #[tokio::test]
    async fn test_wham_endpoints_attach_codex_headers_sanitize_errors_and_clamp_expired_credits() {
        use crate::test_support::{MockHttpAction, spawn_mock_http_server};
        use serde_json::json;
        use std::collections::HashMap;
        use std::sync::{Arc, Mutex};

        let captured: Arc<Mutex<HashMap<String, HashMap<String, String>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let captured_srv = captured.clone();
        let past_ts = (Utc::now() - TimeDelta::days(2)).timestamp();

        let server = spawn_mock_http_server(move |req| {
            let path = req.path.split('?').next().unwrap_or("").to_string();
            captured_srv
                .lock()
                .unwrap()
                .insert(path.clone(), req.headers.clone());
            match path.as_str() {
                "/usage" => MockHttpAction::Respond {
                    status: 200,
                    headers: vec![],
                    body: json!({"plan_type": "pro"}).to_string().into_bytes(),
                },
                "/credits-all-expired" => MockHttpAction::Respond {
                    status: 200,
                    headers: vec![],
                    body: json!({
                        "available_count": 3,
                        "credits": [
                            {"credit_id": "rc_1", "status": "available", "expires_at": past_ts},
                            {"credit_id": "rc_2", "status": "consumed", "expires_at": past_ts}
                        ]
                    })
                    .to_string()
                    .into_bytes(),
                },
                "/credits-truncated" => {
                    // 100 items all expired -> treated as potentially truncated, keeps explicit_available
                    let items: Vec<_> = (0..100)
                        .map(|i| json!({"credit_id": format!("rc_{i}"), "status": "expired", "expires_at": past_ts}))
                        .collect();
                    MockHttpAction::Respond {
                        status: 200,
                        headers: vec![],
                        body: json!({"available_count": 5, "credits": items})
                            .to_string()
                            .into_bytes(),
                    }
                }
                "/consume" => MockHttpAction::Respond {
                    status: 200,
                    headers: vec![],
                    body: json!({"code": "reset", "windows_reset": 1})
                        .to_string()
                        .into_bytes(),
                },
                "/sub" => MockHttpAction::Respond {
                    status: 200,
                    headers: vec![],
                    body: json!({"plan_type": " team "}).to_string().into_bytes(),
                },
                "/sub-blank-plan" => MockHttpAction::Respond {
                    status: 200,
                    headers: vec![],
                    body: json!({"plan_type": "   "}).to_string().into_bytes(),
                },
                "/drop" => MockHttpAction::DropConnection,
                _ => MockHttpAction::Respond {
                    status: 404,
                    headers: vec![],
                    body: b"{}".to_vec(),
                },
            }
        })
        .await;

        let pool = UpstreamClientPool::new();
        let to = Duration::from_secs(5);
        let expected = build_codex_oauth_client_headers(None);

        // 1. All 4 WHAM endpoints send canonical Codex User-Agent / originator / version
        let _ = fetch_wham_usage_at(&pool, 1, None, "at", Some("cid"), &server.http_url("/usage"), to)
            .await
            .unwrap();
        let rc_expired = fetch_wham_reset_credits_at(
            &pool,
            1,
            None,
            "at",
            Some("cid"),
            &server.http_url("/credits-all-expired"),
            to,
        )
        .await
        .unwrap();
        assert_eq!(rc_expired.available_count, 0);
        assert!(rc_expired.credits.is_empty());

        let rc_trunc = fetch_wham_reset_credits_at(
            &pool,
            1,
            None,
            "at",
            Some("cid"),
            &server.http_url("/credits-truncated"),
            to,
        )
        .await
        .unwrap();
        assert_eq!(rc_trunc.available_count, 5);

        let _ = consume_wham_reset_credit_at(
            &pool,
            1,
            None,
            "at",
            Some("cid"),
            Some("rc_1"),
            "req-1",
            &server.http_url("/consume"),
            to,
        )
        .await
        .unwrap();
        let (sub_plan, _) = fetch_subscription_expiry_at(
            &pool,
            1,
            None,
            "at",
            Some("cid"),
            &server.http_url("/sub"),
            to,
        )
        .await
        .unwrap();
        assert_eq!(sub_plan.as_deref(), Some("team"));

        let (blank_plan, _) = fetch_subscription_expiry_at(
            &pool,
            1,
            None,
            "at",
            Some("cid"),
            &server.http_url("/sub-blank-plan"),
            to,
        )
        .await
        .unwrap();
        assert_eq!(blank_plan, None);

        {
            let cap = captured.lock().unwrap();
            for path in ["/usage", "/credits-all-expired", "/consume", "/sub"] {
                let hdrs = cap.get(path).unwrap_or_else(|| panic!("missing capture for {path}"));
                assert_eq!(
                    hdrs.get("version").map(String::as_str),
                    Some(expected[0].1.as_str()),
                    "path={path}"
                );
                assert_eq!(
                    hdrs.get("originator").map(String::as_str),
                    Some(expected[1].1.as_str()),
                    "path={path}"
                );
                assert_eq!(
                    hdrs.get("user-agent").map(String::as_str),
                    Some(expected[2].1.as_str()),
                    "path={path}"
                );
            }
        }

        // 2. All 6 transport error paths return sanitized fixed messages without raw socket/URL details
        let drop_url = server.http_url("/drop");
        let errs = [
            exchange_oauth_code_at(&pool, 2, None, "c", "v", "http://localhost/cb", &drop_url, to)
                .await
                .unwrap_err(),
            refresh_oauth_token_at(&pool, 2, None, "rt", &drop_url, to)
                .await
                .unwrap_err(),
            fetch_wham_usage_at(&pool, 2, None, "at", None, &drop_url, to)
                .await
                .unwrap_err(),
            fetch_wham_reset_credits_at(&pool, 2, None, "at", None, &drop_url, to)
                .await
                .unwrap_err(),
            consume_wham_reset_credit_at(&pool, 2, None, "at", None, None, "r1", &drop_url, to)
                .await
                .unwrap_err(),
            fetch_subscription_expiry_at(&pool, 2, None, "at", None, &drop_url, to)
                .await
                .unwrap_err(),
        ];
        for err in errs {
            match err {
                AppError::Api { message, .. } => {
                    assert!(
                        !message.contains("127.0.0.1") && !message.contains("http://"),
                        "raw transport detail leaked in message: {message}"
                    );
                }
                other => panic!("expected AppError::Api, got {other:?}"),
            }
        }
    }
}

#[cfg(test)]
#[path = "tests/oauth_tests.rs"]
mod exhaustive_tests;
