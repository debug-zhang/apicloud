use base64::{
    Engine as _,
    engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD},
};
use chrono::{DateTime, NaiveDateTime, Utc};
use http::{HeaderMap, header};
use serde_json::Value;

const MAX_RETRY_AFTER_SECS: u64 = 86_400; // 24h cap (R2-250)
const MAX_X_ERROR_JSON_HEADER_BYTES: usize = 4096;
const MAX_ERROR_SUBREASON_CHARS: usize = 64;

/// Extract trimmed upstream error subreason from JSON `$.response.error.subreason` or
/// `$.error.subreason`, char-safely truncated to 64 characters.
pub fn extract_upstream_error_subreason(body_text: &str) -> Option<String> {
    let val: Value = serde_json::from_str(body_text).ok()?;
    let raw = val
        .pointer("/response/error/subreason")
        .or_else(|| val.pointer("/error/subreason"))
        .and_then(Value::as_str)?
        .trim();
    if raw.is_empty() {
        return None;
    }
    Some(raw.chars().take(MAX_ERROR_SUBREASON_CHARS).collect())
}

/// Safely decode base64 `x-error-json` response header (<= 4096B) and extract lowercase
/// `$.error.code` or `$.code`. Returns `None` for missing, oversized, or malformed values.
pub fn extract_x_error_json_code(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get("x-error-json")?.to_str().ok()?.trim();
    if raw.is_empty() || raw.len() > MAX_X_ERROR_JSON_HEADER_BYTES {
        return None;
    }
    let decoded = STANDARD
        .decode(raw)
        .or_else(|_| STANDARD_NO_PAD.decode(raw))
        .or_else(|_| URL_SAFE.decode(raw))
        .or_else(|_| URL_SAFE_NO_PAD.decode(raw))
        .ok()?;
    let val: Value = serde_json::from_slice(&decoded).ok()?;
    let code = val
        .pointer("/error/code")
        .or_else(|| val.get("code"))
        .and_then(|v| v.as_str())?
        .trim();
    if code.is_empty() {
        None
    } else {
        Some(code.to_ascii_lowercase())
    }
}

/// Precise classification of non-2xx OpenAI / ChatGPT upstream responses so the gateway
/// applies the exact right account recovery action without false-positive bans.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpstreamErrorAction {
    /// Account permanently deactivated / suspended by OpenAI -> disable account + failover.
    AccountDeactivated { snippet: String },
    /// Exit proxy IP rejected ("Your IP is not authorized" / unsupported country) -> temp cooldown + failover.
    IpNotAuthorized { cooldown_secs: u64, snippet: String },
    /// Cloudflare / HTML 403 challenge (often triggered by edge WAF or auxiliary path) -> brief cooldown, never permanent ban.
    CloudflareHtml403 { cooldown_secs: u64 },
    /// Non-HTML JSON 403 (org/subscription/model permission issue) -> cooldown + failover (R2-250).
    ForbiddenAccount { cooldown_secs: u64, snippet: String },
    /// OAuth bearer token invalid or expired -> attempt distributed-lock refresh once, then retry same account.
    OAuthTokenInvalid { missing_scope: bool, snippet: String },
    /// Rate limit or quota exhausted (429 or `usage_limit_reached`) -> extend cooldown (never shorten) + failover.
    UsageLimitOrQuota { retry_after_secs: Option<u64> },
    /// Request-level capacity shed (`server_is_overloaded`, `model_at_capacity`, `slow_down`, `policy_capacity_unavailable`, `overloaded_error`) -> no account cooldown, no EWMA penalty; rewrite outbound error to `server_error` and strip retry hints.
    CapacityShed { retry_after_secs: Option<u64> },
    /// Transient overload or 5xx (`500/502/503/504/520..=530`, `engine_overloaded_error`, `server_error`) -> exponential overload backoff + Sticky Escape + failover.
    ServerOverloaded { retry_after_secs: Option<u64> },
    /// Cross-account encrypted reasoning payload mismatch -> strip `encrypted_content` and retry once.
    InvalidEncryptedContent,
    /// Client parameter error, model 404, or user prompt policy/safety flag -> ZERO account penalty, return directly.
    ClientOrPolicyError,
}

