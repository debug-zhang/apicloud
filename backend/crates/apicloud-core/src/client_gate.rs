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

const OFFICIAL_CODEX_APP_SERVER_PREFIXES: &[&str] = &[
    "codex_app_server/",
    "codex-app-server/",
];

const OFFICIAL_CODEX_APP_SERVER_ORIGINATORS: &[&str] = &[
    "codex_app_server",
    "codex-app-server",
];

/// Strictly blocked non-OpenAI / CLI script markers (never allowed even if wrapped with Codex prefixes).
const HARD_BLOCKED_CLIENT_MARKERS: &[&str] = &[
    "claude-code",
    "claude-cli",
    "claude_code",
    "anthropic",
    "postmanruntime/",
    "insomnia/",
    "curl/",
    "wget/",
];

/// Browser engine markers that block generic browsers, evaluated AFTER official Codex desktop/Electron prefixes (R2-233).
const BROWSER_CLIENT_MARKERS: &[&str] = &[
    "mozilla/",
    "chrome/",
    "safari/",
    "firefox/",
    "edg/",
];

fn normalize_header(raw: Option<&str>) -> String {
    raw.unwrap_or("").trim().to_ascii_lowercase()
}

/// Extract `clientInfo.name` from trailing `(name; version)` group of a codex-rs User-Agent.
/// Requires an explicit `; version` segment so arbitrary `(codex foo)` trailers are rejected.
fn extract_codex_ua_trailer_name(ua_lower: &str) -> Option<&str> {
    let open = ua_lower.rfind('(')?;
    let rest = &ua_lower[open + 1..];
    let close = rest.find(')')?;
    let inner = rest[..close].trim();
    let (name_raw, ver_raw) = inner.split_once(';')?;
    let name = name_raw.trim();
    let ver = ver_raw.trim();
    if name.is_empty()
        || ver.is_empty()
        || !ver.bytes().next().is_some_and(|b| b.is_ascii_digit())
    {
        return None;
    }
    Some(name)
}

pub fn is_codex_official_originator(originator: Option<&str>) -> bool {
    let v = normalize_header(originator);
    if v.is_empty() {
        return false;
    }
    OFFICIAL_CODEX_ORIGINATORS.contains(&v.as_str())
}

fn looks_like_structured_client_ua(ua_lower: &str) -> bool {
    // Must have a non-empty `product/version` token with a version starting with an ASCII digit
    let Some(first_token) = ua_lower.split_whitespace().next() else {
        return false;
    };
    let Some((prod, ver)) = first_token.split_once('/') else {
        return false;
    };
    !prod.is_empty()
        && !ver.is_empty()
        && prod
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        && ver.bytes().next().is_some_and(|b| b.is_ascii_digit())
}

/// Strict official Codex client detection (R2-233):
/// - Hard-blocks Claude/Anthropic/curl/wget/Postman markers unconditionally.
/// - Evaluates official Codex prefixes (including Electron-based `codex_vscode/` & `codex_chatgpt_desktop/`)
///   BEFORE browser engine markers (`chrome/`/`safari/`/`edg/`) to avoid false positives on official extensions.
/// - Requires either a `codex*` prefix OR a valid official `originator` header for trailing `(name; ver)` recovery
///   to prevent arbitrary `mybot/1 (codex-tui; 0)` spoofing.
/// - Honors `allow_app_server_clients` for `codex_app_server` clients.
pub fn is_codex_official_client_with_policy(
    user_agent: Option<&str>,
    originator: Option<&str>,
    allow_app_server_clients: bool,
) -> bool {
    let ua = normalize_header(user_agent);
    if ua.is_empty() || HARD_BLOCKED_CLIENT_MARKERS.iter().any(|m| ua.contains(m)) {
        return false;
    }
    if OFFICIAL_CODEX_APP_SERVER_PREFIXES
        .iter()
        .any(|p| ua.starts_with(p))
        || OFFICIAL_CODEX_APP_SERVER_ORIGINATORS.contains(&normalize_header(originator).as_str())
    {
        return allow_app_server_clients && looks_like_structured_client_ua(&ua);
    }
    if OFFICIAL_CODEX_UA_PREFIXES.iter().any(|p| ua.starts_with(p)) {
        return true;
    }
    if BROWSER_CLIENT_MARKERS.iter().any(|m| ua.contains(m)) {
        return false;
    }
    if let Some(trailer) = extract_codex_ua_trailer_name(&ua)
        && OFFICIAL_CODEX_ORIGINATORS.contains(&trailer)
        && looks_like_structured_client_ua(&ua)
        && (ua.starts_with("codex") || is_codex_official_originator(originator))
    {
        return true;
    }
    // Originator alone with an empty or unrelated UA is never accepted; require structured codex UA
    is_codex_official_originator(originator)
        && looks_like_structured_client_ua(&ua)
        && ua.starts_with("codex")
}

