import { useEffect, useMemo, useRef, useState, type FormEvent } from 'react';
import { useQuery, useQueryClient } from '@tanstack/react-query';
import { AlertTriangle, Check, Copy, Eye, EyeOff, KeyRound, Plus, Terminal, Trash2, X } from 'lucide-react';
import { apiFetch, getStoredToken } from '../api/client';
import { ConfirmDialog } from '../components/ConfirmDialog';
import { EmptyState } from '../components/EmptyState';
import { QuotaBar } from '../components/QuotaBar';
import { RelativeTime } from '../components/RelativeTime';
import { useToast } from '../components/ToastProvider';
import type { ApiKeyItem, GroupItem, UserProfile } from '../types';
import {
  copyToClipboard,
  formatMultiplier,
  parseLimit,
  sortApiKeysByUsage,
  toNum,
} from '../utils/format';
import {
  META_STALE_TIME,
  type MemberKeysQuotaSnapshot,
  type MemberKeysResponse,
  syncAuthMeQuotaFromKeysResponse,
} from '../utils/prefetch';

function isKeyExpired(k: ApiKeyItem): boolean {
  if (!k.expires_at) return false;
  const ts = Date.parse(k.expires_at);
  return Number.isFinite(ts) && ts <= Date.now();
}

export function MemberKeysPage({
  user,
  onOpenCodexGuide,
}: {
  user: UserProfile;
  onOpenCodexGuide: (keyHint?: string) => void;
}) {
  const qc = useQueryClient();
  const toast = useToast();
  const [name, setName] = useState('');
  const [groupId, setGroupId] = useState<string>('');
  const [limit1d, setLimit1d] = useState('');
  const [limit7d, setLimit7d] = useState('');
  const [creating, setCreating] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [newPlainKey, setNewPlainKey] = useState<string | null>(null);
  const [newPlainKeyId, setNewPlainKeyId] = useState<number | null>(null);
  const [copied, setCopied] = useState(false);
  const [revealedIds, setRevealedIds] = useState<Record<number, boolean>>({});
  const [copiedKeyId, setCopiedKeyId] = useState<number | null>(null);
  const [deleteTarget, setDeleteTarget] = useState<ApiKeyItem | null>(null);
  const [deleting, setDeleting] = useState(false);

  const mountedRef = useRef(true);
  const submittingRef = useRef(false);
  const deletingRef = useRef(false);
  const createAbortRef = useRef<AbortController | null>(null);
  const deleteAbortRef = useRef<AbortController | null>(null);
  const copyTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const rowCopyTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const copySeqRef = useRef(0);
  const rowCopySeqRef = useRef(0);

  const clearBannerCopyState = () => {
    copySeqRef.current += 1;
    if (copyTimerRef.current) {
      clearTimeout(copyTimerRef.current);
      copyTimerRef.current = null;
    }
    setCopied(false);
  };

  const clearRowCopyState = (targetId: number) => {
    setCopiedKeyId((prev) => {
      if (prev !== targetId) return prev;
      rowCopySeqRef.current += 1;
      if (rowCopyTimerRef.current) {
        clearTimeout(rowCopyTimerRef.current);
        rowCopyTimerRef.current = null;
      }
      return null;
    });
  };

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      createAbortRef.current?.abort();
      deleteAbortRef.current?.abort();
      if (copyTimerRef.current) clearTimeout(copyTimerRef.current);
      if (rowCopyTimerRef.current) clearTimeout(rowCopyTimerRef.current);
    };
  }, []);

  const hasToken = Boolean(getStoredToken());

  const {
    data: rawKeys = [],
    isLoading,
    isError: keysError,
    error: keysErrObj,
    refetch: refetchKeys,
  } = useQuery<ApiKeyItem[]>({
    queryKey: ['member-keys'],
    queryFn: async ({ signal }) => {
      const reqToken = getStoredToken();
      const res = await apiFetch<MemberKeysResponse>('/api/v1/me/keys', { signal });
      syncAuthMeQuotaFromKeysResponse(qc, reqToken, res);
      return res.keys ?? [];
    },
    enabled: hasToken,
    refetchInterval: () => (getStoredToken() ? 60_000 : false),
    refetchIntervalInBackground: false,
  });
  const keys = useMemo(() => sortApiKeysByUsage(rawKeys), [rawKeys]);

  // Subscribe reactively to the same-snapshot quota written by GET /api/v1/me/keys (zero extra network calls).
  const { data: syncedQuota } = useQuery<MemberKeysQuotaSnapshot | null>({
    queryKey: ['member-keys-quota'],
    queryFn: () => null,
    enabled: false,
  });

  const { data: groups = [], isLoading: groupsLoading } = useQuery<GroupItem[]>({
    queryKey: ['member-groups'],
    queryFn: async ({ signal }) => {
      const res = await apiFetch<{ groups: GroupItem[] }>('/api/v1/me/groups', { signal });
      return res.groups ?? [];
    },
    enabled: hasToken,
    staleTime: META_STALE_TIME,
  });

  // Auto-reset stale selected groupId when available team pools change (R2-095)
  useEffect(() => {
    if (groups.length === 0) {
      if (groupId !== '') setGroupId('');
      return;
    }
    if (!groupId || !groups.some((g) => String(g.id) === groupId)) {
      setGroupId(String(groups[0].id));
    }
  }, [groupId, groups]);

  const invalidateKeyDependents = () => {
    void qc.invalidateQueries({ queryKey: ['member-keys'] });
    void qc.invalidateQueries({ queryKey: ['team-members'] });
    void qc.invalidateQueries({ queryKey: ['admin-keys'] });
    void qc.invalidateQueries({ queryKey: ['admin-overview'] });
  };

  const handleCreate = async (e: FormEvent) => {
    e.preventDefault();
    if (submittingRef.current) return;
    const trimmedName = name.trim();
    if (!trimmedName) {
      setError('Key 名称不能为空或纯空格');
      return;
    }
    if (trimmedName.length > 80) {
      setError('Key 名称不能超过 80 个字符');
      return;
    }
    const targetGroupId = groupId ? Number(groupId) : groups[0]?.id;
    if (!targetGroupId || !groups.some((g) => g.id === targetGroupId)) {
      setError('请选择有效的绑定路由池');
      return;
    }
    for (const [label, raw] of [
      ['1d 日限额', limit1d],
      ['7d 周限额', limit7d],
    ] as const) {
      if (raw.trim() !== '') {
        const n = Number(raw.trim());
        if (!Number.isFinite(n) || n < 0 || n > 10_000_000) {
          setError(`${label} 需为 0 至 10,000,000 之间的合法数值`);
          return;
        }
      }
    }

    const reqToken = getStoredToken();
    createAbortRef.current?.abort();
    const ctrl = new AbortController();
    createAbortRef.current = ctrl;
    submittingRef.current = true;
    setCreating(true);
    setError(null);
    try {
      const res = await apiFetch<{ id?: number; key: string }>('/api/v1/me/keys', {
        method: 'POST',
        signal: ctrl.signal,
        body: JSON.stringify({
          name: trimmedName,
          group_id: targetGroupId,
          rate_limit_1d: limit1d.trim() || null,
          rate_limit_7d: limit7d.trim() || null,
        }),
      });
      if (!mountedRef.current || ctrl.signal.aborted || !reqToken || getStoredToken() !== reqToken) {
        return;
      }
      clearBannerCopyState();
      setNewPlainKey(res.key);
      setNewPlainKeyId(res.id ?? null);
      setName('');
      setLimit1d('');
      setLimit7d('');
      invalidateKeyDependents();
    } catch (err) {
      if (!mountedRef.current || ctrl.signal.aborted || getStoredToken() !== reqToken) return;
      setError(err instanceof Error ? err.message : '创建 API Key 失败');
    } finally {
      if (createAbortRef.current === ctrl) {
        submittingRef.current = false;
        if (mountedRef.current) setCreating(false);
        createAbortRef.current = null;
      }
    }
  };

  const confirmDelete = async () => {
    if (!deleteTarget || deletingRef.current) return;
    const reqToken = getStoredToken();
    const target = deleteTarget;
    deleteAbortRef.current?.abort();
    const ctrl = new AbortController();
    deleteAbortRef.current = ctrl;
    deletingRef.current = true;
    setDeleting(true);
    try {
      await apiFetch(`/api/v1/me/keys/${target.id}`, {
        method: 'DELETE',
        signal: ctrl.signal,
      });
      if (!mountedRef.current || ctrl.signal.aborted || !reqToken || getStoredToken() !== reqToken) {
        return;
      }
      if (newPlainKeyId != null && target.id === newPlainKeyId) {
        clearBannerCopyState();
        setNewPlainKey(null);
        setNewPlainKeyId(null);
      }
      setRevealedIds((prev) => {
        if (!(target.id in prev)) return prev;
        const next = { ...prev };
        delete next[target.id];
        return next;
      });
      clearRowCopyState(target.id);
      invalidateKeyDependents();
      toast.success(`已吊销并删除 API Key「${target.name}」`);
      setDeleteTarget(null);
    } catch (ex) {
      if (!mountedRef.current || ctrl.signal.aborted || getStoredToken() !== reqToken) return;
      toast.error(ex, '删除 API Key 失败');
    } finally {
      if (deleteAbortRef.current === ctrl) {
        deletingRef.current = false;
        if (mountedRef.current) setDeleting(false);
        deleteAbortRef.current = null;
      }
    }
  };

  const copyNewKey = async () => {
    if (!newPlainKey) return;
    const seq = ++copySeqRef.current;
    const ok = await copyToClipboard(newPlainKey);
    if (!mountedRef.current || seq !== copySeqRef.current) return;
    if (!ok) {
      toast.error(new Error('无法访问剪贴板，请手动选中密钥复制'));
      return;
    }
    setCopied(true);
    toast.success('已复制 API Key 到剪贴板');
    if (copyTimerRef.current) clearTimeout(copyTimerRef.current);
    copyTimerRef.current = setTimeout(() => {
      copyTimerRef.current = null;
      if (mountedRef.current && seq === copySeqRef.current) {
        setCopied(false);
      }
    }, 1800);
  };

  const copyRowKey = async (keyId: number, plainKey: string) => {
    const seq = ++rowCopySeqRef.current;
    const ok = await copyToClipboard(plainKey);
    if (!mountedRef.current || seq !== rowCopySeqRef.current) return;
    if (!ok) {
      toast.error(new Error('无法访问剪贴板，请手动展开明文复制'));
      return;
    }
    setCopiedKeyId(keyId);
    toast.success('已复制 API Key 到剪贴板');
    if (rowCopyTimerRef.current) clearTimeout(rowCopyTimerRef.current);
    rowCopyTimerRef.current = setTimeout(() => {
      rowCopyTimerRef.current = null;
      if (mountedRef.current && seq === rowCopySeqRef.current) {
        setCopiedKeyId((prev) => (prev === keyId ? null : prev));
      }
    }, 1800);
  };

  const toggleRevealKey = (keyId: number) => {
    setRevealedIds((prev) => ({ ...prev, [keyId]: !prev[keyId] }));
  };

  const firstUsablePlainKey = useMemo(() => {
    for (const k of keys) {
      if (k.status === 'active' && !isKeyExpired(k) && k.key) {
        return k.key;
      }
    }
    return undefined;
  }, [keys]);

  const usableNewPlainKey = useMemo(() => {
    if (!newPlainKey) return undefined;
    if (newPlainKeyId == null) return newPlainKey;
    const matched = keys.find((k) => k.id === newPlainKeyId);
    if (!matched) return newPlainKey;
    return matched.status === 'active' && !isKeyExpired(matched) ? newPlainKey : undefined;
  }, [keys, newPlainKey, newPlainKeyId]);

  const effectiveQuota = syncedQuota?.quota ?? user.quota;
  const effectiveConcurrencyLimit = syncedQuota?.concurrency_limit ?? user.concurrency_limit;

  const limit1dNum = parseLimit(effectiveQuota.limit_1d);
  const limit7dNum = parseLimit(effectiveQuota.limit_7d);
  const quotaBlocked =
    (limit1dNum !== null && limit1dNum <= 0) || (limit7dNum !== null && limit7dNum <= 0);
  const quotaExhausted =
    (limit1dNum !== null && limit1dNum > 0 && toNum(effectiveQuota.usage_1d) >= limit1dNum) ||
    (limit7dNum !== null && limit7dNum > 0 && toNum(effectiveQuota.usage_7d) >= limit7dNum);

  return (
    <div className="flex flex-col gap-6">
      <div className="flex flex-wrap items-start justify-between gap-4">
        <div className="min-w-0 flex-1">
          <h1 className="text-[24px] font-semibold tracking-tight">我的 API Key</h1>
          <p className="text-[13px] text-[var(--text-secondary)] mt-0.5">
            可按业务场景自由创建多个 Key，全部受个人总额度与可选单 Key 子限额保护；1d 按自然日（00:00–23:59）、7d 按自然周（周一 00:00–周日 23:59）统计。
          </p>
        </div>
        <button
          type="button"
          onClick={() => onOpenCodexGuide(usableNewPlainKey || firstUsablePlainKey)}
          className="g-btn-tonal px-4 py-2 text-[13px] inline-flex items-center gap-1.5 cursor-pointer shrink-0 whitespace-nowrap"
        >
          <Terminal className="w-4 h-4" />
          Codex CLI 配置模板
        </button>
      </div>

      {(quotaBlocked || quotaExhausted) && (
        <div
          role="alert"
          className="rounded-xl border border-[var(--sem-red)]/40 bg-[var(--sem-red-bg)] px-4 py-3 text-[13px] text-[var(--sem-red)] flex items-center gap-2.5"
        >
          <AlertTriangle className="w-4 h-4 shrink-0" />
          <span>
            {quotaBlocked
              ? '当前个人配额已被设为 $0（封禁），所有 API Key 请求将被拒绝，请联系管理员。'
              : '个人 1d 或 7d 总额度已耗尽，所有 API Key 请求当前会返回 429，需等待自然周期重置或联系管理员提额。'}
          </span>
        </div>
      )}

      <div className="g-card p-5 flex flex-col gap-3">
        <div className="flex flex-wrap items-center justify-between gap-2">
          <div className="text-[14px] font-semibold">
            个人维度实时额度总览（名下全部 {keys.length} 个 API Key 共享）
          </div>
          <span className="text-[12px] font-mono-num text-[var(--text-secondary)]">
            并发上限：{effectiveConcurrencyLimit}
          </span>
        </div>
        <div className="grid grid-cols-1 md:grid-cols-2 gap-6 md:gap-8">
          <QuotaBar label="1d" used={toNum(effectiveQuota.usage_1d)} limit={limit1dNum} />
          <QuotaBar label="7d" used={toNum(effectiveQuota.usage_7d)} limit={limit7dNum} />
        </div>
      </div>

      {newPlainKey && (
        <div className="rounded-2xl border border-[var(--sem-green)] bg-[var(--sem-green-bg)] p-4 flex flex-col gap-2.5">
          <div className="flex items-center justify-between gap-2">
            <div className="text-[13px] font-semibold text-[var(--sem-green)]">
              新 API Key 已生成（可随时在下方列表中查看或复制明文）
            </div>
            <button
              type="button"
              onClick={() => {
                clearBannerCopyState();
                setNewPlainKey(null);
                setNewPlainKeyId(null);
              }}
              className="p-1 rounded-full hover:bg-[var(--hover-subtle)] text-[var(--sem-green)] cursor-pointer"
              aria-label="关闭明文提示"
            >
              <X className="w-4 h-4" />
            </button>
          </div>
          <div className="flex flex-wrap items-center gap-2">
            <code className="font-mono-num text-[13px] px-3 py-1.5 rounded-lg bg-[var(--bg-surface)] border border-[var(--border-hairline)] break-all flex-1">
              {newPlainKey}
            </code>
            <button
              type="button"
              onClick={() => void copyNewKey()}
              className="g-btn-primary px-4 py-1.5 text-[12px] inline-flex items-center gap-1 cursor-pointer"
            >
              {copied ? <Check className="w-3.5 h-3.5" /> : <Copy className="w-3.5 h-3.5" />}
              {copied ? '已复制' : '复制 Key'}
            </button>
            <button
              type="button"
              onClick={() => onOpenCodexGuide(newPlainKey)}
              className="g-btn-outline px-3 py-1.5 text-[12px] cursor-pointer"
            >
              一键生成 Codex 配置
            </button>
          </div>
        </div>
      )}

      <form onSubmit={handleCreate} className="g-card p-5 flex flex-col gap-4">
        <div className="text-[14px] font-semibold">创建新的 API Key</div>
        <div className="grid grid-cols-1 md:grid-cols-2 lg:grid-cols-4 gap-3 items-end">
          <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
            Key 名称（最多 80 字符）
            <input
              required
              maxLength={80}
              value={name}
              onChange={(e) => setName(e.target.value)}
              placeholder="如 codex-macbook"
              className="g-input text-[13px]"
            />
          </label>
          <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
            绑定路由池
            <select
              disabled={groupsLoading || groups.length === 0}
              value={groupId}
              onChange={(e) => setGroupId(e.target.value)}
              className="g-input text-[13px] disabled:opacity-60"
            >
              {groupsLoading ? (
                <option value="">加载路由池…</option>
              ) : groups.length === 0 ? (
                <option value="">暂无可用路由池（请联系管理员）</option>
              ) : (
                groups.map((g) => (
                  <option key={g.id} value={g.id}>
                    {g.name} ({formatMultiplier(g.rate_multiplier)})
                  </option>
                ))
              )}
            </select>
          </label>
          <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
            可选 1d 日限额 (USD)
            <input
              type="number"
              step="any"
              min="0"
              max="10000000"
              value={limit1d}
              onChange={(e) => setLimit1d(e.target.value)}
              placeholder="留空不限"
              className="g-input text-[13px] font-mono-num"
            />
          </label>
          <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
            可选 7d 周限额 (USD)
            <input
              type="number"
              step="any"
              min="0"
              max="10000000"
              value={limit7d}
              onChange={(e) => setLimit7d(e.target.value)}
              placeholder="周一至周日，留空不限"
              className="g-input text-[13px] font-mono-num"
            />
          </label>
        </div>
        <div className="flex flex-wrap items-center justify-between gap-3">
          {error ? (
            <div role="alert" className="text-[13px] text-[var(--sem-red)] bg-[var(--sem-red-bg)] px-3 py-1.5 rounded-lg">
              {error}
            </div>
          ) : !groupsLoading && groups.length === 0 ? (
            <span className="text-[12px] text-[var(--sem-amber)]">
              所在团队暂未分配可用路由池，请联系管理员在「团队与 TL 管理」中配置默认路由池
            </span>
          ) : (
            <span className="text-[12px] text-[var(--text-tertiary)]">
              子限额仅约束该 Key，所有 Key 仍受个人总限额统一管控
            </span>
          )}
          <button
            type="submit"
            disabled={creating || groupsLoading || groups.length === 0}
            className="g-btn-primary px-5 py-2 text-[13px] inline-flex items-center justify-center gap-1.5 disabled:opacity-50 cursor-pointer shrink-0"
          >
            <Plus className="w-4 h-4" />
            {creating ? '创建中…' : '创建 Key'}
          </button>
        </div>
      </form>

      <div className="g-card overflow-hidden">
        <div className="overflow-x-auto">
          <table aria-label="我的 API Key 列表" className="w-full text-left border-collapse text-[13px]">
            <thead>
              <tr className="bg-[var(--bg-surface-alt)]/65 border-b border-[var(--border-hairline)] text-[12px] text-[var(--text-secondary)]">
                <th scope="col" className="py-2.5 px-5 font-medium">名称与密钥</th>
                <th scope="col" className="py-2.5 px-4 font-medium">路由池</th>
                <th scope="col" className="py-2.5 px-4 font-medium">状态</th>
                <th scope="col" className="py-2.5 px-4 font-medium min-w-[240px]">1d / 7d 消耗</th>
                <th scope="col" className="py-2.5 px-4 font-medium text-right">最近使用</th>
                <th scope="col" className="py-2.5 px-5 font-medium text-right">操作</th>
              </tr>
            </thead>
            <tbody className="divide-y divide-[var(--border-hairline)]">
              {keysError ? (
                <tr>
                  <td colSpan={6} className="py-8 text-center text-[var(--sem-red)]">
                    加载 API Key 失败：{keysErrObj instanceof Error ? keysErrObj.message : '请重试'}{' '}
                    <button type="button" onClick={() => void refetchKeys()} className="underline ml-2 cursor-pointer">
                      重试
                    </button>
                  </td>
                </tr>
              ) : isLoading ? (
                <tr>
                  <td colSpan={6} className="py-8 text-center text-[var(--text-secondary)]">
                    加载中…
                  </td>
                </tr>
              ) : keys.length === 0 ? (
                <tr>
                  <td colSpan={6}>
                    <EmptyState
                      icon={<KeyRound className="w-5 h-5" />}
                      title="暂无 API Key"
                      description="在上方创建您的第一把 API Key，即可配合 Codex CLI 或 OpenAI SDK 开始调用。"
                    />
                  </td>
                </tr>
              ) : (
                keys.map((k) => {
                  const expired = isKeyExpired(k);
                  const usable = k.status === 'active' && !expired;
                  const plainKey = k.key || (newPlainKey && newPlainKeyId === k.id ? newPlainKey : null);
                  const isRevealed = Boolean(plainKey && revealedIds[k.id]);
                  return (
                    <tr key={k.id} className="hover:bg-[var(--bg-surface-hover)]">
                      <td className="py-3 px-5">
                        <div className="font-medium text-[var(--text-primary)]">{k.name}</div>
                        <div className="mt-1 flex flex-wrap items-center gap-1.5">
                          {isRevealed && plainKey ? (
                            <code className="font-mono-num text-[11px] text-[var(--text-primary)] bg-[var(--bg-surface-alt)] px-1.5 py-0.5 rounded border border-[var(--border-hairline)] break-all select-all">
                              {plainKey}
                            </code>
                          ) : (
                            <span className="font-mono-num text-[11px] text-[var(--text-tertiary)]">
                              {k.masked_key}
                            </span>
                          )}
                          {plainKey ? (
                            <span className="inline-flex items-center gap-0.5">
                              <button
                                type="button"
                                aria-pressed={isRevealed}
                                aria-label={isRevealed ? `隐藏 API Key ${k.name} 明文` : `显示 API Key ${k.name} 明文`}
                                title={isRevealed ? '隐藏明文' : '显示明文'}
                                onClick={() => toggleRevealKey(k.id)}
                                className="p-1 rounded-md text-[var(--text-tertiary)] hover:text-[var(--text-primary)] hover:bg-[var(--bg-surface-alt)] cursor-pointer"
                              >
                                {isRevealed ? <EyeOff className="w-3.5 h-3.5" /> : <Eye className="w-3.5 h-3.5" />}
                              </button>
                              <button
                                type="button"
                                aria-label={`复制 API Key ${k.name}`}
                                title={copiedKeyId === k.id ? '已复制' : '复制完整 API Key'}
                                onClick={() => void copyRowKey(k.id, plainKey)}
                                className="p-1 rounded-md text-[var(--text-tertiary)] hover:text-[var(--brand-primary)] hover:bg-[var(--bg-surface-alt)] cursor-pointer"
                              >
                                {copiedKeyId === k.id ? (
                                  <Check className="w-3.5 h-3.5 text-[var(--sem-green)]" />
                                ) : (
                                  <Copy className="w-3.5 h-3.5" />
                                )}
                              </button>
                            </span>
                          ) : (
                            <span
                              className="text-[10px] px-1.5 py-0.5 rounded bg-[var(--bg-surface-alt)] text-[var(--text-tertiary)]"
                              title="该历史 Key 创建于升级前，系统仅保存单向哈希，无法找回明文；如需随时查看请新建 Key"
                            >
                              历史密钥
                            </span>
                          )}
                        </div>
                      </td>
                      <td className="py-3 px-4 text-[var(--text-secondary)]">{k.group_name || '—'}</td>
                      <td className="py-3 px-4">
                        <div className="flex flex-col gap-1 items-start">
                          <span
                            className={`px-2 py-0.5 rounded-full text-[11px] font-medium ${
                              usable
                                ? 'bg-[var(--sem-green-bg)] text-[var(--sem-green)]'
                                : expired
                                  ? 'bg-[var(--sem-amber-bg)] text-[var(--sem-amber)]'
                                  : 'bg-[var(--sem-gray-bg)] text-[var(--sem-gray)]'
                            }`}
                          >
                            {usable ? '正常' : expired ? '已过期' : '已停用'}
                          </span>
                          {!usable && (
                            <span className="text-[11px] text-[var(--text-tertiary)]">
                              {expired ? '已超过有效期' : '已停用（可能因换队、路由池变更或管理员停用）'}
                            </span>
                          )}
                        </div>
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
                      <td className="py-3 px-5 text-right whitespace-nowrap">
                        <div className="inline-flex items-center justify-end gap-1.5">
                          <button
                            type="button"
                            disabled={!usable}
                            onClick={() => onOpenCodexGuide(plainKey || undefined)}
                            className="g-btn-tonal px-2.5 py-1 text-[12px] inline-flex items-center gap-1 cursor-pointer disabled:opacity-40 disabled:cursor-not-allowed"
                            title={usable ? '查看 Codex CLI 配置模板与一键脚本' : '该 Key 已失效，不可用于接入配置'}
                          >
                            <Terminal className="w-3.5 h-3.5" />
                            使用
                          </button>
                          <button
                            type="button"
                            aria-label={`吊销并删除 API Key ${k.name}`}
                            onClick={() => setDeleteTarget(k)}
                            className="p-2 rounded-lg text-[var(--text-tertiary)] hover:text-[var(--sem-red)] hover:bg-[var(--sem-red-bg)] cursor-pointer"
                            title="吊销并删除"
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
      </div>

      <ConfirmDialog
        open={Boolean(deleteTarget)}
        title="吊销并删除 API Key"
        description={`确认永久吊销「${deleteTarget?.name ?? ''}」（${deleteTarget?.masked_key ?? ''}）？吊销后立即失效，使用该 Key 的客户端将无法继续请求。`}
        confirmLabel="确认吊销"
        danger
        busy={deleting}
        onConfirm={confirmDelete}
        onCancel={() => setDeleteTarget(null)}
      />
    </div>
  );
}
