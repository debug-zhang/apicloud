import { useState, type FormEvent } from 'react';
import { useQuery, useQueryClient } from '@tanstack/react-query';
import { ExternalLink, Plus, RefreshCw, ShieldAlert, Trash2 } from 'lucide-react';
import { apiFetch } from '../api/client';
import { ConfirmDialog } from '../components/ConfirmDialog';
import { EmptyState } from '../components/EmptyState';
import { Switch } from '../components/Switch';
import { useToast } from '../components/ToastProvider';
import { AccountStatusBadge } from '../components/AccountStatusBadge';
import type { AccountItem, GroupItem, ProxyItem } from '../types';
import { sortAccountsByHealth } from '../utils/format';

export function AdminAccountsPage() {
  const qc = useQueryClient();
  const toast = useToast();
  const [name, setName] = useState('');
  const [apiKey, setApiKey] = useState('');
  const [baseUrl, setBaseUrl] = useState('');
  const [priority, setPriority] = useState('2');
  const [concurrency, setConcurrency] = useState('6');
  const [proxyId, setProxyId] = useState('');
  const [groupId, setGroupId] = useState('');
  const [oauthModal, setOauthModal] = useState<{ url: string; state: string } | null>(null);
  const [oauthCode, setOauthCode] = useState('');
  const [oauthName, setOauthName] = useState('');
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

  const handleAddApiKeyAccount = async (e: FormEvent) => {
    e.preventDefault();
    try {
      const gid = groupId ? Number(groupId) : groups[0]?.id;
      await apiFetch('/api/v1/admin/accounts', {
        method: 'POST',
        body: JSON.stringify({
          name: name.trim(),
          auth_type: 'apikey',
          credentials: { api_key: apiKey.trim(), base_url: baseUrl.trim() || undefined },
          priority: Number(priority) || 2,
          concurrency: Number(concurrency) || 6,
          proxy_id: proxyId ? Number(proxyId) : null,
          group_ids: gid ? [gid] : [],
        }),
      });
      setName('');
      setApiKey('');
      setBaseUrl('');
      qc.invalidateQueries({ queryKey: ['admin-accounts'] });
      toast.success('OpenAI API Key 账号已添加');
    } catch (ex) {
      toast.error(ex, '添加账号失败');
    }
  };

  const startOAuth = async () => {
    const res = await apiFetch<{ auth_url: string; state: string }>('/api/v1/admin/openai/oauth/url', {
      method: 'POST',
      body: JSON.stringify({}),
    });
    setOauthModal({ url: res.auth_url, state: res.state });
    setOauthCode('');
    setOauthName('');
  };

  const completeOAuth = async (e: FormEvent) => {
    e.preventDefault();
    if (!oauthModal) return;
    const gid = groupId ? Number(groupId) : groups[0]?.id;
    await apiFetch('/api/v1/admin/openai/oauth/exchange', {
      method: 'POST',
      body: JSON.stringify({
        name: oauthName.trim() || 'Codex OAuth Account',
        state: oauthModal.state,
        code: oauthCode.trim(),
        proxy_id: proxyId ? Number(proxyId) : null,
        group_ids: gid ? [gid] : [],
      }),
    });
    setOauthModal(null);
    qc.invalidateQueries({ queryKey: ['admin-accounts'] });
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
            三层健康智能排序（正常/配额暂停 › 异常/冷却 › 停用）；支持 OAuth PKCE 一键授权与代理防呆确认锁
          </p>
        </div>
        <button type="button" onClick={startOAuth} className="g-btn-tonal px-4 py-2 text-[13px] inline-flex items-center gap-1.5 cursor-pointer shrink-0">
          <ExternalLink className="w-4 h-4" /> OAuth PKCE 授权接入
        </button>
      </div>

      <form onSubmit={handleAddApiKeyAccount} className="g-card p-5 flex flex-col gap-3">
        <div className="grid grid-cols-1 md:grid-cols-3 gap-3">
          <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
            账号别名
            <input required value={name} onChange={(e) => setName(e.target.value)} placeholder="如 openai-prod-01" className="g-input text-[13px]" />
          </label>
          <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
            OpenAI API Key
            <input required type="password" value={apiKey} onChange={(e) => setApiKey(e.target.value)} placeholder="sk-..." className="g-input text-[13px] font-mono-num" />
          </label>
          <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
            Base URL（可选）
            <input value={baseUrl} onChange={(e) => setBaseUrl(e.target.value)} placeholder="留空默认官方 api.openai.com" className="g-input text-[13px] font-mono-num" />
          </label>
        </div>
        <div className="grid grid-cols-1 sm:grid-cols-2 lg:grid-cols-5 gap-3 items-end">
          <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
            出口代理
            <select value={proxyId} onChange={(e) => setProxyId(e.target.value)} className="g-input text-[13px]">
              <option value="">直连（无代理）</option>
              {proxies.map((p) => <option key={p.id} value={p.id}>{p.name}</option>)}
            </select>
          </label>
          <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
            绑定路由池
            <select value={groupId || (groups[0]?.id ? String(groups[0].id) : '')} onChange={(e) => setGroupId(e.target.value)} className="g-input text-[13px]">
              {groups.map((g) => <option key={g.id} value={g.id}>{g.name}</option>)}
            </select>
          </label>
          <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
            优先级（1 最高）
            <input value={priority} onChange={(e) => setPriority(e.target.value)} placeholder="2" className="g-input text-[13px] font-mono-num" />
          </label>
          <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
            并发上限
            <input value={concurrency} onChange={(e) => setConcurrency(e.target.value)} placeholder="6" className="g-input text-[13px] font-mono-num" />
          </label>
          <button type="submit" className="g-btn-primary px-4 py-2 text-[13px] inline-flex items-center justify-center gap-1 cursor-pointer whitespace-nowrap">
            <Plus className="w-4 h-4" /> 添加 API Key
          </button>
        </div>
      </form>

      <div className="g-card overflow-x-auto">
        <table className="w-full text-left border-collapse text-[13px]">
          <thead>
            <tr className="border-b border-[var(--border-hairline)] text-[11px] uppercase tracking-wider text-[var(--text-tertiary)]">
              <th className="py-2.5 px-4 font-medium">账号 / 类型</th>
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
                    icon={<Plus className="w-5 h-5" />}
                    title="账号池暂无 OpenAI 账号"
                    description="通过上方表单添加 OpenAI API Key，或点击右上角「OAuth PKCE 授权接入」导入 OAuth 账号。"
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
                          await apiFetch(`/api/v1/admin/accounts/${a.id}`, {
                            method: 'PUT',
                            body: JSON.stringify({ codex_cli_only: next }),
                          });
                          qc.invalidateQueries({ queryKey: ['admin-accounts'] });
                          toast.success(`账号「${a.name}」已${next ? '开启' : '关闭'}「仅允许 Codex 官方客户端」`);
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
                  {a.auth_type === 'oauth' && (
                    <button
                      type="button"
                      onClick={async () => {
                        await apiFetch(`/api/v1/admin/accounts/${a.id}/quota/refresh`, { method: 'POST' });
                        qc.invalidateQueries({ queryKey: ['admin-accounts'] });
                        toast.success(`已刷新账号「${a.name}」配额快照`);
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
        <div className="fixed inset-0 z-50 flex items-center justify-center bg-black/50 p-4" onClick={() => setOauthModal(null)}>
          <form onSubmit={completeOAuth} className="g-card w-full max-w-lg p-6 flex flex-col gap-4" onClick={(e) => e.stopPropagation()}>
            <div className="flex items-center gap-2 text-[16px] font-semibold">
              <ShieldAlert className="w-5 h-5 text-[var(--brand-primary)]" />
              OpenAI OAuth PKCE 授权
            </div>
            <p className="text-[12px] text-[var(--text-secondary)]">
              1. 点击下方链接登录 OpenAI 账号；2. 复制回调 URL 中的 <code className="font-mono-num">code</code> 参数并提交完成接入（服务端全程经 BoringSSL Firefox 指纹池换取 Token）。
            </p>
            <a href={oauthModal.url} target="_blank" rel="noreferrer" className="g-btn-tonal py-2 px-4 text-center text-[13px]">
              打开 OpenAI 授权页面 ↗
            </a>
            <input required value={oauthName} onChange={(e) => setOauthName(e.target.value)} placeholder="账号别名（如 codex-pro-01）" className="g-input text-[13px]" />
            <input required value={oauthCode} onChange={(e) => setOauthCode(e.target.value)} placeholder="粘贴授权回调 code" className="g-input text-[13px] font-mono-num" />
            <div className="flex justify-end gap-2">
              <button type="button" onClick={() => setOauthModal(null)} className="g-btn-outline px-4 py-1.5 text-[13px] cursor-pointer">取消</button>
              <button type="submit" className="g-btn-primary px-4 py-1.5 text-[13px] cursor-pointer">换取 Token 并接入</button>
            </div>
          </form>
        </div>
      )}
    </div>
  );
}
