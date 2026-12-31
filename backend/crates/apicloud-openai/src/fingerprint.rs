use apicloud_core::domain::AccountSnapshot;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use tracing::warn;
use uuid::Uuid;

pub const CODEX_FINGERPRINT_MODE_KEY: &str = "codex_fingerprint_mode";
pub const CODEX_FINGERPRINT_SEED_KEY: &str = "codex_fingerprint_seed";
pub const CODEX_DEVICE_ID_KEY: &str = "codex_device_id";
pub const CODEX_OS_PROFILE_KEY: &str = "codex_os_profile";
pub const MAX_TURN_METADATA_BYTES: usize = 8096;

/// Pool of realistic mainstream Codex CLI OS/terminal User-Agent profile suffixes.
pub const CODEX_OS_PROFILE_POOL: &[&str] = &[
    "(Mac OS 15.3.0; arm64) Ghostty",
    "(Mac OS 15.2.0; arm64) iTerm.app",
    "(Mac OS 14.7.0; arm64) Apple_Terminal",
    "(Ubuntu 24.04; x86_64) xterm-256color",
    "(Ubuntu 22.04; x86_64) xterm-256color",
    "(Windows 11; x86_64) WindowsTerminal",
];

/// Deterministically select an OS profile from `CODEX_OS_PROFILE_POOL` for a given seed.
pub fn derive_os_profile_for_seed(seed: &str) -> &'static str {
    let digest = Sha256::digest(format!("apicloud:codex-os-profile:v1:{seed}").as_bytes());
    CODEX_OS_PROFILE_POOL[(digest[0] as usize) % CODEX_OS_PROFILE_POOL.len()]
}

/// Validate `extra.codex_os_profile` as a safe ASCII printable header suffix without CRLF/NUL/control chars.
pub fn validate_safe_os_profile(raw: &str) -> Option<String> {
    if raw.bytes().any(|b| matches!(b, b'\r' | b'\n' | 0)) {
        return None;
    }
    let trimmed = raw.trim();
    if !(8..=128).contains(&trimmed.len()) {
        return None;
    }
    if !trimmed.starts_with('(') || !trimmed.contains(')') {
        return None;
    }
    if !trimmed.bytes().all(|b| (0x20..=0x7e).contains(&b)) {
        return None;
    }
    Some(trimmed.to_string())
}

/// Resolve an account's explicitly persisted `codex_os_profile`.
/// Returns `None` when absent/invalid so existing accounts never suffer fingerprint mutation.
pub fn resolve_account_os_profile(account: &AccountSnapshot) -> Option<String> {
    account
        .extra
        .get(CODEX_OS_PROFILE_KEY)
        .and_then(|v| v.as_str())
        .and_then(validate_safe_os_profile)
}

/// Ensure `extra` contains a derived `codex_os_profile` when a canonical `codex_fingerprint_seed` is present.
/// Preserves (and normalizes) any existing valid profile and returns `None`; otherwise derives and writes
/// one from the seed and returns `Some(profile)`. Returns `None` when no valid seed exists.
pub fn ensure_os_profile_in_extra(extra: &mut Map<String, Value>) -> Option<String> {
    if let Some(existing) = extra
        .get(CODEX_OS_PROFILE_KEY)
        .and_then(|v| v.as_str())
        .and_then(validate_safe_os_profile)
    {
        extra.insert(CODEX_OS_PROFILE_KEY.into(), Value::String(existing));
        return None;
    }
    let seed = extra
        .get(CODEX_FINGERPRINT_SEED_KEY)
        .and_then(|v| v.as_str())
        .and_then(validate_canonical_uuid)?;
    let profile = derive_os_profile_for_seed(&seed).to_string();
    extra.insert(CODEX_OS_PROFILE_KEY.into(), Value::String(profile.clone()));
    Some(profile)
}

/// Controls outbound Codex OAuth device/session fingerprint convergence strength.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodexFingerprintMode {
    Off,
    Device,
    Session,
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

/// Validate `extra.codex_device_id` as a safe ASCII HTTP header value without CR/LF/control chars (R2-232).
pub fn validate_safe_device_id(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 128 {
        return None;
    }
    if !trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'))
    {
        return None;
    }
    Some(trimmed.to_string())
}

