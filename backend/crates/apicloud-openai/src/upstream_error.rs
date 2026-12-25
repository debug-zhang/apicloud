use http::{HeaderMap, header};
use serde_json::Value;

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
    /// OAuth bearer token invalid or expired -> attempt distributed-lock refresh once, then retry same account.
    OAuthTokenInvalid { missing_scope: bool, snippet: String },
    /// Rate limit or quota exhausted (429 or `usage_limit_reached`) -> extend cooldown (never shorten) + failover.
    UsageLimitOrQuota { retry_after_secs: Option<u64> },
    /// Transient overload or 5xx (`500/502/503/529`, `server_is_overloaded`, `at capacity`) -> exponential overload backoff + Sticky Escape + failover.
    ServerOverloaded { retry_after_secs: Option<u64> },
    /// Cross-account encrypted reasoning payload mismatch -> strip `encrypted_content` and retry once.
    InvalidEncryptedContent,
    /// Client parameter error, model 404, or user prompt policy/safety flag -> ZERO account penalty, return directly.
    ClientOrPolicyError,
}

/// Extract `Retry-After` / `retry_after` / `error.headers.retry-after` / `resets_at` delta seconds.
pub fn extract_retry_after_seconds(headers: Option<&HeaderMap>, body_text: &str) -> Option<u64> {
    if let Some(h) = headers {
        if let Some(v) = h.get(header::RETRY_AFTER).and_then(|x| x.to_str().ok())
            && let Ok(secs) = v.trim().parse::<u64>()
        {
            return Some(secs);
        }
        if let Some(v) = h.get("retry-after-ms").and_then(|x| x.to_str().ok())
            && let Ok(ms) = v.trim().parse::<u64>()
        {
            return Some(ms.div_ceil(1000).max(1));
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

    // 1. Direct numeric `retry_after` or `resets_in_seconds`
    for key in ["retry_after", "resets_in_seconds"] {
        if let Some(n) = err
            .get(key)
            .and_then(|v| v.as_u64().or_else(|| v.as_f64().map(|f| f.ceil().max(0.0) as u64)))
        {
            return Some(n);
        }
    }

    // 2. Nested `error.headers.retry-after` / `error.headers.retry-after-ms`
    if let Some(hdrs) = err.get("headers").and_then(|v| v.as_object()) {
        if let Some(ra) = hdrs
            .get("retry-after")
            .and_then(|v| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()).or_else(|| v.as_u64()))
        {
            return Some(ra);
        }
        if let Some(ms) = hdrs
            .get("retry-after-ms")
            .and_then(|v| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()).or_else(|| v.as_u64()))
        {
            return Some(ms.div_ceil(1000).max(1));
        }
    }

    // 3. Unix timestamp `resets_at`
    if let Some(ts) = err.get("resets_at").and_then(|v| v.as_i64()) {
        let now = chrono::Utc::now().timestamp();
        if ts > now {
            return Some((ts - now) as u64);
        }
    }

    None
}