fn clamp_positive_retry_after(raw: f64) -> Option<u64> {
    if !raw.is_finite() || raw <= 0.0 {
        return None;
    }
    let ceil = raw.ceil();
    if ceil >= MAX_RETRY_AFTER_SECS as f64 {
        Some(MAX_RETRY_AFTER_SECS)
    } else {
        Some((ceil as u64).max(1))
    }
}

fn parse_retry_after_header_value(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(secs) = trimmed.parse::<f64>() {
        return clamp_positive_retry_after(secs);
    }
    // RFC 9110 / RFC 7231 IMF-fixdate (e.g. "Wed, 21 Oct 2015 07:28:00 GMT") (R2-039, R2-250)
    if let Ok(dt) = DateTime::parse_from_rfc2822(trimmed) {
        let delta = dt.with_timezone(&Utc).timestamp() - Utc::now().timestamp();
        return if delta > 0 {
            Some((delta as u64).min(MAX_RETRY_AFTER_SECS))
        } else {
            None
        };
    }
    if let Ok(ndt) = NaiveDateTime::parse_from_str(trimmed, "%a, %d %b %Y %H:%M:%S GMT") {
        let delta = ndt.and_utc().timestamp() - Utc::now().timestamp();
        return if delta > 0 {
            Some((delta as u64).min(MAX_RETRY_AFTER_SECS))
        } else {
            None
        };
    }
    None
}

fn parse_json_seconds_value(v: &Value) -> Option<u64> {
    if let Some(n) = v.as_u64() {
        return if n == 0 {
            None
        } else {
            Some(n.min(MAX_RETRY_AFTER_SECS))
        };
    }
    if let Some(f) = v.as_f64() {
        return clamp_positive_retry_after(f);
    }
    if let Some(s) = v.as_str() {
        return parse_retry_after_header_value(s);
    }
    None
}

fn parse_json_ms_value(v: &Value) -> Option<u64> {
    if let Some(ms) = v.as_u64() {
        return if ms == 0 {
            None
        } else {
            Some(ms.div_ceil(1000).clamp(1, MAX_RETRY_AFTER_SECS))
        };
    }
    if let Some(f) = v.as_f64() {
        return clamp_positive_retry_after(f / 1000.0);
    }
    if let Some(s) = v.as_str()
        && let Ok(f) = s.trim().parse::<f64>()
    {
        return clamp_positive_retry_after(f / 1000.0);
    }
    None
}

/// Extract `Retry-After` / `retry_after` / `error.headers.retry-after` / `resets_at` delta seconds.
/// Never returns `Some(0)` (so callers never overwrite default cooldowns with 0s) and caps at 24h (R2-039, R2-250).
pub fn extract_retry_after_seconds(headers: Option<&HeaderMap>, body_text: &str) -> Option<u64> {
    if let Some(h) = headers {
        if let Some(v) = h.get(header::RETRY_AFTER).and_then(|x| x.to_str().ok())
            && let Some(secs) = parse_retry_after_header_value(v)
        {
            return Some(secs);
        }
        if let Some(v) = h.get("retry-after-ms").and_then(|x| x.to_str().ok())
            && let Ok(ms) = v.trim().parse::<f64>()
            && let Some(secs) = clamp_positive_retry_after(ms / 1000.0)
        {
            return Some(secs);
        }
    }

    let val: Value = serde_json::from_str(body_text).ok()?;
    extract_retry_after_from_json(&val)
}

pub fn extract_retry_after_from_json(val: &Value) -> Option<u64> {
    let err = val
        .pointer("/response/error")
        .or_else(|| val.get("error"))
        .unwrap_or(val);

    // 1. Direct numeric or string `retry_after` or `resets_in_seconds`
    for key in ["retry_after", "resets_in_seconds"] {
        if let Some(v) = err.get(key)
            && let Some(n) = parse_json_seconds_value(v)
        {
            return Some(n);
        }
    }

    // 2. Nested `error.headers.retry-after` / `error.headers.retry-after-ms`
    if let Some(hdrs) = err.get("headers").and_then(|v| v.as_object()) {
        if let Some(ra) = hdrs.get("retry-after").and_then(parse_json_seconds_value) {
            return Some(ra);
        }
        if let Some(ms) = hdrs.get("retry-after-ms").and_then(parse_json_ms_value) {
            return Some(ms);
        }
    }

    // 3. Unix timestamp `resets_at`
    if let Some(ts) = err.get("resets_at").and_then(|v| v.as_i64()) {
        let now = Utc::now().timestamp();
        if ts > now {
            return Some(((ts - now) as u64).min(MAX_RETRY_AFTER_SECS));
        }
    }

    None
}

