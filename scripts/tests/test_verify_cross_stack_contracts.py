#!/usr/bin/env python3
"""Unit tests (positive & negative regression guards) for scripts/verify-cross-stack-contracts.py.

Stdlib-only, fast (< 300ms), zero mutations to real workspace files.
"""

from __future__ import annotations

import importlib.util
import tempfile
import unittest
from pathlib import Path
from typing import Dict

REPO_ROOT = Path(__file__).resolve().parent.parent.parent
SCRIPT_PATH = REPO_ROOT / "scripts" / "verify-cross-stack-contracts.py"


def _load_verifier_module():
    spec = importlib.util.spec_from_file_location("verify_cross_stack_contracts", SCRIPT_PATH)
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


MOD = _load_verifier_module()


class _TempRepoMixin(unittest.TestCase):
    _cls_tmpdir: tempfile.TemporaryDirectory[str]
    _cls_root: Path

    @classmethod
    def setUpClass(cls) -> None:
        super().setUpClass()
        cls._cls_tmpdir = tempfile.TemporaryDirectory(prefix="apicloud_contract_test_")
        cls._cls_root = Path(cls._cls_tmpdir.name).resolve()

    @classmethod
    def tearDownClass(cls) -> None:
        cls._cls_tmpdir.cleanup()
        super().tearDownClass()

    def setUp(self) -> None:
        super().setUp()
        self.tmp_root = self._cls_root / self._testMethodName
        self.tmp_root.mkdir(parents=True, exist_ok=True)
        self._orig_root = MOD.ROOT
        MOD.ROOT = self.tmp_root
        self.addCleanup(self._restore_root)

    def _restore_root(self) -> None:
        MOD.ROOT = self._orig_root

    def write(self, rel_path: str, content: str) -> Path:
        full = self.tmp_root / rel_path
        full.parent.mkdir(parents=True, exist_ok=True)
        full.write_text(content, encoding="utf-8")
        return full

    def write_files(self, mapping: Dict[str, str]) -> None:
        for rel, body in mapping.items():
            self.write(rel, body)


# ---------------------------------------------------------------------------
# Minimal clean fixtures per contract family
# ---------------------------------------------------------------------------

def _c1_base_files() -> Dict[str, str]:
    return {
        "backend/crates/apicloud-server/src/auth.rs": """
            pub fn check_auth() -> Result<(), AppError> {
                if false { return Err(AppError::unauthorized("AUTH_REQUIRED", "need auth")); }
                if false { return Err(AppError::forbidden("USER_DISABLED", "disabled")); }
                if false { return Err(AppError::forbidden("ADMIN_INACTIVE", "inactive")); }
                if false { return Err(AppError::forbidden("TEAM_DISABLED", "team disabled")); }
                if false { return Err(AppError::forbidden("ADMIN_REQUIRED", "admin")); }
                if false { return Err(AppError::forbidden("TEAM_LEAD_REQUIRED", "tl")); }
                if false { return Err(AppError::forbidden("TEAM_ACCESS_DENIED", "denied")); }
                if false { return Err(AppError::forbidden("TEAM_REQUIRED", "team req")); }
                Ok(())
            }
        """,
        "backend/crates/apicloud-server/src/http_error.rs": """
            impl FromRequest for AppJson {
                async fn from_request() -> Result<(), AppError> {
                    let (code, msg) = match rej {
                        JsonRejection::Missing => ("INVALID_CONTENT_TYPE", "ct"),
                        _ => ("INVALID_JSON", "bad json"),
                    };
                    Err(AppError::bad_request(code, msg))
                }
            }
        """,
        "backend/crates/apicloud-server/src/routes/admin_routes.rs": """
            fn map_pg_unique_or_db(e: i32, conflict_code: &str, conflict_msg: &str) -> AppError {
                AppError::conflict(conflict_code, conflict_msg)
            }
            fn validate_text_field(field: &str, raw: &str, min_c: usize, max_c: usize, err_code: &str) -> Result<(), AppError> {
                Err(AppError::bad_request(err_code, "invalid"))
            }
            pub fn create_team() -> Result<(), AppError> {
                validate_text_field("name", "a", 1, 100, "INVALID_TEAM_NAME")?;
                let _ = map_pg_unique_or_db(1, "TEAM_ALREADY_EXISTS", "dup");
                Ok(())
            }
        """,
        "backend/crates/apicloud-server/src/routes/gateway_routes.rs": """
            pub fn data_plane_only() -> AppError {
                AppError::bad_request("GATEWAY_ONLY_ERR", "not in web ui")
            }
        """,
        "frontend/src/api/client.ts": """
            export const SESSION_INVALID_401_CODES = new Set(['AUTH_REQUIRED']);
            export const PERMISSION_CHANGED_403_CODES = new Set([
              'ADMIN_REQUIRED',
              'TEAM_LEAD_REQUIRED',
              'TEAM_ACCESS_DENIED',
              'TEAM_REQUIRED',
              'TEAM_DISABLED',
            ]);
            function isSessionInvalidStatusCode(status: number, code: string): boolean {
              return (status === 401 && SESSION_INVALID_401_CODES.has(code)) ||
                (status === 403 && (code === 'USER_DISABLED' || code === 'ADMIN_INACTIVE'));
            }
            export const ERROR_CODE_ZH: Record<string, string> = {
              AUTH_REQUIRED: '需要登录',
              USER_DISABLED: '已停用',
              ADMIN_INACTIVE: '管理员未激活',
              TEAM_DISABLED: '团队已停用',
              ADMIN_REQUIRED: '需要管理员',
              TEAM_LEAD_REQUIRED: '需要 TL',
              TEAM_ACCESS_DENIED: '无权限',
              TEAM_REQUIRED: '需要团队',
              INVALID_CONTENT_TYPE: '头错误',
              INVALID_JSON: 'JSON 错误',
              INVALID_TEAM_NAME: '团队名错误',
              TEAM_ALREADY_EXISTS: '团队已存在',
              INVALID_RESPONSE_FORMAT: '响应格式错误',
            };
        """,
    }


def _c2_base_files() -> Dict[str, str]:
    return {
        "backend/crates/apicloud-server/src/lib.rs": """
            pub fn build_router() {
                let _ = Router::new()
                    .route("/health", get(health_handler))
                    .route("/api/v1/admin/errors", get(admin_routes::list_admin_errors))
                    .route("/api/v1/admin/accounts", get(admin_routes::list_accounts).post(admin_routes::create_account))
                    .route("/api/v1/me/errors", get(member_routes::list_member_errors));
            }
        """,
        "backend/crates/apicloud-server/src/routes/admin_routes.rs": """
            pub struct AdminErrorsQuery {
                pub page: i64,
                pub page_size: i64,
                pub range: Option<String>,
                pub count_in_sla: Option<bool>,
                pub has_account: Option<bool>,
                pub error_category: Option<String>,
            }
            pub struct ListAccountsQuery {
                pub include_local_90d: bool,
            }
            pub async fn list_admin_errors(AppQuery(q): AppQuery<AdminErrorsQuery>) {
                let _ = (q.page, q.page_size, q.range, q.count_in_sla, q.has_account, q.error_category);
            }
            pub async fn list_accounts(AppQuery(q): AppQuery<ListAccountsQuery>) {
                let _ = q.include_local_90d;
            }
            pub async fn create_account() {}
        """,
        "backend/crates/apicloud-server/src/routes/member_routes.rs": """
            pub struct PageQuery {
                pub page: i64,
                pub page_size: i64,
                pub range: Option<String>,
                pub stream: Option<bool>,
            }
            pub async fn list_member_errors(AppQuery(q): AppQuery<PageQuery>) {
                let _ = (q.page, q.page_size, q.range);
            }
        """,
        "frontend/src/pages/AdminErrorsPage.tsx": """
            export function Page() {
              const buildErrParams = () => {
                const p = new URLSearchParams();
                p.set('page', '1');
                p.set('page_size', '30');
                p.set('count_in_sla', 'true');
                p.set('has_account', 'true');
                return p.toString();
              };
              void apiFetch(`/api/v1/admin/errors?${buildErrParams()}`);
              void apiFetch('/api/v1/admin/accounts?include_local_90d=true');
              void apiFetch('/api/v1/me/errors?page=1&page_size=20&range=7d');
            }
        """,
        "frontend/vite.config.ts": """
            export default {
              server: {
                proxy: {
                  '/api': 'http://127.0.0.1:8080',
                  '/health': 'http://127.0.0.1:8080',
                },
              },
            };
        """,
    }


