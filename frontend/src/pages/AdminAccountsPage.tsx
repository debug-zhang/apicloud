import { useEffect, useMemo, useRef, useState, type FormEvent } from 'react';
import { useQuery, useQueryClient } from '@tanstack/react-query';
import {
  Check,
  Copy,
  ExternalLink,
  KeyRound,
  Pencil,
  RefreshCw,
  RotateCcw,
  Search,
  ShieldAlert,
  SlidersHorizontal,
  Trash2,
  X,
} from 'lucide-react';
import { ApiError, apiFetch, getStoredToken } from '../api/client';
import { AccountStatusBadge } from '../components/AccountStatusBadge';
import { ConfirmDialog } from '../components/ConfirmDialog';
import { EmptyState } from '../components/EmptyState';
import { ModalDialog } from '../components/ModalDialog';
import { TableRowsSkeleton } from '../components/PageSkeleton';
import { RelativeTime } from '../components/RelativeTime';
import { Switch } from '../components/Switch';
import { useToast } from '../components/ToastProvider';
import type { AccountItem, GroupItem, ProxyItem } from '../types';
import { copyToClipboard, formatMultiplier, sortAccountsByHealth } from '../utils/format';
import { META_STALE_TIME } from '../utils/prefetch';

export interface ParsedOAuthCallback {
  code: string;
  error: string | null;
  stateMismatch: boolean;
}

/**
 * Strictly parses an OAuth callback URL or raw authorization code (R2-100, R2-161).
 * - Handles uppercase protocols (HTTP://) and scheme-less localhost:1455/auth/callback?...
 * - Explicitly detects ?error=... callbacks so denied responses are never treated as valid codes
 * - Verifies state parameter against expectedState when present
 */
export function parseOAuthCallback(raw: string, expectedState?: string): ParsedOAuthCallback {
  const trimmed = raw.trim();
  if (!trimmed) {
    return { code: '', error: null, stateMismatch: false };
  }
  const PROTOCOL_ERROR = '回调链接仅支持 http 或 https 协议';
  if (trimmed.startsWith('//')) {
    return { code: '', error: PROTOCOL_ERROR, stateMismatch: false };
  }
  const isLoopbackWithoutScheme = /^(?:localhost|127\.0\.0\.1|\[::1\])(?::\d+)?(?:\/|\?)/i.test(trimmed);
  if (
    !isLoopbackWithoutScheme &&
    /^[a-zA-Z][a-zA-Z0-9+.-]*:/.test(trimmed) &&
    !/^https?:\/\//i.test(trimmed)
  ) {
    return { code: '', error: PROTOCOL_ERROR, stateMismatch: false };
  }
  const isRelativePath = trimmed.startsWith('/');
  const looksLikeUrlOrQuery =
    /^https?:\/\//i.test(trimmed) ||
    isLoopbackWithoutScheme ||
    isRelativePath ||
    trimmed.includes('code=') ||
    trimmed.includes('error=');

  if (looksLikeUrlOrQuery) {
    try {
      let normalized = trimmed;
      if (isLoopbackWithoutScheme) {
        normalized = `http://${normalized}`;
      } else if (isRelativePath) {
        normalized = `http://localhost${normalized}`;
      } else if (!/^https?:\/\//i.test(normalized)) {
        const qIdx = normalized.indexOf('?');
        const query = qIdx >= 0 ? normalized.slice(qIdx + 1) : normalized;
        normalized = `https://localhost/?${query}`;
      }
      const url = new URL(normalized);
      if (url.protocol !== 'http:' && url.protocol !== 'https:') {
        return { code: '', error: PROTOCOL_ERROR, stateMismatch: false };
      }
      const oauthErr = url.searchParams.get('error');
      const oauthErrDesc = url.searchParams.get('error_description');
      if (oauthErr) {
        return {
          code: '',
          error: oauthErrDesc ? `${oauthErr}: ${oauthErrDesc}` : oauthErr,
          stateMismatch: false,
        };
      }
      const cbState = url.searchParams.get('state');
      if (expectedState && cbState && cbState !== expectedState) {
        return {
          code: '',
          error: '回调链接中的 state 与当前授权会话不匹配，请使用本次生成的链接重试',
          stateMismatch: true,
        };
      }
      const code = url.searchParams.get('code')?.trim() ?? '';
      if (!code) {
        return {
          code: '',
          error: '回调链接中未包含有效的 code 参数',
          stateMismatch: false,
        };
      }
      return { code, error: null, stateMismatch: false };
    } catch {
      return {
        code: '',
        error: '无法解析回调链接格式，请粘贴完整回调 URL 或纯 code 值',
        stateMismatch: false,
      };
    }
  }

  // Raw authorization code fallback (reject whitespace or obvious URL fragments)
  if (/\s/.test(trimmed)) {
    return {
      code: '',
      error: '授权码不能包含空白字符，请检查粘贴内容',
      stateMismatch: false,
    };
  }
  return { code: trimmed, error: null, stateMismatch: false };
}

function isSafeHttpsUrl(raw: string): boolean {
  try {
    const u = new URL(raw);
    return u.protocol === 'https:';
  } catch {
    return false;
  }
}

function formatThresholdTag(override: number | null | undefined, effective: number | undefined): string {
  const val = override !== undefined && override !== null ? override : effective;
  if (val === undefined || val === null || val <= 0) return '不暂停';
  return `≥${Number(val.toFixed(1))}%`;
}

type StatusFilter = 'all' | 'active' | 'quota_paused' | 'cooling' | 'error' | 'disabled';

function matchesStatusFilter(acc: AccountItem, filter: StatusFilter): boolean {
  if (filter === 'all') return true;
  if (filter === 'active') return acc.runtime_status === 'active';
  if (filter === 'quota_paused') return acc.runtime_status === 'quota_paused';
  if (filter === 'error') return acc.runtime_status === 'error';
  if (filter === 'cooling') {
    return ['rate_limited', 'overloaded', 'temp_unschedulable'].includes(acc.runtime_status);
  }
  if (filter === 'disabled') {
    return (
      ['disabled', 'paused', 'schedulable_off', 'inactive_or_expired'].includes(acc.runtime_status) ||
      acc.status !== 'active' ||
      !acc.schedulable
    );
  }
  return true;
}

