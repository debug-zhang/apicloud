import { useEffect, useRef, useState, type FormEvent } from 'react';
import { Eye, EyeOff, Lock, Mail } from 'lucide-react';
import { apiFetch, setStoredToken } from '../api/client';
import type { UserProfile } from '../types';

interface LoginPageProps {
  onSuccess: (user: UserProfile) => void;
  onGoRegister: () => void;
}

export function LoginPage({ onSuccess, onGoRegister }: LoginPageProps) {
  const [email, setEmail] = useState('');
  const [password, setPassword] = useState('');
  const [showPassword, setShowPassword] = useState(false);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const mountedRef = useRef(true);
  const submittingRef = useRef(false);
  const abortRef = useRef<AbortController | null>(null);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      abortRef.current?.abort();
    };
  }, []);

  const handleSubmit = async (e: FormEvent) => {
    e.preventDefault();
    if (submittingRef.current) return;
    submittingRef.current = true;
    abortRef.current?.abort();
    const ctrl = new AbortController();
    abortRef.current = ctrl;
    setLoading(true);
    setError(null);
    try {
      const res = await apiFetch<{ token: string; user: UserProfile }>('/api/v1/auth/login', {
        method: 'POST',
        skipAuth: true,
        signal: ctrl.signal,
        body: JSON.stringify({ email: email.trim(), password }),
      });
      if (!mountedRef.current || ctrl.signal.aborted) return;
      setStoredToken(res.token);
      onSuccess(res.user);
    } catch (err) {
      if (!mountedRef.current || ctrl.signal.aborted) return;
      setError(err instanceof Error ? err.message : '登录失败，请检查邮箱和密码');
    } finally {
      if (abortRef.current === ctrl) {
        submittingRef.current = false;
        if (mountedRef.current) setLoading(false);
        abortRef.current = null;
      }
    }
  };

  return (
    <div className="g-auth-stage rounded-[22px] sm:rounded-[28px] border border-[var(--border-hairline)] min-h-[calc(100vh-9.5rem)] flex items-center justify-center p-3 sm:p-8">
      <div
        className="g-card g-modal-enter w-full max-w-md rounded-[22px] sm:rounded-[24px] p-5 sm:p-8 flex flex-col gap-6 bg-[var(--bg-surface)]/95 backdrop-blur-md"
        style={{ boxShadow: 'var(--shadow-elev)' }}
      >
        <div className="flex flex-col gap-2">
          <div className="flex items-center gap-2.5 mb-1">
            <img
              src="/favicon.svg"
              alt=""
              aria-hidden="true"
              className="w-9 h-9 rounded-[12px] shadow-xs"
            />
            <span className="text-[15px] font-semibold tracking-tight text-[var(--text-primary)]">
              APICloud
            </span>
          </div>
          <h1 className="text-[24px] font-semibold tracking-tight leading-tight">登录 APICloud</h1>
          <p className="text-[13px] text-[var(--text-secondary)]">
            使用注册邮箱与密码进入工作台或管理控制台
          </p>
        </div>

        <form onSubmit={handleSubmit} className="flex flex-col gap-4">
          <div className="flex flex-col gap-1.5">
            <label htmlFor="login-email" className="text-[12px] font-medium text-[var(--text-secondary)]">
              邮箱
            </label>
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
            <label htmlFor="login-password" className="text-[12px] font-medium text-[var(--text-secondary)]">
              密码
            </label>
            <div className="relative">
              <Lock className="w-4 h-4 text-[var(--text-tertiary)] absolute left-3 top-1/2 -translate-y-1/2" />
              <input
                id="login-password"
                type={showPassword ? 'text' : 'password'}
                required
                autoComplete="current-password"
                value={password}
                onChange={(e) => setPassword(e.target.value)}
                placeholder="••••••••"
                className="g-input w-full pl-9 pr-10"
              />
              <button
                type="button"
                aria-label={showPassword ? '隐藏密码' : '显示密码'}
                onClick={() => setShowPassword((v) => !v)}
                className="p-1.5 rounded-md text-[var(--text-tertiary)] hover:text-[var(--text-primary)] absolute right-2 top-1/2 -translate-y-1/2 cursor-pointer"
              >
                {showPassword ? <EyeOff className="w-4 h-4" /> : <Eye className="w-4 h-4" />}
              </button>
            </div>
          </div>

          {error && (
            <div role="alert" className="text-[13px] text-[var(--sem-red)] bg-[var(--sem-red-bg)] px-3 py-2 rounded-lg">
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