def _c5_base_files() -> Dict[str, str]:
    return {
        "backend/crates/apicloud-core/src/config.rs": """
            pub struct RuntimeSettings {
                pub scheduler: SchedulerSettings,
                pub codex_client: CodexClientPolicy,
                pub cooldowns: TransportCooldownSettings,
                pub curated_monitor_models: Vec<String>,
                pub public_status_enabled: bool,
                pub log_level: String,
            }
            pub struct SchedulerSettings {
                pub weighted_enabled: bool,
                pub weight_priority: f64,
                pub weight_load: f64,
                pub lb_top_k: usize,
            }
            pub struct CodexClientPolicy {
                pub canonical_client_version: String,
                pub first_output_timeout_seconds: u64,
                pub high_reasoning_first_output_timeout_seconds: u64,
                pub ws_ingress_max_conns_multiplier: u32,
            }
            impl Default for CodexClientPolicy {
                fn default() -> Self {
                    Self {
                        canonical_client_version: "0.180.0".into(),
                        first_output_timeout_seconds: 45,
                        high_reasoning_first_output_timeout_seconds: 120,
                        ws_ingress_max_conns_multiplier: 4,
                    }
                }
            }
            pub struct TransportCooldownSettings {
                pub rate_limit_429_default_seconds: u64,
                pub reachability_cooldown_seconds: u64,
            }
            impl Default for RuntimeSettings {
                fn default() -> Self {
                    Self {
                        curated_monitor_models: vec![
                            "gpt-6.3-astra".into(),
                            "gpt-6.2-sol".into(),
                        ],
                    }
                }
            }
            impl RuntimeSettings {
                pub fn sanitize_clamped(&mut self) {
                    let clamp_weight = |w: f64| w.clamp(0.0, 100.0);
                    self.scheduler.weight_priority = clamp_weight(self.scheduler.weight_priority);
                    self.scheduler.weight_load = clamp_weight(self.scheduler.weight_load);
                    self.scheduler.lb_top_k = self.scheduler.lb_top_k.clamp(1, 8);
                    self.codex_client.canonical_client_version =
                        self.codex_client.canonical_client_version.trim().to_string();
                    self.codex_client.first_output_timeout_seconds =
                        self.codex_client.first_output_timeout_seconds.clamp(5, 900);
                    self.codex_client.high_reasoning_first_output_timeout_seconds =
                        self.codex_client.high_reasoning_first_output_timeout_seconds.clamp(10, 1800);
                    self.codex_client.ws_ingress_max_conns_multiplier =
                        self.codex_client.ws_ingress_max_conns_multiplier.clamp(1, 16);
                    self.cooldowns.rate_limit_429_default_seconds =
                        self.cooldowns.rate_limit_429_default_seconds.clamp(1, 86_400);
                    self.cooldowns.reachability_cooldown_seconds =
                        self.cooldowns.reachability_cooldown_seconds.clamp(1, 3600);
                    self.curated_monitor_models.truncate(64);
                    let lvl = self.log_level.trim().to_ascii_lowercase();
                    self.log_level = if matches!(lvl.as_str(), "trace" | "debug" | "info" | "warn" | "error") {
                        lvl
                    } else {
                        "info".to_string()
                    };
                }
            }
        """,
        "backend/crates/apicloud-server/src/routes/admin_routes.rs": """
            fn validate_scheduler_settings(sc: &SchedulerSettings) -> Result<(), AppError> {
                for (name, val) in [
                    ("weight_priority", sc.weight_priority),
                    ("weight_load", sc.weight_load),
                ] {
                    if !val.is_finite() || !(0.0..=100.0).contains(&val) {
                        return Err(AppError::bad_request("INVALID_SCHEDULER_WEIGHT", name));
                    }
                }
                if !(1..=8).contains(&sc.lb_top_k) {
                    return Err(AppError::bad_request("INVALID_SCHEDULER_TOP_K", "bad"));
                }
                Ok(())
            }
            pub fn validate_runtime_settings(s: &mut RuntimeSettings) -> Result<(), AppError> {
                validate_scheduler_settings(&s.scheduler)?;
                s.codex_client.first_output_timeout_seconds =
                    s.codex_client.first_output_timeout_seconds.clamp(5, 900);
                s.codex_client.high_reasoning_first_output_timeout_seconds =
                    s.codex_client.high_reasoning_first_output_timeout_seconds.clamp(10, 1800);
                s.codex_client.ws_ingress_max_conns_multiplier =
                    s.codex_client.ws_ingress_max_conns_multiplier.clamp(1, 16);
                s.cooldowns.rate_limit_429_default_seconds =
                    s.cooldowns.rate_limit_429_default_seconds.clamp(1, 86_400);
                s.cooldowns.reachability_cooldown_seconds =
                    s.cooldowns.reachability_cooldown_seconds.clamp(1, 3600);
                let _ = (&s.codex_client.canonical_client_version, &s.curated_monitor_models, &s.log_level);
                s.sanitize_clamped();
                Ok(())
            }
        """,
        "frontend/src/types.ts": """
            export interface RuntimeSettingsResponse {
              scheduler?: {
                weighted_enabled?: boolean;
                weight_priority?: number;
                weight_load?: number;
                lb_top_k?: number;
              };
              codex_client?: {
                canonical_client_version?: string;
                first_output_timeout_seconds?: number;
                high_reasoning_first_output_timeout_seconds?: number;
                ws_ingress_max_conns_multiplier?: number;
              };
              cooldowns?: {
                rate_limit_429_default_seconds?: number;
                reachability_cooldown_seconds?: number;
              };
              curated_monitor_models?: string[];
              public_status_enabled?: boolean;
              log_level?: string;
            }
        """,
        "frontend/src/pages/AdminSettingsLogsPage.tsx": """
            const DEFAULT_CURATED_MONITOR_MODELS = [
              'gpt-6.3-astra',
              'gpt-6.2-sol',
            ] as const;
            export function AdminSettingsLogsPage() {
              const [canonicalClientVersion, setCanonicalClientVersion] = useState('0.180.0');
              const [firstOutputTimeout, setFirstOutputTimeout] = useState('45');
              const [highReasoningFirstOutputTimeout, setHighReasoningFirstOutputTimeout] = useState('120');
              const [wsIngressMultiplier, setWsIngressMultiplier] = useState('4');
              const firstOutSec = parseBoundedInt(firstOutputTimeout, 5, 900);
              const highFirstOutSec = parseBoundedInt(highReasoningFirstOutputTimeout, 10, 1800);
              const wsIngressMult = parseBoundedInt(wsIngressMultiplier, 1, 16);
              const cooldownFields = [
                { key: 'rate_limit_429_default_seconds', label: '429', raw: cdRateLimit429, min: 1, max: 86_400 },
                { key: 'reachability_cooldown_seconds', label: 'reach', raw: cdReachability, min: 1, max: 3600 },
              ] as const;
              return (
                <div>
                  <input type="number" min="0" max="100" value={weightPriority} onChange={(e) => setWeightPriority(e.target.value)} />
                  <input type="number" min="0" max="100" value={weightLoad} onChange={(e) => setWeightLoad(e.target.value)} />
                  <input type="number" min="5" max="900" value={firstOutputTimeout} onChange={(e) => setFirstOutputTimeout(e.target.value)} />
                  <input type="number" min="10" max="1800" value={highReasoningFirstOutputTimeout} onChange={(e) => setHighReasoningFirstOutputTimeout(e.target.value)} />
                  <input type="number" min="1" max="16" value={wsIngressMultiplier} onChange={(e) => setWsIngressMultiplier(e.target.value)} />
                  <input type="number" min="1" max="86400" value={cdRateLimit429} onChange={(e) => setCdRateLimit429(e.target.value)} />
                  <input type="number" min="1" max="3600" value={cdReachability} onChange={(e) => setCdReachability(e.target.value)} />
                  <select value={logLevel}>
                    <option value="error">error</option>
                    <option value="warn">warn</option>
                    <option value="info">info</option>
                    <option value="debug">debug</option>
                    <option value="trace">trace</option>
                  </select>
                </div>
              );
            }
        """,
    }


def _c7_base_files() -> Dict[str, str]:
    return {
        "backend/crates/apicloud-server/src/routes/admin_routes.rs": """
            fn validate_text_field(field: &str, raw: &str, min_c: usize, max_c: usize, err_code: &str) -> Result<String, AppError> {
                Ok(raw.to_string())
            }
            pub async fn create_team() {
                let _ = validate_text_field("name", &req.name, 1, 100, "INVALID_TEAM_NAME");
            }
            pub async fn update_team() {
                let _ = validate_text_field("name", n, 1, 100, "INVALID_TEAM_NAME");
            }
            pub async fn create_group() {
                let _ = validate_text_field("name", &req.name, 1, 100, "INVALID_GROUP_NAME");
            }
            pub async fn create_proxy() {
                let _ = validate_text_field("name", &req.name, 1, 100, "INVALID_PROXY_NAME");
            }
            pub async fn create_account() {
                let _ = validate_text_field("name", &req.name, 1, 100, "INVALID_ACCOUNT_NAME");
            }
            pub fn validate_runtime_settings() {
                let _ = validate_text_field("canonical_client_version", "0.180.0", 1, 64, "INVALID_CODEX_POLICY");
            }
            pub async fn list_accounts() {
                let mut dto = json!({
                    "id": 1,
                    "name": "acc",
                    "auth_type": "oauth",
                    "runtime_status": "active",
                });
                if let Some(obj) = dto.as_object_mut() {
                    obj.insert("overload_until".into(), json!(null));
                }
            }
            pub async fn list_proxies() {
                let _ = json!({
                    "id": 1,
                    "name": "p1",
                    "protocol": "http",
                    "host": "1.2.3.4",
                    "port": 8080,
                });
            }
            pub async fn list_groups() {
                let _ = json!({
                    "id": 1,
                    "name": "g1",
                    "rate_multiplier": "1.0",
                    "model_allowlist": {},
                });
            }
            pub async fn list_admin_errors() {
                let _ = json!({
                    "id": "e1",
                    "request_id": "r1",
                    "team_id": 1,
                    "username": "alice",
                    "api_key_name": "main-key",
                    "status_code": 502,
                    "error_phase": "upstream",
                    "error_category": "upstream_5xx",
                });
            }
        """,
        "backend/crates/apicloud-server/src/routes/team_routes.rs": """
            pub async fn team_members() {
                if pending {
                    return json!({
                        "user_id": 1,
                        "email": "a@b.com",
                        "team_role": "member",
                        "join_status": "pending",
                        "window_5h_start": null,
                    });
                }
                let _ = json!({
                    "user_id": 1,
                    "email": "a@b.com",
                    "team_role": "member",
                    "join_status": "active",
                    "window_5h_start": null,
                });
            }
            pub async fn team_error_logs() {
                let _ = json!({
                    "id": "e2",
                    "request_id": "r2",
                    "status_code": 503,
                    "category": "upstream",
                    "message": "err",
                });
            }
        """,
        "backend/crates/apicloud-server/src/routes/member_routes.rs": """
            pub async fn list_member_errors() {
                let _ = json!({
                    "id": "e3",
                    "request_id": "r3",
                    "status_code": 400,
                    "category": "invalid_request",
                    "message": "bad",
                });
            }
        """,
        "frontend/src/pages/AdminTeamsUsersPage.tsx": """
            export function Page() {
              return (
                <>
                  <input required maxLength={100} value={teamName} onChange={(e) => setTeamName(e.target.value)} />
                  <input required maxLength={100} value={tName} onChange={(e) => setTName(e.target.value)} />
                </>
              );
            }
        """,
        "frontend/src/pages/AdminKeysGroupsProxiesPage.tsx": """
            export function Page() {
              return (
                <>
                  <input required maxLength={100} value={gName} onChange={(e) => setGName(e.target.value)} />
                  <input required maxLength={100} value={egName} onChange={(e) => setEgName(e.target.value)} />
                  <input required maxLength={100} value={pName} onChange={(e) => setPName(e.target.value)} />
                  <input required maxLength={100} value={eName} onChange={(e) => setEName(e.target.value)} />
                </>
              );
            }
        """,
        "frontend/src/pages/AdminAccountsPage.tsx": """
            export function Page() {
              return (
                <>
                  <input required maxLength={100} value={editName} onChange={(e) => setEditName(e.target.value)} />
                  <input
                    required
                    maxLength={100}
                    value={oauthName}
                    onChange={(e) => setOauthName(e.target.value)}
                  />
                </>
              );
            }
        """,
        "frontend/src/pages/AdminSettingsLogsPage.tsx": """
            export function Page() {
              return (
                <input
                  maxLength={64}
                  value={canonicalClientVersion}
                  onChange={(e) => setCanonicalClientVersion(e.target.value)}
                />
              );
            }
        """,
        "frontend/src/types.ts": """
            export interface AccountItem {
              id: number;
              name: string;
              auth_type: string;
              runtime_status: string;
              overload_until?: string | null;
            }
            export interface ProxyItem {
              id: number;
              name: string;
              protocol: string;
              host: string;
              port: number;
            }
            export interface GroupItem {
              id: number;
              name: string;
              rate_multiplier: string;
              model_allowlist?: { enabled: boolean; models: string[] };
            }
            export interface TeamMemberItem {
              user_id: number;
              email: string;
              role?: string;
              team_role: string;
              join_status: string;
            }
            export interface ErrorLogItem {
              id: string;
              request_id: string;
              team_id?: number | null;
              status_code: number;
              error_phase?: string;
              error_category?: string;
              category?: string;
              message?: string;
              api_key_name?: string | null;
              username?: string | null;
            }
        """,
    }


