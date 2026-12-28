use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SystemRole {
    Admin,
    Member,
}

impl SystemRole {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Admin => "admin",
            Self::Member => "member",
        }
    }

    pub fn from_db(s: &str) -> Self {
        match s {
            "admin" => Self::Admin,
            _ => Self::Member,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TeamRole {
    Member,
    Tl,
}

impl TeamRole {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Member => "member",
            Self::Tl => "tl",
        }
    }

    pub fn from_db(s: &str) -> Self {
        match s {
            "tl" => Self::Tl,
            _ => Self::Member,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountAuthType {
    Oauth,
    Apikey,
    CodexPat,
    SetupToken,
}

impl AccountAuthType {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Oauth => "oauth",
            Self::Apikey => "apikey",
            Self::CodexPat => "codex_pat",
            Self::SetupToken => "setup_token",
        }
    }

    pub fn from_db(s: &str) -> Self {
        match s {
            "oauth" => Self::Oauth,
            "codex_pat" => Self::CodexPat,
            "setup_token" => Self::SetupToken,
            _ => Self::Apikey,
        }
    }

    pub fn is_codex_oauth_like(&self) -> bool {
        matches!(self, Self::Oauth | Self::CodexPat | Self::SetupToken)
    }
}

/// First-class 8-tier account runtime status (solves hidden `quota_paused` in sub2api).
/// Strictly ordered by operational priority:
/// 1. QuotaPaused  2. RateLimited  3. Overloaded  4. Error
/// 5. TempUnschedulable  6. InactiveOrExpired  7. Paused  8. Active
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountRuntimeStatus {
    QuotaPaused,
    RateLimited,
    Overloaded,
    Error,
    TempUnschedulable,
    InactiveOrExpired,
    Paused,
    Active,
}

impl AccountRuntimeStatus {
    /// 3-tier display sort group matching UI & ops conventions:
    /// Tier 0: Active / QuotaPaused (healthy accounts)
    /// Tier 1: TempUnschedulable / RateLimited / Overloaded / Error (degraded / cooling)
    /// Tier 2: Manually Paused / InactiveOrExpired (disabled)
    pub fn sort_tier(&self) -> u8 {
        match self {
            Self::Active | Self::QuotaPaused => 0,
            Self::TempUnschedulable | Self::RateLimited | Self::Overloaded | Self::Error => 1,
            Self::Paused | Self::InactiveOrExpired => 2,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountRuntimeEvaluation {
    pub status: AccountRuntimeStatus,
    pub schedulable_now: bool,
    pub reason: Option<String>,
    pub effective_5h_percent: Option<f64>,
    pub effective_7d_percent: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[derive(Default)]
pub struct ModelAllowlist {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub models: Vec<String>,
}


impl ModelAllowlist {
    /// Wildcard `*` supported anywhere in pattern (e.g. `gpt-6*`, `*-sol`, `*`).
    pub fn allows(&self, model: &str) -> bool {
        if !self.enabled {
            return true;
        }
        self.models.iter().any(|pattern| wildcard_match(pattern, model))
    }
}

/// Character-level wildcard match (`*` = any chars, `?` = any single UTF-8 char) (R2-262).
pub fn wildcard_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star_p, mut star_t) = (None, 0usize);

    while ti < t.len() {
        if pi < p.len() && (p[pi] == t[ti] || p[pi] == '?') {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_p = Some(pi);
            star_t = ti;
            pi += 1;
        } else if let Some(sp) = star_p {
            pi = sp + 1;
            star_t += 1;
            ti = star_t;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct CodexModelsManifestConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub account_ids: Vec<i64>,
    #[serde(default = "default_true")]
    pub fallback_to_scheduler: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GroupSnapshot {
    pub id: i64,
    pub name: String,
    pub status: String,
    pub rate_multiplier: Decimal,
    pub peak_rate_enabled: bool,
    pub peak_start: Option<String>,
    pub peak_end: Option<String>,
    pub peak_rate_multiplier: Decimal,
    pub rpm_limit: Option<i32>,
    pub long_context_pricing_enabled: bool,
    pub model_allowlist: ModelAllowlist,
    pub codex_models_manifest_config: CodexModelsManifestConfig,
    pub model_pricing_overrides: serde_json::Value,
    pub allow_image_generation: bool,
    pub image_price_1k: Decimal,
    pub image_price_2k: Decimal,
    pub image_price_4k: Decimal,
    pub allow_alpha_search: bool,
    pub web_search_price_per_call: Decimal,
    /// Legacy DB column retained for schema compatibility only (always false; never exposed in JSON, BE-18).
    #[serde(default, skip_serializing)]
    pub allow_messages_dispatch: bool,
    #[serde(skip_serializing)]
    pub messages_dispatch_model_config: serde_json::Value,
    pub force_openai_fast: bool,
    pub force_openai_ultrafast: bool,
    pub free_openai_fast: bool,
    pub max_reasoning_effort: Option<String>,
    pub max_reasoning_effort_over_limit: String,
    pub reasoning_effort_mappings: serde_json::Value,
    pub require_oauth_only: bool,
    pub policy_rev: i64,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct ProxySnapshot {
    pub id: i64,
    pub name: String,
    pub protocol: String,
    pub host: String,
    pub port: i32,
    pub username: Option<String>,
    pub password_plain: Option<String>,
    pub status: String,
    pub fallback_mode: String,
    pub backup_proxy_id: Option<i64>,
}

/// Redacted Debug implementation to prevent leaking proxy credentials into logs (R2-202).
impl std::fmt::Debug for ProxySnapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProxySnapshot")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("protocol", &self.protocol)
            .field("host", &"[REDACTED]")
            .field("port", &self.port)
            .field("username", &self.username.as_ref().map(|_| "[REDACTED]"))
            .field("password_plain", &self.password_plain.as_ref().map(|_| "[REDACTED]"))
            .field("status", &self.status)
            .field("fallback_mode", &self.fallback_mode)
            .field("backup_proxy_id", &self.backup_proxy_id)
            .finish()
    }
}

fn encode_userinfo(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

impl ProxySnapshot {
    pub fn to_proxy_url(&self) -> String {
        let scheme = match self.protocol.as_str() {
            "https" => "https",
            "socks5" => "socks5",
            "socks5h" => "socks5h",
            _ => "http",
        };
        let host_fmt = if self.host.contains(':') && !self.host.starts_with('[') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        let user = self.username.as_deref().unwrap_or("");
        let pass = self.password_plain.as_deref().unwrap_or("");
        if !user.is_empty() && !pass.is_empty() {
            format!(
                "{scheme}://{}:{}@{host_fmt}:{}",
                encode_userinfo(user),
                encode_userinfo(pass),
                self.port
            )
        } else if !user.is_empty() {
            format!("{scheme}://{}@{host_fmt}:{}", encode_userinfo(user), self.port)
        } else if !pass.is_empty() {
            // R2-187: Support password-only proxy authentication instead of silently dropping password
            format!("{scheme}://:{}@{host_fmt}:{}", encode_userinfo(pass), self.port)
        } else {
            format!("{scheme}://{host_fmt}:{}", self.port)
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct AccountSnapshot {
    pub id: i64,
    pub name: String,
    pub auth_type: AccountAuthType,
    pub status: String,
    pub error_message: Option<String>,
    pub credentials: serde_json::Value,
    pub extra: serde_json::Value,
    pub proxy_id: Option<i64>,
    pub priority: i32,
    pub concurrency: i32,
    pub load_factor: Decimal,
    pub rate_multiplier: Decimal,
    pub schedulable: bool,
    pub expires_at: Option<DateTime<Utc>>,
    pub auto_pause_on_expired: bool,
    pub rate_limit_reset_at: Option<DateTime<Utc>>,
    pub overload_until: Option<DateTime<Utc>>,
    pub temp_unschedulable_until: Option<DateTime<Utc>>,
    pub temp_unschedulable_reason: Option<String>,
    pub parent_account_id: Option<i64>,
    pub quota_dimension: String,
    pub group_ids: Vec<i64>,
    /// Explicit reason when credentials fail decryption/parsing (R2-150).
    #[serde(default)]
    pub credential_error: Option<String>,
}

/// Redacted Debug implementation to prevent leaking OAuth tokens / API keys into logs (R2-202).
impl std::fmt::Debug for AccountSnapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AccountSnapshot")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("auth_type", &self.auth_type)
            .field("status", &self.status)
            .field("proxy_id", &self.proxy_id)
            .field("priority", &self.priority)
            .field("concurrency", &self.concurrency)
            .field("schedulable", &self.schedulable)
            .field("credentials", &"[REDACTED]")
            .field("credential_error", &self.credential_error)
            .finish()
    }
}

impl AccountSnapshot {
    pub fn plan_type(&self) -> Option<&str> {
        self.extra
            .get("plan_type")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                self.credentials
                    .get("plan_type")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
    }

    pub fn is_free_plan(&self) -> bool {
        self.plan_type()
            .map(|p| p.eq_ignore_ascii_case("free"))
            .unwrap_or(false)
    }

    pub fn base_url(&self) -> String {
        self.credentials
            .get("base_url")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("https://api.openai.com")
            .trim_end_matches('/')
            .to_string()
    }

    pub fn ws_mode(&self) -> &str {
        self.extra
            .get("openai_ws_mode")
            .and_then(|v| v.as_str())
            .unwrap_or("ctx_pool")
    }

    pub fn codex_cli_only(&self) -> bool {
        self.extra
            .get("codex_cli_only")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
    }

    pub fn long_context_billing_enabled(&self) -> bool {
        self.extra
            .get("openai_long_context_billing_enabled")
            .and_then(|v| v.as_bool())
            .unwrap_or(true)
    }

    pub fn model_mapping(&self) -> Option<&serde_json::Map<String, serde_json::Value>> {
        self.extra
            .get("model_mapping")
            .and_then(|v| v.as_object())
            .filter(|m| !m.is_empty())
            .or_else(|| {
                self.credentials
                    .get("model_mapping")
                    .and_then(|v| v.as_object())
                    .filter(|m| !m.is_empty())
            })
    }

    pub fn map_model(&self, requested: &str) -> String {
        self.model_mapping()
            .and_then(|m| m.get(requested))
            .and_then(|v| v.as_str())
            .map(ToString::to_string)
            .unwrap_or_else(|| requested.to_string())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiKeyAuthSnapshot {
    pub api_key_id: i64,
    pub key_prefix: String,
    pub key_last4: String,
    pub key_name: String,
    pub key_status: String,
    pub key_expires_at: Option<DateTime<Utc>>,
    pub key_quota_limit: Option<Decimal>,
    pub key_rate_limit_5h: Option<Decimal>,
    pub key_rate_limit_1d: Option<Decimal>,
    pub key_rate_limit_7d: Option<Decimal>,
    pub ip_whitelist: Vec<String>,
    pub ip_blacklist: Vec<String>,
    pub user_id: i64,
    pub user_email: String,
    pub user_role: SystemRole,
    pub user_status: String,
    pub user_concurrency_limit: i32,
    pub user_rpm_limit: Option<i32>,
    pub user_quota_limit_5h: Option<Decimal>,
    pub user_quota_limit_1d: Option<Decimal>,
    pub user_quota_limit_7d: Option<Decimal>,
    pub user_quota_limit_total: Option<Decimal>,
    pub team_id: Option<i64>,
    #[serde(default = "default_true_flag")]
    pub team_active: bool,
    #[serde(default = "default_true_flag")]
    pub group_permitted_for_team: bool,
    pub group: GroupSnapshot,
}

fn default_true_flag() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UsageSettlementEvent {
    pub id: Uuid,
    pub request_id: String,
    pub upstream_request_id: Option<String>,
    pub session_id: Option<String>,
    pub user_id: i64,
    pub team_id: Option<i64>,
    pub api_key_id: i64,
    pub account_id: i64,
    pub group_id: i64,
    pub model: String,
    pub requested_model: String,
    pub upstream_model: String,
    pub inbound_endpoint: String,
    pub upstream_endpoint: String,
    pub stream: bool,
    pub openai_ws_mode: Option<String>,
    pub service_tier: Option<String>,
    pub reasoning_effort: Option<String>,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_creation_tokens: i64,
    pub input_cost: Decimal,
    pub output_cost: Decimal,
    pub cache_read_cost: Decimal,
    pub cache_creation_cost: Decimal,
    pub total_cost: Decimal,
    pub actual_cost: Decimal,
    pub account_cost: Decimal,
    pub rate_multiplier: Decimal,
    pub long_context_applied: bool,
    pub duration_ms: i32,
    pub first_token_ms: Option<i32>,
    pub user_agent: Option<String>,
    pub ip_address: Option<String>,
    /// Admission timestamp for accurate ABA reset fence (R2-017).
    #[serde(default)]
    pub admitted_at: Option<DateTime<Utc>>,
    pub settled_at: DateTime<Utc>,
    pub today_midnight_epoch: i64,
    pub week_monday_midnight_epoch: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpsErrorLogEvent {
    pub id: Uuid,
    pub request_id: String,
    pub user_id: Option<i64>,
    pub team_id: Option<i64>,
    pub api_key_id: Option<i64>,
    pub group_id: Option<i64>,
    pub account_id: Option<i64>,
    pub proxy_id: Option<i64>,
    pub model: Option<String>,
    pub endpoint: String,
    pub status_code: i32,
    pub upstream_status_code: Option<i32>,
    pub error_phase: String,
    pub error_category: String,
    pub user_safe_category: String,
    pub user_safe_message: String,
    pub internal_message: String,
    pub duration_ms: i32,
    pub client_ip: Option<String>,
    pub user_agent: Option<String>,
    pub cf_ray: Option<String>,
    pub created_at: DateTime<Utc>,
    /// Whether this error event should be aggregated into `usage_rollups_hourly` SLA counters
    /// (`true` for terminal request failures; `false` for intermediate retry-hop observations, BE-15).
    #[serde(default = "default_true_flag")]
    pub count_in_sla: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_wildcard_allowlist() {
        let mut al = ModelAllowlist {
            enabled: true,
            models: vec!["gpt-6*".into(), "*-sol".into(), "gpt-?.4".into()],
        };
        assert!(al.allows("gpt-6.3-astra"));
        assert!(al.allows("gpt-5.6-sol"));
        assert!(al.allows("gpt-5.4"));
        assert!(!al.allows("o3"));

        al.enabled = false;
        assert!(al.allows("anything"));
    }

    #[test]
    fn test_enums_db_mapping_sort_tier_and_serde() {
        assert_eq!(SystemRole::Admin.as_str(), "admin");
        assert_eq!(SystemRole::Member.as_str(), "member");
        assert_eq!(SystemRole::from_db("admin"), SystemRole::Admin);
        assert_eq!(SystemRole::from_db("member"), SystemRole::Member);
        assert_eq!(SystemRole::from_db("unknown"), SystemRole::Member);
        assert_eq!(serde_json::to_string(&SystemRole::Admin).unwrap(), "\"admin\"");
        assert_eq!(serde_json::from_str::<SystemRole>("\"member\"").unwrap(), SystemRole::Member);

        assert_eq!(TeamRole::Tl.as_str(), "tl");
        assert_eq!(TeamRole::Member.as_str(), "member");
        assert_eq!(TeamRole::from_db("tl"), TeamRole::Tl);
        assert_eq!(TeamRole::from_db("member"), TeamRole::Member);
        assert_eq!(TeamRole::from_db("owner"), TeamRole::Member);
        assert_eq!(serde_json::to_string(&TeamRole::Tl).unwrap(), "\"tl\"");

        let auth_cases = [
            (AccountAuthType::Oauth, "oauth", true),
            (AccountAuthType::Apikey, "apikey", false),
            (AccountAuthType::CodexPat, "codex_pat", true),
            (AccountAuthType::SetupToken, "setup_token", true),
        ];
        for (variant, s, oauth_like) in auth_cases {
            assert_eq!(variant.as_str(), s);
            assert_eq!(AccountAuthType::from_db(s), variant);
            assert_eq!(variant.is_codex_oauth_like(), oauth_like);
            let j = serde_json::to_string(&variant).unwrap();
            assert_eq!(j, format!("\"{s}\""));
            assert_eq!(serde_json::from_str::<AccountAuthType>(&j).unwrap(), variant);
        }
        assert_eq!(AccountAuthType::from_db("legacy"), AccountAuthType::Apikey);

        let status_tiers = [
            (AccountRuntimeStatus::Active, 0, "\"active\""),
            (AccountRuntimeStatus::QuotaPaused, 0, "\"quota_paused\""),
            (AccountRuntimeStatus::TempUnschedulable, 1, "\"temp_unschedulable\""),
            (AccountRuntimeStatus::RateLimited, 1, "\"rate_limited\""),
            (AccountRuntimeStatus::Overloaded, 1, "\"overloaded\""),
            (AccountRuntimeStatus::Error, 1, "\"error\""),
            (AccountRuntimeStatus::Paused, 2, "\"paused\""),
            (AccountRuntimeStatus::InactiveOrExpired, 2, "\"inactive_or_expired\""),
        ];
        for (st, tier, json_str) in status_tiers {
            assert_eq!(st.sort_tier(), tier);
            assert_eq!(serde_json::to_string(&st).unwrap(), json_str);
            assert_eq!(serde_json::from_str::<AccountRuntimeStatus>(json_str).unwrap(), st);
        }
    }

    #[test]
    fn test_wildcard_match_unicode_backtracking_and_manifest_defaults() {
        // R2-262: `?` matches single multi-byte UTF-8 char, not single byte
        assert!(wildcard_match("模型-?", "模型-中"));
        assert!(wildcard_match("模型-?", "模型-🚀"));
        assert!(!wildcard_match("模型-?", "模型-中文"));
        assert!(wildcard_match("模型-*", "模型-中文🚀"));
        assert!(wildcard_match("", ""));
        assert!(!wildcard_match("", "a"));
        assert!(wildcard_match("***", ""));
        assert!(wildcard_match("***", "anything"));
        assert!(wildcard_match("*a*b*c", "xxaxxbxxc"));
        assert!(wildcard_match("*a*b*c", "aaabbbccc"));
        assert!(!wildcard_match("*a*b*c", "xxaxxbxxd"));
        assert!(wildcard_match("gpt-*", "gpt-"));
        assert!(!wildcard_match("gpt-?", "gpt-"));

        // Enabled empty allowlist denies all
        let empty_enabled = ModelAllowlist {
            enabled: true,
            models: vec![],
        };
        assert!(!empty_enabled.allows("gpt-5.4"));

        // CodexModelsManifestConfig serde default sets fallback_to_scheduler=true
        let cfg: CodexModelsManifestConfig = serde_json::from_str("{}").unwrap();
        assert!(!cfg.enabled);
        assert!(cfg.account_ids.is_empty());
        assert!(cfg.fallback_to_scheduler);
    }

    #[test]
    fn test_proxy_snapshot_url_encoding_ipv6_password_only_and_redacted_debug() {
        let mk_proxy = |protocol: &str, host: &str, user: Option<&str>, pass: Option<&str>| {
            ProxySnapshot {
                id: 7,
                name: "edge-proxy".into(),
                protocol: protocol.into(),
                host: host.into(),
                port: 1080,
                username: user.map(ToString::to_string),
                password_plain: pass.map(ToString::to_string),
                status: "active".into(),
                fallback_mode: "direct".into(),
                backup_proxy_id: Some(8),
            }
        };

        // Schemes + unknown scheme falls back to http
        assert_eq!(mk_proxy("http", "1.2.3.4", None, None).to_proxy_url(), "http://1.2.3.4:1080");
        assert_eq!(mk_proxy("https", "p.example.com", None, None).to_proxy_url(), "https://p.example.com:1080");
        assert_eq!(mk_proxy("socks5", "1.2.3.4", None, None).to_proxy_url(), "socks5://1.2.3.4:1080");
        assert_eq!(mk_proxy("socks5h", "1.2.3.4", None, None).to_proxy_url(), "socks5h://1.2.3.4:1080");
        assert_eq!(mk_proxy("ftp", "1.2.3.4", None, None).to_proxy_url(), "http://1.2.3.4:1080");

        // R2-024: Bare IPv6 wrapped in brackets; already-bracketed IPv6 not double-wrapped
        assert_eq!(
            mk_proxy("socks5", "2001:db8::1", None, None).to_proxy_url(),
            "socks5://[2001:db8::1]:1080"
        );
        assert_eq!(
            mk_proxy("http", "[2001:db8::1]", None, None).to_proxy_url(),
            "http://[2001:db8::1]:1080"
        );

        // User + password with reserved URL chars (# / @ : ? % space) + unreserved (-._~)
        let special = mk_proxy(
            "http",
            "proxy.example.com",
            Some("u-1.2_3~@x"),
            Some("p#a/b:c?d%e f"),
        );
        assert_eq!(
            special.to_proxy_url(),
            "http://u-1.2_3~%40x:p%23a%2Fb%3Ac%3Fd%25e%20f@proxy.example.com:1080"
        );

        // User only (empty/None password)
        assert_eq!(
            mk_proxy("http", "1.2.3.4", Some("alice"), None).to_proxy_url(),
            "http://alice@1.2.3.4:1080"
        );
        assert_eq!(
            mk_proxy("http", "1.2.3.4", Some("alice"), Some("")).to_proxy_url(),
            "http://alice@1.2.3.4:1080"
        );

        // R2-187: Password-only proxy authentication preserved (`scheme://:pass@host:port`)
        assert_eq!(
            mk_proxy("socks5", "1.2.3.4", None, Some("s#ecret/1")).to_proxy_url(),
            "socks5://:s%23ecret%2F1@1.2.3.4:1080"
        );
        assert_eq!(
            mk_proxy("socks5", "1.2.3.4", Some(""), Some("pw")).to_proxy_url(),
            "socks5://:pw@1.2.3.4:1080"
        );

        // R2-202: Redacted Debug must never leak host, username, or password
        let dbg = format!("{special:?}");
        assert!(!dbg.contains("proxy.example.com"));
        assert!(!dbg.contains("u-1.2_3~@x"));
        assert!(!dbg.contains("p#a/b:c?d%e f"));
        assert!(dbg.contains("[REDACTED]"));
    }

    #[test]
    fn test_account_snapshot_helpers_and_redacted_debug() {
        let mut acc = AccountSnapshot {
            id: 42,
            name: "oauth-acc".into(),
            auth_type: AccountAuthType::Oauth,
            status: "active".into(),
            error_message: None,
            credentials: serde_json::json!({
                "access_token": "SECRET_OAUTH_TOKEN_XYZ",
                "base_url": "https://custom.openai.example/v1///",
                "plan_type": "FREE",
                "model_mapping": {
                    "gpt-5.4": "gpt-5.4-2026-01-01",
                    "bad-val": 123
                }
            }),
            extra: serde_json::json!({
                "plan_type": "pro",
                "openai_ws_mode": "passthrough",
                "codex_cli_only": true,
                "openai_long_context_billing_enabled": false
            }),
            proxy_id: Some(3),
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
            quota_dimension: "global".into(),
            group_ids: vec![1, 2],
            credential_error: None,
        };

        // R2-202: Debug redacts credentials
        let dbg = format!("{acc:?}");
        assert!(!dbg.contains("SECRET_OAUTH_TOKEN_XYZ"));
        assert!(dbg.contains("[REDACTED]"));

        // Non-empty extra.plan_type takes precedence over credentials.plan_type so quota/subscription
        // probes can persist plan updates to `accounts.extra` without touching encrypted credentials.
        assert_eq!(acc.plan_type(), Some("pro"));
        assert!(!acc.is_free_plan());
        assert_eq!(acc.base_url(), "https://custom.openai.example/v1");
        assert_eq!(acc.ws_mode(), "passthrough");
        assert!(acc.codex_cli_only());
        assert!(!acc.long_context_billing_enabled());
        assert!(acc.model_mapping().is_some());
        assert_eq!(acc.map_model("gpt-5.4"), "gpt-5.4-2026-01-01");
        assert_eq!(acc.map_model("bad-val"), "bad-val");
        assert_eq!(acc.map_model("unmapped"), "unmapped");

        // Blank/empty extra.plan_type falls back to credentials.plan_type, trimming whitespace
        acc.credentials = serde_json::json!({
            "plan_type": "  FREE  "
        });
        acc.extra = serde_json::json!({
            "plan_type": "   ",
            "openai_ws_mode": "passthrough",
            "codex_cli_only": true,
            "openai_long_context_billing_enabled": false
        });
        assert_eq!(acc.plan_type(), Some("FREE"));
        assert!(acc.is_free_plan());

        // Surrounding whitespace on extra.plan_type is also trimmed
        acc.extra = serde_json::json!({
            "plan_type": "  pro \t",
            "openai_ws_mode": "passthrough",
            "codex_cli_only": true,
            "openai_long_context_billing_enabled": false
        });
        assert_eq!(acc.plan_type(), Some("pro"));
        assert!(!acc.is_free_plan());

        // Fallback to extra.plan_type and defaults when credentials fields omitted / empty
        acc.extra = serde_json::json!({
            "plan_type": "pro",
            "openai_ws_mode": "passthrough",
            "codex_cli_only": true,
            "openai_long_context_billing_enabled": false
        });
        acc.credentials = serde_json::json!({
            "base_url": "   ",
            "model_mapping": {}
        });
        assert_eq!(acc.plan_type(), Some("pro"));
        assert!(!acc.is_free_plan());
        assert_eq!(acc.base_url(), "https://api.openai.com");
        assert!(acc.model_mapping().is_none());
        assert_eq!(acc.map_model("gpt-5.4"), "gpt-5.4");

        // BE-13: extra.model_mapping takes precedence over credentials.model_mapping,
        // while empty/missing extra.model_mapping falls back to credentials.model_mapping.
        acc.credentials = serde_json::json!({
            "model_mapping": { "gpt-5.4": "from-creds", "gpt-5.2": "creds-only" }
        });
        acc.extra = serde_json::json!({
            "model_mapping": { "gpt-5.4": "from-extra" }
        });
        assert_eq!(acc.map_model("gpt-5.4"), "from-extra");
        assert_eq!(acc.map_model("gpt-5.2"), "gpt-5.2");

        // Empty extra.model_mapping falls back to legacy credentials.model_mapping
        acc.extra = serde_json::json!({ "model_mapping": {} });
        assert_eq!(acc.map_model("gpt-5.4"), "from-creds");
        assert_eq!(acc.map_model("gpt-5.2"), "creds-only");

        // Only extra.model_mapping present works without credentials.model_mapping
        acc.credentials = serde_json::json!({});
        acc.extra = serde_json::json!({
            "model_mapping": { "gpt-6.3-astra": "gpt-6.3-astra-mapped" }
        });
        assert_eq!(acc.map_model("gpt-6.3-astra"), "gpt-6.3-astra-mapped");

        acc.extra = serde_json::json!({});
        assert_eq!(acc.plan_type(), None);
        assert!(!acc.is_free_plan());
        assert_eq!(acc.ws_mode(), "ctx_pool");
        assert!(!acc.codex_cli_only());
        assert!(acc.long_context_billing_enabled());
        assert!(acc.model_mapping().is_none());
    }

    #[test]
    fn test_api_key_auth_snapshot_default_flags() {
        let raw = r#"{
            "api_key_id": 1,
            "key_prefix": "sk-abc",
            "key_last4": "1234",
            "key_name": "k",
            "key_status": "active",
            "key_expires_at": null,
            "key_quota_limit": null,
            "key_rate_limit_5h": null,
            "key_rate_limit_1d": null,
            "key_rate_limit_7d": null,
            "ip_whitelist": [],
            "ip_blacklist": [],
            "user_id": 2,
            "user_email": "a@b.co",
            "user_role": "member",
            "user_status": "active",
            "user_concurrency_limit": 5,
            "user_rpm_limit": null,
            "user_quota_limit_5h": null,
            "user_quota_limit_1d": null,
            "user_quota_limit_7d": null,
            "user_quota_limit_total": null,
            "team_id": 10,
            "group": {
                "id": 1,
                "name": "g",
                "status": "active",
                "rate_multiplier": "1",
                "peak_rate_enabled": false,
                "peak_start": null,
                "peak_end": null,
                "peak_rate_multiplier": "1",
                "rpm_limit": null,
                "long_context_pricing_enabled": false,
                "model_allowlist": {"enabled": false, "models": []},
                "codex_models_manifest_config": {},
                "model_pricing_overrides": {},
                "allow_image_generation": false,
                "image_price_1k": "0.04",
                "image_price_2k": "0.08",
                "image_price_4k": "0.16",
                "allow_alpha_search": false,
                "web_search_price_per_call": "0.01",
                "messages_dispatch_model_config": {},
                "force_openai_fast": false,
                "force_openai_ultrafast": false,
                "free_openai_fast": false,
                "max_reasoning_effort": null,
                "max_reasoning_effort_over_limit": "downgrade",
                "reasoning_effort_mappings": {},
                "require_oauth_only": false,
                "policy_rev": 1
            }
        }"#;
        let snap: ApiKeyAuthSnapshot = serde_json::from_str(raw).unwrap();
        assert!(snap.team_active);
        assert!(snap.group_permitted_for_team);
        assert!(!snap.group.allow_messages_dispatch);
        let serialized_group = serde_json::to_value(&snap.group).unwrap();
        assert!(
            serialized_group.get("allow_messages_dispatch").is_none(),
            "BE-18: legacy allow_messages_dispatch must not be serialized"
        );
    }
}
