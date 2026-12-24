use crate::config::CodexClientPolicy;
use crate::domain::AccountSnapshot;
use crate::error::AppError;

/// Classified inbound API client identity for OpenAI gateway access control.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InboundClientKind {
    /// Official Codex client family (CLI, TUI, VSCode/Cursor ext, Desktop, Exec, TS SDK).
    CodexOfficial,
    /// Official OpenAI language SDKs (Python, Node/JS, Go, Java, Rust, .NET, Ruby, PHP).
    OpenAiSdk,
    /// Any other client (Claude Code, browsers, raw scripts, scanners, unknown tools).
    Other,
}

const OFFICIAL_CODEX_ORIGINATORS: &[&str] = &[
    "codex_cli_rs",
    "codex-tui",
    "codex_vscode",
    "codex_vscode_copilot",
    "codex_app",
    "codex_chatgpt_desktop",
    "codex_atlas",
    "codex_exec",
    "codex_sdk_ts",
];

const OFFICIAL_CODEX_UA_PREFIXES: &[&str] = &[
    "codex_cli_rs/",
    "codex-tui/",
    "codex_vscode/",
    "codex_vscode_copilot/",
    "codex_app/",
    "codex_chatgpt_desktop/",
    "codex_atlas/",
    "codex_exec/",
    "codex_sdk_ts/",
    "codex ",
];

const OFFICIAL_OPENAI_SDK_UA_PREFIXES: &[&str] = &[
    "openai/python",
    "openai/js",
    "openai/node",
    "openai/go",
    "openai/java",
    "openai/rust",
    "openai/ruby",
    "openai/csharp",
    "openai/dotnet",
    "openai/php",
    "openai-python/",
    "openai-node/",
    "openai-js/",
    "openai-go/",
    "openai-rust/",
    "openai-java/",
    "openai-dotnet/",
    "openai-ruby/",
    "async-openai/",
    "go-openai/",
];

const BLOCKED_CLIENT_MARKERS: &[&str] = &[
    "claude-code",
    "claude-cli",
    "claude_code",
    "anthropic",
    "mozilla/",
    "chrome/",
    "safari/",
    "firefox/",
    "edg/",
    "postmanruntime/",
    "insomnia/",
    "curl/",
    "wget/",
];

fn normalize_header(raw: Option<&str>) -> String {
    raw.unwrap_or("").trim().to_ascii_lowercase()
}

/// Extract `clientInfo.name` from trailing `(name; version)` group of a codex-rs User-Agent.
/// Preserves real Codex identity even when `CODEX_INTERNAL_ORIGINATOR_OVERRIDE` alters the prefix.
fn extract_codex_ua_trailer_name(ua_lower: &str) -> Option<&str> {
    let open = ua_lower.rfind('(')?;
    let rest = &ua_lower[open + 1..];
    let close = rest.find(')')?;
    let inner = rest[..close].trim();
    let name = inner.split(';').next()?.trim();
    if name.is_empty() { None } else { Some(name) }
}

pub fn is_codex_official_originator(originator: Option<&str>) -> bool {
    let v = normalize_header(originator);
    if v.is_empty() {
        return false;
    }
    OFFICIAL_CODEX_ORIGINATORS.contains(&v.as_str()) || v.starts_with("codex ")
}

/// Strict official Codex client detection (prefix-only + trailing `(name; ver)` recovery + originator).
/// Prevents spoofing via browser User-Agents containing a `codex` substring.
pub fn is_codex_official_client(user_agent: Option<&str>, originator: Option<&str>) -> bool {
    let ua = normalize_header(user_agent);
    if BLOCKED_CLIENT_MARKERS.iter().any(|m| ua.contains(m)) {
        return false;
    }
    if OFFICIAL_CODEX_UA_PREFIXES.iter().any(|p| ua.starts_with(p)) {
        return true;
    }
    if let Some(trailer) = extract_codex_ua_trailer_name(&ua)
        && (OFFICIAL_CODEX_ORIGINATORS.contains(&trailer) || trailer.starts_with("codex "))
    {
        return true;
    }
    is_codex_official_originator(originator)
}

/// Detect official OpenAI SDKs (Python/Node/Go/Java/Rust/.NET/Ruby/PHP).
pub fn is_openai_sdk_client(user_agent: Option<&str>, has_stainless_lang: bool) -> bool {
    let ua = normalize_header(user_agent);
    if ua.is_empty() || BLOCKED_CLIENT_MARKERS.iter().any(|m| ua.contains(m)) {
        return false;
    }
    if OFFICIAL_OPENAI_SDK_UA_PREFIXES
        .iter()
        .any(|p| ua.starts_with(p))
    {
        return true;
    }
    // Stainless-generated official OpenAI SDKs also send `x-stainless-lang` alongside an `openai` UA
    has_stainless_lang && ua.contains("openai")
}

/// Classify inbound gateway request into `CodexOfficial`, `OpenAiSdk`, or `Other`.
pub fn classify_inbound_client(
    user_agent: Option<&str>,
    originator: Option<&str>,
    has_stainless_lang: bool,
) -> InboundClientKind {
    if is_codex_official_client(user_agent, originator) {
        InboundClientKind::CodexOfficial
    } else if is_openai_sdk_client(user_agent, has_stainless_lang) {
        InboundClientKind::OpenAiSdk
    } else {
        InboundClientKind::Other
    }
}

