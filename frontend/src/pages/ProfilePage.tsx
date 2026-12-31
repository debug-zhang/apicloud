import { useEffect, useRef, useState, type FormEvent } from 'react';
import { useQuery, useQueryClient } from '@tanstack/react-query';
import { ArrowLeftRight, Eye, EyeOff, Lock, RefreshCw, User } from 'lucide-react';
import { apiFetch, getStoredToken, saveMatchingAuthSnapshot, setStoredToken } from '../api/client';
import { ConfirmDialog } from '../components/ConfirmDialog';
import { useToast } from '../components/ToastProvider';
import type { ApiKeyItem, TeamItem, UserProfile } from '../types';
import { type MemberKeysResponse, syncAuthMeQuotaFromKeysResponse } from '../utils/prefetch';

export function ProfilePage({
  user,
  onGoOnboarding,
}: {
  user: UserProfile;
  onGoOnboarding?: () => void;
}) {
  const qc = useQueryClient();
  const toast = useToast();

  // Display name state
  const [username, setUsername] = useState(user.username);
  const [usernameDirty, setUsernameDirty] = useState(false);
  const usernameEditSeqRef = useRef(0);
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
  const [showCurrentPw, setShowCurrentPw] = useState(false);
  const [showNewPw, setShowNewPw] = useState(false);
  const [saving, setSaving] = useState(false);
  const [msg, setMsg] = useState<{ type: 'ok' | 'err'; text: string } | null>(null);

  const mountedRef = useRef(true);
  const savingNameRef = useRef(false);
  const switchingTeamRef = useRef(false);
  const savingPwRef = useRef(false);
  const nameAbortRef = useRef<AbortController | null>(null);
  const switchAbortRef = useRef<AbortController | null>(null);
  const pwAbortRef = useRef<AbortController | null>(null);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      nameAbortRef.current?.abort();
      switchAbortRef.current?.abort();
      pwAbortRef.current?.abort();
    };
  }, []);

  const hasToken = Boolean(getStoredToken());

  const {
    data: joinableTeams = [],
    isLoading: teamsLoading,
    isError: teamsError,
    error: teamsErrObj,
    refetch: refetchTeams,
  } = useQuery<TeamItem[]>({
    queryKey: ['joinable-teams'],
    queryFn: async ({ signal }) =>
      (await apiFetch<{ teams: TeamItem[] }>('/api/v1/teams/joinable', { signal })).teams ?? [],
    enabled: hasToken,
  });

  // Load user's active keys when preparing to switch team so confirmation dialog lists affected keys (R2-170)
  const { data: myKeys = [] } = useQuery<ApiKeyItem[]>({
    queryKey: ['member-keys'],
    queryFn: async ({ signal }) => {
      const reqToken = getStoredToken();
      const res = await apiFetch<MemberKeysResponse>('/api/v1/me/keys', { signal });
      syncAuthMeQuotaFromKeysResponse(qc, reqToken, res);
      return res.keys ?? [];
    },
    enabled: hasToken && confirmSwitch,
  });

  useEffect(() => {
    if (!usernameDirty) {
      setUsername(user.username);
    }
  }, [user.username, usernameDirty]);

  // Exclude both current active team and current pending team (R2-114)
  const otherTeams = joinableTeams.filter((t) => user.team?.team_id !== t.id);
  const selectedTeam = otherTeams.find((t) => String(t.id) === targetTeamId) ?? null;
  const activeKeys = myKeys.filter((k) => k.status === 'active');

  useEffect(() => {
    if (
      !teamsLoading &&
      targetTeamId &&
      !joinableTeams.some((t) => user.team?.team_id !== t.id && String(t.id) === targetTeamId)
    ) {
      setTargetTeamId('');
      setJoinCode('');
      setConfirmSwitch(false);
    }
  }, [joinableTeams, targetTeamId, teamsLoading, user.team?.team_id]);

  const handleUpdateName = async (e: FormEvent) => {
    e.preventDefault();
    if (savingNameRef.current) return;
    const trimmed = username.trim();
    if (!trimmed) {
      setNameMsg({ type: 'err', text: '展示名称不能为空' });
      return;
    }
    const savedSeq = usernameEditSeqRef.current;
    const reqToken = getStoredToken();
    nameAbortRef.current?.abort();
    const ctrl = new AbortController();
    nameAbortRef.current = ctrl;
    savingNameRef.current = true;
    setSavingName(true);
    setNameMsg(null);
    try {
      const updated = await apiFetch<UserProfile>('/api/v1/auth/profile', {
        method: 'PUT',
        signal: ctrl.signal,
        body: JSON.stringify({ username: trimmed }),
      });
      if (!mountedRef.current || ctrl.signal.aborted || !reqToken || getStoredToken() !== reqToken) {
        return;
      }
      if (usernameEditSeqRef.current === savedSeq) {
        setUsernameDirty(false);
      }
      saveMatchingAuthSnapshot(updated, reqToken);
      qc.setQueryData(['auth-me'], updated);
      void qc.invalidateQueries({ queryKey: ['auth-me'] });
      void qc.invalidateQueries({ queryKey: ['team-members'] });
      void qc.invalidateQueries({ queryKey: ['admin-users'] });
      setNameMsg({ type: 'ok', text: '展示名已更新成功' });
    } catch (err) {
      if (!mountedRef.current || ctrl.signal.aborted || getStoredToken() !== reqToken) return;
      setNameMsg({ type: 'err', text: err instanceof Error ? err.message : '修改展示名失败' });
    } finally {
      if (nameAbortRef.current === ctrl) {
        savingNameRef.current = false;
        if (mountedRef.current) setSavingName(false);
      }
    }
  };

  const executeSwitchTeam = async () => {
    if (!selectedTeam || switchingTeamRef.current) return;
    const reqToken = getStoredToken();
    switchAbortRef.current?.abort();
    const ctrl = new AbortController();
    switchAbortRef.current = ctrl;
    switchingTeamRef.current = true;
    setSwitchingTeam(true);
    try {
      const res = await apiFetch<{
        join_status: string;
        disabled_key_count?: number;
        user?: UserProfile;
      }>('/api/v1/me/switch-team', {
        method: 'POST',
        signal: ctrl.signal,
        body: JSON.stringify({
          team_id: selectedTeam.id,
          join_code: selectedTeam.join_policy === 'join_code' ? joinCode.trim() : undefined,
        }),
      });
      if (!mountedRef.current || ctrl.signal.aborted || !reqToken || getStoredToken() !== reqToken) {
        return;
      }
      if (res.user) {
        saveMatchingAuthSnapshot(res.user, reqToken);
        qc.setQueryData(['auth-me'], res.user);
      }
      // Clear stale Team TL caches from previous team (R2-092)
      qc.removeQueries({
        predicate: (q) => typeof q.queryKey[0] === 'string' && q.queryKey[0].startsWith('team-'),
      });
      void qc.invalidateQueries({ queryKey: ['auth-me'] });
      void qc.invalidateQueries({ queryKey: ['member-keys'] });
      void qc.invalidateQueries({ queryKey: ['member-groups'] });
      void qc.invalidateQueries({ queryKey: ['member-dashboard'] });
      void qc.invalidateQueries({ queryKey: ['joinable-teams'] });
      setTargetTeamId('');
      setJoinCode('');
      setConfirmSwitch(false);
      const disabledHint =
        res.disabled_key_count && res.disabled_key_count > 0
          ? `（已同步停用 ${res.disabled_key_count} 把旧团队专属 Key）`
          : '';
      if (res.join_status === 'active') {
        toast.success(`已成功切换至团队「${selectedTeam.name}」${disabledHint}`);
      } else {
        toast.success(
          `已退出原团队并提交「${selectedTeam.name}」入队申请${disabledHint}，请等待管理员审批`,
        );
        onGoOnboarding?.();
      }
    } catch (ex) {
      if (mountedRef.current && !ctrl.signal.aborted && getStoredToken() === reqToken) {
        toast.error(ex, '切换团队失败');
      }
    } finally {
      if (switchAbortRef.current === ctrl) {
        switchingTeamRef.current = false;
        if (mountedRef.current) setSwitchingTeam(false);
      }
    }
  };

  const handleSubmit = async (e: FormEvent) => {
    e.preventDefault();
    if (savingPwRef.current) return;
    const pwLen = [...newPassword].length;
    if (pwLen < 8 || pwLen > 128) {
      setMsg({ type: 'err', text: '新密码长度需为 8 至 128 个字符' });
      return;
    }
    const reqToken = getStoredToken();
    pwAbortRef.current?.abort();
    const ctrl = new AbortController();
    pwAbortRef.current = ctrl;
    savingPwRef.current = true;
    setSaving(true);
    setMsg(null);
    try {
      const res = await apiFetch<{ updated: boolean; token?: string }>('/api/v1/auth/password', {
        method: 'PUT',
        signal: ctrl.signal,
        body: JSON.stringify({
          current_password: currentPassword,
          new_password: newPassword,
        }),
      });
      if (!mountedRef.current || ctrl.signal.aborted || !reqToken || getStoredToken() !== reqToken) {
        return;
      }
      const baseUser = qc.getQueryData<UserProfile>(['auth-me']) ?? user;
      const updatedUser: UserProfile = { ...baseUser, must_change_password: false };
      if (res.token) {
        setStoredToken(res.token);
        saveMatchingAuthSnapshot(updatedUser, res.token);
      } else {
        saveMatchingAuthSnapshot(updatedUser, reqToken);
      }
      qc.setQueryData(['auth-me'], updatedUser);
      setCurrentPassword('');
      setNewPassword('');
      setMsg({ type: 'ok', text: '密码已更新成功，其他设备的旧会话已自动失效' });
    } catch (err) {
      if (!mountedRef.current || ctrl.signal.aborted || getStoredToken() !== reqToken) return;
      setMsg({ type: 'err', text: err instanceof Error ? err.message : '修改密码失败' });
    } finally {
      if (pwAbortRef.current === ctrl) {
        savingPwRef.current = false;
        if (mountedRef.current) setSaving(false);
      }
    }
  };

  return (
    <div className="max-w-xl flex flex-col gap-6">
      <div>
        <h1 className="text-[24px] font-semibold tracking-tight">个人设置</h1>
        <p className="text-[13px] text-[var(--text-secondary)] mt-0.5">
          查看当前身份信息与所属团队，支持自主修改展示名、切换团队与更新登录密码
        </p>
      </div>

      <div className="g-card p-5 grid grid-cols-1 sm:grid-cols-2 gap-4 text-[13px]">
        <div className="min-w-0">
          <div className="text-[11px] text-[var(--text-tertiary)]">注册邮箱（唯一）</div>
          <div className="font-mono-num font-medium mt-0.5 break-all">{user.email}</div>
        </div>
        <div className="min-w-0">
          <div className="text-[11px] text-[var(--text-tertiary)]">角色</div>
          <div className="font-medium mt-0.5">
            {user.role === 'admin'
              ? '超级管理员'
              : user.team?.team_role === 'tl' && user.team.join_status === 'active'
                ? '团队 TL'
                : '普通用户'}
          </div>
        </div>
        <div className="min-w-0">
          <div className="text-[11px] text-[var(--text-tertiary)]">所属团队</div>
          <div className="font-medium mt-0.5 break-words">
            {user.team?.team_name
              ? `${user.team.team_name}${user.team.join_status === 'pending' ? '（待审批）' : ''}`
              : '未加入'}
          </div>
        </div>
        <div className="min-w-0">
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
            onChange={(e) => {
              usernameEditSeqRef.current += 1;
              setUsernameDirty(true);
              setUsername(e.target.value);
            }}
            placeholder="输入新的展示名称"
            className="g-input text-[13px]"
          />
        </label>
        {nameMsg && (
          <div
            role={nameMsg.type === 'err' ? 'alert' : 'status'}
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
        {teamsLoading ? (
          <div className="text-[12px] text-[var(--text-tertiary)]">正在加载可切换团队…</div>
        ) : teamsError ? (
          <div className="text-[12px] text-[var(--sem-red)] flex items-center gap-2">
            <span>加载团队列表失败：{teamsErrObj instanceof Error ? teamsErrObj.message : '请重试'}</span>
            <button
              type="button"
              onClick={() => void refetchTeams()}
              className="underline inline-flex items-center gap-1 cursor-pointer"
            >
              <RefreshCw className="w-3 h-3" />
              重试
            </button>
          </div>
        ) : otherTeams.length === 0 ? (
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
        <div className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
          <label htmlFor="profile-current-password">当前密码</label>
          <div className="relative">
            <input
              id="profile-current-password"
              type={showCurrentPw ? 'text' : 'password'}
              autoComplete="current-password"
              required
              value={currentPassword}
              onChange={(e) => setCurrentPassword(e.target.value)}
              placeholder="输入当前登录密码"
              className="g-input w-full pr-10 text-[13px]"
            />
            <button
              type="button"
              aria-label={showCurrentPw ? '隐藏当前密码' : '显示当前密码'}
              onClick={() => setShowCurrentPw((v) => !v)}
              className="p-1.5 rounded-md text-[var(--text-tertiary)] hover:text-[var(--text-primary)] absolute right-2 top-1/2 -translate-y-1/2 cursor-pointer"
            >
              {showCurrentPw ? <EyeOff className="w-4 h-4" /> : <Eye className="w-4 h-4" />}
            </button>
          </div>
        </div>
        <div className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
          <label htmlFor="profile-new-password">新密码（至少 8 位）</label>
          <div className="relative">
            <input
              id="profile-new-password"
              type={showNewPw ? 'text' : 'password'}
              autoComplete="new-password"
              required
              minLength={8}
              maxLength={128}
              value={newPassword}
              onChange={(e) => setNewPassword(e.target.value)}
              placeholder="输入新密码（8–128 个字符）"
              className="g-input w-full pr-10 text-[13px]"
            />
            <button
              type="button"
              aria-label={showNewPw ? '隐藏新密码' : '显示新密码'}
              onClick={() => setShowNewPw((v) => !v)}
              className="p-1.5 rounded-md text-[var(--text-tertiary)] hover:text-[var(--text-primary)] absolute right-2 top-1/2 -translate-y-1/2 cursor-pointer"
            >
              {showNewPw ? <EyeOff className="w-4 h-4" /> : <Eye className="w-4 h-4" />}
            </button>
          </div>
        </div>
        {msg && (
          <div
            role={msg.type === 'err' ? 'alert' : 'status'}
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
          selectedTeam ? (
            <div className="flex flex-col gap-2.5">
              <p>
                确认退出当前团队并切换至「<strong>{selectedTeam.name}</strong>」？
                {selectedTeam.join_policy === 'approval'
                  ? '该团队需要管理员审批，提交后原团队活跃 API Key 将永久停用，审批前暂不可使用。'
                  : '切换后将自动同步新团队默认额度与并发上限，仅属于旧团队专属路由池的 API Key 将永久停用。'}
              </p>
              {activeKeys.length > 0 && (
                <div className="rounded-lg bg-[var(--bg-surface-alt)] border border-[var(--border-hairline)] p-2.5 text-[12px]">
                  <div className="font-medium text-[var(--text-primary)] mb-1">
                    当前名下活跃 API Key（共 {activeKeys.length} 把，可能受影响）：
                  </div>
                  <ul className="space-y-0.5 max-h-28 overflow-y-auto font-mono-num text-[11px]">
                    {activeKeys.map((k) => (
                      <li key={k.id} className="truncate">
                        • {k.name} ({k.masked_key}) · {k.group_name}
                      </li>
                    ))}
                  </ul>
                </div>
              )}
            </div>
          ) : (
            ''
          )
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
