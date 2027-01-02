import { type FormEvent, type KeyboardEvent, useEffect, useRef, useState } from 'react';
import { keepPreviousData, useQuery, useQueryClient } from '@tanstack/react-query';
import {
  ChevronDown,
  ChevronLeft,
  ChevronRight,
  ChevronUp,
  Copy,
  Eye,
  FileText,
  Info,
  Mail,
  RefreshCw,
  RotateCcw,
  Save,
  Search,
  Shield,
  Sliders,
  X,
} from 'lucide-react';
import { apiFetch, getStoredToken, removeSnapshot } from '../api/client';
import { EmptyState } from '../components/EmptyState';
import { ErrorDiagnosticModal } from '../components/ErrorDiagnosticModal';
import { RelativeTime } from '../components/RelativeTime';
import { Switch } from '../components/Switch';
import { useToast } from '../components/ToastProvider';
import type {
  AccountItem,
  ApiKeyItem,
  AuditLogItem,
  ErrorLogItem,
  GroupItem,
  RuntimeSettingsResponse,
  UsageLogItem,
} from '../types';
import {
  classifySlaBadge,
  DIAGNOSTIC_CATEGORY_OPTIONS,
  DIAGNOSTIC_STATUS_OPTIONS,
  diagnosticToneBadgeClass,
  getErrorCategoryMeta,
  getErrorPhaseMeta,
  hasActiveTextSelection,
  resolveErrorCategoryCode,
  summarizeUserAgent,
} from '../utils/errorDiagnostics';
import { copyToClipboard, formatCompactNumber, formatDurationMs, formatUsd } from '../utils/format';
import { META_STALE_TIME } from '../utils/prefetch';

interface SimAccount {
  account_id: number;
  account_name: string;
  priority: number;
  probability: number;
  load_rate: number;
}

const USAGE_PAGE_SIZE = 30;
const LOG_PAGE_SIZE = 50;
const MONITOR_RANGES = ['3h', '12h', '24h', '3d'] as const;
const DEFAULT_CURATED_MONITOR_MODELS = [
  'gpt-6.3-astra',
  'gpt-6.2-astra',
  'gpt-6.2-sol',
  'gpt-6.1-sol',
  'gpt-6.1-terra',
  'gpt-6-astra',
  'gpt-6-sol',
  'gpt-6-luna',
] as const;

type AdminLogTab = 'usage' | 'errors' | 'audit';
const ADMIN_LOG_TABS: readonly AdminLogTab[] = ['usage', 'errors', 'audit'];

function readAdminLogTabFromLocation(): AdminLogTab {
  if (typeof window === 'undefined') return 'usage';
  const raw = new URLSearchParams(window.location.search).get('tab');
  if (raw === 'errors' || raw === 'audit') return raw;
  return 'usage';
}

function parseBoundedInt(raw: string, min: number, max: number): number | null {
  const trimmed = raw.trim();
  if (!trimmed) return null;
  const n = Number(trimmed);
  if (!Number.isInteger(n) || n < min || n > max) return null;
  return n;
}

export function AdminSettingsLogsPage({ mode }: { mode: 'settings' | 'logs' }) {
  return mode === 'settings' ? <AdminSettingsView /> : <AdminLogsView />;
}