pub fn is_codex_official_client(user_agent: Option<&str>, originator: Option<&str>) -> bool {
    is_codex_official_client_with_policy(user_agent, originator, false)
}

const VALID_STAINLESS_LANGS: &[&str] = &[
    "python",
    "js",
    "javascript",
    "typescript",
    "ts",
    "go",
    "java",
    "rust",
    "ruby",
    "csharp",
    "dotnet",
    "php",
    "kotlin",
];

pub fn is_valid_stainless_lang(val: Option<&str>) -> bool {
    let v = normalize_header(val);
    !v.is_empty() && VALID_STAINLESS_LANGS.contains(&v.as_str())
}

/// Detect official OpenAI SDKs (Python/Node/Go/Java/Rust/.NET/Ruby/PHP).
pub fn is_openai_sdk_client(user_agent: Option<&str>, has_valid_stainless_lang: bool) -> bool {
    let ua = normalize_header(user_agent);
    if ua.is_empty()
        || HARD_BLOCKED_CLIENT_MARKERS.iter().any(|m| ua.contains(m))
        || BROWSER_CLIENT_MARKERS.iter().any(|m| ua.contains(m))
    {
        return false;
    }
    if OFFICIAL_OPENAI_SDK_UA_PREFIXES
        .iter()
        .any(|p| ua.starts_with(p))
    {
        return true;
    }
    // Stainless-generated official OpenAI SDKs send a known `x-stainless-lang` alongside an
    // official `openai/*` or `openai-*` structured User-Agent (not arbitrary `*openai*` scripts).
    has_valid_stainless_lang
        && looks_like_structured_client_ua(&ua)
        && (ua.starts_with("openai/") || ua.starts_with("openai-"))
}

/// Classify inbound gateway request into `CodexOfficial`, `OpenAiSdk`, or `Other`.
pub fn classify_inbound_client(
    user_agent: Option<&str>,
    originator: Option<&str>,
    has_stainless_lang: bool,
) -> InboundClientKind {
    classify_inbound_client_with_policy(user_agent, originator, has_stainless_lang, false)
}

pub fn classify_inbound_client_with_policy(
    user_agent: Option<&str>,
    originator: Option<&str>,
    has_stainless_lang: bool,
    allow_app_server_clients: bool,
) -> InboundClientKind {
    if is_codex_official_client_with_policy(user_agent, originator, allow_app_server_clients) {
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
    let kind = classify_inbound_client_with_policy(
        user_agent,
        originator,
        has_stainless_lang,
        policy.allow_app_server_clients,
    );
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
            credential_error: None,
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
        // R2-233: Official Electron-based codex_vscode extension containing Chrome/Electron tokens is allowed
        assert_eq!(
            classify_inbound_client(
                Some("codex_vscode/0.1.0 (Macintosh; Chrome/130.0 Electron/33.0)"),
                Some("codex_vscode"),
                false
            ),
            InboundClientKind::CodexOfficial
        );
        // Originator override recovered from trailing `(codex-tui; ver)` when paired with official originator
        assert_eq!(
            classify_inbound_client(
                Some("custom_orig/0.177.3 (macOS; arm64) (codex-tui; 0.177.3)"),
                Some("codex-tui"),
                false
            ),
            InboundClientKind::CodexOfficial
        );
        // R2-233: Arbitrary bot spoofing `(codex-tui; 0)` without official originator/prefix is rejected
        assert_eq!(
            classify_inbound_client(Some("mybot/1 (codex-tui; 0)"), None, false),
            InboundClientKind::Other
        );
        // R2-233: allow_app_server_clients switch wired
        assert_eq!(
            classify_inbound_client_with_policy(
                Some("codex_app_server/1.0.0"),
                None,
                false,
                false
            ),
            InboundClientKind::Other
        );
        assert_eq!(
            classify_inbound_client_with_policy(
                Some("codex_app_server/1.0.0"),
                None,
                false,
                true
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
