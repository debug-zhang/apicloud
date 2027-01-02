use chrono_tz::Tz;
use serde::{Deserialize, Serialize};
use std::env;

/// Infrastructure-only bootstrap configuration read strictly from ENV.
/// Operational settings (registration email domains, scheduler weights, cooldowns,
/// curated monitor models, log level) live EXCLUSIVELY in PostgreSQL `settings` table.
#[derive(Clone)]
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

/// Redacted Debug implementation preventing accidental secret leakage into logs (R2-202).
impl std::fmt::Debug for BootstrapConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BootstrapConfig")
            .field("server_host", &self.server_host)
            .field("server_port", &self.server_port)
            .field("static_dir", &self.static_dir)
            .field("database_url", &"[REDACTED]")
            .field("database_max_connections", &self.database_max_connections)
            .field("redis_url", &"[REDACTED]")
            .field("jwt_secret", &"[REDACTED]")
            .field("jwt_expire_hours", &self.jwt_expire_hours)
            .field("encryption_key", &"[REDACTED]")
            .field("admin_email", &self.admin_email)
            .field("admin_password", &"[REDACTED]")
            .field("timezone", &self.timezone)
            .field("body_memory_budget_mb", &self.body_memory_budget_mb)
            .field("max_body_size_bytes", &self.max_body_size_bytes)
            .field("email_verification_mode", &self.email_verification_mode)
            .field("smtp", &self.smtp)
            .field("api_key_prefix", &self.api_key_prefix)
            .field("trust_proxy_headers", &self.trust_proxy_headers)
            .field("cors_allowed_origins", &self.cors_allowed_origins)
            .field("public_base_url", &self.public_base_url)
            .finish()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmailVerificationMode {
    Smtp,
    DevLog,
}

#[derive(Clone, Default)]
pub struct SmtpConfig {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub password: String,
    pub from: String,
}

impl std::fmt::Debug for SmtpConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SmtpConfig")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("username", &self.username)
            .field("password", &"[REDACTED]")
            .field("from", &self.from)
            .finish()
    }
}

type EnvLookup = dyn Fn(&str) -> Option<String>;

fn parse_env_opt<T: std::str::FromStr>(
    get: &EnvLookup,
    name: &str,
    default: T,
) -> anyhow::Result<T> {
    match get(name) {
        Some(raw) if !raw.trim().is_empty() => raw
            .trim()
            .parse::<T>()
            .map_err(|_| anyhow::anyhow!("Invalid {name} value: {raw:?}")),
        _ => Ok(default),
    }
}

fn parse_env_bool(
    get: &EnvLookup,
    name: &str,
    default: bool,
) -> anyhow::Result<bool> {
    match get(name) {
        Some(raw) if !raw.trim().is_empty() => match raw.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" => Ok(true),
            "0" | "false" | "no" => Ok(false),
            _ => Err(anyhow::anyhow!(
                "Invalid boolean {name} value: {raw:?} (expected true/false/1/0)"
            )),
        },
        _ => Ok(default),
    }
}

impl BootstrapConfig {
    pub fn from_env() -> anyhow::Result<Self> {
        Self::from_env_with(&|k| env::var(k).ok())
    }

