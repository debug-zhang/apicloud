use apicloud_core::config::ModelsCacheSettings;
use apicloud_core::domain::GroupSnapshot;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::sync::LazyLock;

const EMBEDDED_CODEX_DEFAULTS: &str = include_str!("../../../assets/codex_defaults.json");

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DefaultModelEntry {
    pub id: String,
    pub display_name: String,
    pub context_window: i64,
    pub max_output_tokens: i64,
    pub visibility: String,
    pub supports_reasoning: bool,
    pub input_modalities: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CodexDefaultsFile {
    pub default_instructions: String,
    pub models: Vec<DefaultModelEntry>,
    pub default_curated_monitor_models: Vec<String>,
}

pub static CODEX_DEFAULTS: LazyLock<CodexDefaultsFile> = LazyLock::new(|| {
    serde_json::from_str(EMBEDDED_CODEX_DEFAULTS).expect("valid embedded codex_defaults.json")
});

/// Compute deterministic `group_policy_hash` for Codex Manifest cache key isolation.
/// Groups with default open allowlist & no pinned manifest share `"default"`;
/// any group enabling custom allowlist or pinned manifest gets an isolated hash!
pub fn group_policy_cache_hash(group: &GroupSnapshot) -> String {
    if !group.model_allowlist.enabled && !group.codex_models_manifest_config.enabled {
        return "default".to_string();
    }
    let mut hasher = Sha256::new();
    hasher.update(group.id.to_le_bytes());
    hasher.update(group.policy_rev.to_le_bytes());
    if let Ok(al) = serde_json::to_vec(&group.model_allowlist) {
        hasher.update(&al);
    }
    if let Ok(mf) = serde_json::to_vec(&group.codex_models_manifest_config) {
        hasher.update(&mf);
    }
    hex_prefix(&hasher.finalize(), 12)
}

pub fn codex_manifest_cache_key(
    group: &GroupSnapshot,
    client_version: &str,
    format: &str,
) -> String {
    let policy_hash = group_policy_cache_hash(group);
    let ver = if client_version.is_empty() {
        "none"
    } else {
        client_version
    };
    let fmt = if format.is_empty() { "standard" } else { format };
    format!("models:codex:{policy_hash}:{ver}:{fmt}")
}

/// Health validation gate blocking shrunk/expired-account manifests from poisoning shared cache.
/// Solves the srecloud "Lingmo" incident natively without external Python cron scripts!
pub fn validate_codex_manifest_health(
    body_bytes: &[u8],
    cfg: &ModelsCacheSettings,
) -> Result<(usize, usize), String> {
    let obj: serde_json::Value =
        serde_json::from_slice(body_bytes).map_err(|e| format!("invalid JSON: {e}"))?;
    let models = obj
        .get("models")
        .and_then(|v| v.as_array())
        .ok_or_else(|| "missing models array".to_string())?;
    let total = models.len();
    let visible = models
        .iter()
        .filter(|m| {
            m.get("visibility")
                .and_then(|v| v.as_str())
                .map(|s| !s.eq_ignore_ascii_case("hide"))
                .unwrap_or(true)
        })
        .count();
    if total < cfg.min_codex_models || visible < cfg.min_visible_codex_models {
        return Err(format!(
            "shrunk manifest rejected (total={total}<{} or visible={visible}<{})",
            cfg.min_codex_models, cfg.min_visible_codex_models
        ));
    }
    Ok((total, visible))
}

/// Build standard OpenAI `/v1/models` list filtered by group allowlist.
pub fn build_standard_models_list(group: &GroupSnapshot) -> serde_json::Value {
    let data: Vec<serde_json::Value> = CODEX_DEFAULTS
        .models
        .iter()
        .filter(|m| group.model_allowlist.allows(&m.id))
        .map(|m| {
            serde_json::json!({
                "id": m.id,
                "object": "model",
                "created": 1735689600,
                "owned_by": "openai",
                "display_name": m.display_name,
            })
        })
        .collect();
    serde_json::json!({
        "object": "list",
        "data": data,
    })
}

/// Build single-model response for `GET /v1/models/{model}` (required by official OpenAI SDKs).
pub fn find_standard_model(group: &GroupSnapshot, model_id: &str) -> Option<serde_json::Value> {
    if !group.model_allowlist.allows(model_id) {
        return None;
    }
    CODEX_DEFAULTS
        .models
        .iter()
        .find(|m| m.id == model_id)
        .map(|m| {
            serde_json::json!({
                "id": m.id,
                "object": "model",
                "created": 1735689600,
                "owned_by": "openai",
                "display_name": m.display_name,
            })
        })
}

/// Build local fallback Codex manifest (`{"models":[...]}`) when upstream catalog fails cold.
pub fn build_local_codex_fallback_manifest(group: &GroupSnapshot) -> serde_json::Value {
    let models: Vec<serde_json::Value> = CODEX_DEFAULTS
        .models
        .iter()
        .filter(|m| !m.id.starts_with("text-embedding-") && !m.id.starts_with("gpt-image-"))
        .filter(|m| group.model_allowlist.allows(&m.id))
        .map(|m| {
            serde_json::json!({
                "slug": m.id,
                "display_name": m.display_name,
                "visibility": m.visibility,
                "context_window": m.context_window,
                "max_output_tokens": m.max_output_tokens,
                "input_modalities": m.input_modalities,
                "supports_reasoning_summaries": m.supports_reasoning,
                "model_messages": {
                    "instructions_template": CODEX_DEFAULTS.default_instructions,
                }
            })
        })
        .collect();
    serde_json::json!({ "models": models })
}

pub fn compute_etag(body: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(body);
    format!("\"{}\"", hex_prefix(&hasher.finalize(), 16))
}

fn hex_prefix(bytes: &[u8], chars: usize) -> String {
    let mut s = String::with_capacity(chars);
    for &b in bytes.iter().take(chars / 2) {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use apicloud_core::domain::{CodexModelsManifestConfig, ModelAllowlist};
    use rust_decimal::Decimal;

    fn test_group() -> GroupSnapshot {
        GroupSnapshot {
            id: 1,
            name: "g1".into(),
            status: "active".into(),
            rate_multiplier: Decimal::ONE,
            peak_rate_enabled: false,
            peak_start: None,
            peak_end: None,
            peak_rate_multiplier: Decimal::ONE,
            rpm_limit: None,
            long_context_pricing_enabled: true,
            model_allowlist: ModelAllowlist::default(),
            codex_models_manifest_config: CodexModelsManifestConfig::default(),
            model_pricing_overrides: serde_json::json!({}),
            allow_image_generation: false,
            image_price_1k: Decimal::ZERO,
            image_price_2k: Decimal::ZERO,
            image_price_4k: Decimal::ZERO,
            allow_alpha_search: false,
            web_search_price_per_call: Decimal::ZERO,
            allow_messages_dispatch: false,
            messages_dispatch_model_config: serde_json::json!({}),
            force_openai_fast: false,
            force_openai_ultrafast: false,
            free_openai_fast: false,
            max_reasoning_effort: None,
            max_reasoning_effort_over_limit: "downgrade".into(),
            reasoning_effort_mappings: serde_json::json!({}),
            require_oauth_only: false,
            policy_rev: 1,
        }
    }

    #[test]
    fn test_manifest_health_gate_blocks_shrunk_lingmo_catalog() {
        let cfg = ModelsCacheSettings {
            ttl_seconds: 3600,
            stale_while_revalidate_seconds: 1800,
            min_codex_models: 5,
            min_visible_codex_models: 3,
        };
        // Shrunk 4-model / 2-visible catalog (expired free account) -> rejected!
        let bad = serde_json::json!({
            "models": [
                {"slug": "gpt-reserve", "visibility": "hide"},
                {"slug": "gpt-6-luna", "visibility": "list"},
                {"slug": "gpt-5.6-terra", "visibility": "hide"},
                {"slug": "gpt-5.6-luna", "visibility": "list"}
            ]
        });
        assert!(validate_codex_manifest_health(&serde_json::to_vec(&bad).unwrap(), &cfg).is_err());

        // Healthy local fallback -> accepted!
        let g = test_group();
        let good = build_local_codex_fallback_manifest(&g);
        let (tot, vis) =
            validate_codex_manifest_health(&serde_json::to_vec(&good).unwrap(), &cfg).unwrap();
        assert!(tot >= 15);
        assert!(vis >= 15);
    }

    #[test]
    fn test_group_policy_cache_key_isolation() {
        let mut g1 = test_group();
        let k1 = codex_manifest_cache_key(&g1, "0.177.4", "codex");
        assert!(k1.starts_with("models:codex:default:"));

        g1.model_allowlist.enabled = true;
        g1.model_allowlist.models = vec!["gpt-6.3-astra".into()];
        let k2 = codex_manifest_cache_key(&g1, "0.177.4", "codex");
        assert_ne!(k1, k2);
        assert!(!k2.contains(":default:"));
    }
}
