import { useState, type FormEvent } from 'react';
import { useQuery, useQueryClient } from '@tanstack/react-query';
import { Check, Plus, RotateCcw, Shield, Trash2 } from 'lucide-react';
import { apiFetch } from '../api/client';
import { QuotaBar } from '../components/QuotaBar';
import type { GroupItem, TeamItem } from '../types';
import { parseLimit, toNum } from '../utils/format';

export function AdminTeamsUsersPage({ mode }: { mode: 'teams' | 'users' }) {
  const qc = useQueryClient();
  const [teamName, setTeamName] = useState('');
  const [teamSlug, setTeamSlug] = useState('');
  const [joinPolicy, setJoinPolicy] = useState('approval');
  const [default7d, setDefault7d] = useState('50');
  const [defaultGroupId, setDefaultGroupId] = useState('');
  const [err, setErr] = useState<string | null>(null);

  const [editUserId, setEditUserId] = useState<number | null>(null);
  const [q5, setQ5] = useState('');
  const [q1, setQ1] = useState('');
  const [q7, setQ7] = useState('');
  const [conc, setConc] = useState('5');

  const { data: teams = [] } = useQuery<TeamItem[]>({
    queryKey: ['admin-teams'],
    queryFn: async () => (await apiFetch<{ teams: TeamItem[] }>('/api/v1/admin/teams')).teams ?? [],
  });

  const { data: groups = [] } = useQuery<GroupItem[]>({
    queryKey: ['admin-groups'],
    queryFn: async () => (await apiFetch<{ groups: GroupItem[] }>('/api/v1/admin/groups')).groups ?? [],
  });

  const { data: users = [] } = useQuery<Array<Record<string, unknown>>>({
    queryKey: ['admin-users'],
    queryFn: async () => (await apiFetch<{ users: Array<Record<string, unknown>> }>('/api/v1/admin/users')).users ?? [],
  });

  const createTeam = async (e: FormEvent) => {
    e.preventDefault();
    setErr(null);
    try {
      const gid = defaultGroupId ? Number(defaultGroupId) : groups[0]?.id;
      await apiFetch('/api/v1/admin/teams', {
        method: 'POST',
        body: JSON.stringify({
          name: teamName.trim(),
          slug: teamSlug.trim() || teamName.trim().toLowerCase().replace(/[^a-z0-9]+/g, '-'),
          join_policy: joinPolicy,
          default_quota_7d: default7d.trim() || '0',
          default_concurrency: 5,
          default_group_id: gid ?? null,
          group_ids: gid ? [gid] : [],
        }),
      });
      setTeamName('');
      setTeamSlug('');
      qc.invalidateQueries({ queryKey: ['admin-teams'] });
    } catch (ex) {
      setErr(ex instanceof Error ? ex.message : '创建团队失败');
    }
  };

  const deleteTeam = async (id: number) => {
    if (!confirm('确认删除该团队？')) return;
    await apiFetch(`/api/v1/admin/teams/${id}`, { method: 'DELETE' });
    qc.invalidateQueries({ queryKey: ['admin-teams'] });
  };

  const approveMember = async (teamId: number, userId: number) => {
    await apiFetch(`/api/v1/admin/teams/${teamId}/members/${userId}/approve`, { method: 'POST' });
    qc.invalidateQueries({ queryKey: ['admin-users'] });
    qc.invalidateQueries({ queryKey: ['admin-teams'] });
  };

  const toggleTl = async (teamId: number, userId: number, currentRole: string) => {
    const nextRole = currentRole === 'tl' ? 'member' : 'tl';
    await apiFetch(`/api/v1/admin/teams/${teamId}/members/${userId}/role`, {
      method: 'PUT',
      body: JSON.stringify({ team_role: nextRole }),
    });
    qc.invalidateQueries({ queryKey: ['admin-users'] });
    qc.invalidateQueries({ queryKey: ['admin-teams'] });
  };

  const saveQuota = async (userId: number) => {
    await apiFetch(`/api/v1/admin/users/${userId}/quota`, {
      method: 'PUT',
      body: JSON.stringify({
        quota_limit_5h: q5.trim() === '' ? null : q5.trim(),
        quota_limit_1d: q1.trim() === '' ? null : q1.trim(),
        quota_limit_7d: q7.trim() === '' ? null : q7.trim(),
        concurrency_limit: Number(conc) || 5,
      }),
    });
    setEditUserId(null);
    qc.invalidateQueries({ queryKey: ['admin-users'] });
  };

  const resetUserQuota = async (userId: number) => {
    if (!confirm('确认原子清零该用户 5h / 1d / 7d 消耗？')) return;
    await apiFetch(`/api/v1/admin/users/${userId}/reset-quota`, { method: 'POST' });
    qc.invalidateQueries({ queryKey: ['admin-users'] });
  };

  const reassignTeam = async (userId: number, nextTeamId: string) => {
    await apiFetch(`/api/v1/admin/users/${userId}/team`, {
      method: 'PUT',
      body: JSON.stringify({ team_id: nextTeamId ? Number(nextTeamId) : null }),
    });
    qc.invalidateQueries({ queryKey: ['admin-users'] });
    qc.invalidateQueries({ queryKey: ['admin-teams'] });
  };

  if (mode === 'teams') {
    return (
      <div className="flex flex-col gap-6">
        <div>
          <h1 className="text-[22px] font-semibold tracking-tight">团队与 Team TL 管理</h1>
          <p className="text-[13px] text-[var(--text-secondary)] mt-0.5">
            创建团队、配置入队策略与默认路由池；在用户列表中一键指派团队 TL（只读超管视角）
          </p>
        </div>

        <form onSubmit={createTeam} className="g-card p-5 grid grid-cols-1 md:grid-cols-5 gap-3">
          <input required value={teamName} onChange={(e) => setTeamName(e.target.value)} placeholder="团队名称（如 SRE 团队）" className="g-input text-[13px]" />
          <input value={teamSlug} onChange={(e) => setTeamSlug(e.target.value)} placeholder="Slug（如 sre-core）" className="g-input text-[13px] font-mono-num" />
          <select value={joinPolicy} onChange={(e) => setJoinPolicy(e.target.value)} className="g-input text-[13px]">
            <option value="approval">需管理员审批</option>
            <option value="open">开放加入</option>
            <option value="closed">关闭自助加入</option>
          </select>
          <select value={defaultGroupId || (groups[0]?.id ? String(groups[0].id) : '')} onChange={(e) => setDefaultGroupId(e.target.value)} className="g-input text-[13px]">
            {groups.map((g) => <option key={g.id} value={g.id}>默认池：{g.name}</option>)}
          </select>
          <div className="flex gap-2">
            <input value={default7d} onChange={(e) => setDefault7d(e.target.value)} placeholder="默认 7d USD" className="g-input text-[13px] font-mono-num w-24" />
            <button type="submit" className="g-btn-primary px-4 py-2 text-[13px] inline-flex items-center gap-1 cursor-pointer flex-1 justify-center">
              <Plus className="w-4 h-4" /> 新建
            </button>
          </div>
          {err && <div className="md:col-span-5 text-[13px] text-[var(--sem-red)]">{err}</div>}
        </form>

        <div className="g-card overflow-x-auto">
          <table className="w-full text-left border-collapse text-[13px]">
            <thead>
              <tr className="border-b border-[var(--border-hairline)] text-[11px] uppercase tracking-wider text-[var(--text-tertiary)]">
                <th className="py-2.5 px-4 font-medium">团队</th>
                <th className="py-2.5 px-4 font-medium">入队策略</th>
                <th className="py-2.5 px-4 font-medium">默认 7d 额度</th>
                <th className="py-2.5 px-4 font-medium">成员 / TL / 待审批</th>
                <th className="py-2.5 px-4 font-medium text-right">操作</th>
              </tr>
            </thead>
            <tbody className="divide-y divide-[var(--border-hairline)]">
              {teams.map((t) => (
                <tr key={t.id} className="hover:bg-[var(--bg-surface-hover)]">
                  <td className="py-3 px-4">
                    <div className="font-medium">{t.name}</div>
                    <div className="font-mono-num text-[11px] text-[var(--text-tertiary)]">{t.slug}</div>
                  </td>
                  <td className="py-3 px-4 text-[12px]">{t.join_policy}</td>
                  <td className="py-3 px-4 font-mono-num">{t.default_quota_7d ?? '∞'} USD</td>
                  <td className="py-3 px-4 font-mono-num text-[12px]">
                    {t.member_count ?? 0} 人 · {t.tl_count ?? 0} TL ·{' '}
                    <span className={(t.pending_count ?? 0) > 0 ? 'text-[var(--sem-amber)] font-semibold' : ''}>
                      {t.pending_count ?? 0} 待批
                    </span>
                  </td>
                  <td className="py-3 px-4 text-right">
                    <button type="button" onClick={() => deleteTeam(t.id)} className="p-1.5 rounded-lg text-[var(--text-tertiary)] hover:text-[var(--sem-red)] cursor-pointer">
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
    <div className="flex flex-col gap-6">
      <div>
        <h1 className="text-[22px] font-semibold tracking-tight">用户、团队角色与额度管控</h1>
        <p className="text-[13px] text-[var(--text-secondary)] mt-0.5">
          配置 5h / 1d / 7d 限额（留空 = 不限，0 = 封禁）、并发上限、审批入队及一键设/撤 Team TL
        </p>
      </div>

      <div className="g-card overflow-x-auto">
        <table className="w-full text-left border-collapse text-[13px]">
          <thead>
            <tr className="border-b border-[var(--border-hairline)] text-[11px] uppercase tracking-wider text-[var(--text-tertiary)]">
              <th className="py-2.5 px-4 font-medium">用户</th>
              <th className="py-2.5 px-4 font-medium">团队与角色</th>
              <th className="py-2.5 px-4 font-medium min-w-[230px]">5h / 1d / 7d 消耗与限额</th>
              <th className="py-2.5 px-4 font-medium text-right">操作</th>
            </tr>
          </thead>
          <tbody className="divide-y divide-[var(--border-hairline)]">
            {users.map((u) => {
              const uid = Number(u.id);
              const tid = u.team_id ? Number(u.team_id) : null;
              const isEditing = editUserId === uid;
              return (
                <tr key={uid} className="hover:bg-[var(--bg-surface-hover)]">
                  <td className="py-3 px-4">
                    <div className="font-medium flex items-center gap-1.5">
                      {String(u.username ?? '')}
                      {u.role === 'admin' && (
                        <span className="text-[10px] px-1.5 py-0.5 rounded-full bg-[var(--brand-pill-bg)] text-[var(--brand-pill-text)]">Admin</span>
                      )}
                    </div>
                    <div className="font-mono-num text-[11px] text-[var(--text-tertiary)]">{String(u.email ?? '')}</div>
                  </td>
                  <td className="py-3 px-4">
                    <div className="flex flex-wrap items-center gap-1.5">
                      <select
                        value={tid ? String(tid) : ''}
                        onChange={(e) => reassignTeam(uid, e.target.value)}
                        className="g-input py-1 px-2 text-[12px]"
                      >
                        <option value="">未分配团队</option>
                        {teams.map((t) => <option key={t.id} value={t.id}>{t.name}</option>)}
                      </select>
                      {tid && u.join_status === 'pending' && (
                        <button type="button" onClick={() => approveMember(tid, uid)} className="g-btn-primary px-2.5 py-1 text-[11px] inline-flex items-center gap-1 cursor-pointer">
                          <Check className="w-3 h-3" /> 批准入队
                        </button>
                      )}
                      {tid && u.join_status === 'active' && (
                        <button
                          type="button"
                          onClick={() => toggleTl(tid, uid, String(u.team_role ?? 'member'))}
                          className={`px-2.5 py-1 rounded-full text-[11px] font-medium inline-flex items-center gap-1 cursor-pointer ${
                            u.team_role === 'tl'
                              ? 'bg-[var(--brand-pill-bg)] text-[var(--brand-pill-text)]'
                              : 'bg-[var(--bg-surface-alt)] text-[var(--text-secondary)]'
                          }`}
                        >
                          <Shield className="w-3 h-3" />
                          {u.team_role === 'tl' ? 'Team TL' : '设为 TL'}
                        </button>
                      )}
                    </div>
                  </td>
                  <td className="py-3 px-4">
                    {isEditing ? (
                      <div className="grid grid-cols-4 gap-1.5">
                        <input value={q5} onChange={(e) => setQ5(e.target.value)} placeholder="5h" className="g-input py-1 px-2 text-[12px] font-mono-num" />
                        <input value={q1} onChange={(e) => setQ1(e.target.value)} placeholder="1d" className="g-input py-1 px-2 text-[12px] font-mono-num" />
                        <input value={q7} onChange={(e) => setQ7(e.target.value)} placeholder="7d" className="g-input py-1 px-2 text-[12px] font-mono-num" />
                        <input value={conc} onChange={(e) => setConc(e.target.value)} placeholder="并发" className="g-input py-1 px-2 text-[12px] font-mono-num" />
                      </div>
                    ) : (
                      <div className="flex flex-col gap-1">
                        <QuotaBar compact label="5h" used={toNum(u.usage_5h as string)} limit={parseLimit(u.quota_limit_5h as string)} />
                        <QuotaBar compact label="1d" used={toNum(u.usage_1d as string)} limit={parseLimit(u.quota_limit_1d as string)} />
                        <QuotaBar compact label="7d" used={toNum(u.usage_7d as string)} limit={parseLimit(u.quota_limit_7d as string)} />
                      </div>
                    )}
                  </td>
                  <td className="py-3 px-4 text-right whitespace-nowrap">
                    {isEditing ? (
                      <div className="inline-flex gap-1.5">
                        <button type="button" onClick={() => saveQuota(uid)} className="g-btn-primary px-3 py-1 text-[12px] cursor-pointer">保存</button>
                        <button type="button" onClick={() => setEditUserId(null)} className="g-btn-outline px-3 py-1 text-[12px] cursor-pointer">取消</button>
                      </div>
                    ) : (
                      <div className="inline-flex gap-1.5">
                        <button
                          type="button"
                          onClick={() => {
                            setEditUserId(uid);
                            setQ5(u.quota_limit_5h ? String(u.quota_limit_5h) : '');
                            setQ1(u.quota_limit_1d ? String(u.quota_limit_1d) : '');
                            setQ7(u.quota_limit_7d ? String(u.quota_limit_7d) : '');
                            setConc(String(u.concurrency_limit ?? 5));
                          }}
                          className="g-btn-outline px-2.5 py-1 text-[12px] cursor-pointer"
                        >
                          调额
                        </button>
                        <button
                          type="button"
                          onClick={() => resetUserQuota(uid)}
                          className="g-btn-outline px-2.5 py-1 text-[12px] inline-flex items-center gap-1 cursor-pointer"
                          title="一键原子清零用量"
                        >
                          <RotateCcw className="w-3 h-3" /> 清零
                        </button>
                      </div>
                    )}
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
