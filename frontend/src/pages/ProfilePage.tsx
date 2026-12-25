import { useEffect, useState, type FormEvent } from 'react';
import { useQueryClient } from '@tanstack/react-query';
import { Lock, User } from 'lucide-react';
import { apiFetch } from '../api/client';
import type { UserProfile } from '../types';

export function ProfilePage({ user }: { user: UserProfile }) {
  const qc = useQueryClient();
  const [username, setUsername] = useState(user.username);
  const [savingName, setSavingName] = useState(false);
  const [nameMsg, setNameMsg] = useState<{ type: 'ok' | 'err'; text: string } | null>(null);

  const [currentPassword, setCurrentPassword] = useState('');
  const [newPassword, setNewPassword] = useState('');
  const [saving, setSaving] = useState(false);
  const [msg, setMsg] = useState<{ type: 'ok' | 'err'; text: string } | null>(null);

  useEffect(() => {
    setUsername(user.username);
  }, [user.username]);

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

  const handleSubmit = async (e: FormEvent) => {
    e.preventDefault();
    setSaving(true);
    setMsg(null);
    try {
      await apiFetch('/api/v1/auth/password', {
        method: 'PUT',
        body: JSON.stringify({
          current_password: currentPassword,
          new_password: newPassword,
        }),
      });
      setCurrentPassword('');
      setNewPassword('');
      setMsg({ type: 'ok', text: '密码已更新成功' });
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
          查看当前身份信息与所属团队，支持自主修改展示名与登录密码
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
          <div className="font-medium mt-0.5">{user.team?.team_name || '未加入'}</div>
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
            value={newPassword}
            onChange={(e) => setNewPassword(e.target.value)}
            placeholder="输入新密码（至少 8 位）"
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
    </div>
  );
}
