import { useState, type FormEvent } from 'react';
import { useQuery, useQueryClient } from '@tanstack/react-query';
import { AlertTriangle, Plus, RotateCcw, Trash2 } from 'lucide-react';
import { apiFetch } from '../api/client';
import { QuotaBar } from '../components/QuotaBar';
import type { ApiKeyItem, GroupItem, ProxyItem } from '../types';
import { formatRelativeTime, parseLimit, sortApiKeysByUsage, toNum } from '../utils/format';

export function AdminKeysGroupsProxiesPage({ mode }: { mode: 'keys' | 'groups' | 'proxies' }) {
  const qc = useQueryClient();
  const [gName, setGName] = useState('');
  const [gMult, setGMult] = useState('1.0');
  const [pName, setPName] = useState('');
  const [pProto, setPProto] = useState('http');
  const [pHost, setPHost] = useState('');
  const [pPort, setPPort] = useState('8080');
  const [pUser, setPUser] = useState('');
  const [pPass, setPPass] = useState('');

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

  const { data: proxies = [] } = useQuery<ProxyItem[]>({
    queryKey: ['admin-proxies'],
    queryFn: async () => (await apiFetch<{ proxies: ProxyItem[] }>('/api/v1/admin/proxies')).proxies ?? [],
    enabled: mode === 'proxies',
  });

  const resetKey = async (id: number) => {
    if (!confirm('确认原子清零该 API Key 5h/1d/7d 窗口用量？')) return;
    await apiFetch(`/api/v1/admin/keys/${id}/reset-quota`, { method: 'POST' });
    qc.invalidateQueries({ queryKey: ['admin-keys'] });
  };

  const createGroup = async (e: FormEvent) => {
    e.preventDefault();
    await apiFetch('/api/v1/admin/groups', {
      method: 'POST',
      body: JSON.stringify({ name: gName.trim(), rate_multiplier: gMult.trim() || '1.0' }),
    });
    setGName('');
    qc.invalidateQueries({ queryKey: ['admin-groups'] });
  };

  const createProxy = async (e: FormEvent) => {
    e.preventDefault();
    await apiFetch('/api/v1/admin/proxies', {
      method: 'POST',
      body: JSON.stringify({
        name: pName.trim(),
        protocol: pProto,
        host: pHost.trim(),
        port: Number(pPort) || 8080,
        username: pUser.trim() || null,
        password: pPass || null,
      }),
    });
    setPName('');
    setPHost('');
    setPUser('');
    setPPass('');
    qc.invalidateQueries({ queryKey: ['admin-proxies'] });
  };

  if (mode === 'keys') {
    return (
      <div className="flex flex-col gap-5">
        <div>
          <h1 className="text-[22px] font-semibold tracking-tight">全局 API Key 治理</h1>
          <p className="text-[13px] text-[var(--text-secondary)] mt-0.5">
            按 5h › 1d › 7d 消耗降序展示全站 Key，支持一键原子清零（含 ABA 重置围栏）
          </p>
        </div>
        <div className="g-card overflow-x-auto">
          <table className="w-full text-left border-collapse text-[13px]">
            <thead>
              <tr className="border-b border-[var(--border-hairline)] text-[11px] uppercase tracking-wider text-[var(--text-tertiary)]">
                <th className="py-2.5 px-4 font-medium">归属用户 / 团队</th>
                <th className="py-2.5 px-4 font-medium">Key 名称与掩码</th>
                <th className="py-2.5 px-4 font-medium">路由池</th>
                <th className="py-2.5 px-4 font-medium min-w-[230px]">5h › 1d › 7d 消耗</th>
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
                      <QuotaBar compact label="5h" used={toNum(k.usage_5h)} limit={parseLimit(k.rate_limit_5h)} />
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
        <form onSubmit={createGroup} className="g-card p-5 flex flex-wrap gap-3">
          <input required value={gName} onChange={(e) => setGName(e.target.value)} placeholder="分组名称（如 Codex-Pro-Pool）" className="g-input text-[13px] flex-1 min-w-[200px]" />
          <input value={gMult} onChange={(e) => setGMult(e.target.value)} placeholder="倍率 1.0" className="g-input text-[13px] font-mono-num w-28" />
          <button type="submit" className="g-btn-primary px-4 py-2 text-[13px] inline-flex items-center gap-1 cursor-pointer">
            <Plus className="w-4 h-4" /> 新建分组
          </button>
        </form>
        <div className="g-card overflow-x-auto">
          <table className="w-full text-left border-collapse text-[13px]">
            <thead>
              <tr className="border-b border-[var(--border-hairline)] text-[11px] uppercase tracking-wider text-[var(--text-tertiary)]">
                <th className="py-2.5 px-4 font-medium">ID / 名称</th>
                <th className="py-2.5 px-4 font-medium">计费倍率</th>
                <th className="py-2.5 px-4 font-medium">绑定账号数</th>
                <th className="py-2.5 px-4 font-medium text-right">操作</th>
              </tr>
            </thead>
            <tbody className="divide-y divide-[var(--border-hairline)]">
              {groups.map((g) => (
                <tr key={g.id} className="hover:bg-[var(--bg-surface-hover)]">
                  <td className="py-3 px-4 font-medium">#{g.id} {g.name}</td>
                  <td className="py-3 px-4 font-mono-num">{g.rate_multiplier}x</td>
                  <td className="py-3 px-4 font-mono-num">{g.account_count ?? 0}</td>
                  <td className="py-3 px-4 text-right">
                    <button
                      type="button"
                      onClick={async () => {
                        if (!confirm('确认删除该分组？')) return;
                        await apiFetch(`/api/v1/admin/groups/${g.id}`, { method: 'DELETE' });
                        qc.invalidateQueries({ queryKey: ['admin-groups'] });
                      }}
                      className="p-1.5 rounded-lg text-[var(--text-tertiary)] hover:text-[var(--sem-red)] cursor-pointer"
                    >
                      <Trash2 className="w-4 h-4" />
                    </button>
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      </div>
    );
  }

  return (
    <div className="flex flex-col gap-5">
      <div>
        <h1 className="text-[22px] font-semibold tracking-tight">静态代理与出口 IP 管理</h1>
        <p className="text-[13px] text-[var(--text-secondary)] mt-0.5">
          每条出口代理建议绑定不超过 5 个 OpenAI 账号；超过 5 个时自动高亮风险预警，切勿频繁变更已绑定账号的出口 IP
        </p>
      </div>
      <form onSubmit={createProxy} className="g-card p-5 grid grid-cols-1 md:grid-cols-6 gap-3">
        <input required value={pName} onChange={(e) => setPName(e.target.value)} placeholder="代理别名" className="g-input text-[13px]" />
        <select value={pProto} onChange={(e) => setPProto(e.target.value)} className="g-input text-[13px]">
          <option value="http">HTTP</option>
          <option value="https">HTTPS</option>
          <option value="socks5">SOCKS5</option>
          <option value="socks5h">SOCKS5H</option>
        </select>
        <input required value={pHost} onChange={(e) => setPHost(e.target.value)} placeholder="Host / IP" className="g-input text-[13px] font-mono-num" />
        <input required value={pPort} onChange={(e) => setPPort(e.target.value)} placeholder="Port" className="g-input text-[13px] font-mono-num" />
        <input value={pUser} onChange={(e) => setPUser(e.target.value)} placeholder="用户名（可选）" className="g-input text-[13px]" />
        <div className="flex gap-2">
          <input type="password" value={pPass} onChange={(e) => setPPass(e.target.value)} placeholder="密码" className="g-input text-[13px] w-24" />
          <button type="submit" className="g-btn-primary px-3 py-2 text-[13px] inline-flex items-center gap-1 cursor-pointer flex-1 justify-center">
            <Plus className="w-4 h-4" /> 添加
          </button>
        </div>
      </form>

      <div className="g-card overflow-x-auto">
        <table className="w-full text-left border-collapse text-[13px]">
          <thead>
            <tr className="border-b border-[var(--border-hairline)] text-[11px] uppercase tracking-wider text-[var(--text-tertiary)]">
              <th className="py-2.5 px-4 font-medium">代理名称</th>
              <th className="py-2.5 px-4 font-medium">地址</th>
              <th className="py-2.5 px-4 font-medium">绑定账号密度</th>
              <th className="py-2.5 px-4 font-medium text-right">操作</th>
            </tr>
          </thead>
          <tbody className="divide-y divide-[var(--border-hairline)]">
            {proxies.map((p) => {
              const cnt = p.account_count ?? 0;
              const highDensity = cnt > 5;
              return (
                <tr key={p.id} className="hover:bg-[var(--bg-surface-hover)]">
                  <td className="py-3 px-4 font-medium">{p.name}</td>
                  <td className="py-3 px-4 font-mono-num text-[12px]">{p.protocol}://{p.host}:{p.port}</td>
                  <td className="py-3 px-4">
                    <span className={`inline-flex items-center gap-1.5 px-2.5 py-0.5 rounded-full text-[12px] font-mono-num ${highDensity ? 'bg-[var(--sem-amber-bg)] text-[var(--sem-amber)] font-semibold' : 'bg-[var(--bg-surface-alt)] text-[var(--text-secondary)]'}`}>
                      {highDensity && <AlertTriangle className="w-3.5 h-3.5" />}
                      {cnt} / 5 账号
                    </span>
                  </td>
                  <td className="py-3 px-4 text-right">
                    <button
                      type="button"
                      onClick={async () => {
                        if (!confirm('确认删除该代理？')) return;
                        await apiFetch(`/api/v1/admin/proxies/${p.id}`, { method: 'DELETE' });
                        qc.invalidateQueries({ queryKey: ['admin-proxies'] });
                      }}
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
    </div>
  );
}
