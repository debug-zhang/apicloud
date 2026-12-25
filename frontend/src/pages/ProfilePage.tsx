import { useEffect, useState, type FormEvent } from 'react';
import { useQuery, useQueryClient } from '@tanstack/react-query';
import { ArrowLeftRight, Lock, User } from 'lucide-react';
import { apiFetch, saveMatchingAuthSnapshot, setStoredToken } from '../api/client';
import { ConfirmDialog } from '../components/ConfirmDialog';
import { useToast } from '../components/ToastProvider';
import type { TeamItem, UserProfile } from '../types';

export function ProfilePage({ user }: { user: UserProfile }) {
  const qc = useQueryClient();
  const toast = useToast();

  // Display name state
  const [username, setUsername] = useState(user.username);
  const [savingName, setSavingName] = useState(false);
  const [nameMsg, setNameMsg] = useState<{ type: 'ok' | 'err'; text: string } | null>(null);

  // Team switch state
  const [targetTeamId, setTargetTeamId] = useState('');
  const [joinCode, setJoinCode] = useState('');
  const [confirmSwitch, setConfirmSwitch] = useState(false);
  const [switchingTeam, setSwitchingTeam] = useState(false);

  // Password state
  const [currentPassword, setCurrentPassword] = useState('');
  const [newPassword, setNewPassword] = useState('');
  const [saving, setSaving] = useState(false);
  const [msg, setMsg] = useState<{ type: 'ok' | 'err'; text: string } | null>(null);

  const { data: joinableTeams = [] } = useQuery<TeamItem[]>({
    queryKey: ['joinable-teams'],
    queryFn: async () => (await apiFetch<{ teams: TeamItem[] }>('/api/v1/teams/joinable')).teams ?? [],
  });

  useEffect(() => {
    setUsername(user.username);
  }, [user.username]);

  const otherTeams = joinableTeams.filter(
    (t) => !(user.team?.join_status === 'active' && user.team.team_id === t.id),
  );
  const selectedTeam = otherTeams.find((t) => String(t.id) === targetTeamId) ?? null;

  const handleUpdateName = async (e: FormEvent) => {
    e.preventDefault();
    const trimmed = username.trim();
    if (!trimmed) {
      setNameMsg({ type: 'err', text: '展示名称不能为空' });
      return;
    }
    setSavingName(true);
    setNameMsg(null);
    try {
      const updated = await apiFetch<UserProfile>('/api/v1/auth/profile', {
        method: 'PUT',
        body: JSON.stringify({ username: trimmed }),
      });
      saveMatchingAuthSnapshot(updated);
      qc.setQueryData(['auth-me'], updated);
      qc.invalidateQueries({ queryKey: ['auth-me'] });
      qc.invalidateQueries({ queryKey: ['team-members'] });
      qc.invalidateQueries({ queryKey: ['admin-users'] });
      setNameMsg({ type: 'ok', text: '展示名已更新成功' });
    } catch (err) {
      setNameMsg({ type: 'err', text: err instanceof Error ? err.message : '修改展示名失败' });
    } finally {
      setSavingName(false);
    }
  };

  const executeSwitchTeam = async () => {
    if (!selectedTeam) return;
    setSwitchingTeam(true);
    try {
      const res = await apiFetch<{ join_status: string; user?: UserProfile }>('/api/v1/me/switch-team', {
        method: 'POST',
        body: JSON.stringify({
          team_id: selectedTeam.id,
          join_code: selectedTeam.join_policy === 'join_code' ? joinCode.trim() : undefined,
        }),
      });
      if (res.user) {
        saveMatchingAuthSnapshot(res.user);
        qc.setQueryData(['auth-me'], res.user);
      }
      qc.invalidateQueries({ queryKey: ['auth-me'] });
      qc.invalidateQueries({ queryKey: ['member-keys'] });
      qc.invalidateQueries({ queryKey: ['member-groups'] });
      qc.invalidateQueries({ queryKey: ['member-dashboard'] });
      setTargetTeamId('');
      setJoinCode('');
      setConfirmSwitch(false);
      if (res.join_status === 'active') {
        toast.success(`已成功切换至团队「${selectedTeam.name}」`);
      } else {
        toast.success(`已退出原团队并提交「${selectedTeam.name}」入队申请，请等待管理员审批`);
      }
    } catch (ex) {
      toast.error(ex, '切换团队失败');
    } finally {
      setSwitchingTeam(false);
    }
  };

  const handleSubmit = async (e: FormEvent) => {
    e.preventDefault();
    setSaving(true);
    setMsg(null);
    try {
      const res = await apiFetch<{ updated: boolean; token?: string }>('/api/v1/auth/password', {
        method: 'PUT',
        body: JSON.stringify({
          current_password: currentPassword,
          new_password: newPassword,
        }),
      });
      // Backend rotates token_version on password change (F-033); persist the fresh JWT so this session stays active.
      if (res.token) {
        setStoredToken(res.token);
        saveMatchingAuthSnapshot(user);
      }
      setCurrentPassword('');
      setNewPassword('');
      setMsg({ type: 'ok', text: '密码已更新成功，其他设备的旧会话已自动失效' });
    } catch (err) {
      setMsg({ type: 'err', text: err instanceof Error ? err.message : '修改密码失败' });
    } finally {
      setSaving(false);
    }
  };

  return (
    <div className="max-w-xl flex flex-col gap-6">
      <div>
        <h1 className="text-[22px] font-semibold tracking-tight">个人设置</h1>
        <p className="text-[13px] text-[var(--text-secondary)] mt-0.5">
          查看当前身份信息与所属团队，支持自主修改展示名、切换团队与更新登录密码
        </p>
      </div>

      <div className="g-card p-5 grid grid-cols-2 gap-4 text-[13px]">
        <div>
          <div className="text-[11px] text-[var(--text-tertiary)]">注册邮箱（唯一）</div>
          <div className="font-mono-num font-medium mt-0.5">{user.email}</div>
        </div>
        <div>
          <div className="text-[11px] text-[var(--text-tertiary)]">角色</div>
          <div className="font-medium mt-0.5">
            {user.role === 'admin'
              ? '超级管理员'
              : user.team?.team_role === 'tl'
                ? '普通用户 + 团队 TL（只读）'
                : '普通用户'}
          </div>
        </div>
        <div>
          <div className="text-[11px] text-[var(--text-tertiary)]">所属团队</div>
          <div className="font-medium mt-0.5">
            {user.team?.team_name
              ? `${user.team.team_name}${user.team.join_status === 'pending' ? '（待审批）' : ''}`
              : '未加入'}
          </div>
        </div>
        <div>
          <div className="text-[11px] text-[var(--text-tertiary)]">并发上限</div>
          <div className="font-mono-num font-medium mt-0.5">{user.concurrency_limit}</div>
        </div>
      </div>

      <form onSubmit={handleUpdateName} className="g-card p-5 flex flex-col gap-4">
        <div className="flex items-center gap-2 text-[15px] font-semibold">
          <User className="w-4 h-4 text-[var(--brand-primary)]" />
          修改展示名
        </div>
        <label htmlFor="profile-username" className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
          展示名称（1–64 个字符）
          <input
            id="profile-username"
            type="text"
            autoComplete="name"
            required
            maxLength={64}
            value={username}
            onChange={(e) => setUsername(e.target.value)}
            placeholder="输入新的展示名称"
            className="g-input text-[13px]"
          />
        </label>
        {nameMsg && (
          <div
            className={`text-[13px] px-3 py-2 rounded-lg ${
              nameMsg.type === 'ok'
                ? 'bg-[var(--sem-green-bg)] text-[var(--sem-green)]'
                : 'bg-[var(--sem-red-bg)] text-[var(--sem-red)]'
            }`}
          >
            {nameMsg.text}
          </div>
        )}
        <button
          type="submit"
          disabled={savingName || username.trim() === '' || username.trim() === user.username}
          className="g-btn-primary px-5 py-2 text-[13px] self-start disabled:opacity-50 cursor-pointer"
        >
          {savingName ? '保存中…' : '保存展示名'}
        </button>
      </form>

      <div className="g-card p-5 flex flex-col gap-4">
        <div className="flex items-center gap-2 text-[15px] font-semibold">
          <ArrowLeftRight className="w-4 h-4 text-[var(--brand-primary)]" />
          切换所属团队
        </div>
        <p className="text-[12px] text-[var(--text-secondary)]">
          退出当前团队并加入其他团队。若原团队为 TL 身份将自动卸任；仅属于旧团队专属路由池的 API Key 将被自动停用。
        </p>
        {otherTeams.length === 0 ? (
          <div className="text-[12px] text-[var(--text-tertiary)]">暂无其他可切换的团队</div>
        ) : (
          <div className="flex flex-col gap-3">
            <label htmlFor="profile-target-team" className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
              目标团队
              <select
                id="profile-target-team"
                value={targetTeamId}
                onChange={(e) => {
                  setTargetTeamId(e.target.value);
                  setJoinCode('');
                }}
                className="g-input text-[13px]"
              >
                <option value="">请选择要切换的团队…</option>
                {otherTeams.map((t) => (
                  <option key={t.id} value={t.id}>
                    {t.name}（
                    {t.join_policy === 'open'
                      ? '开放加入'
                      : t.join_policy === 'join_code'
                        ? '需邀请码'
                        : '需管理员审批'}
                    ）
                  </option>
                ))}
              </select>
            </label>
            {selectedTeam?.join_policy === 'join_code' && (
              <label htmlFor="profile-join-code" className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
                团队邀请码
                <input
                  id="profile-join-code"
                  type="text"
                  value={joinCode}
                  onChange={(e) => setJoinCode(e.target.value)}
                  placeholder="请输入目标团队邀请码"
                  className="g-input text-[13px]"
                />
              </label>
            )}
            <button
              type="button"
              disabled={!selectedTeam || (selectedTeam.join_policy === 'join_code' && !joinCode.trim())}
              onClick={() => setConfirmSwitch(true)}
              className="g-btn-outline px-4 py-2 text-[13px] self-start disabled:opacity-50 cursor-pointer"
            >
              退出当前团队并切换
            </button>
          </div>
        )}
      </div>

      <form onSubmit={handleSubmit} className="g-card p-5 flex flex-col gap-4">
        <div className="flex items-center gap-2 text-[15px] font-semibold">
          <Lock className="w-4 h-4 text-[var(--brand-primary)]" />
          修改登录密码
        </div>
        <label htmlFor="profile-current-password" className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
          当前密码
          <input
            id="profile-current-password"
            type="password"
            autoComplete="current-password"
            required
            value={currentPassword}
            onChange={(e) => setCurrentPassword(e.target.value)}
            placeholder="输入当前登录密码"
            className="g-input text-[13px]"
          />
        </label>
        <label htmlFor="profile-new-password" className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
          新密码（至少 8 位）
          <input
            id="profile-new-password"
            type="password"
            autoComplete="new-password"
            required
            minLength={8}
            maxLength={128}
            value={newPassword}
            onChange={(e) => setNewPassword(e.target.value)}
            placeholder="输入新密码（8–128 个字符）"
            className="g-input text-[13px]"
          />
        </label>
        {msg && (
          <div
            className={`text-[13px] px-3 py-2 rounded-lg ${
              msg.type === 'ok'
                ? 'bg-[var(--sem-green-bg)] text-[var(--sem-green)]'
                : 'bg-[var(--sem-red-bg)] text-[var(--sem-red)]'
            }`}
          >
            {msg.text}
          </div>
        )}
        <button
          type="submit"
          disabled={saving}
          className="g-btn-primary px-5 py-2 text-[13px] self-start disabled:opacity-50 cursor-pointer"
        >
          {saving ? '保存中…' : '更新密码'}
        </button>
      </form>

      <ConfirmDialog
        open={confirmSwitch && Boolean(selectedTeam)}
        title="确认切换所属团队"
        description={
          selectedTeam
            ? `确认退出当前团队并切换至「${selectedTeam.name}」？${
                selectedTeam.join_policy === 'approval'
                  ? '该团队需要管理员审批，提交后原团队活跃 API Key 将永久停用（审批通过后需重新创建），审批前暂不可使用。'
                  : '切换后将自动同步新团队默认额度与并发上限，仅属于旧团队专属路由池的 API Key 将永久停用（需在新团队重新创建）。'
              }`
            : ''
        }
        confirmLabel="确认切换"
        danger={selectedTeam?.join_policy === 'approval'}
        busy={switchingTeam}
        onConfirm={executeSwitchTeam}
        onCancel={() => setConfirmSwitch(false)}
      />
    </div>
  );
}