def _c8_base_files() -> Dict[str, str]:
    return {
        "backend/crates/apicloud-openai/src/upstream_error.rs": """
            pub const DETERMINISTIC_CONTENT_POLICY_CODES: &[&str] = &[
                "content_policy_violation",
                "cyber_policy",
            ];
        """,
        "backend/crates/apicloud-server/src/routes/gateway_routes.rs": """
            fn classify_client_4xx_category(status: u16, raw_body: &str) -> ErrorCategory {
                if DETERMINISTIC_CONTENT_POLICY_CODES.iter().any(|c| raw_body.contains(c)) {
                    return ErrorCategory::ContentPolicy;
                }
                ErrorCategory::InvalidRequest
            }
            fn classify_in_stream_client_4xx(code: Option<&str>) -> Option<ErrorCategory> {
                if let Some(c) = code {
                    if is_deterministic_content_policy_code(c) {
                        return Some(ErrorCategory::ContentPolicy);
                    }
                }
                None
            }
        """,
        "backend/crates/apicloud-core/src/error.rs": """
            pub enum ErrorPhase {
                Client,
                Upstream,
            }
            impl ErrorPhase {
                pub fn as_str(&self) -> &'static str {
                    match self {
                        Self::Client => "client",
                        Self::Upstream => "upstream",
                    }
                }
            }
            pub enum ErrorCategory {
                Authentication,
                RateOrCapacity,
                Upstream5xx,
                Other,
            }
            impl ErrorCategory {
                pub fn as_str(&self) -> &'static str {
                    match self {
                        Self::Authentication => "authentication",
                        Self::RateOrCapacity => "rate_or_capacity",
                        Self::Upstream5xx => "upstream_5xx",
                        Self::Other => "other",
                    }
                }
                pub fn user_safe_category(&self) -> &'static str {
                    match self {
                        Self::Authentication => "auth",
                        Self::RateOrCapacity => "rate_limit",
                        Self::Upstream5xx => "upstream",
                        Self::Other => "other",
                    }
                }
            }
        """,
        "backend/crates/apicloud-redis/src/cache.rs": """
            pub enum InvalidationEvent {
                AuthAll,
                AuthKey { key_hash_hex: String },
                Scheduler,
                Settings,
                PricingOverrides,
            }
            pub fn listen(ev: InvalidationEvent) {
                match &ev {
                    InvalidationEvent::AuthAll => {}
                    InvalidationEvent::AuthKey { key_hash_hex } => {}
                    _ => {}
                }
            }
            #[cfg(test)]
            mod tests {
                #[test]
                fn test_invalidation_event_serde_all_variants() {
                    let _ = (
                        InvalidationEvent::AuthAll,
                        InvalidationEvent::AuthKey { key_hash_hex: String::new() },
                        InvalidationEvent::Scheduler,
                        InvalidationEvent::Settings,
                        InvalidationEvent::PricingOverrides,
                    );
                }
            }
        """,
        "backend/crates/apicloud-server/src/lib.rs": """
            pub fn handle_ev(ev: InvalidationEvent) {
                match ev {
                    InvalidationEvent::Scheduler => {}
                    InvalidationEvent::Settings => {}
                    InvalidationEvent::PricingOverrides => {}
                    _ => {}
                }
            }
        """,
        "backend/crates/apicloud-server/src/routes/admin_routes.rs": """
            pub async fn mutate() {
                state.publish_invalidation_cluster(&InvalidationEvent::AuthAll).await;
                state.publish_invalidation_cluster(&InvalidationEvent::AuthKey { key_hash_hex: "aa".into() }).await;
                state.publish_invalidation_cluster(&InvalidationEvent::Scheduler).await;
                state.publish_invalidation_cluster(&InvalidationEvent::Settings).await;
            }
        """,
    }


# ---------------------------------------------------------------------------
# C1+ tests
# ---------------------------------------------------------------------------

class TestC1ErrorCodes(_TempRepoMixin):
    def test_c1_passes_valid_fixture(self) -> None:
        self.write_files(_c1_base_files())
        self.assertEqual(MOD.check_c1_error_codes(), [])

    def test_c1_detects_missing_error_code(self) -> None:
        files = _c1_base_files()
        files["backend/crates/apicloud-server/src/routes/admin_routes.rs"] += (
            '\npub fn extra() -> AppError { AppError::bad_request("BRAND_NEW_ERR", "boom") }\n'
        )
        self.write_files(files)
        errs = MOD.check_c1_error_codes()
        self.assertTrue(any("BRAND_NEW_ERR" in e and "missing from" in e for e in errs), errs)

    def test_c1_detects_dead_error_code(self) -> None:
        files = _c1_base_files()
        files["frontend/src/api/client.ts"] = files["frontend/src/api/client.ts"].replace(
            "INVALID_RESPONSE_FORMAT: '响应格式错误',",
            "INVALID_RESPONSE_FORMAT: '响应格式错误',\n  STALE_DEAD_CODE: '废弃',",
        )
        self.write_files(files)
        errs = MOD.check_c1_error_codes()
        self.assertTrue(any("STALE_DEAD_CODE" in e and "dead key" in e for e in errs), errs)

    def test_c1_detects_unregistered_new_crate_app_error(self) -> None:
        files = _c1_base_files()
        files["backend/crates/apicloud-newcrate/src/service.rs"] = (
            'pub fn run() -> AppError { AppError::conflict("NEW_CRATE_UNMAPPED", "oops") }\n'
        )
        self.write_files(files)
        errs = MOD.check_c1_error_codes()
        self.assertTrue(
            any("apicloud-newcrate/src/service.rs" in e and "NEW_CRATE_UNMAPPED" in e for e in errs),
            errs,
        )

    def test_c1_detects_non_literal_variable_error_code(self) -> None:
        files = _c1_base_files()
        files["backend/crates/apicloud-server/src/routes/admin_routes.rs"] += (
            '\npub fn dynamic_err(code_var: &str) -> AppError { AppError::bad_request(code_var, "msg") }\n'
        )
        self.write_files(files)
        errs = MOD.check_c1_error_codes()
        self.assertTrue(
            any("non-literal" in e and "code_var" in e for e in errs),
            errs,
        )

    def test_c1_allows_whitelisted_helpers_and_ignores_cfg_test(self) -> None:
        files = _c1_base_files()
        files["backend/crates/apicloud-server/src/routes/admin_routes.rs"] += """
            #[cfg(test)]
            mod tests {
                #[test]
                fn test_only_errors() {
                    let dyn_var = "IGNORED_TEST_VAR";
                    let _ = AppError::bad_request("TEST_ONLY_CODE", "ignored");
                    let _ = AppError::bad_request(dyn_var, "ignored");
                }
            }
        """
        self.write_files(files)
        self.assertEqual(MOD.check_c1_error_codes(), [])

    def test_c1_rejects_control_plane_route_in_excluded_data_plane_file(self) -> None:
        files = _c1_base_files()
        files["backend/crates/apicloud-server/src/routes/gateway_routes.rs"] += (
            '\npub const LEAK: &str = "/api/v1/admin/sneaky";\n'
        )
        self.write_files(files)
        errs = MOD.check_c1_error_codes()
        self.assertTrue(
            any("C1_DATA_PLANE_EXCLUDE" in e and "/api/v1/" in e for e in errs),
            errs,
        )

    def test_c1_strips_ts_comments_in_client_ts(self) -> None:
        files = _c1_base_files()
        # Commented-out dead key must NOT trigger false positive; commenting out a real code MUST fail.
        files["frontend/src/api/client.ts"] = files["frontend/src/api/client.ts"].replace(
            "INVALID_RESPONSE_FORMAT: '响应格式错误',",
            "INVALID_RESPONSE_FORMAT: '响应格式错误',\n  // COMMENTED_DEAD_KEY: 'ignored',",
        )
        self.write_files(files)
        self.assertEqual(MOD.check_c1_error_codes(), [])

        files["frontend/src/api/client.ts"] = files["frontend/src/api/client.ts"].replace(
            "INVALID_TEAM_NAME: '团队名错误',",
            "// INVALID_TEAM_NAME: '团队名错误',",
        )
        self.write_files(files)
        errs = MOD.check_c1_error_codes()
        self.assertTrue(any("INVALID_TEAM_NAME" in e and "missing from" in e for e in errs), errs)

    def test_rust_balanced_span_handles_odd_lifetimes_chars_and_raw_strings(self) -> None:
        sample = r'''
            pub fn demo<'a>(x: &'a str) -> &'static str {
                let _c1 = '}';
                let _c2 = '\'';
                let _c3 = b'}';
                let _raw = r#"}}}}"#;
                let _s: &'static str = "still } inside";
                x
            }
        '''
        body, _ = MOD.extract_rust_fn_body(sample, "demo")
        self.assertIn("let _raw", body)
        self.assertIn('let _s: &\'static str', body)

    def test_ts_strip_comments_handles_regex_with_single_quote_and_nested_templates(self) -> None:
        sample = "\n".join([
            r"const shellQuotedUrl = url.replace(/'/g, `'\''`);",
            "// line comment that must be stripped after regex",
            "/* block comment that must be stripped */",
            "const msg = `outer ${cond ? `inner ${x /* nested comment */}` : 'fallback'}`;",
            "const after = 1; // trailing comment",
        ])
        cleaned = MOD.strip_ts_comments_keep_newlines(sample)
        self.assertEqual(cleaned.count("\n"), sample.count("\n"))
        self.assertNotIn("line comment", cleaned)
        self.assertNotIn("block comment", cleaned)
        self.assertNotIn("nested comment", cleaned)
        self.assertNotIn("trailing comment", cleaned)
        self.assertIn("const after = 1;", cleaned)


