use chrono_tz::Tz;
use serde::{Deserialize, Serialize};
use std::env;

/// Infrastructure-only bootstrap configuration read strictly from ENV.
/// Operational settings (registration email domains, scheduler weights, cooldowns,
/// curated monitor models, log level) live EXCLUSIVELY in PostgreSQL `settings` table.
#[derive(Debug, Clone)]
pub struct BootstrapConfig {
    pub server_host: String,
    pub server_port: u16,
    pub static_dir: String,
    pub database_url: String,
    pub database_max_connections: u32,
    pub redis_url: String,
    pub jwt_secret: String,
    pub jwt_expire_hours: i64,
    pub encryption_key: String,
    pub admin_email: String,
    pub admin_password: String,
    pub timezone: Tz,
    pub body_memory_budget_mb: usize,
    pub max_body_size_bytes: usize,
    pub email_verification_mode: EmailVerificationMode,
    pub smtp: SmtpConfig,
    pub api_key_prefix: String,
    pub trust_proxy_headers: bool,
    pub cors_allowed_origins: Vec<String>,
    pub public_base_url: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmailVerificationMode {
    Smtp,
    DevLog,
}

#[derive(Debug, Clone, Default)]
pub struct SmtpConfig {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub password: String,
    pub from: String,
}

impl BootstrapConfig {
    pub fn from_env() -> anyhow::Result<Self> {
        let tz_str = env::var("TZ").unwrap_or_else(|_| "Asia/Shanghai".to_string());
        let timezone: Tz = tz_str
            .parse()
            .map_err(|_| anyhow::anyhow!("Invalid TZ value: {tz_str}"))?;

        let verification_mode = match env::var("AUTH_EMAIL_VERIFICATION_MODE")
            .unwrap_or_else(|_| "smtp".to_string())
            .to_ascii_lowercase()
            .as_str()
        {
            "dev_log" => EmailVerificationMode::DevLog,
            _ => EmailVerificationMode::Smtp,
        };

        Ok(Self {
            server_host: env::var("SERVER_HOST").unwrap_or_else(|_| "127.0.0.1".to_string()),
            server_port: env::var("SERVER_PORT")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(8080),
            static_dir: env::var("STATIC_DIR").unwrap_or_else(|_| "/app/static".to_string()),
            database_url: env::var("DATABASE_URL").unwrap_or_else(|_| {
                "postgres://apicloud:apicloud_dev_password@127.0.0.1:5439/apicloud".to_string()
            }),
            database_max_connections: env::var("DATABASE_MAX_CONNECTIONS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(50),
            redis_url: env::var("REDIS_URL").unwrap_or_else(|_| {
                "redis://:apicloud_dev_redis_pass@127.0.0.1:6389/0".to_string()
            }),
            jwt_secret: env::var("JWT_SECRET").unwrap_or_default(),
            jwt_expire_hours: env::var("JWT_EXPIRE_HOUR")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(24),
            encryption_key: env::var("ENCRYPTION_KEY").unwrap_or_default(),
            admin_email: env::var("ADMIN_EMAIL")
                .unwrap_or_else(|_| "admin@apicloud.local".to_string()),
            admin_password: env::var("ADMIN_PASSWORD")
                .unwrap_or_else(|_| "Admin123456!".to_string()),
            timezone,
            body_memory_budget_mb: env::var("BODY_MEMORY_BUDGET_MB")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(512),
            max_body_size_bytes: env::var("MAX_BODY_SIZE_BYTES")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(256 * 1024 * 1024),
            email_verification_mode: verification_mode,
            smtp: SmtpConfig {
                host: env::var("SMTP_HOST").unwrap_or_default(),
                port: env::var("SMTP_PORT")
                    .ok()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(587),
                username: env::var("SMTP_USERNAME").unwrap_or_default(),
                password: env::var("SMTP_PASSWORD").unwrap_or_default(),
                from: env::var("SMTP_FROM").unwrap_or_default(),
            },
            api_key_prefix: env::var("API_KEY_PREFIX").unwrap_or_else(|_| "sk-".to_string()),
            trust_proxy_headers: env::var("TRUST_PROXY_HEADERS")
                .map(|v| matches!(v.as_str(), "1" | "true" | "TRUE"))
                .unwrap_or(false),
            cors_allowed_origins: env::var("CORS_ALLOWED_ORIGINS")
                .unwrap_or_default()
                .split(',')
                .map(|s| s.trim().trim_end_matches('/').to_string())
                .filter(|s| !s.is_empty())
                .collect(),
            public_base_url: env::var("PUBLIC_BASE_URL")
                .ok()
                .map(|s| s.trim().trim_end_matches('/').to_string())
                .filter(|s| !s.is_empty()),
        })
    }
}

/// Single-Source-of-Truth runtime settings stored exclusively in PostgreSQL `settings` table
/// and hot-swapped in memory via `ArcSwap` + Redis Pub/Sub invalidation.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct RuntimeSettings {
    pub registration: RegistrationPolicy,
    pub scheduler: SchedulerSettings,
    pub quota_auto_pause: QuotaAutoPauseDefaults,
    pub codex_client: CodexClientPolicy,
    pub cooldowns: TransportCooldownSettings,
    pub models_cache: ModelsCacheSettings,
    pub curated_monitor_models: Vec<String>,
    pub public_status_enabled: bool,
    pub site_name: String,
    pub log_level: String,
}

/// Registration policy stored ONLY in DB (never in .env, never hardcoded).
/// Note: Domain allowlist enforcement is ALWAYS ON (no disable switch).
/// Empty `allowed_email_domains` fails closed and rejects all registrations.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct RegistrationPolicy {
    pub enabled: bool,
    pub allowed_email_domains: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SchedulerSettings {
    pub weighted_enabled: bool,
    pub weight_priority: f64,
    pub weight_load: f64,
    pub weight_queue: f64,
    pub weight_error_rate: f64,
    pub weight_ttft: f64,
    pub weight_reset: f64,
    pub weight_quota_headroom: f64,
    pub weight_upstream_cost: f64,
    pub lb_top_k: usize,
    pub sticky_session_ttl_seconds: u64,
    pub sticky_session_max_waiting: usize,
    pub sticky_session_wait_timeout_seconds: u64,
    pub sticky_escape_enabled: bool,
    pub sticky_escape_ttft_ms: f64,
    pub sticky_escape_error_rate: f64,
    pub response_id_ttl_seconds: u64,
    /// Dynamically throttle concurrency for accounts suffering elevated 503/error rates.
    #[serde(default = "default_true")]
    pub adaptive_concurrency_enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct QuotaAutoPauseDefaults {
    pub default_threshold_5h: f64,
    pub default_threshold_7d: f64,
    pub stale_snapshot_seconds: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct CodexClientPolicy {
    /// Enforce gateway-level allowlist: only Codex CLI and OpenAI SDK clients are allowed.
    #[serde(default = "default_true")]
    pub enforce_allowed_clients: bool,
    /// Global override: restrict all OpenAI OAuth accounts to Codex official clients only.
    #[serde(default)]
    pub enforce_codex_cli_only: bool,
    /// Default Codex device/session fingerprint convergence mode (`off` | `device` | `session` | `full`).
    /// Explicit opt-in (`off` by default) to avoid unintended upstream quota reclassification.
    #[serde(default = "default_fingerprint_mode")]
    pub default_fingerprint_mode: String,
    #[serde(default)]
    pub allow_app_server_clients: bool,
    pub canonical_client_version: String,
    pub canonical_originator: String,
    pub compact_fallback_model: String,
    pub first_output_timeout_seconds: u64,
    pub high_reasoning_first_output_timeout_seconds: u64,
}

fn default_true() -> bool {
    true
}

fn default_fingerprint_mode() -> String {
    "off".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct TransportCooldownSettings {
    pub reachability_cooldown_seconds: u64,
    pub proxy_auth_cooldown_seconds: u64,
    pub rate_limit_429_default_seconds: u64,
    pub overload_529_default_seconds: u64,
    pub retry_after_max_seconds: u64,
    pub h2_fallback_error_threshold: u32,
    pub h2_fallback_window_seconds: u64,
    pub h2_fallback_ttl_seconds: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ModelsCacheSettings {
    pub ttl_seconds: u64,
    pub stale_while_revalidate_seconds: u64,
    pub min_codex_models: usize,
    pub min_visible_codex_models: usize,
}

impl Default for RegistrationPolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            // Fail-closed by default: Admin MUST configure allowed domain(s) in DB via UI/API.
            allowed_email_domains: Vec::new(),
        }
    }
}

impl Default for SchedulerSettings {
    fn default() -> Self {
        Self {
            weighted_enabled: true,
            weight_priority: 3.0,
            weight_load: 2.0,
            weight_queue: 0.7,
            weight_error_rate: 0.8,
            weight_ttft: 0.5,
            weight_reset: 0.2,
            weight_quota_headroom: 0.3,
            weight_upstream_cost: 0.2,
            lb_top_k: 7,
            sticky_session_ttl_seconds: 3600,
            sticky_session_max_waiting: 3,
            sticky_session_wait_timeout_seconds: 120,
            sticky_escape_enabled: true,
            sticky_escape_ttft_ms: 15_000.0,
            sticky_escape_error_rate: 0.5,
            response_id_ttl_seconds: 3600,
            adaptive_concurrency_enabled: true,
        }
    }
}

impl Default for QuotaAutoPauseDefaults {
    fn default() -> Self {
        Self {
            default_threshold_5h: 0.0,
            default_threshold_7d: 80.0,
            stale_snapshot_seconds: 7200,
        }
    }
}

impl Default for CodexClientPolicy {
    fn default() -> Self {
        Self {
            enforce_allowed_clients: true,
            enforce_codex_cli_only: false,
            default_fingerprint_mode: default_fingerprint_mode(),
            allow_app_server_clients: false,
            canonical_client_version: "0.177.3".to_string(),
            canonical_originator: "codex_cli_rs".to_string(),
            compact_fallback_model: "gpt-5.4".to_string(),
            first_output_timeout_seconds: 45,
            high_reasoning_first_output_timeout_seconds: 120,
        }
    }
}

impl Default for TransportCooldownSettings {
    fn default() -> Self {
        Self {
            reachability_cooldown_seconds: 30,
            proxy_auth_cooldown_seconds: 600,
            rate_limit_429_default_seconds: 60,
            overload_529_default_seconds: 180,
            retry_after_max_seconds: 300,
            h2_fallback_error_threshold: 2,
            h2_fallback_window_seconds: 60,
            h2_fallback_ttl_seconds: 600,
        }
    }
}

impl Default for ModelsCacheSettings {
    fn default() -> Self {
        Self {
            ttl_seconds: 3600,
            stale_while_revalidate_seconds: 1800,
            min_codex_models: 5,
            min_visible_codex_models: 3,
        }
    }
}

impl Default for RuntimeSettings {
    fn default() -> Self {
        Self {
            registration: RegistrationPolicy::default(),
            scheduler: SchedulerSettings::default(),
            quota_auto_pause: QuotaAutoPauseDefaults::default(),
            codex_client: CodexClientPolicy::default(),
            cooldowns: TransportCooldownSettings::default(),
            models_cache: ModelsCacheSettings::default(),
            curated_monitor_models: vec![
                "gpt-6.3-astra".into(),
                "gpt-6.2-astra".into(),
                "gpt-6.2-sol".into(),
                "gpt-6.1-sol".into(),
                "gpt-6.1-terra".into(),
                "gpt-6-astra".into(),
                "gpt-6-sol".into(),
                "gpt-6-luna".into(),
            ],
            public_status_enabled: true,
            site_name: "APICloud".to_string(),
            log_level: "info".to_string(),
        }
    }
}
