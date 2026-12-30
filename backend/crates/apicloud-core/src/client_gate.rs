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
    "codex-sdk-ts",
    "codex-browser-use",
    "codex_browser_use",
    "codex-computer-use",
    "codex_computer_use",
    "codex_sdk_py",
    "codex-sdk-py",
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
    "codex-sdk-ts/",
    "codex-browser-use/",
    "codex_browser_use/",
    "codex-computer-use/",
    "codex_computer_use/",
    "codex_sdk_py/",
    "codex-sdk-py/",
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
    "codex app server/",
    "codex app server ",
];

const OFFICIAL_CODEX_APP_SERVER_ORIGINATORS: &[&str] = &[
    "codex_app_server",
    "codex-app-server",
    "codex app server",
];

/// Anthropic crawler & hosted browser agent User-Agent tokens (MITNC-1.0 / robots.txt / SAIL).
pub const ANTHROPIC_CRAWLER_AGENT_UA_MARKERS: &[&str] = &[
    "claudebot",
    "claude-user",
    "claude-searchbot",
    "claude-agent",
    "anthropic-ai",
    "claude-web",
];

/// Anthropic / Claude CLI & SDK User-Agent tokens.
pub const ANTHROPIC_CLI_UA_MARKERS: &[&str] = &[
    "claude-code",
    "claude-cli",
    "claude_code",
    "anthropic",
];

/// Strictly blocked generic CLI/HTTP tool markers (Anthropic/Claude tokens are checked via `is_anthropic_claude_ua`).
const HARD_BLOCKED_CLIENT_MARKERS: &[&str] = &[
    "postmanruntime/",
    "insomnia/",
    "curl/",
    "wget/",
];

/// Returns true when the header matches an Anthropic crawler or hosted browser agent token.
pub fn is_anthropic_crawler_or_agent_ua(user_agent: Option<&str>) -> bool {
    let ua = normalize_header(user_agent);
    !ua.is_empty()
        && ANTHROPIC_CRAWLER_AGENT_UA_MARKERS
            .iter()
            .any(|marker| ua.contains(marker))
}

/// Matches `word` inside a lowercase string when neither adjacent byte is ASCII alphanumeric.
/// Ensures `"claude"` blocks `"codex claude"`, `"claude/1.0"`, `"codex_claude"`, and `"claude-desktop"`
/// without false-positiving on unrelated words such as `"claudette"`.
fn contains_ascii_word(haystack_lower: &str, word: &str) -> bool {
    let h = haystack_lower.as_bytes();
    let w = word.as_bytes();
    if w.is_empty() || h.len() < w.len() {
        return false;
    }
    for start in 0..=(h.len() - w.len()) {
        if &h[start..start + w.len()] == w {
            let before_ok = start == 0 || !h[start - 1].is_ascii_alphanumeric();
            let after_ok =
                start + w.len() == h.len() || !h[start + w.len()].is_ascii_alphanumeric();
            if before_ok && after_ok {
                return true;
            }
        }
    }
    false
}

/// Returns true when the header matches any Anthropic / Claude crawler, agent, CLI, or SDK token.
pub fn is_anthropic_claude_ua(user_agent: Option<&str>) -> bool {
    let ua = normalize_header(user_agent);
    !ua.is_empty()
        && (ANTHROPIC_CRAWLER_AGENT_UA_MARKERS
            .iter()
            .any(|marker| ua.contains(marker))
            || ANTHROPIC_CLI_UA_MARKERS
                .iter()
                .any(|marker| ua.contains(marker))
            || contains_ascii_word(&ua, "claude"))
}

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
    if v.is_empty()
        || v.contains("claude")
        || v.contains("anthropic")
        || OFFICIAL_CODEX_APP_SERVER_ORIGINATORS.contains(&v.as_str())
    {
        return false;
    }
    OFFICIAL_CODEX_ORIGINATORS.contains(&v.as_str())
        || matches!(
            v.as_str(),
            "codex cli" | "codex desktop" | "codex app" | "codex tui" | "codex vscode" | "codex exec"
        )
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
    if is_anthropic_claude_ua(user_agent) || is_anthropic_claude_ua(originator) {
        return false;
    }
    let ua = normalize_header(user_agent);
    if ua.is_empty() || HARD_BLOCKED_CLIENT_MARKERS.iter().any(|m| ua.contains(m)) {
        return false;
    }
    let matched_app_server_prefix = OFFICIAL_CODEX_APP_SERVER_PREFIXES
        .iter()
        .copied()
        .find(|p| ua.starts_with(p));
    if matched_app_server_prefix.is_some()
        || OFFICIAL_CODEX_APP_SERVER_ORIGINATORS.contains(&normalize_header(originator).as_str())
    {
        let valid_ua = looks_like_structured_client_ua(&ua)
            || matched_app_server_prefix.is_some_and(|p| {
                ua.get(p.len()..).is_some_and(|rest| {
                    let ver = if p.ends_with(' ') {
                        rest.trim_start()
                    } else {
                        rest
                    };
                    ver.bytes().next().is_some_and(|b| b.is_ascii_digit())
                })
            });
        return allow_app_server_clients && valid_ua;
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
    if is_anthropic_claude_ua(user_agent) {
        return false;
    }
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
    if is_anthropic_claude_ua(user_agent) || is_anthropic_claude_ua(originator) {
        return InboundClientKind::Other;
    }
    if is_codex_official_client_with_policy(user_agent, originator, allow_app_server_clients) {
        InboundClientKind::CodexOfficial
    } else if is_openai_sdk_client(user_agent, has_stainless_lang) {
        InboundClientKind::OpenAiSdk
    } else {
        InboundClientKind::Other
    }
}

