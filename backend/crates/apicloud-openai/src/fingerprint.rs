use apicloud_core::domain::AccountSnapshot;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use tracing::warn;
use uuid::Uuid;

pub const CODEX_FINGERPRINT_MODE_KEY: &str = "codex_fingerprint_mode";
pub const CODEX_FINGERPRINT_SEED_KEY: &str = "codex_fingerprint_seed";
pub const CODEX_DEVICE_ID_KEY: &str = "codex_device_id";

/// Controls outbound Codex OAuth device/session fingerprint convergence strength.
///
/// Explicit opt-in (`Off` by default) to prevent unexpected upstream quota reclassification
/// on existing accounts; admins can enable `Device` (recommended for shared team pools),
/// `Session`, or `Full` globally or per-account.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodexFingerprintMode {
    /// Pass through client-supplied identity headers untouched.
    Off,
    /// Converge `x-codex-installation-id` to a stable per-account random UUID (1 device, N sessions).
    Device,
    /// Converge `installation_id` + `session_id` and derive `thread_id` deterministically per client session
    /// (1 device, 1 session, N sub-agent threads).
    Session,
    /// Converge `installation_id` + `session_id` + `thread_id` to a single per-account identity.
    Full,
}

impl CodexFingerprintMode {
    pub fn parse(raw: Option<&str>) -> Option<Self> {
        match raw.map(str::trim).unwrap_or("") {
            "off" => Some(Self::Off),
            "device" => Some(Self::Device),
            "session" => Some(Self::Session),
            "full" => Some(Self::Full),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Device => "device",
            Self::Session => "session",
            Self::Full => "full",
        }
    }

    pub fn requires_seed(self) -> bool {
        !matches!(self, Self::Off)
    }
}

/// Generate a fresh, globally unique cryptographically random UUIDv4 seed for an account.
/// Never derived from sequential `account.id` (prevents cross-deployment fingerprint collision).
pub fn generate_fingerprint_seed() -> String {
    Uuid::new_v4().to_string()
}

pub fn validate_canonical_uuid(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let parsed = Uuid::parse_str(trimmed).ok()?;
    if parsed.is_nil() {
        return None;
    }
    let canonical = parsed.to_string();
    if trimmed == canonical {
        Some(canonical)
    } else {
        None
    }
}

/// Ensure `extra` contains a persistent random `codex_fingerprint_seed` whenever a non-`off` mode is active.
/// Returns `Some(seed)` if a new seed was generated and inserted.
pub fn ensure_seed_in_extra(extra: &mut Map<String, Value>) -> Option<String> {
    if let Some(existing) = extra
        .get(CODEX_FINGERPRINT_SEED_KEY)
        .and_then(|v| v.as_str())
        .and_then(validate_canonical_uuid)
    {
        extra.insert(CODEX_FINGERPRINT_SEED_KEY.into(), Value::String(existing));
        return None;
    }
    let seed = generate_fingerprint_seed();
    extra.insert(CODEX_FINGERPRINT_SEED_KEY.into(), Value::String(seed.clone()));
    Some(seed)
}

pub fn effective_fingerprint_mode(
    account: &AccountSnapshot,
    global_default: &str,
) -> CodexFingerprintMode {
    if !account.auth_type.is_codex_oauth_like() {
        return CodexFingerprintMode::Off;
    }
    if let Some(acc_mode) = CodexFingerprintMode::parse(
        account
            .extra
            .get(CODEX_FINGERPRINT_MODE_KEY)
            .and_then(|v| v.as_str()),
    ) {
        return acc_mode;
    }
    CodexFingerprintMode::parse(Some(global_default)).unwrap_or(CodexFingerprintMode::Off)
}

#[derive(Debug, Clone)]
pub struct CodexFingerprintIds {
    pub account_id: i64,
    pub mode: CodexFingerprintMode,
    pub installation_id: String,
    pub session_id: Option<String>,
    pub thread_id: Option<String>,
    pub turn_id: Option<String>,
    pub window_id: Option<String>,
    pub turn_started_at_unix_ms: i64,
}

