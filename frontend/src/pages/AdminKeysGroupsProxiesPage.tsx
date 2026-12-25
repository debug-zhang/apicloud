import { useEffect, useMemo, useState, type FormEvent } from 'react';
import { useQuery, useQueryClient } from '@tanstack/react-query';
import { Activity, AlertTriangle, Check, Globe, ListPlus, Pencil, Plus, RotateCcw, Search, SlidersHorizontal, Trash2, X } from 'lucide-react';
import { apiFetch } from '../api/client';
import { AccountStatusBadge } from '../components/AccountStatusBadge';
import { ConfirmDialog } from '../components/ConfirmDialog';
import { EmptyState } from '../components/EmptyState';
import { QuotaBar } from '../components/QuotaBar';
import { useToast } from '../components/ToastProvider';
import type { AccountItem, ApiKeyItem, GroupItem, ProxyItem } from '../types';
import {
  formatRelativeTime,
  parseLimit,
  parseQuickProxyLines,
  sortApiKeysByUsage,
  toNum,
} from '../utils/format';

export function AdminKeysGroupsProxiesPage({ mode }: { mode: 'keys' | 'groups' | 'proxies' }) {
  const qc = useQueryClient();
  const toast = useToast();
  const [gName, setGName] = useState('');
  const [gMult, setGMult] = useState('1.0');
  const [editGroup, setEditGroup] = useState<GroupItem | null>(null);
  const [egName, setEgName] = useState('');
  const [egDesc, setEgDesc] = useState('');
  const [egMult, setEgMult] = useState('1');
  const [egStatus, setEgStatus] = useState<'active' | 'disabled'>('active');
  const [egRpm, setEgRpm] = useState('');
  const [egAccountIds, setEgAccountIds] = useState<number[]>([]);
  const [egAccSearch, setEgAccSearch] = useState('');
  const [egSaving, setEgSaving] = useState(false);
  const [proxyModalOpen, setProxyModalOpen] = useState(false);
  const [proxyTab, setProxyTab] = useState<'quick' | 'standard'>('quick');
  const [quickText, setQuickText] = useState('');
  const [quickImporting, setQuickImporting] = useState(false);
  const [pName, setPName] = useState('');
  const [pProto, setPProto] = useState('http');
  const [pHost, setPHost] = useState('');
  const [pPort, setPPort] = useState('8080');
  const [pUser, setPUser] = useState('');
  const [pPass, setPPass] = useState('');
  const [pMaxAccounts, setPMaxAccounts] = useState('5');
  const [editProxy, setEditProxy] = useState<ProxyItem | null>(null);
  const [eName, setEName] = useState('');
  const [eProto, setEProto] = useState('http');
  const [eHost, setEHost] = useState('');
  const [ePort, setEPort] = useState('8080');
  const [eUser, setEUser] = useState('');
  const [ePass, setEPass] = useState('');
  const [eMaxAccounts, setEMaxAccounts] = useState('5');
  const [eSaving, setESaving] = useState(false);
  const [probingProxyIds, setProbingProxyIds] = useState<number[]>([]);
  const [probeAllBusy, setProbeAllBusy] = useState(false);
  const [confirmState, setConfirmState] = useState<{
    title: string;
    description: string;
    confirmLabel: string;
    danger?: boolean;
    onConfirm: () => Promise<void>;
  } | null>(null);
  const [confirmBusy, setConfirmBusy] = useState(false);

  const parsedQuick = useMemo(() => parseQuickProxyLines(quickText), [quickText]);

  useEffect(() => {
    setConfirmState(null);
    setProxyModalOpen(false);
    setEditProxy(null);
    setEditGroup(null);
  }, [mode]);

  const { data: keys = [] } = useQuery<ApiKeyItem[]>({
    queryKey: ['admin-keys'],
    queryFn: async () => sortApiKeysByUsage((await apiFetch<{ keys: ApiKeyItem[] }>('/api/v1/admin/keys')).keys ?? []),
    enabled: mode === 'keys',
  });

  const { data: groups = [] } = useQuery<GroupItem[]>({
    queryKey: ['admin-groups'],
    queryFn: async () => (await apiFetch<{ groups: GroupItem[] }>('/api/v1/admin/groups')).groups ?? [],
    enabled: mode === 'groups',
  });

  const { data: accounts = [] } = useQuery<AccountItem[]>({
    queryKey: ['admin-accounts'],
    queryFn: async () => (await apiFetch<{ accounts: AccountItem[] }>('/api/v1/admin/accounts')).accounts ?? [],
    enabled: mode === 'groups',
  });

  const accountNameMap = useMemo(() => {
    const m = new Map<number, AccountItem>();
    for (const a of accounts) m.set(a.id, a);
    return m;
  }, [accounts]);

  const filteredModalAccounts = useMemo(() => {
    const q = egAccSearch.trim().toLowerCase();
    if (!q) return accounts;
    return accounts.filter((a) =>
      [a.name, a.email ?? '', a.plan_type ?? '', a.proxy_name ?? ''].join(' ').toLowerCase().includes(q),
    );
  }, [accounts, egAccSearch]);

  const { data: proxies = [] } = useQuery<ProxyItem[]>({
    queryKey: ['admin-proxies'],
    queryFn: async () => (await apiFetch<{ proxies: ProxyItem[] }>('/api/v1/admin/proxies')).proxies ?? [],
    enabled: mode === 'proxies',
  });

  const resetKey = (id: number) => {
    setConfirmState({
      title: '清零 API Key 周期用量',
      description: '确认原子清零该 API Key 的 1d / 7d 窗口用量？',
      confirmLabel: '确认清零',
      onConfirm: async () => {
        await apiFetch(`/api/v1/admin/keys/${id}/reset-quota`, { method: 'POST' });
        qc.invalidateQueries({ queryKey: ['admin-keys'] });
        toast.success('已清零该 API Key 1d / 7d 用量');
      },
    });
  };

  const createGroup = async (e: FormEvent) => {
    e.preventDefault();
    try {
      await apiFetch('/api/v1/admin/groups', {
        method: 'POST',
        body: JSON.stringify({ name: gName.trim(), rate_multiplier: gMult.trim() || '1.0' }),
      });
      setGName('');
      qc.invalidateQueries({ queryKey: ['admin-groups'] });
      toast.success('路由分组创建成功');
    } catch (ex) {
      toast.error(ex, '创建路由分组失败');
    }
  };

  const openEditGroupModal = (g: GroupItem) => {
    setEditGroup(g);
    setEgName(g.name);
    setEgDesc(g.description ?? '');
    setEgMult(String(Number(g.rate_multiplier)));
    setEgStatus(g.status === 'disabled' ? 'disabled' : 'active');
    setEgRpm(g.rpm_limit != null ? String(g.rpm_limit) : '');
    setEgAccountIds(g.account_ids ?? []);
    setEgAccSearch('');
  };

  const toggleGroupAccount = (aid: number) => {
    setEgAccountIds((prev) => (prev.includes(aid) ? prev.filter((id) => id !== aid) : [...prev, aid]));
  };

  const handleUpdateGroup = async (e: FormEvent) => {
    e.preventDefault();
    if (!editGroup) return;
    const trimmedName = egName.trim();
    if (!trimmedName) {
      toast.error(new Error('分组名称不能为空'));
      return;
    }
    setEgSaving(true);
    try {
      await apiFetch(`/api/v1/admin/groups/${editGroup.id}`, {
        method: 'PUT',
        body: JSON.stringify({
          name: trimmedName,
          description: egDesc.trim(),
          status: egStatus,
          rate_multiplier: egMult.trim() || '1',
          rpm_limit: egRpm.trim() === '' ? null : Number(egRpm),
          account_ids: egAccountIds,
        }),
      });
      setEditGroup(null);
      qc.invalidateQueries({ queryKey: ['admin-groups'] });
      qc.invalidateQueries({ queryKey: ['admin-accounts'] });
      toast.success(`已更新路由分组「${trimmedName}」（已绑定 ${egAccountIds.length} 个账号）`);
    } catch (ex) {
      toast.error(ex, '更新路由分组失败');
    } finally {
      setEgSaving(false);
    }
  };

  const createProxy = async (e: FormEvent) => {
    e.preventDefault();
    try {
      await apiFetch('/api/v1/admin/proxies', {
        method: 'POST',
        body: JSON.stringify({
          name: pName.trim(),
          protocol: pProto,
          host: pHost.trim(),
          port: Number(pPort) || 8080,
          username: pUser.trim() || null,
          password: pPass || null,
          max_accounts: Number(pMaxAccounts) || 5,
        }),
      });
      setPName('');
      setPHost('');
      setPUser('');
      setPPass('');
      setPMaxAccounts('5');
      setProxyModalOpen(false);
      qc.invalidateQueries({ queryKey: ['admin-proxies'] });
      toast.success('静态出口代理已添加');
    } catch (ex) {
      toast.error(ex, '添加代理失败');
    }
  };

  const openEditProxyModal = (p: ProxyItem) => {
    setEditProxy(p);
    setEName(p.name);
    setEProto(p.protocol);
    setEHost(p.host);
    setEPort(String(p.port));
    setEUser(p.username ?? '');
    setEPass('');
    setEMaxAccounts(String(p.max_accounts ?? 5));
  };

  const handleUpdateProxy = async (e: FormEvent) => {
    e.preventDefault();
    if (!editProxy) return;
    setESaving(true);
    try {
      await apiFetch(`/api/v1/admin/proxies/${editProxy.id}`, {
        method: 'PUT',
        body: JSON.stringify({
          name: eName.trim(),
          protocol: eProto,
          host: eHost.trim(),
          port: Number(ePort) || 8080,
          username: eUser.trim() || null,
          password: ePass || undefined,
          max_accounts: Number(eMaxAccounts) || 5,
        }),
      });
      setEditProxy(null);
      qc.invalidateQueries({ queryKey: ['admin-proxies'] });
      toast.success(`已更新代理「${eName.trim()}」`);
    } catch (ex) {
      toast.error(ex, '更新代理失败');
    } finally {
      setESaving(false);
    }
  };

  const probeSingleProxy = async (p: ProxyItem) => {
    setProbingProxyIds((prev) => (prev.includes(p.id) ? prev : [...prev, p.id]));
    try {
      const res = await apiFetch<{
        last_quality_grade?: string;
        last_latency_ms?: number;
        last_geo?: string;
      }>(`/api/v1/admin/proxies/${p.id}/probe`, { method: 'POST' });
      qc.invalidateQueries({ queryKey: ['admin-proxies'] });
      toast.success(
        `代理「${p.name}」检测完成：等级 ${res.last_quality_grade ?? '—'} · ${res.last_latency_ms ?? 0}ms`,
      );
    } catch (ex) {
      toast.error(ex, `检测代理「${p.name}」失败`);
    } finally {
      setProbingProxyIds((prev) => prev.filter((id) => id !== p.id));
    }
  };

  const probeAllProxies = async () => {
    if (proxies.length === 0) return;
    setProbeAllBusy(true);
    let okCount = 0;
    let failCount = 0;
    // Bounded concurrency queue (max 3 concurrent probes) to avoid upstream rate-limits and FD spikes
    const concurrency = 3;
    let cursor = 0;
    const worker = async () => {
      while (cursor < proxies.length) {
        const p = proxies[cursor++];
        setProbingProxyIds((prev) => (prev.includes(p.id) ? prev : [...prev, p.id]));
        try {
          await apiFetch(`/api/v1/admin/proxies/${p.id}/probe`, { method: 'POST' });
          okCount += 1;
        } catch {
          failCount += 1;
        } finally {
          setProbingProxyIds((prev) => prev.filter((id) => id !== p.id));
        }
      }
    };
    try {
      await Promise.all(Array.from({ length: Math.min(concurrency, proxies.length) }, () => worker()));
      qc.invalidateQueries({ queryKey: ['admin-proxies'] });
      if (failCount === 0) {
        toast.success(`已完成全部 ${okCount} 个代理的出口 IP 画像检测`);
      } else {
        toast.toast(`代理检测完成：成功 ${okCount} 个，失败 ${failCount} 个`, 'info');
      }
    } finally {
      setProbeAllBusy(false);
    }
  };

  const handleQuickImportProxies = async (e: FormEvent) => {
    e.preventDefault();
    if (parsedQuick.valid.length === 0) return;
    setQuickImporting(true);
    let okCount = 0;
    let failCount = 0;
    try {
      for (const item of parsedQuick.valid) {
        try {
          await apiFetch('/api/v1/admin/proxies', {
            method: 'POST',
            body: JSON.stringify(item),
          });
          okCount += 1;
        } catch {
          failCount += 1;
        }
      }
      qc.invalidateQueries({ queryKey: ['admin-proxies'] });
      if (okCount > 0 && failCount === 0) {
        toast.success(`已成功导入 ${okCount} 个出口代理`);
        setQuickText('');
        setProxyModalOpen(false);
      } else if (okCount > 0) {
        toast.toast(`已导入 ${okCount} 个代理，${failCount} 个失败`, 'info');
      } else {
        toast.error(new Error('批量导入代理失败，请检查代理格式或名称是否重复'));
      }
    } finally {
      setQuickImporting(false);
    }
  };

  const confirmDialogEl = (
    <ConfirmDialog
      open={Boolean(confirmState)}
      title={confirmState?.title ?? ''}
      description={confirmState?.description ?? ''}
      confirmLabel={confirmState?.confirmLabel ?? '确认'}
      danger={confirmState?.danger}
      busy={confirmBusy}
      onCancel={() => setConfirmState(null)}
      onConfirm={async () => {
        if (!confirmState) return;
        setConfirmBusy(true);
        try {
          await confirmState.onConfirm();
          setConfirmState(null);
        } catch (ex) {
          toast.error(ex);
        } finally {
          setConfirmBusy(false);
        }
      }}
    />
  );

  if (mode === 'keys') {
    return (
      <div className="flex flex-col gap-5">
        <div>
          <h1 className="text-[22px] font-semibold tracking-tight">全局 API Key 治理</h1>
          <p className="text-[13px] text-[var(--text-secondary)] mt-0.5">
            按 1d / 7d 消耗降序展示全站 Key（1d 按自然日 00:00–23:59，7d 按周一 00:00–周日 23:59），支持一键原子清零
          </p>
        </div>
        <div className="g-card overflow-x-auto">
          <table className="w-full text-left border-collapse text-[13px]">
            <thead>
              <tr className="border-b border-[var(--border-hairline)] text-[11px] uppercase tracking-wider text-[var(--text-tertiary)]">
                <th className="py-2.5 px-4 font-medium">归属用户 / 团队</th>
                <th className="py-2.5 px-4 font-medium">Key 名称与掩码</th>
                <th className="py-2.5 px-4 font-medium">路由池</th>
                <th className="py-2.5 px-4 font-medium min-w-[230px]">1d / 7d 消耗</th>
                <th className="py-2.5 px-4 font-medium text-right">最近使用</th>
                <th className="py-2.5 px-4 font-medium text-right">操作</th>
              </tr>
            </thead>
            <tbody className="divide-y divide-[var(--border-hairline)]">
              {keys.map((k) => (
                <tr key={k.id} className="hover:bg-[var(--bg-surface-hover)]">
                  <td className="py-3 px-4">
                    <div className="font-medium">{k.user_email}</div>
                    <div className="text-[11px] text-[var(--text-tertiary)]">{k.team_name || '无团队'}</div>
                  </td>
                  <td className="py-3 px-4">
                    <div className="font-medium">{k.name}</div>
                    <div className="font-mono-num text-[11px] text-[var(--text-tertiary)]">{k.masked_key}</div>
                  </td>
                  <td className="py-3 px-4 text-[var(--text-secondary)]">{k.group_name}</td>
                  <td className="py-3 px-4">
                    <div className="flex flex-col gap-1">
                      <QuotaBar compact label="1d" used={toNum(k.usage_1d)} limit={parseLimit(k.rate_limit_1d)} />
                      <QuotaBar compact label="7d" used={toNum(k.usage_7d)} limit={parseLimit(k.rate_limit_7d)} />
                    </div>
                  </td>
                  <td className="py-3 px-4 text-right text-[12px] text-[var(--text-secondary)]">{formatRelativeTime(k.last_used_at)}</td>
                  <td className="py-3 px-4 text-right">
                    <button type="button" onClick={() => resetKey(k.id)} className="g-btn-outline px-2.5 py-1 text-[12px] inline-flex items-center gap-1 cursor-pointer">
                      <RotateCcw className="w-3 h-3" /> 清零
                    </button>
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
        {confirmDialogEl}
      </div>
    );
  }

  if (mode === 'groups') {
    return (
      <div className="flex flex-col gap-5">
        <div>
          <h1 className="text-[22px] font-semibold tracking-tight">路由分组策略</h1>
          <p className="text-[13px] text-[var(--text-secondary)] mt-0.5">
            管理 OpenAI 路由池与倍率（软删除后支持同名重建）
          </p>
        </div>
        <form onSubmit={createGroup} className="g-card p-5 grid grid-cols-1 sm:grid-cols-[1fr_140px_auto] gap-3 items-end">
          <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
            分组名称
            <input required value={gName} onChange={(e) => setGName(e.target.value)} placeholder="如 Codex-Pro-Pool" className="g-input text-[13px]" />
          </label>
          <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
            计费倍率
            <input type="number" step="0.1" min="0.1" value={gMult} onChange={(e) => setGMult(e.target.value)} placeholder="1.0" className="g-input text-[13px] font-mono-num" />
          </label>
          <button type="submit" className="g-btn-primary px-4 py-2 text-[13px] inline-flex items-center gap-1 cursor-pointer justify-center whitespace-nowrap">
            <Plus className="w-4 h-4" /> 新建分组
          </button>
        </form>
        <div className="g-card overflow-x-auto">
          <table className="w-full text-left border-collapse text-[13px]">
            <thead>
              <tr className="border-b border-[var(--border-hairline)] text-[11px] uppercase tracking-wider text-[var(--text-tertiary)]">
                <th className="py-2.5 px-4 font-medium">分组名称</th>
                <th className="py-2.5 px-4 font-medium">状态 / 倍率</th>
                <th className="py-2.5 px-4 font-medium">绑定账号</th>
                <th className="py-2.5 px-4 font-medium text-right">操作</th>
              </tr>
            </thead>
            <tbody className="divide-y divide-[var(--border-hairline)]">
              {groups.map((g) => {
                const boundIds = g.account_ids ?? [];
                return (
                  <tr key={g.id} className="hover:bg-[var(--bg-surface-hover)]">
                    <td className="py-3 px-4">
                      <div className="font-medium">{g.name}</div>
                      {g.description && (
                        <div className="text-[11px] text-[var(--text-tertiary)] mt-0.5">{g.description}</div>
                      )}
                    </td>
                    <td className="py-3 px-4 font-mono-num text-[12px]">
                      <div className="inline-flex items-center gap-2">
                        <span
                          className={`px-2 py-0.5 rounded-full text-[11px] ${
                            g.status === 'disabled'
                              ? 'bg-[var(--sem-red-bg)] text-[var(--sem-red)]'
                              : 'bg-[var(--sem-green-bg)] text-[var(--sem-green)]'
                          }`}
                        >
                          {g.status === 'disabled' ? '已停用' : '启用中'}
                        </span>
                        <span>{Number(g.rate_multiplier)}x</span>
                        {g.rpm_limit ? (
                          <span className="text-[11px] text-[var(--text-tertiary)]">· {g.rpm_limit} RPM</span>
                        ) : null}
                      </div>
                    </td>
                    <td className="py-3 px-4">
                      <div className="flex flex-wrap items-center gap-1.5">
                        <span className="font-mono-num text-[12px] text-[var(--text-secondary)] mr-1">
                          {boundIds.length || g.account_count || 0} 个
                        </span>
                        {boundIds.slice(0, 6).map((aid) => {
                          const acc = accountNameMap.get(aid);
                          return (
                            <span
                              key={aid}
                              className="inline-flex items-center px-2 py-0.5 rounded-full text-[11px] bg-[var(--bg-surface-alt)] text-[var(--text-secondary)]"
                            >
                              {acc ? acc.name : `账号 #${aid}`}
                            </span>
                          );
                        })}
                        {boundIds.length > 6 && (
                          <span className="text-[11px] text-[var(--text-tertiary)]">+{boundIds.length - 6}</span>
                        )}
                      </div>
                    </td>
                    <td className="py-3 px-4 text-right whitespace-nowrap">
                      <button
                        type="button"
                        onClick={() => openEditGroupModal(g)}
                        aria-label={`编辑分组 ${g.name}`}
                        title="编辑分组与绑定账号"
                        className="p-1.5 rounded-lg text-[var(--text-secondary)] hover:text-[var(--brand-primary)] cursor-pointer mr-0.5"
                      >
                        <Pencil className="w-4 h-4" />
                      </button>
                      <button
                        type="button"
                        aria-label={`删除分组 ${g.name}`}
                        title="删除分组"
                        onClick={() =>
                          setConfirmState({
                            title: '删除路由分组',
                            description: `确认删除路由分组「${g.name}」？`,
                            confirmLabel: '确认删除',
                            danger: true,
                            onConfirm: async () => {
                              await apiFetch(`/api/v1/admin/groups/${g.id}`, { method: 'DELETE' });
                              qc.invalidateQueries({ queryKey: ['admin-groups'] });
                              qc.invalidateQueries({ queryKey: ['admin-accounts'] });
                              qc.invalidateQueries({ queryKey: ['admin-teams'] });
                              toast.success(`已删除路由分组「${g.name}」`);
                            },
                          })
                        }
                        className="p-1.5 rounded-lg text-[var(--text-tertiary)] hover:text-[var(--sem-red)] cursor-pointer"
                      >
                        <Trash2 className="w-4 h-4" />
                      </button>
                    </td>
                  </tr>
                );
              })}
            </tbody>
          </table>
        </div>

        {editGroup && (
          <div
            role="dialog"
            aria-modal="true"
            aria-label="编辑路由分组"
            className="fixed inset-0 z-50 flex items-center justify-center bg-black/50 p-4"
            onClick={() => !egSaving && setEditGroup(null)}
          >
            <form
              onSubmit={handleUpdateGroup}
              className="g-card w-full max-w-2xl flex flex-col max-h-[85vh] overflow-hidden"
              style={{ boxShadow: 'var(--shadow-popover)' }}
              onClick={(e) => e.stopPropagation()}
            >
              <div className="px-6 py-4 border-b border-[var(--border-hairline)] flex items-center justify-between gap-2 shrink-0">
                <div className="flex items-center gap-2 text-[17px] font-semibold min-w-0">
                  <SlidersHorizontal className="w-5 h-5 text-[var(--brand-primary)] shrink-0" />
                  <span className="truncate">编辑路由分组 — {editGroup.name}</span>
                </div>
                <button
                  type="button"
                  aria-label="关闭"
                  disabled={egSaving}
                  onClick={() => setEditGroup(null)}
                  className="p-1.5 rounded-full hover:bg-[var(--bg-surface-alt)] text-[var(--text-tertiary)] cursor-pointer shrink-0"
                >
                  <X className="w-4 h-4" />
                </button>
              </div>
              <div className="px-6 py-5 overflow-y-auto flex-1 flex flex-col gap-4">

              <div className="grid grid-cols-1 sm:grid-cols-2 gap-3">
                <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
                  分组名称
                  <input
                    required
                    value={egName}
                    onChange={(e) => setEgName(e.target.value)}
                    className="g-input text-[13px]"
                  />
                </label>
                <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
                  分组状态
                  <select
                    value={egStatus}
                    onChange={(e) => setEgStatus(e.target.value as 'active' | 'disabled')}
                    className="g-input text-[13px]"
                  >
                    <option value="active">正常启用 (active)</option>
                    <option value="disabled">停用 (disabled)</option>
                  </select>
                </label>
              </div>

              <div className="grid grid-cols-1 sm:grid-cols-3 gap-3">
                <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
                  计费倍率
                  <input
                    type="number"
                    step="0.1"
                    min="0"
                    value={egMult}
                    onChange={(e) => setEgMult(e.target.value)}
                    className="g-input text-[13px] font-mono-num"
                  />
                </label>
                <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
                  RPM 限流（留空不限）
                  <input
                    type="number"
                    min="1"
                    value={egRpm}
                    onChange={(e) => setEgRpm(e.target.value)}
                    placeholder="不限"
                    className="g-input text-[13px] font-mono-num"
                  />
                </label>
                <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
                  分组备注（可选）
                  <input
                    value={egDesc}
                    onChange={(e) => setEgDesc(e.target.value)}
                    placeholder="用途说明"
                    className="g-input text-[13px]"
                  />
                </label>
              </div>

              {/* Account membership picker */}
              <div className="rounded-xl border border-[var(--border-hairline)] bg-[var(--bg-surface-alt)]/40 p-4 flex flex-col gap-3">
                <div className="flex flex-wrap items-center justify-between gap-2">
                  <div className="text-[13px] font-semibold">
                    绑定 OpenAI 账号（已选 {egAccountIds.length} / {accounts.length}）
                  </div>
                  <div className="flex items-center gap-2 text-[12px]">
                    <button
                      type="button"
                      onClick={() => setEgAccountIds(accounts.map((a) => a.id))}
                      className="text-[var(--brand-primary)] hover:underline cursor-pointer"
                    >
                      全选
                    </button>
                    <span className="text-[var(--text-tertiary)]">·</span>
                    <button
                      type="button"
                      onClick={() => setEgAccountIds([])}
                      className="text-[var(--text-secondary)] hover:underline cursor-pointer"
                    >
                      清空
                    </button>
                  </div>
                </div>
                {accounts.length > 4 && (
                  <div className="relative">
                    <Search className="w-3.5 h-3.5 text-[var(--text-tertiary)] absolute left-3 top-1/2 -translate-y-1/2 pointer-events-none" />
                    <input
                      value={egAccSearch}
                      onChange={(e) => setEgAccSearch(e.target.value)}
                      placeholder="按账号名称、邮箱或代理筛选…"
                      className="g-input w-full pl-8 py-1.5 text-[12px] bg-[var(--bg-surface)]"
                    />
                  </div>
                )}
                {accounts.length === 0 ? (
                  <div className="text-[12px] text-[var(--text-tertiary)] py-3 text-center">
                    暂无 OpenAI 账号，请先在「OpenAI 账号池」页面接入账号
                  </div>
                ) : (
                  <div className="max-h-60 overflow-y-auto flex flex-col gap-1.5 pr-1">
                    {filteredModalAccounts.map((acc) => {
                      const checked = egAccountIds.includes(acc.id);
                      return (
                        <button
                          key={acc.id}
                          type="button"
                          onClick={() => toggleGroupAccount(acc.id)}
                          className={`w-full text-left px-3 py-2 rounded-lg border flex items-center justify-between gap-3 transition-colors cursor-pointer ${
                            checked
                              ? 'bg-[var(--brand-primary-subtle)] border-[var(--brand-primary)]/50'
                              : 'bg-[var(--bg-surface)] border-[var(--border-hairline)] hover:bg-[var(--bg-surface-hover)]'
                          }`}
                        >
                          <div className="flex items-center gap-2.5 min-w-0">
                            <span
                              className={`w-4 h-4 rounded flex items-center justify-center shrink-0 border ${
                                checked
                                  ? 'bg-[var(--brand-primary)] border-[var(--brand-primary)] text-white'
                                  : 'border-[var(--border-subtle)] bg-[var(--bg-surface)]'
                              }`}
                            >
                              {checked && <Check className="w-3 h-3" />}
                            </span>
                            <div className="min-w-0">
                              <div className="text-[13px] font-medium truncate">{acc.name}</div>
                              <div className="text-[11px] font-mono-num text-[var(--text-tertiary)] truncate">
                                {acc.plan_type || acc.auth_type}
                                {acc.email ? ` · ${acc.email}` : ''}
                              </div>
                            </div>
                          </div>
                          <div className="flex items-center gap-2 shrink-0">
                            {acc.proxy_name && (
                              <span
                                className="hidden sm:inline-flex max-w-[140px] truncate px-2 py-0.5 rounded-md text-[10px] font-mono-num bg-[var(--bg-surface-alt)] text-[var(--text-secondary)]"
                                title={acc.proxy_name}
                              >
                                {acc.proxy_name}
                              </span>
                            )}
                            <AccountStatusBadge status={acc.runtime_status} />
                          </div>
                        </button>
                      );
                    })}
                  </div>
                )}
              </div>
              </div>

              <div className="px-6 py-3.5 border-t border-[var(--border-hairline)] bg-[var(--bg-surface)] flex items-center justify-end gap-2 shrink-0">
                <button
                  type="button"
                  disabled={egSaving}
                  onClick={() => setEditGroup(null)}
                  className="g-btn-outline px-4 py-2 text-[13px] cursor-pointer"
                >
                  取消
                </button>
                <button
                  type="submit"
                  disabled={egSaving}
                  className="g-btn-primary px-5 py-2 text-[13px] cursor-pointer disabled:opacity-50"
                >
                  {egSaving ? '保存中…' : '保存修改'}
                </button>
              </div>
            </form>
          </div>
        )}
        {confirmDialogEl}
      </div>
    );
  }

  const openProxyModal = () => {
    setProxyTab('quick');
    setProxyModalOpen(true);
  };

  return (
    <div className="flex flex-col gap-5">
      <div className="flex flex-wrap lg:flex-nowrap items-center justify-between gap-3">
        <div className="flex-1 min-w-0">
          <h1 className="text-[22px] font-semibold tracking-tight">静态代理与出口 IP 管理</h1>
          <p className="text-[13px] text-[var(--text-secondary)] mt-0.5 truncate">
            单代理建议绑定 ≤5 个账号；支持一键探测出口 IP、住宅/机房画像与 OpenAI 连通性
          </p>
        </div>
        <div className="flex items-center gap-2 shrink-0">
          <button
            type="button"
            disabled={probeAllBusy || proxies.length === 0}
            onClick={probeAllProxies}
            className="g-btn-outline px-3.5 py-2 text-[13px] inline-flex items-center gap-1.5 cursor-pointer disabled:opacity-50"
          >
            <Activity className={`w-4 h-4 ${probeAllBusy ? 'animate-pulse' : ''}`} />
            {probeAllBusy ? '检测中…' : '检测全部 IP 画像'}
          </button>
          <button
            type="button"
            onClick={openProxyModal}
            className="g-btn-primary px-4 py-2 text-[13px] inline-flex items-center gap-1.5 cursor-pointer"
          >
            <Plus className="w-4 h-4" /> 添加代理
          </button>
        </div>
      </div>

      <div className="g-card overflow-x-auto">
        <table className="w-full text-left border-collapse text-[13px]">
          <thead>
            <tr className="border-b border-[var(--border-hairline)] text-[11px] uppercase tracking-wider text-[var(--text-tertiary)]">
              <th className="py-2.5 px-4 font-medium">代理名称</th>
              <th className="py-2.5 px-4 font-medium">地址</th>
              <th className="py-2.5 px-4 font-medium">出口 IP 与质量画像</th>
              <th className="py-2.5 px-4 font-medium">绑定账号密度</th>
              <th className="py-2.5 px-4 font-medium text-right">操作</th>
            </tr>
          </thead>
          <tbody className="divide-y divide-[var(--border-hairline)]">
            {proxies.length === 0 ? (
              <tr>
                <td colSpan={5}>
                  <EmptyState
                    icon={<Globe className="w-5 h-5" />}
                    title="暂未配置出口代理"
                    description="支持批量粘贴快捷导入或标准逐项添加，为 OpenAI OAuth 账号绑定固定出口 IP。"
                    action={
                      <button
                        type="button"
                        onClick={openProxyModal}
                        className="g-btn-primary px-4 py-2 text-[13px] inline-flex items-center gap-1.5 cursor-pointer"
                      >
                        <Plus className="w-4 h-4" /> 添加代理
                      </button>
                    }
                  />
                </td>
              </tr>
            ) : (
              proxies.map((p) => {
                const cnt = p.account_count ?? 0;
                const maxAcc = p.max_accounts ?? 5;
                const highDensity = cnt > maxAcc;
                const probing = probingProxyIds.includes(p.id);
                const grade = p.last_quality_grade;
                const gradeStyle =
                  grade === 'A'
                    ? 'bg-[var(--sem-green-bg)] text-[var(--sem-green)]'
                    : grade === 'B'
                      ? 'bg-[var(--brand-primary-subtle)] text-[var(--brand-primary)]'
                      : grade === 'C'
                        ? 'bg-[var(--sem-amber-bg)] text-[var(--sem-amber)]'
                        : 'bg-[var(--sem-red-bg)] text-[var(--sem-red)]';
                return (
                  <tr key={p.id} className="hover:bg-[var(--bg-surface-hover)]">
                    <td className="py-3 px-4 font-medium">{p.name}</td>
                    <td className="py-3 px-4 font-mono-num text-[12px]">{p.protocol}://{p.host}:{p.port}</td>
                    <td className="py-3 px-4">
                      {grade ? (() => {
                        const geoParts = (p.last_geo ?? '').split(' · ').filter(Boolean);
                        const riskBadges = geoParts.filter((seg) =>
                          ['住宅/ISP', 'DC/机房', 'Proxy/VPN', 'Mobile', 'OpenAI受限'].includes(seg),
                        );
                        const geoText = geoParts
                          .filter((seg) => !riskBadges.includes(seg))
                          .join(' · ');
                        return (
                          <div className="flex flex-col gap-1">
                            <div className="flex flex-wrap items-center gap-1.5 font-mono-num text-[12px]">
                              <span
                                className={`px-1.5 py-0.5 rounded font-semibold text-[11px] ${gradeStyle}`}
                                title={`质量评分 ${p.last_quality_score ?? 0}/100`}
                              >
                                {grade} · {p.last_quality_score ?? 0}
                              </span>
                              {riskBadges.map((b) => (
                                <span
                                  key={b}
                                  className={`px-1.5 py-0.5 rounded text-[10px] font-medium ${
                                    b === '住宅/ISP' || b === 'Mobile'
                                      ? 'bg-[var(--sem-green-bg)] text-[var(--sem-green)]'
                                      : b === 'DC/机房'
                                        ? 'bg-[var(--sem-amber-bg)] text-[var(--sem-amber)]'
                                        : 'bg-[var(--sem-red-bg)] text-[var(--sem-red)]'
                                  }`}
                                >
                                  {b}
                                </span>
                              ))}
                              {p.last_exit_ip && <span>{p.last_exit_ip}</span>}
                              {p.last_latency_ms != null && p.last_latency_ms > 0 && (
                                <span className="text-[11px] text-[var(--text-tertiary)]">
                                  {p.last_latency_ms}ms
                                </span>
                              )}
                            </div>
                            {geoText && (
                              <div className="text-[11px] text-[var(--text-secondary)] max-w-[280px] truncate" title={p.last_geo ?? ''}>
                                {geoText}
                              </div>
                            )}
                            {p.last_checked_at && (
                              <div className="text-[10px] text-[var(--text-tertiary)]">
                                检测于 {formatRelativeTime(p.last_checked_at)}
                              </div>
                            )}
                          </div>
                        );
                      })() : (
                        <span className="text-[12px] text-[var(--text-tertiary)]">未检测（点击右侧检测）</span>
                      )}
                    </td>
                    <td className="py-3 px-4">
                      <span className={`inline-flex items-center gap-1.5 px-2.5 py-0.5 rounded-full text-[12px] font-mono-num ${highDensity ? 'bg-[var(--sem-amber-bg)] text-[var(--sem-amber)] font-semibold' : 'bg-[var(--bg-surface-alt)] text-[var(--text-secondary)]'}`}>
                        {highDensity && <AlertTriangle className="w-3.5 h-3.5" />}
                        {cnt} / {maxAcc} 账号
                      </span>
                    </td>
                    <td className="py-3 px-4 text-right whitespace-nowrap">
                      <div className="inline-flex items-center gap-1.5">
                        <button
                          type="button"
                          disabled={probing}
                          onClick={() => probeSingleProxy(p)}
                          className="g-btn-outline px-2.5 py-1 text-[12px] inline-flex items-center gap-1 cursor-pointer disabled:opacity-50"
                          title="探测真实出口 IP、住宅/机房属性及 OpenAI 连通性"
                        >
                          <Activity className={`w-3 h-3 ${probing ? 'animate-spin' : ''}`} />
                          {probing ? '检测中' : '检测'}
                        </button>
                        <button
                          type="button"
                          onClick={() => openEditProxyModal(p)}
                          className="g-btn-outline px-2.5 py-1 text-[12px] cursor-pointer"
                        >
                          编辑
                        </button>
                        <button
                          type="button"
                          aria-label="删除代理"
                          onClick={() =>
                            setConfirmState({
                              title: '删除出口代理',
                              description: `确认删除代理「${p.name}」？请确保无在线账号依赖此代理。`,
                              confirmLabel: '确认删除',
                              danger: true,
                              onConfirm: async () => {
                                await apiFetch(`/api/v1/admin/proxies/${p.id}`, { method: 'DELETE' });
                                qc.invalidateQueries({ queryKey: ['admin-proxies'] });
                                toast.success(`已删除代理「${p.name}」`);
                              },
                            })
                          }
                          className="p-1.5 rounded-lg text-[var(--text-tertiary)] hover:text-[var(--sem-red)] cursor-pointer"
                        >
                          <Trash2 className="w-4 h-4" />
                        </button>
                      </div>
                    </td>
                  </tr>
                );
              })
            )}
          </tbody>
        </table>
      </div>

      {proxyModalOpen && (
        <div
          role="dialog"
          aria-modal="true"
          aria-label="添加代理"
          className="fixed inset-0 z-50 flex items-center justify-center bg-black/50 p-4"
          onClick={() => !quickImporting && setProxyModalOpen(false)}
        >
          <div
            className="g-card w-full max-w-xl p-6 flex flex-col gap-4 max-h-[90vh] overflow-y-auto"
            style={{ boxShadow: 'var(--shadow-popover)' }}
            onClick={(e) => e.stopPropagation()}
          >
            <div className="flex items-center justify-between gap-2">
              <h2 className="text-[17px] font-semibold">添加代理</h2>
              <button
                type="button"
                aria-label="关闭"
                disabled={quickImporting}
                onClick={() => setProxyModalOpen(false)}
                className="p-1.5 rounded-full hover:bg-[var(--bg-surface-alt)] text-[var(--text-tertiary)] cursor-pointer"
              >
                <X className="w-4 h-4" />
              </button>
            </div>

            <div className="flex items-center gap-6 border-b border-[var(--border-hairline)]">
              <button
                type="button"
                onClick={() => setProxyTab('quick')}
                className={`pb-2.5 text-[13px] font-medium inline-flex items-center gap-1.5 border-b-2 transition-colors cursor-pointer ${
                  proxyTab === 'quick'
                    ? 'border-[var(--brand-primary)] text-[var(--brand-primary)]'
                    : 'border-transparent text-[var(--text-secondary)] hover:text-[var(--text-primary)]'
                }`}
              >
                <ListPlus className="w-4 h-4" /> 快捷添加
              </button>
              <button
                type="button"
                onClick={() => setProxyTab('standard')}
                className={`pb-2.5 text-[13px] font-medium inline-flex items-center gap-1.5 border-b-2 transition-colors cursor-pointer ${
                  proxyTab === 'standard'
                    ? 'border-[var(--brand-primary)] text-[var(--brand-primary)]'
                    : 'border-transparent text-[var(--text-secondary)] hover:text-[var(--text-primary)]'
                }`}
              >
                <Plus className="w-4 h-4" /> 标准添加
              </button>
            </div>

            {proxyTab === 'quick' ? (
              <form onSubmit={handleQuickImportProxies} className="flex flex-col gap-3">
                <label className="flex flex-col gap-1.5 text-[13px] font-medium text-[var(--text-primary)]">
                  代理列表
                  <textarea
                    rows={7}
                    autoFocus
                    value={quickText}
                    onChange={(e) => setQuickText(e.target.value)}
                    placeholder={`每行输入一个代理，支持以下格式：\nsocks5://user:pass@192.168.1.1:1080\nhttp://192.168.1.1:8080\nhttps://user:pass@proxy.example.com:443\n# 可选在行尾添加 #自定义名称`}
                    className="g-input font-mono-num text-[13px] leading-relaxed resize-y"
                  />
                </label>
                <div className="text-[12px] text-[var(--text-secondary)]">
                  支持 http、https、socks5、socks5h 协议，格式：<code className="font-mono-num">协议://[用户名:密码@]主机:端口</code>
                </div>
                {parsedQuick.errors.length > 0 && (
                  <div className="rounded-xl bg-[var(--sem-red-bg)] text-[var(--sem-red)] px-3.5 py-2 text-[12px] flex flex-col gap-0.5">
                    {parsedQuick.errors.slice(0, 3).map((er) => (
                      <div key={er.line}>第 {er.line} 行格式有误：{er.reason}</div>
                    ))}
                    {parsedQuick.errors.length > 3 && (
                      <div>另有 {parsedQuick.errors.length - 3} 行格式有误</div>
                    )}
                  </div>
                )}
                <div className="flex items-center justify-end gap-2 pt-2">
                  <button
                    type="button"
                    disabled={quickImporting}
                    onClick={() => setProxyModalOpen(false)}
                    className="g-btn-outline px-4 py-2 text-[13px] cursor-pointer"
                  >
                    取消
                  </button>
                  <button
                    type="submit"
                    disabled={quickImporting || parsedQuick.valid.length === 0}
                    className="g-btn-primary px-5 py-2 text-[13px] cursor-pointer disabled:opacity-50"
                  >
                    {quickImporting ? '正在导入…' : `导入 ${parsedQuick.valid.length} 个代理`}
                  </button>
                </div>
              </form>
            ) : (
              <form onSubmit={createProxy} className="flex flex-col gap-3">
                <div className="grid grid-cols-1 sm:grid-cols-2 gap-3">
                  <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
                    代理别名
                    <input required value={pName} onChange={(e) => setPName(e.target.value)} placeholder="如 jp-static-01" className="g-input text-[13px]" />
                  </label>
                  <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
                    协议
                    <select value={pProto} onChange={(e) => setPProto(e.target.value)} className="g-input text-[13px]">
                      <option value="http">HTTP</option>
                      <option value="https">HTTPS</option>
                      <option value="socks5">SOCKS5</option>
                      <option value="socks5h">SOCKS5H</option>
                    </select>
                  </label>
                  <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
                    Host / IP
                    <input required value={pHost} onChange={(e) => setPHost(e.target.value)} placeholder="1.2.3.4" className="g-input text-[13px] font-mono-num" />
                  </label>
                  <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
                    端口
                    <input required type="number" min="1" max="65535" value={pPort} onChange={(e) => setPPort(e.target.value)} placeholder="8080" className="g-input text-[13px] font-mono-num" />
                  </label>
                  <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
                    用户名（可选）
                    <input autoComplete="off" value={pUser} onChange={(e) => setPUser(e.target.value)} placeholder="鉴权用户名" className="g-input text-[13px]" />
                  </label>
                  <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
                    密码（可选）
                    <input type="password" autoComplete="new-password" value={pPass} onChange={(e) => setPPass(e.target.value)} placeholder="鉴权密码" className="g-input text-[13px]" />
                  </label>
                  <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)] sm:col-span-2">
                    绑定账号密度上限（默认 5，超过自动预警）
                    <input type="number" min="1" max="100" value={pMaxAccounts} onChange={(e) => setPMaxAccounts(e.target.value)} className="g-input text-[13px] font-mono-num" />
                  </label>
                </div>
                <div className="flex items-center justify-end gap-2 pt-2">
                  <button type="button" onClick={() => setProxyModalOpen(false)} className="g-btn-outline px-4 py-2 text-[13px] cursor-pointer">
                    取消
                  </button>
                  <button type="submit" className="g-btn-primary px-5 py-2 text-[13px] cursor-pointer">
                    添加出口代理
                  </button>
                </div>
              </form>
            )}
          </div>
        </div>
      )}

      {editProxy && (
        <div
          role="dialog"
          aria-modal="true"
          aria-label="编辑出口代理"
          className="fixed inset-0 z-50 flex items-center justify-center bg-black/50 p-4"
          onClick={() => !eSaving && setEditProxy(null)}
        >
          <form
            onSubmit={handleUpdateProxy}
            className="g-card w-full max-w-lg p-6 flex flex-col gap-4 max-h-[90vh] overflow-y-auto"
            style={{ boxShadow: 'var(--shadow-popover)' }}
            onClick={(e) => e.stopPropagation()}
          >
            <div className="flex items-center justify-between gap-2">
              <h2 className="text-[17px] font-semibold">编辑代理 — {editProxy.name}</h2>
              <button
                type="button"
                aria-label="关闭"
                disabled={eSaving}
                onClick={() => setEditProxy(null)}
                className="p-1.5 rounded-full hover:bg-[var(--bg-surface-alt)] text-[var(--text-tertiary)] cursor-pointer"
              >
                <X className="w-4 h-4" />
              </button>
            </div>
            <div className="grid grid-cols-1 sm:grid-cols-2 gap-3">
              <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
                代理名称
                <input required value={eName} onChange={(e) => setEName(e.target.value)} className="g-input text-[13px]" />
              </label>
              <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
                协议
                <select value={eProto} onChange={(e) => setEProto(e.target.value)} className="g-input text-[13px]">
                  <option value="http">HTTP</option>
                  <option value="https">HTTPS</option>
                  <option value="socks5">SOCKS5</option>
                  <option value="socks5h">SOCKS5H</option>
                </select>
              </label>
              <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
                Host / IP
                <input required value={eHost} onChange={(e) => setEHost(e.target.value)} className="g-input text-[13px] font-mono-num" />
              </label>
              <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
                端口
                <input required type="number" min="1" max="65535" value={ePort} onChange={(e) => setEPort(e.target.value)} className="g-input text-[13px] font-mono-num" />
              </label>
              <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
                用户名（可选）
                <input autoComplete="off" value={eUser} onChange={(e) => setEUser(e.target.value)} placeholder="留空表示无用户名" className="g-input text-[13px]" />
              </label>
              <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
                新密码（留空保持原密码）
                <input type="password" autoComplete="new-password" value={ePass} onChange={(e) => setEPass(e.target.value)} placeholder="留空不修改" className="g-input text-[13px]" />
              </label>
              <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)] sm:col-span-2">
                绑定账号密度上限（1–100，超过自动高亮预警）
                <input required type="number" min="1" max="100" value={eMaxAccounts} onChange={(e) => setEMaxAccounts(e.target.value)} className="g-input text-[13px] font-mono-num" />
              </label>
            </div>
            <div className="flex items-center justify-end gap-2 pt-2">
              <button type="button" disabled={eSaving} onClick={() => setEditProxy(null)} className="g-btn-outline px-4 py-2 text-[13px] cursor-pointer">
                取消
              </button>
              <button type="submit" disabled={eSaving} className="g-btn-primary px-5 py-2 text-[13px] cursor-pointer disabled:opacity-50">
                {eSaving ? '保存中…' : '保存修改'}
              </button>
            </div>
          </form>
        </div>
      )}

      {confirmDialogEl}
    </div>
  );
}