/// Gate 1 (Gateway-level): Enforce that only Codex CLI and OpenAI SDK clients may access the API.
/// Anthropic / Claude clients are unconditionally rejected regardless of `enforce_allowed_clients`.
pub fn enforce_gateway_client_allowlist(
    user_agent: Option<&str>,
    originator: Option<&str>,
    has_stainless_lang: bool,
    policy: &CodexClientPolicy,
) -> Result<InboundClientKind, AppError> {
    if is_anthropic_claude_ua(user_agent) || is_anthropic_claude_ua(originator) {
        return Err(AppError::forbidden(
            "CLIENT_NOT_ALLOWED",
            "Anthropic / Claude clients are prohibited under MITNC-1.0",
        ));
    }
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

        // BE-07: Official Codex Desktop codex-browser-use sub-component is allowed,
        // while any Anthropic/Claude token in UA or originator remains hard-blocked.
        assert_eq!(
            classify_inbound_client(
                Some("codex-browser-use/0.180.0-alpha.5.1 (Mac OS 26.5.1; arm64) unknown (codex-browser-use; 0.1.0)"),
                None,
                false
            ),
            InboundClientKind::CodexOfficial
        );
        assert_eq!(
            classify_inbound_client(
                Some("codex_browser_use/0.180.0"),
                Some("codex_browser_use"),
                false
            ),
            InboundClientKind::CodexOfficial
        );
        assert_eq!(
            classify_inbound_client(
                Some("codex-browser-use/0.180.0-alpha.5.1 claude-code/1.0"),
                None,
                false
            ),
            InboundClientKind::Other
        );
        assert_eq!(
            classify_inbound_client(
                Some("codex-browser-use/0.180.0-alpha.5.1"),
                Some("anthropic-ai"),
                false
            ),
            InboundClientKind::Other
        );
        let policy_be07 = crate::config::RuntimeSettings::default().codex_client;
        assert_eq!(
            enforce_gateway_client_allowlist(
                Some("codex-browser-use/0.180.0-alpha.5.1 (Mac OS 26.5.1; arm64) unknown (codex-browser-use; 0.1.0)"),
                None,
                false,
                &policy_be07
            )
            .unwrap(),
            InboundClientKind::CodexOfficial
        );
        assert_eq!(
            enforce_gateway_client_allowlist(
                Some("codex-browser-use/0.180.0-alpha.5.1 (Claude-Agent/1.0)"),
                None,
                false,
                &policy_be07
            )
            .unwrap_err()
            .status_code(),
            403
        );

        // Rejected clients: Claude Code, browsers, curl, spoofed browser UA containing "codex"
        for ua in [
            "claude-code/1.0.24",
            "Anthropic/JS 0.39.0",
            "Mozilla/5.0 (Macintosh; Intel Mac OS X) codex_cli_rs/0.177.3",
            "curl/8.7.1",
            "PostmanRuntime/7.42.0",
            "oar/0.177.3",
            "xiaohu_codex_provider",
            "",
        ] {
            assert_eq!(
                classify_inbound_client(Some(ua), None, false),
                InboundClientKind::Other,
                "Expected rejection for UA={ua}"
            );
        }

        // Official codex-computer-use and codex_sdk_py clients allowed; Anthropic/Claude variants hard-blocked
        assert_eq!(
            classify_inbound_client(
                Some("codex-computer-use/0.180.0-alpha.5.1 (Mac OS 26.5.1; arm64) unknown (codex-computer-use; 26.1222.1002638)"),
                None,
                false
            ),
            InboundClientKind::CodexOfficial
        );
        assert_eq!(
            classify_inbound_client(Some("codex_sdk_py/0.1.0"), None, false),
            InboundClientKind::CodexOfficial
        );
        assert_eq!(
            enforce_gateway_client_allowlist(
                Some("codex-computer-use/0.180.0-alpha.5.1 (Mac OS 26.5.1; arm64) unknown (codex-computer-use; 26.1222.1002638)"),
                Some("codex-computer-use"),
                false,
                &policy_be07
            )
            .unwrap(),
            InboundClientKind::CodexOfficial
        );
        assert_eq!(
            enforce_gateway_client_allowlist(
                Some("codex_sdk_py/0.1.0"),
                Some("codex_sdk_py"),
                false,
                &policy_be07
            )
            .unwrap(),
            InboundClientKind::CodexOfficial
        );
        assert_eq!(
            enforce_gateway_client_allowlist(
                Some("oar/0.177.3"),
                None,
                false,
                &policy_be07
            )
            .unwrap_err()
            .status_code(),
            403
        );
        assert_eq!(
            enforce_gateway_client_allowlist(
                Some("xiaohu_codex_provider"),
                Some("xiaohu_codex_provider"),
                false,
                &policy_be07
            )
            .unwrap_err()
            .status_code(),
            403
        );
        for blocked_variant in [
            ("codex-computer-use/0.180.0-alpha.5.1 claude-code/1.0", None),
            ("codex-computer-use/0.180.0-alpha.5.1", Some("anthropic-ai")),
            ("codex_sdk_py/0.1.0 (Claude-Agent/1.0)", None),
            ("codex_sdk_py/0.1.0", Some("claude_code")),
            ("codex-sdk-ts/0.1.0 claude-code/1.0", None),
        ] {
            assert_eq!(
                enforce_gateway_client_allowlist(
                    Some(blocked_variant.0),
                    blocked_variant.1,
                    false,
                    &policy_be07
                )
                .unwrap_err()
                .status_code(),
                403,
                "Anthropic/Claude variant must remain blocked: {blocked_variant:?}"
            );
        }
        assert_eq!(
            enforce_gateway_client_allowlist(
                Some("codex-sdk-ts/0.1.0"),
                Some("codex-sdk-ts"),
                false,
                &policy_be07
            )
            .unwrap(),
            InboundClientKind::CodexOfficial
        );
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

    #[test]
    fn test_all_official_originators_ua_prefixes_and_stainless_langs() {
        for orig in OFFICIAL_CODEX_ORIGINATORS {
            assert!(is_codex_official_originator(Some(orig)));
            assert!(is_codex_official_originator(Some(&format!("  {}  ", orig.to_ascii_uppercase()))));
        }
        assert!(!is_codex_official_originator(None));
        assert!(!is_codex_official_originator(Some("")));
        assert!(!is_codex_official_originator(Some("   ")));
        assert!(!is_codex_official_originator(Some("unknown_originator")));
        assert!(!is_codex_official_originator(Some("Codex")));
        assert!(!is_codex_official_originator(Some("Codex   ")));
        assert!(is_codex_official_originator(Some("Codex Desktop")));
        assert!(is_codex_official_originator(Some("  codex cli  ")));
        // Anthropic/Claude hard block takes precedence over official Codex UA and originator prefixes
        // (`is_anthropic_claude_ua` matches explicit markers and word-boundary `"claude"` without matching `"claudette"`).
        for blocked in ["Codex Claude", "Codex Claude-Code", "Codex Anthropic"] {
            assert!(!is_codex_official_client(
                Some("codex_custom/1.2.3"),
                Some(blocked)
            ));
            assert_eq!(
                classify_inbound_client(Some("codex_custom/1.2.3"), Some(blocked), false),
                InboundClientKind::Other
            );
        }
        assert!(is_anthropic_claude_ua(Some("codex claude")));
        assert!(is_anthropic_claude_ua(Some("claude/1.0")));
        assert!(is_anthropic_claude_ua(Some("codex_claude")));
        assert!(is_anthropic_claude_ua(Some("claude-desktop")));
        assert!(!is_anthropic_claude_ua(Some("claudette/1.0")));
        assert!(!is_codex_official_client_with_policy(
            Some("codex_cli_rs/0.180.0"),
            Some("codex claude"),
            false
        ));
        assert!(!is_codex_official_client_with_policy(
            Some("codex claude/1.0"),
            None,
            false
        ));
        assert!(!is_codex_official_client_with_policy(
            Some("codex app server/1.0"),
            None,
            false
        ));
        assert!(is_codex_official_client_with_policy(
            Some("codex app server/1.0"),
            None,
            true
        ));
        assert!(!is_codex_official_client_with_policy(
            Some("codex app server/ 1.0"),
            None,
            true
        ));
        assert!(is_codex_official_client(
            Some("codex_custom/1.2.3"),
            Some("Codex Desktop")
        ));

        for pref in OFFICIAL_CODEX_UA_PREFIXES {
            let ua = format!("{pref}1.2.3");
            assert!(is_codex_official_client(Some(&ua), None), "prefix={pref}");
            assert_eq!(
                classify_inbound_client(Some(&ua.to_ascii_uppercase()), None, false),
                InboundClientKind::CodexOfficial
            );
        }

        for pref in OFFICIAL_OPENAI_SDK_UA_PREFIXES {
            let ua = format!("{pref}1.0.0");
            assert!(is_openai_sdk_client(Some(&ua), false), "sdk prefix={pref}");
            assert_eq!(
                classify_inbound_client(Some(&ua), None, false),
                InboundClientKind::OpenAiSdk
            );
        }

        for lang in VALID_STAINLESS_LANGS {
            assert!(is_valid_stainless_lang(Some(lang)));
            assert!(is_valid_stainless_lang(Some(&format!(" {} ", lang.to_ascii_uppercase()))));
        }
        assert!(!is_valid_stainless_lang(None));
        assert!(!is_valid_stainless_lang(Some("")));
        assert!(!is_valid_stainless_lang(Some("cobol")));
    }

    #[test]
    fn test_hard_block_browser_trailer_and_f036_r2_233_regressions() {
        // Hard-blocked markers are rejected even when wrapped with official Codex or OpenAI SDK prefixes
        for marker in HARD_BLOCKED_CLIENT_MARKERS {
            let spoof_codex = format!("codex_cli_rs/1.0 ({marker})");
            let spoof_sdk = format!("openai-python/1.0 ({marker})");
            assert_eq!(
                classify_inbound_client(Some(&spoof_codex), Some("codex_cli_rs"), true),
                InboundClientKind::Other,
                "codex spoof with marker={marker}"
            );
            assert_eq!(
                classify_inbound_client(Some(&spoof_sdk), None, true),
                InboundClientKind::Other,
                "sdk spoof with marker={marker}"
            );
        }

        // All browser markers rejected for non-official Codex / OpenAI SDK UAs
        for bmarker in BROWSER_CLIENT_MARKERS {
            let ua = format!("custom/1.0 ({bmarker}130.0)");
            assert_eq!(
                classify_inbound_client(Some(&ua), Some("codex_cli_rs"), false),
                InboundClientKind::Other
            );
            let sdk_ua = format!("openai-js/4.0 ({bmarker}130.0)");
            assert_eq!(
                classify_inbound_client(Some(&sdk_ua), None, true),
                InboundClientKind::Other
            );
        }

        // F-036: Empty UA + official originator is rejected
        assert!(!is_codex_official_client(None, Some("codex_cli_rs")));
        assert!(!is_codex_official_client(Some("   "), Some("codex_cli_rs")));
        // F-036: Unrelated UA + official originator without trailer is rejected
        assert!(!is_codex_official_client(Some("python/3.12"), Some("codex_cli_rs")));
        // F-036: Structured codex* UA + official originator IS accepted
        assert!(is_codex_official_client(Some("codex_custom/1.2.3"), Some("codex_cli_rs")));
        // Non-structured codex* UA + official originator is rejected
        assert!(!is_codex_official_client(Some("codex_custom"), Some("codex_cli_rs")));
        assert!(!is_codex_official_client(Some("codex_custom/alpha"), Some("codex_cli_rs")));

        // F-036: Trailer without `; <digit-version>` (e.g. `(codex foo)`) is rejected
        assert_eq!(extract_codex_ua_trailer_name("codex-x/1.0 (codex foo)"), None);
        assert_eq!(extract_codex_ua_trailer_name("codex-x/1.0 (codex-tui; )"), None);
        assert_eq!(extract_codex_ua_trailer_name("codex-x/1.0 (; 1.0)"), None);
        assert_eq!(extract_codex_ua_trailer_name("codex-x/1.0 (codex-tui; v1.0)"), None);
        assert_eq!(extract_codex_ua_trailer_name("codex-x/1.0 (unclosed; 1.0"), None);
        assert_eq!(extract_codex_ua_trailer_name("no-parens"), None);
        assert_eq!(
            extract_codex_ua_trailer_name("codex-x/1.0 (os; arm64) (codex-tui; 0.177.3)"),
            Some("codex-tui")
        );
        // Trailer with codex prefix (no originator needed) passes
        assert!(is_codex_official_client(
            Some("codex_custom/1.0 (codex_exec; 2.0)"),
            None
        ));

        // looks_like_structured_client_ua boundaries
        assert!(!looks_like_structured_client_ua(""));
        assert!(!looks_like_structured_client_ua("nover"));
        assert!(!looks_like_structured_client_ua("/1.0"));
        assert!(!looks_like_structured_client_ua("prod/"));
        assert!(!looks_like_structured_client_ua("bad@prod/1.0"));
        assert!(!looks_like_structured_client_ua("prod/v1.0"));
        assert!(looks_like_structured_client_ua("my_prod-1.2/0.1.0 extra"));

        // App-server client policy (prefix & originator variants, structured vs unstructured)
        for ua in ["codex_app_server/2.0", "codex-app-server/2.0"] {
            assert!(!is_codex_official_client_with_policy(Some(ua), None, false));
            assert!(is_codex_official_client_with_policy(Some(ua), None, true));
        }
        assert!(!is_codex_official_client_with_policy(
            Some("codex_app_server/alpha"),
            None,
            true
        ));
        assert!(is_codex_official_client_with_policy(
            Some("helper/1.0"),
            Some("codex-app-server"),
            true
        ));
        assert!(!is_codex_official_client_with_policy(
            Some("helper/1.0"),
            Some("codex_app_server"),
            false
        ));

        // Stainless SDK detection boundaries (F-036: arbitrary *openai* scripts rejected)
        assert!(is_openai_sdk_client(Some("openai/1.2.3"), true));
        assert!(is_openai_sdk_client(Some("openai-custom/2.0"), true));
        assert!(!is_openai_sdk_client(Some("openai-custom/2.0"), false));
        assert!(!is_openai_sdk_client(Some("my-openai-bot/1.0"), true));
        assert!(!is_openai_sdk_client(Some("openai/abc"), true));
        assert!(!is_openai_sdk_client(None, true));
    }

    #[test]
    fn test_enforce_gateway_and_account_codex_only_matrix() {
        let mut policy = crate::config::RuntimeSettings::default().codex_client;
        policy.enforce_allowed_clients = true;
        policy.allow_app_server_clients = false;

        // Gate 1: Allowed vs blocked
        assert_eq!(
            enforce_gateway_client_allowlist(Some("codex_cli_rs/0.1"), None, false, &policy).unwrap(),
            InboundClientKind::CodexOfficial
        );
        assert_eq!(
            enforce_gateway_client_allowlist(Some("openai-python/1.0"), None, true, &policy).unwrap(),
            InboundClientKind::OpenAiSdk
        );
        let err = enforce_gateway_client_allowlist(Some("curl/8.0"), None, false, &policy).unwrap_err();
        assert_eq!(err.status_code(), 403);
        assert!(matches!(err, AppError::Api { ref code, .. } if code == "CLIENT_NOT_ALLOWED"));

        // Gate 1 disabled -> returns Ok(Other) for generic tools, still hard-blocks Claude/Anthropic
        policy.enforce_allowed_clients = false;
        assert_eq!(
            enforce_gateway_client_allowlist(Some("curl/8.0"), None, false, &policy).unwrap(),
            InboundClientKind::Other
        );
        for blocked_ua in [
            "ClaudeBot/1.0",
            "Mozilla/5.0 (compatible; Claude-User/1.0)",
            "Claude-SearchBot/1.0",
            "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko; compatible; Claude-Agent/1.0) Chrome/154.0.0.0 Safari/537.36",
            "anthropic-ai/1.0",
            "claude-web/1.0",
            "claude-code/1.0.24",
            "Anthropic/JS 0.39.0",
        ] {
            assert!(is_anthropic_claude_ua(Some(blocked_ua)));
            let blocked = enforce_gateway_client_allowlist(Some(blocked_ua), None, false, &policy)
                .unwrap_err();
            assert_eq!(blocked.status_code(), 403);
            assert!(matches!(blocked, AppError::Api { ref code, .. } if code == "CLIENT_NOT_ALLOWED"));
        }
        assert!(is_anthropic_crawler_or_agent_ua(Some("ClaudeBot/1.0")));
        assert!(is_anthropic_crawler_or_agent_ua(Some("Claude-Agent/1.0")));
        assert!(!is_anthropic_crawler_or_agent_ua(Some("claude-code/1.0")));
        assert!(!is_anthropic_claude_ua(Some("codex_cli_rs/0.1.0")));
        assert!(!is_anthropic_claude_ua(Some("Mozilla/5.0 Chrome/126.0")));
        // Originator carrying Anthropic/Claude tokens must fail both low-level classifiers and allowlist gate
        assert!(!is_codex_official_client(
            Some("codex_cli_rs/0.177.3"),
            Some("claude-code")
        ));
        assert_eq!(
            classify_inbound_client(Some("codex_cli_rs/0.177.3"), Some("claude-code"), false),
            InboundClientKind::Other
        );
        assert_eq!(
            classify_inbound_client(Some("OpenAI/Python 1.99.0"), Some("anthropic-ai"), true),
            InboundClientKind::Other
        );
        let orig_err = enforce_gateway_client_allowlist(
            Some("codex_cli_rs/0.177.3"),
            Some("claude-code"),
            false,
            &policy,
        )
        .unwrap_err();
        assert_eq!(orig_err.status_code(), 403);

        // Gate 1 app_server switch
        policy.enforce_allowed_clients = true;
        policy.allow_app_server_clients = true;
        assert_eq!(
            enforce_gateway_client_allowlist(Some("codex_app_server/1.0"), None, false, &policy).unwrap(),
            InboundClientKind::CodexOfficial
        );
        // Spaced `codex app server` originator respects allow_app_server_clients
        assert!(is_codex_official_client_with_policy(
            Some("codex_custom/1.0"),
            Some("codex app server"),
            true
        ));
        assert!(!is_codex_official_client_with_policy(
            Some("codex_custom/1.0"),
            Some("codex app server"),
            false
        ));
        policy.allow_app_server_clients = false;
        assert_eq!(
            enforce_gateway_client_allowlist(
                Some("codex_custom/1.0"),
                Some("codex app server"),
                false,
                &policy
            )
            .unwrap_err()
            .status_code(),
            403
        );
        // Arbitrary / Claude-bearing `codex ` originators must be rejected
        assert!(!is_codex_official_originator(Some("Codex Claude")));
        assert!(!is_codex_official_originator(Some("codex anthropic")));
        assert!(!is_codex_official_originator(Some("codex arbitrary-tool")));
        assert!(!is_codex_official_client(
            Some("codex_custom/1.2.3"),
            Some("Codex Claude")
        ));
        assert_eq!(
            enforce_gateway_client_allowlist(
                Some("codex_custom/1.2.3"),
                Some("Codex Claude"),
                false,
                &policy
            )
            .unwrap_err()
            .status_code(),
            403
        );

        // Gate 2: Global enforce_codex_cli_only=true affects all OAuth-like types (Oauth, CodexPat, SetupToken)
        policy.enforce_codex_cli_only = true;
        for auth_type in [AccountAuthType::Oauth, AccountAuthType::CodexPat, AccountAuthType::SetupToken] {
            let acc = dummy_account(auth_type, false);
            assert!(enforce_account_codex_only(InboundClientKind::CodexOfficial, &acc, &policy).is_ok());
            let e1 = enforce_account_codex_only(InboundClientKind::OpenAiSdk, &acc, &policy).unwrap_err();
            assert_eq!(e1.status_code(), 403);
            let e2 = enforce_account_codex_only(InboundClientKind::Other, &acc, &policy).unwrap_err();
            assert_eq!(e2.status_code(), 403);
            assert!(matches!(e2, AppError::Api { ref code, .. } if code == "CODEX_CLI_ONLY"));
        }
        // Apikey still bypasses even when global enforce_codex_cli_only=true
        let apikey = dummy_account(AccountAuthType::Apikey, true);
        assert!(enforce_account_codex_only(InboundClientKind::Other, &apikey, &policy).is_ok());
    }
}
