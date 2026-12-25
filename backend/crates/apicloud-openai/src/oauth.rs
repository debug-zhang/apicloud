use apicloud_core::domain::ProxySnapshot;
use apicloud_core::error::{AppError, AppResult, ErrorPhase};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, Duration, Utc};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::pool::UpstreamClientPool;

pub const OPENAI_OAUTH_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
pub const OPENAI_OAUTH_AUTHORIZE_URL: &str = "https://auth.openai.com/oauth/authorize";
pub const OPENAI_OAUTH_TOKEN_URL: &str = "https://auth.openai.com/oauth/token";
pub const OPENAI_OAUTH_DEFAULT_REDIRECT_URI: &str = "http://localhost:1455/auth/callback";
pub const CHATGPT_WHAM_USAGE_URL: &str = "https://chatgpt.com/backend-api/wham/usage";
pub const CHATGPT_WHAM_RESET_CREDITS_URL: &str =
    "https://chatgpt.com/backend-api/wham/rate-limit-reset-credits";
pub const CHATGPT_SUBSCRIPTIONS_URL: &str = "https://chatgpt.com/backend-api/subscriptions";
pub const CHATGPT_ACCOUNTS_CHECK_URL: &str =
    "https://chatgpt.com/backend-api/accounts/check/v4-2023-04-27";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PkceAuthChallenge {
    pub auth_url: String,
    pub state: String,
    pub code_verifier: String,
    pub redirect_uri: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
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

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct IdTokenClaims {
    pub email: Option<String>,
    pub chatgpt_account_id: Option<String>,
    pub chatgpt_user_id: Option<String>,
    pub plan_type: Option<String>,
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
    pub raw: serde_json::Value,
}

/// Generate PKCE S256 OpenAI OAuth authorization URL.
pub fn generate_pkce_auth_url(redirect_uri: Option<&str>) -> PkceAuthChallenge {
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

    let mut url = url::Url::parse(OPENAI_OAUTH_AUTHORIZE_URL).expect("valid authorize URL");
    url.query_pairs_mut()
        .append_pair("response_type", "code")
        .append_pair("client_id", OPENAI_OAUTH_CLIENT_ID)
        .append_pair("redirect_uri", &redir)
        .append_pair("scope", "openid profile email offline_access")
        .append_pair("code_challenge", &challenge)
        .append_pair("code_challenge_method", "S256")
        .append_pair("state", &state)
        .append_pair("id_token_add_organizations", "true")
        .append_pair("codex_cli_simplified_flow", "true");

    PkceAuthChallenge {
        auth_url: url.to_string(),
        state,
        code_verifier,
        redirect_uri: redir,
    }
}

/// Decode unverified JWT payload claims from OpenAI `id_token`.
pub fn parse_id_token_claims(id_token: &str) -> IdTokenClaims {
    let Some(payload_b64) = id_token.split('.').nth(1) else {
        return IdTokenClaims::default();
    };
    let Ok(bytes) = URL_SAFE_NO_PAD.decode(payload_b64) else {
        return IdTokenClaims::default();
    };
    let Ok(val) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return IdTokenClaims::default();
    };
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
    }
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
    let guard = pool.acquire_oauth_client(account_id, proxy)?;
    let form = [
        ("grant_type", "authorization_code"),
        ("client_id", OPENAI_OAUTH_CLIENT_ID),
        ("code", code),
        ("code_verifier", code_verifier),
        ("redirect_uri", redirect_uri),
    ];
    let resp = guard
        .client()
        .post(OPENAI_OAUTH_TOKEN_URL)
        .form(&form)
        .send()
        .await
        .map_err(|e| {
            AppError::service_unavailable(
                ErrorPhase::Upstream,
                "OAUTH_EXCHANGE_TRANSPORT_ERROR",
                format!("OAuth exchange network error: {e}"),
                Some(10),
            )
        })?;
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(AppError::bad_request(
            "OAUTH_EXCHANGE_FAILED",
            format!("OAuth exchange failed ({status}): {}", sanitize_oauth_error(&text)),
        ));
    }
    serde_json::from_str(&text)
        .map_err(|e| AppError::Internal(anyhow::anyhow!("Invalid OAuth token JSON: {e}")))
}