    /// Testability helper: identical to `from_env()` with injectable environment lookup (zero process-env mutation).
    pub(crate) fn from_env_with(get: &EnvLookup) -> anyhow::Result<Self> {
        let tz_str = get("TZ").unwrap_or_else(|| "Asia/Shanghai".to_string());
        let timezone: Tz = tz_str
            .parse()
            .map_err(|_| anyhow::anyhow!("Invalid TZ value: {tz_str}"))?;

        let verification_mode = match get("AUTH_EMAIL_VERIFICATION_MODE") {
            Some(raw) if !raw.trim().is_empty() => match raw.trim().to_ascii_lowercase().as_str() {
                "smtp" => EmailVerificationMode::Smtp,
                "dev_log" => EmailVerificationMode::DevLog,
                other => {
                    return Err(anyhow::anyhow!(
                        "Invalid AUTH_EMAIL_VERIFICATION_MODE: {other:?} (expected 'smtp' or 'dev_log')"
                    ));
                }
            },
            _ => EmailVerificationMode::Smtp,
        };

        let server_port: u16 = parse_env_opt(get, "SERVER_PORT", 8080)?;
        if server_port == 0 {
            return Err(anyhow::anyhow!("SERVER_PORT must be in 1..=65535"));
        }
        let database_max_connections: u32 = parse_env_opt(get, "DATABASE_MAX_CONNECTIONS", 25)?;
        if database_max_connections == 0 || database_max_connections > 500 {
            return Err(anyhow::anyhow!(
                "DATABASE_MAX_CONNECTIONS must be in 1..=500 (got {database_max_connections})"
            ));
        }
        let jwt_expire_hours: i64 = parse_env_opt(get, "JWT_EXPIRE_HOUR", 24)?;
        if !(1..=8760).contains(&jwt_expire_hours) {
            return Err(anyhow::anyhow!(
                "JWT_EXPIRE_HOUR must be in 1..=8760 (got {jwt_expire_hours})"
            ));
        }
        let body_memory_budget_mb: usize = parse_env_opt(get, "BODY_MEMORY_BUDGET_MB", 512)?;
        if body_memory_budget_mb == 0 {
            return Err(anyhow::anyhow!("BODY_MEMORY_BUDGET_MB must be >= 1"));
        }
        let max_body_size_bytes: usize =
            parse_env_opt(get, "MAX_BODY_SIZE_BYTES", 256 * 1024 * 1024)?;
        if max_body_size_bytes < 1024 {
            return Err(anyhow::anyhow!("MAX_BODY_SIZE_BYTES must be >= 1024"));
        }
        let smtp_port: u16 = parse_env_opt(get, "SMTP_PORT", 587)?;
        if smtp_port == 0 {
            return Err(anyhow::anyhow!("SMTP_PORT must be in 1..=65535"));
        }
        let api_key_prefix = get("API_KEY_PREFIX").unwrap_or_else(|| "sk-".to_string());
        if api_key_prefix.is_empty()
            || api_key_prefix.len() > 16
            || !api_key_prefix
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        {
            return Err(anyhow::anyhow!(
                "API_KEY_PREFIX must be 1..=16 ASCII alphanumeric/'-'/'_' characters"
            ));
        }

        Ok(Self {
            server_host: get("SERVER_HOST").unwrap_or_else(| | "127.0.0.1".to_string()),
            server_port,
            static_dir: get("STATIC_DIR").unwrap_or_else(|| "/app/static".to_string()),
            database_url: get("DATABASE_URL").unwrap_or_else(|| {
                "postgres://apicloud:apicloud_dev_password@127.0.0.1:5439/apicloud".to_string()
            }),
            database_max_connections,
            redis_url: get("REDIS_URL").unwrap_or_else(|| {
                "redis://:apicloud_dev_redis_pass@127.0.0.1:6389/0".to_string()
            }),
            jwt_secret: get("JWT_SECRET").unwrap_or_default(),
            jwt_expire_hours,
            encryption_key: get("ENCRYPTION_KEY").unwrap_or_default(),
            admin_email: get("ADMIN_EMAIL")
                .unwrap_or_else(|| "admin@apicloud.local".to_string()),
            admin_password: get("ADMIN_PASSWORD")
                .unwrap_or_else(|| "Admin123456!".to_string()),
            timezone,
            body_memory_budget_mb,
            max_body_size_bytes,
            email_verification_mode: verification_mode,
            smtp: SmtpConfig {
                host: get("SMTP_HOST").unwrap_or_default(),
                port: smtp_port,
                username: get("SMTP_USERNAME").unwrap_or_default(),
                password: get("SMTP_PASSWORD").unwrap_or_default(),
                from: get("SMTP_FROM").unwrap_or_default(),
            },
            api_key_prefix,
            trust_proxy_headers: parse_env_bool(get, "TRUST_PROXY_HEADERS", false)?,
            cors_allowed_origins: get("CORS_ALLOWED_ORIGINS")
                .unwrap_or_default()
                .split(',')
                .map(|s| s.trim().trim_end_matches('/').to_string())
                .filter(|s| !s.is_empty())
                .collect(),
            public_base_url: get("PUBLIC_BASE_URL")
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
    #[serde(default = "default_ws_ingress_max_conns_multiplier")]
    pub ws_ingress_max_conns_multiplier: u32,
}

fn default_true() -> bool {
    true
}

fn default_fingerprint_mode() -> String {
    "off".to_string()
}

fn default_ws_ingress_max_conns_multiplier() -> u32 {
    4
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
            weight_ttft: 2.5,
            weight_reset: 0.2,
            weight_quota_headroom: 0.3,
            weight_upstream_cost: 0.2,
            lb_top_k: 7,
            sticky_session_ttl_seconds: 3600,
            sticky_session_max_waiting: 3,
            sticky_session_wait_timeout_seconds: 120,
            sticky_escape_enabled: true,
            sticky_escape_ttft_ms: 8_000.0,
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
            canonical_client_version: "0.180.0".to_string(),
            canonical_originator: "codex_cli_rs".to_string(),
            compact_fallback_model: "gpt-5.4".to_string(),
            first_output_timeout_seconds: 45,
            high_reasoning_first_output_timeout_seconds: 120,
            ws_ingress_max_conns_multiplier: 4,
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

impl RuntimeSettings {
    /// Sanitize and clamp runtime settings loaded from PostgreSQL JSON (R2-125, R2-214, R2-252, R2-259).
    /// Prevents Instant overflow panics (`h2_fallback_ttl_seconds = u64::MAX`), Redis `SET EX 0` errors
    /// (`sticky_session_ttl_seconds = 0`), inverted cooldowns, non-finite weights, or duplicate monitor models.
    pub fn sanitize_clamped(&mut self) {
        // Normalize, drop invalid entries, deduplicate preserving order, and cap to 200 domains (BE-12).
        let mut seen_domains = std::collections::HashSet::new();
        let mut clean_domains =
            Vec::with_capacity(self.registration.allowed_email_domains.len().min(200));
        for d in &self.registration.allowed_email_domains {
            if let Ok(clean) = crate::validation::normalize_and_validate_domain(d)
                && seen_domains.insert(clean.clone())
            {
                clean_domains.push(clean);
                if clean_domains.len() >= 200 {
                    break;
                }
            }
        }
        self.registration.allowed_email_domains = clean_domains;

        let clamp_weight = |w: f64| if w.is_finite() { w.clamp(0.0, 100.0) } else { 0.0 };
        self.scheduler.weight_priority = clamp_weight(self.scheduler.weight_priority);
        self.scheduler.weight_load = clamp_weight(self.scheduler.weight_load);
        self.scheduler.weight_queue = clamp_weight(self.scheduler.weight_queue);
        self.scheduler.weight_error_rate = clamp_weight(self.scheduler.weight_error_rate);
        self.scheduler.weight_ttft = clamp_weight(self.scheduler.weight_ttft);
        self.scheduler.weight_reset = clamp_weight(self.scheduler.weight_reset);
        self.scheduler.weight_quota_headroom = clamp_weight(self.scheduler.weight_quota_headroom);
        self.scheduler.weight_upstream_cost = clamp_weight(self.scheduler.weight_upstream_cost);
        self.scheduler.lb_top_k = self.scheduler.lb_top_k.clamp(1, 8);
        self.scheduler.sticky_session_ttl_seconds =
            self.scheduler.sticky_session_ttl_seconds.clamp(30, 86_400);
        self.scheduler.sticky_session_max_waiting =
            self.scheduler.sticky_session_max_waiting.clamp(0, 1000);
        // Allow 0 to explicitly disable sticky waiting queue (matches validate_runtime_settings & scheduler.rs)
        self.scheduler.sticky_session_wait_timeout_seconds =
            self.scheduler.sticky_session_wait_timeout_seconds.clamp(0, 600);
        self.scheduler.sticky_escape_ttft_ms = if self.scheduler.sticky_escape_ttft_ms.is_finite() {
            self.scheduler.sticky_escape_ttft_ms.clamp(0.0, 300_000.0)
        } else {
            8_000.0
        };
        self.scheduler.sticky_escape_error_rate =
            if self.scheduler.sticky_escape_error_rate.is_finite() {
                self.scheduler.sticky_escape_error_rate.clamp(0.0, 1.0)
            } else {
                0.5
            };
        self.scheduler.response_id_ttl_seconds =
            self.scheduler.response_id_ttl_seconds.clamp(60, 604_800);

        self.quota_auto_pause.default_threshold_5h =
            if self.quota_auto_pause.default_threshold_5h.is_finite() {
                self.quota_auto_pause.default_threshold_5h.clamp(0.0, 100.0)
            } else {
                0.0
            };
        self.quota_auto_pause.default_threshold_7d =
            if self.quota_auto_pause.default_threshold_7d.is_finite() {
                self.quota_auto_pause.default_threshold_7d.clamp(0.0, 100.0)
            } else {
                80.0
            };
        self.quota_auto_pause.stale_snapshot_seconds = self
            .quota_auto_pause
            .stale_snapshot_seconds
            .clamp(60, 86_400);

        self.cooldowns.retry_after_max_seconds =
            self.cooldowns.retry_after_max_seconds.clamp(1, 86_400);
        self.cooldowns.reachability_cooldown_seconds =
            self.cooldowns.reachability_cooldown_seconds.clamp(1, 3600);
        self.cooldowns.proxy_auth_cooldown_seconds =
            self.cooldowns.proxy_auth_cooldown_seconds.clamp(5, 86_400);
        self.cooldowns.rate_limit_429_default_seconds =
            self.cooldowns.rate_limit_429_default_seconds.clamp(1, 86_400);
        self.cooldowns.overload_529_default_seconds =
            self.cooldowns.overload_529_default_seconds.clamp(1, 86_400);
        self.cooldowns.h2_fallback_error_threshold =
            self.cooldowns.h2_fallback_error_threshold.clamp(1, 100);
        self.cooldowns.h2_fallback_window_seconds =
            self.cooldowns.h2_fallback_window_seconds.clamp(10, 3600);
        self.cooldowns.h2_fallback_ttl_seconds =
            self.cooldowns.h2_fallback_ttl_seconds.clamp(10, 86_400);

        let fp_mode = self.codex_client.default_fingerprint_mode.trim();
        self.codex_client.default_fingerprint_mode = match fp_mode {
            "off" | "device" | "session" | "full" => fp_mode.to_string(),
            _ => default_fingerprint_mode(),
        };
        let sanitize_text_with_default = |raw: &str, max_chars: usize, fallback: &str| -> String {
            let cleaned: String = raw
                .replace('\0', "")
                .trim()
                .chars()
                .take(max_chars)
                .collect();
            let final_trimmed = cleaned.trim();
            if final_trimmed.is_empty() {
                fallback.to_string()
            } else {
                final_trimmed.to_string()
            }
        };
        let codex_defaults = CodexClientPolicy::default();
        self.codex_client.canonical_client_version = sanitize_text_with_default(
            &self.codex_client.canonical_client_version,
            64,
            &codex_defaults.canonical_client_version,
        );
        self.codex_client.canonical_originator = sanitize_text_with_default(
            &self.codex_client.canonical_originator,
            64,
            &codex_defaults.canonical_originator,
        );
        self.codex_client.compact_fallback_model = sanitize_text_with_default(
            &self.codex_client.compact_fallback_model,
            128,
            &codex_defaults.compact_fallback_model,
        );
        self.codex_client.first_output_timeout_seconds =
            self.codex_client.first_output_timeout_seconds.clamp(5, 900);
        self.codex_client.high_reasoning_first_output_timeout_seconds = self
            .codex_client
            .high_reasoning_first_output_timeout_seconds
            .clamp(10, 1800);
        self.codex_client.ws_ingress_max_conns_multiplier =
            self.codex_client.ws_ingress_max_conns_multiplier.clamp(1, 16);

        self.models_cache.ttl_seconds = self.models_cache.ttl_seconds.clamp(10, 86_400);
        self.models_cache.stale_while_revalidate_seconds = self
            .models_cache
            .stale_while_revalidate_seconds
            .clamp(0, 604_800);
        self.models_cache.min_codex_models = self.models_cache.min_codex_models.clamp(1, 100);
        self.models_cache.min_visible_codex_models =
            self.models_cache.min_visible_codex_models.clamp(1, 100);

        // Trim, strip NULs, clamp each entry to 128 chars, deduplicate case-insensitively,
        // and cap to 64 models preserving order (BE-12 / R2-259).
        let mut seen = std::collections::HashSet::new();
        let mut clean_curated = Vec::with_capacity(self.curated_monitor_models.len().min(64));
        for m in &self.curated_monitor_models {
            let no_nul = m.replace('\0', "");
            let trimmed: String = no_nul.trim().chars().take(128).collect();
            let final_m = trimmed.trim();
            if final_m.is_empty() {
                continue;
            }
            if seen.insert(final_m.to_ascii_lowercase()) {
                clean_curated.push(final_m.to_string());
                if clean_curated.len() >= 64 {
                    break;
                }
            }
        }
        self.curated_monitor_models = clean_curated;

        self.site_name = sanitize_text_with_default(&self.site_name, 64, "APICloud");
        let lvl = self.log_level.trim().to_ascii_lowercase();
        self.log_level = if matches!(lvl.as_str(), "trace" | "debug" | "info" | "warn" | "error") {
            lvl
        } else {
            "info".to_string()
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn env_map(pairs: &[(&str, &str)]) -> Box<EnvLookup> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|&(k, v)| (k.to_string(), v.to_string()))
            .collect();
        Box::new(move |k: &str| map.get(k).cloned())
    }

    #[test]
    fn test_bootstrap_config_defaults_and_debug_redaction() {
        let cfg = BootstrapConfig::from_env_with(&*env_map(&[])).unwrap();
        assert_eq!(cfg.server_host, "127.0.0.1");
        assert_eq!(cfg.server_port, 8080);
        assert_eq!(cfg.static_dir, "/app/static");
        assert_eq!(cfg.database_max_connections, 25);
        assert_eq!(cfg.jwt_expire_hours, 24);
        assert_eq!(cfg.timezone, chrono_tz::Asia::Shanghai);
        assert_eq!(cfg.body_memory_budget_mb, 512);
        assert_eq!(cfg.max_body_size_bytes, 256 * 1024 * 1024);
        assert_eq!(cfg.email_verification_mode, EmailVerificationMode::Smtp);
        assert_eq!(cfg.smtp.port, 587);
        assert_eq!(cfg.api_key_prefix, "sk-");
        assert!(!cfg.trust_proxy_headers);
        assert!(cfg.cors_allowed_origins.is_empty());
        assert!(cfg.public_base_url.is_none());

        // Also exercise live from_env() path
        let _ = BootstrapConfig::from_env();

        // R2-202: Redacted Debug must never leak any secrets
        let custom = BootstrapConfig::from_env_with(&*env_map(&[
            ("DATABASE_URL", "postgres://u:SECRET_DB_PASS@db:5432/app"),
            ("REDIS_URL", "redis://:SECRET_REDIS_PASS@redis:6379/0"),
            ("JWT_SECRET", "SUPER_SECRET_JWT_TOKEN"),
            ("ENCRYPTION_KEY", "SUPER_SECRET_ENC_KEY"),
            ("ADMIN_PASSWORD", "SUPER_SECRET_ADMIN_PW"),
            ("SMTP_PASSWORD", "SUPER_SECRET_SMTP_PW"),
            ("SMTP_HOST", "smtp.example.com"),
            ("SMTP_USERNAME", "mailer"),
            ("SMTP_FROM", "no-reply@example.com"),
        ]))
        .unwrap();
        let dbg = format!("{custom:?}");
        for (idx, secret) in [
            "SECRET_DB_PASS",
            "SECRET_REDIS_PASS",
            "SUPER_SECRET_JWT_TOKEN",
            "SUPER_SECRET_ENC_KEY",
            "SUPER_SECRET_ADMIN_PW",
            "SUPER_SECRET_SMTP_PW",
        ]
        .iter()
        .enumerate()
        {
            assert!(!dbg.contains(secret), "Debug leaked secret fixture #{idx}");
        }
        assert!(dbg.contains("[REDACTED]"));
        let smtp_dbg = format!("{:?}", custom.smtp);
        assert!(!smtp_dbg.contains("SUPER_SECRET_SMTP_PW"));
        assert!(smtp_dbg.contains("[REDACTED]"));
    }

    #[test]
    fn test_bootstrap_config_from_env_valid_overrides_and_bool_variants() {
        let cfg = BootstrapConfig::from_env_with(&*env_map(&[
            ("TZ", "UTC"),
            ("AUTH_EMAIL_VERIFICATION_MODE", " DEV_LOG "),
            ("SERVER_HOST", "0.0.0.0"),
            ("SERVER_PORT", "1"),
            ("DATABASE_MAX_CONNECTIONS", "500"),
            ("JWT_EXPIRE_HOUR", "8760"),
            ("BODY_MEMORY_BUDGET_MB", "1"),
            ("MAX_BODY_SIZE_BYTES", "1024"),
            ("SMTP_PORT", "65535"),
            ("API_KEY_PREFIX", "sk_test-01234567"),
            ("TRUST_PROXY_HEADERS", "YES"),
            (
                "CORS_ALLOWED_ORIGINS",
                " https://a.example.com/ , , https://b.example.com/// ",
            ),
            ("PUBLIC_BASE_URL", " https://api.example.com/ "),
        ]))
        .unwrap();
        assert_eq!(cfg.timezone, chrono_tz::UTC);
        assert_eq!(cfg.email_verification_mode, EmailVerificationMode::DevLog);
        assert_eq!(cfg.server_host, "0.0.0.0");
        assert_eq!(cfg.server_port, 1);
        assert_eq!(cfg.database_max_connections, 500);
        assert_eq!(cfg.jwt_expire_hours, 8760);
        assert_eq!(cfg.body_memory_budget_mb, 1);
        assert_eq!(cfg.max_body_size_bytes, 1024);
        assert_eq!(cfg.smtp.port, 65535);
        assert_eq!(cfg.api_key_prefix, "sk_test-01234567");
        assert!(cfg.trust_proxy_headers);
        assert_eq!(
            cfg.cors_allowed_origins,
            vec!["https://a.example.com", "https://b.example.com"]
        );
        assert_eq!(cfg.public_base_url.as_deref(), Some("https://api.example.com"));

        for (val, expected) in [
            ("1", true),
            ("true", true),
            ("True", true),
            ("yes", true),
            ("0", false),
            ("false", false),
            ("NO", false),
            ("   ", false),
        ] {
            let c = BootstrapConfig::from_env_with(&*env_map(&[
                ("AUTH_EMAIL_VERIFICATION_MODE", "smtp"),
                ("TRUST_PROXY_HEADERS", val),
                ("PUBLIC_BASE_URL", "   "),
            ]))
            .unwrap();
            assert_eq!(c.email_verification_mode, EmailVerificationMode::Smtp);
            assert_eq!(c.trust_proxy_headers, expected, "val={val}");
            assert!(c.public_base_url.is_none());
        }
    }

    #[test]
    fn test_bootstrap_config_from_env_rejects_all_invalid_boundaries() {
        let invalid_cases: &[(&str, &str)] = &[
            ("TZ", "Not/A_Timezone"),
            ("AUTH_EMAIL_VERIFICATION_MODE", "mock"),
            ("SERVER_PORT", "0"),
            ("SERVER_PORT", "70000"),
            ("SERVER_PORT", "abc"),
            ("DATABASE_MAX_CONNECTIONS", "0"),
            ("DATABASE_MAX_CONNECTIONS", "501"),
            ("DATABASE_MAX_CONNECTIONS", "bad"),
            ("JWT_EXPIRE_HOUR", "0"),
            ("JWT_EXPIRE_HOUR", "-1"),
            ("JWT_EXPIRE_HOUR", "8761"),
            ("JWT_EXPIRE_HOUR", "xyz"),
            ("BODY_MEMORY_BUDGET_MB", "0"),
            ("BODY_MEMORY_BUDGET_MB", "-5"),
            ("MAX_BODY_SIZE_BYTES", "0"),
            ("MAX_BODY_SIZE_BYTES", "1023"),
            ("SMTP_PORT", "0"),
            ("SMTP_PORT", "invalid"),
            ("API_KEY_PREFIX", ""),
            ("API_KEY_PREFIX", "12345678901234567"),
            ("API_KEY_PREFIX", "sk-\n"),
            ("API_KEY_PREFIX", "sk-中文"),
            ("API_KEY_PREFIX", "sk/1"),
            ("TRUST_PROXY_HEADERS", "maybe"),
        ];
        for &(k, v) in invalid_cases {
            let res = BootstrapConfig::from_env_with(&*env_map(&[(k, v)]));
            assert!(res.is_err(), "expected Err for {k}={v:?}");
        }
    }

    #[test]
    fn test_runtime_settings_defaults_serde_and_sanitize_clamped_all_bounds() {
        let def: RuntimeSettings = serde_json::from_str("{}").unwrap();
        assert!(def.registration.enabled);
        assert!(def.registration.allowed_email_domains.is_empty());
        assert!(def.scheduler.weighted_enabled);
        assert!(def.scheduler.adaptive_concurrency_enabled);
        assert!(def.codex_client.enforce_allowed_clients);
        assert!(!def.codex_client.enforce_codex_cli_only);
        assert_eq!(def.codex_client.default_fingerprint_mode, "off");
        assert!(!def.codex_client.allow_app_server_clients);
        assert_eq!(def.curated_monitor_models.len(), 8);

        // Partial nested objects invoke field-level serde default helpers (`default_true`, `default_fingerprint_mode`)
        let partial: RuntimeSettings =
            serde_json::from_str(r#"{"scheduler":{},"codex_client":{}}"#).unwrap();
        assert!(partial.scheduler.adaptive_concurrency_enabled);
        assert!(partial.codex_client.enforce_allowed_clients);
        assert_eq!(partial.codex_client.default_fingerprint_mode, "off");

        let mut lo = RuntimeSettings::default();
        lo.scheduler.weight_priority = f64::NAN;
        lo.scheduler.weight_load = f64::NEG_INFINITY;
        lo.scheduler.weight_queue = -10.0;
        lo.scheduler.weight_error_rate = f64::INFINITY;
        lo.scheduler.weight_ttft = -0.1;
        lo.scheduler.weight_reset = f64::NAN;
        lo.scheduler.weight_quota_headroom = -999.0;
        lo.scheduler.weight_upstream_cost = f64::NEG_INFINITY;
        lo.scheduler.lb_top_k = 0;
        lo.scheduler.sticky_session_ttl_seconds = 0;
        lo.scheduler.sticky_session_max_waiting = 0;
        lo.scheduler.sticky_session_wait_timeout_seconds = 0;
        lo.scheduler.sticky_escape_ttft_ms = f64::NAN;
        lo.scheduler.sticky_escape_error_rate = f64::INFINITY;
        lo.scheduler.response_id_ttl_seconds = 0;
        lo.cooldowns.retry_after_max_seconds = 0;
        lo.cooldowns.reachability_cooldown_seconds = 0;
        lo.cooldowns.proxy_auth_cooldown_seconds = 0;
        lo.cooldowns.rate_limit_429_default_seconds = 0;
        lo.cooldowns.overload_529_default_seconds = 0;
        lo.cooldowns.h2_fallback_error_threshold = 0;
        lo.cooldowns.h2_fallback_window_seconds = 0;
        lo.cooldowns.h2_fallback_ttl_seconds = 0;
        lo.codex_client.first_output_timeout_seconds = 0;
        lo.codex_client.high_reasoning_first_output_timeout_seconds = 0;
        lo.codex_client.ws_ingress_max_conns_multiplier = 0;
        lo.models_cache.ttl_seconds = 0;
        lo.models_cache.stale_while_revalidate_seconds = 0;
        lo.models_cache.min_codex_models = 0;
        lo.models_cache.min_visible_codex_models = 0;
        lo.curated_monitor_models = vec![
            "".into(),
            "   ".into(),
            "gpt-6.3-astra".into(),
            "GPT-6.3-ASTRA".into(),
            " gpt-5.4 ".into(),
            "gpt-5.4".into(),
            "gpt-5.2".into(),
        ];

        lo.sanitize_clamped();
        assert_eq!(lo.scheduler.weight_priority, 0.0);
        assert_eq!(lo.scheduler.weight_load, 0.0);
        assert_eq!(lo.scheduler.weight_queue, 0.0);
        assert_eq!(lo.scheduler.weight_error_rate, 0.0);
        assert_eq!(lo.scheduler.weight_ttft, 0.0);
        assert_eq!(lo.scheduler.weight_reset, 0.0);
        assert_eq!(lo.scheduler.weight_quota_headroom, 0.0);
        assert_eq!(lo.scheduler.weight_upstream_cost, 0.0);
        assert_eq!(lo.scheduler.lb_top_k, 1);
        assert_eq!(lo.scheduler.sticky_session_ttl_seconds, 30);
        assert_eq!(lo.scheduler.sticky_session_max_waiting, 0);
        assert_eq!(lo.scheduler.sticky_session_wait_timeout_seconds, 0);
        assert_eq!(
            lo.scheduler.sticky_escape_ttft_ms,
            SchedulerSettings::default().sticky_escape_ttft_ms
        );
        assert_eq!(lo.scheduler.sticky_escape_error_rate, 0.5);
        assert_eq!(lo.scheduler.response_id_ttl_seconds, 60);
        assert_eq!(lo.cooldowns.retry_after_max_seconds, 1);
        assert_eq!(lo.cooldowns.reachability_cooldown_seconds, 1);
        assert_eq!(lo.cooldowns.proxy_auth_cooldown_seconds, 5);
        assert_eq!(lo.cooldowns.rate_limit_429_default_seconds, 1);
        assert_eq!(lo.cooldowns.overload_529_default_seconds, 1);
        assert_eq!(lo.cooldowns.h2_fallback_error_threshold, 1);
        assert_eq!(lo.cooldowns.h2_fallback_window_seconds, 10);
        assert_eq!(lo.cooldowns.h2_fallback_ttl_seconds, 10);
        assert_eq!(lo.codex_client.first_output_timeout_seconds, 5);
        assert_eq!(lo.codex_client.high_reasoning_first_output_timeout_seconds, 10);
        assert_eq!(lo.codex_client.ws_ingress_max_conns_multiplier, 1);
        assert_eq!(lo.models_cache.ttl_seconds, 10);
        assert_eq!(lo.models_cache.stale_while_revalidate_seconds, 0);
        assert_eq!(lo.models_cache.min_codex_models, 1);
        assert_eq!(lo.models_cache.min_visible_codex_models, 1);
        assert_eq!(
            lo.curated_monitor_models,
            vec!["gpt-6.3-astra", "gpt-5.4", "gpt-5.2"]
        );

        let mut hi = RuntimeSettings::default();
        hi.scheduler.weight_priority = 500.0;
        hi.scheduler.weight_load = 100.1;
        hi.scheduler.weight_queue = 200.0;
        hi.scheduler.weight_error_rate = 300.0;
        hi.scheduler.weight_ttft = 400.0;
        hi.scheduler.weight_reset = 500.0;
        hi.scheduler.weight_quota_headroom = 600.0;
        hi.scheduler.weight_upstream_cost = 700.0;
        hi.scheduler.lb_top_k = usize::MAX;
        hi.scheduler.sticky_session_ttl_seconds = u64::MAX;
        hi.scheduler.sticky_session_max_waiting = usize::MAX;
        hi.scheduler.sticky_session_wait_timeout_seconds = u64::MAX;
        hi.scheduler.sticky_escape_ttft_ms = 999_999.0;
        hi.scheduler.sticky_escape_error_rate = 9.9;
        hi.scheduler.response_id_ttl_seconds = u64::MAX;
        hi.cooldowns.retry_after_max_seconds = u64::MAX;
        hi.cooldowns.reachability_cooldown_seconds = u64::MAX;
        hi.cooldowns.proxy_auth_cooldown_seconds = u64::MAX;
        hi.cooldowns.rate_limit_429_default_seconds = u64::MAX;
        hi.cooldowns.overload_529_default_seconds = u64::MAX;
        hi.cooldowns.h2_fallback_error_threshold = u32::MAX;
        hi.cooldowns.h2_fallback_window_seconds = u64::MAX;
        hi.cooldowns.h2_fallback_ttl_seconds = u64::MAX;
        hi.codex_client.first_output_timeout_seconds = u64::MAX;
        hi.codex_client.high_reasoning_first_output_timeout_seconds = u64::MAX;
        hi.codex_client.ws_ingress_max_conns_multiplier = u32::MAX;
        hi.models_cache.ttl_seconds = u64::MAX;
        hi.models_cache.stale_while_revalidate_seconds = u64::MAX;
        hi.models_cache.min_codex_models = usize::MAX;
        hi.models_cache.min_visible_codex_models = usize::MAX;

        hi.sanitize_clamped();
        assert_eq!(hi.scheduler.weight_priority, 100.0);
        assert_eq!(hi.scheduler.weight_load, 100.0);
        assert_eq!(hi.scheduler.lb_top_k, 8);
        assert_eq!(hi.scheduler.sticky_session_ttl_seconds, 86_400);
        assert_eq!(hi.scheduler.sticky_session_max_waiting, 1000);
        assert_eq!(hi.scheduler.sticky_session_wait_timeout_seconds, 600);
        assert_eq!(hi.scheduler.sticky_escape_ttft_ms, 300_000.0);
        assert_eq!(hi.scheduler.sticky_escape_error_rate, 1.0);
        assert_eq!(hi.scheduler.response_id_ttl_seconds, 604_800);
        assert_eq!(hi.cooldowns.retry_after_max_seconds, 86_400);
        assert_eq!(hi.cooldowns.reachability_cooldown_seconds, 3600);
        assert_eq!(hi.cooldowns.proxy_auth_cooldown_seconds, 86_400);
        assert_eq!(hi.cooldowns.rate_limit_429_default_seconds, 86_400);
        assert_eq!(hi.cooldowns.overload_529_default_seconds, 86_400);
        assert_eq!(hi.cooldowns.h2_fallback_error_threshold, 100);
        assert_eq!(hi.cooldowns.h2_fallback_window_seconds, 3600);
        assert_eq!(hi.cooldowns.h2_fallback_ttl_seconds, 86_400);
        assert_eq!(hi.codex_client.first_output_timeout_seconds, 900);
        assert_eq!(hi.codex_client.high_reasoning_first_output_timeout_seconds, 1800);
        assert_eq!(hi.codex_client.ws_ingress_max_conns_multiplier, 16);
        assert_eq!(hi.models_cache.ttl_seconds, 86_400);
        assert_eq!(hi.models_cache.stale_while_revalidate_seconds, 604_800);
        assert_eq!(hi.models_cache.min_codex_models, 100);
        assert_eq!(hi.models_cache.min_visible_codex_models, 100);

        hi.scheduler.sticky_escape_ttft_ms = -10.0;
        hi.scheduler.sticky_escape_error_rate = -0.5;
        hi.sanitize_clamped();
        assert_eq!(hi.scheduler.sticky_escape_ttft_ms, 0.0);
        assert_eq!(hi.scheduler.sticky_escape_error_rate, 0.0);
    }

    #[test]
    fn test_sanitize_clamped_dirty_matrix_be12() {
        // 1. Quota auto-pause thresholds (NaN, Inf, negative, >100) and stale_snapshot_seconds
        let mut s = RuntimeSettings::default();
        s.quota_auto_pause.default_threshold_5h = f64::NAN;
        s.quota_auto_pause.default_threshold_7d = f64::INFINITY;
        s.quota_auto_pause.stale_snapshot_seconds = 0;
        s.cooldowns.h2_fallback_window_seconds = 5;
        s.codex_client.default_fingerprint_mode = "invalid_mode".into();
        s.codex_client.canonical_client_version = "  \0  ".into();
        s.codex_client.canonical_originator = "a".repeat(100);
        s.codex_client.compact_fallback_model = "模".repeat(200);
        s.site_name = "\0  ".into();
        s.log_level = "VERBOSE".into();
        s.sanitize_clamped();

        assert_eq!(s.quota_auto_pause.default_threshold_5h, 0.0);
        assert_eq!(s.quota_auto_pause.default_threshold_7d, 80.0);
        assert_eq!(s.quota_auto_pause.stale_snapshot_seconds, 60);
        assert_eq!(s.cooldowns.h2_fallback_window_seconds, 10);
        assert_eq!(s.codex_client.default_fingerprint_mode, "off");
        assert_eq!(s.codex_client.canonical_client_version, "0.180.0");
        assert_eq!(s.codex_client.canonical_originator.chars().count(), 64);
        assert_eq!(s.codex_client.compact_fallback_model.chars().count(), 128);
        assert_eq!(s.site_name, "APICloud");
        assert_eq!(s.log_level, "info");

        // Negative / >100 quota thresholds + upper bound stale_snapshot_seconds
        s.quota_auto_pause.default_threshold_5h = -15.0;
        s.quota_auto_pause.default_threshold_7d = 150.5;
        s.quota_auto_pause.stale_snapshot_seconds = u64::MAX;
        s.codex_client.default_fingerprint_mode = "  session  ".into();
        s.log_level = "  DEBUG ".into();
        s.site_name = "中".repeat(80);
        s.sanitize_clamped();

        assert_eq!(s.quota_auto_pause.default_threshold_5h, 0.0);
        assert_eq!(s.quota_auto_pause.default_threshold_7d, 100.0);
        assert_eq!(s.quota_auto_pause.stale_snapshot_seconds, 86_400);
        assert_eq!(s.codex_client.default_fingerprint_mode, "session");
        assert_eq!(s.log_level, "debug");
        assert_eq!(s.site_name.chars().count(), 64);

        // Valid fingerprint modes preserved, uppercase/unknown fall back to "off" (matching CodexFingerprintMode::parse)
        for valid in ["off", "device", "session", "full"] {
            s.codex_client.default_fingerprint_mode = format!("  {valid}  ");
            s.sanitize_clamped();
            assert_eq!(s.codex_client.default_fingerprint_mode, valid);
        }
        for invalid in ["OFF", "DEVICE", "strict", ""] {
            s.codex_client.default_fingerprint_mode = invalid.into();
            s.sanitize_clamped();
            assert_eq!(s.codex_client.default_fingerprint_mode, "off", "invalid={invalid:?}");
        }

        // 2. curated_monitor_models: trim written back, NUL stripped, 128-char UTF-8 safe truncation, dedup, 64-entry cap
        let mut dirty_models = vec![
            "   ".to_string(),
            "\0".to_string(),
            "  gpt-6.3-astra\0  ".to_string(),
            "GPT-6.3-ASTRA".to_string(),
            format!("  {}  ", "模".repeat(150)),
        ];
        for i in 0..80 {
            dirty_models.push(format!("  model-{i}  "));
        }
        s.curated_monitor_models = dirty_models;
        s.sanitize_clamped();

        assert_eq!(s.curated_monitor_models.len(), 64);
        assert_eq!(s.curated_monitor_models[0], "gpt-6.3-astra");
        assert_eq!(s.curated_monitor_models[1].chars().count(), 128);
        assert_eq!(s.curated_monitor_models[2], "model-0");
        assert!(s.curated_monitor_models.iter().all(|m| {
            !m.is_empty()
                && !m.contains('\0')
                && m == m.trim()
                && m.chars().count() <= 128
        }));

        // 3. registration.allowed_email_domains: filter invalid, lowercase normalize, dedup preserving order, cap 200
        let mut dirty_domains = vec![
            "".to_string(),
            "   ".to_string(),
            "not-a-domain".to_string(),
            "bad domain.com".to_string(),
            "bad\0.example.com".to_string(),
            "  Example.COM ".to_string(),
            "@example.com".to_string(),
            "EXAMPLE.com".to_string(),
            "Team.Example.Org".to_string(),
        ];
        for i in 0..210 {
            dirty_domains.push(format!("  D{i}.Example.Net  "));
        }
        s.registration.allowed_email_domains = dirty_domains;
        s.sanitize_clamped();

        assert_eq!(s.registration.allowed_email_domains.len(), 200);
        assert_eq!(s.registration.allowed_email_domains[0], "example.com");
        assert_eq!(s.registration.allowed_email_domains[1], "team.example.org");
        assert_eq!(s.registration.allowed_email_domains[2], "d0.example.net");
        assert_eq!(s.registration.allowed_email_domains[199], "d197.example.net");
        assert!(s.registration.allowed_email_domains.iter().all(|d| {
            crate::validation::normalize_and_validate_domain(d).ok().as_deref() == Some(d.as_str())
        }));
    }
}