pub fn classify_upstream_error(
    status: u16,
    headers: &HeaderMap,
    body_text: &str,
) -> UpstreamErrorAction {
    let lower = body_text.to_ascii_lowercase();
    let snippet: String = body_text.chars().take(200).collect();
    let retry_after = extract_retry_after_seconds(Some(headers), body_text);

    // F-048: parse structured JSON `error.code` / `error.type` / `error.message` first
    // so arbitrary substrings echoed in client 400 validation errors never misclassify healthy accounts.
    let parsed = serde_json::from_str::<Value>(body_text).ok();
    let err_obj = parsed
        .as_ref()
        .and_then(|v| v.pointer("/response/error").or_else(|| v.get("error")));
    let err_code = err_obj
        .and_then(|o| o.get("code"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_ascii_lowercase();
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

    // 1. Cross-account encrypted reasoning mismatch
    if status == 400
        && (err_code == "invalid_encrypted_content"
            || err_msg.contains("invalid_encrypted_content"))
    {
        return UpstreamErrorAction::InvalidEncryptedContent;
    }

    // 2. Explicit account deactivation / ban
    if matches!(status, 401 | 403)
        && (err_code == "account_deactivated"
            || err_msg.contains("account_deactivated")
            || err_msg.contains("account has been deactivated")
            || err_msg.contains("account is deactivated")
            || err_msg.contains("account has been suspended")
            || err_msg.contains("organization has been deactivated"))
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

    // 4. Cloudflare / WAF HTML 403 -> brief cooldown only, NEVER permanent ban
    if status == 403 {
        let is_html = headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|ct| ct.to_ascii_lowercase().contains("text/html"))
            || lower.contains("<!doctype html")
            || lower.contains("<html")
            || lower.contains("just a moment")
            || lower.contains("cloudflare");
        if is_html {
            return UpstreamErrorAction::CloudflareHtml403 { cooldown_secs: 60 };
        }
    }

    // 5. OAuth 401 token / scope errors
    if status == 401 {
        let missing_scope =
            err_msg.contains("missing scope") || err_msg.contains("insufficient permissions");
        return UpstreamErrorAction::OAuthTokenInvalid {
            missing_scope,
            snippet,
        };
    }

    // 6. Rate limits & quota exhaustion (429 or explicit structured quota/rate-limit error code)
    let structured_quota_code = matches!(
        err_code.as_str(),
        "usage_limit_reached" | "insufficient_quota" | "rate_limit_exceeded"
    ) || matches!(
        err_type.as_str(),
        "usage_limit_reached" | "insufficient_quota" | "rate_limit_error"
    );
    if status == 429
        || structured_quota_code
        || (status >= 500
            && (err_msg.contains("usage_limit_reached")
                || err_msg.contains("insufficient_quota")
                || err_msg.contains("rate_limit_exceeded")))
    {
        return UpstreamErrorAction::UsageLimitOrQuota {
            retry_after_secs: retry_after,
        };
    }

    // 7. Server overload / transient 5xx (or explicit structured overload error code)
    let structured_overload_code = matches!(
        err_code.as_str(),
        "server_is_overloaded" | "model_at_capacity" | "slow_down" | "engine_overloaded_error"
    ) || matches!(
        err_type.as_str(),
        "server_error" | "overloaded_error"
    );
    if matches!(status, 500 | 502 | 503 | 504 | 529)
        || structured_overload_code
        || (status == 400
            && (err_msg.contains("server_is_overloaded")
                || err_msg.contains("model_at_capacity")
                || err_msg.contains("model is currently at capacity")))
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
        assert!(matches!(deactivated, UpstreamErrorAction::AccountDeactivated { .. }));

        let ip_err = classify_upstream_error(
            401,
            &empty,
            r#"{"error":{"message":"Your IP is not authorized to make this request"}}"#,
        );
        assert!(matches!(ip_err, UpstreamErrorAction::IpNotAuthorized { .. }));

        let mut html_hdrs = HeaderMap::new();
        html_hdrs.insert(header::CONTENT_TYPE, "text/html; charset=UTF-8".parse().unwrap());
        let cf = classify_upstream_error(403, &html_hdrs, "<!DOCTYPE html><html>Just a moment...</html>");
        assert!(matches!(cf, UpstreamErrorAction::CloudflareHtml403 { .. }));

        let policy = classify_upstream_error(
            400,
            &empty,
            r#"{"error":{"message":"Invalid prompt: your prompt was flagged as potentially violating our usage policy."}}"#,
        );
        assert_eq!(policy, UpstreamErrorAction::ClientOrPolicyError);
    }

    #[test]
    fn test_extract_nested_overload_retry_after() {
        let empty = HeaderMap::new();
        let body = r#"{"type":"error","error":{"code":"server_is_overloaded","headers":{"retry-after":"326","retry-after-ms":"326000"}}}"#;
        let act = classify_upstream_error(503, &empty, body);
        assert_eq!(
            act,
            UpstreamErrorAction::ServerOverloaded {
                retry_after_secs: Some(326)
            }
        );
    }
}