# ---------------------------------------------------------------------------
# C2+ tests
# ---------------------------------------------------------------------------

class TestC2RoutesAndQueries(_TempRepoMixin):
    def test_c2_passes_valid_fixture(self) -> None:
        self.write_files(_c2_base_files())
        self.assertEqual(MOD.check_c2_routes_and_proxy(), [])

    def test_c2_detects_unregistered_frontend_route(self) -> None:
        files = _c2_base_files()
        files["frontend/src/pages/AdminErrorsPage.tsx"] += (
            "\nvoid apiFetch('/api/v1/admin/nonexistent');\n"
        )
        self.write_files(files)
        errs = MOD.check_c2_routes_and_proxy()
        self.assertTrue(any("/api/v1/admin/nonexistent" in e for e in errs), errs)

    def test_c2_detects_http_method_mismatch(self) -> None:
        files = _c2_base_files()
        files["frontend/src/pages/AdminErrorsPage.tsx"] += (
            "\nvoid apiFetch('/api/v1/admin/errors', { method: 'DELETE' });\n"
        )
        self.write_files(files)
        errs = MOD.check_c2_routes_and_proxy()
        self.assertTrue(any("DELETE /api/v1/admin/errors" in e for e in errs), errs)

    def test_c2_detects_unconsumed_backend_control_plane_route(self) -> None:
        files = _c2_base_files()
        files["backend/crates/apicloud-server/src/lib.rs"] = files[
            "backend/crates/apicloud-server/src/lib.rs"
        ].replace(
            '.route("/api/v1/me/errors", get(member_routes::list_member_errors));',
            '.route("/api/v1/me/errors", get(member_routes::list_member_errors))\n'
            '        .route("/api/v1/admin/orphan", get(admin_routes::list_accounts));',
        )
        self.write_files(files)
        errs = MOD.check_c2_routes_and_proxy()
        self.assertTrue(any("GET /api/v1/admin/orphan" in e for e in errs), errs)

    def test_c2_detects_invalid_inline_query_param(self) -> None:
        files = _c2_base_files()
        files["frontend/src/pages/AdminErrorsPage.tsx"] = files[
            "frontend/src/pages/AdminErrorsPage.tsx"
        ].replace("include_local_90d=true", "include_90d_typo=true")
        self.write_files(files)
        errs = MOD.check_c2_routes_and_proxy()
        self.assertTrue(any("include_90d_typo" in e and "unknown query param" in e for e in errs), errs)

    def test_c2_detects_invalid_builder_query_param(self) -> None:
        files = _c2_base_files()
        files["frontend/src/pages/AdminErrorsPage.tsx"] = files[
            "frontend/src/pages/AdminErrorsPage.tsx"
        ].replace("p.set('count_in_sla', 'true');", "p.set('count_sla_typo', 'true');")
        self.write_files(files)
        errs = MOD.check_c2_routes_and_proxy()
        self.assertTrue(any("count_sla_typo" in e and "unknown query param" in e for e in errs), errs)

    def test_c2_detects_unhandled_shared_struct_query_param(self) -> None:
        files = _c2_base_files()
        # `stream` exists on PageQuery, but list_member_errors does not read `q.stream`
        files["frontend/src/pages/AdminErrorsPage.tsx"] = files[
            "frontend/src/pages/AdminErrorsPage.tsx"
        ].replace(
            "/api/v1/me/errors?page=1&page_size=20&range=7d",
            "/api/v1/me/errors?page=1&page_size=20&range=7d&stream=true",
        )
        self.write_files(files)
        errs = MOD.check_c2_routes_and_proxy()
        self.assertTrue(any("'stream'" in e and "not read by handler" in e for e in errs), errs)

    def test_c2_tracks_indirect_to_string_and_fails_closed_on_unresolved_query_var(self) -> None:
        files = _c2_base_files()
        files["frontend/src/pages/AdminErrorsPage.tsx"] += """
            export function Indirect() {
              const params = new URLSearchParams();
              params.set('typo_indirect', '1');
              const qs = params.toString();
              void apiFetch(`/api/v1/admin/errors?${qs}`);
            }
        """
        self.write_files(files)
        errs = MOD.check_c2_routes_and_proxy()
        self.assertTrue(any("typo_indirect" in e and "unknown query param" in e for e in errs), errs)

        # Unresolvable variable must fail closed instead of silently returning empty set
        files2 = _c2_base_files()
        files2["frontend/src/pages/AdminErrorsPage.tsx"] += """
            export function Opaque(externalQs: string) {
              void apiFetch(`/api/v1/admin/errors?${externalQs}`);
            }
        """
        self.write_files(files2)
        errs2 = MOD.check_c2_routes_and_proxy()
        self.assertTrue(
            any("externalQs" in e and "zero extractable query keys" in e for e in errs2),
            errs2,
        )

    def test_c2_detects_invalid_query_param_inside_conditional_template_splice(self) -> None:
        files = _c2_base_files()
        files["frontend/src/pages/AdminErrorsPage.tsx"] += """
            export function Spliced(cond: boolean, x: string, extra: string) {
              void apiFetch(`/api/v1/admin/errors?page=1${cond ? `&fake_splice=${x}` : ''}`);
              void apiFetch(`/api/v1/admin/errors?${cond ? `fake_head=${x}` : ''}`);
              const qs = `page=1${extra ? `&nested_bad=${extra}` : ''}`;
              void apiFetch(`/api/v1/admin/errors?${qs}`);
            }
        """
        self.write_files(files)
        errs = MOD.check_c2_routes_and_proxy()
        self.assertTrue(any("fake_splice" in e and "unknown query param" in e for e in errs), errs)
        self.assertTrue(any("fake_head" in e and "unknown query param" in e for e in errs), errs)
        self.assertTrue(any("nested_bad" in e and "unknown query param" in e for e in errs), errs)

    def test_c2_supports_non_pub_query_struct_and_serde_rename_wire_mapping(self) -> None:
        files = _c2_base_files()
        files["backend/crates/apicloud-server/src/routes/admin_routes.rs"] = """
            struct AdminErrorsQuery {
                page: i64,
                page_size: i64,
                #[serde(rename = "countInSla")]
                count_in_sla: Option<bool>,
                #[serde(rename = "unusedWire")]
                unused_field: Option<String>,
            }
            pub(crate) struct ListAccountsQuery {
                pub(crate) include_local_90d: bool,
            }
            async fn list_admin_errors(AppQuery(q): AppQuery<AdminErrorsQuery>) {
                let _ = (q.page, q.page_size, q.count_in_sla);
            }
            pub(crate) async fn list_accounts(AppQuery(q): AppQuery<ListAccountsQuery>) {
                let _ = q.include_local_90d;
            }
            pub async fn create_account() {}
        """
        files["frontend/src/pages/AdminErrorsPage.tsx"] = """
            export function Page() {
              void apiFetch('/api/v1/admin/errors?page=1&page_size=30&countInSla=true');
              void apiFetch('/api/v1/admin/accounts?include_local_90d=true');
              void apiFetch('/api/v1/me/errors?page=1&page_size=20&range=7d');
            }
        """
        self.write_files(files)
        self.assertEqual(MOD.check_c2_routes_and_proxy(), [])

        # Passing Rust internal name instead of serde wire name must fail
        files["frontend/src/pages/AdminErrorsPage.tsx"] = files[
            "frontend/src/pages/AdminErrorsPage.tsx"
        ].replace("countInSla=true", "count_in_sla=true")
        self.write_files(files)
        errs = MOD.check_c2_routes_and_proxy()
        self.assertTrue(any("count_in_sla" in e and "unknown query param" in e for e in errs), errs)

        # Passing an unread renamed wire field must fail
        files["frontend/src/pages/AdminErrorsPage.tsx"] = files[
            "frontend/src/pages/AdminErrorsPage.tsx"
        ].replace("count_in_sla=true", "countInSla=true&unusedWire=x")
        self.write_files(files)
        errs2 = MOD.check_c2_routes_and_proxy()
        self.assertTrue(any("unusedWire" in e and "not read by handler" in e for e in errs2), errs2)

    def test_c2_ignores_commented_proxy_keys_in_vite_config(self) -> None:
        files = _c2_base_files()
        files["frontend/vite.config.ts"] = files["frontend/vite.config.ts"].replace(
            "'/health': 'http://127.0.0.1:8080',",
            "'/health': 'http://127.0.0.1:8080',\n      // '/nonexistent-commented': 'http://127.0.0.1:8080',",
        )
        self.write_files(files)
        self.assertEqual(MOD.check_c2_routes_and_proxy(), [])