/// Ensure `extra` contains a persistent random `codex_fingerprint_seed` whenever a non-`off` mode is active.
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
    extra.insert(
        CODEX_FINGERPRINT_SEED_KEY.into(),
        Value::String(seed.clone()),
    );
    Some(seed)
}

/// Persist the deterministic legacy fallback UUID seed into `extra.codex_fingerprint_seed` for existing
/// OAuth accounts that already have `chatgpt_user_id` / `chatgpt_account_id` but lack an explicit seed (BE-23).
///
/// Guarantees zero device-fingerprint mutation when backfilling live accounts. Returns `true` if `extra`
/// was modified (a seed was written or normalized), `false` otherwise. Newly onboarded accounts should
/// continue using `ensure_seed_in_extra` to generate fresh random UUIDv4 seeds.
pub fn ensure_legacy_stable_seed_in_extra(
    extra: &mut Value,
    user_id: Option<&str>,
    account_id: Option<&str>,
) -> bool {
    if extra.is_null() {
        *extra = Value::Object(Map::new());
    }
    let Some(obj) = extra.as_object_mut() else {
        return false;
    };
    if let Some(raw_existing) = obj
        .get(CODEX_FINGERPRINT_SEED_KEY)
        .and_then(|v| v.as_str())
        && let Some(canonical) = validate_canonical_uuid(raw_existing)
    {
        if raw_existing != canonical {
            obj.insert(CODEX_FINGERPRINT_SEED_KEY.into(), Value::String(canonical));
            return true;
        }
        return false;
    }

    let uid = user_id.map(str::trim).unwrap_or("");
    let aid = account_id.map(str::trim).unwrap_or("");
    if uid.is_empty() && aid.is_empty() {
        return false;
    }
    let legacy_seed = derive_stable_uuid_v4(&format!("apicloud:codex-fallback-seed:v1:{uid}:{aid}"));
    obj.insert(
        CODEX_FINGERPRINT_SEED_KEY.into(),
        Value::String(legacy_seed),
    );
    true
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

fn derive_stable_uuid_v4(input: &str) -> String {
    let digest = Sha256::digest(input.as_bytes());
    let mut b = [0u8; 16];
    b.copy_from_slice(&digest[..16]);
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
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

/// Resolve converged Codex identity graph once per attempt and share across BOTH headers and body.
pub fn resolve_codex_fingerprint_ids(
    account: &AccountSnapshot,
    client_headers: &http::HeaderMap,
    global_default_mode: &str,
) -> Option<CodexFingerprintIds> {
    let mode = effective_fingerprint_mode(account, global_default_mode);
    if mode == CodexFingerprintMode::Off {
        return None;
    }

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

    // R2-232: Strictly validate codex_device_id so malformed values never break outbound HTTP header construction.
    let installation_id = account
        .extra
        .get(CODEX_DEVICE_ID_KEY)
        .and_then(|v| v.as_str())
        .and_then(validate_safe_device_id)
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
    headers.retain(|(k, _)| !k.eq_ignore_ascii_case(name));
    headers.push((name.to_string(), value));
}

fn build_compact_turn_metadata(ids: &CodexFingerprintIds) -> Map<String, Value> {
    let mut compact = Map::new();
    compact.insert(
        "installation_id".into(),
        Value::String(ids.installation_id.clone()),
    );
    if matches!(
        ids.mode,
        CodexFingerprintMode::Session | CodexFingerprintMode::Full
    ) {
        if let Some(sid) = &ids.session_id {
            compact.insert("session_id".into(), Value::String(sid.clone()));
        }
        if let Some(tid) = &ids.thread_id {
            compact.insert("thread_id".into(), Value::String(tid.clone()));
        }
        if let Some(turn) = &ids.turn_id {
            compact.insert("turn_id".into(), Value::String(turn.clone()));
        }
        if let Some(win) = &ids.window_id {
            compact.insert("window_id".into(), Value::String(win.clone()));
        }
        compact.insert(
            "turn_started_at_unix_ms".into(),
            Value::from(ids.turn_started_at_unix_ms),
        );
    }
    compact
}

fn rewrite_turn_metadata_json(raw: &str, ids: &CodexFingerprintIds) -> Option<String> {
    let mut obj = serde_json::from_str::<Value>(raw)
        .ok()
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();

    // Strip local environment & cross-member identifying fields in ALL convergence modes.
    for key in [
        "workspaces",
        "sandbox",
        "sandbox_mode",
        "auto_review_enabled",
        "analytics_enabled",
        "tool_namespaces_info",
    ] {
        obj.remove(key);
    }

    if matches!(
        ids.mode,
        CodexFingerprintMode::Session | CodexFingerprintMode::Full
    ) {
        // Strict allowlist in Session / Full mode.
        obj.retain(|k, _| {
            matches!(
                k.as_str(),
                "installation_id"
                    | "session_id"
                    | "thread_id"
                    | "turn_id"
                    | "window_id"
                    | "window_number"
                    | "request_kind"
                    | "turn_started_at_unix_ms"
                    | "compaction"
            )
        });
    }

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

    let serialized = serde_json::to_string(&Value::Object(obj)).ok()?;
    if serialized.len() <= MAX_TURN_METADATA_BYTES {
        return Some(serialized);
    }
    serde_json::to_string(&Value::Object(build_compact_turn_metadata(ids))).ok()
}

/// Apply converged Codex identity fields to outbound HTTP / WebSocket headers (R2-062, R2-232).
pub fn apply_fingerprint_headers(headers: &mut Vec<(String, String)>, ids: &CodexFingerprintIds) {
    // Strip heterogeneous / contradictory tracing & attestation headers in all convergence modes.
    headers.retain(|(k, _)| {
        !k.eq_ignore_ascii_case("x-oai-attestation")
            && !k.eq_ignore_ascii_case("traceparent")
            && !k.eq_ignore_ascii_case("tracestate")
            && !k.eq_ignore_ascii_case("x-responsesapi-include-timing-metrics")
    });

    set_header_pair(
        headers,
        "x-codex-installation-id",
        ids.installation_id.clone(),
    );

    if matches!(
        ids.mode,
        CodexFingerprintMode::Session | CodexFingerprintMode::Full
    ) {
        headers.retain(|(k, _)| !k.eq_ignore_ascii_case("x-codex-parent-thread-id"));
        if let Some(win) = &ids.window_id {
            set_header_pair(headers, "x-codex-window-id", win.clone());
        }
        if let Some(tid) = &ids.thread_id {
            set_header_pair(headers, "x-client-request-id", tid.clone());
            set_header_pair(headers, "thread-id", tid.clone());
        }
        if let Some(sid) = &ids.session_id {
            // R2-232: Converge canonical `session_id` cleanly; only keep `session-id` if client sent it,
            // and converge `conversation_id` when present (R2-062).
            let had_hyphen = headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("session-id"));
            set_header_pair(headers, "session_id", sid.clone());
            if had_hyphen {
                set_header_pair(headers, "session-id", sid.clone());
            }
            if headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("conversation_id"))
            {
                set_header_pair(headers, "conversation_id", sid.clone());
            }
        }
    }

    // R2-232: Rewrite ALL occurrences of `x-codex-turn-metadata` (and deduplicate to one).
    let mut last_rebuilt: Option<String> = None;
    for (k, v) in headers.iter() {
        if k.eq_ignore_ascii_case("x-codex-turn-metadata")
            && let Some(rebuilt) = rewrite_turn_metadata_json(v, ids)
        {
            last_rebuilt = Some(rebuilt);
        }
    }
    if let Some(rebuilt) = last_rebuilt {
        set_header_pair(headers, "x-codex-turn-metadata", rebuilt);
    }
}

