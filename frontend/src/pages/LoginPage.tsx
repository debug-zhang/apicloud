import { useState, type FormEvent } from 'react';
import { Lock, Mail } from 'lucide-react';
import { apiFetch, setStoredToken } from '../api/client';
import type { UserProfile } from '../types';

interface LoginPageProps {
  onSuccess: (user: UserProfile) => void;
  onGoRegister: () => void;
}

export function LoginPage({ onSuccess, onGoRegister }: LoginPageProps) {
  const [email, setEmail] = useState('');
  const [password, setPassword] = useState('');
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const handleSubmit = async (e: FormEvent) => {
    e.preventDefault();
    setLoading(true);
    setError(null);
    try {
      const res = await apiFetch<{ token: string; user: UserProfile }>('/api/v1/auth/login', {
        method: 'POST',
        skipAuth: true,
        body: JSON.stringify({ email: email.trim(), password }),
      });
      setStoredToken(res.token);
      onSuccess(res.user);
    } catch (err) {
      setError(err instanceof Error ? err.message : '登录失败，请检查邮箱和密码');
    } finally {
      setLoading(false);
    }
  };

  return (
    <div className="max-w-md mx-auto pt-8">
      <div className="g-card p-7 flex flex-col gap-5">
        <div>
          <h1 className="text-[22px] font-semibold tracking-tight">登录 APICloud</h1>
          <p className="text-[13px] text-[var(--text-secondary)] mt-1">
            使用注册邮箱与密码进入工作台或管理控制台
          </p>
        </div>

        <form onSubmit={handleSubmit} className="flex flex-col gap-4">
          <div className="flex flex-col gap-1.5">
            <label htmlFor="login-email" className="text-[12px] font-medium text-[var(--text-secondary)]">邮箱</label>
            <div className="relative">
              <Mail className="w-4 h-4 text-[var(--text-tertiary)] absolute left-3 top-1/2 -translate-y-1/2" />
              <input
                id="login-email"
                type="email"
                required
                autoComplete="email"
                value={email}
                onChange={(e) => setEmail(e.target.value)}
                placeholder="name@company.com"
                className="g-input w-full pl-9"
              />
            </div>
          </div>

          <div className="flex flex-col gap-1.5">
            <label htmlFor="login-password" className="text-[12px] font-medium text-[var(--text-secondary)]">密码</label>
            <div className="relative">
              <Lock className="w-4 h-4 text-[var(--text-tertiary)] absolute left-3 top-1/2 -translate-y-1/2" />
              <input
                id="login-password"
                type="password"
                required
                autoComplete="current-password"
                value={password}
                onChange={(e) => setPassword(e.target.value)}
                placeholder="••••••••"
                className="g-input w-full pl-9"
              />
            </div>
          </div>

          {error && (
            <div className="text-[13px] text-[var(--sem-red)] bg-[var(--sem-red-bg)] px-3 py-2 rounded-lg">
              {error}
            </div>
          )}

          <button
            type="submit"
            disabled={loading}
            className="g-btn-primary py-2.5 text-[14px] disabled:opacity-50 cursor-pointer"
          >
            {loading ? '正在验证…' : '登录'}
          </button>
        </form>

        <div className="text-[13px] text-center text-[var(--text-secondary)]">
          还没有账号？{' '}
          <button
            type="button"
            onClick={onGoRegister}
            className="text-[var(--brand-primary)] font-medium hover:underline cursor-pointer"
          >
            使用企业邮箱注册
          </button>
        </div>
      </div>
    </div>
  );
}