# ---------------------------------------------------------------------------
# C5+ tests (bounds, default monitor models, TS parser edge cases)
# ---------------------------------------------------------------------------

class TestC5RuntimeSettingsAndTsParser(_TempRepoMixin):
    def test_c5_passes_valid_fixture(self) -> None:
        self.write_files(_c5_base_files())
        self.assertEqual(MOD.check_c5_runtime_settings_and_log_level(), [])

    def test_c5_detects_sanitize_vs_validate_bound_mismatch(self) -> None:
        files = _c5_base_files()
        files["backend/crates/apicloud-server/src/routes/admin_routes.rs"] = files[
            "backend/crates/apicloud-server/src/routes/admin_routes.rs"
        ].replace(".clamp(5, 900)", ".clamp(10, 900)")
        self.write_files(files)
        errs = MOD.check_c5_runtime_settings_and_log_level()
        self.assertTrue(
            any("first_output_timeout_seconds" in e and "sanitize_clamped()" in e for e in errs),
            errs,
        )

    def test_c5_detects_frontend_parse_bounded_int_mismatch(self) -> None:
        files = _c5_base_files()
        files["frontend/src/pages/AdminSettingsLogsPage.tsx"] = files[
            "frontend/src/pages/AdminSettingsLogsPage.tsx"
        ].replace("parseBoundedInt(firstOutputTimeout, 5, 900)", "parseBoundedInt(firstOutputTimeout, 10, 900)")
        self.write_files(files)
        errs = MOD.check_c5_runtime_settings_and_log_level()
        self.assertTrue(
            any("parseBoundedInt(firstOutputTimeout)" in e and "(10.0, 900.0)" in e for e in errs),
            errs,
        )

    def test_c5_detects_frontend_cooldown_fields_bound_mismatch(self) -> None:
        files = _c5_base_files()
        files["frontend/src/pages/AdminSettingsLogsPage.tsx"] = files[
            "frontend/src/pages/AdminSettingsLogsPage.tsx"
        ].replace("min: 1, max: 3600", "min: 5, max: 3600")
        self.write_files(files)
        errs = MOD.check_c5_runtime_settings_and_log_level()
        self.assertTrue(
            any("cooldownFields[reachability_cooldown_seconds]" in e for e in errs),
            errs,
        )

    def test_c5_detects_frontend_input_min_max_mismatch(self) -> None:
        files = _c5_base_files()
        files["frontend/src/pages/AdminSettingsLogsPage.tsx"] = files[
            "frontend/src/pages/AdminSettingsLogsPage.tsx"
        ].replace('min="1" max="86400" value={cdRateLimit429}', 'min="1" max="3600" value={cdRateLimit429}')
        self.write_files(files)
        errs = MOD.check_c5_runtime_settings_and_log_level()
        self.assertTrue(
            any("<input value={cdRateLimit429}>" in e and "rate_limit_429_default_seconds" in e for e in errs),
            errs,
        )

    def test_c5_detects_missing_min_or_max_on_bound_input(self) -> None:
        files = _c5_base_files()
        files["frontend/src/pages/AdminSettingsLogsPage.tsx"] = files[
            "frontend/src/pages/AdminSettingsLogsPage.tsx"
        ].replace('min="1" max="86400" value={cdRateLimit429}', 'value={cdRateLimit429}')
        self.write_files(files)
        errs = MOD.check_c5_runtime_settings_and_log_level()
        self.assertTrue(
            any("cdRateLimit429" in e and "missing min or max" in e for e in errs),
            errs,
        )

    def test_c5_detects_dropped_cooldown_field_or_parse_bounded_int_entry(self) -> None:
        files = _c5_base_files()
        files["frontend/src/pages/AdminSettingsLogsPage.tsx"] = files[
            "frontend/src/pages/AdminSettingsLogsPage.tsx"
        ].replace(
            "{ key: 'reachability_cooldown_seconds', label: 'reach', raw: cdReachability, min: 1, max: 3600 },",
            "",
        )
        self.write_files(files)
        errs = MOD.check_c5_runtime_settings_and_log_level()
        self.assertTrue(
            any("cdReachability" in e and "missing from cooldownFields" in e for e in errs),
            errs,
        )

        files2 = _c5_base_files()
        files2["frontend/src/pages/AdminSettingsLogsPage.tsx"] = files2[
            "frontend/src/pages/AdminSettingsLogsPage.tsx"
        ].replace("const firstOutSec = parseBoundedInt(firstOutputTimeout, 5, 900);", "")
        self.write_files(files2)
        errs2 = MOD.check_c5_runtime_settings_and_log_level()
        self.assertTrue(
            any("firstOutputTimeout" in e and "missing parseBoundedInt" in e for e in errs2),
            errs2,
        )

    def test_c5_detects_default_curated_monitor_models_drift(self) -> None:
        files = _c5_base_files()
        files["frontend/src/pages/AdminSettingsLogsPage.tsx"] = files[
            "frontend/src/pages/AdminSettingsLogsPage.tsx"
        ].replace("'gpt-6.2-sol',", "'gpt-6.2-sol',\n  'gpt-5.4-extra',")
        self.write_files(files)
        errs = MOD.check_c5_runtime_settings_and_log_level()
        self.assertTrue(any("DEFAULT_CURATED_MONITOR_MODELS" in e for e in errs), errs)

    def test_c5_ts_parser_interface_extends_recursive(self) -> None:
        files = _c5_base_files()
        files["frontend/src/types.ts"] = """
            interface BaseScheduler {
              weighted_enabled?: boolean;
              weight_priority?: number;
            }
            interface FullScheduler extends BaseScheduler {
              weight_load?: number;
              lb_top_k?: number;
            }
            interface BaseSettings {
              scheduler?: FullScheduler;
              codex_client?: {
                canonical_client_version?: string;
                first_output_timeout_seconds?: number;
                high_reasoning_first_output_timeout_seconds?: number;
                ws_ingress_max_conns_multiplier?: number;
              };
            }
            interface ExtraSettings {
              cooldowns?: {
                rate_limit_429_default_seconds?: number;
                reachability_cooldown_seconds?: number;
              };
              curated_monitor_models?: string[];
            }
            export interface RuntimeSettingsResponse extends BaseSettings, ExtraSettings {
              public_status_enabled?: boolean;
              log_level?: string;
            }
        """
        self.write_files(files)
        self.assertEqual(MOD.check_c5_runtime_settings_and_log_level(), [])

        # Removing a field from grandparent BaseScheduler must trigger missing-field error
        files["frontend/src/types.ts"] = files["frontend/src/types.ts"].replace(
            "weight_priority?: number;", ""
        )
        self.write_files(files)
        errs = MOD.check_c5_runtime_settings_and_log_level()
        self.assertTrue(any("weight_priority" in e and "missing" in e for e in errs), errs)

    def test_c5_ts_parser_top_level_intersection_type(self) -> None:
        files = _c5_base_files()
        files["frontend/src/types.ts"] = """
            type CorePart = {
              scheduler?: {
                weighted_enabled?: boolean;
                weight_priority?: number;
                weight_load?: number;
                lb_top_k?: number;
              };
              codex_client?: {
                canonical_client_version?: string;
                first_output_timeout_seconds?: number;
                high_reasoning_first_output_timeout_seconds?: number;
                ws_ingress_max_conns_multiplier?: number;
              };
            };
            export type RuntimeSettingsResponse = CorePart & {
              cooldowns?: {
                rate_limit_429_default_seconds?: number;
                reachability_cooldown_seconds?: number;
              };
              curated_monitor_models?: string[];
              public_status_enabled?: boolean;
              log_level?: string;
            };
        """
        self.write_files(files)
        self.assertEqual(MOD.check_c5_runtime_settings_and_log_level(), [])

        # Adding an unknown top-level field in the intersection tail must fail
        files["frontend/src/types.ts"] = files["frontend/src/types.ts"].replace(
            "log_level?: string;", "log_level?: string;\n  ghost_setting?: boolean;"
        )
        self.write_files(files)
        errs = MOD.check_c5_runtime_settings_and_log_level()
        self.assertTrue(any("ghost_setting" in e and "unknown top-level" in e for e in errs), errs)

    def test_c5_detects_initial_state_default_drift(self) -> None:
        files = _c5_base_files()
        files["frontend/src/pages/AdminSettingsLogsPage.tsx"] = files[
            "frontend/src/pages/AdminSettingsLogsPage.tsx"
        ].replace(
            "const [firstOutputTimeout, setFirstOutputTimeout] = useState('45');",
            "const [firstOutputTimeout, setFirstOutputTimeout] = useState('60');",
        )
        self.write_files(files)
        errs = MOD.check_c5_runtime_settings_and_log_level()
        self.assertTrue(
            any("C5++" in e and "firstOutputTimeout" in e for e in errs),
            errs,
        )

    def test_c5_ts_parser_partial_and_nullable_inline_object(self) -> None:
        ts_src = MOD.strip_ts_comments_keep_newlines(
            """
            interface CooldownSpec {
              rate_limit_429_default_seconds: number;
              reachability_cooldown_seconds: number;
            }
            export interface Wrapper {
              cooldowns?: Partial<CooldownSpec> | null;
              codex_client: null | {
                first_output_timeout_seconds?: number;
              };
            }
            """
        )
        resolved = MOD.resolve_ts_type_members(ts_src, "Wrapper")
        self.assertIsNotNone(resolved)
        assert resolved is not None
        _ln, members = resolved
        self.assertEqual(
            set(members["cooldowns"][1].keys()),
            {"rate_limit_429_default_seconds", "reachability_cooldown_seconds"},
        )
        self.assertEqual(set(members["codex_client"][1].keys()), {"first_output_timeout_seconds"})

    def test_c5_ts_parser_generic_default_object_not_misread(self) -> None:
        ts_src = MOD.strip_ts_comments_keep_newlines(
            """
            export interface GenericIface<T = { bogus_default: number }> {
              real_key: string;
            }
            export type GenericAlias<T = { bogus_alias: boolean }> = {
              real_alias_key: number;
            };
            """
        )
        res_iface = MOD.resolve_ts_type_members(ts_src, "GenericIface")
        res_alias = MOD.resolve_ts_type_members(ts_src, "GenericAlias")
        self.assertIsNotNone(res_iface)
        self.assertIsNotNone(res_alias)
        assert res_iface is not None and res_alias is not None
        self.assertEqual(set(res_iface[1].keys()), {"real_key"})
        self.assertEqual(set(res_alias[1].keys()), {"real_alias_key"})

    def test_c5_ts_parser_excludes_array_types(self) -> None:
        ts_src = MOD.strip_ts_comments_keep_newlines(
            """
            interface SubItem {
              id: number;
            }
            export interface Container {
              direct_arr: SubItem[];
              inline_arr: { id: number }[];
              generic_arr: Array<SubItem>;
              readonly_arr: ReadonlyArray<{ id: number }>;
              real_nested: SubItem;
            }
            """
        )
        resolved = MOD.resolve_ts_type_members(ts_src, "Container")
        self.assertIsNotNone(resolved)
        assert resolved is not None
        _ln, members = resolved
        self.assertIsNone(members["direct_arr"][1])
        self.assertIsNone(members["inline_arr"][1])
        self.assertIsNone(members["generic_arr"][1])
        self.assertIsNone(members["readonly_arr"][1])
        self.assertEqual(set(members["real_nested"][1].keys()), {"id"})


