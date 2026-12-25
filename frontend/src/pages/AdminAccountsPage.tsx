import { useState, type FormEvent } from 'react';
import { useQuery, useQueryClient } from '@tanstack/react-query';
import { Check, Copy, ExternalLink, KeyRound, RefreshCw, ShieldAlert, Trash2, X } from 'lucide-react';
import { apiFetch } from '../api/client';
import { ConfirmDialog } from '../components/ConfirmDialog';
import { EmptyState } from '../components/EmptyState';
import { Switch } from '../components/Switch';
import { useToast } from '../components/ToastProvider';
import { AccountStatusBadge } from '../components/AccountStatusBadge';
import type { AccountItem, GroupItem, ProxyItem } from '../types';
import { sortAccountsByHealth } from '../utils/format';

function extractOAuthCode(raw: string): string {
  const trimmed = raw.trim();
  if (!trimmed) return '';
  try {
    if (trimmed.includes('://') || trimmed.includes('code=')) {
      const url = new URL(trimmed.startsWith('http') ? trimmed : `https://localhost/?${trimmed.replace(/^\?/, '')}`);
      const c = url.searchParams.get('code');
      if (c) return c.trim();
    }
  } catch {
    // fallback to raw code
  }
  return trimmed;
}

export function AdminAccountsPage() {
  const qc = useQueryClient();
  const toast = useToast();
  const [priority, setPriority] = useState('2');
  const [concurrency, setConcurrency] = useState('6');
  const [proxyId, setProxyId] = useState('');
  const [groupId, setGroupId] = useState('');
  const [oauthModal, setOauthModal] = useState<{ url: string; state: string } | null>(null);
  const [oauthCode, setOauthCode] = useState('');
  const [oauthName, setOauthName] = useState('');
  const [oauthBusy, setOauthBusy] = useState(false);
  const [copiedAuthUrl, setCopiedAuthUrl] = useState(false);
  const [confirmState, setConfirmState] = useState<{
    title: string;
    description: string;
    confirmLabel: string;
    danger?: boolean;
    onConfirm: () => Promise<void>;
  } | null>(null);
  const [confirmBusy, setConfirmBusy] = useState(false);

  const { data: accounts = [] } = useQuery<AccountItem[]>({
    queryKey: ['admin-accounts'],
    queryFn: async () =>
      sortAccountsByHealth(
        (await apiFetch<{ accounts: AccountItem[] }>('/api/v1/admin/accounts')).accounts ?? [],
      ),
  });
  const { data: groups = [] } = useQuery<GroupItem[]>({
    queryKey: ['admin-groups'],
    queryFn: async () => (await apiFetch<{ groups: GroupItem[] }>('/api/v1/admin/groups')).groups ?? [],
  });
  const { data: proxies = [] } = useQuery<ProxyItem[]>({
    queryKey: ['admin-proxies'],
    queryFn: async () => (await apiFetch<{ proxies: ProxyItem[] }>('/api/v1/admin/proxies')).proxies ?? [],
  });

  const startOAuth = async () => {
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
    }
  };

  const copyAuthUrl = async () => {
    if (!oauthModal) return;
    try {
      await navigator.clipboard.writeText(oauthModal.url);
      setCopiedAuthUrl(true);
      toast.success('已复制授权链接，可直接分享给账号持有人');
      setTimeout(() => setCopiedAuthUrl(false), 2000);
    } catch {
      toast.error(new Error('复制失败，请手动选中链接复制'));
    }
  };

  const completeOAuth = async (e: FormEvent) => {
    e.preventDefault();
    if (!oauthModal) return;
    const code = extractOAuthCode(oauthCode);
    if (!code) {
      toast.error(new Error('请粘贴授权回调 code 或完整回调链接'));
      return;
    }
    setOauthBusy(true);
    try {
      const gid = groupId ? Number(groupId) : groups[0]?.id;
      await apiFetch('/api/v1/admin/openai/oauth/exchange', {
        method: 'POST',
        body: JSON.stringify({
          name: oauthName.trim() || 'Codex OAuth Account',
          state: oauthModal.state,
          code,
          proxy_id: proxyId ? Number(proxyId) : null,
          priority: Number(priority) || 2,
          concurrency: Number(concurrency) || 6,
          group_ids: gid ? [gid] : [],
        }),
      });
      setOauthModal(null);
      qc.invalidateQueries({ queryKey: ['admin-accounts'] });
      qc.invalidateQueries({ queryKey: ['admin-groups'] });
      toast.success('OpenAI OAuth 账号授权接入成功');
    } catch (ex) {
      toast.error(ex, 'OAuth 换取 Token 失败');
    } finally {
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
        qc.invalidateQueries({ queryKey: ['admin-accounts'] });
        toast.success(`已更新账号「${acc.name}」的出口代理`);
      },
    });
  };

  return (
    <div className="flex flex-col gap-6">
      <div className="flex flex-wrap items-center justify-between gap-3">
        <div>
          <h1 className="text-[22px] font-semibold tracking-tight">OpenAI 账号池管理</h1>
          <p className="text-[13px] text-[var(--text-secondary)] mt-0.5">
            统一采用 OAuth PKCE 授权接入（三层健康排序：正常/配额暂停 › 异常/冷却 › 停用），支持代理防呆确认锁与定时 Token 续期
          </p>
        </div>
        <button
          type="button"
          onClick={startOAuth}
          className="g-btn-primary px-4 py-2 text-[13px] inline-flex items-center gap-1.5 cursor-pointer shrink-0"
        >
          <ExternalLink className="w-4 h-4" /> OAuth PKCE 授权接入
        </button>
      </div>

      <div className="g-card overflow-x-auto">
        <table className="w-full text-left border-collapse text-[13px]">
          <thead>
            <tr className="border-b border-[var(--border-hairline)] text-[11px] uppercase tracking-wider text-[var(--text-tertiary)]">
              <th className="py-2.5 px-4 font-medium">账号 / 套餐</th>
              <th className="py-2.5 px-4 font-medium">实时状态</th>
              <th className="py-2.5 px-4 font-medium">5h / 7d 配额水位</th>
              <th className="py-2.5 px-4 font-medium">优先级 / 并发</th>
              <th className="py-2.5 px-4 font-medium">仅允许 Codex 官方客户端</th>
              <th className="py-2.5 px-4 font-medium">出口代理（防呆锁）</th>
              <th className="py-2.5 px-4 font-medium text-right">操作</th>
            </tr>
          </thead>
          <tbody className="divide-y divide-[var(--border-hairline)]">
            {accounts.length === 0 ? (
              <tr>
                <td colSpan={7}>
                  <EmptyState
                    icon={<ExternalLink className="w-5 h-5" />}
                    title="账号池暂无 OpenAI OAuth 账号"
                    description="点击下方按钮发起 OAuth PKCE 授权，全程经 BoringSSL Firefox 指纹池换取 Token 并自动定时续期。"
                    action={
                      <button
                        type="button"
                        onClick={startOAuth}
                        className="g-btn-primary px-4 py-2 text-[13px] inline-flex items-center gap-1.5 cursor-pointer"
                      >
                        <ExternalLink className="w-4 h-4" /> OAuth PKCE 授权接入
                      </button>
                    }
                  />
                </td>
              </tr>
            ) : (
              accounts.map((a) => (
                <tr key={a.id} className="hover:bg-[var(--bg-surface-hover)]">
                  <td className="py-3 px-4">
                    <div className="font-medium">{a.name}</div>
                    <div className="text-[11px] font-mono-num text-[var(--text-tertiary)]">
                      {a.auth_type} {a.plan_type ? `· ${a.plan_type}` : ''}
                    </div>
                  </td>
                  <td className="py-3 px-4">
                    <AccountStatusBadge status={a.runtime_status} />
                  </td>
                  <td className="py-3 px-4 font-mono-num text-[12px]">
                    5h: {a.usage_5h_percent != null ? `${a.usage_5h_percent.toFixed(0)}%` : '—'} · 7d:{' '}
                    {a.usage_7d_percent != null ? `${a.usage_7d_percent.toFixed(0)}%` : '—'}
                  </td>
                  <td className="py-3 px-4 font-mono-num text-[12px]">
                    P{a.priority} · {a.concurrency_active}/{a.concurrency}
                  </td>
                  <td className="py-3 px-4">
                    {['oauth', 'codex_pat', 'setup_token'].includes(a.auth_type) ? (
                      <Switch
                        checked={Boolean(a.codex_cli_only)}
                        ariaLabel={`仅允许 Codex 官方客户端 (${a.name})`}
                        onChange={async (next) => {
                          try {
                            await apiFetch(`/api/v1/admin/accounts/${a.id}`, {
                              method: 'PUT',
                              body: JSON.stringify({ codex_cli_only: next }),
                            });
                            qc.invalidateQueries({ queryKey: ['admin-accounts'] });
                            toast.success(`账号「${a.name}」已${next ? '开启' : '关闭'}「仅允许 Codex 官方客户端」`);
                          } catch (ex) {
                            toast.error(ex, '更新客户端开关失败');
                          }
                        }}
                      />
                    ) : (
                      <span className="text-[11px] text-[var(--text-tertiary)]">仅 OAuth 生效</span>
                    )}
                  </td>
                  <td className="py-3 px-4">
                    <select
                      value={a.proxy_id ? String(a.proxy_id) : ''}
                      onChange={(e) => changeProxyWithLock(a, e.target.value)}
                      className="g-input py-1 px-2 text-[12px]"
                    >
                      <option value="">直连</option>
                      {proxies.map((p) => <option key={p.id} value={p.id}>{p.name}</option>)}
                    </select>
                  </td>
                  <td className="py-3 px-4 text-right whitespace-nowrap">
                    {['oauth', 'codex_pat', 'setup_token'].includes(a.auth_type) && (
                      <button
                        type="button"
                        onClick={async () => {
                          try {
                            await apiFetch(`/api/v1/admin/accounts/${a.id}/quota/refresh`, { method: 'POST' });
                            qc.invalidateQueries({ queryKey: ['admin-accounts'] });
                            toast.success(`已刷新账号「${a.name}」配额快照`);
                          } catch (ex) {
                            toast.error(ex, '刷新配额失败');
                          }
                        }}
                        className="p-1.5 rounded-lg text-[var(--text-secondary)] hover:text-[var(--brand-primary)] cursor-pointer mr-1"
                        title="刷新 /wham/usage 配额"
                        aria-label="刷新配额"
                      >
                        <RefreshCw className="w-4 h-4" />
                      </button>
                    )}
                    <button
                      type="button"
                      aria-label="删除账号"
                      onClick={() =>
                        setConfirmState({
                          title: '删除 OpenAI 账号',
                          description: `确认永久删除账号「${a.name}」？将立即停止调度并驱逐其连接池。`,
                          confirmLabel: '确认删除',
                          danger: true,
                          onConfirm: async () => {
                            await apiFetch(`/api/v1/admin/accounts/${a.id}`, { method: 'DELETE' });
                            qc.invalidateQueries({ queryKey: ['admin-accounts'] });
                            qc.invalidateQueries({ queryKey: ['admin-groups'] });
                            toast.success(`已删除账号「${a.name}」`);
                          },
                        })
                      }
                      className="p-1.5 rounded-lg text-[var(--text-tertiary)] hover:text-[var(--sem-red)] cursor-pointer"
                    >
                      <Trash2 className="w-4 h-4" />
                    </button>
                  </td>
                </tr>
              ))
            )}
          </tbody>
        </table>
      </div>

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

      {oauthModal && (
        <div
          role="dialog"
          aria-modal="true"
          aria-label="OpenAI OAuth PKCE 授权接入"
          className="fixed inset-0 z-50 flex items-center justify-center bg-black/50 p-4"
          onClick={() => !oauthBusy && setOauthModal(null)}
        >
          <form
            onSubmit={completeOAuth}
            className="g-card w-full max-w-2xl p-6 flex flex-col gap-4 max-h-[90vh] overflow-y-auto"
            style={{ boxShadow: 'var(--shadow-popover)' }}
            onClick={(e) => e.stopPropagation()}
          >
            <div className="flex items-center justify-between gap-2">
              <div className="flex items-center gap-2 text-[17px] font-semibold">
                <ShieldAlert className="w-5 h-5 text-[var(--brand-primary)]" />
                OpenAI OAuth PKCE 授权接入
              </div>
              <button
                type="button"
                aria-label="关闭"
                disabled={oauthBusy}
                onClick={() => setOauthModal(null)}
                className="p-1.5 rounded-full hover:bg-[var(--bg-surface-alt)] text-[var(--text-tertiary)] cursor-pointer"
              >
                <X className="w-4 h-4" />
              </button>
            </div>

            {/* Step 1: Copy & share auth link */}
            <div className="rounded-xl border border-[var(--border-hairline)] bg-[var(--bg-surface-alt)]/50 p-4 flex flex-col gap-2.5">
              <div className="flex items-center justify-between gap-2">
                <div className="flex items-center gap-2 text-[13px] font-semibold">
                  <span className="w-5 h-5 rounded-full bg-[var(--brand-primary)] text-white text-[11px] flex items-center justify-center shrink-0">1</span>
                  复制授权链接（可分享给他人打开授权）
                </div>
                <button
                  type="button"
                  onClick={startOAuth}
                  className="text-[12px] text-[var(--text-secondary)] hover:text-[var(--brand-primary)] inline-flex items-center gap-1 cursor-pointer"
                >
                  <RefreshCw className="w-3 h-3" /> 重新生成
                </button>
              </div>
              <div className="flex items-center gap-2">
                <input
                  readOnly
                  value={oauthModal.url}
                  onFocus={(e) => e.currentTarget.select()}
                  className="g-input font-mono-num text-[12px] flex-1 bg-[var(--bg-surface)]"
                />
                <button
                  type="button"
                  onClick={copyAuthUrl}
                  className="g-btn-primary px-3.5 py-2 text-[12px] inline-flex items-center gap-1.5 cursor-pointer shrink-0 whitespace-nowrap"
                >
                  {copiedAuthUrl ? <Check className="w-3.5 h-3.5" /> : <Copy className="w-3.5 h-3.5" />}
                  {copiedAuthUrl ? '已复制' : '复制链接'}
                </button>
                <a
                  href={oauthModal.url}
                  target="_blank"
                  rel="noreferrer"
                  className="g-btn-outline px-3 py-2 text-[12px] inline-flex items-center gap-1 shrink-0 whitespace-nowrap"
                >
                  <ExternalLink className="w-3.5 h-3.5" /> 打开
                </a>
              </div>
              <div className="text-[11px] text-[var(--text-tertiary)]">
                链接 30 分钟内有效；如需代他人接入，将上方链接发给账号持有人在浏览器中完成登录授权即可。
              </div>
            </div>

            {/* Step 2: Browser authorization hint */}
            <div className="rounded-xl border border-[var(--sem-amber)]/30 bg-[var(--sem-amber-bg)] px-4 py-2.5 text-[12px] text-[var(--sem-amber)] flex items-start gap-2 leading-relaxed">
              <span className="w-5 h-5 rounded-full bg-[var(--sem-amber)] text-white text-[11px] font-semibold flex items-center justify-center shrink-0 mt-0.5">2</span>
              <span>
                完成 OpenAI 授权后，浏览器会跳转到 <code className="font-mono-num">http://localhost:1455/auth/callback?code=...</code>（页面显示“无法访问”属正常现象），直接复制浏览器地址栏的完整链接发回即可。
              </span>
            </div>

            {/* Step 3: Paste callback URL or Code + account metadata */}
            <div className="rounded-xl border border-[var(--border-hairline)] p-4 flex flex-col gap-3">
              <div className="flex items-center gap-2 text-[13px] font-semibold">
                <span className="w-5 h-5 rounded-full bg-[var(--brand-primary)] text-white text-[11px] flex items-center justify-center shrink-0">3</span>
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
                {oauthCode.trim() && (
                  <span className="text-[11px] text-[var(--sem-green)]">
                    已识别授权码：{extractOAuthCode(oauthCode).slice(0, 12)}…
                  </span>
                )}
              </label>

              <div className="grid grid-cols-1 sm:grid-cols-2 gap-3">
                <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
                  账号别名
                  <input
                    required
                    value={oauthName}
                    onChange={(e) => setOauthName(e.target.value)}
                    placeholder="如 codex-pro-01"
                    className="g-input text-[13px]"
                  />
                </label>
                <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
                  绑定路由池
                  <select value={groupId || (groups[0]?.id ? String(groups[0].id) : '')} onChange={(e) => setGroupId(e.target.value)} className="g-input text-[13px]">
                    {groups.map((g) => <option key={g.id} value={g.id}>{g.name}</option>)}
                  </select>
                </label>
                <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
                  绑定出口代理
                  <select value={proxyId} onChange={(e) => setProxyId(e.target.value)} className="g-input text-[13px]">
                    <option value="">直连（无代理）</option>
                    {proxies.map((p) => <option key={p.id} value={p.id}>{p.name}</option>)}
                  </select>
                </label>
                <div className="grid grid-cols-2 gap-2">
                  <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
                    优先级（1 最高）
                    <input type="number" min="1" max="100" value={priority} onChange={(e) => setPriority(e.target.value)} className="g-input text-[13px] font-mono-num" />
                  </label>
                  <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
                    并发上限
                    <input type="number" min="1" max="200" value={concurrency} onChange={(e) => setConcurrency(e.target.value)} className="g-input text-[13px] font-mono-num" />
                  </label>
                </div>
              </div>
            </div>

            <div className="flex justify-end gap-2 pt-1">
              <button type="button" disabled={oauthBusy} onClick={() => setOauthModal(null)} className="g-btn-outline px-4 py-2 text-[13px] cursor-pointer">取消</button>
              <button type="submit" disabled={oauthBusy || !extractOAuthCode(oauthCode)} className="g-btn-primary px-5 py-2 text-[13px] cursor-pointer disabled:opacity-50">
                {oauthBusy ? '正在换取 Token…' : '完成授权并接入'}
              </button>
            </div>
          </form>
        </div>
      )}
    </div>
  );
}
