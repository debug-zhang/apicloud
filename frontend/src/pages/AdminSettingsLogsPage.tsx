import { useEffect, useState, type FormEvent } from 'react';
import { keepPreviousData, useQuery, useQueryClient } from '@tanstack/react-query';
import { ChevronLeft, ChevronRight, FileText, Mail, RefreshCw, RotateCcw, Save, Sliders } from 'lucide-react';
import { apiFetch } from '../api/client';
import { EmptyState } from '../components/EmptyState';
import { Switch } from '../components/Switch';
import { useToast } from '../components/ToastProvider';
import type { AccountItem, ApiKeyItem, GroupItem } from '../types';
import { formatCompactNumber, formatDurationMs, formatRelativeTime, formatUsd } from '../utils/format';
import { META_STALE_TIME } from '../utils/prefetch';

interface SimAccount {
  account_id: number;
  account_name: string;
  priority: number;
  probability: number;
  load_rate: number;
}

export function AdminSettingsLogsPage({ mode }: { mode: 'settings' | 'logs' }) {
  const qc = useQueryClient();
  const toast = useToast();
  const [domainsText, setDomainsText] = useState('');
  const [regEnabled, setRegEnabled] = useState(true);
  const [logLevel, setLogLevel] = useState('info');
  const [enforceAllowedClients, setEnforceAllowedClients] = useState(true);
  const [enforceCodexCliOnly, setEnforceCodexCliOnly] = useState(false);
  const [defaultFingerprintMode, setDefaultFingerprintMode] = useState('off');
  const [adaptiveConcurrency, setAdaptiveConcurrency] = useState(true);
  const [defaultPause5h, setDefaultPause5h] = useState('0');
  const [defaultPause7d, setDefaultPause7d] = useState('80');
  const [weightedEnabled, setWeightedEnabled] = useState(true);
  const [weightPriority, setWeightPriority] = useState('3.0');
  const [weightLoad, setWeightLoad] = useState('2.0');
  const [simGroupId, setSimGroupId] = useState<string>('');
  const [simResult, setSimResult] = useState<SimAccount[] | null>(null);
  const [simBusy, setSimBusy] = useState(false);
  const [savingReg, setSavingReg] = useState(false);
  const [savingRuntime, setSavingRuntime] = useState(false);
  const [logTab, setLogTab] = useState<'usage' | 'errors' | 'audit'>('usage');
  // Admin usage dropdown filters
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
  const [auditPage, setAuditPage] = useState(1);
  const LOG_PAGE_SIZE = 50;
  const [cachedAdminModels, setCachedAdminModels] = useState<string[]>([]);
  const [cachedAdminEndpoints, setCachedAdminEndpoints] = useState<string[]>([]);

  const {
    data: settings,
    isError: settingsError,
    error: settingsErrObj,
    refetch: refetchSettings,
  } = useQuery<Record<string, unknown>>({
    queryKey: ['admin-settings'],
    queryFn: () => apiFetch('/api/v1/admin/settings'),
    enabled: mode === 'settings',
    staleTime: META_STALE_TIME,
  });

  const { data: groups = [] } = useQuery<GroupItem[]>({
    queryKey: ['admin-groups'],
    queryFn: async () => (await apiFetch<{ groups: GroupItem[] }>('/api/v1/admin/groups')).groups ?? [],
    enabled: mode === 'settings' || (mode === 'logs' && logTab === 'usage'),
    staleTime: META_STALE_TIME,
  });

  const { data: adminUsers = [] } = useQuery<Array<{ id: number; email: string; username: string }>>({
    queryKey: ['admin-users'],
    queryFn: async () =>
      (await apiFetch<{ users: Array<{ id: number; email: string; username: string }> }>('/api/v1/admin/users')).users ?? [],
    enabled: mode === 'logs' && logTab === 'usage',
    staleTime: 30_000,
  });

  const { data: adminKeys = [] } = useQuery<ApiKeyItem[]>({
    queryKey: ['admin-keys'],
    queryFn: async () =>
      (await apiFetch<{ keys: ApiKeyItem[] }>('/api/v1/admin/keys')).keys ?? [],
    enabled: mode === 'logs' && logTab === 'usage',
    staleTime: 30_000,
  });

  const { data: adminAccounts = [] } = useQuery<AccountItem[]>({
    queryKey: ['admin-accounts'],
    queryFn: async () =>
      (await apiFetch<{ accounts: AccountItem[] }>('/api/v1/admin/accounts')).accounts ?? [],
    enabled: mode === 'logs' && logTab === 'usage',
    staleTime: 30_000,
  });

  useEffect(() => {
    if (!settings) return;
    const reg = (settings.registration ?? {}) as { enabled?: boolean; allowed_email_domains?: string[] };
    const sch = (settings.scheduler ?? {}) as {
      weighted_enabled?: boolean;
      weight_priority?: number;
      weight_load?: number;
      adaptive_concurrency_enabled?: boolean;
    };
    const codex = (settings.codex_client ?? {}) as {
      enforce_allowed_clients?: boolean;
      enforce_codex_cli_only?: boolean;
      default_fingerprint_mode?: string;
    };
    const qap = (settings.quota_auto_pause ?? {}) as {
      default_threshold_5h?: number;
      default_threshold_7d?: number;
    };
    setRegEnabled(reg.enabled ?? true);
    setDomainsText((reg.allowed_email_domains ?? []).join(', '));
    setLogLevel(String(settings.log_level ?? 'info'));
    setEnforceAllowedClients(codex.enforce_allowed_clients ?? true);
    setEnforceCodexCliOnly(codex.enforce_codex_cli_only ?? false);
    setDefaultFingerprintMode(codex.default_fingerprint_mode ?? 'off');
    if (qap.default_threshold_5h != null) setDefaultPause5h(String(qap.default_threshold_5h));
    if (qap.default_threshold_7d != null) setDefaultPause7d(String(qap.default_threshold_7d));
    setWeightedEnabled(sch.weighted_enabled ?? true);
    setAdaptiveConcurrency(sch.adaptive_concurrency_enabled ?? true);
    if (sch.weight_priority != null) setWeightPriority(String(sch.weight_priority));
    if (sch.weight_load != null) setWeightLoad(String(sch.weight_load));
  }, [settings]);

  const buildAdminUsageParams = () => {
    const p = new URLSearchParams();
    p.set('page', String(fPage));
    p.set('page_size', '30');
    if (fRange !== 'all') p.set('range', fRange);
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
    isError: usageError,
    error: usageErrObj,
    refetch: refetchAdminUsage,
  } = useQuery<{
    items: Array<Record<string, unknown>>;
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
    queryFn: () => apiFetch(`/api/v1/admin/usage?${buildAdminUsageParams()}`),
    enabled: mode === 'logs' && logTab === 'usage',
    placeholderData: keepPreviousData,
  });

  useEffect(() => {
    if (usageLogs?.filter_options?.models) setCachedAdminModels(usageLogs.filter_options.models);
    if (usageLogs?.filter_options?.endpoints) setCachedAdminEndpoints(usageLogs.filter_options.endpoints);
  }, [usageLogs?.filter_options]);

  const rawAdminModelOptions = usageLogs?.filter_options?.models ?? cachedAdminModels;
  const rawAdminEndpointOptions = usageLogs?.filter_options?.endpoints ?? cachedAdminEndpoints;
  const adminModelOptions = fModel && !rawAdminModelOptions.includes(fModel) ? [fModel, ...rawAdminModelOptions] : rawAdminModelOptions;
  const adminEndpointOptions = fEndpoint && !rawAdminEndpointOptions.includes(fEndpoint) ? [fEndpoint, ...rawAdminEndpointOptions] : rawAdminEndpointOptions;
  const { data: errLogs, isLoading: errLoading, isError: errError, error: errErrObj, refetch: refetchErrLogs } = useQuery<{
    items: Array<Record<string, unknown>>;
    total?: number;
  }>({
    queryKey: ['admin-errors', errPage],
    queryFn: () => apiFetch(`/api/v1/admin/errors?page=${errPage}&page_size=${LOG_PAGE_SIZE}`),
    enabled: mode === 'logs' && logTab === 'errors',
    placeholderData: keepPreviousData,
  });
  const errTotal = errLogs?.total ?? (errLogs?.items?.length ?? 0);
  const errTotalPages = Math.max(1, Math.ceil(errTotal / LOG_PAGE_SIZE));

  const { data: auditLogs, isLoading: auditLoading, isError: auditError, error: auditErrObj, refetch: refetchAuditLogs } = useQuery<{
    items: Array<Record<string, unknown>>;
    total?: number;
  }>({
    queryKey: ['admin-audit', auditPage],
    queryFn: () => apiFetch(`/api/v1/admin/audit-logs?page=${auditPage}&page_size=${LOG_PAGE_SIZE}`),
    enabled: mode === 'logs' && logTab === 'audit',
    placeholderData: keepPreviousData,
  });
  const auditTotal = auditLogs?.total ?? (auditLogs?.items?.length ?? 0);
  const auditTotalPages = Math.max(1, Math.ceil(auditTotal / LOG_PAGE_SIZE));

  const saveRegistrationDomains = async (e: FormEvent) => {
    e.preventDefault();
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
      qc.invalidateQueries({ queryKey: ['admin-settings'] });
      qc.invalidateQueries({ queryKey: ['public-settings'] });
      toast.success('企业邮箱注册域名白名单已持久化写入数据库并实时生效');
    } catch (ex) {
      toast.error(ex, '保存注册域名策略失败');
    } finally {
      setSavingReg(false);
    }
  };

  const saveRuntimeSettings = async () => {
    if (!settings) return;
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
    setSavingRuntime(true);
    try {
      // Send only patched runtime sections (F-029) so concurrent edits to `registration` are never overwritten.
      const patch = {
        log_level: logLevel,
        codex_client: {
          enforce_allowed_clients: enforceAllowedClients,
          enforce_codex_cli_only: enforceCodexCliOnly,
          default_fingerprint_mode: defaultFingerprintMode,
        },
        quota_auto_pause: {
          default_threshold_5h: p5,
          default_threshold_7d: p7,
        },
        scheduler: {
          weighted_enabled: weightedEnabled,
          adaptive_concurrency_enabled: adaptiveConcurrency,
          weight_priority: wp,
          weight_load: wl,
        },
      };
      await apiFetch('/api/v1/admin/settings', { method: 'PUT', body: JSON.stringify(patch) });
      qc.invalidateQueries({ queryKey: ['admin-settings'] });
      qc.invalidateQueries({ queryKey: ['admin-accounts'] });
      toast.success('运行时设置已保存并热生效（含全局配额暂停阈值与日志级别重载）');
    } catch (ex) {
      toast.error(ex, '保存运行时设置失败');
    } finally {
      setSavingRuntime(false);
    }
  };

  const runSimulation = async () => {
    const wp = weightPriority.trim() === '' ? Number.NaN : Number(weightPriority);
    const wl = weightLoad.trim() === '' ? Number.NaN : Number(weightLoad);
    if (!Number.isFinite(wp) || wp < 0 || wp > 100 || !Number.isFinite(wl) || wl < 0 || wl > 100) {
      toast.error(new Error('优先级权重与负载权重需为 0–100 之间的合法数值'));
      return;
    }
    const targetGid = simGroupId ? Number(simGroupId) : (groups[0]?.id ?? 1);
    setSimBusy(true);
    try {
      const res = await apiFetch<{ accounts: SimAccount[] }>(
        '/api/v1/admin/scheduler/simulate',
        {
          method: 'POST',
          body: JSON.stringify({
            group_id: targetGid,
            scheduler: {
              ...(settings?.scheduler as Record<string, unknown> | undefined),
              weighted_enabled: weightedEnabled,
              weight_priority: wp,
              weight_load: wl,
            },
          }),
        },
      );
      setSimResult(res.accounts ?? []);
      if ((res.accounts ?? []).length === 0) {
        toast.toast('当前路由池暂无可调度的活跃 OpenAI 账号', 'info');
      }
    } catch (ex) {
      toast.error(ex, '试算流量分配比例失败');
    } finally {
      setSimBusy(false);
    }
  };

  if (mode === 'settings') {
    return (
      <div className="flex flex-col gap-6 max-w-4xl">
        <div>
          <h1 className="text-[22px] font-semibold tracking-tight">系统设置与调度</h1>
          <p className="text-[13px] text-[var(--text-secondary)] mt-0.5">
            全站唯一配置中心（PostgreSQL <code className="font-mono-num px-1 py-0.5 rounded bg-[var(--bg-surface-alt)]">settings</code> 表持久化 + Redis Pub/Sub 集群实时热同步）
          </p>
        </div>

        {settingsError && (
          <div className="rounded-xl border border-[var(--sem-red)] bg-[var(--sem-red-bg)] px-4 py-3 text-[13px] text-[var(--sem-red)] flex items-center justify-between gap-3">
            <span>加载系统配置失败：{settingsErrObj instanceof Error ? settingsErrObj.message : '请重试'}</span>
            <button type="button" onClick={() => refetchSettings()} className="underline font-medium cursor-pointer shrink-0">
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
            填写允许自助注册的企业邮箱域名（逗号或换行分隔，如 <code className="font-mono-num">example.com</code>）。留空时系统将安全拒绝一切自助注册请求（Fail-Closed）。
          </p>
          <div className="flex items-center justify-between gap-4">
            <span className="text-[13px]">开启企业邮箱自助注册</span>
            <Switch checked={regEnabled} onChange={setRegEnabled} ariaLabel="开启企业邮箱自助注册" />
          </div>
          <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
            允许注册的邮箱域名列表
            <input
              value={domainsText}
              onChange={(e) => setDomainsText(e.target.value)}
              placeholder="例如：company.com, corp.example.org"
              className="g-input font-mono-num text-[13px]"
            />
          </label>
          <button type="submit" disabled={savingReg || !settings} className="g-btn-primary px-4 py-2 text-[13px] self-start inline-flex items-center gap-1.5 cursor-pointer disabled:opacity-50">
            <Save className="w-4 h-4" /> {savingReg ? '保存中…' : '保存注册域名策略'}
          </button>
        </form>

        <div className="g-card p-5 flex flex-col gap-4">
          <div className="flex items-center gap-2 text-[15px] font-semibold">
            <Sliders className="w-4 h-4 text-[var(--brand-primary)]" />
            加权无放回调度参数与动态日志级别
          </div>
          <div className="grid grid-cols-1 md:grid-cols-3 gap-3">
            <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]" title="内部配置键：weight_priority">
              优先级权重
              <input value={weightPriority} onChange={(e) => setWeightPriority(e.target.value)} className="g-input font-mono-num text-[13px]" />
            </label>
            <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]" title="内部配置键：weight_load">
              负载权重
              <input value={weightLoad} onChange={(e) => setWeightLoad(e.target.value)} className="g-input font-mono-num text-[13px]" />
            </label>
            <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
              运行时日志级别（免重启热切换）
              <select value={logLevel} onChange={(e) => setLogLevel(e.target.value)} className="g-input text-[13px]">
                <option value="error">error</option>
                <option value="warn">warn</option>
                <option value="info">info</option>
                <option value="debug">debug</option>
              </select>
            </label>
          </div>
          <div className="flex items-center justify-between gap-4">
            <span className="text-[13px]">启用平滑加权调度（关闭时回退严格优先级）</span>
            <Switch checked={weightedEnabled} onChange={setWeightedEnabled} ariaLabel="启用平滑加权调度" />
          </div>
          <div className="flex items-center justify-between gap-4">
            <div>
              <div className="text-[13px] font-medium">503 / 高报错账号自适应软降并发</div>
              <div className="text-[12px] text-[var(--text-secondary)]">
                当账号连续触发 503 Overloaded 或报错率 ≥ 25% 时，自动临时减半其调度并发（最低降至 1）并立即触发粘性会话逃逸；恢复成功后自动回升。
              </div>
            </div>
            <Switch checked={adaptiveConcurrency} onChange={setAdaptiveConcurrency} ariaLabel="503 / 高报错账号自适应软降并发" />
          </div>
          <div className="pt-3 border-t border-[var(--border-hairline)] flex flex-col gap-3">
            <div className="text-[13px] font-semibold">API 客户端访问控制</div>
            <div className="flex items-center justify-between gap-4">
              <div>
                <div className="text-[13px] font-medium">仅允许 Codex CLI / OpenAI SDK 访问</div>
                <div className="text-[12px] text-[var(--text-secondary)]">
                  默认开启。只放行 Codex CLI 与 OpenAI 官方 SDK，拒绝 Claude Code、浏览器、curl 等其他客户端。
                </div>
              </div>
              <Switch checked={enforceAllowedClients} onChange={setEnforceAllowedClients} ariaLabel="仅允许 Codex CLI / OpenAI SDK 访问" />
            </div>
            <div className="flex items-center justify-between gap-4">
              <div>
                <div className="text-[13px] font-medium">严格模式：全局仅允许 Codex 官方客户端</div>
                <div className="text-[12px] text-[var(--text-secondary)]">
                  默认关闭。开启后连 OpenAI SDK 也会拦截，只放行 Codex 官方客户端（用于风控收紧期保号）；关闭时以各账号独立开关为准。
                </div>
              </div>
              <Switch checked={enforceCodexCliOnly} onChange={setEnforceCodexCliOnly} ariaLabel="严格模式：全局仅允许 Codex 官方客户端" />
            </div>
            <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)] pt-1">
              <span className="text-[13px] font-medium text-[var(--text-primary)]">
                全局默认设备指纹收敛策略（单账号可独立覆盖）
              </span>
              <select
                value={defaultFingerprintMode}
                onChange={(e) => setDefaultFingerprintMode(e.target.value)}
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
                  step="1"
                  value={defaultPause5h}
                  onChange={(e) => setDefaultPause5h(e.target.value)}
                  className="g-input font-mono-num text-[13px]"
                />
              </label>
              <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
                全局默认 7d 窗口暂停线（%，默认 80）
                <input
                  type="number"
                  min="0"
                  max="100"
                  step="1"
                  value={defaultPause7d}
                  onChange={(e) => setDefaultPause7d(e.target.value)}
                  className="g-input font-mono-num text-[13px]"
                />
              </label>
            </div>
          </div>
          <div className="flex flex-wrap items-center gap-2.5 pt-2">
            <button type="button" disabled={savingRuntime || !settings} onClick={saveRuntimeSettings} className="g-btn-primary px-4 py-2 text-[13px] cursor-pointer disabled:opacity-50">
              {savingRuntime ? '保存中…' : '保存并热生效'}
            </button>
            <select
              value={simGroupId || (groups[0]?.id ? String(groups[0].id) : '1')}
              onChange={(e) => setSimGroupId(e.target.value)}
              className="g-input py-1.5 px-3 text-[13px] w-auto"
              aria-label="选择试算目标路由池"
            >
              {groups.length === 0 ? (
                <option value="1">试算目标池：默认池 (#1)</option>
              ) : (
                groups.map((g) => <option key={g.id} value={g.id}>试算目标池：{g.name}</option>)
              )}
            </select>
            <button
              type="button"
              disabled={simBusy}
              onClick={runSimulation}
              className="g-btn-tonal px-4 py-2 text-[13px] cursor-pointer disabled:opacity-50"
            >
              {simBusy ? '正在试算…' : '试算流量分配比例'}
            </button>
          </div>

          {simResult !== null && (
            <div className="pt-3 border-t border-[var(--border-hairline)] flex flex-col gap-2">
              <div className="text-[12px] font-semibold text-[var(--text-secondary)]">账号流量分配试算结果（不影响线上流量）</div>
              {simResult.length === 0 ? (
                <div className="text-[12px] text-[var(--text-tertiary)] py-2">
                  该路由池内暂无可调度的活跃 OpenAI 账号，请先在「OpenAI 账号池」中绑定账号。
                </div>
              ) : (
                simResult.map((r) => (
                  <div key={r.account_id} className="flex items-center gap-3 text-[12px] font-mono-num">
                    <span className="w-40 truncate">{r.account_name} (P{r.priority})</span>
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

  return (
    <div className="flex flex-col gap-5">
      <div className="flex items-center justify-between gap-3">
        <h1 className="text-[22px] font-semibold tracking-tight">全局日志与审计</h1>
        <div className="inline-flex rounded-full bg-[var(--bg-surface-alt)] p-0.5 border border-[var(--border-hairline)]">
          {(['usage', 'errors', 'audit'] as const).map((t) => (
            <button
              key={t}
              type="button"
              onClick={() => setLogTab(t)}
              className={`px-4 py-1.5 rounded-full text-[13px] font-medium cursor-pointer ${
                logTab === t ? 'bg-[var(--bg-surface)] text-[var(--brand-primary)]' : 'text-[var(--text-secondary)]'
              }`}
            >
              {t === 'usage' ? '全局调用' : t === 'errors' ? '异常诊断' : '管理审计'}
            </button>
          ))}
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
                  <option key={m} value={m}>{m}</option>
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
                {adminAccounts.map((a) => (
                  <option key={a.id} value={a.id}>{a.name}</option>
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
                {groups.map((g) => (
                  <option key={g.id} value={g.id}>{g.name}</option>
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
                  <option key={ep} value={ep}>{ep}</option>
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
          <div className="flex items-center justify-between gap-2 pt-1">
            <span className="text-[12px] text-[var(--text-tertiary)] font-mono-num">
              共 {usageLogs?.total ?? (usageLogs?.items?.length ?? 0)} 条记录
            </span>
            <div className="flex items-center gap-2">
              <button
                type="button"
                onClick={() => refetchAdminUsage()}
                className="g-btn-outline px-3 py-1.5 text-[12px] inline-flex items-center gap-1 cursor-pointer"
              >
                <RefreshCw className={`w-3.5 h-3.5 ${usageFetching ? 'animate-spin' : ''}`} />
                刷新
              </button>
              <button
                type="button"
                onClick={() => {
                  setFUserId(''); setFKeyId(''); setFModel(''); setFAccountId('');
                  setFGroupId(''); setFEndpoint(''); setFStream('all'); setFRange('7d'); setFPage(1);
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

      <div className="g-card overflow-x-auto">
        {logTab === 'usage' && (() => {
          const adminTotal = usageLogs?.total ?? (usageLogs?.items?.length ?? 0);
          const adminPages = Math.max(1, Math.ceil(adminTotal / 30));
          return (
          <>
          <table className="w-full text-left border-collapse text-[13px]">
            <thead>
              <tr className="border-b border-[var(--border-hairline)] text-[11px] uppercase tracking-wider text-[var(--text-tertiary)]">
                <th className="py-2.5 px-4 font-medium">时间</th>
                <th className="py-2.5 px-4 font-medium">用户</th>
                <th className="py-2.5 px-4 font-medium">API 密钥</th>
                <th className="py-2.5 px-4 font-medium">账号 / 分组</th>
                <th className="py-2.5 px-4 font-medium">模型 / 类型</th>
                <th className="py-2.5 px-4 font-medium text-right">输入 / 缓存 / 输出</th>
                <th className="py-2.5 px-4 font-medium text-right">TTFT / 耗时</th>
                <th className="py-2.5 px-4 font-medium text-right">实扣</th>
              </tr>
            </thead>
            <tbody className="divide-y divide-[var(--border-hairline)]">
              {usageError ? (
                <tr>
                  <td colSpan={8} className="py-10 text-center text-[var(--sem-red)]">
                    加载调用记录失败：{usageErrObj instanceof Error ? usageErrObj.message : '请重试'}{' '}
                    <button type="button" onClick={() => refetchAdminUsage()} className="underline ml-2 cursor-pointer">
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
                    <EmptyState icon={<FileText className="w-5 h-5" />} title="暂无匹配的调用记录" description="请调整上方筛选条件，或等待团队成员发起新请求。" />
                  </td>
                </tr>
              ) : (
                (usageLogs?.items ?? []).map((it) => (
                  <tr key={String(it.id)} className="hover:bg-[var(--bg-surface-hover)]">
                    <td className="py-2.5 px-4 text-[12px] text-[var(--text-secondary)] whitespace-nowrap">{formatRelativeTime(String(it.created_at ?? ''))}</td>
                    <td className="py-2.5 px-4 text-[12px]">
                      <div className="font-medium">{String(it.username ?? '')}</div>
                      <div className="font-mono-num text-[11px] text-[var(--text-tertiary)]">{String(it.user_email ?? '')}</div>
                    </td>
                    <td className="py-2.5 px-4 text-[12px] whitespace-nowrap">{String(it.api_key_name ?? `#${it.api_key_id ?? ''}`)}</td>
                    <td className="py-2.5 px-4 text-[12px]">
                      <div>{String(it.account_name ?? it.account_id ?? '')}</div>
                      {Boolean(it.group_name) && (
                        <span className="inline-block mt-0.5 px-1.5 py-0.2 rounded text-[10px] bg-[var(--bg-surface-alt)] text-[var(--text-secondary)]">
                          {String(it.group_name)}
                        </span>
                      )}
                    </td>
                    <td className="py-2.5 px-4 font-mono-num whitespace-nowrap">
                      <div className="inline-flex items-center gap-1.5">
                        <span>{String(it.model ?? '')}</span>
                        <span className="px-1.5 py-0.5 rounded text-[10px] bg-[var(--bg-surface-alt)] text-[var(--text-secondary)]">
                          {it.stream ? '流式' : '非流式'}
                        </span>
                      </div>
                    </td>
                    <td className="py-2.5 px-4 font-mono-num text-right text-[12px] whitespace-nowrap">
                      {formatCompactNumber(Number(it.input_tokens ?? 0))} /{' '}
                      <span className="text-[var(--sem-green)]">{formatCompactNumber(Number(it.cache_read_tokens ?? 0))}</span> /{' '}
                      {formatCompactNumber(Number(it.output_tokens ?? 0))}
                    </td>
                    <td className="py-2.5 px-4 font-mono-num text-right text-[12px] text-[var(--text-secondary)] whitespace-nowrap">
                      {formatDurationMs(it.first_token_ms != null ? Number(it.first_token_ms) : null)} / {formatDurationMs(Number(it.duration_ms ?? 0))}
                    </td>
                    <td className="py-2.5 px-4 font-mono-num text-right font-medium whitespace-nowrap">{formatUsd(String(it.actual_cost ?? '0'), 4)}</td>
                  </tr>
                ))
              )}
            </tbody>
          </table>
          {adminPages > 1 && (
            <div className="px-4 py-3 border-t border-[var(--border-hairline)] flex items-center justify-between text-[12px] text-[var(--text-secondary)]">
              <span className="font-mono-num">第 {fPage} / {adminPages} 页（共 {adminTotal} 条）</span>
              <div className="flex items-center gap-1.5">
                <button
                  type="button"
                  disabled={fPage <= 1}
                  onClick={() => setFPage((p) => Math.max(1, p - 1))}
                  className="g-btn-outline px-2.5 py-1 inline-flex items-center gap-1 disabled:opacity-40 cursor-pointer"
                >
                  <ChevronLeft className="w-3.5 h-3.5" /> 上一页
                </button>
                <button
                  type="button"
                  disabled={fPage >= adminPages}
                  onClick={() => setFPage((p) => Math.min(adminPages, p + 1))}
                  className="g-btn-outline px-2.5 py-1 inline-flex items-center gap-1 disabled:opacity-40 cursor-pointer"
                >
                  下一页 <ChevronRight className="w-3.5 h-3.5" />
                </button>
              </div>
            </div>
          )}
          </>
          );
        })()}

        {logTab === 'errors' && (
          <table className="w-full text-left border-collapse text-[13px]">
            <thead>
              <tr className="border-b border-[var(--border-hairline)] text-[11px] uppercase tracking-wider text-[var(--text-tertiary)]">
                <th className="py-2.5 px-4 font-medium">时间</th>
                <th className="py-2.5 px-4 font-medium">状态 / 阶段</th>
                <th className="py-2.5 px-4 font-medium">端点 / 模型</th>
                <th className="py-2.5 px-4 font-medium">内部诊断详情</th>
              </tr>
            </thead>
            <tbody className="divide-y divide-[var(--border-hairline)]">
              {errError ? (
                <tr>
                  <td colSpan={4} className="py-10 text-center text-[var(--sem-red)]">
                    加载异常诊断失败：{errErrObj instanceof Error ? errErrObj.message : '请重试'}{' '}
                    <button type="button" onClick={() => refetchErrLogs()} className="underline ml-2 cursor-pointer">
                      重试
                    </button>
                  </td>
                </tr>
              ) : errLoading ? (
                <tr>
                  <td colSpan={4} className="py-10 text-center text-[var(--text-secondary)]">
                    加载异常诊断中…
                  </td>
                </tr>
              ) : (errLogs?.items ?? []).length === 0 ? (
                <tr>
                  <td colSpan={4}>
                    <EmptyState icon={<FileText className="w-5 h-5" />} title="暂无异常记录" description="网关与上游当前运行平稳，无错误事件。" />
                  </td>
                </tr>
              ) : (
                (errLogs?.items ?? []).map((e) => (
                  <tr key={String(e.id)}>
                    <td className="py-2.5 px-4 text-[12px] text-[var(--text-secondary)] whitespace-nowrap">{formatRelativeTime(String(e.created_at ?? ''))}</td>
                    <td className="py-2.5 px-4 whitespace-nowrap"><span className="font-mono-num text-[11px] px-2 py-0.5 rounded-full bg-[var(--sem-red-bg)] text-[var(--sem-red)]">{String(e.status_code ?? '')} · {String(e.error_phase ?? '')}</span></td>
                    <td className="py-2.5 px-4 font-mono-num text-[12px] whitespace-nowrap">{String(e.endpoint ?? '')} · {String(e.model ?? '—')}</td>
                    <td className="py-2.5 px-4 text-[12px] font-mono-num break-all">{String(e.internal_message ?? e.user_safe_message ?? '')}</td>
                  </tr>
                ))
              )}
            </tbody>
          </table>
        )}

        {logTab === 'errors' && errTotalPages > 1 && (
          <div className="px-4 py-3 border-t border-[var(--border-hairline)] flex items-center justify-between text-[12px] text-[var(--text-secondary)]">
            <span className="font-mono-num">第 {errPage} / {errTotalPages} 页（共 {errTotal} 条）</span>
            <div className="flex items-center gap-1.5">
              <button
                type="button"
                disabled={errPage <= 1}
                onClick={() => setErrPage((p) => Math.max(1, p - 1))}
                className="g-btn-outline px-2.5 py-1 inline-flex items-center gap-1 disabled:opacity-40 cursor-pointer"
              >
                <ChevronLeft className="w-3.5 h-3.5" /> 上一页
              </button>
              <button
                type="button"
                disabled={errPage >= errTotalPages}
                onClick={() => setErrPage((p) => Math.min(errTotalPages, p + 1))}
                className="g-btn-outline px-2.5 py-1 inline-flex items-center gap-1 disabled:opacity-40 cursor-pointer"
              >
                下一页 <ChevronRight className="w-3.5 h-3.5" />
              </button>
            </div>
          </div>
        )}

        {logTab === 'audit' && (
          <table className="w-full text-left border-collapse text-[13px]">
            <thead>
              <tr className="border-b border-[var(--border-hairline)] text-[11px] uppercase tracking-wider text-[var(--text-tertiary)]">
                <th className="py-2.5 px-4 font-medium">时间</th>
                <th className="py-2.5 px-4 font-medium">操作人</th>
                <th className="py-2.5 px-4 font-medium">动作 / 目标</th>
                <th className="py-2.5 px-4 font-medium">变更详情</th>
              </tr>
            </thead>
            <tbody className="divide-y divide-[var(--border-hairline)]">
              {auditError ? (
                <tr>
                  <td colSpan={4} className="py-10 text-center text-[var(--sem-red)]">
                    加载审计日志失败：{auditErrObj instanceof Error ? auditErrObj.message : '请重试'}{' '}
                    <button type="button" onClick={() => refetchAuditLogs()} className="underline ml-2 cursor-pointer">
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
                    <EmptyState icon={<FileText className="w-5 h-5" />} title="暂无审计日志" description="管理员变更记录将自动归档展示于此。" />
                  </td>
                </tr>
              ) : (
                (auditLogs?.items ?? []).map((a) => (
                <tr key={String(a.id)}>
                  <td className="py-2.5 px-4 text-[12px] text-[var(--text-secondary)] whitespace-nowrap">{formatRelativeTime(String(a.created_at ?? ''))}</td>
                  <td className="py-2.5 px-4 font-mono-num text-[12px] whitespace-nowrap">{String(a.actor_email ?? '')}</td>
                  <td className="py-2.5 px-4 font-mono-num text-[12px] whitespace-nowrap">{String(a.action ?? '')} ({String(a.target_type ?? '')}:{String(a.target_id ?? '')})</td>
                  <td className="py-2.5 px-4 font-mono-num text-[11px] text-[var(--text-secondary)] max-w-md">
                    {a.detail && typeof a.detail === 'object' && !Array.isArray(a.detail) ? (
                      <div className="flex flex-wrap gap-1.5">
                        {Object.entries(a.detail as Record<string, unknown>).map(([k, v]) => (
                          <span
                            key={k}
                            className="inline-flex items-baseline gap-1 px-2 py-0.5 rounded-md bg-[var(--bg-surface-alt)] border border-[var(--border-hairline)] break-words"
                          >
                            <span className="text-[var(--text-tertiary)]">{k}:</span>
                            <span className="text-[var(--text-primary)]">
                              {typeof v === 'object' ? JSON.stringify(v) : String(v ?? '—')}
                            </span>
                          </span>
                        ))}
                      </div>
                    ) : (
                      <span className="break-words">{String(a.detail ?? '—')}</span>
                    )}
                  </td>
                </tr>
                ))
              )}
            </tbody>
          </table>
        )}

        {logTab === 'audit' && auditTotalPages > 1 && (
          <div className="px-4 py-3 border-t border-[var(--border-hairline)] flex items-center justify-between text-[12px] text-[var(--text-secondary)]">
            <span className="font-mono-num">第 {auditPage} / {auditTotalPages} 页（共 {auditTotal} 条）</span>
            <div className="flex items-center gap-1.5">
              <button
                type="button"
                disabled={auditPage <= 1}
                onClick={() => setAuditPage((p) => Math.max(1, p - 1))}
                className="g-btn-outline px-2.5 py-1 inline-flex items-center gap-1 disabled:opacity-40 cursor-pointer"
              >
                <ChevronLeft className="w-3.5 h-3.5" /> 上一页
              </button>
              <button
                type="button"
                disabled={auditPage >= auditTotalPages}
                onClick={() => setAuditPage((p) => Math.min(auditTotalPages, p + 1))}
                className="g-btn-outline px-2.5 py-1 inline-flex items-center gap-1 disabled:opacity-40 cursor-pointer"
              >
                下一页 <ChevronRight className="w-3.5 h-3.5" />
              </button>
            </div>
          </div>
        )}
      </div>
    </div>
  );
}