# ---------------------------------------------------------------------------
# C6 tests (frontend dist security & precompression)
# ---------------------------------------------------------------------------

class TestC6FrontendDist(_TempRepoMixin):
    def _build_valid_dist(self, with_sidecars: bool = True) -> Path:
        dist = self.tmp_root / "dist"
        self.write(
            "dist/index.html",
            '<!doctype html><html><head>'
            '<script src="/assets/theme-init-AbCd1234.js"></script>'
            '<link rel="stylesheet" href="/assets/index-12345678.css">'
            '</head><body><div id="root"></div>'
            '<script type="module" src="/assets/index-DeadBeef99.js"></script>'
            '</body></html>',
        )
        self.write("dist/assets/theme-init-AbCd1234.js", "console.log('ok');")
        self.write("dist/assets/index-12345678.css", "body{}")
        self.write("dist/assets/index-DeadBeef99.js", "export {};")
        if with_sidecars:
            for rel in (
                "dist/index.html",
                "dist/assets/theme-init-AbCd1234.js",
                "dist/assets/index-12345678.css",
                "dist/assets/index-DeadBeef99.js",
            ):
                self.write(rel + ".gz", "gzdata")
                self.write(rel + ".br", "brdata")
        return dist

    def test_c6_passes_valid_dist_with_precompressed(self) -> None:
        dist = self._build_valid_dist(with_sidecars=True)
        self.assertEqual(MOD.check_c6_frontend_dist(dist, require_precompressed=True), [])

    def test_c6_detects_inline_script(self) -> None:
        dist = self._build_valid_dist(with_sidecars=False)
        self.write("dist/index.html", "<html><head><script>alert(1)</script></head></html>")
        errs = MOD.check_c6_frontend_dist(dist, require_precompressed=False)
        self.assertTrue(any("inline <script>" in e for e in errs), errs)

    def test_c6_detects_inline_onclick_handler(self) -> None:
        dist = self._build_valid_dist(with_sidecars=False)
        self.write("dist/index.html", '<html><body><button onclick="x()">hi</button></body></html>')
        errs = MOD.check_c6_frontend_dist(dist, require_precompressed=False)
        self.assertTrue(any("onclick" in e for e in errs), errs)

    def test_c6_detects_external_cdn_asset(self) -> None:
        dist = self._build_valid_dist(with_sidecars=False)
        self.write(
            "dist/index.html",
            '<html><head><script src="https://cdn.example.com/lib.js"></script></head></html>',
        )
        errs = MOD.check_c6_frontend_dist(dist, require_precompressed=False)
        self.assertTrue(any("external script src" in e for e in errs), errs)

    def test_c6_detects_unhashed_static_asset(self) -> None:
        dist = self._build_valid_dist(with_sidecars=False)
        self.write(
            "dist/index.html",
            '<html><head><script src="/assets/app.js"></script></head></html>',
        )
        errs = MOD.check_c6_frontend_dist(dist, require_precompressed=False)
        self.assertTrue(any("/assets/app.js" in e and "8+hash" in e for e in errs), errs)

    def test_c6_detects_duplicate_unhashed_theme_init_js(self) -> None:
        dist = self._build_valid_dist(with_sidecars=False)
        self.write("dist/theme-init.js", "/* unhashed copy */")
        errs = MOD.check_c6_frontend_dist(dist, require_precompressed=False)
        self.assertTrue(any("theme-init.js" in e for e in errs), errs)

    def test_c6_detects_missing_gz_and_br_sidecars(self) -> None:
        dist = self._build_valid_dist(with_sidecars=False)
        errs = MOD.check_c6_frontend_dist(dist, require_precompressed=True)
        self.assertTrue(any(".gz" in e for e in errs), errs)
        self.assertTrue(any(".br" in e for e in errs), errs)


# ---------------------------------------------------------------------------
# C7 tests (maxLength + 5 core DTOs)
# ---------------------------------------------------------------------------

class TestC7TextLimitsAndCoreDtos(_TempRepoMixin):
    def test_c7_passes_valid_fixture(self) -> None:
        self.write_files(_c7_base_files())
        self.assertEqual(MOD.check_c7_text_limits_and_core_dtos(), [])

    def test_c7_detects_max_length_drift(self) -> None:
        files = _c7_base_files()
        files["frontend/src/pages/AdminTeamsUsersPage.tsx"] = files[
            "frontend/src/pages/AdminTeamsUsersPage.tsx"
        ].replace("maxLength={100} value={teamName}", "maxLength={80} value={teamName}")
        self.write_files(files)
        errs = MOD.check_c7_text_limits_and_core_dtos()
        self.assertTrue(any("teamName" in e and "maxLength=80" in e and "expected 100" in e for e in errs), errs)

    def test_c7_detects_dto_stale_ts_field(self) -> None:
        files = _c7_base_files()
        files["frontend/src/types.ts"] = files["frontend/src/types.ts"].replace(
            "model_allowlist?: { enabled: boolean; models: string[] };",
            "model_allowlist?: { enabled: boolean; models: string[] };\n  allow_messages_dispatch?: boolean;",
        )
        self.write_files(files)
        errs = MOD.check_c7_text_limits_and_core_dtos()
        self.assertTrue(
            any("GroupItem" in e and "allow_messages_dispatch" in e and "stale/unknown" in e for e in errs),
            errs,
        )

    def test_c7_detects_dto_missing_backend_field(self) -> None:
        files = _c7_base_files()
        files["backend/crates/apicloud-server/src/routes/admin_routes.rs"] = files[
            "backend/crates/apicloud-server/src/routes/admin_routes.rs"
        ].replace('"port": 8080,', '"port": 8080,\n                    "new_region_tag": "ap",')
        self.write_files(files)
        errs = MOD.check_c7_text_limits_and_core_dtos()
        self.assertTrue(
            any("ProxyItem" in e and "new_region_tag" in e and "missing" in e for e in errs),
            errs,
        )

    def test_c7_detects_inconsistent_dto_branches_in_same_handler(self) -> None:
        files = _c7_base_files()
        files["backend/crates/apicloud-server/src/routes/team_routes.rs"] = files[
            "backend/crates/apicloud-server/src/routes/team_routes.rs"
        ].replace('"join_status": "pending",\n                        "window_5h_start": null,', '"join_status": "pending",')
        self.write_files(files)
        errs = MOD.check_c7_text_limits_and_core_dtos()
        self.assertTrue(any("team_members()" in e and "inconsistent DTO keys" in e for e in errs), errs)


# ---------------------------------------------------------------------------
# C8 tests (ErrorCategory & InvalidationEvent lifecycle)
# ---------------------------------------------------------------------------

