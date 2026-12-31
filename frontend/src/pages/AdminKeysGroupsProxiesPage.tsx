import { useEffect, useMemo, useRef, useState, type FormEvent, type KeyboardEvent } from 'react';
import { useQuery, useQueryClient, type QueryClient } from '@tanstack/react-query';
import {
  Activity,
  AlertTriangle,
  ArrowDown,
  ArrowUp,
  ArrowUpDown,
  Ban,
  Calculator,
  Check,
  ChevronLeft,
  ChevronRight,
  Clock,
  Globe,
  KeyRound,
  Layers,
  ListPlus,
  Pencil,
  Plus,
  RotateCcw,
  Search,
  SlidersHorizontal,
  Trash2,
  UserCheck,
  X,
} from 'lucide-react';
import { ApiError, apiFetch, getStoredToken } from '../api/client';
import { AccountStatusBadge } from '../components/AccountStatusBadge';
import { ConfirmDialog } from '../components/ConfirmDialog';
import { EmptyState } from '../components/EmptyState';
import { GroupQuotaPlannerModal } from '../components/GroupQuotaPlannerModal';
import { ModalDialog } from '../components/ModalDialog';
import { QuotaBar } from '../components/QuotaBar';
import { RelativeTime } from '../components/RelativeTime';
import { Switch } from '../components/Switch';
import { useToast } from '../components/ToastProvider';
import type { AccountItem, ApiKeyItem, GroupItem, ProxyItem } from '../types';
import {
  addDaysToDatetimeLocal,
  datetimeLocalInputToIso,
  formatMultiplier,
  formatProxyExpiry,
  isoToDatetimeLocalInput,
  parseLimit,
  parseQuickProxyLines,
  sortApiKeysByUsage,
  toNum,
} from '../utils/format';
import { META_STALE_TIME } from '../utils/prefetch';

const PAGE_SIZE = 25;

interface ConfirmActionState {
  title: string;
  description: string;
  confirmLabel: string;
  danger?: boolean;
  onConfirm: () => Promise<void>;
}

function invalidateAllAdminCaches(qc: QueryClient) {
  void qc.invalidateQueries({ queryKey: ['admin-keys'] });
  void qc.invalidateQueries({ queryKey: ['admin-groups'] });
  void qc.invalidateQueries({ queryKey: ['admin-proxies'] });
  void qc.invalidateQueries({ queryKey: ['admin-accounts'] });
  void qc.invalidateQueries({ queryKey: ['admin-teams'] });
  void qc.invalidateQueries({ queryKey: ['admin-users'] });
  void qc.invalidateQueries({ queryKey: ['admin-overview'] });
  void qc.invalidateQueries({ queryKey: ['team-members'] });
  void qc.invalidateQueries({ queryKey: ['team-overview'] });
}

function useConfirmAction(toast: ReturnType<typeof useToast>) {
  const [confirmState, setConfirmState] = useState<ConfirmActionState | null>(null);
  const [confirmBusy, setConfirmBusy] = useState(false);
  const confirmBusyRef = useRef(false);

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
        if (!confirmState || confirmBusyRef.current) return;
        confirmBusyRef.current = true;
        setConfirmBusy(true);
        try {
          await confirmState.onConfirm();
          setConfirmState(null);
        } catch (ex) {
          toast.error(ex);
        } finally {
          confirmBusyRef.current = false;
          setConfirmBusy(false);
        }
      }}
    />
  );

  return { setConfirmState, confirmDialogEl };
}

export function AdminKeysGroupsProxiesPage({ mode }: { mode: 'keys' | 'groups' | 'proxies' }) {
  if (mode === 'keys') return <AdminKeysView />;
  if (mode === 'groups') return <AdminGroupsView />;
  return <AdminProxiesView />;
}

function AdminKeysView() {
  const qc = useQueryClient();
  const toast = useToast();
  const hasToken = Boolean(getStoredToken());
  const { setConfirmState, confirmDialogEl } = useConfirmAction(toast);
  const invalidateAll = () => invalidateAllAdminCaches(qc);

  // Keys search/filter/pagination
  const [keySearch, setKeySearch] = useState('');
  const [keyStatusFilter, setKeyStatusFilter] = useState<'all' | 'active' | 'disabled'>('all');
  const [keyPage, setKeyPage] = useState(1);

  const {
    data: rawKeys = [],
    isLoading: keysLoading,
    isError: keysError,
    error: keysErrObj,
    refetch: refetchKeys,
  } = useQuery<ApiKeyItem[]>({
    queryKey: ['admin-keys'],
    queryFn: async ({ signal }) =>
      (await apiFetch<{ keys: ApiKeyItem[] }>('/api/v1/admin/keys', { signal })).keys ?? [],
    enabled: hasToken,
    staleTime: 30_000,
  });
  const keys = useMemo(() => sortApiKeysByUsage(rawKeys), [rawKeys]);

  const filteredKeys = useMemo(() => {
    const q = keySearch.trim().toLowerCase();
    return keys.filter((k) => {
      if (keyStatusFilter !== 'all' && k.status !== keyStatusFilter) return false;
      if (!q) return true;
      return [k.name, k.masked_key, k.user_email ?? '', k.team_name ?? '', k.group_name]
        .join(' ')
        .toLowerCase()
        .includes(q);
    });
  }, [keys, keySearch, keyStatusFilter]);

  const keyTotalPages = Math.max(1, Math.ceil(filteredKeys.length / PAGE_SIZE));
  useEffect(() => {
    if (keyPage > keyTotalPages) setKeyPage(keyTotalPages);
  }, [keyPage, keyTotalPages]);
  const pagedKeys = useMemo(
    () => filteredKeys.slice((keyPage - 1) * PAGE_SIZE, keyPage * PAGE_SIZE),
    [filteredKeys, keyPage],
  );

  const resetKey = (k: ApiKeyItem) => {
    setConfirmState({
      title: '清零 API Key 周期用量',
      description: `确认原子清零 API Key「${k.name}」（${k.masked_key}）的 1d / 7d 窗口用量？`,
      confirmLabel: '确认清零',
      onConfirm: async () => {
        await apiFetch(`/api/v1/admin/keys/${k.id}/reset-quota`, { method: 'POST' });
        invalidateAll();
        toast.success(`已清零「${k.name}」的 1d / 7d 用量`);
      },
    });
  };

  const toggleKeyStatus = (k: ApiKeyItem) => {
    const nextStatus = k.status === 'active' ? 'disabled' : 'active';
    setConfirmState({
      title: nextStatus === 'disabled' ? '停用 API Key' : '重新启用 API Key',
      description:
        nextStatus === 'disabled'
          ? `确认停用「${k.name}」（${k.masked_key}）？停用后立即阻断所有使用该 Key 的数据面请求与 WebSocket 会话。`
          : `确认重新启用「${k.name}」（${k.masked_key}）？`,
      confirmLabel: nextStatus === 'disabled' ? '确认停用' : '确认启用',
      danger: nextStatus === 'disabled',
      onConfirm: async () => {
        await apiFetch(`/api/v1/admin/keys/${k.id}/status`, {
          method: 'PUT',
          body: JSON.stringify({ status: nextStatus }),
        });
        invalidateAll();
        toast.success(nextStatus === 'disabled' ? `已停用 API Key「${k.name}」` : `已启用 API Key「${k.name}」`);
      },
    });
  };

  const deleteAdminKey = (k: ApiKeyItem) => {
    setConfirmState({
      title: '永久吊销并删除 API Key',
      description: `确认永久删除用户「${k.user_email || '未知'}」名下的 API Key「${k.name}」（${k.masked_key}）？此操作不可撤销。`,
      confirmLabel: '确认删除',
      danger: true,
      onConfirm: async () => {
        await apiFetch(`/api/v1/admin/keys/${k.id}`, { method: 'DELETE' });
        invalidateAll();
        toast.success(`已永久删除 API Key「${k.name}」`);
      },
    });
  };

  return (
    <div className="flex flex-col gap-5">
        <div>
          <h1 className="text-[22px] font-semibold tracking-tight">全局 API Key 治理</h1>
          <p className="text-[13px] text-[var(--text-secondary)] mt-0.5">
            按 1d / 7d 消耗降序展示全站 Key，支持原子清零周期用量、紧急停用/恢复与永久吊销
          </p>
        </div>

        <div className="g-card p-3.5 flex flex-wrap items-center gap-3">
          <div className="relative flex-1 min-w-[220px]">
            <Search className="w-4 h-4 text-[var(--text-tertiary)] absolute left-3 top-1/2 -translate-y-1/2 pointer-events-none" />
            <input
              value={keySearch}
              onChange={(e) => { setKeySearch(e.target.value); setKeyPage(1); }}
              placeholder="搜索 Key 名称、掩码、归属邮箱、团队或路由池…"
              className="g-input w-full pl-9 pr-8 py-1.5 text-[13px]"
            />
            {keySearch && (
              <button
                type="button"
                aria-label="清空密钥搜索"
                onClick={() => { setKeySearch(''); setKeyPage(1); }}
                className="absolute right-2.5 top-1/2 -translate-y-1/2 text-[var(--text-tertiary)] hover:text-[var(--text-primary)] cursor-pointer"
              >
                <X className="w-3.5 h-3.5" />
              </button>
            )}
          </div>
          <select
            aria-label="按密钥状态筛选"
            value={keyStatusFilter}
            onChange={(e) => { setKeyStatusFilter(e.target.value as 'all' | 'active' | 'disabled'); setKeyPage(1); }}
            className="g-input py-1.5 px-3 text-[13px]"
          >
            <option value="all">全部状态</option>
            <option value="active">正常活跃</option>
            <option value="disabled">已停用</option>
          </select>
          <span className="text-[12px] font-mono-num text-[var(--text-tertiary)] ml-auto">
            {filteredKeys.length} / {keys.length} 把 Key
          </span>
        </div>

        <div className="g-card overflow-x-auto">
          <table aria-label="全局 API Key 治理列表" className="w-full text-left border-collapse text-[13px]">
            <thead>
              <tr className="border-b border-[var(--border-hairline)] text-[11px] uppercase tracking-wider text-[var(--text-tertiary)]">
                <th scope="col" className="py-2.5 px-4 font-medium">归属用户 / 团队</th>
                <th scope="col" className="py-2.5 px-4 font-medium">Key 名称与掩码</th>
                <th scope="col" className="py-2.5 px-4 font-medium">路由池 / 状态</th>
                <th scope="col" className="py-2.5 px-4 font-medium min-w-[230px]">1d / 7d 消耗</th>
                <th scope="col" className="py-2.5 px-4 font-medium text-right">最近使用</th>
                <th scope="col" className="py-2.5 px-4 font-medium text-right">操作</th>
              </tr>
            </thead>
            <tbody className="divide-y divide-[var(--border-hairline)]">
              {keysError ? (
                <tr>
                  <td colSpan={6} className="py-10 text-center text-[var(--sem-red)]">
                    加载 API Key 失败：{keysErrObj instanceof Error ? keysErrObj.message : '请重试'}{' '}
                    <button type="button" onClick={() => void refetchKeys()} className="underline ml-2 cursor-pointer">
                      重试
                    </button>
                  </td>
                </tr>
              ) : keysLoading ? (
                <tr>
                  <td colSpan={6} className="py-10 text-center text-[var(--text-secondary)]">
                    加载全局 API Key 中…
                  </td>
                </tr>
              ) : pagedKeys.length === 0 ? (
                <tr>
                  <td colSpan={6}>
                    <EmptyState
                      icon={<KeyRound className="w-5 h-5" />}
                      title={keys.length === 0 ? '全站暂无 API Key' : '未找到匹配的 API Key'}
                      description={
                        keys.length === 0
                          ? '成员入队并创建 API Key 后将在此统一展示。'
                          : '请调整搜索关键词或状态筛选条件。'
                      }
                    />
                  </td>
                </tr>
              ) : (
                pagedKeys.map((k) => (
                  <tr key={k.id} className="hover:bg-[var(--bg-surface-hover)]">
                    <td className="py-3 px-4">
                      <div className="font-medium">{k.user_email || '—'}</div>
                      <div className="text-[11px] text-[var(--text-tertiary)]">{k.team_name || '无团队'}</div>
                    </td>
                    <td className="py-3 px-4">
                      <div className="font-medium">{k.name}</div>
                      <div className="font-mono-num text-[11px] text-[var(--text-tertiary)]">{k.masked_key}</div>
                    </td>
                    <td className="py-3 px-4">
                      <div className="text-[var(--text-secondary)]">{k.group_name || '—'}</div>
                      <span
                        className={`inline-block mt-1 px-2 py-0.5 rounded-full text-[10px] font-medium ${
                          k.status === 'active'
                            ? 'bg-[var(--sem-green-bg)] text-[var(--sem-green)]'
                            : 'bg-[var(--sem-red-bg)] text-[var(--sem-red)]'
                        }`}
                      >
                        {k.status === 'active' ? '正常' : '已停用'}
                      </span>
                    </td>
                    <td className="py-3 px-4">
                      <div className="flex flex-col gap-1">
                        <QuotaBar compact label="1d" used={toNum(k.usage_1d)} limit={parseLimit(k.rate_limit_1d)} />
                        <QuotaBar compact label="7d" used={toNum(k.usage_7d)} limit={parseLimit(k.rate_limit_7d)} />
                      </div>
                    </td>
                    <td className="py-3 px-4 text-right text-[12px] text-[var(--text-secondary)] whitespace-nowrap">
                      <RelativeTime iso={k.last_used_at} />
                    </td>
                    <td className="py-3 px-4 text-right whitespace-nowrap">
                      <div className="inline-flex items-center gap-1.5">
                        <button
                          type="button"
                          onClick={() => resetKey(k)}
                          className="g-btn-outline px-2.5 py-1 text-[12px] inline-flex items-center gap-1 cursor-pointer"
                          title="原子清零周期用量"
                        >
                          <RotateCcw className="w-3 h-3" /> 清零
                        </button>
                        <button
                          key={k.status}
                          type="button"
                          onClick={() => toggleKeyStatus(k)}
                          className="g-btn-outline px-2.5 py-1 text-[12px] inline-flex items-center gap-1 cursor-pointer"
                          title={k.status === 'active' ? '停用该 API Key' : '重新启用该 API Key'}
                        >
                          {k.status === 'active' ? (
                            <>
                              <Ban className="w-3 h-3 text-[var(--sem-amber)]" /> 停用
                            </>
                          ) : (
                            <>
                              <UserCheck className="w-3 h-3 text-[var(--sem-green)]" /> 启用
                            </>
                          )}
                        </button>
                        <span className="w-px h-4 bg-[var(--border-hairline)] mx-0.5" aria-hidden />
                        <button
                          type="button"
                          aria-label={`永久删除 API Key ${k.name}`}
                          onClick={() => deleteAdminKey(k)}
                          className="p-2 rounded-lg text-[var(--text-tertiary)] hover:text-[var(--sem-red)] hover:bg-[var(--sem-red-bg)] cursor-pointer"
                          title="永久删除"
                        >
                          <Trash2 className="w-4 h-4" />
                        </button>
                      </div>
                    </td>
                  </tr>
                ))
              )}
            </tbody>
          </table>
          {keyTotalPages > 1 && (
            <div className="px-4 py-3 border-t border-[var(--border-hairline)] flex flex-wrap items-center justify-between gap-2 text-[12px] text-[var(--text-secondary)]">
              <span className="font-mono-num">
                第 {keyPage} / {keyTotalPages} 页（共 {filteredKeys.length} 把 Key）
              </span>
              <div className="flex items-center gap-1.5">
                <button
                  type="button"
                  disabled={keyPage <= 1}
                  onClick={() => setKeyPage((p) => Math.max(1, p - 1))}
                  className="g-btn-outline px-2.5 py-1 inline-flex items-center gap-1 disabled:opacity-40 cursor-pointer"
                >
                  <ChevronLeft className="w-3.5 h-3.5" /> 上一页
                </button>
                <button
                  type="button"
                  disabled={keyPage >= keyTotalPages}
                  onClick={() => setKeyPage((p) => Math.min(keyTotalPages, p + 1))}
                  className="g-btn-outline px-2.5 py-1 inline-flex items-center gap-1 disabled:opacity-40 cursor-pointer"
                >
                  下一页 <ChevronRight className="w-3.5 h-3.5" />
                </button>
              </div>
            </div>
          )}
        </div>
        {confirmDialogEl}
      </div>
  );
}

