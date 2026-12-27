import { useEffect, useMemo, useRef, useState, type FormEvent } from 'react';
import { useQuery, useQueryClient } from '@tanstack/react-query';
import { AlertTriangle, Check, Copy, KeyRound, Plus, Terminal, Trash2, X } from 'lucide-react';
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
import { META_STALE_TIME } from '../utils/prefetch';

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
  const [deleteTarget, setDeleteTarget] = useState<ApiKeyItem | null>(null);
  const [deleting, setDeleting] = useState(false);

  const mountedRef = useRef(true);
  const submittingRef = useRef(false);
  const deletingRef = useRef(false);
  const createAbortRef = useRef<AbortController | null>(null);
  const deleteAbortRef = useRef<AbortController | null>(null);
  const copyTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      createAbortRef.current?.abort();
      deleteAbortRef.current?.abort();
      if (copyTimerRef.current) clearTimeout(copyTimerRef.current);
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
      const res = await apiFetch<{ keys: ApiKeyItem[] }>('/api/v1/me/keys', { signal });
      return res.keys ?? [];
    },
    enabled: hasToken,
  });
  const keys = useMemo(() => sortApiKeysByUsage(rawKeys), [rawKeys]);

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
    void qc.invalidateQueries({ queryKey: ['team-keys'] });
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
        setNewPlainKey(null);
        setNewPlainKeyId(null);
      }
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
    const ok = await copyToClipboard(newPlainKey);
    if (!ok) {
      toast.error(new Error('无法访问剪贴板，请手动选中密钥复制'));
      return;
    }
    setCopied(true);
    toast.success('已复制 API Key 到剪贴板');
    if (copyTimerRef.current) clearTimeout(copyTimerRef.current);
    copyTimerRef.current = setTimeout(() => setCopied(false), 1800);
  };

  const limit1dNum = parseLimit(user.quota.limit_1d);
  const limit7dNum = parseLimit(user.quota.limit_7d);
  const quotaBlocked =
    (limit1dNum !== null && limit1dNum <= 0) || (limit7dNum !== null && limit7dNum <= 0);
  const quotaExhausted =
    (limit1dNum !== null && limit1dNum > 0 && toNum(user.quota.usage_1d) >= limit1dNum) ||
    (limit7dNum !== null && limit7dNum > 0 && toNum(user.quota.usage_7d) >= limit7dNum);

  return (
    <div className="flex flex-col gap-6">
      <div className="flex flex-wrap items-start justify-between gap-4">
        <div className="min-w-0 flex-1">
          <h1 className="text-[22px] font-semibold tracking-tight">我的 API Key</h1>
          <p className="text-[13px] text-[var(--text-secondary)] mt-0.5">
            可按业务场景自由创建多个 Key，全部受个人总额度与可选单 Key 子限额保护；1d 按自然日（00:00–23:59）、7d 按自然周（周一 00:00–周日 23:59）统计。
          </p>
        </div>
        <button
          type="button"
          onClick={() => onOpenCodexGuide(newPlainKey || undefined)}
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
            并发上限：{user.concurrency_limit}
          </span>
        </div>
        <div className="grid grid-cols-1 md:grid-cols-2 gap-6 md:gap-8">
          <QuotaBar label="1d" used={toNum(user.quota.usage_1d)} limit={limit1dNum} />
          <QuotaBar label="7d" used={toNum(user.quota.usage_7d)} limit={limit7dNum} />
        </div>
      </div>

      {newPlainKey && (
        <div className="rounded-2xl border border-[var(--sem-green)] bg-[var(--sem-green-bg)] p-4 flex flex-col gap-2.5">
          <div className="flex items-center justify-between gap-2">
            <div className="text-[13px] font-semibold text-[var(--sem-green)]">
              新 API Key 已生成（明文仅展示这一次，请立即妥善保存）
            </div>
            <button
              type="button"
              onClick={() => {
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
              <tr className="border-b border-[var(--border-hairline)] text-[11px] uppercase tracking-wider text-[var(--text-tertiary)]">
                <th scope="col" className="py-2.5 px-5 font-medium">名称与掩码</th>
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
                  return (
                    <tr key={k.id} className="hover:bg-[var(--bg-surface-hover)]">
                      <td className="py-3 px-5">
                        <div className="font-medium text-[var(--text-primary)]">{k.name}</div>
                        <div className="font-mono-num text-[11px] text-[var(--text-tertiary)]">
                          {k.masked_key}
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
                            onClick={() =>
                              onOpenCodexGuide(
                                newPlainKey && newPlainKeyId === k.id ? newPlainKey : undefined,
                              )
                            }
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