class TestC8ErrorCategoryAndInvalidationEvents(_TempRepoMixin):
    def test_c8_passes_valid_fixture(self) -> None:
        self.write_files(_c8_base_files())
        self.assertEqual(MOD.check_c8_error_category_and_invalidation_events(), [])

    def test_c8_detects_error_category_unmapped_variant(self) -> None:
        files = _c8_base_files()
        files["backend/crates/apicloud-core/src/error.rs"] = files[
            "backend/crates/apicloud-core/src/error.rs"
        ].replace("Other,\n", "Other,\n                NewGhostCategory,\n")
        self.write_files(files)
        errs = MOD.check_c8_error_category_and_invalidation_events()
        self.assertTrue(
            any("NewGhostCategory" in e and "as_str()" in e for e in errs),
            errs,
        )
        self.assertTrue(
            any("NewGhostCategory" in e and "user_safe_category()" in e for e in errs),
            errs,
        )

    def test_c8_detects_invalidation_event_missing_consumer(self) -> None:
        files = _c8_base_files()
        files["backend/crates/apicloud-server/src/lib.rs"] = files[
            "backend/crates/apicloud-server/src/lib.rs"
        ].replace("InvalidationEvent::Settings => {}", "")
        self.write_files(files)
        errs = MOD.check_c8_error_category_and_invalidation_events()
        self.assertTrue(
            any("InvalidationEvent::Settings" in e and "no explicit consumer" in e for e in errs),
            errs,
        )

    def test_c8_detects_invalidation_event_missing_publisher(self) -> None:
        files = _c8_base_files()
        files["backend/crates/apicloud-server/src/routes/admin_routes.rs"] = files[
            "backend/crates/apicloud-server/src/routes/admin_routes.rs"
        ].replace("state.publish_invalidation_cluster(&InvalidationEvent::Settings).await;", "")
        self.write_files(files)
        errs = MOD.check_c8_error_category_and_invalidation_events()
        self.assertTrue(
            any("InvalidationEvent::Settings" in e and "no production publisher" in e for e in errs),
            errs,
        )

    def test_c8_detects_invalidation_event_missing_serde_coverage(self) -> None:
        files = _c8_base_files()
        files["backend/crates/apicloud-redis/src/cache.rs"] = files[
            "backend/crates/apicloud-redis/src/cache.rs"
        ].replace("InvalidationEvent::Scheduler,\n", "")
        self.write_files(files)
        errs = MOD.check_c8_error_category_and_invalidation_events()
        self.assertTrue(
            any("InvalidationEvent::Scheduler" in e and "serde" in e for e in errs),
            errs,
        )

    def test_c8_detects_empty_invalidation_event_serde_test(self) -> None:
        files = _c8_base_files()
        files["backend/crates/apicloud-redis/src/cache.rs"] = """
            pub enum InvalidationEvent {
                AuthAll,
                Scheduler,
            }
            pub fn listen(ev: InvalidationEvent) {
                match &ev {
                    InvalidationEvent::AuthAll => {}
                    _ => {}
                }
            }
            #[cfg(test)]
            mod tests {
                #[test]
                fn test_invalidation_event_serde_all_variants() {}
            }
        """
        self.write_files(files)
        errs = MOD.check_c8_error_category_and_invalidation_events()
        self.assertTrue(
            any("InvalidationEvent::AuthAll" in e and "serde" in e for e in errs),
            errs,
        )
        self.assertTrue(
            any("InvalidationEvent::Scheduler" in e and "serde" in e for e in errs),
            errs,
        )

    def test_c8_handles_odd_number_of_static_lifetimes_in_impl_error_category(self) -> None:
        files = _c8_base_files()
        # Add a 3rd (odd) `-> &'static str` method inside `impl ErrorCategory` — must NOT crash brace matching
        files["backend/crates/apicloud-core/src/error.rs"] = files[
            "backend/crates/apicloud-core/src/error.rs"
        ].replace(
            'Self::Other => "other",\n                    }\n                }\n            }',
            'Self::Other => "other",\n                    }\n                }\n'
            '                pub fn label(&self) -> &\'static str { "lbl" }\n            }',
        )
        self.write_files(files)
        self.assertEqual(MOD.check_c8_error_category_and_invalidation_events(), [])

    def test_c8_detects_policy_code_drift_in_http_4xx_classifier(self) -> None:
        files = _c8_base_files()
        files["backend/crates/apicloud-server/src/routes/gateway_routes.rs"] = """
            fn classify_client_4xx_category(status: u16, raw_body: &str) -> ErrorCategory {
                ErrorCategory::InvalidRequest
            }
            fn classify_in_stream_client_4xx(code: Option<&str>) -> Option<ErrorCategory> {
                if let Some(c) = code {
                    if is_deterministic_content_policy_code(c) {
                        return Some(ErrorCategory::ContentPolicy);
                    }
                }
                None
            }
        """
        self.write_files(files)
        errs = MOD.check_c8_error_category_and_invalidation_events()
        self.assertTrue(
            any("classify_client_4xx_category missing policy code 'cyber_policy'" in e for e in errs),
            errs,
        )


class TestC3EnvAlignment(_TempRepoMixin):
    def test_c3_detects_env_drift_missing_in_example(self) -> None:
        self.write(
            "backend/crates/apicloud-core/src/config.rs",
            'pub fn load() { let _ = std::env::var("NEW_UNMAPPED_KEY"); }',
        )
        for rel in [
            "backend/crates/apicloud-db/src/partitions.rs",
            "backend/crates/apicloud-server/src/lib.rs",
            "backend/crates/apicloud-server/src/auth.rs",
            "backend/crates/apicloud-server/src/main.rs",
        ]:
            self.write(rel, "pub fn noop() {}\n")
        self.write("deploy/.env.example", "DATABASE_URL=postgres://x\n")
        self.write("deploy/docker-compose.yml", "services:\n  app:\n    environment:\n      DATABASE_URL: ${DATABASE_URL}\n")
        self.write("deploy/docker-compose.test.yml", "services:\n  app:\n    environment:\n      DATABASE_URL: ${DATABASE_URL}\n")
        self.write("README.md", "\n")
        self.write("README_CN.md", "\n")
        errs = MOD.check_c3_env_alignment()
        self.assertTrue(any("NEW_UNMAPPED_KEY" in e for e in errs), errs)


class TestC4VersionsAndPolicies(_TempRepoMixin):
    def _seed_c4(
        self,
        backend_ver: str = "0.2.1",
        frontend_ver: str = "0.2.1",
        edge_ver: str = "0.2.1",
    ) -> None:
        self.write("backend/Cargo.toml", f'[workspace.package]\nversion = "{backend_ver}"\n')
        self.write("frontend/package.json", f'{{"version":"{frontend_ver}"}}\n')
        self.write("edge/Cargo.toml", f'[package]\nname = "apicloud-edge"\nversion = "{edge_ver}"\n')
        self.write(
            "backend/crates/apicloud-server/src/lib.rs",
            'const ROBOTS_TXT_CONTENT: &str = "User-agent: *\\nDisallow: /\\n";\n'
            'const TDMREP_JSON_CONTENT: &str = "{}";\n',
        )
        self.write("frontend/public/robots.txt", "User-agent: *\nDisallow: /\n")
        self.write("frontend/public/.well-known/tdmrep.json", "{}")
        self.write(".github/workflows/_frontend-verify.yml", 'node-version: "26"\n')
        self.write(".github/workflows/security.yml", 'node-version: "26"\n')
        self.write("deploy/Dockerfile", "FROM node:26-alpine\n")
        self.write("README.md", "**Node.js** `26+`\n")
        self.write("README_CN.md", "**Node.js** `26+`\n")

    def test_c4_passes_valid_fixture(self) -> None:
        self._seed_c4()
        self.assertEqual(MOD.check_c4_versions_and_policies(), [])

    def test_c4_detects_version_drift(self) -> None:
        self._seed_c4(backend_ver="0.1.2", frontend_ver="0.1.1", edge_ver="0.1.2")
        errs = MOD.check_c4_versions_and_policies()
        self.assertTrue(any("0.1.2" in e and "0.1.1" in e for e in errs), errs)

    def test_c4_detects_edge_version_drift(self) -> None:
        self._seed_c4(backend_ver="0.2.1", frontend_ver="0.2.1", edge_ver="0.2.0")
        errs = MOD.check_c4_versions_and_policies()
        self.assertTrue(
            any("edge/Cargo.toml" in e and "0.2.0" in e and "0.2.1" in e for e in errs),
            errs,
        )