/// Deterministic content safety / policy error codes that must NOT penalize account health,
/// trigger failover, or count against platform SLA across HTTP 403, SSE, and WS channels.
pub const DETERMINISTIC_CONTENT_POLICY_CODES: &[&str] = &[
    "content_policy_violation",
    "cyber_policy",
    "bio_policy",
    "misalignment_policy_violation",
    "inference_hook_denied",
];

pub fn is_deterministic_content_policy_code(value: &str) -> bool {
    let lower = value.trim().to_ascii_lowercase();
    DETERMINISTIC_CONTENT_POLICY_CODES.contains(&lower.as_str())
}

/// Single source of truth for detecting cross-account encrypted reasoning mismatches and OpenAI's
/// `This request contains account-bound history or file references...` prefix across HTTP 400,
/// SSE `response.failed`/`error`, NonStream-SSE, and WebSocket turns.
pub fn is_invalid_encrypted_or_account_bound_error(
    code: &str,
    err_type: &str,
    msg: &str,
    has_structured_error: bool,
) -> bool {
    let code_l = code.trim().to_ascii_lowercase();
    let type_l = err_type.trim().to_ascii_lowercase();
    let msg_l = msg.trim().to_ascii_lowercase();
    code_l == "invalid_encrypted_content"
        || type_l == "invalid_encrypted_content"
        || (has_structured_error
            && msg_l.contains("encrypted content")
            && msg_l.contains("could not be verified"))
        || msg_l.starts_with("this request contains account-bound history or file references")
}

/// Matches all 24 structured OpenAI account/workspace/organization/org deactivation codes
/// across forward and reverse word orders (`{account,workspace,organization,org} × {deactivated,disabled,suspended}`).
pub fn is_openai_account_deactivated_code(code: &str) -> bool {
    matches!(
        code.trim().to_ascii_lowercase().as_str(),
        "account_deactivated"
            | "deactivated_account"
            | "account_disabled"
            | "disabled_account"
            | "account_suspended"
            | "suspended_account"
            | "workspace_deactivated"
            | "deactivated_workspace"
            | "workspace_disabled"
            | "disabled_workspace"
            | "workspace_suspended"
            | "suspended_workspace"
            | "organization_deactivated"
            | "deactivated_organization"
            | "organization_disabled"
            | "disabled_organization"
            | "organization_suspended"
            | "suspended_organization"
            | "org_deactivated"
            | "deactivated_org"
            | "org_disabled"
            | "disabled_org"
            | "org_suspended"
            | "suspended_org"
    )
}