/// Gate 1 (Gateway-level): Enforce that only Codex CLI and OpenAI SDK clients may access the API.
pub fn enforce_gateway_client_allowlist(
    user_agent: Option<&str>,
    originator: Option<&str>,
    has_stainless_lang: bool,
    policy: &CodexClientPolicy,
) -> Result<InboundClientKind, AppError> {
    let kind = classify_inbound_client(user_agent, originator, has_stainless_lang);
    if policy.enforce_allowed_clients && kind == InboundClientKind::Other {
        return Err(AppError::forbidden(
            "CLIENT_NOT_ALLOWED",
            "Only Codex CLI and OpenAI SDK clients are allowed",
        ));
    }
    Ok(kind)
}

/// Gate 2 (Account/Global OAuth-level, matching sub2api `codex_cli_only`):
/// Takes effect ONLY for OpenAI OAuth accounts. When enabled on the account (or globally),
/// strictly restricts access to the Codex official client family; when disabled, bypasses cleanly.
pub fn enforce_account_codex_only(
    kind: InboundClientKind,
    account: &AccountSnapshot,
    policy: &CodexClientPolicy,
) -> Result<(), AppError> {
    if !account.auth_type.is_codex_oauth_like() {
        return Ok(());
    }
    if !policy.enforce_codex_cli_only && !account.codex_cli_only() {
        return Ok(());
    }
    if kind == InboundClientKind::CodexOfficial {
        return Ok(());
    }
    Err(AppError::forbidden(
        "CODEX_CLI_ONLY",
        "This account only allows Codex official clients",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::AccountAuthType;
    use rust_decimal::Decimal;

    fn dummy_account(auth_type: AccountAuthType, codex_cli_only: bool) -> AccountSnapshot {
        AccountSnapshot {
            id: 1,
            name: "acc".into(),
            auth_type,
            status: "active".into(),
            error_message: None,
            credentials: serde_json::json!({}),
            extra: serde_json::json!({ "codex_cli_only": codex_cli_only }),
            proxy_id: None,
            priority: 1,
            concurrency: 5,
            load_factor: Decimal::ONE,
            rate_multiplier: Decimal::ONE,
            schedulable: true,
            expires_at: None,
            auto_pause_on_expired: true,
            rate_limit_reset_at: None,
            overload_until: None,
            temp_unschedulable_until: None,
            temp_unschedulable_reason: None,
            parent_account_id: None,
            quota_dimension: "shared".into(),
            group_ids: vec![1],
        }
    }

    #[test]
    fn test_client_classification_allows_codex_and_openai_sdk_only() {
        assert_eq!(
            classify_inbound_client(
                Some("codex_cli_rs/0.177.3 (macOS; arm64) (codex-tui; 0.177.3)"),
                None,
                false
            ),
            InboundClientKind::CodexOfficial
        );
        // Originator override recovered from trailing `(codex-tui; ver)`
        assert_eq!(
            classify_inbound_client(
                Some("custom_orig/0.177.3 (macOS; arm64) (codex-tui; 0.177.3)"),
                None,
                false
            ),
            InboundClientKind::CodexOfficial
        );
        assert_eq!(
            classify_inbound_client(Some("OpenAI/Python 1.66.0"), None, true),
            InboundClientKind::OpenAiSdk
        );
        assert_eq!(
            classify_inbound_client(Some("OpenAI/JS 4.86.1"), None, true),
            InboundClientKind::OpenAiSdk
        );
        assert_eq!(
            classify_inbound_client(Some("openai-go/0.1.0"), None, false),
            InboundClientKind::OpenAiSdk
        );

        // Rejected clients: Claude Code, browsers, curl, spoofed browser UA containing "codex"
        for ua in [
            "claude-code/1.0.24",
            "Anthropic/JS 0.39.0",
            "Mozilla/5.0 (Macintosh; Intel Mac OS X) codex_cli_rs/0.177.3",
            "curl/8.7.1",
            "PostmanRuntime/7.42.0",
            "",
        ] {
            assert_eq!(
                classify_inbound_client(Some(ua), None, false),
                InboundClientKind::Other,
                "Expected rejection for UA={ua}"
            );
        }
    }

    #[test]
    fn test_codex_cli_only_applies_exclusively_to_oauth_accounts() {
        let mut policy = crate::config::RuntimeSettings::default().codex_client;
        policy.enforce_codex_cli_only = false;

        let oauth_strict = dummy_account(AccountAuthType::Oauth, true);
        let oauth_relaxed = dummy_account(AccountAuthType::Oauth, false);
        let apikey_acc = dummy_account(AccountAuthType::Apikey, true);

        // OAuth + codex_cli_only=true -> blocks OpenAI SDK, allows Codex Official
        assert!(enforce_account_codex_only(InboundClientKind::OpenAiSdk, &oauth_strict, &policy).is_err());
        assert!(enforce_account_codex_only(InboundClientKind::CodexOfficial, &oauth_strict, &policy).is_ok());

        // OAuth + codex_cli_only=false -> bypasses cleanly (allows OpenAI SDK)
        assert!(enforce_account_codex_only(InboundClientKind::OpenAiSdk, &oauth_relaxed, &policy).is_ok());

        // API Key account -> always bypasses OAuth-only restriction
        assert!(enforce_account_codex_only(InboundClientKind::OpenAiSdk, &apikey_acc, &policy).is_ok());
    }
}