class TestC9CoverageAndModels(_TempRepoMixin):
    def _seed_c9(self, be_lines: str = "93.0", raw_fetch: bool = False) -> None:
        self.write(
            ".github/workflows/_backend-verify.yml",
            f'("Lines", pct(1, 1), 1, 1, {be_lines}),\n'
            '("Functions", pct(1, 1), 1, 1, 83.0),\n'
            '("Regions", pct(1, 1), 1, 1, 91.0),\n',
        )
        self.write(
            ".github/workflows/_frontend-verify.yml",
            '"lines": 95.0,\n"statements": 95.0,\n"functions": 90.0,\n"branches": 85.0,\n',
        )
        self.write(
            "scripts/coverage-report.sh",
            "# MIN_BE_LINES (default: 93.0)\n# MIN_BE_FUNCTIONS (default: 83.0)\n"
            "# MIN_BE_REGIONS (default: 91.0)\n# MIN_FE_LINES (default: 95.0)\n"
            "# MIN_FE_STATEMENTS (default: 95.0)\n# MIN_FE_FUNCTIONS (default: 90.0)\n"
            "# MIN_FE_BRANCHES (default: 85.0)\n"
            'env_float("MIN_BE_LINES", 93.0)\nenv_float("MIN_BE_FUNCTIONS", 83.0)\n'
            'env_float("MIN_BE_REGIONS", 91.0)\n'
            '("Lines", "lines", "MIN_FE_LINES", 95.0),\n'
            '("Statements", "statements", "MIN_FE_STATEMENTS", 95.0),\n'
            '("Functions", "functions", "MIN_FE_FUNCTIONS", 90.0),\n'
            '("Branches", "branches", "MIN_FE_BRANCHES", 85.0),\n',
        )
        for rel in [
            "backend/crates/apicloud-server/src/lib.rs",
            "deploy/nginx.conf.example",
        ]:
            self.write(rel, "backend-api/codex/models\n")
        presets = [
            "gpt-6.3-astra",
            "gpt-6.2-astra",
            "gpt-6.2-sol",
            "gpt-6.1-sol",
            "gpt-6.1-terra",
        ]
        self.write(
            "frontend/src/components/CodexConfigModal.tsx",
            "export const CODEX_MODEL_PRESETS = [\n"
            + "".join(f"  '{m}',\n" for m in presets)
            + "] as const;\n"
            + "const u = '/backend-api/codex/models';\n",
        )
        self.write(
            "backend/crates/apicloud-server/assets/codex-apicloud-setup.sh",
            "# backend-api/codex/models\n"
            + "".join(
                f'  printf "  %b{i})%b {m}\\n"\n' for i, m in enumerate(presets, 1)
            )
            + "".join(
                f'      {i}) SELECTED_MODEL="{m}"; break ;;\n'
                for i, m in enumerate(presets, 1)
            ),
        )
        import json

        self.write(
            "backend/assets/codex_defaults.json",
            json.dumps({"models": [{"id": m} for m in presets]}),
        )
        if raw_fetch:
            self.write("frontend/src/pages/Bad.tsx", "fetch('/api/v1/me/keys');\n")

    def test_c9_passes_valid_fixture(self) -> None:
        self._seed_c9()
        self.assertEqual(MOD.check_c9_coverage_and_codex_models_alignment(self.tmp_root), [])

    def test_c9_detects_threshold_drift_and_raw_fetch(self) -> None:
        self._seed_c9(be_lines="94.0", raw_fetch=True)
        errs = MOD.check_c9_coverage_and_codex_models_alignment(self.tmp_root)
        self.assertTrue(any("MIN_BE_LINES" in e for e in errs), errs)
        self.assertTrue(any("raw fetch" in e for e in errs), errs)

    def test_c9_detects_coverage_script_code_vs_comment_drift(self) -> None:
        self._seed_c9()
        script_path = self.tmp_root / "scripts/coverage-report.sh"
        script_path.write_text(
            script_path.read_text(encoding="utf-8").replace(
                'env_float("MIN_BE_LINES", 93.0)',
                'env_float("MIN_BE_LINES", 94.0)',
            ),
            encoding="utf-8",
        )
        errs = MOD.check_c9_coverage_and_codex_models_alignment(self.tmp_root)
        self.assertTrue(any("MIN_BE_LINES" in e for e in errs), errs)

    def test_c9_detects_extra_sixth_model_in_setup_script(self) -> None:
        self._seed_c9()
        setup_path = self.tmp_root / "backend/crates/apicloud-server/assets/codex-apicloud-setup.sh"
        setup_path.write_text(
            setup_path.read_text(encoding="utf-8")
            + '  printf "  %b6)%b gpt-5.4\\n"\n'
            + '      6) SELECTED_MODEL="gpt-5.4"; break ;;\n',
            encoding="utf-8",
        )
        errs = MOD.check_c9_coverage_and_codex_models_alignment(self.tmp_root)
        self.assertTrue(any("setup.sh menu numbering order drift" in e for e in errs), errs)
        self.assertTrue(any("setup.sh case numbering order drift" in e for e in errs), errs)
        self.assertTrue(any("modal vs setup.sh menu" in e for e in errs), errs)
        self.assertTrue(any("modal vs setup.sh case" in e for e in errs), errs)


class TestC10ShellPortabilityAndLint(_TempRepoMixin):
    _SETUP_REL = "backend/crates/apicloud-server/assets/codex-apicloud-setup.sh"

    def _valid_script(self, body: str = "") -> str:
        return (
            "#!/usr/bin/env bash\n"
            "set -euo pipefail\n"
            "helper() {\n"
            "  local x=\"\"\n"
            "  x=\"$(echo ok)\"\n"
            "  case \"${x}\" in\n"
            "    [~]/*) printf '%s\\n' \"${x}\" ;;\n"
            "    *) : ;;\n"
            "  esac\n"
            "}\n"
            f"{body}\n"
        )

    def test_c10_passes_valid_bash32_script_and_skips_comments_and_heredocs(self) -> None:
        self.write(
            self._SETUP_REL,
            self._valid_script(
                "# local ignored=$(echo bad)\n"
                "# declare -A ignored\n"
                "cat <<'EOF'\n"
                "local x=$(not bash)\n"
                "declare -A map\n"
                "mapfile -t arr\n"
                "echo hi &>> /tmp/x\n"
                "\"~/'*)\n"
                "EOF\n"
            ),
        )
        self.write("scripts/ok.sh", self._valid_script())
        self.assertEqual(MOD.check_c10_shell_portability_and_lint(self.tmp_root), [])

    def test_c10_detects_sc2088_quoted_tilde_in_case_pattern(self) -> None:
        self.write(
            self._SETUP_REL,
            "#!/usr/bin/env bash\n"
            "case \"$1\" in\n"
            "  \"~/\"*) echo home ;;\n"
            "esac\n",
        )
        errs = MOD.check_c10_shell_portability_and_lint(self.tmp_root)
        self.assertTrue(any("SC2088" in e and self._SETUP_REL in e for e in errs), errs)

        self.write(
            "scripts/single_quote_tilde.sh",
            "#!/usr/bin/env bash\n"
            "case \"$1\" in\n"
            "  '~/'*) echo home ;;\n"
            "esac\n",
        )
        errs = MOD.check_c10_shell_portability_and_lint(self.tmp_root)
        self.assertTrue(
            any("SC2088" in e and "scripts/single_quote_tilde.sh" in e for e in errs),
            errs,
        )

    def test_c10_detects_sc2155_local_command_subst(self) -> None:
        self.write(self._SETUP_REL, self._valid_script())
        self.write(
            "scripts/bad_local.sh",
            "#!/usr/bin/env bash\n"
            "f() {\n"
            "  local x=$(echo bad)\n"
            "  printf '%s\\n' \"${x}\"\n"
            "}\n",
        )
        errs = MOD.check_c10_shell_portability_and_lint(self.tmp_root)
        self.assertTrue(any("SC2155" in e and "scripts/bad_local.sh:3" in e for e in errs), errs)

    def test_c10_detects_bash32_forbidden_features(self) -> None:
        self.write(self._SETUP_REL, self._valid_script())
        self.write(
            "scripts/bad_declare.sh",
            "#!/usr/bin/env bash\ndeclare -A m\n",
        )
        self.write(
            "scripts/bad_mapfile.sh",
            "#!/usr/bin/env bash\nmapfile -t a < /dev/null\n",
        )
        self.write(
            "scripts/bad_append.sh",
            "#!/usr/bin/env bash\necho hi &>> /dev/null\n",
        )
        errs = MOD.check_c10_shell_portability_and_lint(self.tmp_root)
        self.assertTrue(any("declare -A" in e and "bad_declare.sh" in e for e in errs), errs)
        self.assertTrue(any("mapfile" in e and "bad_mapfile.sh" in e for e in errs), errs)
        self.assertTrue(any("&>>" in e and "bad_append.sh" in e for e in errs), errs)

    def test_c10_detects_bash_syntax_error(self) -> None:
        self.write(self._SETUP_REL, self._valid_script())
        self.write(
            "scripts/syntax_err.sh",
            "#!/usr/bin/env bash\nif [ 1 -eq 1 ]; then\n  echo missing_fi\n",
        )
        errs = MOD.check_c10_shell_portability_and_lint(self.tmp_root)
        self.assertTrue(
            any("bash -n syntax check failed" in e and "syntax_err.sh" in e for e in errs),
            errs,
        )

    def test_c10_skips_backslash_escaped_heredoc_delimiter(self) -> None:
        self.write(
            self._SETUP_REL,
            self._valid_script(
                "cat <<\\EOF\n"
                "local x=$(not bash)\n"
                "declare -A map\n"
                "mapfile -t arr\n"
                "echo hi &>> /tmp/x\n"
                "case \"$1\" in\n"
                "  \"~/\"*) echo ignored ;;\n"
                "esac\n"
                "EOF\n"
            ),
        )
        self.assertEqual(MOD.check_c10_shell_portability_and_lint(self.tmp_root), [])

    def test_c10_case_in_keyword_ignores_quoted_in(self) -> None:
        self.write(
            self._SETUP_REL,
            self._valid_script(
                "case \"${1:-} in bar\" in\n"
                "  [~]/*) echo ok ;;\n"
                "  *) : ;;\n"
                "esac\n"
            ),
        )
        self.assertEqual(MOD.check_c10_shell_portability_and_lint(self.tmp_root), [])

        self.write(
            "scripts/bad_quoted_in_case.sh",
            "#!/usr/bin/env bash\n"
            "case \"${1:-} in bar\" in \"~/\"*) echo bad ;; esac\n",
        )
        errs = MOD.check_c10_shell_portability_and_lint(self.tmp_root)
        self.assertTrue(
            any("SC2088" in e and "scripts/bad_quoted_in_case.sh:2" in e for e in errs),
            errs,
        )

    def test_c10_real_repo_scripts_pass(self) -> None:
        self.assertEqual(MOD.check_c10_shell_portability_and_lint(REPO_ROOT), [])


if __name__ == "__main__":
    unittest.main()