/// Deterministically derive a RFC 4122 UUIDv4 string from a high-entropy seed string.
fn derive_stable_uuid_v4(input: &str) -> String {
    let digest = Sha256::digest(input.as_bytes());
    let mut b = [0u8; 16];
    b.copy_from_slice(&digest[..16]);
    b[6] = (b[6] & 0x0f) | 0x40; // version 4
    b[8] = (b[8] & 0x3f) | 0x80; // variant RFC 4122
    Uuid::from_bytes(b).to_string()
}

pub fn extract_client_session_id(headers: &http::HeaderMap) -> Option<String> {
    for name in ["session-id", "session_id", "conversation_id"] {
        if let Some(v) = headers.get(name).and_then(|h| h.to_str().ok()) {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

/// Resolve converged Codex identity graph once per attempt and share across BOTH headers and body
/// (so `turn_id` and `turn_started_at_unix_ms` remain strictly identical across all carriers).
pub fn resolve_codex_fingerprint_ids(
    account: &AccountSnapshot,
    client_headers: &http::HeaderMap,
    global_default_mode: &str,
) -> Option<CodexFingerprintIds> {
    let mode = effective_fingerprint_mode(account, global_default_mode);
    if mode == CodexFingerprintMode::Off {
        return None;
    }

    // Prefer explicit per-account random seed; fallback to chatgpt_user_id + chatgpt_account_id
    // (still account-unique, NEVER sequential account.id!).
    let seed = account
        .extra
        .get(CODEX_FINGERPRINT_SEED_KEY)
        .and_then(|v| v.as_str())
        .and_then(validate_canonical_uuid)
        .or_else(|| {
            let uid = account
                .credentials
                .get("chatgpt_user_id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            let aid = account
                .credentials
                .get("chatgpt_account_id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            if !uid.is_empty() || !aid.is_empty() {
                Some(derive_stable_uuid_v4(&format!(
                    "apicloud:codex-fallback-seed:v1:{uid}:{aid}"
                )))
            } else {
                warn!(
                    account_id = account.id,
                    mode = mode.as_str(),
                    "Codex fingerprint mode active but account has no persistent seed or ChatGPT IDs; skipping convergence"
                );
                None
            }
        })?;

    let installation_id = account
        .extra
        .get(CODEX_DEVICE_ID_KEY)
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| derive_stable_uuid_v4(&format!("apicloud:codex-install-id:v2:{seed}")));

    let now_ms = chrono::Utc::now().timestamp_millis();

    match mode {
        CodexFingerprintMode::Off => None,
        CodexFingerprintMode::Device => Some(CodexFingerprintIds {
            account_id: account.id,
            mode,
            installation_id,
            session_id: None,
            thread_id: None,
            turn_id: None,
            window_id: None,
            turn_started_at_unix_ms: now_ms,
        }),
        CodexFingerprintMode::Session => {
            let session_id = derive_stable_uuid_v4(&format!("apicloud:codex-session-id:v2:{seed}"));
            let thread_id = match extract_client_session_id(client_headers) {
                Some(csid) => {
                    derive_stable_uuid_v4(&format!("apicloud:codex-thread-id:v2:{seed}:{csid}"))
                }
                None => session_id.clone(),
            };
            let turn_id = Uuid::now_v7().to_string();
            let window_id = format!("{thread_id}:0");
            Some(CodexFingerprintIds {
                account_id: account.id,
                mode,
                installation_id,
                session_id: Some(session_id),
                thread_id: Some(thread_id),
                turn_id: Some(turn_id),
                window_id: Some(window_id),
                turn_started_at_unix_ms: now_ms,
            })
        }
        CodexFingerprintMode::Full => {
            let session_id = derive_stable_uuid_v4(&format!("apicloud:codex-session-id:v2:{seed}"));
            let thread_id = session_id.clone();
            let turn_id = Uuid::now_v7().to_string();
            let window_id = format!("{thread_id}:0");
            Some(CodexFingerprintIds {
                account_id: account.id,
                mode,
                installation_id,
                session_id: Some(session_id),
                thread_id: Some(thread_id),
                turn_id: Some(turn_id),
                window_id: Some(window_id),
                turn_started_at_unix_ms: now_ms,
            })
        }
    }
}

fn set_header_pair(headers: &mut Vec<(String, String)>, name: &str, value: String) {
    // GW-12: remove all case-insensitive duplicates so upstream never receives conflicting headers
    headers.retain(|(k, _)| !k.eq_ignore_ascii_case(name));
    headers.push((name.to_string(), value));
}

fn rewrite_turn_metadata_json(raw: &str, ids: &CodexFingerprintIds) -> Option<String> {
    let mut obj = serde_json::from_str::<Value>(raw)
        .ok()
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    obj.insert(
        "installation_id".into(),
        Value::String(ids.installation_id.clone()),
    );
    if matches!(
        ids.mode,
        CodexFingerprintMode::Session | CodexFingerprintMode::Full
    ) {
        if let Some(sid) = &ids.session_id {
            obj.insert("session_id".into(), Value::String(sid.clone()));
        }
        if let Some(tid) = &ids.thread_id {
            obj.insert("thread_id".into(), Value::String(tid.clone()));
        }
        if let Some(turn) = &ids.turn_id {
            obj.insert("turn_id".into(), Value::String(turn.clone()));
        }
        if let Some(win) = &ids.window_id {
            obj.insert("window_id".into(), Value::String(win.clone()));
        }
        obj.insert(
            "turn_started_at_unix_ms".into(),
            Value::from(ids.turn_started_at_unix_ms),
        );
    }
    serde_json::to_string(&Value::Object(obj)).ok()
}

/// Apply converged Codex identity fields to outbound HTTP / WebSocket headers.
pub fn apply_fingerprint_headers(headers: &mut Vec<(String, String)>, ids: &CodexFingerprintIds) {
    set_header_pair(
        headers,
        "x-codex-installation-id",
        ids.installation_id.clone(),
    );

    if matches!(
        ids.mode,
        CodexFingerprintMode::Session | CodexFingerprintMode::Full
    ) {
        if let Some(win) = &ids.window_id {
            set_header_pair(headers, "x-codex-window-id", win.clone());
        }
        if let Some(tid) = &ids.thread_id {
            set_header_pair(headers, "x-client-request-id", tid.clone());
            set_header_pair(headers, "thread-id", tid.clone());
        }
        if let Some(sid) = &ids.session_id {
            set_header_pair(headers, "session-id", sid.clone());
            set_header_pair(headers, "session_id", sid.clone());
        }
    }

    if let Some(pos) = headers
        .iter()
        .position(|(k, _)| k.eq_ignore_ascii_case("x-codex-turn-metadata"))
        && let Some(rebuilt) = rewrite_turn_metadata_json(&headers[pos].1, ids)
    {
        headers[pos].1 = rebuilt;
    }
}

/// Apply converged Codex identity fields to outbound JSON request body (`client_metadata` +
/// embedded `x-codex-turn-metadata` + matching root `prompt_cache_key`).
pub fn apply_fingerprint_body(val: &mut Value, ids: &CodexFingerprintIds) {
    let Some(root) = val.as_object_mut() else {
        return;
    };

    let orig_body_session_id = root
        .get("client_metadata")
        .and_then(|v| v.as_object())
        .and_then(|m| m.get("session_id"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);

    let cm_entry = root
        .entry("client_metadata".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    if !cm_entry.is_object() {
        *cm_entry = Value::Object(Map::new());
    }
    if let Some(cm) = cm_entry.as_object_mut() {
        cm.insert(
            "x-codex-installation-id".into(),
            Value::String(ids.installation_id.clone()),
        );
        if matches!(
            ids.mode,
            CodexFingerprintMode::Session | CodexFingerprintMode::Full
        ) {
            if let Some(sid) = &ids.session_id {
                cm.insert("session_id".into(), Value::String(sid.clone()));
            }
            if let Some(tid) = &ids.thread_id {
                cm.insert("thread_id".into(), Value::String(tid.clone()));
            }
            if let Some(turn) = &ids.turn_id {
                cm.insert("turn_id".into(), Value::String(turn.clone()));
            }
            if let Some(win) = &ids.window_id {
                cm.insert("x-codex-window-id".into(), Value::String(win.clone()));
            }
        }
        if let Some(raw_tm) = cm
            .get("x-codex-turn-metadata")
            .and_then(|v| v.as_str())
            .map(ToString::to_string)
            && let Some(rebuilt) = rewrite_turn_metadata_json(&raw_tm, ids)
        {
            cm.insert("x-codex-turn-metadata".into(), Value::String(rebuilt));
        }
    }

    // Rewrite prompt_cache_key ONLY if it matched the original client_metadata.session_id
    if matches!(
        ids.mode,
        CodexFingerprintMode::Session | CodexFingerprintMode::Full
    ) && let (Some(orig_sid), Some(new_sid)) = (&orig_body_session_id, &ids.session_id)
        && root.get("prompt_cache_key").and_then(|v| v.as_str()) == Some(orig_sid.as_str())
    {
        root.insert("prompt_cache_key".into(), Value::String(new_sid.clone()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use apicloud_core::domain::AccountAuthType;
    use rust_decimal::Decimal;

    fn mk_oauth_account(id: i64, mode: &str, seed: &str) -> AccountSnapshot {
        AccountSnapshot {
            id,
            name: format!("acc-{id}"),
            auth_type: AccountAuthType::Oauth,
            status: "active".into(),
            error_message: None,
            credentials: serde_json::json!({ "chatgpt_user_id": format!("usr_{id}") }),
            extra: serde_json::json!({
                CODEX_FINGERPRINT_MODE_KEY: mode,
                CODEX_FINGERPRINT_SEED_KEY: seed,
            }),
            proxy_id: None,
            priority: 1,
            concurrency: 3,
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
            group_ids: vec![1],
        }
    }

    #[test]
    fn test_distinct_random_seeds_never_collide_across_accounts() {
        let a1 = mk_oauth_account(1, "device", &generate_fingerprint_seed());
        let a2 = mk_oauth_account(1, "device", &generate_fingerprint_seed());
        let hdrs = http::HeaderMap::new();
        let id1 = resolve_codex_fingerprint_ids(&a1, &hdrs, "off").unwrap();
        let id2 = resolve_codex_fingerprint_ids(&a2, &hdrs, "off").unwrap();
        assert_ne!(id1.installation_id, id2.installation_id);
        assert!(validate_canonical_uuid(&id1.installation_id).is_some());
    }

    #[test]
    fn test_session_mode_keeps_headers_body_and_turn_metadata_in_sync() {
        let seed = generate_fingerprint_seed();
        let acc = mk_oauth_account(7, "session", &seed);
        let mut inbound = http::HeaderMap::new();
        inbound.insert("session-id", "client-sess-abc".parse().unwrap());
        let ids = resolve_codex_fingerprint_ids(&acc, &inbound, "off").unwrap();

        let mut out_hdrs = vec![(
            "x-codex-turn-metadata".into(),
            r#"{"installation_id":"old","sandbox":"workspace-write"}"#.into(),
        )];
        apply_fingerprint_headers(&mut out_hdrs, &ids);

        let mut body = serde_json::json!({
            "model": "gpt-6.3-astra",
            "prompt_cache_key": "orig-body-sess",
            "client_metadata": {
                "session_id": "orig-body-sess",
                "x-codex-turn-metadata": r#"{"installation_id":"old","thread_source":"cli"}"#
            }
        });
        apply_fingerprint_body(&mut body, &ids);

        let hdr_install = out_hdrs
            .iter()
            .find(|(k, _)| k == "x-codex-installation-id")
            .unwrap()
            .1
            .clone();
        assert_eq!(hdr_install, ids.installation_id);
        assert_eq!(body["client_metadata"]["x-codex-installation-id"], ids.installation_id);
        assert_eq!(body["client_metadata"]["session_id"], ids.session_id.as_deref().unwrap());
        assert_eq!(body["prompt_cache_key"], ids.session_id.as_deref().unwrap());

        let hdr_tm: Value = serde_json::from_str(
            &out_hdrs
                .iter()
                .find(|(k, _)| k == "x-codex-turn-metadata")
                .unwrap()
                .1,
        )
        .unwrap();
        let body_tm: Value =
            serde_json::from_str(body["client_metadata"]["x-codex-turn-metadata"].as_str().unwrap())
                .unwrap();
        assert_eq!(hdr_tm["turn_id"], body_tm["turn_id"]);
        assert_eq!(hdr_tm["sandbox"], "workspace-write");
        assert_eq!(body_tm["thread_source"], "cli");
    }

    #[test]
    fn test_off_mode_is_explicit_opt_in() {
        let seed = generate_fingerprint_seed();
        let acc = mk_oauth_account(2, "off", &seed);
        let hdrs = http::HeaderMap::new();
        assert!(resolve_codex_fingerprint_ids(&acc, &hdrs, "session").is_none());
    }
}
