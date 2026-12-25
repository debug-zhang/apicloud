import { useState, type FormEvent } from 'react';
import { Lock } from 'lucide-react';
import { apiFetch } from '../api/client';
import type { UserProfile } from '../types';

export function ProfilePage({ user }: { user: UserProfile }) {
  const [currentPassword, setCurrentPassword] = useState('');
  const [newPassword, setNewPassword] = useState('');
  const [saving, setSaving] = useState(false);
  const [msg, setMsg] = useState<{ type: 'ok' | 'err'; text: string } | null>(null);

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
        <h1 className="text-[22px] font-semibold tracking-tight">个人账号设置</h1>
        <p className="text-[13px] text-[var(--text-secondary)] mt-0.5">
          查看当前身份信息与所属团队，支持自主更新登录密码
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

      <form onSubmit={handleSubmit} className="g-card p-5 flex flex-col gap-4">
        <div className="flex items-center gap-2 text-[15px] font-semibold">
          <Lock className="w-4 h-4 text-[var(--brand-primary)]" />
          修改登录密码
        </div>
        <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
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
        <label className="flex flex-col gap-1 text-[12px] text-[var(--text-secondary)]">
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