/// Refresh OpenAI OAuth access token via the SAME unified `(account_id, proxy_id)` `wreq` Firefox client.
pub async fn refresh_oauth_token(
    pool: &UpstreamClientPool,
    account_id: i64,
    proxy: Option<&ProxySnapshot>,
    refresh_token: &str,
) -> AppResult<OAuthTokenResponse> {
    let guard = pool.acquire_oauth_client(account_id, proxy)?;
    let body = serde_json::json!({
        "client_id": OPENAI_OAUTH_CLIENT_ID,
        "grant_type": "refresh_token",
        "refresh_token": refresh_token,
        "scope": "openid profile email"
    });
    let resp = guard
        .client()
        .post(OPENAI_OAUTH_TOKEN_URL)
        .json(&body)
        .send()
        .await
        .map_err(|e| {
            AppError::service_unavailable(
                ErrorPhase::Upstream,
                "OAUTH_REFRESH_TRANSPORT_ERROR",
                format!("OAuth refresh transport error: {e}"),
                Some(30),
            )
        })?;
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(AppError::unauthorized(
            "OAUTH_REFRESH_REJECTED",
            format!("OAuth refresh failed ({status}): {}", sanitize_oauth_error(&text)),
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
    let guard = pool.acquire_oauth_client(account_id, proxy)?;
    let mut req = guard
        .client()
        .get(CHATGPT_WHAM_USAGE_URL)
        .header("Authorization", format!("Bearer {access_token}"))
        .header("Accept", "application/json");
    if let Some(cid) = chatgpt_account_id
        && !cid.is_empty() {
            req = req.header("chatgpt-account-id", cid);
        }
    let resp = req.send().await.map_err(|e| {
        AppError::service_unavailable(
            ErrorPhase::Upstream,
            "WHAM_USAGE_TRANSPORT_ERROR",
            format!("wham/usage transport error: {e}"),
            Some(30),
        )
    })?;
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(AppError::service_unavailable(
            ErrorPhase::Upstream,
            "WHAM_USAGE_HTTP_ERROR",
            format!("wham/usage failed ({status}): {}", sanitize_oauth_error(&text)),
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
            .and_then(|v| v.as_f64().or_else(|| v.as_str()?.parse().ok())),
        raw: raw.clone(),
        ..Default::default()
    };

    // Normalize primary & secondary windows (GW-20: avoid window collision when limit_window_seconds is missing)
    let now = Utc::now();
    for (idx, ptr) in ["/rate_limit/primary_window", "/rate_limit/secondary_window"]
        .iter()
        .enumerate()
    {
        if let Some(win) = raw.pointer(ptr) {
            let used = win.get("used_percent").and_then(|v| v.as_f64());
            let mins = win
                .get("limit_window_seconds")
                .and_then(|v| v.as_i64())
                .map(|s| s / 60);
            let reset_at = win
                .get("reset_at")
                .and_then(|v| v.as_i64())
                .and_then(|ts| DateTime::from_timestamp(ts, 0))
                .or_else(|| {
                    win.get("reset_after_seconds")
                        .and_then(|v| v.as_i64())
                        .map(|s| now + Duration::seconds(s))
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

/// Fetch subscription expiry timestamp from `chatgpt.com/backend-api/subscriptions` (Firefox fingerprint)
/// so `accounts.expires_at` always stays synced without external Python crons.
pub async fn fetch_subscription_expiry(
    pool: &UpstreamClientPool,
    account_id: i64,
    proxy: Option<&ProxySnapshot>,
    access_token: &str,
    chatgpt_account_id: Option<&str>,
) -> AppResult<(Option<String>, Option<DateTime<Utc>>)> {
    let guard = pool.acquire_oauth_client(account_id, proxy)?;
    let mut url = CHATGPT_SUBSCRIPTIONS_URL.to_string();
    if let Some(cid) = chatgpt_account_id
        && !cid.is_empty() {
            url = format!("{CHATGPT_SUBSCRIPTIONS_URL}?account_id={cid}");
        }
    let resp = guard
        .client()
        .get(&url)
        .header("Authorization", format!("Bearer {access_token}"))
        .header("Accept", "application/json")
        .send()
        .await
        .map_err(|e| {
            AppError::service_unavailable(
                ErrorPhase::Upstream,
                "SUBSCRIPTIONS_TRANSPORT_ERROR",
                format!("subscriptions fetch error: {e}"),
                Some(30),
            )
        })?;
    if !resp.status().is_success() {
        return Ok((None, None));
    }
    let val: serde_json::Value = resp.json().await.unwrap_or_default();
    let plan = val
        .get("plan_type")
        .and_then(|v| v.as_str())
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
            .and_then(|e| e.as_str().or_else(|| e.get("code").and_then(|c| c.as_str())))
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

#[allow(dead_code)]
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
    use super::clip;

    #[test]
    fn clip_handles_multibyte_utf8_safely() {
        let zh = "代理返回错误：访问受限，请检查账号状态与网络配置！";
        let out = clip(zh, 6);
        assert_eq!(out, "代理返回错误...");
        assert_eq!(clip("short", 10), "short");
    }
}