function AdminGroupsView() {
  const qc = useQueryClient();
  const toast = useToast();
  const hasToken = Boolean(getStoredToken());
  const { setConfirmState, confirmDialogEl } = useConfirmAction(toast);
  const invalidateAll = () => invalidateAllAdminCaches(qc);

  // Groups create/edit/search/pagination
  const [gName, setGName] = useState('');
  const [gMult, setGMult] = useState('1.0');
  const [creatingGroup, setCreatingGroup] = useState(false);
  const creatingGroupRef = useRef(false);
  const [groupSearch, setGroupSearch] = useState('');
  const [groupPage, setGroupPage] = useState(1);

  const [editGroup, setEditGroup] = useState<GroupItem | null>(null);
  const [plannerGroup, setPlannerGroup] = useState<GroupItem | null>(null);
  const [egName, setEgName] = useState('');
  const [egDesc, setEgDesc] = useState('');
  const [egMult, setEgMult] = useState('1');
  const [egStatus, setEgStatus] = useState<'active' | 'disabled'>('active');
  const [egRpm, setEgRpm] = useState('');
  const [egModelAllowlist, setEgModelAllowlist] = useState('');
  const [egAllowImageGen, setEgAllowImageGen] = useState(true);
  const [egAllowAlphaSearch, setEgAllowAlphaSearch] = useState(false);
  const [egRequireOAuthOnly, setEgRequireOAuthOnly] = useState(false);
  const [egLongContextPricing, setEgLongContextPricing] = useState(false);
  const [egAccountIds, setEgAccountIds] = useState<number[]>([]);
  const [egAccSearch, setEgAccSearch] = useState('');
  const [egSaving, setEgSaving] = useState(false);
  const egSavingRef = useRef(false);

  const {
    data: groups = [],
    isLoading: groupsLoading,
    isError: groupsError,
    error: groupsErrObj,
    refetch: refetchGroups,
  } = useQuery<GroupItem[]>({
    queryKey: ['admin-groups'],
    queryFn: async ({ signal }) =>
      (await apiFetch<{ groups: GroupItem[] }>('/api/v1/admin/groups', { signal })).groups ?? [],
    enabled: hasToken,
    staleTime: META_STALE_TIME,
  });

  const filteredGroups = useMemo(() => {
    const q = groupSearch.trim().toLowerCase();
    if (!q) return groups;
    return groups.filter((g) =>
      [g.name, g.description ?? ''].join(' ').toLowerCase().includes(q),
    );
  }, [groups, groupSearch]);
  const groupTotalPages = Math.max(1, Math.ceil(filteredGroups.length / PAGE_SIZE));
  useEffect(() => {
    if (groupPage > groupTotalPages) setGroupPage(groupTotalPages);
  }, [groupPage, groupTotalPages]);
  const pagedGroups = useMemo(
    () => filteredGroups.slice((groupPage - 1) * PAGE_SIZE, groupPage * PAGE_SIZE),
    [filteredGroups, groupPage],
  );

  const {
    data: accounts = [],
    isLoading: accountsLoading,
    isError: accountsError,
    error: accountsErrObj,
    refetch: refetchAccounts,
  } = useQuery<AccountItem[]>({
    queryKey: ['admin-accounts'],
    queryFn: async ({ signal }) =>
      (await apiFetch<{ accounts: AccountItem[] }>('/api/v1/admin/accounts', { signal })).accounts ?? [],
    enabled: hasToken,
    staleTime: 30_000,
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

  const createGroup = async (e: FormEvent) => {
    e.preventDefault();
    if (creatingGroupRef.current) return;
    const trimmed = gName.trim();
    if (!trimmed) {
      toast.error(new Error('分组名称不能为空'));
      return;
    }
    const multNum = Number(gMult.trim() || '1.0');
    if (!Number.isFinite(multNum) || multNum < 0.0001 || multNum > 1000) {
      toast.error(new Error('计费倍率需在 0.0001 至 1000 之间'));
      return;
    }
    creatingGroupRef.current = true;
    setCreatingGroup(true);
    try {
      await apiFetch('/api/v1/admin/groups', {
        method: 'POST',
        body: JSON.stringify({ name: trimmed, rate_multiplier: gMult.trim() || '1.0' }),
      });
      setGName('');
      invalidateAll();
      toast.success('路由分组创建成功');
    } catch (ex) {
      toast.error(ex, '创建路由分组失败');
    } finally {
      creatingGroupRef.current = false;
      setCreatingGroup(false);
    }
  };

  const openEditGroupModal = (g: GroupItem) => {
    setEditGroup(g);
    setEgName(g.name);
    setEgDesc(g.description ?? '');
    setEgMult(String(Number(g.rate_multiplier)));
    setEgStatus(g.status ?? 'active');
    setEgRpm(g.rpm_limit != null ? String(g.rpm_limit) : '');
    setEgModelAllowlist(
      g.model_allowlist?.enabled && Array.isArray(g.model_allowlist.models)
        ? g.model_allowlist.models.join(', ')
        : '',
    );
    setEgAllowImageGen(g.allow_image_generation ?? true);
    setEgAllowAlphaSearch(g.allow_alpha_search ?? false);
    setEgRequireOAuthOnly(g.require_oauth_only ?? false);
    setEgLongContextPricing(g.long_context_pricing_enabled ?? false);
    setEgAccountIds(g.account_ids ?? []);
    setEgAccSearch('');
  };

  const toggleGroupAccount = (aid: number) => {
    setEgAccountIds((prev) => (prev.includes(aid) ? prev.filter((id) => id !== aid) : [...prev, aid]));
  };

  // Select/clear ONLY accounts matching current filter (R2-172)
  const selectFilteredAccounts = () => {
    const visibleIds = filteredModalAccounts.map((a) => a.id);
    setEgAccountIds((prev) => Array.from(new Set([...prev, ...visibleIds])));
  };
  const clearFilteredAccounts = () => {
    const visibleSet = new Set(filteredModalAccounts.map((a) => a.id));
    setEgAccountIds((prev) => prev.filter((id) => !visibleSet.has(id)));
  };

  const handleUpdateGroup = async (e: FormEvent) => {
    e.preventDefault();
    if (!editGroup || egSavingRef.current) return;
    const trimmedName = egName.trim();
    if (!trimmedName) {
      toast.error(new Error('分组名称不能为空'));
      return;
    }
    const multVal = Number(egMult.trim() || '1');
    if (!Number.isFinite(multVal) || multVal < 0.0001 || multVal > 1000) {
      toast.error(new Error('计费倍率需在 0.0001 至 1000 之间'));
      return;
    }
    let parsedRpm: number | null = null;
    if (egRpm.trim() !== '') {
      const n = Number(egRpm.trim());
      if (!Number.isInteger(n) || n < 1 || n > 100_000) {
        toast.error(new Error('RPM 限流需为 1 至 100,000 的整数'));
        return;
      }
      parsedRpm = n;
    }
    const allowlist = egModelAllowlist
      .split(/[,;\n\s]+/)
      .map((s) => s.trim())
      .filter(Boolean);

    egSavingRef.current = true;
    setEgSaving(true);
    try {
      await apiFetch(`/api/v1/admin/groups/${editGroup.id}`, {
        method: 'PUT',
        body: JSON.stringify({
          name: trimmedName,
          description: egDesc.trim(),
          status: egStatus,
          rate_multiplier: egMult.trim() || '1',
          rpm_limit: parsedRpm,
          model_allowlist: { enabled: allowlist.length > 0, models: allowlist },
          allow_image_generation: egAllowImageGen,
          allow_alpha_search: egAllowAlphaSearch,
          require_oauth_only: egRequireOAuthOnly,
          long_context_pricing_enabled: egLongContextPricing,
          account_ids: egAccountIds,
        }),
      });
      setEditGroup(null);
      invalidateAll();
      toast.success(`已更新路由分组「${trimmedName}」（已绑定 ${egAccountIds.length} 个账号）`);
    } catch (ex) {
      toast.error(ex, '更新路由分组失败');
    } finally {
      egSavingRef.current = false;
      setEgSaving(false);
    }
  };

  return (
    <div className="flex flex-col gap-5">
        <div>
          <h1 className="text-[22px] font-semibold tracking-tight">路由分组策略</h1>
          <p className="text-[13px] text-[var(--text-secondary)] mt-0.5">
            管理 OpenAI 路由池、模型白名单、协议能力与计费倍率（软删除后支持同名重建）
          </p>
        </div>
        <form onSubmit={createGroup} className="g-card p-5 grid grid-cols-1 sm:grid-cols-[1fr_140px_auto] gap-3 items-end">
          <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
            分组名称
            <input required maxLength={100} value={gName} onChange={(e) => setGName(e.target.value)} placeholder="如 Codex-Pro-Pool" className="g-input text-[13px]" />
          </label>
          <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
            计费倍率
            <input type="number" step="any" min="0.0001" max="1000" value={gMult} onChange={(e) => setGMult(e.target.value)} placeholder="1.0" className="g-input text-[13px] font-mono-num" />
          </label>
          <button type="submit" disabled={creatingGroup} className="g-btn-primary px-4 py-2 text-[13px] inline-flex items-center gap-1 cursor-pointer justify-center whitespace-nowrap disabled:opacity-50">
            <Plus className="w-4 h-4" /> {creatingGroup ? '创建中…' : '新建分组'}
          </button>
        </form>

        <div className="g-card p-3.5 flex flex-wrap items-center gap-3">
          <div className="relative flex-1 min-w-[200px]">
            <Search className="w-4 h-4 text-[var(--text-tertiary)] absolute left-3 top-1/2 -translate-y-1/2 pointer-events-none" />
            <input
              value={groupSearch}
              onChange={(e) => { setGroupSearch(e.target.value); setGroupPage(1); }}
              placeholder="搜索分组名称或备注…"
              className="g-input w-full pl-9 pr-8 py-1.5 text-[13px]"
            />
            {groupSearch && (
              <button
                type="button"
                aria-label="清空分组搜索"
                onClick={() => { setGroupSearch(''); setGroupPage(1); }}
                className="absolute right-2.5 top-1/2 -translate-y-1/2 text-[var(--text-tertiary)] hover:text-[var(--text-primary)] cursor-pointer"
              >
                <X className="w-3.5 h-3.5" />
              </button>
            )}
          </div>
          <span className="text-[12px] font-mono-num text-[var(--text-tertiary)] ml-auto">
            {filteredGroups.length} / {groups.length} 个分组
          </span>
        </div>

        <div className="g-card overflow-x-auto">
          <table aria-label="路由分组策略列表" className="w-full text-left border-collapse text-[13px]">
            <thead>
              <tr className="border-b border-[var(--border-hairline)] text-[11px] uppercase tracking-wider text-[var(--text-tertiary)]">
                <th scope="col" className="py-2.5 px-4 font-medium">分组名称</th>
                <th scope="col" className="py-2.5 px-4 font-medium">状态 / 倍率</th>
                <th scope="col" className="py-2.5 px-4 font-medium">绑定账号</th>
                <th scope="col" className="py-2.5 px-4 font-medium text-right">操作</th>
              </tr>
            </thead>
            <tbody className="divide-y divide-[var(--border-hairline)]">
              {groupsError ? (
                <tr>
                  <td colSpan={4} className="py-10 text-center text-[var(--sem-red)]">
                    加载路由分组失败：{groupsErrObj instanceof Error ? groupsErrObj.message : '请重试'}{' '}
                    <button type="button" onClick={() => void refetchGroups()} className="underline ml-2 cursor-pointer">
                      重试
                    </button>
                  </td>
                </tr>
              ) : groupsLoading ? (
                <tr>
                  <td colSpan={4} className="py-10 text-center text-[var(--text-secondary)]">
                    加载路由分组中…
                  </td>
                </tr>
              ) : pagedGroups.length === 0 ? (
                <tr>
                  <td colSpan={4}>
                    <EmptyState
                      icon={<Layers className="w-5 h-5" />}
                      title={groups.length === 0 ? '暂无路由分组' : '未找到匹配的分组'}
                      description="创建路由分组后可绑定上游 OpenAI 账号并分配给团队使用。"
                    />
                  </td>
                </tr>
              ) : (
                pagedGroups.map((g) => {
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
                        <div className="inline-flex flex-wrap items-center gap-2">
                          <span
                            className={`px-2 py-0.5 rounded-full text-[11px] ${
                              g.status === 'disabled'
                                ? 'bg-[var(--sem-red-bg)] text-[var(--sem-red)]'
                                : 'bg-[var(--sem-green-bg)] text-[var(--sem-green)]'
                            }`}
                          >
                            {g.status === 'disabled' ? '已停用' : '启用中'}
                          </span>
                          <span>{formatMultiplier(g.rate_multiplier)}</span>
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
                        <div className="inline-flex items-center gap-1">
                          <button
                            type="button"
                            onClick={() => setPlannerGroup(g)}
                            aria-label={`智能配额测算 ${g.name}`}
                            title="智能配额测算（1d / 7d）"
                            className="p-2 rounded-lg text-[var(--text-secondary)] hover:text-[var(--brand-primary)] hover:bg-[var(--bg-surface-alt)] cursor-pointer"
                          >
                            <Calculator className="w-4 h-4" />
                          </button>
                          <button
                            type="button"
                            onClick={() => openEditGroupModal(g)}
                            aria-label={`编辑分组 ${g.name}`}
                            title="编辑分组与绑定账号"
                            className="p-2 rounded-lg text-[var(--text-secondary)] hover:text-[var(--brand-primary)] hover:bg-[var(--bg-surface-alt)] cursor-pointer"
                          >
                            <Pencil className="w-4 h-4" />
                          </button>
                          <span className="w-px h-4 bg-[var(--border-hairline)] mx-0.5" aria-hidden />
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
                                  invalidateAll();
                                  toast.success(`已删除路由分组「${g.name}」`);
                                },
                              })
                            }
                            className="p-2 rounded-lg text-[var(--text-tertiary)] hover:text-[var(--sem-red)] hover:bg-[var(--sem-red-bg)] cursor-pointer"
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
          {groupTotalPages > 1 && (
            <div className="px-4 py-3 border-t border-[var(--border-hairline)] flex flex-wrap items-center justify-between gap-2 text-[12px] text-[var(--text-secondary)]">
              <span className="font-mono-num">
                第 {groupPage} / {groupTotalPages} 页（共 {filteredGroups.length} 个分组）
              </span>
              <div className="flex items-center gap-1.5">
                <button
                  type="button"
                  disabled={groupPage <= 1}
                  onClick={() => setGroupPage((p) => Math.max(1, p - 1))}
                  className="g-btn-outline px-2.5 py-1 inline-flex items-center gap-1 disabled:opacity-40 cursor-pointer"
                >
                  <ChevronLeft className="w-3.5 h-3.5" /> 上一页
                </button>
                <button
                  type="button"
                  disabled={groupPage >= groupTotalPages}
                  onClick={() => setGroupPage((p) => Math.min(groupTotalPages, p + 1))}
                  className="g-btn-outline px-2.5 py-1 inline-flex items-center gap-1 disabled:opacity-40 cursor-pointer"
                >
                  下一页 <ChevronRight className="w-3.5 h-3.5" />
                </button>
              </div>
            </div>
          )}
        </div>

        <ModalDialog
          open={Boolean(editGroup)}
          onClose={() => setEditGroup(null)}
          title={`编辑路由分组 — ${editGroup?.name ?? ''}`}
          icon={<SlidersHorizontal className="w-5 h-5 text-[var(--brand-primary)] shrink-0" />}
          ariaLabel="编辑路由分组"
          maxWidth="max-w-2xl"
          busy={egSaving}
          onSubmit={handleUpdateGroup}
          footer={
            <>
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
            </>
          }
        >
          {editGroup && (
            <>
              <div className="grid grid-cols-1 sm:grid-cols-2 gap-3">
                <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
                  分组名称
                  <input required maxLength={100} value={egName} onChange={(e) => setEgName(e.target.value)} className="g-input text-[13px]" />
                </label>
                <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
                  分组状态
                  <select
                    value={egStatus}
                    onChange={(e) => setEgStatus(e.target.value as 'active' | 'disabled')}
                    className="g-input text-[13px]"
                  >
                    <option value="active">正常启用</option>
                    <option value="disabled">已停用</option>
                  </select>
                </label>
              </div>

              <div className="grid grid-cols-1 sm:grid-cols-3 gap-3">
                <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
                  计费倍率
                  <input
                    type="number"
                    step="any"
                    min="0.0001"
                    max="1000"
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
                    max="100000"
                    value={egRpm}
                    onChange={(e) => setEgRpm(e.target.value)}
                    placeholder="不限"
                    className="g-input text-[13px] font-mono-num"
                  />
                </label>
                <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
                  分组备注（可选）
                  <input value={egDesc} onChange={(e) => setEgDesc(e.target.value)} placeholder="用途说明" className="g-input text-[13px]" />
                </label>
              </div>

              <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
                模型白名单（逗号或空格分隔，留空允许全部模型）
                <input
                  value={egModelAllowlist}
                  onChange={(e) => setEgModelAllowlist(e.target.value)}
                  placeholder="例如：gpt-6.3-astra, gpt-5.4"
                  className="g-input text-[13px] font-mono-num"
                />
              </label>

              <div className="grid grid-cols-1 sm:grid-cols-2 gap-3 rounded-xl border border-[var(--border-hairline)] bg-[var(--bg-surface-alt)]/40 p-3">
                <div className="flex items-center justify-between gap-2 text-[12px]">
                  <span>允许图像生成</span>
                  <Switch checked={egAllowImageGen} onChange={setEgAllowImageGen} ariaLabel="允许图像生成" />
                </div>
                <div className="flex items-center justify-between gap-2 text-[12px]">
                  <span>允许联网搜索</span>
                  <Switch checked={egAllowAlphaSearch} onChange={setEgAllowAlphaSearch} ariaLabel="允许联网搜索" />
                </div>
                <div className="flex items-center justify-between gap-2 text-[12px]">
                  <span>仅允许 OAuth 账号</span>
                  <Switch checked={egRequireOAuthOnly} onChange={setEgRequireOAuthOnly} ariaLabel="仅允许 OAuth 账号" />
                </div>
                <div className="flex items-center justify-between gap-2 text-[12px]">
                  <span>启用长上下文阶梯计费</span>
                  <Switch checked={egLongContextPricing} onChange={setEgLongContextPricing} ariaLabel="启用长上下文阶梯计费" />
                </div>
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
                      onClick={selectFilteredAccounts}
                      className="text-[var(--brand-primary)] hover:underline cursor-pointer"
                    >
                      {egAccSearch.trim() ? '全选筛选结果' : '全选'}
                    </button>
                    <span className="text-[var(--text-tertiary)]">·</span>
                    <button
                      type="button"
                      onClick={clearFilteredAccounts}
                      className="text-[var(--text-secondary)] hover:underline cursor-pointer"
                    >
                      {egAccSearch.trim() ? '取消筛选结果' : '清空'}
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
                {accountsError ? (
                  <div className="text-[12px] text-[var(--sem-red)] py-3 text-center">
                    加载账号列表失败：{accountsErrObj instanceof Error ? accountsErrObj.message : '请重试'}{' '}
                    <button type="button" onClick={() => void refetchAccounts()} className="underline ml-1 cursor-pointer">
                      重试
                    </button>
                  </div>
                ) : accountsLoading ? (
                  <div className="text-[12px] text-[var(--text-tertiary)] py-3 text-center">
                    正在加载 OpenAI 账号列表…
                  </div>
                ) : accounts.length === 0 ? (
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
                                  ? 'bg-[var(--brand-primary)] border-[var(--brand-primary)] text-[var(--on-brand)]'
                                  : 'border-[var(--border-strong)] bg-[var(--bg-surface)]'
                              }`}
                            >
                              {checked && <Check className="w-3 h-3" />}
                            </span>
                            <div className="min-w-0">
                              <div title={acc.name} className="text-[13px] font-medium truncate">
                                {acc.name}
                              </div>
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
            </>
          )}
        </ModalDialog>
        <GroupQuotaPlannerModal
          group={plannerGroup}
          onClose={() => setPlannerGroup(null)}
          onApplied={invalidateAll}
        />
        {confirmDialogEl}
      </div>
  );
}

function AdminProxiesView() {
  const qc = useQueryClient();
  const toast = useToast();
  const hasToken = Boolean(getStoredToken());
  const { setConfirmState, confirmDialogEl } = useConfirmAction(toast);
  const invalidateAll = () => invalidateAllAdminCaches(qc);

  // Proxies create/edit/search/pagination/probe
  const [proxySearch, setProxySearch] = useState('');
  const [proxyFilter, setProxyFilter] = useState<'all' | 'high_density' | 'unprobed' | 'expiring'>('all');
  const [expirySort, setExpirySort] = useState<'none' | 'asc' | 'desc'>('none');
  const [proxyPage, setProxyPage] = useState(1);
  const [proxyModalOpen, setProxyModalOpen] = useState(false);
  const [proxyTab, setProxyTab] = useState<'quick' | 'standard'>('quick');
  const quickTabRef = useRef<HTMLButtonElement>(null);
  const standardTabRef = useRef<HTMLButtonElement>(null);
  const keyboardTabSwitchRef = useRef(false);
  const [quickText, setQuickText] = useState('');
  const [quickExpiresAt, setQuickExpiresAt] = useState('');
  const [quickWarnDays, setQuickWarnDays] = useState('7');
  const [quickImporting, setQuickImporting] = useState(false);
  const quickImportingRef = useRef(false);
  const quickTextareaRef = useRef<HTMLTextAreaElement | null>(null);
  const prevProxyTabRef = useRef<'quick' | 'standard'>('quick');
  const wasOpenRef = useRef(false);
  const [pName, setPName] = useState('');
  const [pProto, setPProto] = useState('http');
  const [pHost, setPHost] = useState('');
  const [pPort, setPPort] = useState('8080');
  const [pUser, setPUser] = useState('');
  const [pPass, setPPass] = useState('');
  const [pMaxAccounts, setPMaxAccounts] = useState('5');
  const [pExpiresAt, setPExpiresAt] = useState('');
  const [pWarnDays, setPWarnDays] = useState('7');
  const [creatingProxy, setCreatingProxy] = useState(false);
  const creatingProxyRef = useRef(false);

  const [editProxy, setEditProxy] = useState<ProxyItem | null>(null);
  const [eName, setEName] = useState('');
  const [eProto, setEProto] = useState('http');
  const [eHost, setEHost] = useState('');
  const [ePort, setEPort] = useState('8080');
  const [eUser, setEUser] = useState('');
  const [ePass, setEPass] = useState('');
  const [eClearPass, setEClearPass] = useState(false);
  const [eMaxAccounts, setEMaxAccounts] = useState('5');
  const [eExpiresAt, setEExpiresAt] = useState('');
  const [eWarnDays, setEWarnDays] = useState('7');
  const [eFallbackMode, setEFallbackMode] = useState<'none' | 'proxy' | 'direct'>('none');
  const [eBackupProxyId, setEBackupProxyId] = useState('');
  const [eSaving, setESaving] = useState(false);
  const eSavingRef = useRef(false);

  const mountedRef = useRef(true);
  const [probingProxyIds, setProbingProxyIds] = useState<number[]>([]);
  const probingProxyIdsRef = useRef<Set<number>>(new Set());
  const [probeAllBusy, setProbeAllBusy] = useState(false);
  const probeAllBusyRef = useRef(false);
  const probeAbortRef = useRef<AbortController | null>(null);
  const quickImportAbortRef = useRef<AbortController | null>(null);

  const parsedQuick = useMemo(() => parseQuickProxyLines(quickText), [quickText]);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      probeAbortRef.current?.abort();
      quickImportAbortRef.current?.abort();
    };
  }, []);

  // Only re-focus quick textarea when switching tabs via pointer AFTER modal was already open
  // (preserves ModalDialog prevActive focus restoration, FE-04, and WAI-ARIA keyboard tab focus).
  useEffect(() => {
    const fromKeyboard = keyboardTabSwitchRef.current;
    keyboardTabSwitchRef.current = false;
    if (
      !fromKeyboard &&
      wasOpenRef.current &&
      proxyModalOpen &&
      prevProxyTabRef.current !== 'quick' &&
      proxyTab === 'quick'
    ) {
      quickTextareaRef.current?.focus();
    }
    wasOpenRef.current = proxyModalOpen;
    prevProxyTabRef.current = proxyTab;
  }, [proxyModalOpen, proxyTab]);

  const closeProxyCreateModal = () => {
    setProxyModalOpen(false);
    setPPass('');
    setPExpiresAt('');
    setPWarnDays('7');
    setQuickExpiresAt('');
    setQuickWarnDays('7');
  };

  const handleProxyTabKeyDown = (e: KeyboardEvent<HTMLButtonElement>) => {
    let next: 'quick' | 'standard' | null = null;
    if (e.key === 'ArrowRight' || e.key === 'ArrowLeft') {
      next = proxyTab === 'quick' ? 'standard' : 'quick';
    } else if (e.key === 'Home') {
      next = 'quick';
    } else if (e.key === 'End') {
      next = 'standard';
    }
    if (!next) return;
    e.preventDefault();
    if (next !== proxyTab) {
      keyboardTabSwitchRef.current = true;
      setProxyTab(next);
    }
    if (next === 'quick') {
      quickTabRef.current?.focus();
    } else {
      standardTabRef.current?.focus();
    }
  };

  const closeEditProxyModal = () => {
    setEditProxy(null);
    setEPass('');
    setEClearPass(false);
    setEExpiresAt('');
    setEWarnDays('7');
  };

  const {
    data: proxies = [],
    isLoading: proxiesLoading,
    isError: proxiesError,
    error: proxiesErrObj,
    refetch: refetchProxies,
  } = useQuery<ProxyItem[]>({
    queryKey: ['admin-proxies'],
    queryFn: async ({ signal }) =>
      (await apiFetch<{ proxies: ProxyItem[] }>('/api/v1/admin/proxies', { signal })).proxies ?? [],
    enabled: hasToken,
    staleTime: META_STALE_TIME,
  });

  const expiringProxyCount = useMemo(() => {
    let count = 0;
    for (const p of proxies) {
      const exp = formatProxyExpiry(p.expires_at, p.expiry_warn_days ?? 7);
      if (exp && exp.tone !== 'normal') count += 1;
    }
    return count;
  }, [proxies]);

  const filteredProxies = useMemo(() => {
    const q = proxySearch.trim().toLowerCase();
    const matched = proxies.filter((p) => {
      if (proxyFilter === 'high_density' && (p.account_count ?? 0) <= (p.max_accounts ?? 5)) {
        return false;
      }
      if (proxyFilter === 'unprobed' && p.last_quality_grade) return false;
      if (proxyFilter === 'expiring') {
        const exp = formatProxyExpiry(p.expires_at, p.expiry_warn_days ?? 7);
        if (!exp || exp.tone === 'normal') return false;
      }
      if (!q) return true;
      return [p.name, p.host, p.protocol, p.last_exit_ip ?? '', p.last_geo ?? '']
        .join(' ')
        .toLowerCase()
        .includes(q);
    });
    if (expirySort === 'none') return matched;
    return [...matched].sort((a, b) => {
      const ta = a.expires_at ? Date.parse(a.expires_at) : Number.NaN;
      const tb = b.expires_at ? Date.parse(b.expires_at) : Number.NaN;
      const validA = Number.isFinite(ta);
      const validB = Number.isFinite(tb);
      if (!validA && !validB) return a.name.localeCompare(b.name);
      if (!validA) return 1;
      if (!validB) return -1;
      return expirySort === 'asc' ? ta - tb : tb - ta;
    });
  }, [proxies, proxySearch, proxyFilter, expirySort]);

  const toggleExpirySort = () => {
    setExpirySort((cur) => (cur === 'none' ? 'asc' : cur === 'asc' ? 'desc' : 'none'));
    setProxyPage(1);
  };

  const proxyTotalPages = Math.max(1, Math.ceil(filteredProxies.length / PAGE_SIZE));
  useEffect(() => {
    if (proxyPage > proxyTotalPages) setProxyPage(proxyTotalPages);
  }, [proxyPage, proxyTotalPages]);
  const pagedProxies = useMemo(
    () => filteredProxies.slice((proxyPage - 1) * PAGE_SIZE, proxyPage * PAGE_SIZE),
    [filteredProxies, proxyPage],
  );

  const createProxy = async (e: FormEvent) => {
    e.preventDefault();
    if (creatingProxyRef.current) return;
    const portNum = Number(pPort.trim());
    if (!Number.isInteger(portNum) || portNum < 1 || portNum > 65535) {
      toast.error(new Error('端口需为 1 至 65535 之间的整数'));
      return;
    }
    const maxAccNum = Number(pMaxAccounts.trim());
    if (!Number.isInteger(maxAccNum) || maxAccNum < 1 || maxAccNum > 100) {
      toast.error(new Error('绑定账号密度上限需为 1 至 100 的整数'));
      return;
    }
    const expiresIso = datetimeLocalInputToIso(pExpiresAt);
    if (expiresIso === undefined) {
      toast.error(new Error('到期时间格式无效'));
      return;
    }
    const warnDaysNum = Number(pWarnDays.trim());
    if (!Number.isInteger(warnDaysNum) || warnDaysNum < 1 || warnDaysNum > 90) {
      toast.error(new Error('到期预警天数需为 1 至 90 的整数'));
      return;
    }
    creatingProxyRef.current = true;
    setCreatingProxy(true);
    try {
      const payload: Record<string, unknown> = {
        name: pName.trim(),
        protocol: pProto,
        host: pHost.trim(),
        port: portNum,
        username: pUser.trim() || null,
        password: pPass || null,
        max_accounts: maxAccNum,
      };
      if (expiresIso !== null) payload.expires_at = expiresIso;
      if (warnDaysNum !== 7) payload.expiry_warn_days = warnDaysNum;
      await apiFetch('/api/v1/admin/proxies', {
        method: 'POST',
        body: JSON.stringify(payload),
      });
      setPName('');
      setPHost('');
      setPUser('');
      setPPass('');
      setPMaxAccounts('5');
      setPExpiresAt('');
      setPWarnDays('7');
      closeProxyCreateModal();
      invalidateAll();
      toast.success('静态出口代理已添加');
    } catch (ex) {
      toast.error(ex, '添加代理失败');
    } finally {
      creatingProxyRef.current = false;
      setCreatingProxy(false);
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
    setEClearPass(false);
    setEMaxAccounts(String(p.max_accounts ?? 5));
    setEExpiresAt(isoToDatetimeLocalInput(p.expires_at));
    setEWarnDays(String(p.expiry_warn_days ?? 7));
    setEFallbackMode((p.fallback_mode as 'none' | 'proxy' | 'direct') || 'none');
    setEBackupProxyId(p.backup_proxy_id ? String(p.backup_proxy_id) : '');
  };

  const handleUpdateProxy = async (e: FormEvent) => {
    e.preventDefault();
    if (!editProxy || eSavingRef.current) return;
    const portNum = Number(ePort.trim());
    if (!Number.isInteger(portNum) || portNum < 1 || portNum > 65535) {
      toast.error(new Error('端口需为 1 至 65535 之间的整数'));
      return;
    }
    const maxAccNum = Number(eMaxAccounts.trim());
    if (!Number.isInteger(maxAccNum) || maxAccNum < 1 || maxAccNum > 100) {
      toast.error(new Error('绑定账号密度上限需为 1 至 100 的整数'));
      return;
    }
    const expiresIso = datetimeLocalInputToIso(eExpiresAt);
    if (expiresIso === undefined) {
      toast.error(new Error('到期时间格式无效'));
      return;
    }
    const warnDaysNum = Number(eWarnDays.trim());
    if (!Number.isInteger(warnDaysNum) || warnDaysNum < 1 || warnDaysNum > 90) {
      toast.error(new Error('到期预警天数需为 1 至 90 的整数'));
      return;
    }
    if (eFallbackMode === 'proxy' && !eBackupProxyId) {
      toast.error(new Error('容灾回退模式选择「切换备用代理」时必须指定备用代理'));
      return;
    }
    eSavingRef.current = true;
    setESaving(true);
    try {
      const origExpiresInput = isoToDatetimeLocalInput(editProxy.expires_at);
      const origWarnDays = editProxy.expiry_warn_days ?? 7;
      const payload: Record<string, unknown> = {
        name: eName.trim(),
        protocol: eProto,
        host: eHost.trim(),
        port: portNum,
        username: eUser.trim() || null,
        password: eClearPass ? '' : ePass || undefined,
        max_accounts: maxAccNum,
        fallback_mode: eFallbackMode,
        backup_proxy_id: eFallbackMode === 'proxy' && eBackupProxyId ? Number(eBackupProxyId) : null,
      };
      if (eExpiresAt.trim() !== origExpiresInput) {
        payload.expires_at = expiresIso;
      }
      if (warnDaysNum !== origWarnDays) {
        payload.expiry_warn_days = warnDaysNum;
      }
      await apiFetch(`/api/v1/admin/proxies/${editProxy.id}`, {
        method: 'PUT',
        body: JSON.stringify(payload),
      });
      closeEditProxyModal();
      invalidateAll();
      toast.success(`已更新代理「${eName.trim()}」`);
    } catch (ex) {
      toast.error(ex, '更新代理失败');
    } finally {
      eSavingRef.current = false;
      setESaving(false);
    }
  };

  const probeSingleProxy = async (p: ProxyItem) => {
    if (probingProxyIdsRef.current.has(p.id)) return;
    probingProxyIdsRef.current.add(p.id);
    setProbingProxyIds(Array.from(probingProxyIdsRef.current));
    try {
      const res = await apiFetch<{
        last_quality_grade?: string;
        last_latency_ms?: number;
        last_geo?: string;
      }>(`/api/v1/admin/proxies/${p.id}/probe`, { method: 'POST' });
      void qc.invalidateQueries({ queryKey: ['admin-proxies'] });
      toast.success(
        `代理「${p.name}」检测完成：等级 ${res.last_quality_grade ?? '—'} · ${res.last_latency_ms ?? 0}ms`,
      );
    } catch (ex) {
      toast.error(ex, `检测代理「${p.name}」失败`);
    } finally {
      probingProxyIdsRef.current.delete(p.id);
      setProbingProxyIds(Array.from(probingProxyIdsRef.current));
    }
  };

  // Sequential paced probe with AbortController + explicit 429 handling (R2-098)
  const probeAllProxies = async () => {
    if (probeAllBusyRef.current || filteredProxies.length === 0) return;
    probeAllBusyRef.current = true;
    probeAbortRef.current?.abort();
    const ctrl = new AbortController();
    probeAbortRef.current = ctrl;
    setProbeAllBusy(true);
    let okCount = 0;
    let failCount = 0;
    let rateLimited = false;
    try {
      for (const p of filteredProxies) {
        if (ctrl.signal.aborted) break;
        if (probingProxyIdsRef.current.has(p.id)) continue;
        probingProxyIdsRef.current.add(p.id);
        setProbingProxyIds(Array.from(probingProxyIdsRef.current));
        try {
          await apiFetch(`/api/v1/admin/proxies/${p.id}/probe`, {
            method: 'POST',
            signal: ctrl.signal,
          });
          okCount += 1;
        } catch (ex) {
          if (ctrl.signal.aborted) break;
          if (ex instanceof ApiError && ex.status === 429) {
            rateLimited = true;
            const retryHint = ex.retryAfterSec ? `，请在 ${ex.retryAfterSec} 秒后重试` : '';
            toast.error(new Error(`触发探测频率限制 (429)${retryHint}，已暂停后续批量探测`));
            break;
          }
          failCount += 1;
        } finally {
          probingProxyIdsRef.current.delete(p.id);
          setProbingProxyIds(Array.from(probingProxyIdsRef.current));
        }
      }
      void qc.invalidateQueries({ queryKey: ['admin-proxies'] });
      if (!ctrl.signal.aborted && !rateLimited) {
        if (failCount === 0) {
          toast.success(`已完成 ${okCount} 个代理的出口 IP 画像检测`);
        } else {
          toast.toast(`代理检测完成：成功 ${okCount} 个，失败 ${failCount} 个`, 'info');
        }
      }
    } finally {
      if (probeAbortRef.current === ctrl) {
        probeAllBusyRef.current = false;
        setProbeAllBusy(false);
        probeAbortRef.current = null;
      }
    }
  };

  const handleQuickImportProxies = async (e: FormEvent) => {
    e.preventDefault();
    if (quickImportingRef.current || parsedQuick.valid.length === 0) return;
    const expiresIso = datetimeLocalInputToIso(quickExpiresAt);
    if (expiresIso === undefined) {
      toast.error(new Error('统一到期时间格式无效'));
      return;
    }
    const warnDaysNum = Number(quickWarnDays.trim());
    if (!Number.isInteger(warnDaysNum) || warnDaysNum < 1 || warnDaysNum > 90) {
      toast.error(new Error('到期预警天数需为 1 至 90 的整数'));
      return;
    }
    quickImportAbortRef.current?.abort();
    const ctrl = new AbortController();
    quickImportAbortRef.current = ctrl;
    quickImportingRef.current = true;
    setQuickImporting(true);
    let okCount = 0;
    let rateLimited = false;
    const failReasons: string[] = [];
    try {
      for (const item of parsedQuick.valid) {
        if (ctrl.signal.aborted) break;
        try {
          const itemPayload: Record<string, unknown> = { ...item };
          if (expiresIso !== null) itemPayload.expires_at = expiresIso;
          if (warnDaysNum !== 7) itemPayload.expiry_warn_days = warnDaysNum;
          await apiFetch('/api/v1/admin/proxies', {
            method: 'POST',
            signal: ctrl.signal,
            body: JSON.stringify(itemPayload),
          });
          okCount += 1;
        } catch (ex) {
          if (ctrl.signal.aborted) break;
          if (ex instanceof ApiError && ex.status === 429) {
            rateLimited = true;
            const retryHint = ex.retryAfterSec ? `（约 ${ex.retryAfterSec} 秒后可重试）` : '';
            toast.error(new Error(`触发导入频率限制 (429)${retryHint}，已暂停后续批量导入`));
            break;
          }
          const msg = ex instanceof Error ? ex.message : '导入失败';
          failReasons.push(`${item.name}: ${msg}`);
        }
      }
      if (!mountedRef.current || ctrl.signal.aborted) return;
      invalidateAll();
      if (rateLimited) return;
      if (okCount > 0 && failReasons.length === 0) {
        toast.success(`已成功导入 ${okCount} 个出口代理`);
        setQuickText('');
        closeProxyCreateModal();
      } else if (okCount > 0) {
        toast.toast(
          `已导入 ${okCount} 个代理，${failReasons.length} 个失败（${failReasons.slice(0, 2).join('；')}）`,
          'info',
        );
      } else {
        toast.error(new Error(failReasons[0] || '批量导入代理失败，请检查代理格式或名称是否重复'));
      }
    } finally {
      if (quickImportAbortRef.current === ctrl) {
        quickImportingRef.current = false;
        if (mountedRef.current) setQuickImporting(false);
        quickImportAbortRef.current = null;
      }
    }
  };

  const backupProxyOptions = proxies.filter((p) => p.id !== editProxy?.id);

  const openProxyModal = () => {
    setProxyTab('quick');
    setPPass('');
    setProxyModalOpen(true);
  };

  return (
    <div className="flex flex-col gap-5">
      <div className="flex flex-wrap lg:flex-nowrap items-center justify-between gap-3">
        <div className="flex-1 min-w-0">
          <h1 className="text-[22px] font-semibold tracking-tight">静态代理与出口 IP 管理</h1>
          <p
            title="单代理建议绑定 ≤5 个账号；支持一键探测出口 IP、住宅/机房画像与 OpenAI 连通性"
            className="text-[13px] text-[var(--text-secondary)] mt-0.5 truncate"
          >
            单代理建议绑定 ≤5 个账号；支持一键探测出口 IP、住宅/机房画像与 OpenAI 连通性
          </p>
        </div>
        <div className="flex flex-wrap items-center gap-2 shrink-0">
          {probeAllBusy ? (
            <button
              key="stop-probe"
              type="button"
              onClick={() => probeAbortRef.current?.abort()}
              className="g-btn-outline px-3.5 py-2 text-[13px] inline-flex items-center gap-1.5 cursor-pointer"
            >
              <X className="w-4 h-4" /> 停止检测
            </button>
          ) : (
            <button
              key="start-probe"
              type="button"
              disabled={filteredProxies.length === 0}
              onClick={() => void probeAllProxies()}
              className="g-btn-outline px-3.5 py-2 text-[13px] inline-flex items-center gap-1.5 cursor-pointer disabled:opacity-50"
            >
              <Activity className="w-4 h-4" />
              {proxySearch.trim() || proxyFilter !== 'all'
                ? `检测筛选结果 (${filteredProxies.length})`
                : '检测全部 IP 画像'}
            </button>
          )}
          <button
            type="button"
            onClick={openProxyModal}
            className="g-btn-primary px-4 py-2 text-[13px] inline-flex items-center gap-1.5 cursor-pointer"
          >
            <Plus className="w-4 h-4" /> 添加代理
          </button>
        </div>
      </div>

      <div className="g-card p-3.5 flex flex-wrap items-center gap-3">
        <div className="relative flex-1 min-w-[200px]">
          <Search className="w-4 h-4 text-[var(--text-tertiary)] absolute left-3 top-1/2 -translate-y-1/2 pointer-events-none" />
          <input
            value={proxySearch}
            onChange={(e) => { setProxySearch(e.target.value); setProxyPage(1); }}
            placeholder="搜索代理名称、Host、出口 IP 或地理归属…"
            className="g-input w-full pl-9 pr-8 py-1.5 text-[13px]"
          />
          {proxySearch && (
            <button
              type="button"
              aria-label="清空代理搜索"
              onClick={() => { setProxySearch(''); setProxyPage(1); }}
              className="absolute right-2.5 top-1/2 -translate-y-1/2 text-[var(--text-tertiary)] hover:text-[var(--text-primary)] cursor-pointer"
            >
              <X className="w-3.5 h-3.5" />
            </button>
          )}
        </div>
        <select
          aria-label="按代理状态筛选"
          value={proxyFilter}
          onChange={(e) => {
            setProxyFilter(e.target.value as 'all' | 'high_density' | 'unprobed' | 'expiring');
            setProxyPage(1);
          }}
          className="g-input py-1.5 px-3 text-[13px]"
        >
          <option value="all">全部代理</option>
          <option value="expiring">临期 / 已过期</option>
          <option value="high_density">超密度预警</option>
          <option value="unprobed">尚未探测</option>
        </select>
        {expiringProxyCount > 0 && proxyFilter !== 'expiring' && (
          <button
            type="button"
            onClick={() => {
              setProxyFilter('expiring');
              setExpirySort('asc');
              setProxyPage(1);
            }}
            className="inline-flex items-center gap-1 px-2.5 py-1 rounded-full text-[11px] font-medium bg-[var(--sem-amber-bg)] text-[var(--sem-amber)] hover:opacity-85 cursor-pointer"
          >
            <Clock className="w-3 h-3" />
            {expiringProxyCount} 个临期或已过期
          </button>
        )}
        <span className="text-[12px] font-mono-num text-[var(--text-tertiary)] ml-auto">
          {filteredProxies.length} / {proxies.length} 个代理
        </span>
      </div>

      <div className="g-card overflow-x-auto">
        <table aria-label="静态代理与出口 IP 列表" className="w-full text-left border-collapse text-[13px]">
          <thead>
            <tr className="border-b border-[var(--border-hairline)] text-[11px] uppercase tracking-wider text-[var(--text-tertiary)]">
              <th scope="col" className="py-2.5 px-4 font-medium">代理名称</th>
              <th scope="col" className="py-2.5 px-4 font-medium">地址</th>
              <th scope="col" className="py-2.5 px-4 font-medium">出口 IP 与质量画像</th>
              <th scope="col" className="py-2.5 px-4 font-medium">绑定账号密度</th>
              <th
                scope="col"
                aria-sort={
                  expirySort === 'asc'
                    ? 'ascending'
                    : expirySort === 'desc'
                      ? 'descending'
                      : 'none'
                }
                className="py-2.5 px-4 font-medium whitespace-nowrap"
              >
                <button
                  type="button"
                  onClick={toggleExpirySort}
                  className="inline-flex items-center gap-1 uppercase tracking-wider hover:text-[var(--text-primary)] cursor-pointer"
                  title="点击按有效期排序（未设置排在末尾）"
                >
                  <span>有效期</span>
                  {expirySort === 'asc' ? (
                    <ArrowUp className="w-3 h-3 text-[var(--brand-primary)]" />
                  ) : expirySort === 'desc' ? (
                    <ArrowDown className="w-3 h-3 text-[var(--brand-primary)]" />
                  ) : (
                    <ArrowUpDown className="w-3 h-3 opacity-60" />
                  )}
                </button>
              </th>
              <th scope="col" className="py-2.5 px-4 font-medium text-right">操作</th>
            </tr>
          </thead>
          <tbody className="divide-y divide-[var(--border-hairline)]">
            {proxiesError ? (
              <tr>
                <td colSpan={6} className="py-10 text-center text-[var(--sem-red)]">
                  加载出口代理失败：{proxiesErrObj instanceof Error ? proxiesErrObj.message : '请重试'}{' '}
                  <button type="button" onClick={() => void refetchProxies()} className="underline ml-2 cursor-pointer">
                    重试
                  </button>
                </td>
              </tr>
            ) : proxiesLoading ? (
              <tr>
                <td colSpan={6} className="py-10 text-center text-[var(--text-secondary)]">
                  加载出口代理列表中…
                </td>
              </tr>
            ) : pagedProxies.length === 0 ? (
              <tr>
                <td colSpan={6}>
                  <EmptyState
                    icon={<Globe className="w-5 h-5" />}
                    title={proxies.length === 0 ? '暂未配置出口代理' : '未找到匹配的出口代理'}
                    description={
                      proxies.length === 0
                        ? '支持批量粘贴快捷导入或标准逐项添加，为 OpenAI OAuth 账号绑定固定出口 IP。'
                        : '请调整搜索关键词或筛选条件。'
                    }
                    action={
                      proxies.length === 0 ? (
                        <button
                          type="button"
                          onClick={openProxyModal}
                          className="g-btn-primary px-4 py-2 text-[13px] inline-flex items-center gap-1.5 cursor-pointer"
                        >
                          <Plus className="w-4 h-4" /> 添加代理
                        </button>
                      ) : undefined
                    }
                  />
                </td>
              </tr>
            ) : (
              pagedProxies.map((p) => {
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
                    <td className="py-3 px-4 font-medium">
                      <div>{p.name}</div>
                      {p.h1_fallback_remaining_secs != null && p.h1_fallback_remaining_secs > 0 && (
                        <div className="mt-1">
                          <span
                            className="inline-flex items-center gap-1 px-2 py-0.5 rounded-full text-[11px] font-mono-num font-medium bg-[var(--sem-amber-bg)] text-[var(--sem-amber)]"
                            title="该出口代理近期触发多次 HTTP/2 协议异常，已临时降级为 HTTP/1.1 通信"
                          >
                            <AlertTriangle className="w-3 h-3 shrink-0" />
                            H1 降级中（剩 {Math.ceil(p.h1_fallback_remaining_secs)}s）
                          </span>
                        </div>
                      )}
                      {p.fallback_mode && p.fallback_mode !== 'none' && (
                        <div className="text-[10px] text-[var(--text-tertiary)] mt-0.5">
                          容灾回退：{p.fallback_mode === 'proxy' ? `备用代理 #${p.backup_proxy_id ?? '—'}` : '直连'}
                        </div>
                      )}
                    </td>
                    <td className="py-3 px-4 font-mono-num text-[12px]">
                      {p.protocol}://{p.host}:{p.port}
                    </td>
                    <td className="py-3 px-4">
                      {grade ? (
                        (() => {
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
                                  检测于 <RelativeTime iso={p.last_checked_at} />
                                </div>
                              )}
                            </div>
                          );
                        })()
                      ) : (
                        <span className="text-[12px] text-[var(--text-tertiary)]">未检测（点击右侧检测）</span>
                      )}
                    </td>
                    <td className="py-3 px-4">
                      <span
                        className={`inline-flex items-center gap-1.5 px-2.5 py-0.5 rounded-full text-[12px] font-mono-num ${
                          highDensity
                            ? 'bg-[var(--sem-amber-bg)] text-[var(--sem-amber)] font-semibold'
                            : 'bg-[var(--bg-surface-alt)] text-[var(--text-secondary)]'
                        }`}
                      >
                        {highDensity && <AlertTriangle className="w-3.5 h-3.5" />}
                        {cnt} / {maxAcc} 账号
                      </span>
                    </td>
                    <td className="py-3 px-4 whitespace-nowrap">
                      {(() => {
                        const exp = formatProxyExpiry(p.expires_at, p.expiry_warn_days ?? 7);
                        if (!exp) {
                          return (
                            <span className="text-[12px] text-[var(--text-tertiary)]">长期有效</span>
                          );
                        }
                        return (
                          <div className="flex flex-col items-start gap-1">
                            <span className="font-mono-num text-[12px] text-[var(--text-primary)]">
                              {exp.exactTime}
                            </span>
                            {exp.tone === 'normal' ? (
                              <span className="text-[11px] font-mono-num text-[var(--text-tertiary)]">
                                {exp.badgeText}
                              </span>
                            ) : (
                              <span
                                className={`inline-flex items-center px-2 py-0.5 rounded-full text-[11px] font-mono-num font-medium ${
                                  exp.tone === 'warn'
                                    ? 'bg-[var(--sem-amber-bg)] text-[var(--sem-amber)]'
                                    : 'bg-[var(--sem-red-bg)] text-[var(--sem-red)]'
                                }`}
                              >
                                {exp.badgeText}
                              </span>
                            )}
                          </div>
                        );
                      })()}
                    </td>
                    <td className="py-3 px-4 text-right whitespace-nowrap">
                      <div className="inline-flex items-center gap-1.5">
                        <button
                          type="button"
                          disabled={probing}
                          onClick={() => void probeSingleProxy(p)}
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
                        <span className="w-px h-4 bg-[var(--border-hairline)] mx-0.5" aria-hidden />
                        <button
                          type="button"
                          aria-label={`删除代理 ${p.name}`}
                          title="删除代理"
                          onClick={() =>
                            setConfirmState({
                              title: '删除出口代理',
                              description: `确认删除代理「${p.name}」？请确保无在线账号依赖此代理。`,
                              confirmLabel: '确认删除',
                              danger: true,
                              onConfirm: async () => {
                                await apiFetch(`/api/v1/admin/proxies/${p.id}`, { method: 'DELETE' });
                                invalidateAll();
                                toast.success(`已删除代理「${p.name}」`);
                              },
                            })
                          }
                          className="p-2 rounded-lg text-[var(--text-tertiary)] hover:text-[var(--sem-red)] hover:bg-[var(--sem-red-bg)] cursor-pointer"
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
        {proxyTotalPages > 1 && (
          <div className="px-4 py-3 border-t border-[var(--border-hairline)] flex flex-wrap items-center justify-between gap-2 text-[12px] text-[var(--text-secondary)]">
            <span className="font-mono-num">
              第 {proxyPage} / {proxyTotalPages} 页（共 {filteredProxies.length} 个代理）
            </span>
            <div className="flex items-center gap-1.5">
              <button
                type="button"
                disabled={proxyPage <= 1}
                onClick={() => setProxyPage((p) => Math.max(1, p - 1))}
                className="g-btn-outline px-2.5 py-1 inline-flex items-center gap-1 disabled:opacity-40 cursor-pointer"
              >
                <ChevronLeft className="w-3.5 h-3.5" /> 上一页
              </button>
              <button
                type="button"
                disabled={proxyPage >= proxyTotalPages}
                onClick={() => setProxyPage((p) => Math.min(proxyTotalPages, p + 1))}
                className="g-btn-outline px-2.5 py-1 inline-flex items-center gap-1 disabled:opacity-40 cursor-pointer"
              >
                下一页 <ChevronRight className="w-3.5 h-3.5" />
              </button>
            </div>
          </div>
        )}
      </div>

      <ModalDialog
        open={proxyModalOpen}
        onClose={closeProxyCreateModal}
        title="添加代理"
        ariaLabel="添加代理"
        maxWidth="max-w-xl"
        busy={quickImporting || creatingProxy}
      >
        <div
          role="tablist"
          aria-label="添加代理方式"
          className="flex items-center gap-6 border-b border-[var(--border-hairline)] overflow-x-auto"
        >
          <button
            ref={quickTabRef}
            type="button"
            role="tab"
            id="proxy-add-tab-quick"
            tabIndex={proxyTab === 'quick' ? 0 : -1}
            aria-selected={proxyTab === 'quick'}
            aria-controls={proxyTab === 'quick' ? 'proxy-add-panel-quick' : undefined}
            onClick={() => {
              keyboardTabSwitchRef.current = false;
              setProxyTab('quick');
            }}
            onKeyDown={handleProxyTabKeyDown}
            className={`pb-2.5 text-[13px] font-medium whitespace-nowrap inline-flex items-center gap-1.5 border-b-2 transition-colors cursor-pointer ${
              proxyTab === 'quick'
                ? 'border-[var(--brand-primary)] text-[var(--brand-primary)]'
                : 'border-transparent text-[var(--text-secondary)] hover:text-[var(--text-primary)]'
            }`}
          >
            <ListPlus className="w-4 h-4" /> 快捷添加
          </button>
          <button
            ref={standardTabRef}
            type="button"
            role="tab"
            id="proxy-add-tab-standard"
            tabIndex={proxyTab === 'standard' ? 0 : -1}
            aria-selected={proxyTab === 'standard'}
            aria-controls={proxyTab === 'standard' ? 'proxy-add-panel-standard' : undefined}
            onClick={() => {
              keyboardTabSwitchRef.current = false;
              setProxyTab('standard');
            }}
            onKeyDown={handleProxyTabKeyDown}
            className={`pb-2.5 text-[13px] font-medium whitespace-nowrap inline-flex items-center gap-1.5 border-b-2 transition-colors cursor-pointer ${
              proxyTab === 'standard'
                ? 'border-[var(--brand-primary)] text-[var(--brand-primary)]'
                : 'border-transparent text-[var(--text-secondary)] hover:text-[var(--text-primary)]'
            }`}
          >
            <Plus className="w-4 h-4" /> 标准添加
          </button>
        </div>

        {proxyTab === 'quick' ? (
          <form
            id="proxy-add-panel-quick"
            role="tabpanel"
            aria-labelledby="proxy-add-tab-quick"
            onSubmit={handleQuickImportProxies}
            className="flex flex-col gap-3"
          >
            <label className="flex flex-col gap-1.5 text-[13px] font-medium text-[var(--text-primary)]">
              代理列表
              <textarea
                ref={quickTextareaRef}
                rows={7}
                value={quickText}
                onChange={(e) => setQuickText(e.target.value)}
                placeholder={`每行输入一个公网出口代理，支持以下格式：\nsocks5://user:pass@jp-res-01.example.com:1080\nhttp://us-static.example.net:8080\nhttps://user:pass@proxy.example.org:443 #us-res-01`}
                className="g-input font-mono-num text-[13px] leading-relaxed resize-y"
              />
            </label>
            <div className="text-[12px] text-[var(--text-secondary)]">
              支持 http、https、socks5、socks5h 协议，格式：<code className="font-mono-num">协议://[用户名:密码@]公网主机:端口</code>（服务端安全策略默认拦截内网/回环 IP）
            </div>
            <div className="grid grid-cols-1 sm:grid-cols-3 gap-3 pt-1">
              <div className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)] sm:col-span-2">
                <div className="flex flex-wrap items-center justify-between gap-2">
                  <label htmlFor="proxy-quick-expires">统一到期时间（可选，留空长期有效）</label>
                  <div className="inline-flex items-center gap-1">
                    {([30, 90, 365] as const).map((d) => (
                      <button
                        key={d}
                        type="button"
                        onClick={() => setQuickExpiresAt(addDaysToDatetimeLocal(quickExpiresAt, d))}
                        className="px-1.5 py-0.5 rounded text-[10px] bg-[var(--bg-surface-alt)] text-[var(--text-secondary)] hover:text-[var(--brand-primary)] cursor-pointer"
                      >
                        {d === 365 ? '+1年' : `+${d}天`}
                      </button>
                    ))}
                    {quickExpiresAt && (
                      <button
                        type="button"
                        onClick={() => setQuickExpiresAt('')}
                        className="px-1.5 py-0.5 rounded text-[10px] text-[var(--text-tertiary)] hover:text-[var(--sem-red)] cursor-pointer"
                      >
                        清空
                      </button>
                    )}
                  </div>
                </div>
                <input
                  id="proxy-quick-expires"
                  type="datetime-local"
                  value={quickExpiresAt}
                  onChange={(e) => setQuickExpiresAt(e.target.value)}
                  className="g-input text-[13px] font-mono-num"
                />
              </div>
              <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
                提前预警天数（1–90）
                <input
                  type="number"
                  min="1"
                  max="90"
                  value={quickWarnDays}
                  onChange={(e) => setQuickWarnDays(e.target.value)}
                  className="g-input text-[13px] font-mono-num"
                />
              </label>
            </div>
            {parsedQuick.warnings.length > 0 && (
              <div className="rounded-xl bg-[var(--sem-amber-bg)] text-[var(--sem-amber)] px-3.5 py-2 text-[12px] flex flex-col gap-0.5">
                {parsedQuick.warnings.slice(0, 3).map((w) => (
                  <div key={w.line}>第 {w.line} 行提示：{w.reason}</div>
                ))}
              </div>
            )}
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
                onClick={closeProxyCreateModal}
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
          <form
            id="proxy-add-panel-standard"
            role="tabpanel"
            aria-labelledby="proxy-add-tab-standard"
            onSubmit={createProxy}
            className="flex flex-col gap-3"
          >
            <div className="grid grid-cols-1 sm:grid-cols-2 gap-3">
              <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
                代理别名
                <input required maxLength={100} value={pName} onChange={(e) => setPName(e.target.value)} placeholder="如 jp-static-01" className="g-input text-[13px]" />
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
                公网 Host / IP
                <input required value={pHost} onChange={(e) => setPHost(e.target.value)} placeholder="jp-proxy.example.com" className="g-input text-[13px] font-mono-num" />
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
              <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
                绑定账号密度上限（默认 5，超过自动预警）
                <input type="number" min="1" max="100" value={pMaxAccounts} onChange={(e) => setPMaxAccounts(e.target.value)} className="g-input text-[13px] font-mono-num" />
              </label>
              <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
                提前预警天数（默认 7，1–90）
                <input type="number" min="1" max="90" value={pWarnDays} onChange={(e) => setPWarnDays(e.target.value)} className="g-input text-[13px] font-mono-num" />
              </label>
              <div className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)] sm:col-span-2">
                <div className="flex flex-wrap items-center justify-between gap-2">
                  <label htmlFor="proxy-std-expires">到期时间（可选，留空长期有效）</label>
                  <div className="inline-flex items-center gap-1">
                    {([30, 90, 365] as const).map((d) => (
                      <button
                        key={d}
                        type="button"
                        onClick={() => setPExpiresAt(addDaysToDatetimeLocal(pExpiresAt, d))}
                        className="px-1.5 py-0.5 rounded text-[10px] bg-[var(--bg-surface-alt)] text-[var(--text-secondary)] hover:text-[var(--brand-primary)] cursor-pointer"
                      >
                        {d === 365 ? '+1年' : `+${d}天`}
                      </button>
                    ))}
                    {pExpiresAt && (
                      <button
                        type="button"
                        onClick={() => setPExpiresAt('')}
                        className="px-1.5 py-0.5 rounded text-[10px] text-[var(--text-tertiary)] hover:text-[var(--sem-red)] cursor-pointer"
                      >
                        清空
                      </button>
                    )}
                  </div>
                </div>
                <input
                  id="proxy-std-expires"
                  type="datetime-local"
                  value={pExpiresAt}
                  onChange={(e) => setPExpiresAt(e.target.value)}
                  className="g-input text-[13px] font-mono-num"
                />
              </div>
            </div>
            <div className="flex items-center justify-end gap-2 pt-2">
              <button type="button" disabled={creatingProxy} onClick={closeProxyCreateModal} className="g-btn-outline px-4 py-2 text-[13px] cursor-pointer">
                取消
              </button>
              <button type="submit" disabled={creatingProxy} className="g-btn-primary px-5 py-2 text-[13px] cursor-pointer disabled:opacity-50">
                {creatingProxy ? '添加中…' : '添加出口代理'}
              </button>
            </div>
          </form>
        )}
      </ModalDialog>

      <ModalDialog
        open={Boolean(editProxy)}
        onClose={closeEditProxyModal}
        title={`编辑代理 — ${editProxy?.name ?? ''}`}
        ariaLabel="编辑出口代理"
        maxWidth="max-w-lg"
        busy={eSaving}
        onSubmit={handleUpdateProxy}
        footer={
          <>
            <button type="button" disabled={eSaving} onClick={closeEditProxyModal} className="g-btn-outline px-4 py-2 text-[13px] cursor-pointer">
              取消
            </button>
            <button type="submit" disabled={eSaving} className="g-btn-primary px-5 py-2 text-[13px] cursor-pointer disabled:opacity-50">
              {eSaving ? '保存中…' : '保存修改'}
            </button>
          </>
        }
      >
        <div className="grid grid-cols-1 sm:grid-cols-2 gap-3">
          <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
            代理名称
            <input required maxLength={100} value={eName} onChange={(e) => setEName(e.target.value)} className="g-input text-[13px]" />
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
            公网 Host / IP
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
            <input
              type="password"
              autoComplete="new-password"
              disabled={eClearPass}
              value={ePass}
              onChange={(e) => setEPass(e.target.value)}
              placeholder={eClearPass ? '保存时将清空原密码' : '留空不修改'}
              className="g-input text-[13px] disabled:opacity-50"
            />
          </label>
          <div className="sm:col-span-2 flex items-center justify-between gap-2 text-[12px] text-[var(--text-secondary)]">
            <span>清空当前保存的代理鉴权密码</span>
            <Switch
              checked={eClearPass}
              onChange={(v) => {
                setEClearPass(v);
                if (v) setEPass('');
              }}
              ariaLabel="清空当前保存的代理密码"
            />
          </div>
          <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
            故障容灾模式
            <select
              value={eFallbackMode}
              onChange={(e) => setEFallbackMode(e.target.value as 'none' | 'proxy' | 'direct')}
              className="g-input text-[13px]"
            >
              <option value="none">不回退（推荐，保护账号出口一致）</option>
              <option value="proxy">切换至备用代理</option>
              <option value="direct">回退直连（谨慎开启）</option>
            </select>
          </label>
          <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
            绑定账号密度上限（1–100）
            <input required type="number" min="1" max="100" value={eMaxAccounts} onChange={(e) => setEMaxAccounts(e.target.value)} className="g-input text-[13px] font-mono-num" />
          </label>
          <div className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)] sm:col-span-2">
            <div className="flex flex-wrap items-center justify-between gap-2">
              <label htmlFor="proxy-edit-expires">到期时间（可选，留空为长期有效）</label>
              <div className="inline-flex items-center gap-1">
                {([30, 90, 365] as const).map((d) => (
                  <button
                    key={d}
                    type="button"
                    onClick={() => setEExpiresAt(addDaysToDatetimeLocal(eExpiresAt, d))}
                    className="px-1.5 py-0.5 rounded text-[10px] bg-[var(--bg-surface-alt)] text-[var(--text-secondary)] hover:text-[var(--brand-primary)] cursor-pointer"
                  >
                    {d === 365 ? '+1年' : `+${d}天`}
                  </button>
                ))}
                {eExpiresAt && (
                  <button
                    type="button"
                    onClick={() => setEExpiresAt('')}
                    className="px-1.5 py-0.5 rounded text-[10px] text-[var(--text-tertiary)] hover:text-[var(--sem-red)] cursor-pointer"
                  >
                    清空
                  </button>
                )}
              </div>
            </div>
            <input
              id="proxy-edit-expires"
              type="datetime-local"
              value={eExpiresAt}
              onChange={(e) => setEExpiresAt(e.target.value)}
              className="g-input text-[13px] font-mono-num"
            />
          </div>
          <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)] sm:col-span-2">
            到期提前预警天数（1–90，默认 7 天）
            <input
              required
              type="number"
              min="1"
              max="90"
              value={eWarnDays}
              onChange={(e) => setEWarnDays(e.target.value)}
              className="g-input text-[13px] font-mono-num"
            />
          </label>
          {eFallbackMode === 'proxy' && (
            <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)] sm:col-span-2">
              备用代理
              <select
                required
                value={eBackupProxyId}
                onChange={(e) => setEBackupProxyId(e.target.value)}
                className="g-input text-[13px]"
              >
                <option value="">请选择备用代理…</option>
                {Boolean(eBackupProxyId) &&
                  !backupProxyOptions.some((p) => String(p.id) === eBackupProxyId) && (
                    <option value={eBackupProxyId}>
                      #{eBackupProxyId}（已停用或已删除）
                    </option>
                  )}
                {backupProxyOptions.map((p) => (
                  <option key={p.id} value={p.id}>
                    {p.name} ({p.protocol}://{p.host}:{p.port})
                  </option>
                ))}
              </select>
            </label>
          )}
        </div>
      </ModalDialog>

      {confirmDialogEl}
    </div>
  );
}