function AdminSettingsView() {
  const qc = useQueryClient();
  const toast = useToast();
  const hasToken = Boolean(getStoredToken());

  // Registration section draft + dirty tracking (prevents cross-form clobbering, R2-100)
  const [domainsText, setDomainsText] = useState('');
  const [regEnabled, setRegEnabled] = useState(true);
  const [regDirty, setRegDirty] = useState(false);
  const regEditSeqRef = useRef(0);
  const markRegDirty = () => {
    regEditSeqRef.current += 1;
    setRegDirty(true);
  };

  // Runtime section draft + dirty tracking
  const [logLevel, setLogLevel] = useState('info');
  const [publicStatusEnabled, setPublicStatusEnabled] = useState(true);
  const [curatedModelsText, setCuratedModelsText] = useState('');
  const [enforceAllowedClients, setEnforceAllowedClients] = useState(true);
  const [enforceCodexCliOnly, setEnforceCodexCliOnly] = useState(false);
  const [defaultFingerprintMode, setDefaultFingerprintMode] = useState('off');
  const [adaptiveConcurrency, setAdaptiveConcurrency] = useState(true);
  const [defaultPause5h, setDefaultPause5h] = useState('0');
  const [defaultPause7d, setDefaultPause7d] = useState('80');
  const [weightedEnabled, setWeightedEnabled] = useState(true);
  const [weightPriority, setWeightPriority] = useState('3.0');
  const [weightLoad, setWeightLoad] = useState('2.0');
  const [showAdvancedTransport, setShowAdvancedTransport] = useState(false);
  const [canonicalClientVersion, setCanonicalClientVersion] = useState('0.180.0');
  const [firstOutputTimeout, setFirstOutputTimeout] = useState('45');
  const [highReasoningFirstOutputTimeout, setHighReasoningFirstOutputTimeout] = useState('120');
  const [wsIngressMultiplier, setWsIngressMultiplier] = useState('4');
  const [cdRateLimit429, setCdRateLimit429] = useState('60');
  const [cdOverload529, setCdOverload529] = useState('180');
  const [cdRetryAfterMax, setCdRetryAfterMax] = useState('300');
  const [cdProxyAuth, setCdProxyAuth] = useState('600');
  const [cdReachability, setCdReachability] = useState('30');
  const [cdH2Threshold, setCdH2Threshold] = useState('2');
  const [cdH2Window, setCdH2Window] = useState('60');
  const [cdH2Ttl, setCdH2Ttl] = useState('600');
  const [runtimeDirty, setRuntimeDirty] = useState(false);
  const runtimeEditSeqRef = useRef(0);
  const markRuntimeDirty = () => {
    runtimeEditSeqRef.current += 1;
    setRuntimeDirty(true);
  };

  const [simGroupId, setSimGroupId] = useState<string>('');
  const [simResult, setSimResult] = useState<SimAccount[] | null>(null);
  const [simBusy, setSimBusy] = useState(false);
  const simBusyRef = useRef(false);
  const [savingReg, setSavingReg] = useState(false);
  const savingRegRef = useRef(false);
  const [savingRuntime, setSavingRuntime] = useState(false);
  const savingRuntimeRef = useRef(false);

  const {
    data: settings,
    isError: settingsError,
    error: settingsErrObj,
    refetch: refetchSettings,
  } = useQuery<RuntimeSettingsResponse>({
    queryKey: ['admin-settings'],
    queryFn: ({ signal }) => apiFetch<RuntimeSettingsResponse>('/api/v1/admin/settings', { signal }),
    enabled: hasToken,
    staleTime: META_STALE_TIME,
  });

  const { data: groups = [] } = useQuery<GroupItem[]>({
    queryKey: ['admin-groups'],
    queryFn: async ({ signal }) =>
      (await apiFetch<{ groups: GroupItem[] }>('/api/v1/admin/groups', { signal })).groups ?? [],
    enabled: hasToken,
    staleTime: META_STALE_TIME,
  });

  // Sync simGroupId and clear stale simResult when groups list changes (R2-172)
  useEffect(() => {
    if (groups.length === 0) {
      if (simGroupId !== '') {
        setSimGroupId('');
        setSimResult(null);
      }
      return;
    }
    if (!simGroupId || !groups.some((g) => String(g.id) === simGroupId)) {
      setSimGroupId(String(groups[0].id));
      setSimResult(null);
    }
  }, [groups, simGroupId]);

  // Hydrate each section independently so saving one form never overwrites the other's unsaved draft (R2-100)
  useEffect(() => {
    if (!settings) return;
    if (!regDirty) {
      const reg = settings.registration ?? {};
      setRegEnabled(reg.enabled ?? true);
      setDomainsText((reg.allowed_email_domains ?? []).join('\n'));
    }
    if (!runtimeDirty) {
      const sch = settings.scheduler ?? {};
      const codex = settings.codex_client ?? {};
      const qap = settings.quota_auto_pause ?? {};
      const cd = settings.cooldowns ?? {};
      setLogLevel(String(settings.log_level ?? 'info'));
      setPublicStatusEnabled(settings.public_status_enabled !== false);
      const curated = Array.isArray(settings.curated_monitor_models)
        ? settings.curated_monitor_models
        : [];
      setCuratedModelsText(curated.join(', '));
      setEnforceAllowedClients(codex.enforce_allowed_clients ?? true);
      setEnforceCodexCliOnly(codex.enforce_codex_cli_only ?? false);
      setDefaultFingerprintMode(codex.default_fingerprint_mode ?? 'off');
      if (codex.canonical_client_version != null) {
        setCanonicalClientVersion(codex.canonical_client_version);
      }
      if (codex.first_output_timeout_seconds != null) {
        setFirstOutputTimeout(String(codex.first_output_timeout_seconds));
      }
      if (codex.high_reasoning_first_output_timeout_seconds != null) {
        setHighReasoningFirstOutputTimeout(String(codex.high_reasoning_first_output_timeout_seconds));
      }
      if (codex.ws_ingress_max_conns_multiplier != null) {
        setWsIngressMultiplier(String(codex.ws_ingress_max_conns_multiplier));
      }
      if (cd.rate_limit_429_default_seconds != null) {
        setCdRateLimit429(String(cd.rate_limit_429_default_seconds));
      }
      if (cd.overload_529_default_seconds != null) {
        setCdOverload529(String(cd.overload_529_default_seconds));
      }
      if (cd.retry_after_max_seconds != null) {
        setCdRetryAfterMax(String(cd.retry_after_max_seconds));
      }
      if (cd.proxy_auth_cooldown_seconds != null) {
        setCdProxyAuth(String(cd.proxy_auth_cooldown_seconds));
      }
      if (cd.reachability_cooldown_seconds != null) {
        setCdReachability(String(cd.reachability_cooldown_seconds));
      }
      if (cd.h2_fallback_error_threshold != null) {
        setCdH2Threshold(String(cd.h2_fallback_error_threshold));
      }
      if (cd.h2_fallback_window_seconds != null) {
        setCdH2Window(String(cd.h2_fallback_window_seconds));
      }
      if (cd.h2_fallback_ttl_seconds != null) {
        setCdH2Ttl(String(cd.h2_fallback_ttl_seconds));
      }
      if (qap.default_threshold_5h != null) setDefaultPause5h(String(qap.default_threshold_5h));
      if (qap.default_threshold_7d != null) setDefaultPause7d(String(qap.default_threshold_7d));
      setWeightedEnabled(sch.weighted_enabled ?? true);
      setAdaptiveConcurrency(sch.adaptive_concurrency_enabled ?? true);
      if (sch.weight_priority != null) setWeightPriority(String(sch.weight_priority));
      if (sch.weight_load != null) setWeightLoad(String(sch.weight_load));
    }
  }, [regDirty, runtimeDirty, settings]);

  const saveRegistrationDomains = async (e: FormEvent) => {
    e.preventDefault();
    if (savingRegRef.current) return;
    const savedSeq = regEditSeqRef.current;
    savingRegRef.current = true;
    setSavingReg(true);
    try {
      const domains = domainsText
        .split(/[,;\n\s]+/)
        .map((s) => s.trim())
        .filter(Boolean);
      await apiFetch('/api/v1/admin/settings/registration', {
        method: 'PUT',
        body: JSON.stringify({ enabled: regEnabled, allowed_email_domains: domains }),
      });
      // Await fresh settings cache before clearing dirty flag; keep dirty if refetch fails or user edited in-flight (FE-06)
      let refetched = false;
      try {
        await qc.refetchQueries({ queryKey: ['admin-settings'] }, { throwOnError: true });
        refetched = true;
      } catch {
        // Keep form values intact when follow-up refetch fails
      }
      if (refetched && regEditSeqRef.current === savedSeq) {
        setRegDirty(false);
      }
      void qc.invalidateQueries({ queryKey: ['public-settings'] });
      void qc.invalidateQueries({ queryKey: ['admin-overview'] });
      toast.success('企业邮箱注册域名白名单已持久化写入数据库并实时生效');
    } catch (ex) {
      toast.error(ex, '保存注册域名策略失败');
    } finally {
      savingRegRef.current = false;
      setSavingReg(false);
    }
  };

  const saveRuntimeSettings = async () => {
    if (!settings || savingRuntimeRef.current) return;
    const p5 = defaultPause5h.trim() === '' ? Number.NaN : Number(defaultPause5h);
    const p7 = defaultPause7d.trim() === '' ? Number.NaN : Number(defaultPause7d);
    if (!Number.isFinite(p5) || p5 < 0 || p5 > 100 || !Number.isFinite(p7) || p7 < 0 || p7 > 100) {
      toast.error(new Error('全局配额暂停阈值需在 0–100 之间（0 表示关闭该窗口自动暂停，不可留空）'));
      return;
    }
    const wp = weightPriority.trim() === '' ? Number.NaN : Number(weightPriority);
    const wl = weightLoad.trim() === '' ? Number.NaN : Number(weightLoad);
    if (!Number.isFinite(wp) || wp < 0 || wp > 100 || !Number.isFinite(wl) || wl < 0 || wl > 100) {
      toast.error(new Error('优先级权重与负载权重需为 0–100 之间的合法数值'));
      return;
    }
    const trimmedVer = canonicalClientVersion.trim();
    if (!trimmedVer || trimmedVer.length > 64) {
      setShowAdvancedTransport(true);
      toast.error(new Error('Codex 规范客户端版本号长度需在 1–64 个字符之间'));
      return;
    }
    const firstOutSec = parseBoundedInt(firstOutputTimeout, 5, 900);
    if (firstOutSec === null) {
      setShowAdvancedTransport(true);
      toast.error(new Error('「常规首字超时」需为 5–900 之间的整数'));
      return;
    }
    const highFirstOutSec = parseBoundedInt(highReasoningFirstOutputTimeout, 10, 1800);
    if (highFirstOutSec === null) {
      setShowAdvancedTransport(true);
      toast.error(new Error('「高思考首字超时」需为 10–1800 之间的整数'));
      return;
    }
    const wsIngressMult = parseBoundedInt(wsIngressMultiplier, 1, 16);
    if (wsIngressMult === null) {
      setShowAdvancedTransport(true);
      toast.error(new Error('「WS 入站连接乘数」需为 1–16 之间的整数'));
      return;
    }
    const cooldownFields = [
      { key: 'rate_limit_429_default_seconds', label: '429 默认冷却', raw: cdRateLimit429, min: 1, max: 86_400 },
      { key: 'overload_529_default_seconds', label: '529 / 过载冷却', raw: cdOverload529, min: 1, max: 86_400 },
      { key: 'retry_after_max_seconds', label: 'Retry-After 上限', raw: cdRetryAfterMax, min: 1, max: 86_400 },
      { key: 'proxy_auth_cooldown_seconds', label: '代理鉴权冷却', raw: cdProxyAuth, min: 5, max: 86_400 },
      { key: 'reachability_cooldown_seconds', label: '连通性冷却', raw: cdReachability, min: 1, max: 3600 },
      { key: 'h2_fallback_error_threshold', label: 'H2 降级错误阈值', raw: cdH2Threshold, min: 1, max: 100 },
      { key: 'h2_fallback_window_seconds', label: 'H2 降级统计窗口', raw: cdH2Window, min: 10, max: 3600 },
      { key: 'h2_fallback_ttl_seconds', label: 'H2→H1 降级保持', raw: cdH2Ttl, min: 10, max: 86_400 },
    ] as const;
    const parsedCooldowns: Record<string, number> = {};
    for (const f of cooldownFields) {
      const parsed = parseBoundedInt(f.raw, f.min, f.max);
      if (parsed === null) {
        setShowAdvancedTransport(true);
        toast.error(new Error(`「${f.label}」需为 ${f.min}–${f.max} 之间的整数`));
        return;
      }
      parsedCooldowns[f.key] = parsed;
    }
    const curatedModels = curatedModelsText
      .split(/[,;\n\s]+/)
      .map((s) => s.trim())
      .filter(Boolean);

    const savedSeq = runtimeEditSeqRef.current;
    savingRuntimeRef.current = true;
    setSavingRuntime(true);
    try {
      const patch = {
        log_level: logLevel,
        public_status_enabled: publicStatusEnabled,
        curated_monitor_models: curatedModels,
        codex_client: {
          ...settings.codex_client,
          enforce_allowed_clients: enforceAllowedClients,
          enforce_codex_cli_only: enforceCodexCliOnly,
          default_fingerprint_mode: defaultFingerprintMode,
          canonical_client_version: trimmedVer,
          first_output_timeout_seconds: firstOutSec,
          high_reasoning_first_output_timeout_seconds: highFirstOutSec,
          ws_ingress_max_conns_multiplier: wsIngressMult,
        },
        cooldowns: {
          ...settings.cooldowns,
          ...parsedCooldowns,
        },
        quota_auto_pause: {
          ...settings.quota_auto_pause,
          default_threshold_5h: p5,
          default_threshold_7d: p7,
        },
        scheduler: {
          ...settings.scheduler,
          weighted_enabled: weightedEnabled,
          adaptive_concurrency_enabled: adaptiveConcurrency,
          weight_priority: wp,
          weight_load: wl,
        },
      };
      await apiFetch('/api/v1/admin/settings', { method: 'PUT', body: JSON.stringify(patch) });
      // Purge stale channel-monitor local snapshots & await fresh settings before clearing dirty (FE-06)
      for (const r of MONITOR_RANGES) {
        removeSnapshot(`channel-monitor:${r}`);
      }
      let refetched = false;
      try {
        await qc.refetchQueries({ queryKey: ['admin-settings'] }, { throwOnError: true });
        refetched = true;
      } catch {
        // Keep form values intact when follow-up refetch fails
      }
      if (refetched && runtimeEditSeqRef.current === savedSeq) {
        setRuntimeDirty(false);
      }
      void qc.invalidateQueries({ queryKey: ['admin-accounts'] });
      void qc.invalidateQueries({ queryKey: ['admin-overview'] });
      void qc.invalidateQueries({ queryKey: ['public-settings'] });
      void qc.invalidateQueries({ queryKey: ['channel-monitor'] });
      toast.success('运行时设置已保存并热生效（含公开状态页策略、全局配额暂停阈值与日志级别重载）');
    } catch (ex) {
      toast.error(ex, '保存运行时设置失败');
    } finally {
      savingRuntimeRef.current = false;
      setSavingRuntime(false);
    }
  };

  const runSimulation = async () => {
    if (simBusyRef.current) return;
    const wp = weightPriority.trim() === '' ? Number.NaN : Number(weightPriority);
    const wl = weightLoad.trim() === '' ? Number.NaN : Number(weightLoad);
    if (!Number.isFinite(wp) || wp < 0 || wp > 100 || !Number.isFinite(wl) || wl < 0 || wl > 100) {
      toast.error(new Error('优先级权重与负载权重需为 0–100 之间的合法数值'));
      return;
    }
    const targetGid = simGroupId ? Number(simGroupId) : (groups[0]?.id ?? 1);
    simBusyRef.current = true;
    setSimBusy(true);
    try {
      const res = await apiFetch<{ accounts: SimAccount[] }>('/api/v1/admin/scheduler/simulate', {
        method: 'POST',
        body: JSON.stringify({
          group_id: targetGid,
          scheduler: {
            ...settings?.scheduler,
            weighted_enabled: weightedEnabled,
            weight_priority: wp,
            weight_load: wl,
          },
        }),
      });
      setSimResult(res.accounts ?? []);
      if ((res.accounts ?? []).length === 0) {
        toast.toast('当前路由池暂无可调度的活跃 OpenAI 账号', 'info');
      }
    } catch (ex) {
      toast.error(ex, '试算流量分配比例失败');
    } finally {
      simBusyRef.current = false;
      setSimBusy(false);
    }
  };

  return (
    <div className="flex flex-col gap-6 max-w-4xl">
        <div>
          <h1 className="text-[24px] font-semibold tracking-tight">系统设置与调度</h1>
          <p className="text-[13px] text-[var(--text-secondary)] mt-0.5">
            全站唯一配置中心（PostgreSQL <code className="font-mono-num px-1 py-0.5 rounded bg-[var(--bg-surface-alt)]">settings</code> 表持久化 + Redis Pub/Sub 集群实时热同步）
          </p>
        </div>

        {settingsError && (
          <div
            role="alert"
            className="rounded-xl border border-[var(--sem-red)] bg-[var(--sem-red-bg)] px-4 py-3 text-[13px] text-[var(--sem-red)] flex items-center justify-between gap-3"
          >
            <span>加载系统配置失败：{settingsErrObj instanceof Error ? settingsErrObj.message : '请重试'}</span>
            <button type="button" onClick={() => void refetchSettings()} className="underline font-medium cursor-pointer shrink-0">
              重试
            </button>
          </div>
        )}

        <form onSubmit={saveRegistrationDomains} className="g-card p-5 flex flex-col gap-4">
          <div className="flex items-center gap-2 text-[15px] font-semibold">
            <Mail className="w-4 h-4 text-[var(--brand-primary)]" />
            邮箱自助注册准入白名单（仅管理员可写入数据库）
          </div>
          <p className="text-[12px] text-[var(--text-secondary)]">
            每行一个或逗号分隔允许自助注册的企业邮箱域名（如 <code className="font-mono-num">example.com</code>）。留空时系统将安全拒绝一切自助注册请求（Fail-Closed）。
          </p>
          <div className="flex items-center justify-between gap-4">
            <span className="text-[13px]">开启企业邮箱自助注册</span>
            <Switch
              checked={regEnabled}
              onChange={(v) => {
                setRegEnabled(v);
                markRegDirty();
              }}
              ariaLabel="开启企业邮箱自助注册"
            />
          </div>
          <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
            允许注册的邮箱域名列表（支持多行粘贴）
            <textarea
              rows={3}
              value={domainsText}
              onChange={(e) => {
                setDomainsText(e.target.value);
                markRegDirty();
              }}
              placeholder={`每行一个或逗号分隔，例如：\ncompany.com\ncorp.example.org`}
              className="g-input font-mono-num text-[13px] resize-y"
            />
          </label>
          <button
            type="submit"
            disabled={savingReg || !settings}
            className="g-btn-primary px-4 py-2 text-[13px] self-start inline-flex items-center gap-1.5 cursor-pointer disabled:opacity-50"
          >
            <Save className="w-4 h-4" /> {savingReg ? '保存中…' : '保存注册域名策略'}
          </button>
        </form>

        <div className="g-card p-5 flex flex-col gap-4">
          <div className="flex items-center gap-2 text-[15px] font-semibold">
            <Sliders className="w-4 h-4 text-[var(--brand-primary)]" />
            加权无放回调度、公开状态页与动态日志级别
          </div>
          <div className="grid grid-cols-1 md:grid-cols-3 gap-3">
            <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]" title="内部配置键：weight_priority">
              优先级权重
              <input
                type="number"
                step="any"
                min="0"
                max="100"
                value={weightPriority}
                onChange={(e) => {
                  setWeightPriority(e.target.value);
                  markRuntimeDirty();
                }}
                className="g-input font-mono-num text-[13px]"
              />
            </label>
            <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]" title="内部配置键：weight_load">
              负载权重
              <input
                type="number"
                step="any"
                min="0"
                max="100"
                value={weightLoad}
                onChange={(e) => {
                  setWeightLoad(e.target.value);
                  markRuntimeDirty();
                }}
                className="g-input font-mono-num text-[13px]"
              />
            </label>
            <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
              运行时日志级别（免重启热切换）
              <select
                value={logLevel}
                onChange={(e) => {
                  setLogLevel(e.target.value);
                  markRuntimeDirty();
                }}
                className="g-input text-[13px]"
              >
                <option value="error">error</option>
                <option value="warn">warn</option>
                <option value="info">info</option>
                <option value="debug">debug</option>
                <option value="trace">trace</option>
              </select>
            </label>
          </div>
          <div className="flex items-center justify-between gap-4">
            <span className="text-[13px]">启用平滑加权调度（关闭时回退严格优先级）</span>
            <Switch
              checked={weightedEnabled}
              onChange={(v) => {
                setWeightedEnabled(v);
                markRuntimeDirty();
              }}
              ariaLabel="启用平滑加权调度"
            />
          </div>
          <div className="flex items-center justify-between gap-4">
            <div>
              <div className="text-[13px] font-medium">503 / 高报错账号自适应软降并发</div>
              <div className="text-[12px] text-[var(--text-secondary)]">
                当账号连续触发 503 Overloaded 或报错率 ≥ 25% 时，自动临时减半其调度并发（最低降至 1）并立即触发粘性会话逃逸；恢复成功后自动回升。
              </div>
            </div>
            <Switch
              checked={adaptiveConcurrency}
              onChange={(v) => {
                setAdaptiveConcurrency(v);
                markRuntimeDirty();
              }}
              ariaLabel="503 / 高报错账号自适应软降并发"
            />
          </div>

          {/* Public status monitor settings (R2-099) */}
          <div className="pt-3 border-t border-[var(--border-hairline)] flex flex-col gap-3">
            <div className="text-[13px] font-semibold">公开状态监控页策略</div>
            <div className="flex items-center justify-between gap-4">
              <div>
                <div className="text-[13px] font-medium">开放未登录公共通道状态页</div>
                <div className="text-[12px] text-[var(--text-secondary)]">
                  关闭后 `/api/v1/public/channel-monitor` 将返回 403，未登录访客无法查看通道健康矩阵。
                </div>
              </div>
              <Switch
                checked={publicStatusEnabled}
                onChange={(v) => {
                  setPublicStatusEnabled(v);
                  markRuntimeDirty();
                }}
                ariaLabel="开放未登录公共通道状态页"
              />
            </div>
            <div className="flex flex-col gap-1">
              <div className="flex flex-wrap items-center justify-between gap-2 text-[12px] text-[var(--text-secondary)]">
                <label htmlFor="curated-monitor-models-input">
                  推荐展示的核心监控模型（逗号或换行分隔；留空将清空公共监控页展示列表）
                </label>
                <button
                  type="button"
                  onClick={() => {
                    setCuratedModelsText(DEFAULT_CURATED_MONITOR_MODELS.join(', '));
                    markRuntimeDirty();
                  }}
                  className="text-[11px] text-[var(--brand-primary)] hover:underline font-medium cursor-pointer shrink-0"
                >
                  恢复内置默认模型
                </button>
              </div>
              <input
                id="curated-monitor-models-input"
                value={curatedModelsText}
                onChange={(e) => {
                  setCuratedModelsText(e.target.value);
                  markRuntimeDirty();
                }}
                placeholder="例如：gpt-6.3-astra, gpt-6.2-sol, gpt-5.4"
                className="g-input font-mono-num text-[13px]"
              />
            </div>
          </div>

          <div className="pt-3 border-t border-[var(--border-hairline)] flex flex-col gap-3">
            <div className="text-[13px] font-semibold">API 客户端访问控制</div>
            <div className="flex items-center justify-between gap-4">
              <div>
                <div className="text-[13px] font-medium">仅允许 Codex 官方客户端 / OpenAI SDK 访问</div>
                <div className="text-[12px] text-[var(--text-secondary)]">
                  默认开启。只放行 Codex 官方客户端（CLI / Desktop / Computer Use 等）与 OpenAI 官方 SDK，拒绝 Claude Code、浏览器、curl 等其他客户端。
                </div>
              </div>
              <Switch
                checked={enforceAllowedClients}
                onChange={(v) => {
                  setEnforceAllowedClients(v);
                  markRuntimeDirty();
                }}
                ariaLabel="仅允许 Codex 官方客户端 / OpenAI SDK 访问"
              />
            </div>
            <div className="flex items-center justify-between gap-4">
              <div>
                <div className="text-[13px] font-medium">严格模式：全局仅允许 Codex 官方客户端</div>
                <div className="text-[12px] text-[var(--text-secondary)]">
                  默认关闭。开启后连 OpenAI SDK 也会拦截，只放行 Codex 官方客户端（用于风控收紧期保号）；关闭时以各账号独立开关为准。
                </div>
              </div>
              <Switch
                checked={enforceCodexCliOnly}
                onChange={(v) => {
                  setEnforceCodexCliOnly(v);
                  markRuntimeDirty();
                }}
                ariaLabel="严格模式：全局仅允许 Codex 官方客户端"
              />
            </div>
            <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)] pt-1">
              <span className="text-[13px] font-medium text-[var(--text-primary)]">
                全局默认设备指纹收敛策略（单账号可独立覆盖）
              </span>
              <select
                value={defaultFingerprintMode}
                onChange={(e) => {
                  setDefaultFingerprintMode(e.target.value);
                  markRuntimeDirty();
                }}
                className="g-input text-[13px] mt-0.5"
              >
                <option value="off">关闭（off — 默认显式关闭，避免对存量账号产生额外指纹改写）</option>
                <option value="device">仅收敛设备 ID（device — 1 台随机设备 + 多会话，多人共享池推荐）</option>
                <option value="session">收敛设备与会话（session — 1 设备 1 会话 + 每客户端独立线程）</option>
                <option value="full">完全收敛（full — 1 设备 1 会话 1 线程）</option>
              </select>
            </label>
          </div>

          <div className="pt-3 border-t border-[var(--border-hairline)] flex flex-col gap-3">
            <div>
              <div className="text-[13px] font-semibold">全局 OpenAI 账号配额自动暂停默认阈值（%）</div>
              <div className="text-[12px] text-[var(--text-secondary)] mt-0.5">
                未单独设置暂停线的 OAuth 账号将继承这里的全局默认值。填 <code className="font-mono-num">0</code> 表示关闭自动暂停；配额窗口重置后自动恢复调度。
              </div>
            </div>
            <div className="grid grid-cols-1 sm:grid-cols-2 gap-3">
              <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
                全局默认 5h 窗口暂停线（%，0 = 不暂停）
                <input
                  type="number"
                  min="0"
                  max="100"
                  step="any"
                  value={defaultPause5h}
                  onChange={(e) => {
                    setDefaultPause5h(e.target.value);
                    markRuntimeDirty();
                  }}
                  className="g-input font-mono-num text-[13px]"
                />
              </label>
              <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
                全局默认 7d 窗口暂停线（%，默认 80）
                <input
                  type="number"
                  min="0"
                  max="100"
                  step="any"
                  value={defaultPause7d}
                  onChange={(e) => {
                    setDefaultPause7d(e.target.value);
                    markRuntimeDirty();
                  }}
                  className="g-input font-mono-num text-[13px]"
                />
              </label>
            </div>
          </div>

          <div className="pt-3 border-t border-[var(--border-hairline)] flex flex-col gap-3">
            <button
              type="button"
              aria-expanded={showAdvancedTransport}
              onClick={() => setShowAdvancedTransport((prev) => !prev)}
              className="flex items-center justify-between gap-2 text-left cursor-pointer group"
            >
              <div className="flex items-center gap-2">
                <Shield className="w-4 h-4 text-[var(--brand-primary)] shrink-0" />
                <div>
                  <div className="text-[13px] font-semibold group-hover:text-[var(--brand-primary)] transition-colors">
                    高级传输与防风控参数
                  </div>
                  <div className="text-[12px] text-[var(--text-secondary)]">
                    热调整 Codex 规范版本号、首字超时预算、429/529 冷却时长及代理 H2→H1 降级熔断阈值
                  </div>
                </div>
              </div>
              <span className="inline-flex items-center gap-1 text-[12px] text-[var(--text-secondary)] shrink-0">
                {showAdvancedTransport ? '收起' : '展开'}
                {showAdvancedTransport ? (
                  <ChevronUp className="w-4 h-4" />
                ) : (
                  <ChevronDown className="w-4 h-4" />
                )}
              </span>
            </button>

            {showAdvancedTransport && (
              <div className="rounded-xl border border-[var(--border-hairline)] bg-[var(--bg-surface-alt)]/40 p-4 flex flex-col gap-4">
                <div className="grid grid-cols-1 sm:grid-cols-2 lg:grid-cols-4 gap-3">
                  <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
                    Codex 规范客户端版本号
                    <input
                      maxLength={64}
                      value={canonicalClientVersion}
                      onChange={(e) => {
                        setCanonicalClientVersion(e.target.value);
                        markRuntimeDirty();
                      }}
                      className="g-input font-mono-num text-[13px] bg-[var(--bg-surface)]"
                    />
                  </label>
                  <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
                    常规首字超时（秒，5–900）
                    <input
                      type="number"
                      min="5"
                      max="900"
                      value={firstOutputTimeout}
                      onChange={(e) => {
                        setFirstOutputTimeout(e.target.value);
                        markRuntimeDirty();
                      }}
                      className="g-input font-mono-num text-[13px] bg-[var(--bg-surface)]"
                    />
                  </label>
                  <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
                    高思考首字超时（秒，10–1800）
                    <input
                      type="number"
                      min="10"
                      max="1800"
                      value={highReasoningFirstOutputTimeout}
                      onChange={(e) => {
                        setHighReasoningFirstOutputTimeout(e.target.value);
                        markRuntimeDirty();
                      }}
                      className="g-input font-mono-num text-[13px] bg-[var(--bg-surface)]"
                    />
                  </label>
                  <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
                    WS 入站连接乘数（倍，1–16）
                    <input
                      type="number"
                      min="1"
                      max="16"
                      value={wsIngressMultiplier}
                      onChange={(e) => {
                        setWsIngressMultiplier(e.target.value);
                        markRuntimeDirty();
                      }}
                      className="g-input font-mono-num text-[13px] bg-[var(--bg-surface)]"
                    />
                  </label>
                </div>

                <div className="grid grid-cols-1 sm:grid-cols-2 lg:grid-cols-4 gap-3 pt-3 border-t border-[var(--border-hairline)]">
                  <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
                    429 默认冷却（秒，1–86400）
                    <input
                      type="number"
                      min="1"
                      max="86400"
                      value={cdRateLimit429}
                      onChange={(e) => {
                        setCdRateLimit429(e.target.value);
                        markRuntimeDirty();
                      }}
                      className="g-input font-mono-num text-[13px] bg-[var(--bg-surface)]"
                    />
                  </label>
                  <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
                    529 / 过载冷却（秒，1–86400）
                    <input
                      type="number"
                      min="1"
                      max="86400"
                      value={cdOverload529}
                      onChange={(e) => {
                        setCdOverload529(e.target.value);
                        markRuntimeDirty();
                      }}
                      className="g-input font-mono-num text-[13px] bg-[var(--bg-surface)]"
                    />
                  </label>
                  <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
                    Retry-After 上限（秒，1–86400）
                    <input
                      type="number"
                      min="1"
                      max="86400"
                      value={cdRetryAfterMax}
                      onChange={(e) => {
                        setCdRetryAfterMax(e.target.value);
                        markRuntimeDirty();
                      }}
                      className="g-input font-mono-num text-[13px] bg-[var(--bg-surface)]"
                    />
                  </label>
                  <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
                    代理鉴权冷却（秒，5–86400）
                    <input
                      type="number"
                      min="5"
                      max="86400"
                      value={cdProxyAuth}
                      onChange={(e) => {
                        setCdProxyAuth(e.target.value);
                        markRuntimeDirty();
                      }}
                      className="g-input font-mono-num text-[13px] bg-[var(--bg-surface)]"
                    />
                  </label>
                  <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
                    连通性冷却（秒，1–3600）
                    <input
                      type="number"
                      min="1"
                      max="3600"
                      value={cdReachability}
                      onChange={(e) => {
                        setCdReachability(e.target.value);
                        markRuntimeDirty();
                      }}
                      className="g-input font-mono-num text-[13px] bg-[var(--bg-surface)]"
                    />
                  </label>
                  <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
                    H2 降级错误阈值（次，1–100）
                    <input
                      type="number"
                      min="1"
                      max="100"
                      value={cdH2Threshold}
                      onChange={(e) => {
                        setCdH2Threshold(e.target.value);
                        markRuntimeDirty();
                      }}
                      className="g-input font-mono-num text-[13px] bg-[var(--bg-surface)]"
                    />
                  </label>
                  <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
                    H2 降级统计窗口（秒，10–3600）
                    <input
                      type="number"
                      min="10"
                      max="3600"
                      value={cdH2Window}
                      onChange={(e) => {
                        setCdH2Window(e.target.value);
                        markRuntimeDirty();
                      }}
                      className="g-input font-mono-num text-[13px] bg-[var(--bg-surface)]"
                    />
                  </label>
                  <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
                    H2→H1 降级保持（秒，10–86400）
                    <input
                      type="number"
                      min="10"
                      max="86400"
                      value={cdH2Ttl}
                      onChange={(e) => {
                        setCdH2Ttl(e.target.value);
                        markRuntimeDirty();
                      }}
                      className="g-input font-mono-num text-[13px] bg-[var(--bg-surface)]"
                    />
                  </label>
                </div>
              </div>
            )}
          </div>

          <div className="flex flex-wrap items-center gap-2.5 pt-2">
            <button
              type="button"
              disabled={savingRuntime || !settings}
              onClick={() => void saveRuntimeSettings()}
              className="g-btn-primary px-4 py-2 text-[13px] cursor-pointer disabled:opacity-50"
            >
              {savingRuntime ? '保存中…' : '保存并热生效'}
            </button>
            <select
              value={simGroupId}
              onChange={(e) => {
                setSimGroupId(e.target.value);
                setSimResult(null);
              }}
              className="g-input py-1.5 px-3 text-[13px] w-auto"
              aria-label="选择试算目标路由池"
            >
              {groups.length === 0 ? (
                <option value="">暂无可用路由池</option>
              ) : (
                groups.map((g) => (
                  <option key={g.id} value={g.id}>
                    试算目标池：{g.name}
                  </option>
                ))
              )}
            </select>
            <button
              type="button"
              disabled={simBusy || groups.length === 0}
              onClick={() => void runSimulation()}
              className="g-btn-tonal px-4 py-2 text-[13px] cursor-pointer disabled:opacity-50"
            >
              {simBusy ? '正在试算…' : '试算流量分配比例'}
            </button>
          </div>

          {simResult !== null && (
            <div className="pt-3 border-t border-[var(--border-hairline)] flex flex-col gap-2">
              <div className="text-[12px] font-semibold text-[var(--text-secondary)]">
                账号流量分配试算结果（不影响线上流量）
              </div>
              {simResult.length === 0 ? (
                <div className="text-[12px] text-[var(--text-tertiary)] py-2">
                  该路由池内暂无可调度的活跃 OpenAI 账号，请先在「OpenAI 账号池」中绑定账号。
                </div>
              ) : (
                simResult.map((r) => (
                  <div key={r.account_id} className="flex items-center gap-3 text-[12px] font-mono-num">
                    <span title={r.account_name} className="w-40 truncate">
                      {r.account_name} (P{r.priority})
                    </span>
                    <div className="flex-1 h-2 rounded-full bg-[var(--bg-surface-alt)] overflow-hidden">
                      <div className="h-full bg-[var(--brand-primary)]" style={{ width: `${(r.probability * 100).toFixed(1)}%` }} />
                    </div>
                    <span className="w-14 text-right">{(r.probability * 100).toFixed(1)}%</span>
                  </div>
                ))
              )}
            </div>
          )}
        </div>
      </div>
  );
}