pub fn classify_upstream_error(
    status: u16,
    headers: &HeaderMap,
    body_text: &str,
) -> UpstreamErrorAction {
    let lower = body_text.to_ascii_lowercase();
    let snippet: String = body_text.chars().take(200).collect();
    let retry_after = extract_retry_after_seconds(Some(headers), body_text);

    // Parse structured JSON `error.code` / `error.type` / `error.message` first so Rule 0 can
    // distinguish structured JSON 403 responses from Cloudflare/WAF HTML challenge pages.
    let content_type_lower = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    let is_html_ct = content_type_lower.contains("text/html");
    let parsed = serde_json::from_str::<Value>(body_text).ok();
    let err_obj = parsed
        .as_ref()
        .and_then(|v| v.pointer("/response/error").or_else(|| v.get("error")));
    let body_err_code = err_obj
        .and_then(|o| o.get("code"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let err_code = if body_err_code.is_empty() {
        extract_x_error_json_code(headers).unwrap_or_default()
    } else {
        body_err_code
    };
    let err_type = err_obj
        .and_then(|o| o.get("type"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let err_msg = err_obj
        .and_then(|o| o.get("message"))
        .and_then(|v| v.as_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_else(|| lower.clone());

    // 0. R2-250: Evaluate Cloudflare / WAF HTML 403 BEFORE text-matching rules 2/3 so HTML pages
    // mentioning account/IP words NEVER trigger false-positive permanent deactivation!
    // Tighten JSON 403 handling so JSON `account_deactivated` messages containing a diagnostic
    // "cf-ray" string never bypass permanent deactivation; JSON 403s only exempt explicit CF 1010
    // or `browser_signature_banned`.
    if status == 403 {
        let is_structured_json =
            !is_html_ct && parsed.as_ref().is_some_and(Value::is_object);
        let explicit_cf_waf = lower.contains("error code: 1010")
            || lower.contains("browser_signature_banned")
            || err_code == "browser_signature_banned";
        let non_json_cf_html = !is_structured_json
            && (is_html_ct
                || lower.contains("<!doctype html")
                || lower.contains("<html")
                || lower.contains("just a moment")
                || lower.contains("cf-ray")
                || (lower.contains("cloudflare") && lower.contains("blocked")));
        if explicit_cf_waf || non_json_cf_html {
            return UpstreamErrorAction::CloudflareHtml403 { cooldown_secs: 60 };
        }
    }

    // 1. Cross-account encrypted reasoning mismatch (R2-039: require structured code on 400)
    //    or exact account-bound history/file-reference prefix (sub2api #9708).
    if status == 400
        && is_invalid_encrypted_or_account_bound_error(
            &err_code,
            &err_type,
            &err_msg,
            err_obj.is_some(),
        )
    {
        return UpstreamErrorAction::InvalidEncryptedContent;
    }

    // 2. Explicit account deactivation / ban (structured `error.code` / `error.type` only;
    // never match free-text `err_msg` so echoed user prompts cannot trigger false permanent bans).
    if matches!(status, 401 | 403)
        && (is_openai_account_deactivated_code(&err_code)
            || is_openai_account_deactivated_code(&err_type))
    {
        return UpstreamErrorAction::AccountDeactivated { snippet };
    }

    // 3. Proxy IP rejection / geo restriction
    if matches!(status, 401 | 403)
        && (err_code == "unsupported_country_region_territory"
            || err_msg.contains("ip is not authorized")
            || err_msg.contains("unsupported_country")
            || err_msg.contains("country, region, or territory not supported")
            || err_msg.contains("access denied from your ip"))
    {
        return UpstreamErrorAction::IpNotAuthorized {
            cooldown_secs: 600,
            snippet,
        };
    }

    // 4. OAuth 401 token / scope errors
    if status == 401 {
        let missing_scope =
            err_msg.contains("missing scope") || err_msg.contains("insufficient permissions");
        return UpstreamErrorAction::OAuthTokenInvalid {
            missing_scope,
            snippet,
        };
    }

    // 5. Request-level capacity shed (evaluated BEFORE HTTP 429 quota rule so `429 + slow_down`
    // or `429 + overloaded_error` does not trigger a 60s account quota cooldown; never match HTTP 400).
    if status != 400
        && (matches!(
            err_code.as_str(),
            "server_is_overloaded"
                | "model_at_capacity"
                | "slow_down"
                | "policy_capacity_unavailable"
                | "flex_unavailable"
        ) || err_type == "overloaded_error")
    {
        return UpstreamErrorAction::CapacityShed {
            retry_after_secs: retry_after,
        };
    }

    // 6. Rate limits & quota exhaustion (R2-250: never let 400 trigger quota cooldown).
    let structured_quota_code = matches!(
        err_code.as_str(),
        "usage_limit_reached"
            | "insufficient_quota"
            | "rate_limit_exceeded"
            | "route_rate_limit_exceeded"
            | "spend_limit_reached"
            | "api_key_spend_limit_exceeded"
            | "project_spend_limit_exceeded"
            | "organization_spend_limit_exceeded"
            | "credit_balance_exhausted"
            | "organization_usage_limit_exceeded"
            | "usage_not_included"
    ) || matches!(
        err_type.as_str(),
        "usage_limit_reached" | "insufficient_quota" | "rate_limit_error"
    );
    if status == 429
        || (matches!(status, 403 | 500..=599) && structured_quota_code)
        || (status >= 500
            && (err_msg.contains("usage_limit_reached")
                || err_msg.contains("insufficient_quota")
                || err_msg.contains("rate_limit_exceeded")))
    {
        return UpstreamErrorAction::UsageLimitOrQuota {
            retry_after_secs: retry_after,
        };
    }

    // 6b. Deterministic content safety / policy / model-not-found rejections on structured JSON 403
    // -> ZERO account cooldown, ZERO EWMA penalty, no failover (sub2api #9755, codex #67964).
    // Account-level gates (e.g. `daybreak_red_strong_session_required`, `access_program_not_enabled`,
    // generic org/plan 403) MUST remain in Rule 7 `ForbiddenAccount`.
    if status == 403
        && !is_html_ct
        && parsed.as_ref().is_some_and(Value::is_object)
        && (is_deterministic_content_policy_code(&err_code)
            || err_code == "model_not_found"
            || is_deterministic_content_policy_code(&err_type)
            || err_type == "model_not_found")
    {
        return UpstreamErrorAction::ClientOrPolicyError;
    }

    // 7. R2-250: Remaining non-HTML JSON 403 (e.g. org/subscription/plan restriction) -> cooldown & failover.
    if status == 403 {
        return UpstreamErrorAction::ForbiddenAccount {
            cooldown_secs: 300,
            snippet,
        };
    }

    // 8. Server overload / transient 5xx (R2-039: include Cloudflare 520..=530; never penalize HTTP 400).
    let structured_overload_code =
        err_code == "engine_overloaded_error" || err_type == "server_error";
    if matches!(status, 500 | 502 | 503 | 504 | 520..=530)
        || (status != 400 && structured_overload_code)
    {
        return UpstreamErrorAction::ServerOverloaded {
            retry_after_secs: retry_after,
        };
    }

    // 8. Client 4xx / prompt safety policy / response protection / 404 -> zero account penalty
    UpstreamErrorAction::ClientOrPolicyError
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_classify_deactivated_vs_ip_vs_html403_vs_policy() {
        let empty = HeaderMap::new();

        let deactivated = classify_upstream_error(
            401,
            &empty,
            r#"{"error":{"code":"account_deactivated","message":"Your account has been deactivated because recent activity violated our Terms"}}"#,
        );
        assert!(matches!(
            deactivated,
            UpstreamErrorAction::AccountDeactivated { .. }
        ));

        let ip_err = classify_upstream_error(
            401,
            &empty,
            r#"{"error":{"message":"Your IP is not authorized to make this request"}}"#,
        );
        assert!(matches!(
            ip_err,
            UpstreamErrorAction::IpNotAuthorized { .. }
        ));

        // R2-250: HTML 403 mentioning account_deactivated must still be classified as CloudflareHtml403!
        let mut html_hdrs = HeaderMap::new();
        html_hdrs.insert(
            header::CONTENT_TYPE,
            "text/html; charset=UTF-8".parse().unwrap(),
        );
        let cf = classify_upstream_error(
            403,
            &html_hdrs,
            "<!DOCTYPE html><html>Just a moment... account_deactivated</html>",
        );
        assert!(matches!(cf, UpstreamErrorAction::CloudflareHtml403 { .. }));

        // R2-039: 400 echoing overload substring in err_msg must NOT penalize healthy accounts
        let echoed_400 = classify_upstream_error(
            400,
            &empty,
            r#"{"error":{"type":"invalid_request_error","message":"Unknown param server_is_overloaded"}}"#,
        );
        assert_eq!(echoed_400, UpstreamErrorAction::ClientOrPolicyError);

        // R2-039: Cloudflare 524 must trigger ServerOverloaded failover
        let cf524 = classify_upstream_error(524, &empty, "A timeout occurred");
        assert!(matches!(cf524, UpstreamErrorAction::ServerOverloaded { .. }));

        // R2-250: Retry-After: 0 must NOT yield Some(0)
        let mut zero_hdrs = HeaderMap::new();
        zero_hdrs.insert(header::RETRY_AFTER, "0".parse().unwrap());
        assert_eq!(extract_retry_after_seconds(Some(&zero_hdrs), ""), None);
    }

    #[test]
    fn test_extract_nested_overload_retry_after() {
        let empty = HeaderMap::new();
        let body = r#"{"type":"error","error":{"code":"server_is_overloaded","headers":{"retry-after":"326","retry-after-ms":"326000"}}}"#;
        let act = classify_upstream_error(503, &empty, body);
        assert_eq!(
            act,
            UpstreamErrorAction::CapacityShed {
                retry_after_secs: Some(326)
            }
        );
    }
}

#[cfg(test)]
#[path = "tests/upstream_error_tests.rs"]
mod exhaustive_tests;
