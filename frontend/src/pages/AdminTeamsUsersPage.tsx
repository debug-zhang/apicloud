import { useState, type FormEvent } from 'react';
import { useQuery, useQueryClient } from '@tanstack/react-query';
import { Check, Plus, RotateCcw, Shield, Trash2 } from 'lucide-react';
import { apiFetch } from '../api/client';
import { ConfirmDialog } from '../components/ConfirmDialog';
import { ModalDialog } from '../components/ModalDialog';
import { QuotaBar } from '../components/QuotaBar';
import { Switch } from '../components/Switch';
import { useToast } from '../components/ToastProvider';
import type { GroupItem, TeamItem } from '../types';
import { formatQuotaUsd, parseLimit, toNum } from '../utils/format';
import { META_STALE_TIME } from '../utils/prefetch';

export function AdminTeamsUsersPage({ mode }: { mode: 'teams' | 'users' }) {
  const qc = useQueryClient();
  const toast = useToast();
  const [teamName, setTeamName] = useState('');
  const [joinPolicy, setJoinPolicy] = useState('approval');
  const [joinCode, setJoinCode] = useState('');
  const [default7d, setDefault7d] = useState('50');
  const [defaultGroupId, setDefaultGroupId] = useState('');
  const [creatingTeam, setCreatingTeam] = useState(false);
  const [err, setErr] = useState<string | null>(null);

  const [editUserId, setEditUserId] = useState<number | null>(null);
  const [q1, setQ1] = useState('');
  const [q7, setQ7] = useState('');
  const [conc, setConc] = useState('5');
  const [editTeam, setEditTeam] = useState<TeamItem | null>(null);
  const [tName, setTName] = useState('');
  const [tDefaultGroupId, setTDefaultGroupId] = useState('');
  const [tQ1, setTQ1] = useState('');
  const [tQ7, setTQ7] = useState('');
  const [tConc, setTConc] = useState('5');
  const [tJoinPolicy, setTJoinPolicy] = useState('approval');
  const [tJoinCode, setTJoinCode] = useState('');
  const [tSyncMembers, setTSyncMembers] = useState(true);
  const [tSaving, setTSaving] = useState(false);
  const [confirmState, setConfirmState] = useState<{
    title: string;
    description: string;
    confirmLabel: string;
    danger?: boolean;
    onConfirm: () => Promise<void>;
  } | null>(null);
  const [confirmBusy, setConfirmBusy] = useState(false);

  const { data: teams = [], isError: teamsError, error: teamsErrObj, refetch: refetchTeams } = useQuery<TeamItem[]>({
    queryKey: ['admin-teams'],
    queryFn: async () => (await apiFetch<{ teams: TeamItem[] }>('/api/v1/admin/teams')).teams ?? [],
    staleTime: META_STALE_TIME,
  });

  const { data: groups = [] } = useQuery<GroupItem[]>({
    queryKey: ['admin-groups'],
    queryFn: async () => (await apiFetch<{ groups: GroupItem[] }>('/api/v1/admin/groups')).groups ?? [],
    enabled: mode === 'teams',
    staleTime: META_STALE_TIME,
  });

  const { data: users = [], isError: usersError, error: usersErrObj, refetch: refetchUsers } = useQuery<Array<Record<string, unknown>>>({
    queryKey: ['admin-users'],
    queryFn: async () => (await apiFetch<{ users: Array<Record<string, unknown>> }>('/api/v1/admin/users')).users ?? [],
    enabled: mode === 'users',
    staleTime: 30_000,
  });

  const createTeam = async (e: FormEvent) => {
    e.preventDefault();
    setErr(null);
    if (joinPolicy === 'join_code' && !joinCode.trim()) {
      setErr('选择「邀请码加入」策略时必须填写邀请码');
      return;
    }
    setCreatingTeam(true);
    try {
      const gid = defaultGroupId ? Number(defaultGroupId) : groups[0]?.id;
      await apiFetch('/api/v1/admin/teams', {
        method: 'POST',
        body: JSON.stringify({
          name: teamName.trim(),
          join_policy: joinPolicy,
          join_code: joinPolicy === 'join_code' ? joinCode.trim() : null,
          inherit_default_quota_on_open_join: true,
          default_quota_7d: default7d.trim() === '' ? null : default7d.trim(),
          default_concurrency: 5,
          default_group_id: gid ?? null,
          group_ids: gid ? [gid] : [],
        }),
      });
      setTeamName('');
      setJoinCode('');
      qc.invalidateQueries({ queryKey: ['admin-teams'] });
      toast.success('团队创建成功');
    } catch (ex) {
      setErr(ex instanceof Error ? ex.message : '创建团队失败');
    } finally {
      setCreatingTeam(false);
    }
  };

  const openTeamQuotaModal = (t: TeamItem) => {
    setEditTeam(t);
    setTName(t.name);
    setTDefaultGroupId(t.default_group_id ? String(t.default_group_id) : '');
    setTQ1(t.default_quota_1d != null && t.default_quota_1d !== '' ? String(Number(t.default_quota_1d)) : '');
    setTQ7(t.default_quota_7d != null && t.default_quota_7d !== '' ? String(Number(t.default_quota_7d)) : '');
    setTConc(String(t.default_concurrency ?? 5));
    setTJoinPolicy(t.join_policy);
    setTJoinCode('');
    setTSyncMembers(false);
  };

  const saveTeamQuota = async (e: FormEvent) => {
    e.preventDefault();
    if (!editTeam) return;
    const trimmedName = tName.trim();
    if (!trimmedName) {
      toast.error(new Error('团队名称不能为空'));
      return;
    }
    if (tJoinPolicy === 'join_code' && !tJoinCode.trim() && !editTeam.has_join_code) {
      toast.error(new Error('切换到「邀请码加入」策略时必须设置邀请码'));
      return;
    }
    setTSaving(true);
    try {
      const res = await apiFetch<{ synced_member_count?: number }>(`/api/v1/admin/teams/${editTeam.id}`, {
        method: 'PUT',
        body: JSON.stringify({
          name: trimmedName,
          default_group_id: tDefaultGroupId ? Number(tDefaultGroupId) : null,
          join_policy: tJoinPolicy,
          join_code: tJoinPolicy === 'join_code' && tJoinCode.trim() ? tJoinCode.trim() : undefined,
          default_quota_1d: tQ1.trim() === '' ? null : tQ1.trim(),
          default_quota_7d: tQ7.trim() === '' ? null : tQ7.trim(),
          default_concurrency: Number(tConc) || 5,
          sync_existing_members: tSyncMembers,
        }),
      });
      qc.invalidateQueries({ queryKey: ['admin-teams'] });
      qc.invalidateQueries({ queryKey: ['admin-users'] });
      const synced = res.synced_member_count ?? 0;
      toast.success(
        tSyncMembers
          ? `已更新团队「${trimmedName}」配置与默认额度，并同步至 ${synced} 名现有成员`
          : `已更新团队「${trimmedName}」配置与默认额度（仅影响新入队成员）`,
      );
      setEditTeam(null);
    } catch (ex) {
      toast.error(ex, '更新团队配置失败');
    } finally {
      setTSaving(false);
    }
  };

  const deleteTeam = (id: number, name: string) => {
    setConfirmState({
      title: '删除团队',
      description: `确认删除团队「${name}」？删除后该团队成员需重新分配团队。`,
      confirmLabel: '确认删除',
      danger: true,
      onConfirm: async () => {
        await apiFetch(`/api/v1/admin/teams/${id}`, { method: 'DELETE' });
        qc.invalidateQueries({ queryKey: ['admin-teams'] });
        qc.invalidateQueries({ queryKey: ['admin-users'] });
        qc.invalidateQueries({ queryKey: ['admin-keys'] });
        toast.success(`已删除团队「${name}」`);
      },
    });
  };

  const approveMember = async (teamId: number, userId: number) => {
    try {
      await apiFetch(`/api/v1/admin/teams/${teamId}/members/${userId}/approve`, { method: 'POST' });
      qc.invalidateQueries({ queryKey: ['admin-users'] });
      qc.invalidateQueries({ queryKey: ['admin-teams'] });
      toast.success('已批准成员入队');
    } catch (ex) {
      toast.error(ex, '审批入队失败');
    }
  };

  const toggleTl = async (teamId: number, userId: number, currentRole: string) => {
    try {
      const nextRole = currentRole === 'tl' ? 'member' : 'tl';
      await apiFetch(`/api/v1/admin/teams/${teamId}/members/${userId}/role`, {
        method: 'PUT',
        body: JSON.stringify({ team_role: nextRole }),
      });
      qc.invalidateQueries({ queryKey: ['admin-users'] });
      qc.invalidateQueries({ queryKey: ['admin-teams'] });
      toast.success(nextRole === 'tl' ? '已指派为 Team TL（只读超管视角）' : '已撤销 Team TL 角色');
    } catch (ex) {
      toast.error(ex, '更新团队角色失败');
    }
  };

  const saveQuota = async (userId: number) => {
    try {
      await apiFetch(`/api/v1/admin/users/${userId}/quota`, {
        method: 'PUT',
        body: JSON.stringify({
          quota_limit_1d: q1.trim() === '' ? null : q1.trim(),
          quota_limit_7d: q7.trim() === '' ? null : q7.trim(),
          concurrency_limit: Number(conc) || 5,
        }),
      });
      setEditUserId(null);
      qc.invalidateQueries({ queryKey: ['admin-users'] });
      toast.success('用户限额与并发上限已更新');
    } catch (ex) {
      toast.error(ex, '保存用户限额失败');
    }
  };

  const toggleSystemAdmin = (userId: number, email: string, currentRole: string) => {
    const promote = currentRole !== 'admin';
    setConfirmState({
      title: promote ? '授予超级管理员权限' : '撤销超级管理员权限',
      description: promote
        ? `确认将「${email}」设为超级管理员？授予后该用户将拥有全局团队、用户额度、OpenAI 账号池、代理与系统设置的完整读写权限。`
        : `确认取消「${email}」的超级管理员权限？撤销后该用户将立即降级为普通成员（实时生效）。`,
      confirmLabel: promote ? '确认设为超管' : '确认撤销超管',
      danger: !promote,
      onConfirm: async () => {
        await apiFetch(`/api/v1/admin/users/${userId}/role`, {
          method: 'PUT',
          body: JSON.stringify({ role: promote ? 'admin' : 'member' }),
        });
        qc.invalidateQueries({ queryKey: ['admin-users'] });
        toast.success(promote ? `已将「${email}」设为超级管理员` : `已取消「${email}」的超级管理员权限`);
      },
    });
  };

  const resetUserQuota = (userId: number, email: string) => {
    setConfirmState({
      title: '原子清零周期用量',
      description: `确认清零用户 ${email} 的 1d / 7d 当前周期用量？该操作通过 ABA 围栏实时生效，不影响历史账单与总限额。`,
      confirmLabel: '确认清零',
      danger: false,
      onConfirm: async () => {
        await apiFetch(`/api/v1/admin/users/${userId}/reset-quota`, { method: 'POST' });
        qc.invalidateQueries({ queryKey: ['admin-users'] });
        toast.success(`已清零 ${email} 的 1d / 7d 周期用量`);
      },
    });
  };

  const deleteUser = (userId: number, email: string) => {
    setConfirmState({
      title: '删除用户账号',
      description: `确认删除用户「${email}」？删除后将立即移出所属团队、吊销其名下全部 API Key 并阻止登录（历史调用记录与审计日志将保留）。`,
      confirmLabel: '确认删除',
      danger: true,
      onConfirm: async () => {
        await apiFetch(`/api/v1/admin/users/${userId}`, { method: 'DELETE' });
        qc.invalidateQueries({ queryKey: ['admin-users'] });
        qc.invalidateQueries({ queryKey: ['admin-teams'] });
        qc.invalidateQueries({ queryKey: ['admin-keys'] });
        toast.success(`已删除用户「${email}」`);
      },
    });
  };

  const reassignTeam = async (userId: number, nextTeamId: string) => {
    try {
      await apiFetch(`/api/v1/admin/users/${userId}/team`, {
        method: 'PUT',
        body: JSON.stringify({ team_id: nextTeamId ? Number(nextTeamId) : null }),
      });
      qc.invalidateQueries({ queryKey: ['admin-users'] });
      qc.invalidateQueries({ queryKey: ['admin-teams'] });
      qc.invalidateQueries({ queryKey: ['admin-keys'] });
      toast.success('已更新用户所属团队');
    } catch (ex) {
      toast.error(ex, '变更所属团队失败');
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

  if (mode === 'teams') {
    return (
      <div className="flex flex-col gap-6">
        <div>
          <h1 className="text-[22px] font-semibold tracking-tight">团队与 Team TL 管理</h1>
          <p className="text-[13px] text-[var(--text-secondary)] mt-0.5">
            创建团队、配置入队策略与默认路由池；在用户列表中一键指派团队 TL（只读超管视角）
          </p>
        </div>

        <form onSubmit={createTeam} className="g-card p-5 grid grid-cols-1 sm:grid-cols-2 lg:grid-cols-5 gap-3 items-end">
          <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
            团队名称
            <input required value={teamName} onChange={(e) => setTeamName(e.target.value)} placeholder="如 SRE 团队" className="g-input text-[13px]" />
          </label>
          <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
            入队策略
            <select value={joinPolicy} onChange={(e) => setJoinPolicy(e.target.value)} className="g-input text-[13px]">
              <option value="approval">需管理员审批</option>
              <option value="open">开放加入</option>
              <option value="join_code">邀请码加入</option>
              <option value="closed">关闭自助加入</option>
            </select>
          </label>
          {joinPolicy === 'join_code' && (
            <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
              团队邀请码
              <input required value={joinCode} onChange={(e) => setJoinCode(e.target.value)} placeholder="设置团队入队邀请码" className="g-input text-[13px] font-mono-num" />
            </label>
          )}
          <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
            默认路由池
            <select value={defaultGroupId || (groups[0]?.id ? String(groups[0].id) : '')} onChange={(e) => setDefaultGroupId(e.target.value)} className="g-input text-[13px]">
              {groups.map((g) => <option key={g.id} value={g.id}>{g.name}</option>)}
            </select>
          </label>
          <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
            新成员默认周限额 (USD / 7d)
            <input type="number" step="0.01" min="0" value={default7d} onChange={(e) => setDefault7d(e.target.value)} placeholder="如 50（留空不限）" className="g-input text-[13px] font-mono-num" />
          </label>
          <button type="submit" disabled={creatingTeam} className="g-btn-primary px-4 py-2 text-[13px] inline-flex items-center gap-1 cursor-pointer justify-center whitespace-nowrap disabled:opacity-50">
            <Plus className="w-4 h-4" /> {creatingTeam ? '创建中…' : '新建团队'}
          </button>
          {err && <div className="sm:col-span-2 lg:col-span-5 text-[13px] text-[var(--sem-red)]">{err}</div>}
        </form>

        <div className="g-card overflow-x-auto">
          <table className="w-full text-left border-collapse text-[13px]">
            <thead>
              <tr className="border-b border-[var(--border-hairline)] text-[11px] uppercase tracking-wider text-[var(--text-tertiary)]">
                <th className="py-2.5 px-4 font-medium">团队</th>
                <th className="py-2.5 px-4 font-medium">入队策略</th>
                <th className="py-2.5 px-4 font-medium">默认路由池</th>
                <th className="py-2.5 px-4 font-medium">默认 1d / 7d 额度</th>
                <th className="py-2.5 px-4 font-medium">成员 / TL / 待审批</th>
                <th className="py-2.5 px-4 font-medium text-right">操作</th>
              </tr>
            </thead>
            <tbody className="divide-y divide-[var(--border-hairline)]">
              {teamsError ? (
                <tr>
                  <td colSpan={6} className="py-10 text-center text-[var(--sem-red)]">
                    加载团队列表失败：{teamsErrObj instanceof Error ? teamsErrObj.message : '请重试'}{' '}
                    <button type="button" onClick={() => refetchTeams()} className="underline ml-2 cursor-pointer">
                      重试
                    </button>
                  </td>
                </tr>
              ) : teams.map((t) => (
                <tr key={t.id} className="hover:bg-[var(--bg-surface-hover)]">
                  <td className="py-3 px-4 font-medium">{t.name}</td>
                  <td className="py-3 px-4 text-[12px]">
                    <span className="px-2 py-0.5 rounded-full bg-[var(--bg-surface-alt)] text-[var(--text-secondary)]">
                      {t.join_policy === 'approval'
                        ? '需审批'
                        : t.join_policy === 'open'
                          ? '开放加入'
                          : t.join_policy === 'join_code'
                            ? '邀请码'
                            : '已关闭'}
                    </span>
                  </td>
                  <td className="py-3 px-4 text-[12px]">
                    {t.default_group_name ? (
                      <span className="px-2 py-0.5 rounded-md bg-[var(--brand-pill-bg)] text-[var(--brand-pill-text)] font-medium">
                        {t.default_group_name}
                      </span>
                    ) : (
                      <span
                        className="px-2 py-0.5 rounded-md bg-[var(--sem-red-bg)] text-[var(--sem-red)] font-medium"
                        title="默认路由池未配置或已被删除，成员将无法创建 API Key"
                      >
                        未分配（请编辑）
                      </span>
                    )}
                  </td>
                  <td className="py-3 px-4 font-mono-num text-[12px]">
                    1d: {formatQuotaUsd(t.default_quota_1d)} · 7d: {formatQuotaUsd(t.default_quota_7d)}
                  </td>
                  <td className="py-3 px-4 font-mono-num text-[12px]">
                    {t.member_count ?? 0} 人 · {t.tl_count ?? 0} TL ·{' '}
                    <span className={(t.pending_count ?? 0) > 0 ? 'text-[var(--sem-amber)] font-semibold' : ''}>
                      {t.pending_count ?? 0} 待批
                    </span>
                  </td>
                  <td className="py-3 px-4 text-right whitespace-nowrap">
                    <div className="inline-flex items-center gap-1.5">
                      <button
                        type="button"
                        onClick={() => openTeamQuotaModal(t)}
                        className="g-btn-outline px-2.5 py-1 text-[12px] cursor-pointer"
                      >
                        编辑 / 调额
                      </button>
                      <button
                        type="button"
                        aria-label="删除团队"
                        onClick={() => deleteTeam(t.id, t.name)}
                        className="p-1.5 rounded-lg text-[var(--text-tertiary)] hover:text-[var(--sem-red)] cursor-pointer"
                      >
                        <Trash2 className="w-4 h-4" />
                      </button>
                    </div>
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>

        <ModalDialog
          open={Boolean(editTeam)}
          onClose={() => setEditTeam(null)}
          title={`编辑团队与额度 — ${editTeam?.name ?? ''}`}
          ariaLabel="调整团队额度"
          maxWidth="max-w-lg"
          busy={tSaving}
          onSubmit={saveTeamQuota}
          footer={
            <>
              <button type="button" disabled={tSaving} onClick={() => setEditTeam(null)} className="g-btn-outline px-4 py-2 text-[13px] cursor-pointer">
                取消
              </button>
              <button type="submit" disabled={tSaving} className="g-btn-primary px-5 py-2 text-[13px] cursor-pointer disabled:opacity-50">
                {tSaving ? '保存中…' : '保存并生效'}
              </button>
            </>
          }
        >
          <div className="grid grid-cols-2 gap-3">
            <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
              团队名称
              <input
                required
                value={tName}
                onChange={(e) => setTName(e.target.value)}
                className="g-input text-[13px]"
              />
            </label>
            <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
              默认路由池
              <select
                value={tDefaultGroupId}
                onChange={(e) => setTDefaultGroupId(e.target.value)}
                className="g-input text-[13px]"
              >
                <option value="">未指定</option>
                {groups.map((g) => (
                  <option key={g.id} value={g.id}>
                    {g.name}
                  </option>
                ))}
              </select>
            </label>
            <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
              默认 1d 日限额 (USD)
              <input
                type="number"
                step="0.01"
                min="0"
                value={tQ1}
                onChange={(e) => setTQ1(e.target.value)}
                placeholder="留空不限，0=封禁"
                className="g-input text-[13px] font-mono-num"
              />
            </label>
            <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
              默认 7d 周限额 (USD)
              <input
                type="number"
                step="0.01"
                min="0"
                value={tQ7}
                onChange={(e) => setTQ7(e.target.value)}
                placeholder="留空不限，0=封禁"
                className="g-input text-[13px] font-mono-num"
              />
            </label>
            <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
              默认并发上限
              <input
                type="number"
                min="1"
                max="1000"
                value={tConc}
                onChange={(e) => setTConc(e.target.value)}
                className="g-input text-[13px] font-mono-num"
              />
            </label>
            <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
              入队策略
              <select value={tJoinPolicy} onChange={(e) => setTJoinPolicy(e.target.value)} className="g-input text-[13px]">
                <option value="approval">需管理员审批</option>
                <option value="open">开放加入</option>
                <option value="join_code">邀请码加入</option>
                <option value="closed">关闭自助加入</option>
              </select>
            </label>
            {tJoinPolicy === 'join_code' && (
              <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)] col-span-2">
                {editTeam?.has_join_code ? '重置邀请码（留空保持原邀请码）' : '团队邀请码（必填）'}
                <input
                  required={!editTeam?.has_join_code}
                  value={tJoinCode}
                  onChange={(e) => setTJoinCode(e.target.value)}
                  placeholder={editTeam?.has_join_code ? '留空保持当前邀请码' : '请输入新邀请码'}
                  className="g-input text-[13px] font-mono-num"
                />
              </label>
            )}
          </div>
          <div className="flex items-center justify-between gap-3 pt-2 border-t border-[var(--border-hairline)]">
            <div>
              <div className="text-[13px] font-medium">同步应用到该团队现有成员</div>
              <div className="text-[11px] text-[var(--text-secondary)]">
                {tSyncMembers
                  ? `警告：保存后将覆盖本团队现有 ${editTeam?.member_count ?? 0} 名成员的自定义 1d / 7d 限额与并发上限。`
                  : '默认关闭（仅影响后续新入队成员，保留现有成员自定义额度）。'}
              </div>
            </div>
            <Switch checked={tSyncMembers} onChange={setTSyncMembers} ariaLabel="同步应用到现有成员" />
          </div>
        </ModalDialog>

        {confirmDialogEl}
      </div>
    );
  }

  return (
    <div className="flex flex-col gap-6">
      <div>
        <h1 className="text-[22px] font-semibold tracking-tight">用户、团队角色与额度管控</h1>
        <p className="text-[13px] text-[var(--text-secondary)] mt-0.5">
          配置自然日 1d（00:00–23:59）/ 自然周 7d（周一 00:00–周日 23:59）限额（留空 = 不限，0 = 封禁）、并发上限、审批入队及一键设/撤 Team TL
        </p>
      </div>

      <div className="g-card overflow-x-auto">
        <table className="w-full text-left border-collapse text-[13px]">
          <thead>
            <tr className="border-b border-[var(--border-hairline)] text-[11px] uppercase tracking-wider text-[var(--text-tertiary)]">
              <th className="py-2.5 px-4 font-medium">用户</th>
              <th className="py-2.5 px-4 font-medium">团队与角色</th>
              <th className="py-2.5 px-4 font-medium min-w-[230px]">1d / 7d 消耗与限额</th>
              <th className="py-2.5 px-4 font-medium text-right">操作</th>
            </tr>
          </thead>
          <tbody className="divide-y divide-[var(--border-hairline)]">
            {usersError ? (
              <tr>
                <td colSpan={4} className="py-10 text-center text-[var(--sem-red)]">
                  加载用户列表失败：{usersErrObj instanceof Error ? usersErrObj.message : '请重试'}{' '}
                  <button type="button" onClick={() => refetchUsers()} className="underline ml-2 cursor-pointer">
                    重试
                  </button>
                </td>
              </tr>
            ) : users.map((u) => {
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
                      {u.status === 'disabled' && (
                        <span className="text-[10px] px-1.5 py-0.5 rounded-full bg-[var(--sem-red-bg)] text-[var(--sem-red)]">已停用</span>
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
                      <div className="grid grid-cols-3 gap-1.5">
                        <label className="flex flex-col gap-0.5 text-[10px] text-[var(--text-tertiary)]">
                          1d (USD)
                          <input value={q1} onChange={(e) => setQ1(e.target.value)} placeholder="不限" className="g-input py-1 px-2 text-[12px] font-mono-num" />
                        </label>
                        <label className="flex flex-col gap-0.5 text-[10px] text-[var(--text-tertiary)]">
                          7d (USD)
                          <input value={q7} onChange={(e) => setQ7(e.target.value)} placeholder="不限" className="g-input py-1 px-2 text-[12px] font-mono-num" />
                        </label>
                        <label className="flex flex-col gap-0.5 text-[10px] text-[var(--text-tertiary)]">
                          并发上限
                          <input value={conc} onChange={(e) => setConc(e.target.value)} placeholder="5" className="g-input py-1 px-2 text-[12px] font-mono-num" />
                        </label>
                      </div>
                    ) : (
                      <div className="flex flex-col gap-1">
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
                          onClick={() => toggleSystemAdmin(uid, String(u.email ?? ''), String(u.role ?? 'member'))}
                          className={`px-2.5 py-1 rounded-full text-[12px] inline-flex items-center gap-1 cursor-pointer ${
                            u.role === 'admin'
                              ? 'g-btn-tonal'
                              : 'g-btn-outline'
                          }`}
                          title={u.role === 'admin' ? '撤销超级管理员权限' : '授予超级管理员权限'}
                        >
                          <Shield className="w-3 h-3" />
                          {u.role === 'admin' ? '取消超管' : '设为超管'}
                        </button>
                        <button
                          type="button"
                          onClick={() => {
                            setEditUserId(uid);
                            setQ1(u.quota_limit_1d != null && u.quota_limit_1d !== '' ? String(Number(u.quota_limit_1d)) : '');
                            setQ7(u.quota_limit_7d != null && u.quota_limit_7d !== '' ? String(Number(u.quota_limit_7d)) : '');
                            setConc(String(u.concurrency_limit ?? 5));
                          }}
                          className="g-btn-outline px-2.5 py-1 text-[12px] cursor-pointer"
                        >
                          调额
                        </button>
                        <button
                          type="button"
                          onClick={() => resetUserQuota(uid, String(u.email ?? ''))}
                          className="g-btn-outline px-2.5 py-1 text-[12px] inline-flex items-center gap-1 cursor-pointer"
                          title="一键原子清零 1d / 7d 周期用量"
                        >
                          <RotateCcw className="w-3 h-3" /> 清零
                        </button>
                        <button
                          type="button"
                          aria-label="删除用户"
                          onClick={() => deleteUser(uid, String(u.email ?? ''))}
                          className="p-1.5 rounded-lg text-[var(--text-tertiary)] hover:text-[var(--sem-red)] cursor-pointer"
                          title="删除用户账号"
                        >
                          <Trash2 className="w-4 h-4" />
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
      {confirmDialogEl}
    </div>
  );
}
