import { useEffect, useState, type FormEvent } from 'react';
import { useQuery, useQueryClient } from '@tanstack/react-query';
import { CheckCircle2, Mail, Save, Sliders } from 'lucide-react';
import { apiFetch } from '../api/client';
import { formatCompactNumber, formatRelativeTime, formatUsd } from '../utils/format';

export function AdminSettingsLogsPage({ mode }: { mode: 'settings' | 'logs' }) {
  const qc = useQueryClient();
  const [domainsText, setDomainsText] = useState('');
  const [regEnabled, setRegEnabled] = useState(true);
  const [logLevel, setLogLevel] = useState('info');
  const [enforceAllowedClients, setEnforceAllowedClients] = useState(true);
  const [enforceCodexCliOnly, setEnforceCodexCliOnly] = useState(false);
  const [weightedEnabled, setWeightedEnabled] = useState(true);
  const [alpha, setAlpha] = useState('2.5');
  const [beta, setBeta] = useState('2.0');
  const [simResult, setSimResult] = useState<Array<{ name: string; priority: number; probability: number }>>([]);
  const [savedMsg, setSavedMsg] = useState<string | null>(null);
  const [logTab, setLogTab] = useState<'usage' | 'errors' | 'audit'>('usage');

  const { data: settings } = useQuery<Record<string, unknown>>({
    queryKey: ['admin-settings'],
    queryFn: () => apiFetch('/api/v1/admin/settings'),
    enabled: mode === 'settings',
  });

  useEffect(() => {
    if (!settings) return;
    const reg = (settings.registration ?? {}) as { enabled?: boolean; allowed_email_domains?: string[] };
    const sch = (settings.scheduler ?? {}) as { weighted_enabled?: boolean; priority_decay?: number; load_penalty?: number };
    const codex = (settings.codex_client ?? {}) as { enforce_allowed_clients?: boolean; enforce_codex_cli_only?: boolean };
    setRegEnabled(reg.enabled ?? true);
    setDomainsText((reg.allowed_email_domains ?? []).join(', '));
    setLogLevel(String(settings.log_level ?? 'info'));
    setEnforceAllowedClients(codex.enforce_allowed_clients ?? true);
    setEnforceCodexCliOnly(codex.enforce_codex_cli_only ?? false);
    setWeightedEnabled(sch.weighted_enabled ?? true);
    if (sch.priority_decay != null) setAlpha(String(sch.priority_decay));
    if (sch.load_penalty != null) setBeta(String(sch.load_penalty));
  }, [settings]);

  const { data: usageLogs } = useQuery<{ items: Array<Record<string, unknown>> }>({
    queryKey: ['admin-usage'],
    queryFn: () => apiFetch('/api/v1/admin/usage?page=1&page_size=50'),
    enabled: mode === 'logs' && logTab === 'usage',
  });
  const { data: errLogs } = useQuery<{ items: Array<Record<string, unknown>> }>({
    queryKey: ['admin-errors'],
    queryFn: () => apiFetch('/api/v1/admin/errors?page=1&page_size=50'),
    enabled: mode === 'logs' && logTab === 'errors',
  });
  const { data: auditLogs } = useQuery<{ items: Array<Record<string, unknown>> }>({
    queryKey: ['admin-audit'],
    queryFn: () => apiFetch('/api/v1/admin/audit-logs?page=1&page_size=50'),
    enabled: mode === 'logs' && logTab === 'audit',
  });

  const saveRegistrationDomains = async (e: FormEvent) => {
    e.preventDefault();
    setSavedMsg(null);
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
    setSavedMsg('企业邮箱注册域名白名单已持久化写入数据库并实时生效');
  };

  const saveRuntimeSettings = async () => {
    if (!settings) return;
    setSavedMsg(null);
    const next = {
      ...settings,
      log_level: logLevel,
      codex_client: {
        ...(settings.codex_client as Record<string, unknown>),
        enforce_allowed_clients: enforceAllowedClients,
        enforce_codex_cli_only: enforceCodexCliOnly,
      },
      scheduler: {
        ...(settings.scheduler as Record<string, unknown>),
        weighted_enabled: weightedEnabled,
        priority_decay: Number(alpha) || 2.5,
        load_penalty: Number(beta) || 2.0,
      },
    };
    await apiFetch('/api/v1/admin/settings', { method: 'PUT', body: JSON.stringify(next) });
    qc.invalidateQueries({ queryKey: ['admin-settings'] });
    setSavedMsg('运行时设置已保存并热生效（含日志级别重载）');
  };

  const runSimulation = async () => {
    const res = await apiFetch<{ probabilities: Array<{ name: string; priority: number; probability: number }> }>(
      '/api/v1/admin/scheduler/simulate',
      {
        method: 'POST',
        body: JSON.stringify({
          group_id: 1,
          weighted_enabled: weightedEnabled,
          priority_decay: Number(alpha) || 2.5,
          load_penalty: Number(beta) || 2.0,
        }),
      },
    );
    setSimResult(res.probabilities ?? []);
  };

  if (mode === 'settings') {
    return (
      <div className="flex flex-col gap-6 max-w-4xl">
        <div>
          <h1 className="text-[22px] font-semibold tracking-tight">系统设置与调度仿真</h1>
          <p className="text-[13px] text-[var(--text-secondary)] mt-0.5">
            单一权威配置中心（PostgreSQL `settings` 持久化 + Redis Pub/Sub 集群实时热同步）
          </p>
        </div>

        {savedMsg && (
          <div className="rounded-xl bg-[var(--sem-green-bg)] text-[var(--sem-green)] px-4 py-2.5 text-[13px] flex items-center gap-2">
            <CheckCircle2 className="w-4 h-4" />
            {savedMsg}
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
          <label className="inline-flex items-center gap-2 text-[13px]">
            <input type="checkbox" checked={regEnabled} onChange={(e) => setRegEnabled(e.target.checked)} />
            开启企业邮箱自助注册
          </label>
          <input
            value={domainsText}
            onChange={(e) => setDomainsText(e.target.value)}
            placeholder="例如：company.com, corp.example.org"
            className="g-input font-mono-num text-[13px]"
          />
          <button type="submit" className="g-btn-primary px-4 py-2 text-[13px] self-start inline-flex items-center gap-1.5 cursor-pointer">
            <Save className="w-4 h-4" /> 保存注册域名策略
          </button>
        </form>

        <div className="g-card p-5 flex flex-col gap-4">
          <div className="flex items-center gap-2 text-[15px] font-semibold">
            <Sliders className="w-4 h-4 text-[var(--brand-primary)]" />
            加权无放回调度参数与动态日志级别
          </div>
          <div className="grid grid-cols-1 md:grid-cols-3 gap-3">
            <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
              优先级衰减系数
              <input value={alpha} onChange={(e) => setAlpha(e.target.value)} className="g-input font-mono-num text-[13px]" />
            </label>
            <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
              负载惩罚指数
              <input value={beta} onChange={(e) => setBeta(e.target.value)} className="g-input font-mono-num text-[13px]" />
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
          <label className="inline-flex items-center gap-2 text-[13px]">
            <input type="checkbox" checked={weightedEnabled} onChange={(e) => setWeightedEnabled(e.target.checked)} />
            启用平滑加权调度（关闭时回退严格优先级）
          </label>
          <div className="pt-3 border-t border-[var(--border-hairline)] flex flex-col gap-3">
            <div className="text-[13px] font-semibold">API 客户端访问控制（对齐 sub2api）</div>
            <div className="flex items-center justify-between gap-4">
              <div>
                <div className="text-[13px] font-medium">仅允许 Codex CLI / OpenAI SDK 访问</div>
                <div className="text-[12px] text-[var(--text-secondary)]">
                  默认开启。开启后网关仅放行 Codex 官方客户端家族与 OpenAI 官方 SDK，拒绝 Claude Code、浏览器及其他客户端。
                </div>
              </div>
              <button
                type="button"
                role="switch"
                aria-checked={enforceAllowedClients}
                onClick={() => setEnforceAllowedClients((v) => !v)}
                className={`relative inline-flex h-6 w-11 shrink-0 items-center rounded-full transition-colors cursor-pointer ${
                  enforceAllowedClients ? 'bg-[var(--sem-green)]' : 'bg-[var(--border-strong)]'
                }`}
              >
                <span className={`inline-block h-4 w-4 transform rounded-full bg-white transition-transform ${enforceAllowedClients ? 'translate-x-6' : 'translate-x-1'}`} />
              </button>
            </div>
            <div className="flex items-center justify-between gap-4">
              <div>
                <div className="text-[13px] font-medium">仅允许 Codex 官方客户端（全局 OAuth 开关）</div>
                <div className="text-[12px] text-[var(--text-secondary)]">
                  仅对 OpenAI OAuth 生效。开启后仅允许 Codex 官方客户端家族访问；关闭后完全绕过并保持账号级开关与原逻辑。
                </div>
              </div>
              <button
                type="button"
                role="switch"
                aria-checked={enforceCodexCliOnly}
                onClick={() => setEnforceCodexCliOnly((v) => !v)}
                className={`relative inline-flex h-6 w-11 shrink-0 items-center rounded-full transition-colors cursor-pointer ${
                  enforceCodexCliOnly ? 'bg-[var(--sem-green)]' : 'bg-[var(--border-strong)]'
                }`}
              >
                <span className={`inline-block h-4 w-4 transform rounded-full bg-white transition-transform ${enforceCodexCliOnly ? 'translate-x-6' : 'translate-x-1'}`} />
              </button>
            </div>
          </div>
          <div className="flex flex-wrap gap-2">
            <button type="button" onClick={saveRuntimeSettings} className="g-btn-primary px-4 py-2 text-[13px] cursor-pointer">
              保存并热生效
            </button>
            <button type="button" onClick={runSimulation} className="g-btn-tonal px-4 py-2 text-[13px] cursor-pointer">
              预览默认池概率分布
            </button>
          </div>

          {simResult.length > 0 && (
            <div className="pt-3 border-t border-[var(--border-hairline)] flex flex-col gap-2">
              <div className="text-[12px] font-semibold text-[var(--text-secondary)]">调度命中概率预览</div>
              {simResult.map((r) => (
                <div key={r.name} className="flex items-center gap-3 text-[12px] font-mono-num">
                  <span className="w-36 truncate">{r.name} (P{r.priority})</span>
                  <div className="flex-1 h-2 rounded-full bg-[var(--bg-surface-alt)] overflow-hidden">
                    <div className="h-full bg-[var(--brand-primary)]" style={{ width: `${(r.probability * 100).toFixed(1)}%` }} />
                  </div>
                  <span className="w-14 text-right">{(r.probability * 100).toFixed(1)}%</span>
                </div>
              ))}
            </div>
          )}
        </div>
      </div>
    );
  }

  return (
    <div className="flex flex-col gap-5">
      <div className="flex items-center justify-between gap-3">
        <h1 className="text-[22px] font-semibold tracking-tight">全局调用、错误与审计日志</h1>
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

      <div className="g-card overflow-x-auto">
        {logTab === 'usage' && (
          <table className="w-full text-left border-collapse text-[13px]">
            <thead>
              <tr className="border-b border-[var(--border-hairline)] text-[11px] uppercase tracking-wider text-[var(--text-tertiary)]">
                <th className="py-2.5 px-4 font-medium">时间</th>
                <th className="py-2.5 px-4 font-medium">用户</th>
                <th className="py-2.5 px-4 font-medium">账号</th>
                <th className="py-2.5 px-4 font-medium">模型</th>
                <th className="py-2.5 px-4 font-medium text-right">Tokens</th>
                <th className="py-2.5 px-4 font-medium text-right">实扣</th>
              </tr>
            </thead>
            <tbody className="divide-y divide-[var(--border-hairline)]">
              {(usageLogs?.items ?? []).map((it) => (
                <tr key={String(it.id)}>
                  <td className="py-2.5 px-4 text-[12px] text-[var(--text-secondary)]">{formatRelativeTime(String(it.created_at ?? ''))}</td>
                  <td className="py-2.5 px-4 font-mono-num text-[12px]">{String(it.user_email ?? '')}</td>
                  <td className="py-2.5 px-4 text-[12px]">{String(it.account_name ?? it.account_id ?? '')}</td>
                  <td className="py-2.5 px-4 font-mono-num">{String(it.model ?? '')}</td>
                  <td className="py-2.5 px-4 font-mono-num text-right">{formatCompactNumber(Number(it.total_tokens ?? 0))}</td>
                  <td className="py-2.5 px-4 font-mono-num text-right">{formatUsd(String(it.actual_cost ?? '0'), 4)}</td>
                </tr>
              ))}
            </tbody>
          </table>
        )}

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
              {(errLogs?.items ?? []).map((e) => (
                <tr key={String(e.id)}>
                  <td className="py-2.5 px-4 text-[12px] text-[var(--text-secondary)]">{formatRelativeTime(String(e.created_at ?? ''))}</td>
                  <td className="py-2.5 px-4"><span className="font-mono-num text-[11px] px-2 py-0.5 rounded-full bg-[var(--sem-red-bg)] text-[var(--sem-red)]">{String(e.status_code ?? '')} · {String(e.error_phase ?? '')}</span></td>
                  <td className="py-2.5 px-4 font-mono-num text-[12px]">{String(e.endpoint ?? '')} · {String(e.model ?? '—')}</td>
                  <td className="py-2.5 px-4 text-[12px] font-mono-num break-all">{String(e.internal_message ?? e.user_safe_message ?? '')}</td>
                </tr>
              ))}
            </tbody>
          </table>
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
              {(auditLogs?.items ?? []).map((a) => (
                <tr key={String(a.id)}>
                  <td className="py-2.5 px-4 text-[12px] text-[var(--text-secondary)]">{formatRelativeTime(String(a.created_at ?? ''))}</td>
                  <td className="py-2.5 px-4 font-mono-num text-[12px]">{String(a.actor_email ?? '')}</td>
                  <td className="py-2.5 px-4 font-mono-num text-[12px]">{String(a.action ?? '')} ({String(a.target_type ?? '')}:{String(a.target_id ?? '')})</td>
                  <td className="py-2.5 px-4 font-mono-num text-[11px] text-[var(--text-secondary)] break-all">{JSON.stringify(a.detail ?? {})}</td>
                </tr>
              ))}
            </tbody>
          </table>
        )}
      </div>
    </div>
  );
}