function AdminLogsView() {
  const hasToken = Boolean(getStoredToken());
  const toast = useToast();

  // Logs tab & filters
  const [logTab, setLogTab] = useState<AdminLogTab>(() => readAdminLogTabFromLocation());
  const usageTabRef = useRef<HTMLButtonElement>(null);
  const errorsTabRef = useRef<HTMLButtonElement>(null);
  const auditTabRef = useRef<HTMLButtonElement>(null);
  const [fUserId, setFUserId] = useState('');
  const [fKeyId, setFKeyId] = useState('');
  const [fModel, setFModel] = useState('');
  const [fAccountId, setFAccountId] = useState('');
  const [fGroupId, setFGroupId] = useState('');
  const [fEndpoint, setFEndpoint] = useState('');
  const [fStream, setFStream] = useState<'all' | 'true' | 'false'>('all');
  const [fRange, setFRange] = useState<'all' | '24h' | '7d' | '30d'>('7d');
  const [fPage, setFPage] = useState(1);

  const [errPage, setErrPage] = useState(1);
  const [errStatusFilter, setErrStatusFilter] = useState('');
  const [errSlaFilter, setErrSlaFilter] = useState<'' | 'true' | 'false'>('');
  const [errCategoryFilter, setErrCategoryFilter] = useState('');
  const [errSearch, setErrSearch] = useState('');
  const [debouncedErrSearch, setDebouncedErrSearch] = useState('');
  const [errRange, setErrRange] = useState<'all' | '24h' | '7d' | '30d'>('7d');
  const [selectedErr, setSelectedErr] = useState<ErrorLogItem | null>(null);

  useEffect(() => {
    const trimmed = errSearch.trim();
    if (trimmed === debouncedErrSearch) return;
    const timer = setTimeout(() => {
      setDebouncedErrSearch(trimmed);
      setErrPage(1);
    }, 300);
    return () => clearTimeout(timer);
  }, [errSearch, debouncedErrSearch]);

  useEffect(() => {
    if (typeof window === 'undefined') return;
    const syncFromLocation = () => setLogTab(readAdminLogTabFromLocation());
    window.addEventListener('popstate', syncFromLocation);
    return () => window.removeEventListener('popstate', syncFromLocation);
  }, []);

  const selectLogTab = (next: AdminLogTab) => {
    setLogTab(next);
    if (typeof window === 'undefined') return;
    const p = new URLSearchParams(window.location.search);
    if (next === 'usage') {
      p.delete('tab');
    } else {
      p.set('tab', next);
    }
    const qs = p.toString();
    const nextUrl = `${window.location.pathname}${qs ? `?${qs}` : ''}`;
    if (nextUrl !== `${window.location.pathname}${window.location.search}`) {
      window.history.replaceState(null, '', nextUrl);
    }
  };

  const handleLogTabKeyDown = (e: KeyboardEvent<HTMLButtonElement>) => {
    const idx = ADMIN_LOG_TABS.indexOf(logTab);
    let next: AdminLogTab | null = null;
    if (e.key === 'ArrowRight') {
      next = ADMIN_LOG_TABS[(idx + 1) % ADMIN_LOG_TABS.length];
    } else if (e.key === 'ArrowLeft') {
      next = ADMIN_LOG_TABS[(idx - 1 + ADMIN_LOG_TABS.length) % ADMIN_LOG_TABS.length];
    } else if (e.key === 'Home') {
      next = ADMIN_LOG_TABS[0];
    } else if (e.key === 'End') {
      next = ADMIN_LOG_TABS[ADMIN_LOG_TABS.length - 1];
    }
    if (!next) return;
    e.preventDefault();
    selectLogTab(next);
    if (next === 'usage') usageTabRef.current?.focus();
    else if (next === 'errors') errorsTabRef.current?.focus();
    else auditTabRef.current?.focus();
  };

  const [auditPage, setAuditPage] = useState(1);
  const [auditActionFilter, setAuditActionFilter] = useState('');
  const [debouncedAuditAction, setDebouncedAuditAction] = useState('');

  const [cachedAdminModels, setCachedAdminModels] = useState<string[]>([]);
  const [cachedAdminEndpoints, setCachedAdminEndpoints] = useState<string[]>([]);

  // 300ms debounce for audit action filter input (FE-09)
  useEffect(() => {
    const trimmed = auditActionFilter.trim();
    if (trimmed === debouncedAuditAction) return;
    const timer = setTimeout(() => {
      setDebouncedAuditAction(trimmed);
      setAuditPage(1);
    }, 300);
    return () => clearTimeout(timer);
  }, [auditActionFilter, debouncedAuditAction]);

  const { data: groups = [] } = useQuery<GroupItem[]>({
    queryKey: ['admin-groups'],
    queryFn: async ({ signal }) =>
      (await apiFetch<{ groups: GroupItem[] }>('/api/v1/admin/groups', { signal })).groups ?? [],
    enabled: hasToken && logTab === 'usage',
    staleTime: META_STALE_TIME,
  });

  const { data: adminUsers = [] } = useQuery<Array<{ id: number; email: string; username: string }>>({
    queryKey: ['admin-users'],
    queryFn: async ({ signal }) =>
      (
        await apiFetch<{ users: Array<{ id: number; email: string; username: string }> }>(
          '/api/v1/admin/users',
          { signal },
        )
      ).users ?? [],
    enabled: hasToken && logTab === 'usage',
    staleTime: 30_000,
  });

  const { data: adminKeys = [] } = useQuery<ApiKeyItem[]>({
    queryKey: ['admin-keys'],
    queryFn: async ({ signal }) =>
      (await apiFetch<{ keys: ApiKeyItem[] }>('/api/v1/admin/keys', { signal })).keys ?? [],
    enabled: hasToken && logTab === 'usage',
    staleTime: 30_000,
  });

  const { data: adminAccounts = [] } = useQuery<AccountItem[]>({
    queryKey: ['admin-accounts'],
    queryFn: async ({ signal }) =>
      (await apiFetch<{ accounts: AccountItem[] }>('/api/v1/admin/accounts', { signal })).accounts ?? [],
    enabled: hasToken && logTab === 'usage',
    staleTime: 30_000,
  });

  const buildAdminUsageParams = () => {
    const p = new URLSearchParams();
    p.set('page', String(fPage));
    p.set('page_size', String(USAGE_PAGE_SIZE));
    p.set('range', fRange);
    if (fUserId) p.set('user_id', fUserId);
    if (fKeyId) p.set('api_key_id', fKeyId);
    if (fModel) p.set('model', fModel);
    if (fAccountId) p.set('account_id', fAccountId);
    if (fGroupId) p.set('group_id', fGroupId);
    if (fEndpoint) p.set('endpoint', fEndpoint);
    if (fStream !== 'all') p.set('stream', fStream);
    return p.toString();
  };

  const {
    data: usageLogs,
    isLoading: usageLoading,
    isFetching: usageFetching,
    isPlaceholderData: usagePlaceholder,
    isError: usageError,
    error: usageErrObj,
    refetch: refetchAdminUsage,
  } = useQuery<{
    items: UsageLogItem[];
    total?: number;
    filter_options?: { models?: string[]; endpoints?: string[] };
  }>({
    queryKey: [
      'admin-usage',
      fPage,
      fRange,
      fUserId,
      fKeyId,
      fModel,
      fAccountId,
      fGroupId,
      fEndpoint,
      fStream,
    ],
    queryFn: ({ signal }) => apiFetch(`/api/v1/admin/usage?${buildAdminUsageParams()}`, { signal }),
    enabled: hasToken && logTab === 'usage',
    placeholderData: keepPreviousData,
  });

  useEffect(() => {
    if (usageLogs?.filter_options?.models) setCachedAdminModels(usageLogs.filter_options.models);
    if (usageLogs?.filter_options?.endpoints) setCachedAdminEndpoints(usageLogs.filter_options.endpoints);
  }, [usageLogs?.filter_options]);

  const rawAdminModelOptions = usageLogs?.filter_options?.models ?? cachedAdminModels;
  const rawAdminEndpointOptions = usageLogs?.filter_options?.endpoints ?? cachedAdminEndpoints;
  const adminModelOptions =
    fModel && !rawAdminModelOptions.includes(fModel) ? [fModel, ...rawAdminModelOptions] : rawAdminModelOptions;
  const adminEndpointOptions =
    fEndpoint && !rawAdminEndpointOptions.includes(fEndpoint)
      ? [fEndpoint, ...rawAdminEndpointOptions]
      : rawAdminEndpointOptions;

  // Ghost value preservation for dynamic entity selects (R2-091, R2-103)
  const hasGhostUser = Boolean(fUserId) && !adminUsers.some((u) => String(u.id) === fUserId);
  const hasGhostKey = Boolean(fKeyId) && !adminKeys.some((k) => String(k.id) === fKeyId);
  const hasGhostAcc = Boolean(fAccountId) && !adminAccounts.some((a) => String(a.id) === fAccountId);
  const hasGhostGroup = Boolean(fGroupId) && !groups.some((g) => String(g.id) === fGroupId);

  const buildErrorParams = () => {
    const p = new URLSearchParams();
    p.set('page', String(errPage));
    p.set('page_size', String(LOG_PAGE_SIZE));
    p.set('range', errRange);
    if (errStatusFilter) p.set('status_code', errStatusFilter);
    if (errSlaFilter) p.set('count_in_sla', errSlaFilter);
    if (errCategoryFilter) p.set('error_category', errCategoryFilter);
    if (debouncedErrSearch) p.set('q', debouncedErrSearch);
    return p.toString();
  };

  const {
    data: errLogs,
    isLoading: errLoading,
    isFetching: errFetching,
    isPlaceholderData: errPlaceholder,
    isError: errError,
    error: errErrObj,
    refetch: refetchErrLogs,
  } = useQuery<{
    items: ErrorLogItem[];
    total?: number;
  }>({
    queryKey: [
      'admin-errors',
      errPage,
      errRange,
      errStatusFilter,
      errSlaFilter,
      errCategoryFilter,
      debouncedErrSearch,
    ],
    queryFn: ({ signal }) => apiFetch(`/api/v1/admin/errors?${buildErrorParams()}`, { signal }),
    enabled: hasToken && logTab === 'errors',
    placeholderData: keepPreviousData,
  });

  const buildAuditParams = () => {
    const p = new URLSearchParams();
    p.set('page', String(auditPage));
    p.set('page_size', String(LOG_PAGE_SIZE));
    if (debouncedAuditAction) p.set('action', debouncedAuditAction);
    return p.toString();
  };

  const {
    data: auditLogs,
    isLoading: auditLoading,
    isFetching: auditFetching,
    isPlaceholderData: auditPlaceholder,
    isError: auditError,
    error: auditErrObj,
    refetch: refetchAuditLogs,
  } = useQuery<{
    items: AuditLogItem[];
    total?: number;
  }>({
    queryKey: ['admin-audit', auditPage, debouncedAuditAction],
    queryFn: ({ signal }) => apiFetch(`/api/v1/admin/audit-logs?${buildAuditParams()}`, { signal }),
    enabled: hasToken && logTab === 'audit',
    placeholderData: keepPreviousData,
  });

  const adminTotal = usageLogs?.total ?? (usageLogs?.items?.length ?? 0);
  const adminPages = Math.max(1, Math.ceil(adminTotal / USAGE_PAGE_SIZE));
  const errTotal = errLogs?.total ?? (errLogs?.items?.length ?? 0);
  const errTotalPages = Math.max(1, Math.ceil(errTotal / LOG_PAGE_SIZE));
  const auditTotal = auditLogs?.total ?? (auditLogs?.items?.length ?? 0);
  const auditTotalPages = Math.max(1, Math.ceil(auditTotal / LOG_PAGE_SIZE));

  // Auto-clamp pages when filtered results shrink
  useEffect(() => {
    if (!usagePlaceholder && usageLogs && fPage > adminPages) setFPage(adminPages);
  }, [adminPages, fPage, usageLogs, usagePlaceholder]);
  useEffect(() => {
    if (!errPlaceholder && errLogs && errPage > errTotalPages) setErrPage(errTotalPages);
  }, [errLogs, errPage, errPlaceholder, errTotalPages]);
  useEffect(() => {
    if (!auditPlaceholder && auditLogs && auditPage > auditTotalPages) setAuditPage(auditTotalPages);
  }, [auditLogs, auditPage, auditPlaceholder, auditTotalPages]);

  return (
    <div className="flex flex-col gap-5">
      <div className="flex flex-wrap items-center justify-between gap-3">
        <h1 className="text-[24px] font-semibold tracking-tight">全局日志与审计</h1>
        <div
          role="tablist"
          aria-label="全局日志视图切换"
          className="inline-flex items-center rounded-full bg-[var(--bg-surface-alt)] p-0.5 border border-[var(--border-hairline)] max-w-full overflow-x-auto"
        >
          {ADMIN_LOG_TABS.map((t) => {
            const active = logTab === t;
            const ref = t === 'usage' ? usageTabRef : t === 'errors' ? errorsTabRef : auditTabRef;
            return (
              <button
                key={t}
                ref={ref}
                type="button"
                role="tab"
                id={`admin-logs-tab-${t}`}
                tabIndex={active ? 0 : -1}
                aria-selected={active}
                aria-controls={active ? `admin-logs-panel-${t}` : undefined}
                onClick={() => selectLogTab(t)}
                onKeyDown={handleLogTabKeyDown}
                className={`px-3.5 sm:px-4 py-1.5 rounded-full text-[13px] font-medium whitespace-nowrap transition-colors cursor-pointer ${
                  active
                    ? t === 'errors'
                      ? 'bg-[var(--bg-surface)] text-[var(--sem-red)] shadow-xs'
                      : 'bg-[var(--bg-surface)] text-[var(--brand-primary)] shadow-xs'
                    : 'text-[var(--text-secondary)] hover:text-[var(--text-primary)]'
                }`}
              >
                {t === 'usage' ? '全局调用' : t === 'errors' ? '异常诊断' : '管理审计'}
              </button>
            );
          })}
        </div>
      </div>

      {logTab === 'usage' && (
        <div className="g-card p-4 flex flex-col gap-3">
          <div className="grid grid-cols-1 sm:grid-cols-2 lg:grid-cols-4 gap-3">
            <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
              用户
              <select
                value={fUserId}
                onChange={(e) => { setFUserId(e.target.value); setFPage(1); }}
                className="g-input text-[13px]"
              >
                <option value="">全部用户</option>
                {hasGhostUser && <option value={fUserId}>已删除或不在列表中的用户 (#{fUserId})</option>}
                {adminUsers.map((u) => (
                  <option key={u.id} value={u.id}>
                    {u.username} ({u.email})
                  </option>
                ))}
              </select>
            </label>
            <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
              API 密钥
              <select
                value={fKeyId}
                onChange={(e) => { setFKeyId(e.target.value); setFPage(1); }}
                className="g-input text-[13px]"
              >
                <option value="">全部 API 密钥</option>
                {hasGhostKey && <option value={fKeyId}>已删除或不在列表中的密钥 (#{fKeyId})</option>}
                {adminKeys.map((k) => (
                  <option key={k.id} value={k.id}>
                    {k.name} ({k.masked_key})
                  </option>
                ))}
              </select>
            </label>
            <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
              模型
              <select
                value={fModel}
                onChange={(e) => { setFModel(e.target.value); setFPage(1); }}
                className="g-input text-[13px]"
              >
                <option value="">全部模型</option>
                {adminModelOptions.map((m) => (
                  <option key={m} value={m}>
                    {m}
                  </option>
                ))}
              </select>
            </label>
            <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
              上游账号
              <select
                value={fAccountId}
                onChange={(e) => { setFAccountId(e.target.value); setFPage(1); }}
                className="g-input text-[13px]"
              >
                <option value="">全部账号</option>
                {hasGhostAcc && <option value={fAccountId}>已删除或不在列表中的账号 (#{fAccountId})</option>}
                {adminAccounts.map((a) => (
                  <option key={a.id} value={a.id}>
                    {a.name}
                  </option>
                ))}
              </select>
            </label>
            <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
              路由分组
              <select
                value={fGroupId}
                onChange={(e) => { setFGroupId(e.target.value); setFPage(1); }}
                className="g-input text-[13px]"
              >
                <option value="">全部分组</option>
                {hasGhostGroup && <option value={fGroupId}>已删除或不在列表中的分组 (#{fGroupId})</option>}
                {groups.map((g) => (
                  <option key={g.id} value={g.id}>
                    {g.name}
                  </option>
                ))}
              </select>
            </label>
            <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
              端点
              <select
                value={fEndpoint}
                onChange={(e) => { setFEndpoint(e.target.value); setFPage(1); }}
                className="g-input text-[13px]"
              >
                <option value="">全部端点</option>
                {adminEndpointOptions.map((ep) => (
                  <option key={ep} value={ep}>
                    {ep}
                  </option>
                ))}
              </select>
            </label>
            <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
              请求类型
              <select
                value={fStream}
                onChange={(e) => { setFStream(e.target.value as 'all' | 'true' | 'false'); setFPage(1); }}
                className="g-input text-[13px]"
              >
                <option value="all">全部类型</option>
                <option value="true">流式</option>
                <option value="false">非流式</option>
              </select>
            </label>
            <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
              时间范围
              <select
                value={fRange}
                onChange={(e) => { setFRange(e.target.value as 'all' | '24h' | '7d' | '30d'); setFPage(1); }}
                className="g-input text-[13px]"
              >
                <option value="24h">最近 24 小时</option>
                <option value="7d">最近 7 天</option>
                <option value="30d">最近 30 天</option>
                <option value="all">全部时间</option>
              </select>
            </label>
          </div>
          <div className="flex flex-wrap items-center justify-between gap-2 pt-1">
            <span className="text-[12px] text-[var(--text-tertiary)] font-mono-num">
              共 {adminTotal} 条记录
            </span>
            <div className="flex items-center gap-2">
              <button
                type="button"
                onClick={() => void refetchAdminUsage()}
                className="g-btn-outline px-3 py-1.5 text-[12px] inline-flex items-center gap-1 cursor-pointer"
              >
                <RefreshCw className={`w-3.5 h-3.5 ${usageFetching ? 'animate-spin' : ''}`} />
                刷新
              </button>
              <button
                type="button"
                onClick={() => {
                  setFUserId('');
                  setFKeyId('');
                  setFModel('');
                  setFAccountId('');
                  setFGroupId('');
                  setFEndpoint('');
                  setFStream('all');
                  setFRange('7d');
                  setFPage(1);
                }}
                className="g-btn-outline px-3 py-1.5 text-[12px] inline-flex items-center gap-1 cursor-pointer"
              >
                <RotateCcw className="w-3.5 h-3.5" />
                重置
              </button>
            </div>
          </div>
        </div>
      )}

      {logTab === 'errors' && (
        <div className="g-card p-3.5 flex flex-col gap-3">
          <div className="flex flex-wrap items-center gap-2.5">
            <select
              aria-label="按错误时间范围筛选"
              value={errRange}
              onChange={(e) => { setErrRange(e.target.value as 'all' | '24h' | '7d' | '30d'); setErrPage(1); }}
              className="g-input py-1.5 px-3 text-[13px]"
            >
              <option value="24h">最近 24 小时</option>
              <option value="7d">最近 7 天</option>
              <option value="30d">最近 30 天</option>
              <option value="all">全部保留期</option>
            </select>
            <select
              aria-label="按状态码筛选"
              value={errStatusFilter}
              onChange={(e) => { setErrStatusFilter(e.target.value); setErrPage(1); }}
              className="g-input py-1.5 px-3 text-[13px]"
            >
              <option value="">全部状态码</option>
              {DIAGNOSTIC_STATUS_OPTIONS.map((opt) => (
                <option key={opt.value} value={opt.value}>
                  {opt.label}
                </option>
              ))}
            </select>
            <select
              aria-label="按错误分类筛选"
              value={errCategoryFilter}
              onChange={(e) => { setErrCategoryFilter(e.target.value); setErrPage(1); }}
              className="g-input py-1.5 px-3 text-[13px]"
            >
              <option value="">全部错误分类</option>
              {DIAGNOSTIC_CATEGORY_OPTIONS.map((opt) => (
                <option key={opt.value} value={opt.value}>
                  {opt.label}
                </option>
              ))}
            </select>
            <select
              aria-label="按 SLA 归类筛选"
              value={errSlaFilter}
              onChange={(e) => { setErrSlaFilter(e.target.value as '' | 'true' | 'false'); setErrPage(1); }}
              className="g-input py-1.5 px-3 text-[13px]"
            >
              <option value="">全部错误</option>
              <option value="true">终端失败（计入 SLA）</option>
              <option value="false">非 SLA（重试跳 / 客户端中断 / 限流）</option>
            </select>
            <div className="relative flex-1 min-w-[220px] max-w-md">
              <Search className="w-3.5 h-3.5 text-[var(--text-tertiary)] absolute left-2.5 top-1/2 -translate-y-1/2 pointer-events-none" />
              <input
                aria-label="搜索全局异常诊断"
                value={errSearch}
                onChange={(e) => setErrSearch(e.target.value)}
                placeholder="搜索 Request ID、CF-Ray、用户、账号或错误信息…"
                className="g-input w-full pl-8 pr-7 py-1.5 text-[13px]"
              />
              {errSearch && (
                <button
                  type="button"
                  aria-label="清空异常搜索"
                  onClick={() => {
                    setErrSearch('');
                    setDebouncedErrSearch('');
                    setErrPage(1);
                  }}
                  className="absolute right-2 top-1/2 -translate-y-1/2 text-[var(--text-tertiary)] hover:text-[var(--text-primary)] cursor-pointer"
                >
                  <X className="w-3.5 h-3.5" />
                </button>
              )}
            </div>
          </div>
          <div className="flex flex-wrap items-center justify-between gap-2">
            <span className="text-[12px] text-[var(--text-tertiary)] inline-flex items-center gap-1">
              <Info className="w-3.5 h-3.5 shrink-0" />
              异常日志按系统分区保留策略滚动清理（默认保留 12 个月），点击任意行可查看完整诊断报告
            </span>
            <div className="flex items-center gap-2">
              <span className="text-[12px] font-mono-num text-[var(--text-tertiary)]">共 {errTotal} 条</span>
              <button
                type="button"
                onClick={() => void refetchErrLogs()}
                className="g-btn-outline px-3 py-1.5 text-[12px] inline-flex items-center gap-1 cursor-pointer"
              >
                <RefreshCw className={`w-3.5 h-3.5 ${errFetching ? 'animate-spin' : ''}`} />
                刷新
              </button>
              <button
                type="button"
                onClick={() => {
                  setErrRange('7d');
                  setErrStatusFilter('');
                  setErrSlaFilter('');
                  setErrCategoryFilter('');
                  setErrSearch('');
                  setDebouncedErrSearch('');
                  setErrPage(1);
                }}
                className="g-btn-outline px-3 py-1.5 text-[12px] inline-flex items-center gap-1 cursor-pointer"
              >
                <RotateCcw className="w-3.5 h-3.5" />
                重置
              </button>
            </div>
          </div>
        </div>
      )}

      {logTab === 'audit' && (
        <div className="g-card p-3.5 flex flex-wrap items-center justify-between gap-3">
          <div className="flex flex-wrap items-center gap-2.5 flex-1 min-w-[200px]">
            <input
              aria-label="按审计动作过滤"
              value={auditActionFilter}
              onChange={(e) => setAuditActionFilter(e.target.value)}
              placeholder="按动作过滤（如 settings.update / user.delete）…"
              className="g-input py-1.5 px-3 text-[13px] min-w-[240px] flex-1 max-w-sm"
            />
            <span className="text-[12px] text-[var(--text-tertiary)] inline-flex items-center gap-1">
              <Info className="w-3.5 h-3.5 shrink-0" />
              审计日志当前持久保留，便于合规追溯
            </span>
          </div>
          <div className="flex items-center gap-2">
            <span className="text-[12px] font-mono-num text-[var(--text-tertiary)]">共 {auditTotal} 条</span>
            <button
              type="button"
              onClick={() => void refetchAuditLogs()}
              className="g-btn-outline px-3 py-1.5 text-[12px] inline-flex items-center gap-1 cursor-pointer"
            >
              <RefreshCw className={`w-3.5 h-3.5 ${auditFetching ? 'animate-spin' : ''}`} />
              刷新
            </button>
          </div>
        </div>
      )}

      <div
        role="tabpanel"
        id={`admin-logs-panel-${logTab}`}
        aria-labelledby={`admin-logs-tab-${logTab}`}
        className="g-card overflow-x-auto"
      >
        {logTab === 'usage' && (
          <>
            <table aria-label="全局调用明细日志" className="w-full text-left border-collapse text-[13px]">
              <thead>
                <tr className="bg-[var(--bg-surface-alt)]/65 border-b border-[var(--border-hairline)] text-[12px] text-[var(--text-secondary)]">
                  <th scope="col" className="py-2.5 px-4 font-medium">时间</th>
                  <th scope="col" className="py-2.5 px-4 font-medium">用户</th>
                  <th scope="col" className="py-2.5 px-4 font-medium">API 密钥</th>
                  <th scope="col" className="py-2.5 px-4 font-medium">账号 / 分组</th>
                  <th scope="col" className="py-2.5 px-4 font-medium">模型 / 类型</th>
                  <th scope="col" className="py-2.5 px-4 font-medium text-right">输入 / 缓存 / 输出</th>
                  <th scope="col" className="py-2.5 px-4 font-medium text-right">TTFT / 耗时</th>
                  <th scope="col" className="py-2.5 px-4 font-medium text-right">实扣</th>
                </tr>
              </thead>
              <tbody className="divide-y divide-[var(--border-hairline)]">
                {usageError ? (
                  <tr>
                    <td colSpan={8} className="py-10 text-center text-[var(--sem-red)]">
                      加载调用记录失败：{usageErrObj instanceof Error ? usageErrObj.message : '请重试'}{' '}
                      <button type="button" onClick={() => void refetchAdminUsage()} className="underline ml-2 cursor-pointer">
                        重试
                      </button>
                    </td>
                  </tr>
                ) : usageLoading ? (
                  <tr>
                    <td colSpan={8} className="py-10 text-center text-[var(--text-secondary)]">
                      加载调用记录中…
                    </td>
                  </tr>
                ) : (usageLogs?.items ?? []).length === 0 ? (
                  <tr>
                    <td colSpan={8}>
                      <EmptyState
                        icon={<FileText className="w-5 h-5" />}
                        title="暂无匹配的调用记录"
                        description="请调整上方筛选条件，或等待团队成员发起新请求。"
                      />
                    </td>
                  </tr>
                ) : (
                  (usageLogs?.items ?? []).map((it) => (
                    <tr key={it.id} className="hover:bg-[var(--bg-surface-hover)]">
                      <td className="py-2.5 px-4 text-[12px] text-[var(--text-secondary)] whitespace-nowrap">
                        <RelativeTime iso={it.created_at} />
                      </td>
                      <td className="py-2.5 px-4 text-[12px]">
                        <div className="font-medium">{it.username || '—'}</div>
                        <div className="font-mono-num text-[11px] text-[var(--text-tertiary)]">
                          {it.user_email || '—'}
                        </div>
                      </td>
                      <td className="py-2.5 px-4 text-[12px] whitespace-nowrap">
                        {it.api_key_name ?? (it.api_key_id != null ? `#${it.api_key_id}` : '—')}
                      </td>
                      <td className="py-2.5 px-4 text-[12px]">
                        <div>{it.account_name ?? (it.account_id != null ? `#${it.account_id}` : '—')}</div>
                        {it.group_name && (
                          <span className="inline-block mt-0.5 px-1.5 py-0.5 rounded text-[10px] bg-[var(--bg-surface-alt)] text-[var(--text-secondary)]">
                            {it.group_name}
                          </span>
                        )}
                      </td>
                      <td className="py-2.5 px-4 font-mono-num whitespace-nowrap">
                        <div className="inline-flex items-center gap-1.5">
                          <span>{it.model || '—'}</span>
                          <span className="px-1.5 py-0.5 rounded text-[10px] bg-[var(--bg-surface-alt)] text-[var(--text-secondary)]">
                            {it.stream ? '流式' : '非流式'}
                          </span>
                        </div>
                      </td>
                      <td className="py-2.5 px-4 font-mono-num text-right text-[12px] whitespace-nowrap">
                        {formatCompactNumber(it.input_tokens ?? 0)} /{' '}
                        <span className="text-[var(--sem-green)]">
                          {formatCompactNumber(it.cache_read_tokens ?? 0)}
                        </span>{' '}
                        / {formatCompactNumber(it.output_tokens ?? 0)}
                      </td>
                      <td className="py-2.5 px-4 font-mono-num text-right text-[12px] text-[var(--text-secondary)] whitespace-nowrap">
                        {formatDurationMs(it.first_token_ms)} / {formatDurationMs(it.duration_ms)}
                      </td>
                      <td className="py-2.5 px-4 font-mono-num text-right font-medium whitespace-nowrap">
                        {formatUsd(it.actual_cost ?? '0', 4)}
                      </td>
                    </tr>
                  ))
                )}
              </tbody>
            </table>
            {(adminPages > 1 || fPage > 1) && (
              <div className="px-4 py-3 border-t border-[var(--border-hairline)] flex flex-wrap items-center justify-between gap-2 text-[12px] text-[var(--text-secondary)]">
                <span className="font-mono-num">
                  第 {fPage} / {adminPages} 页（共 {adminTotal} 条）
                </span>
                <div className="flex items-center gap-1.5">
                  <button
                    type="button"
                    disabled={fPage <= 1 || usagePlaceholder}
                    onClick={() => setFPage((p) => Math.max(1, p - 1))}
                    className="g-btn-outline px-2.5 py-1 inline-flex items-center gap-1 disabled:opacity-40 cursor-pointer"
                  >
                    <ChevronLeft className="w-3.5 h-3.5" /> 上一页
                  </button>
                  <button
                    type="button"
                    disabled={fPage >= adminPages || usagePlaceholder}
                    onClick={() => setFPage((p) => Math.min(adminPages, p + 1))}
                    className="g-btn-outline px-2.5 py-1 inline-flex items-center gap-1 disabled:opacity-40 cursor-pointer"
                  >
                    下一页 <ChevronRight className="w-3.5 h-3.5" />
                  </button>
                </div>
              </div>
            )}
          </>
        )}

        {logTab === 'errors' && (
          <>
            <table aria-label="全局异常诊断日志" className="w-full text-left border-collapse text-[13px]">
              <thead>
                <tr className="bg-[var(--bg-surface-alt)]/65 border-b border-[var(--border-hairline)] text-[12px] text-[var(--text-secondary)]">
                  <th scope="col" className="py-2.5 px-4 font-medium">时间</th>
                  <th scope="col" className="py-2.5 px-4 font-medium">调用方 / 密钥</th>
                  <th scope="col" className="py-2.5 px-4 font-medium">账号 / 代理</th>
                  <th scope="col" className="py-2.5 px-4 font-medium">状态与归因</th>
                  <th scope="col" className="py-2.5 px-4 font-medium">端点 / 模型</th>
                  <th scope="col" className="py-2.5 px-4 font-medium">内部诊断详情</th>
                  <th scope="col" className="py-2.5 px-4 font-medium text-right">操作</th>
                </tr>
              </thead>
              <tbody className="divide-y divide-[var(--border-hairline)]">
                {errError ? (
                  <tr>
                    <td colSpan={7} className="py-10 text-center text-[var(--sem-red)]">
                      加载异常诊断失败：{errErrObj instanceof Error ? errErrObj.message : '请重试'}{' '}
                      <button type="button" onClick={() => void refetchErrLogs()} className="underline ml-2 cursor-pointer">
                        重试
                      </button>
                    </td>
                  </tr>
                ) : errLoading ? (
                  <tr>
                    <td colSpan={7} className="py-10 text-center text-[var(--text-secondary)]">
                      加载异常诊断中…
                    </td>
                  </tr>
                ) : (errLogs?.items ?? []).length === 0 ? (
                  <tr>
                    <td colSpan={7}>
                      <EmptyState
                        icon={<FileText className="w-5 h-5" />}
                        title="暂无异常记录"
                        description="网关与上游当前运行平稳，无错误事件。"
                      />
                    </td>
                  </tr>
                ) : (
                  (errLogs?.items ?? []).map((e) => {
                    const callerLabel =
                      e.username || e.user_email || (e.user_id != null ? `用户 #${e.user_id}` : '—');
                    const keyLabel =
                      e.api_key_name || (e.api_key_id != null ? `Key #${e.api_key_id}` : null);
                    const accLabel =
                      e.account_name || (e.account_id != null ? `#${e.account_id}` : '—');
                    const proxyLabel =
                      e.proxy_name ||
                      (e.proxy_id != null ? `代理 #${e.proxy_id}` : e.account_id != null ? '直连' : '—');
                    const rawCatLabel = e.error_category || e.error_phase || e.category || 'error';
                    const catCode = resolveErrorCategoryCode(e);
                    const catMeta = getErrorCategoryMeta(catCode, e.status_code);
                    const phaseMeta = getErrorPhaseMeta(e.error_phase);
                    const slaMeta = classifySlaBadge(e);
                    const uaSummary = e.user_agent ? summarizeUserAgent(e.user_agent) : null;
                    return (
                      <tr
                        key={e.id}
                        onClick={() => {
                          if (hasActiveTextSelection()) return;
                          setSelectedErr(e);
                        }}
                        className="hover:bg-[var(--bg-surface-hover)] cursor-pointer align-top"
                      >
                        <td className="py-2.5 px-4 text-[12px] text-[var(--text-secondary)] whitespace-nowrap">
                          <RelativeTime iso={e.created_at} />
                        </td>
                        <td className="py-2.5 px-4 text-[12px]">
                          <div className="font-medium text-[var(--text-primary)] whitespace-nowrap">
                            {callerLabel}
                          </div>
                          {e.username && e.user_email && (
                            <div className="font-mono-num text-[11px] text-[var(--text-tertiary)] truncate max-w-[160px]">
                              {e.user_email}
                            </div>
                          )}
                          {(keyLabel || e.group_name || e.team_name) && (
                            <div className="mt-0.5 flex flex-wrap items-center gap-1 text-[10px]">
                              {e.team_name && (
                                <span className="px-1.5 py-0.5 rounded bg-[var(--bg-surface-alt)] text-[var(--text-secondary)]">
                                  {e.team_name}
                                </span>
                              )}
                              {keyLabel && (
                                <span className="px-1.5 py-0.5 rounded bg-[var(--bg-surface-alt)] text-[var(--text-secondary)]">
                                  {keyLabel}
                                </span>
                              )}
                              {e.group_name && (
                                <span className="px-1.5 py-0.5 rounded bg-[var(--brand-primary-subtle)] text-[var(--brand-primary)]">
                                  {e.group_name}
                                </span>
                              )}
                            </div>
                          )}
                        </td>
                        <td className="py-2.5 px-4 text-[12px] whitespace-nowrap">
                          <div className="font-medium text-[var(--text-primary)]">{accLabel}</div>
                          <div className="font-mono-num text-[11px] text-[var(--text-tertiary)]">
                            {proxyLabel}
                          </div>
                        </td>
                        <td className="py-2.5 px-4 whitespace-nowrap">
                          <div className="flex flex-col gap-1">
                            <div className="inline-flex flex-wrap items-center gap-1.5">
                              <span
                                className={`font-mono-num text-[11px] font-medium px-2 py-0.5 rounded-full ${diagnosticToneBadgeClass(catMeta.tone)}`}
                              >
                                {e.status_code ?? '—'} · {catMeta.label}
                              </span>
                              <span
                                title={slaMeta.description}
                                className={`text-[10px] px-1.5 py-0.5 rounded-full font-medium ${diagnosticToneBadgeClass(slaMeta.tone)}`}
                              >
                                {slaMeta.shortLabel}
                              </span>
                              {e.upstream_status_code != null && e.upstream_status_code !== e.status_code && (
                                <span className="font-mono-num text-[10px] px-1.5 py-0.5 rounded bg-[var(--bg-surface-alt)] text-[var(--text-secondary)]">
                                  上游 {e.upstream_status_code}
                                </span>
                              )}
                            </div>
                            <div className="inline-flex flex-wrap items-center gap-1.5 font-mono-num text-[11px] text-[var(--text-tertiary)]">
                              <span>{e.error_phase ? phaseMeta.label : '—'}</span>
                              <span>· {rawCatLabel}</span>
                              {typeof e.duration_ms === 'number' && e.duration_ms > 0 && (
                                <span>· {formatDurationMs(e.duration_ms)}</span>
                              )}
                            </div>
                          </div>
                        </td>
                        <td className="py-2.5 px-4 font-mono-num text-[12px] whitespace-nowrap">
                          <div>{e.endpoint || '—'}</div>
                          <div className="text-[11px] text-[var(--text-tertiary)]">
                            {e.model || '—'}
                          </div>
                        </td>
                        <td className="py-2.5 px-4 text-[12px] font-mono-num break-all min-w-[240px]">
                          <div>{e.internal_message || e.user_safe_message || e.message || '—'}</div>
                          {(e.request_id || e.cf_ray || e.client_ip || uaSummary) && (
                            <div className="mt-1 flex flex-wrap items-center gap-x-2 gap-y-0.5 text-[11px] text-[var(--text-tertiary)]">
                              {e.request_id && (
                                <button
                                  type="button"
                                  onClick={(ev) => {
                                    ev.stopPropagation();
                                    void copyToClipboard(e.request_id).then((ok) => {
                                      if (ok) toast.success('已复制 Request ID');
                                      else toast.error('复制失败');
                                    });
                                  }}
                                  title="点击复制 Request ID"
                                  className="inline-flex items-center gap-1 hover:text-[var(--brand-primary)] cursor-pointer"
                                >
                                  <span>{e.request_id}</span>
                                  <Copy className="w-3 h-3" />
                                </button>
                              )}
                              {e.cf_ray && <span>· CF-Ray {e.cf_ray}</span>}
                              {e.client_ip && <span>· {e.client_ip}</span>}
                              {uaSummary && <span>· {uaSummary}</span>}
                            </div>
                          )}
                        </td>
                        <td className="py-2.5 px-4 text-right whitespace-nowrap">
                          <button
                            type="button"
                            onClick={(ev) => {
                              ev.stopPropagation();
                              setSelectedErr(e);
                            }}
                            aria-label={`查看全局异常 ${e.request_id || e.id} 详情`}
                            className="g-btn-outline px-2.5 py-1 text-[11px] inline-flex items-center gap-1 cursor-pointer"
                          >
                            <Eye className="w-3 h-3" />
                            详情
                          </button>
                        </td>
                      </tr>
                    );
                  })
                )}
              </tbody>
            </table>
            {(errTotalPages > 1 || errPage > 1) && (
              <div className="px-4 py-3 border-t border-[var(--border-hairline)] flex flex-wrap items-center justify-between gap-2 text-[12px] text-[var(--text-secondary)]">
                <span className="font-mono-num">
                  第 {errPage} / {errTotalPages} 页（共 {errTotal} 条）
                </span>
                <div className="flex items-center gap-1.5">
                  <button
                    type="button"
                    disabled={errPage <= 1 || errPlaceholder}
                    onClick={() => setErrPage((p) => Math.max(1, p - 1))}
                    className="g-btn-outline px-2.5 py-1 inline-flex items-center gap-1 disabled:opacity-40 cursor-pointer"
                  >
                    <ChevronLeft className="w-3.5 h-3.5" /> 上一页
                  </button>
                  <button
                    type="button"
                    disabled={errPage >= errTotalPages || errPlaceholder}
                    onClick={() => setErrPage((p) => Math.min(errTotalPages, p + 1))}
                    className="g-btn-outline px-2.5 py-1 inline-flex items-center gap-1 disabled:opacity-40 cursor-pointer"
                  >
                    下一页 <ChevronRight className="w-3.5 h-3.5" />
                  </button>
                </div>
              </div>
            )}
          </>
        )}

        {logTab === 'audit' && (
          <>
            <table aria-label="管理员审计日志" className="w-full text-left border-collapse text-[13px]">
              <thead>
                <tr className="bg-[var(--bg-surface-alt)]/65 border-b border-[var(--border-hairline)] text-[12px] text-[var(--text-secondary)]">
                  <th scope="col" className="py-2.5 px-4 font-medium">时间</th>
                  <th scope="col" className="py-2.5 px-4 font-medium">操作人</th>
                  <th scope="col" className="py-2.5 px-4 font-medium">动作 / 目标</th>
                  <th scope="col" className="py-2.5 px-4 font-medium">变更详情</th>
                </tr>
              </thead>
              <tbody className="divide-y divide-[var(--border-hairline)]">
                {auditError ? (
                  <tr>
                    <td colSpan={4} className="py-10 text-center text-[var(--sem-red)]">
                      加载审计日志失败：{auditErrObj instanceof Error ? auditErrObj.message : '请重试'}{' '}
                      <button type="button" onClick={() => void refetchAuditLogs()} className="underline ml-2 cursor-pointer">
                        重试
                      </button>
                    </td>
                  </tr>
                ) : auditLoading ? (
                  <tr>
                    <td colSpan={4} className="py-10 text-center text-[var(--text-secondary)]">
                      加载审计日志中…
                    </td>
                  </tr>
                ) : (auditLogs?.items ?? []).length === 0 ? (
                  <tr>
                    <td colSpan={4}>
                      <EmptyState
                        icon={<FileText className="w-5 h-5" />}
                        title="暂无审计日志"
                        description="管理员变更记录将自动归档展示于此。"
                      />
                    </td>
                  </tr>
                ) : (
                  (auditLogs?.items ?? []).map((a) => (
                    <tr key={a.id}>
                      <td className="py-2.5 px-4 text-[12px] text-[var(--text-secondary)] whitespace-nowrap">
                        <RelativeTime iso={a.created_at} />
                      </td>
                      <td className="py-2.5 px-4 font-mono-num text-[12px] whitespace-nowrap">
                        {a.actor_email || '—'}
                      </td>
                      <td className="py-2.5 px-4 font-mono-num text-[12px] whitespace-nowrap">
                        {a.action} ({a.target_type}:{a.target_id})
                      </td>
                      <td className="py-2.5 px-4 font-mono-num text-[11px] text-[var(--text-secondary)] max-w-md">
                        {a.detail !== null && typeof a.detail === 'object' && !Array.isArray(a.detail) ? (
                          <div className="flex flex-wrap gap-1.5">
                            {Object.entries(a.detail as Record<string, unknown>).map(([k, v]) => (
                              <span
                                key={k}
                                className="inline-flex items-baseline gap-1 px-2 py-0.5 rounded-md bg-[var(--bg-surface-alt)] border border-[var(--border-hairline)] break-words"
                              >
                                <span className="text-[var(--text-tertiary)]">{k}:</span>
                                <span className="text-[var(--text-primary)]">
                                  {v !== null && typeof v === 'object' ? JSON.stringify(v) : String(v ?? '—')}
                                </span>
                              </span>
                            ))}
                          </div>
                        ) : (
                          <span className="break-words">{a.detail != null ? String(a.detail) : '—'}</span>
                        )}
                      </td>
                    </tr>
                  ))
                )}
              </tbody>
            </table>
            {(auditTotalPages > 1 || auditPage > 1) && (
              <div className="px-4 py-3 border-t border-[var(--border-hairline)] flex flex-wrap items-center justify-between gap-2 text-[12px] text-[var(--text-secondary)]">
                <span className="font-mono-num">
                  第 {auditPage} / {auditTotalPages} 页（共 {auditTotal} 条）
                </span>
                <div className="flex items-center gap-1.5">
                  <button
                    type="button"
                    disabled={auditPage <= 1 || auditPlaceholder}
                    onClick={() => setAuditPage((p) => Math.max(1, p - 1))}
                    className="g-btn-outline px-2.5 py-1 inline-flex items-center gap-1 disabled:opacity-40 cursor-pointer"
                  >
                    <ChevronLeft className="w-3.5 h-3.5" /> 上一页
                  </button>
                  <button
                    type="button"
                    disabled={auditPage >= auditTotalPages || auditPlaceholder}
                    onClick={() => setAuditPage((p) => Math.min(auditTotalPages, p + 1))}
                    className="g-btn-outline px-2.5 py-1 inline-flex items-center gap-1 disabled:opacity-40 cursor-pointer"
                  >
                    下一页 <ChevronRight className="w-3.5 h-3.5" />
                  </button>
                </div>
              </div>
            )}
          </>
        )}
      </div>

      <ErrorDiagnosticModal
        item={selectedErr}
        audience="admin"
        onClose={() => setSelectedErr(null)}
      />
    </div>
  );
}