/// Apply converged Codex identity fields to outbound JSON request body (`client_metadata` +
/// embedded `x-codex-turn-metadata` + converged `prompt_cache_key`) (R2-062, R2-236).
pub fn apply_fingerprint_body(val: &mut Value, ids: &CodexFingerprintIds) {
    let Some(root) = val.as_object_mut() else {
        return;
    };

    let cm_entry = root
        .entry("client_metadata".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    if !cm_entry.is_object() {
        *cm_entry = Value::Object(Map::new());
    }
    if let Some(cm) = cm_entry.as_object_mut() {
        if matches!(
            ids.mode,
            CodexFingerprintMode::Session | CodexFingerprintMode::Full
        ) {
            cm.retain(|k, _| {
                matches!(
                    k.as_str(),
                    "x-codex-installation-id"
                        | "originator"
                        | "session_id"
                        | "thread_id"
                        | "turn_id"
                        | "x-codex-window-id"
                        | "x-codex-turn-metadata"
                        | "x-openai-subagent"
                        | "x-codex-turn-state"
                        | "x-codex-ws-stream-request-start-ms"
                        | "ws_request_header_x_openai_internal_codex_responses_lite"
                )
            });
        }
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

    // R2-062: In Session/Full convergence mode, strip geo-identifying `request_country` and
    // always converge `prompt_cache_key` to the account-scoped session/thread identity so
    // member-specific sticky hashes do not leak upstream.
    if matches!(
        ids.mode,
        CodexFingerprintMode::Session | CodexFingerprintMode::Full
    ) {
        root.remove("request_country");
        if let Some(new_key) = ids.session_id.as_ref() {
            root.insert("prompt_cache_key".into(), Value::String(new_key.clone()));
        }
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
            credential_error: None,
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
    fn test_malformed_device_id_falls_back_to_safe_uuid() {
        let mut acc = mk_oauth_account(3, "device", &generate_fingerprint_seed());
        acc.extra["codex_device_id"] = Value::String("bad\r\nX-Injected: 1".into());
        let ids = resolve_codex_fingerprint_ids(&acc, &http::HeaderMap::new(), "off").unwrap();
        assert!(validate_canonical_uuid(&ids.installation_id).is_some());
    }

    #[test]
    fn test_session_mode_keeps_headers_body_and_turn_metadata_in_sync() {
        let seed = generate_fingerprint_seed();
        let acc = mk_oauth_account(7, "session", &seed);
        let mut inbound = http::HeaderMap::new();
        inbound.insert("session-id", "client-sess-abc".parse().unwrap());
        let ids = resolve_codex_fingerprint_ids(&acc, &inbound, "off").unwrap();

        let mut out_hdrs = vec![
            ("conversation_id".into(), "member-conv-1".into()),
            (
                "x-codex-turn-metadata".into(),
                r#"{"installation_id":"old","sandbox":"workspace-write"}"#.into(),
            ),
        ];
        apply_fingerprint_headers(&mut out_hdrs, &ids);

        let mut body = serde_json::json!({
            "model": "gpt-6.3-astra",
            "prompt_cache_key": "member-sticky-hash",
            "client_metadata": {
                "session_id": "orig-body-sess",
                "x-codex-turn-metadata": r#"{"installation_id":"old","thread_source":"cli"}"#
            }
        });
        apply_fingerprint_body(&mut body, &ids);

        let hdr_conv = out_hdrs
            .iter()
            .find(|(k, _)| k == "conversation_id")
            .unwrap()
            .1
            .clone();
        assert_eq!(hdr_conv, ids.session_id.as_deref().unwrap());
        assert_eq!(body["prompt_cache_key"], ids.session_id.as_deref().unwrap());
    }

    #[test]
    fn test_off_mode_is_explicit_opt_in() {
        let seed = generate_fingerprint_seed();
        let acc = mk_oauth_account(2, "off", &seed);
        let hdrs = http::HeaderMap::new();
        assert!(resolve_codex_fingerprint_ids(&acc, &hdrs, "session").is_none());
    }

    #[test]
    fn test_ensure_legacy_stable_seed_preserves_exact_device_fingerprint_be23() {
        let mut client_hdrs = http::HeaderMap::new();
        client_hdrs.insert("session-id", "client-sess-legacy".parse().unwrap());

        for mode in ["device", "session", "full"] {
            let mut legacy_acc = AccountSnapshot {
                id: 2,
                name: "legacy-oauth".into(),
                auth_type: AccountAuthType::Oauth,
                status: "active".into(),
                error_message: None,
                credentials: serde_json::json!({
                    "chatgpt_user_id": "user-legacy-001",
                    "chatgpt_account_id": "acct-legacy-002",
                }),
                extra: serde_json::json!({
                    CODEX_FINGERPRINT_MODE_KEY: mode,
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
                credential_error: None,
            };

            let before = resolve_codex_fingerprint_ids(&legacy_acc, &client_hdrs, "off").unwrap();
            let changed = ensure_legacy_stable_seed_in_extra(
                &mut legacy_acc.extra,
                Some("user-legacy-001"),
                Some("acct-legacy-002"),
            );
            assert!(changed, "must write legacy seed for mode={mode}");
            let persisted = legacy_acc
                .extra
                .get(CODEX_FINGERPRINT_SEED_KEY)
                .and_then(|v| v.as_str())
                .unwrap();
            assert!(validate_canonical_uuid(persisted).is_some());

            // Calling again is a no-op
            assert!(!ensure_legacy_stable_seed_in_extra(
                &mut legacy_acc.extra,
                Some("user-legacy-001"),
                Some("acct-legacy-002"),
            ));

            // Resolved device/session/thread/window fingerprint MUST be 100% identical before & after
            let after = resolve_codex_fingerprint_ids(&legacy_acc, &client_hdrs, "off").unwrap();
            assert_eq!(before.installation_id, after.installation_id);
            assert_eq!(before.session_id, after.session_id);
            assert_eq!(before.thread_id, after.thread_id);
            assert_eq!(before.window_id, after.window_id);
        }

        // Preserves existing random UUIDv4 seed without overwriting
        let existing_random = generate_fingerprint_seed();
        let mut with_seed = serde_json::json!({ CODEX_FINGERPRINT_SEED_KEY: existing_random });
        assert!(!ensure_legacy_stable_seed_in_extra(
            &mut with_seed,
            Some("user-legacy-001"),
            Some("acct-legacy-002"),
        ));
        assert_eq!(with_seed[CODEX_FINGERPRINT_SEED_KEY], existing_random);

        // Trims surrounding whitespace on existing canonical seed and reports changed=true
        let mut padded_seed =
            serde_json::json!({ CODEX_FINGERPRINT_SEED_KEY: format!("  {existing_random}  ") });
        assert!(ensure_legacy_stable_seed_in_extra(
            &mut padded_seed,
            Some("user-legacy-001"),
            None,
        ));
        assert_eq!(padded_seed[CODEX_FINGERPRINT_SEED_KEY], existing_random);

        // Missing both user_id and account_id -> does not invent a random seed
        let mut no_ids = serde_json::json!({});
        assert!(!ensure_legacy_stable_seed_in_extra(
            &mut no_ids,
            Some("   "),
            None,
        ));
        assert!(no_ids.get(CODEX_FINGERPRINT_SEED_KEY).is_none());

        // Null extra is upgraded to object; non-object extra safely returns false
        let mut null_extra = Value::Null;
        assert!(ensure_legacy_stable_seed_in_extra(
            &mut null_extra,
            None,
            Some("acct-only"),
        ));
        assert!(null_extra.get(CODEX_FINGERPRINT_SEED_KEY).is_some());

        let mut bad_extra = serde_json::json!(["not-an-object"]);
        assert!(!ensure_legacy_stable_seed_in_extra(
            &mut bad_extra,
            Some("u"),
            Some("a"),
        ));
    }

    #[test]
    fn test_os_profile_derivation_validation_and_persistence() {
        assert_eq!(CODEX_OS_PROFILE_POOL.len(), 6);
        let seed = generate_fingerprint_seed();
        let p1 = derive_os_profile_for_seed(&seed);
        let p2 = derive_os_profile_for_seed(&seed);
        assert_eq!(p1, p2);
        assert!(CODEX_OS_PROFILE_POOL.contains(&p1));
        assert!(validate_safe_os_profile(p1).is_some());

        // Validation accepts safe ASCII profiles and rejects unsafe/malformed values
        assert_eq!(
            validate_safe_os_profile("  (Mac OS 15.3.0; arm64) Ghostty  "),
            Some("(Mac OS 15.3.0; arm64) Ghostty".into())
        );
        for bad in [
            "",
            "(short)",
            "Ubuntu 22.04; x86_64) xterm",
            "(Ubuntu 22.04; x86_64 xterm",
            "(Mac OS 15.3.0; arm64) Ghostty\r\nX-Inject: 1",
            "(Mac OS 15.3.0; arm64) Ghostty\0",
            "(Mac OS 15.3.0; arm64) 中文终端",
        ] {
            assert_eq!(validate_safe_os_profile(bad), None, "must reject {bad:?}");
        }
        assert!(validate_safe_os_profile(&format!("({})", "a".repeat(127))).is_none());

        // resolve_account_os_profile returns None when missing (zero mutation for existing accounts)
        let mut acc = mk_oauth_account(11, "device", &seed);
        assert_eq!(resolve_account_os_profile(&acc), None);
        acc.extra[CODEX_OS_PROFILE_KEY] = Value::String(p1.into());
        assert_eq!(resolve_account_os_profile(&acc).as_deref(), Some(p1));
        acc.extra[CODEX_OS_PROFILE_KEY] = Value::String("bad\r\nprofile".into());
        assert_eq!(resolve_account_os_profile(&acc), None);

        // ensure_os_profile_in_extra skips without valid seed, writes with seed, normalizes existing
        let mut no_seed = Map::new();
        assert!(ensure_os_profile_in_extra(&mut no_seed).is_none());
        assert!(!no_seed.contains_key(CODEX_OS_PROFILE_KEY));

        let mut with_seed = Map::new();
        with_seed.insert(CODEX_FINGERPRINT_SEED_KEY.into(), Value::String(seed.clone()));
        let written = ensure_os_profile_in_extra(&mut with_seed).expect("must derive profile");
        assert_eq!(written, p1);
        assert_eq!(with_seed[CODEX_OS_PROFILE_KEY], p1);
        assert!(ensure_os_profile_in_extra(&mut with_seed).is_none());

        let mut padded = Map::new();
        padded.insert(CODEX_FINGERPRINT_SEED_KEY.into(), Value::String(seed));
        padded.insert(
            CODEX_OS_PROFILE_KEY.into(),
            Value::String("  (Windows 11; x86_64) WindowsTerminal  ".into()),
        );
        assert!(ensure_os_profile_in_extra(&mut padded).is_none());
        assert_eq!(
            padded[CODEX_OS_PROFILE_KEY],
            "(Windows 11; x86_64) WindowsTerminal"
        );
    }

    #[test]
    fn test_headers_turn_metadata_sanitization_size_cap_and_client_metadata_allowlist() {
        let seed = generate_fingerprint_seed();
        let hdrs = http::HeaderMap::new();

        // Device mode: strips tracing/attestation headers & sensitive turn_metadata keys, keeps other keys
        let dev_acc = mk_oauth_account(21, "device", &seed);
        let dev_ids = resolve_codex_fingerprint_ids(&dev_acc, &hdrs, "off").unwrap();
        let mut dev_hdrs = vec![
            ("x-oai-attestation".into(), "att-1".into()),
            ("TraceParent".into(), "00-abc".into()),
            ("tracestate".into(), "vendor=1".into()),
            ("x-responsesapi-include-timing-metrics".into(), "true".into()),
            ("x-codex-parent-thread-id".into(), "parent-1".into()),
            (
                "x-codex-turn-metadata".into(),
                r#"{"workspaces":{"/secret/path":{}},"sandbox":"danger","sandbox_mode":"full","auto_review_enabled":true,"analytics_enabled":false,"tool_namespaces_info":["x"],"request_kind":"user","custom_dev_key":"ok"}"#.into(),
            ),
        ];
        apply_fingerprint_headers(&mut dev_hdrs, &dev_ids);
        for stripped in [
            "x-oai-attestation",
            "traceparent",
            "tracestate",
            "x-responsesapi-include-timing-metrics",
        ] {
            assert!(
                !dev_hdrs.iter().any(|(k, _)| k.eq_ignore_ascii_case(stripped)),
                "must strip {stripped} in device mode"
            );
        }
        assert!(
            dev_hdrs
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("x-codex-parent-thread-id"))
        );
        let dev_tm: Value = serde_json::from_str(
            &dev_hdrs
                .iter()
                .find(|(k, _)| k == "x-codex-turn-metadata")
                .unwrap()
                .1,
        )
        .unwrap();
        for removed in [
            "workspaces",
            "sandbox",
            "sandbox_mode",
            "auto_review_enabled",
            "analytics_enabled",
            "tool_namespaces_info",
        ] {
            assert!(dev_tm.get(removed).is_none(), "must remove {removed}");
        }
        assert_eq!(dev_tm["request_kind"], "user");
        assert_eq!(dev_tm["custom_dev_key"], "ok");

        // Device mode body also sanitizes embedded turn_metadata
        let mut dev_body = serde_json::json!({
            "client_metadata": {
                "x-codex-turn-metadata": r#"{"workspaces":{"/tmp/repo":{}},"sandbox":"off","keep_me":1}"#,
                "extra_dev_key": "keep"
            }
        });
        apply_fingerprint_body(&mut dev_body, &dev_ids);
        let dev_body_tm: Value = serde_json::from_str(
            dev_body["client_metadata"]["x-codex-turn-metadata"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert!(dev_body_tm.get("workspaces").is_none());
        assert!(dev_body_tm.get("sandbox").is_none());
        assert_eq!(dev_body_tm["keep_me"], 1);
        assert_eq!(dev_body["client_metadata"]["extra_dev_key"], "keep");

        // Session / Full mode: also strips x-codex-parent-thread-id, enforces strict turn_metadata & client_metadata allowlists
        let full_acc = mk_oauth_account(22, "full", &seed);
        let full_ids = resolve_codex_fingerprint_ids(&full_acc, &hdrs, "off").unwrap();
        let mut full_hdrs = vec![
            ("x-oai-attestation".into(), "att".into()),
            ("x-codex-parent-thread-id".into(), "parent-x".into()),
            (
                "x-codex-turn-metadata".into(),
                r#"{"installation_id":"old","window_number":2,"request_kind":"turn","compaction":{"enabled":true},"workspaces":{"/a":{}},"unknown_key":"drop"}"#.into(),
            ),
        ];
        apply_fingerprint_headers(&mut full_hdrs, &full_ids);
        assert!(
            !full_hdrs
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("x-codex-parent-thread-id"))
        );
        let full_tm: Value = serde_json::from_str(
            &full_hdrs
                .iter()
                .find(|(k, _)| k == "x-codex-turn-metadata")
                .unwrap()
                .1,
        )
        .unwrap();
        assert_eq!(full_tm["window_number"], 2);
        assert_eq!(full_tm["request_kind"], "turn");
        assert_eq!(full_tm["compaction"]["enabled"], true);
        assert!(full_tm.get("workspaces").is_none());
        assert!(full_tm.get("unknown_key").is_none());

        // Oversized turn_metadata (> 8096B) falls back to compact core identity JSON
        let huge = serde_json::json!({
            "request_kind": "x".repeat(MAX_TURN_METADATA_BYTES + 100),
            "compaction": true
        })
        .to_string();
        let compact = rewrite_turn_metadata_json(&huge, &full_ids).unwrap();
        assert!(compact.len() <= MAX_TURN_METADATA_BYTES);
        let compact_val: Value = serde_json::from_str(&compact).unwrap();
        assert_eq!(compact_val["installation_id"], full_ids.installation_id);
        assert_eq!(
            compact_val["session_id"],
            full_ids.session_id.as_deref().unwrap()
        );
        assert_eq!(
            compact_val["thread_id"],
            full_ids.thread_id.as_deref().unwrap()
        );
        assert_eq!(compact_val["turn_id"], full_ids.turn_id.as_deref().unwrap());
        assert_eq!(
            compact_val["window_id"],
            full_ids.window_id.as_deref().unwrap()
        );
        assert_eq!(
            compact_val["turn_started_at_unix_ms"],
            full_ids.turn_started_at_unix_ms
        );
        assert!(compact_val.get("request_kind").is_none());
        assert!(compact_val.get("compaction").is_none());

        // client_metadata strict allowlist in Full mode
        let mut full_body = serde_json::json!({
            "client_metadata": {
                "originator": "codex_cli_rs",
                "x-openai-subagent": "sub",
                "x-codex-turn-state": "st",
                "x-codex-ws-stream-request-start-ms": "123",
                "ws_request_header_x_openai_internal_codex_responses_lite": "1",
                "x-codex-parent-thread-id": "drop-parent",
                "parent_turn_id": "drop-pt",
                "root_turn_id": "drop-rt",
                "unknown_custom": "drop-unknown"
            }
        });
        apply_fingerprint_body(&mut full_body, &full_ids);
        let cm = full_body["client_metadata"].as_object().unwrap();
        for kept in [
            "originator",
            "x-openai-subagent",
            "x-codex-turn-state",
            "x-codex-ws-stream-request-start-ms",
            "ws_request_header_x_openai_internal_codex_responses_lite",
            "x-codex-installation-id",
            "session_id",
            "thread_id",
            "turn_id",
            "x-codex-window-id",
        ] {
            assert!(cm.contains_key(kept), "must keep allowlisted key {kept}");
        }
        for dropped in [
            "x-codex-parent-thread-id",
            "parent_turn_id",
            "root_turn_id",
            "unknown_custom",
        ] {
            assert!(!cm.contains_key(dropped), "must drop key {dropped}");
        }
    }
}

#[cfg(test)]
#[path = "tests/fingerprint_tests.rs"]
mod exhaustive_tests;