export function AdminAccountsPage({
  onGoSettings,
}: {
  onGoSettings?: () => void;
}) {
  const qc = useQueryClient();
  const toast = useToast();
  const hasToken = Boolean(getStoredToken());

  // OAuth onboarding state
  const [priority, setPriority] = useState('2');
  const [concurrency, setConcurrency] = useState('3');
  const [proxyId, setProxyId] = useState('');
  const [groupId, setGroupId] = useState('');
  const [oauthModal, setOauthModal] = useState<{ url: string; state: string } | null>(null);
  const [oauthCode, setOauthCode] = useState('');
  const [oauthName, setOauthName] = useState('');
  const [startingOAuth, setStartingOAuth] = useState(false);
  const startingOAuthRef = useRef(false);
  const [oauthBusy, setOauthBusy] = useState(false);
  const oauthBusyRef = useRef(false);
  const [copiedAuthUrl, setCopiedAuthUrl] = useState(false);
  const copyTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);

  // Search & filter state
  const [searchQuery, setSearchQuery] = useState('');
  const [statusFilter, setStatusFilter] = useState<StatusFilter>('all');
  const [groupFilter, setGroupFilter] = useState('');
  const [refreshAllBusy, setRefreshAllBusy] = useState(false);
  const refreshAllBusyRef = useRef(false);
  const [refreshingIds, setRefreshingIds] = useState<number[]>([]);
  const refreshingIdsRef = useRef<Set<number>>(new Set());
  const [togglingCodexIds, setTogglingCodexIds] = useState<number[]>([]);
  const togglingCodexIdsRef = useRef<Set<number>>(new Set());
  const refreshAbortRef = useRef<AbortController | null>(null);

  // Edit account modal state
  const [editAcc, setEditAcc] = useState<AccountItem | null>(null);
  const [editName, setEditName] = useState('');
  const [editStatus, setEditStatus] = useState<'active' | 'disabled'>('active');
  const [editSchedulable, setEditSchedulable] = useState(true);
  const [editCodexOnly, setEditCodexOnly] = useState(false);
  const [editPriority, setEditPriority] = useState('2');
  const [editConcurrency, setEditConcurrency] = useState('6');
  const [editRateMultiplier, setEditRateMultiplier] = useState('1');
  const [editGroupIds, setEditGroupIds] = useState<number[]>([]);
  const [editPause5h, setEditPause5h] = useState('');
  const [editPause7d, setEditPause7d] = useState('');
  const [editFingerprintMode, setEditFingerprintMode] = useState('');
  const [editBusy, setEditBusy] = useState(false);
  const editBusyRef = useRef(false);

  // Confirm dialog state
  const [confirmState, setConfirmState] = useState<{
    title: string;
    description: string;
    confirmLabel: string;
    danger?: boolean;
    onConfirm: () => Promise<void>;
  } | null>(null);
  const [confirmBusy, setConfirmBusy] = useState(false);
  const confirmBusyRef = useRef(false);

  useEffect(() => {
    return () => {
      if (copyTimerRef.current) clearTimeout(copyTimerRef.current);
      refreshAbortRef.current?.abort();
    };
  }, []);

  const invalidateAccountDependents = () => {
    void qc.invalidateQueries({ queryKey: ['admin-accounts'] });
    void qc.invalidateQueries({ queryKey: ['admin-groups'] });
    void qc.invalidateQueries({ queryKey: ['admin-proxies'] });
    void qc.invalidateQueries({ queryKey: ['admin-overview'] });
  };

  const {
    data: rawAccounts = [],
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
  const accounts = useMemo(() => sortAccountsByHealth(rawAccounts), [rawAccounts]);

  const { data: groups = [], isLoading: groupsLoading } = useQuery<GroupItem[]>({
    queryKey: ['admin-groups'],
    queryFn: async ({ signal }) =>
      (await apiFetch<{ groups: GroupItem[] }>('/api/v1/admin/groups', { signal })).groups ?? [],
    enabled: hasToken,
    staleTime: META_STALE_TIME,
  });

  const { data: proxies = [], isLoading: proxiesLoading } = useQuery<ProxyItem[]>({
    queryKey: ['admin-proxies'],
    queryFn: async ({ signal }) =>
      (await apiFetch<{ proxies: ProxyItem[] }>('/api/v1/admin/proxies', { signal })).proxies ?? [],
    enabled: hasToken,
    staleTime: META_STALE_TIME,
  });

  // Reset stale groupId / proxyId in OAuth creation form when backing lists shrink (FE-07)
  useEffect(() => {
    if (!groupsLoading && groupId && !groups.some((g) => String(g.id) === groupId)) {
      setGroupId('');
    }
  }, [groupId, groups, groupsLoading]);

  useEffect(() => {
    if (!proxiesLoading && proxyId && !proxies.some((p) => String(p.id) === proxyId)) {
      setProxyId('');
    }
  }, [proxies, proxiesLoading, proxyId]);

  const groupNameMap = useMemo(() => {
    const m = new Map<number, string>();
    for (const g of groups) m.set(g.id, g.name);
    return m;
  }, [groups]);

  const filteredAccounts = useMemo(() => {
    const q = searchQuery.trim().toLowerCase();
    const gid = groupFilter ? Number(groupFilter) : null;
    return accounts.filter((a) => {
      if (!matchesStatusFilter(a, statusFilter)) return false;
      if (gid && !(a.group_ids ?? []).includes(gid)) return false;
      if (!q) return true;
      const haystack = [
        a.name,
        a.email ?? '',
        a.plan_type ?? '',
        a.auth_type,
        a.proxy_name ?? '',
        a.runtime_reason ?? '',
        a.error_message ?? '',
      ]
        .join(' ')
        .toLowerCase();
      return haystack.includes(q);
    });
  }, [accounts, searchQuery, statusFilter, groupFilter]);

  const parsedCallback = useMemo(
    () => parseOAuthCallback(oauthCode, oauthModal?.state),
    [oauthCode, oauthModal?.state],
  );

  const closeOAuthModal = () => {
    setOauthModal(null);
    setOauthCode('');
    setOauthName('');
    setCopiedAuthUrl(false);
    if (copyTimerRef.current) {
      clearTimeout(copyTimerRef.current);
      copyTimerRef.current = null;
    }
  };

  const openEditModal = (a: AccountItem) => {
    setEditAcc(a);
    setEditName(a.name);
    setEditStatus(a.status === 'active' ? 'active' : 'disabled');
    setEditSchedulable(a.schedulable);
    setEditCodexOnly(Boolean(a.codex_cli_only));
    setEditPriority(String(a.priority));
    setEditConcurrency(String(a.concurrency));
    const multNum = Number(a.rate_multiplier);
    setEditRateMultiplier(Number.isFinite(multNum) ? String(multNum) : '1');
    setEditGroupIds(a.group_ids ?? []);
    setEditPause5h(a.auto_pause_5h_threshold != null ? String(a.auto_pause_5h_threshold) : '');
    setEditPause7d(a.auto_pause_7d_threshold != null ? String(a.auto_pause_7d_threshold) : '');
    setEditFingerprintMode(a.codex_fingerprint_mode ?? '');
  };

  const toggleEditGroup = (gid: number) => {
    setEditGroupIds((prev) => (prev.includes(gid) ? prev.filter((id) => id !== gid) : [...prev, gid]));
  };

  const saveAccountEdit = async (e: FormEvent) => {
    e.preventDefault();
    if (!editAcc || editBusyRef.current) return;
    const trimmedName = editName.trim();
    if (!trimmedName) {
      toast.error(new Error('账号名称不能为空'));
      return;
    }
    const prioNum = Number(editPriority.trim());
    if (!Number.isInteger(prioNum) || prioNum < 1 || prioNum > 100) {
      toast.error(new Error('优先级需为 1 至 100 之间的整数'));
      return;
    }
    const concNum = Number(editConcurrency.trim());
    if (!Number.isInteger(concNum) || concNum < 1 || concNum > 500) {
      toast.error(new Error('并发上限需为 1 至 500 之间的整数'));
      return;
    }
    const multNum = Number(editRateMultiplier.trim());
    if (!Number.isFinite(multNum) || multNum < 0.0001 || multNum > 1000) {
      toast.error(new Error('计费倍率需在 0.0001 至 1000 之间'));
      return;
    }
    const parsed5h = editPause5h.trim() === '' ? null : Number(editPause5h);
    const parsed7d = editPause7d.trim() === '' ? null : Number(editPause7d);
    if (parsed5h !== null && (!Number.isFinite(parsed5h) || parsed5h < 0 || parsed5h > 100)) {
      toast.error(new Error('5h 配额暂停阈值需在 0–100 之间（0 = 不暂停，留空 = 继承全局默认）'));
      return;
    }
    if (parsed7d !== null && (!Number.isFinite(parsed7d) || parsed7d < 0 || parsed7d > 100)) {
      toast.error(new Error('7d 配额暂停阈值需在 0–100 之间（0 = 不暂停，留空 = 继承全局默认）'));
      return;
    }

    editBusyRef.current = true;
    setEditBusy(true);
    try {
      const payload: Record<string, unknown> = {
        name: trimmedName,
        status: editStatus,
        schedulable: editSchedulable,
        priority: prioNum,
        concurrency: concNum,
        rate_multiplier: editRateMultiplier.trim() || '1',
        group_ids: editGroupIds,
        auto_pause_5h_threshold: parsed5h,
        auto_pause_7d_threshold: parsed7d,
        codex_fingerprint_mode: editFingerprintMode === '' ? null : editFingerprintMode,
      };
      if (['oauth', 'codex_pat', 'setup_token'].includes(editAcc.auth_type)) {
        payload.codex_cli_only = editCodexOnly;
      }
      await apiFetch(`/api/v1/admin/accounts/${editAcc.id}`, {
        method: 'PUT',
        body: JSON.stringify(payload),
      });
      setEditAcc(null);
      invalidateAccountDependents();
      toast.success(`已保存账号「${trimmedName}」配置`);
    } catch (ex) {
      toast.error(ex, '更新账号配置失败');
    } finally {
      editBusyRef.current = false;
      setEditBusy(false);
    }
  };

  const toggleCodexOnly = async (a: AccountItem, next: boolean) => {
    if (togglingCodexIdsRef.current.has(a.id)) return;
    togglingCodexIdsRef.current.add(a.id);
    setTogglingCodexIds(Array.from(togglingCodexIdsRef.current));
    try {
      await apiFetch(`/api/v1/admin/accounts/${a.id}`, {
        method: 'PUT',
        body: JSON.stringify({ codex_cli_only: next }),
      });
      invalidateAccountDependents();
      toast.success(`账号「${a.name}」已${next ? '开启' : '关闭'}「仅允许 Codex 官方客户端」`);
    } catch (ex) {
      toast.error(ex, '更新客户端开关失败');
    } finally {
      togglingCodexIdsRef.current.delete(a.id);
      setTogglingCodexIds(Array.from(togglingCodexIdsRef.current));
    }
  };

  const refreshSingleQuota = async (a: AccountItem) => {
    if (refreshingIdsRef.current.has(a.id)) return;
    refreshingIdsRef.current.add(a.id);
    setRefreshingIds(Array.from(refreshingIdsRef.current));
    try {
      await apiFetch(`/api/v1/admin/accounts/${a.id}/quota/refresh`, { method: 'POST' });
      void qc.invalidateQueries({ queryKey: ['admin-accounts'] });
      toast.success(`已刷新账号「${a.name}」配额快照`);
    } catch (ex) {
      toast.error(ex, '刷新配额失败');
    } finally {
      refreshingIdsRef.current.delete(a.id);
      setRefreshingIds(Array.from(refreshingIdsRef.current));
    }
  };

  const refreshAllQuotas = async () => {
    if (refreshAllBusyRef.current) return;
    const targets = filteredAccounts.filter((a) => ['oauth', 'codex_pat', 'setup_token'].includes(a.auth_type));
    if (targets.length === 0) {
      toast.toast('当前列表中没有可刷新配额的 OAuth 账号', 'info');
      return;
    }
    refreshAllBusyRef.current = true;
    refreshAbortRef.current?.abort();
    const ctrl = new AbortController();
    refreshAbortRef.current = ctrl;
    setRefreshAllBusy(true);
    let okCount = 0;
    let failCount = 0;
    let rateLimited = false;
    try {
      const queue = [...targets];
      const workers = Math.min(2, queue.length);
      await Promise.all(
        Array.from({ length: workers }, async () => {
          while (queue.length > 0 && !ctrl.signal.aborted) {
            const acc = queue.shift();
            if (!acc) break;
            if (refreshingIdsRef.current.has(acc.id)) continue;
            refreshingIdsRef.current.add(acc.id);
            setRefreshingIds(Array.from(refreshingIdsRef.current));
            try {
              await apiFetch(`/api/v1/admin/accounts/${acc.id}/quota/refresh`, {
                method: 'POST',
                signal: ctrl.signal,
              });
              okCount += 1;
            } catch (ex) {
              if (ctrl.signal.aborted) break;
              if (ex instanceof ApiError && ex.status === 429) {
                rateLimited = true;
                ctrl.abort();
                const retryHint = ex.retryAfterSec
                  ? `（约 ${ex.retryAfterSec} 秒后可重试）`
                  : '';
                toast.error(
                  new Error(`触发配额刷新频率限制 (429)${retryHint}，已暂停后续批量刷新`),
                );
                break;
              }
              failCount += 1;
            } finally {
              refreshingIdsRef.current.delete(acc.id);
              setRefreshingIds(Array.from(refreshingIdsRef.current));
            }
          }
        }),
      );
      void qc.invalidateQueries({ queryKey: ['admin-accounts'] });
      if (!ctrl.signal.aborted && !rateLimited) {
        if (failCount === 0) {
          toast.success(`已刷新 ${okCount} 个账号的配额快照`);
        } else {
          toast.toast(`配额刷新完成：成功 ${okCount} 个，失败 ${failCount} 个`, 'info');
        }
      }
    } finally {
      if (refreshAbortRef.current === ctrl) {
        refreshAllBusyRef.current = false;
        setRefreshAllBusy(false);
        refreshAbortRef.current = null;
      }
    }
  };

  const startOAuth = async () => {
    if (startingOAuthRef.current) return;
    startingOAuthRef.current = true;
    setStartingOAuth(true);
    try {
      const res = await apiFetch<{ auth_url: string; state: string }>('/api/v1/admin/openai/oauth/url', {
        method: 'POST',
        body: JSON.stringify({}),
      });
      setOauthModal({ url: res.auth_url, state: res.state });
      setOauthCode('');
      setOauthName('');
      setCopiedAuthUrl(false);
    } catch (ex) {
      toast.error(ex, '生成 OAuth 授权链接失败');
    } finally {
      startingOAuthRef.current = false;
      setStartingOAuth(false);
    }
  };

  const copyAuthUrl = async () => {
    if (!oauthModal) return;
    const ok = await copyToClipboard(oauthModal.url);
    if (!ok) {
      toast.error(new Error('复制失败，请手动选中链接复制'));
      return;
    }
    setCopiedAuthUrl(true);
    toast.success('已复制授权链接，可直接分享给账号持有人');
    if (copyTimerRef.current) clearTimeout(copyTimerRef.current);
    copyTimerRef.current = setTimeout(() => setCopiedAuthUrl(false), 2000);
  };

  const completeOAuth = async (e: FormEvent) => {
    e.preventDefault();
    if (!oauthModal || oauthBusyRef.current) return;
    const parsed = parseOAuthCallback(oauthCode, oauthModal.state);
    if (parsed.error || !parsed.code) {
      toast.error(new Error(parsed.error || '请粘贴有效的授权回调链接或 Code'));
      return;
    }
    const prioNum = Number(priority.trim());
    const concNum = Number(concurrency.trim());
    if (!Number.isInteger(prioNum) || prioNum < 1 || prioNum > 100) {
      toast.error(new Error('优先级需为 1 至 100 之间的整数'));
      return;
    }
    if (!Number.isInteger(concNum) || concNum < 1 || concNum > 500) {
      toast.error(new Error('并发上限需为 1 至 500 之间的整数'));
      return;
    }
    oauthBusyRef.current = true;
    setOauthBusy(true);
    try {
      const gid = groupId ? Number(groupId) : groups[0]?.id;
      await apiFetch('/api/v1/admin/openai/oauth/exchange', {
        method: 'POST',
        body: JSON.stringify({
          name: oauthName.trim() || 'Codex OAuth Account',
          state: oauthModal.state,
          code: parsed.code,
          proxy_id: proxyId ? Number(proxyId) : null,
          priority: prioNum,
          concurrency: concNum,
          group_ids: gid ? [gid] : [],
        }),
      });
      closeOAuthModal();
      invalidateAccountDependents();
      toast.success('OpenAI OAuth 账号授权接入成功');
    } catch (ex) {
      toast.error(ex, 'OAuth 换取 Token 失败');
    } finally {
      oauthBusyRef.current = false;
      setOauthBusy(false);
    }
  };

  const changeProxyWithLock = (acc: AccountItem, nextProxyVal: string) => {
    const nextProxyId = nextProxyVal ? Number(nextProxyVal) : null;
    if (nextProxyId === acc.proxy_id) return;
    setConfirmState({
      title: '安全确认：变更出口代理',
      description: `修改 OpenAI 账号「${acc.name}」的出口代理 IP 可能触发上游 401 或风控封禁，且会立即驱逐旧连接池。确认继续变更代理吗？`,
      confirmLabel: '确认变更',
      danger: true,
      onConfirm: async () => {
        await apiFetch(`/api/v1/admin/accounts/${acc.id}`, {
          method: 'PUT',
          body: JSON.stringify({ proxy_id: nextProxyId, confirm_proxy_change: true }),
        });
        invalidateAccountDependents();
        toast.success(`已更新账号「${acc.name}」的出口代理`);
      },
    });
  };

  const hasActiveFilters = Boolean(searchQuery.trim() || statusFilter !== 'all' || groupFilter);
  const refreshableCount = filteredAccounts.filter((a) =>
    ['oauth', 'codex_pat', 'setup_token'].includes(a.auth_type),
  ).length;

  return (
    <div className="flex flex-col gap-5">
      <div className="flex flex-wrap lg:flex-nowrap items-center justify-between gap-3">
        <div className="flex-1 min-w-0">
          <h1 className="text-[22px] font-semibold tracking-tight">OpenAI 账号池管理</h1>
          <p
            title="统一 OAuth PKCE 接入，支持配额自动暂停线、指纹收敛、状态重置与代理防呆锁"
            className="text-[13px] text-[var(--text-secondary)] mt-0.5 truncate"
          >
            统一 OAuth PKCE 接入，支持配额自动暂停线、指纹收敛、状态重置与代理防呆锁
          </p>
        </div>
        <div className="flex flex-wrap items-center gap-2 shrink-0">
          {refreshAllBusy ? (
            <button
              key="stop-refresh"
              type="button"
              onClick={() => refreshAbortRef.current?.abort()}
              className="g-btn-outline px-3.5 py-2 text-[13px] inline-flex items-center gap-1.5 cursor-pointer"
            >
              <X className="w-4 h-4" /> 停止刷新
            </button>
          ) : (
            <button
              key="start-refresh"
              type="button"
              disabled={refreshableCount === 0}
              onClick={() => void refreshAllQuotas()}
              className="g-btn-outline px-3.5 py-2 text-[13px] inline-flex items-center gap-1.5 cursor-pointer disabled:opacity-50"
            >
              <RefreshCw className="w-4 h-4" />
              {hasActiveFilters ? `刷新筛选配额 (${refreshableCount})` : '刷新全部配额'}
            </button>
          )}
          <button
            type="button"
            disabled={startingOAuth}
            onClick={() => void startOAuth()}
            className="g-btn-primary px-4 py-2 text-[13px] inline-flex items-center gap-1.5 cursor-pointer disabled:opacity-50"
          >
            <ExternalLink className="w-4 h-4" /> {startingOAuth ? '生成链接中…' : 'OAuth PKCE 授权接入'}
          </button>
        </div>
      </div>

      {/* Search & Filter Toolbar */}
      <div className="g-card p-3.5 flex flex-wrap items-center gap-3">
        <div className="relative flex-1 min-w-[220px]">
          <Search className="w-4 h-4 text-[var(--text-tertiary)] absolute left-3 top-1/2 -translate-y-1/2 pointer-events-none" />
          <input
            value={searchQuery}
            onChange={(e) => setSearchQuery(e.target.value)}
            placeholder="搜索账号名称、邮箱、套餐、代理或异常原因…"
            className="g-input w-full pl-9 pr-8 py-1.5 text-[13px]"
          />
          {searchQuery && (
            <button
              type="button"
              aria-label="清空搜索"
              onClick={() => setSearchQuery('')}
              className="absolute right-2.5 top-1/2 -translate-y-1/2 text-[var(--text-tertiary)] hover:text-[var(--text-primary)] cursor-pointer"
            >
              <X className="w-3.5 h-3.5" />
            </button>
          )}
        </div>
        <select
          value={statusFilter}
          onChange={(e) => setStatusFilter(e.target.value as StatusFilter)}
          aria-label="按状态筛选"
          className="g-input py-1.5 px-3 text-[13px]"
        >
          <option value="all">全部状态</option>
          <option value="active">正常可用</option>
          <option value="quota_paused">配额暂停</option>
          <option value="cooling">限流 / 过载 / 冷却</option>
          <option value="error">鉴权或运行时异常</option>
          <option value="disabled">已停用 / 不可调度</option>
        </select>
        <select
          value={groupFilter}
          onChange={(e) => setGroupFilter(e.target.value)}
          aria-label="按路由分组筛选"
          className="g-input py-1.5 px-3 text-[13px]"
        >
          <option value="">全部路由分组</option>
          {Boolean(groupFilter) && !groups.some((g) => String(g.id) === groupFilter) && (
            <option value={groupFilter}>路由分组 #{groupFilter}（已删除/加载中）</option>
          )}
          {groups.map((g) => (
            <option key={g.id} value={g.id}>
              {g.name}
            </option>
          ))}
        </select>
        {hasActiveFilters && (
          <button
            type="button"
            onClick={() => {
              setSearchQuery('');
              setStatusFilter('all');
              setGroupFilter('');
            }}
            className="text-[12px] text-[var(--brand-primary)] hover:underline cursor-pointer px-1"
          >
            重置筛选
          </button>
        )}
        <div className="text-[12px] text-[var(--text-tertiary)] font-mono-num ml-auto">
          {filteredAccounts.length} / {accounts.length} 个账号
        </div>
      </div>

      <div className="g-card overflow-x-auto">
        <table aria-label="OpenAI 账号池列表" className="w-full text-left border-collapse text-[13px]">
          <thead>
            <tr className="border-b border-[var(--border-hairline)] text-[11px] uppercase tracking-wider text-[var(--text-tertiary)]">
              <th scope="col" className="py-2.5 px-4 font-medium">账号 / 套餐 / 分组</th>
              <th scope="col" className="py-2.5 px-4 font-medium">实时状态</th>
              <th scope="col" className="py-2.5 px-4 font-medium whitespace-nowrap">5h / 7d 配额水位与暂停线</th>
              <th scope="col" className="py-2.5 px-4 font-medium whitespace-nowrap">优先级 / 并发</th>
              <th scope="col" className="py-2.5 px-4 font-medium whitespace-nowrap">仅 Codex</th>
              <th scope="col" className="py-2.5 px-4 font-medium">出口代理（防呆锁）</th>
              <th scope="col" className="py-2.5 px-4 font-medium text-right">操作</th>
            </tr>
          </thead>
          <tbody className="divide-y divide-[var(--border-hairline)]">
            {accountsError ? (
              <tr>
                <td colSpan={7} className="py-10 text-center text-[var(--sem-red)]">
                  加载 OpenAI 账号池失败：{accountsErrObj instanceof Error ? accountsErrObj.message : '请重试'}{' '}
                  <button type="button" onClick={() => void refetchAccounts()} className="underline ml-2 cursor-pointer">
                    重试
                  </button>
                </td>
              </tr>
            ) : accountsLoading ? (
              <TableRowsSkeleton cols={7} rows={5} />
            ) : accounts.length === 0 ? (
              <tr>
                <td colSpan={7}>
                  <EmptyState
                    icon={<ExternalLink className="w-5 h-5" />}
                    title="账号池暂无 OpenAI OAuth 账号"
                    description="点击下方按钮发起 OAuth PKCE 授权，全程经 BoringSSL Firefox 指纹池换取 Token 并自动定时续期。"
                    action={
                      <button
                        type="button"
                        disabled={startingOAuth}
                        onClick={() => void startOAuth()}
                        className="g-btn-primary px-4 py-2 text-[13px] inline-flex items-center gap-1.5 cursor-pointer"
                      >
                        <ExternalLink className="w-4 h-4" /> OAuth PKCE 授权接入
                      </button>
                    }
                  />
                </td>
              </tr>
            ) : filteredAccounts.length === 0 ? (
              <tr>
                <td colSpan={7}>
                  <EmptyState
                    icon={<Search className="w-5 h-5" />}
                    title="未找到匹配的账号"
                    description="请调整搜索关键词或状态/分组筛选条件。"
                    action={
                      <button
                        type="button"
                        onClick={() => {
                          setSearchQuery('');
                          setStatusFilter('all');
                          setGroupFilter('');
                        }}
                        className="g-btn-outline px-4 py-1.5 text-[13px] cursor-pointer"
                      >
                        清空筛选条件
                      </button>
                    }
                  />
                </td>
              </tr>
            ) : (
              filteredAccounts.map((a) => {
                const hasCustomThreshold =
                  a.auto_pause_5h_threshold != null || a.auto_pause_7d_threshold != null;
                const reasonText = a.runtime_reason || a.error_message;
                const rowRefreshing = refreshingIds.includes(a.id);
                return (
                  <tr key={a.id} className="hover:bg-[var(--bg-surface-hover)]">
                    <td className="py-3 px-4">
                      <div className="font-medium flex items-center gap-1.5">
                        <span>{a.name}</span>
                        {a.effective_fingerprint_mode && a.effective_fingerprint_mode !== 'off' && (
                          <span
                            className="px-1.5 py-0.5 rounded text-[10px] font-mono-num bg-[var(--brand-primary-subtle)] text-[var(--brand-primary)]"
                            title="该账号已启用独立随机种子设备指纹收敛"
                          >
                            FP:{a.effective_fingerprint_mode}
                          </span>
                        )}
                      </div>
                      <div className="text-[11px] font-mono-num text-[var(--text-tertiary)] mt-0.5">
                        {a.auth_type}
                        {a.plan_type ? ` · ${a.plan_type}` : ''}
                      </div>
                      {a.email && (
                        <div className="text-[11px] font-mono-num text-[var(--text-tertiary)] truncate max-w-[200px]" title={a.email}>
                          {a.email}
                        </div>
                      )}
                      {(a.group_ids ?? []).filter((gid) => groupNameMap.has(gid)).length > 0 && (
                        <div className="flex flex-wrap gap-1 mt-1">
                          {(a.group_ids ?? [])
                            .filter((gid) => groupNameMap.has(gid))
                            .map((gid) => (
                              <span
                                key={gid}
                                className="inline-flex items-center px-1.5 py-0.5 rounded-md text-[10px] bg-[var(--bg-surface-alt)] text-[var(--text-secondary)]"
                              >
                                {groupNameMap.get(gid)}
                              </span>
                            ))}
                        </div>
                      )}
                    </td>
                    <td className="py-3 px-4">
                      <AccountStatusBadge status={a.runtime_status} />
                      {reasonText && (
                        <div
                          className="text-[11px] text-[var(--text-tertiary)] mt-1 max-w-[200px] truncate"
                          title={reasonText}
                        >
                          {reasonText}
                        </div>
                      )}
                      {a.rate_limit_reset_at && (
                        <div className="text-[10px] text-[var(--sem-amber)] mt-0.5">
                          限流恢复：<RelativeTime iso={a.rate_limit_reset_at} />
                        </div>
                      )}
                      {a.expires_at && (
                        <div className="text-[10px] text-[var(--text-tertiary)] mt-0.5">
                          Token 过期：<RelativeTime iso={a.expires_at} />
                        </div>
                      )}
                    </td>
                    <td className="py-3 px-4 font-mono-num text-[12px]">
                      <div>
                        5h: {a.usage_5h_percent != null ? `${a.usage_5h_percent.toFixed(0)}%` : '—'} · 7d:{' '}
                        {a.usage_7d_percent != null ? `${a.usage_7d_percent.toFixed(0)}%` : '—'}
                      </div>
                      <div
                        className={`text-[11px] mt-0.5 whitespace-nowrap ${
                          hasCustomThreshold ? 'text-[var(--brand-primary)]' : 'text-[var(--text-tertiary)]'
                        }`}
                        title={hasCustomThreshold ? '已配置账号级配额暂停阈值' : '继承全局默认配额暂停阈值'}
                      >
                        暂停线: 5h {formatThresholdTag(a.auto_pause_5h_threshold, a.effective_pause_5h_threshold)} · 7d{' '}
                        {formatThresholdTag(a.auto_pause_7d_threshold, a.effective_pause_7d_threshold)}
                      </div>
                    </td>
                    <td className="py-3 px-4 font-mono-num text-[12px]">
                      <div className="flex items-center gap-1.5">
                        <span>
                          P{a.priority} · {a.concurrency_active}/{a.concurrency}
                        </span>
                        {a.effective_concurrency != null && a.effective_concurrency < a.concurrency && (
                          <span
                            className="px-1.5 py-0.5 rounded text-[10px] bg-[var(--sem-amber-bg)] text-[var(--sem-amber)]"
                            title="由于连续 503 或高报错率，调度器已自动临时下调该账号有效并发上限"
                          >
                            软降载→{a.effective_concurrency}
                          </span>
                        )}
                      </div>
                      {a.health_metrics && (a.health_metrics.samples > 0 || a.health_metrics.rpm_1m > 0) && (
                        <div className="text-[11px] text-[var(--text-tertiary)] mt-0.5 flex flex-wrap gap-1.5">
                          <span>{a.health_metrics.rpm_1m} RPM</span>
                          <span
                            className={
                              a.health_metrics.error_rate >= 0.25
                                ? 'text-[var(--sem-red)] font-medium'
                                : undefined
                            }
                          >
                            报错 {(a.health_metrics.error_rate * 100).toFixed(0)}%
                          </span>
                          {a.health_metrics.overload_count > 0 && (
                            <span className="text-[var(--sem-amber)]">
                              503×{a.health_metrics.overload_count}
                            </span>
                          )}
                        </div>
                      )}
                      {formatMultiplier(a.rate_multiplier) !== '1x' && (
                        <div className="text-[11px] text-[var(--text-tertiary)] mt-0.5">
                          倍率 {formatMultiplier(a.rate_multiplier)}
                        </div>
                      )}
                    </td>
                    <td className="py-3 px-4">
                      {['oauth', 'codex_pat', 'setup_token'].includes(a.auth_type) ? (
                        <Switch
                          checked={Boolean(a.codex_cli_only)}
                          disabled={togglingCodexIds.includes(a.id)}
                          ariaLabel={`仅允许 Codex 官方客户端 (${a.name})`}
                          onChange={(next) => {
                            void toggleCodexOnly(a, next);
                          }}
                        />
                      ) : (
                        <span className="text-[11px] text-[var(--text-tertiary)]">仅 OAuth 生效</span>
                      )}
                    </td>
                    <td className="py-3 px-4">
                      <select
                        aria-label={`账号 ${a.name} 出口代理`}
                        value={a.proxy_id ? String(a.proxy_id) : ''}
                        onChange={(e) => changeProxyWithLock(a, e.target.value)}
                        className="g-input py-1 px-2 text-[12px] min-w-[185px]"
                      >
                        <option value="">直连</option>
                        {a.proxy_id != null && !proxies.some((p) => p.id === a.proxy_id) && (
                          <option value={String(a.proxy_id)}>
                            {a.proxy_name
                              ? `${a.proxy_name}（已停用/加载中）`
                              : `#${a.proxy_id}（已停用/加载中）`}
                          </option>
                        )}
                        {proxies.map((p) => (
                          <option key={p.id} value={p.id}>
                            {p.name}
                          </option>
                        ))}
                      </select>
                    </td>
                    <td className="py-3 px-4 text-right whitespace-nowrap">
                      <div className="inline-flex items-center gap-0.5">
                        <button
                          type="button"
                          onClick={() => openEditModal(a)}
                          className="p-2 rounded-lg text-[var(--text-secondary)] hover:text-[var(--brand-primary)] hover:bg-[var(--bg-surface-alt)] cursor-pointer"
                          title="编辑账号与配额暂停阈值"
                          aria-label={`编辑账号 ${a.name}`}
                        >
                          <Pencil className="w-4 h-4" />
                        </button>
                        {['oauth', 'codex_pat', 'setup_token'].includes(a.auth_type) && (
                          <button
                            type="button"
                            disabled={rowRefreshing}
                            onClick={() => void refreshSingleQuota(a)}
                            className="p-2 rounded-lg text-[var(--text-secondary)] hover:text-[var(--brand-primary)] hover:bg-[var(--bg-surface-alt)] cursor-pointer disabled:opacity-50"
                            title="刷新 /wham/usage 配额"
                            aria-label={`刷新账号 ${a.name} 配额`}
                          >
                            <RefreshCw className={`w-4 h-4 ${rowRefreshing ? 'animate-spin' : ''}`} />
                          </button>
                        )}
                        <button
                          type="button"
                          onClick={() =>
                            setConfirmState({
                              title: '重置账号运行状态',
                              description: `确认重置账号「${a.name}」的运行状态？将清空报错记录、限流/过载冷却与临时不可调度标记，并恢复为正常可调度状态。`,
                              confirmLabel: '确认重置',
                              onConfirm: async () => {
                                const res = await apiFetch<{ reset: boolean; quota_paused?: boolean }>(
                                  `/api/v1/admin/accounts/${a.id}/reset-status`,
                                  { method: 'POST' },
                                );
                                invalidateAccountDependents();
                                if (res.quota_paused) {
                                  toast.toast(
                                    `已重置账号「${a.name}」的异常与冷却状态，但该账号当前仍处于配额自动暂停，待窗口重置后自动恢复`,
                                    'info',
                                  );
                                } else {
                                  toast.success(`已重置账号「${a.name}」运行状态`);
                                }
                              },
                            })
                          }
                          className="p-2 rounded-lg text-[var(--text-secondary)] hover:text-[var(--sem-green)] hover:bg-[var(--sem-green-bg)] cursor-pointer"
                          title="重置状态（清除异常/限流/冷却并恢复调度）"
                          aria-label={`重置账号 ${a.name} 状态`}
                        >
                          <RotateCcw className="w-4 h-4" />
                        </button>
                        <span className="w-px h-4 bg-[var(--border-hairline)] mx-1" aria-hidden />
                        <button
                          type="button"
                          aria-label={`删除账号 ${a.name}`}
                          onClick={() =>
                            setConfirmState({
                              title: '删除 OpenAI 账号',
                              description: `确认永久删除账号「${a.name}」？将立即停止调度并驱逐其连接池。`,
                              confirmLabel: '确认删除',
                              danger: true,
                              onConfirm: async () => {
                                await apiFetch(`/api/v1/admin/accounts/${a.id}`, { method: 'DELETE' });
                                invalidateAccountDependents();
                                toast.success(`已删除账号「${a.name}」`);
                              },
                            })
                          }
                          className="p-2 rounded-lg text-[var(--text-tertiary)] hover:text-[var(--sem-red)] hover:bg-[var(--sem-red-bg)] cursor-pointer"
                          title="删除账号"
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

      {/* Edit Account Modal */}
      <ModalDialog
        open={Boolean(editAcc)}
        onClose={() => setEditAcc(null)}
        title="编辑账号配置"
        icon={<SlidersHorizontal className="w-5 h-5 text-[var(--brand-primary)] shrink-0" />}
        ariaLabel="编辑 OpenAI 账号"
        maxWidth="max-w-xl"
        busy={editBusy}
        onSubmit={saveAccountEdit}
        footer={
          <>
            <button
              type="button"
              disabled={editBusy}
              onClick={() => setEditAcc(null)}
              className="g-btn-outline px-4 py-2 text-[13px] cursor-pointer"
            >
              取消
            </button>
            <button
              type="submit"
              disabled={editBusy}
              className="g-btn-primary px-5 py-2 text-[13px] cursor-pointer disabled:opacity-50"
            >
              {editBusy ? '保存中…' : '保存修改'}
            </button>
          </>
        }
      >
        {editAcc && (
          <>
            <div className="grid grid-cols-1 sm:grid-cols-2 gap-3">
              <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
                账号名称
                <input required maxLength={80} value={editName} onChange={(e) => setEditName(e.target.value)} className="g-input text-[13px]" />
              </label>
              <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
                账号状态
                <select
                  value={editStatus}
                  onChange={(e) => setEditStatus(e.target.value as 'active' | 'disabled')}
                  className="g-input text-[13px]"
                >
                  <option value="active">正常启用</option>
                  <option value="disabled">手动停用</option>
                </select>
              </label>
            </div>

            <div className="grid grid-cols-1 sm:grid-cols-3 gap-3">
              <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
                优先级（1 最高）
                <input type="number" min="1" max="100" value={editPriority} onChange={(e) => setEditPriority(e.target.value)} className="g-input text-[13px] font-mono-num" />
              </label>
              <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
                并发上限（1–500）
                <input type="number" min="1" max="500" value={editConcurrency} onChange={(e) => setEditConcurrency(e.target.value)} className="g-input text-[13px] font-mono-num" />
              </label>
              <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
                计费倍率
                <input type="number" step="any" min="0.0001" max="1000" value={editRateMultiplier} onChange={(e) => setEditRateMultiplier(e.target.value)} className="g-input text-[13px] font-mono-num" />
              </label>
            </div>

            {/* Quota auto-pause thresholds */}
            <div className="rounded-xl border border-[var(--border-hairline)] bg-[var(--bg-surface-alt)]/50 p-4 flex flex-col gap-3">
              <div className="flex items-center justify-between gap-2">
                <div className="text-[13px] font-semibold">配额自动暂停阈值（%）</div>
                {(editPause5h !== '' || editPause7d !== '') && (
                  <button
                    type="button"
                    onClick={() => {
                      setEditPause5h('');
                      setEditPause7d('');
                    }}
                    className="text-[11px] text-[var(--brand-primary)] hover:underline cursor-pointer"
                  >
                    恢复继承全局默认
                  </button>
                )}
              </div>
              <div className="grid grid-cols-1 sm:grid-cols-2 gap-3">
                <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
                  <span className="flex items-center justify-between gap-1">
                    <span>5h 窗口暂停线（%）</span>
                    <span className="text-[11px] font-mono-num text-[var(--text-tertiary)]">
                      全局默认: {formatThresholdTag(null, editAcc.default_pause_5h_threshold ?? editAcc.effective_pause_5h_threshold)}
                    </span>
                  </span>
                  <input
                    type="number"
                    min="0"
                    max="100"
                    step="any"
                    value={editPause5h}
                    onChange={(e) => setEditPause5h(e.target.value)}
                    placeholder="留空继承全局，0 不暂停"
                    className="g-input text-[13px] font-mono-num bg-[var(--bg-surface)]"
                  />
                </label>
                <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
                  <span className="flex items-center justify-between gap-1">
                    <span>7d 窗口暂停线（%）</span>
                    <span className="text-[11px] font-mono-num text-[var(--text-tertiary)]">
                      全局默认: {formatThresholdTag(null, editAcc.default_pause_7d_threshold ?? editAcc.effective_pause_7d_threshold)}
                    </span>
                  </span>
                  <input
                    type="number"
                    min="0"
                    max="100"
                    step="any"
                    value={editPause7d}
                    onChange={(e) => setEditPause7d(e.target.value)}
                    placeholder="留空继承全局，0 不暂停"
                    className="g-input text-[13px] font-mono-num bg-[var(--bg-surface)]"
                  />
                </label>
              </div>
              <p className="text-[11px] text-[var(--text-tertiary)] leading-relaxed">
                填 <code className="font-mono-num">0</code> 表示不触发该窗口自动暂停；留空表示继承{' '}
                {onGoSettings ? (
                  <button
                    type="button"
                    onClick={() => {
                      setEditAcc(null);
                      onGoSettings();
                    }}
                    className="text-[var(--brand-primary)] hover:underline font-medium cursor-pointer"
                  >
                    系统设置
                  </button>
                ) : (
                  <span>系统设置</span>
                )}{' '}
                中的全局默认阈值；例如设为 <code className="font-mono-num">95</code> 表示 7d 用量达到 95% 时自动暂停调度，配额重置后自动恢复。
              </p>
            </div>

            {/* Codex device/session fingerprint convergence */}
            {['oauth', 'codex_pat', 'setup_token'].includes(editAcc.auth_type) && (
              <div className="rounded-xl border border-[var(--border-hairline)] bg-[var(--bg-surface-alt)]/50 p-4 flex flex-col gap-2">
                <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
                  <span className="text-[13px] font-semibold text-[var(--text-primary)]">
                    设备指纹收敛策略（防多人共号风控）
                  </span>
                  <select
                    value={editFingerprintMode}
                    onChange={(e) => setEditFingerprintMode(e.target.value)}
                    className="g-input text-[13px] bg-[var(--bg-surface)] mt-1"
                  >
                    <option value="">
                      继承全局默认（全局：{editAcc.default_fingerprint_mode ?? editAcc.effective_fingerprint_mode ?? 'off'}）
                    </option>
                    <option value="off">关闭（off — 原样透传客户端指纹）</option>
                    <option value="device">仅收敛设备 ID（device — 1 台独立随机设备 + 多会话，推荐）</option>
                    <option value="session">收敛设备与会话（session — 1 设备 1 会话 + N 线程）</option>
                    <option value="full">完全收敛（full — 1 设备 1 会话 1 线程）</option>
                  </select>
                </label>
                <p className="text-[11px] text-[var(--text-tertiary)] leading-relaxed">
                  每个账号独立持久化随机 UUIDv4 种子（绝不依赖自增 ID，避免跨实例撞车），并在 HTTP / WebSocket / client_metadata 全通道保持身份一致。
                </p>
              </div>
            )}

            {/* Routing groups multi-select */}
            <div className="flex flex-col gap-1.5">
              <div className="text-[12px] text-[var(--text-secondary)]">绑定路由分组</div>
              <div className="flex flex-wrap gap-2">
                {groups.map((g) => {
                  const selected = editGroupIds.includes(g.id);
                  return (
                    <button
                      key={g.id}
                      type="button"
                      onClick={() => toggleEditGroup(g.id)}
                      className={`px-3 py-1 rounded-full text-[12px] border transition-colors cursor-pointer ${
                        selected
                          ? 'bg-[var(--brand-primary-subtle)] border-[var(--brand-primary)] text-[var(--brand-primary)] font-medium'
                          : 'border-[var(--border-hairline)] text-[var(--text-secondary)] hover:bg-[var(--bg-surface-hover)]'
                      }`}
                    >
                      {g.name}
                    </button>
                  );
                })}
                {groups.length === 0 && (
                  <span className="text-[12px] text-[var(--text-tertiary)]">暂无路由分组</span>
                )}
              </div>
            </div>

            {/* Switches */}
            <div className="flex flex-col gap-2.5 pt-1 border-t border-[var(--border-hairline)]">
              <div className="flex items-center justify-between gap-3">
                <div>
                  <div className="text-[13px] font-medium">允许参与调度</div>
                  <div className="text-[11px] text-[var(--text-tertiary)]">关闭后该账号保留在线但不承接新请求</div>
                </div>
                <Switch checked={editSchedulable} ariaLabel="允许参与调度" onChange={setEditSchedulable} />
              </div>
              {['oauth', 'codex_pat', 'setup_token'].includes(editAcc.auth_type) && (
                <div className="flex items-center justify-between gap-3">
                  <div>
                    <div className="text-[13px] font-medium">仅允许 Codex 官方客户端</div>
                    <div className="text-[11px] text-[var(--text-tertiary)]">开启后仅 Codex CLI 请求可调度到此账号</div>
                  </div>
                  <Switch checked={editCodexOnly} ariaLabel="仅允许 Codex 官方客户端" onChange={setEditCodexOnly} />
                </div>
              )}
            </div>
          </>
        )}
      </ModalDialog>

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

      <ModalDialog
        open={Boolean(oauthModal)}
        onClose={closeOAuthModal}
        title="OpenAI OAuth PKCE 授权接入"
        icon={<ShieldAlert className="w-5 h-5 text-[var(--brand-primary)] shrink-0" />}
        ariaLabel="OpenAI OAuth PKCE 授权接入"
        maxWidth="max-w-2xl"
        busy={oauthBusy}
        onSubmit={completeOAuth}
        footer={
          <>
            <button type="button" disabled={oauthBusy} onClick={closeOAuthModal} className="g-btn-outline px-4 py-2 text-[13px] cursor-pointer">
              取消
            </button>
            <button
              type="submit"
              disabled={oauthBusy || Boolean(parsedCallback.error) || !parsedCallback.code}
              className="g-btn-primary px-5 py-2 text-[13px] cursor-pointer disabled:opacity-50"
            >
              {oauthBusy ? '正在换取 Token…' : '完成授权并接入'}
            </button>
          </>
        }
      >
        {oauthModal && (
          <>
            {/* Step 1: Copy & share auth link */}
            <div className="rounded-xl border border-[var(--border-hairline)] bg-[var(--bg-surface-alt)]/50 p-4 flex flex-col gap-2.5">
              <div className="flex items-center justify-between gap-2">
                <div className="flex items-center gap-2 text-[13px] font-semibold">
                  <span className="w-5 h-5 rounded-full bg-[var(--brand-primary)] text-[var(--on-brand)] text-[11px] flex items-center justify-center shrink-0">
                    1
                  </span>
                  复制授权链接（可分享给他人打开授权）
                </div>
                <button
                  type="button"
                  disabled={startingOAuth}
                  onClick={() => void startOAuth()}
                  className="text-[12px] text-[var(--text-secondary)] hover:text-[var(--brand-primary)] inline-flex items-center gap-1 cursor-pointer disabled:opacity-50"
                >
                  <RefreshCw className={`w-3 h-3 ${startingOAuth ? 'animate-spin' : ''}`} /> 重新生成
                </button>
              </div>
              <div className="flex flex-wrap sm:flex-nowrap items-center gap-2">
                <input
                  readOnly
                  aria-label="OAuth 授权链接"
                  value={oauthModal.url}
                  onFocus={(e) => e.currentTarget.select()}
                  className="g-input font-mono-num text-[12px] flex-1 min-w-0 bg-[var(--bg-surface)]"
                />
                <button
                  type="button"
                  onClick={() => void copyAuthUrl()}
                  className="g-btn-primary px-3.5 py-2 text-[12px] inline-flex items-center gap-1.5 cursor-pointer shrink-0 whitespace-nowrap"
                >
                  {copiedAuthUrl ? <Check className="w-3.5 h-3.5" /> : <Copy className="w-3.5 h-3.5" />}
                  {copiedAuthUrl ? '已复制' : '复制链接'}
                </button>
                {isSafeHttpsUrl(oauthModal.url) && (
                  <a
                    href={oauthModal.url}
                    target="_blank"
                    rel="noopener noreferrer"
                    className="g-btn-outline px-3 py-2 text-[12px] inline-flex items-center gap-1 shrink-0 whitespace-nowrap"
                  >
                    <ExternalLink className="w-3.5 h-3.5" /> 打开
                  </a>
                )}
              </div>
              <div className="text-[11px] text-[var(--text-tertiary)]">
                链接 30 分钟内有效；如需代他人接入，将上方链接发给账号持有人在浏览器中完成登录授权即可。
              </div>
            </div>

            {/* Step 2: Browser authorization hint */}
            <div className="rounded-xl border border-[var(--sem-amber)]/30 bg-[var(--sem-amber-bg)] px-4 py-2.5 text-[12px] text-[var(--sem-amber)] flex items-start gap-2 leading-relaxed">
              <span className="w-5 h-5 rounded-full bg-[var(--sem-amber)] text-[var(--on-amber)] text-[11px] font-semibold flex items-center justify-center shrink-0 mt-0.5">
                2
              </span>
              <span>
                完成 OpenAI 授权后，浏览器会跳转到 <code className="font-mono-num">http://localhost:1455/auth/callback?code=...</code>（页面显示“无法访问”属正常现象），直接复制浏览器地址栏的完整链接发回即可。
              </span>
            </div>

            {/* Step 3: Paste callback URL or Code + account metadata */}
            <div className="rounded-xl border border-[var(--border-hairline)] p-4 flex flex-col gap-3">
              <div className="flex items-center gap-2 text-[13px] font-semibold">
                <span className="w-5 h-5 rounded-full bg-[var(--brand-primary)] text-[var(--on-brand)] text-[11px] flex items-center justify-center shrink-0">
                  3
                </span>
                粘贴回调链接或 Code，并配置账号信息
              </div>
              <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
                <span className="inline-flex items-center gap-1">
                  <KeyRound className="w-3.5 h-3.5 text-[var(--brand-primary)]" />
                  授权回调链接或 Code
                </span>
                <textarea
                  required
                  rows={3}
                  value={oauthCode}
                  onChange={(e) => setOauthCode(e.target.value)}
                  placeholder={`方式 1：粘贴完整回调链接（http://localhost:1455/auth/callback?code=...）\n方式 2：仅粘贴 code 参数的值`}
                  className="g-input text-[12px] font-mono-num resize-y leading-relaxed"
                />
                {oauthCode.trim() && parsedCallback.error && (
                  <span role="alert" className="text-[11px] text-[var(--sem-red)]">
                    回调无效：{parsedCallback.error}
                  </span>
                )}
                {oauthCode.trim() && !parsedCallback.error && parsedCallback.code && (
                  <span className="text-[11px] text-[var(--sem-green)]">
                    已识别授权码：{parsedCallback.code.slice(0, 12)}…
                  </span>
                )}
              </label>

              <div className="grid grid-cols-1 sm:grid-cols-2 gap-3">
                <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
                  账号别名
                  <input
                    required
                    maxLength={80}
                    value={oauthName}
                    onChange={(e) => setOauthName(e.target.value)}
                    placeholder="如 codex-pro-01"
                    className="g-input text-[13px]"
                  />
                </label>
                <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
                  绑定路由池
                  <select
                    value={groupId || (groups[0]?.id ? String(groups[0].id) : '')}
                    onChange={(e) => setGroupId(e.target.value)}
                    className="g-input text-[13px]"
                  >
                    {groups.length === 0 ? (
                      <option value="">暂未创建路由池</option>
                    ) : (
                      groups.map((g) => (
                        <option key={g.id} value={g.id}>
                          {g.name}
                        </option>
                      ))
                    )}
                  </select>
                </label>
                <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
                  绑定出口代理
                  <select value={proxyId} onChange={(e) => setProxyId(e.target.value)} className="g-input text-[13px]">
                    <option value="">直连（无代理）</option>
                    {proxies.map((p) => (
                      <option key={p.id} value={p.id}>
                        {p.name}
                      </option>
                    ))}
                  </select>
                </label>
                <div className="grid grid-cols-1 sm:grid-cols-2 gap-2">
                  <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
                    优先级（1 最高）
                    <input type="number" min="1" max="100" value={priority} onChange={(e) => setPriority(e.target.value)} className="g-input text-[13px] font-mono-num" />
                  </label>
                  <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
                    并发上限（1–500）
                    <input type="number" min="1" max="500" value={concurrency} onChange={(e) => setConcurrency(e.target.value)} className="g-input text-[13px] font-mono-num" />
                  </label>
                </div>
              </div>
            </div>
          </>
        )}
      </ModalDialog>
    </div>
  );
}
