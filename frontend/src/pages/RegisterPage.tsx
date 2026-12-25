import { useEffect, useState, type FormEvent } from 'react';
import { useQuery } from '@tanstack/react-query';
import { CheckCircle2, Lock, Mail, Send, User } from 'lucide-react';
import { apiFetch, setStoredToken } from '../api/client';
import type { PublicSettings, UserProfile } from '../types';

interface RegisterPageProps {
  onSuccess: (user: UserProfile) => void;
  onGoLogin: () => void;
}

export function RegisterPage({ onSuccess, onGoLogin }: RegisterPageProps) {
  const [email, setEmail] = useState('');
  const [username, setUsername] = useState('');
  const [password, setPassword] = useState('');
  const [verificationCode, setVerificationCode] = useState('');
  const [countdown, setCountdown] = useState(0);
  const [sendingOtp, setSendingOtp] = useState(false);
  const [otpHint, setOtpHint] = useState<string | null>(null);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);

  // Dynamically read allowed registration email domains from DB settings (NEVER hardcoded!)
  const { data: settings } = useQuery<PublicSettings>({
    queryKey: ['public-settings'],
    queryFn: () => apiFetch<PublicSettings>('/api/v1/settings/public', { skipAuth: true }),
    staleTime: 60_000,
  });

  useEffect(() => {
    if (countdown <= 0) return;
    const t = setTimeout(() => setCountdown((c) => c - 1), 1000);
    return () => clearTimeout(t);
  }, [countdown]);

  const allowedDomains = settings?.allowed_email_domains ?? [];
  const registrationOpen = settings
    ? settings.registration_enabled && allowedDomains.length > 0
    : false;

  const handleSendOtp = async () => {
    setSendingOtp(true);
    setError(null);
    setOtpHint(null);
    try {
      await apiFetch<{ sent: boolean }>('/api/v1/auth/send-verify-code', {
        method: 'POST',
        skipAuth: true,
        body: JSON.stringify({ email: email.trim(), purpose: 'register' }),
      });
      setCountdown(60);
      setOtpHint('验证码已发送，10 分钟内有效（若处于开发模式请查看服务端日志）');
    } catch (err) {
      setError(err instanceof Error ? err.message : '发送验证码失败');
    } finally {
      setSendingOtp(false);
    }
  };

  const handleSubmit = async (e: FormEvent) => {
    e.preventDefault();
    setLoading(true);
    setError(null);
    try {
      const res = await apiFetch<{ token: string; user: UserProfile }>('/api/v1/auth/register', {
        method: 'POST',
        skipAuth: true,
        body: JSON.stringify({
          email: email.trim(),
          username: username.trim() || undefined,
          password,
          verification_code: verificationCode.trim(),
        }),
      });
      setStoredToken(res.token);
      onSuccess(res.user);
    } catch (err) {
      setError(err instanceof Error ? err.message : '注册失败');
    } finally {
      setLoading(false);
    }
  };

  return (
    <div className="max-w-md mx-auto pt-6">
      <div className="g-card p-7 flex flex-col gap-5">
        <div>
          <h1 className="text-[22px] font-semibold tracking-tight">邮箱注册</h1>
          <p className="text-[13px] text-[var(--text-secondary)] mt-1">
            每个邮箱永久仅允许注册一个账号；注册后请选择所属团队。
          </p>
        </div>

        {settings && !registrationOpen ? (
          <div className="rounded-xl bg-[var(--sem-amber-bg)] text-[var(--sem-amber)] p-3.5 text-[13px]">
            当前未开放自助注册（管理员尚未在系统设置中配置允许注册的邮箱域名白名单）。请联系管理员。
          </div>
        ) : (
          allowedDomains.length > 0 && (
            <div className="rounded-xl bg-[var(--brand-pill-bg)] text-[var(--brand-pill-text)] px-3.5 py-2.5 text-[12px] flex items-center gap-2">
              <CheckCircle2 className="w-4 h-4 shrink-0" />
              <span>
                当前仅支持以下企业邮箱域名注册：
                <strong className="font-mono-num ml-1">
                  {allowedDomains.map((d) => `@${d}`).join(', ')}
                </strong>
              </span>
            </div>
          )
        )}

        <form onSubmit={handleSubmit} className="flex flex-col gap-3.5">
          <div className="flex flex-col gap-1">
            <label htmlFor="reg-email" className="text-[12px] font-medium text-[var(--text-secondary)]">企业邮箱</label>
            <div className="flex gap-2">
              <div className="relative flex-1">
                <Mail className="w-4 h-4 text-[var(--text-tertiary)] absolute left-3 top-1/2 -translate-y-1/2" />
                <input
                  id="reg-email"
                  type="email"
                  autoComplete="email"
                  required
                  disabled={!registrationOpen}
                  value={email}
                  onChange={(e) => setEmail(e.target.value)}
                  placeholder={allowedDomains[0] ? `name@${allowedDomains[0]}` : 'name@company.com'}
                  className="g-input w-full pl-9"
                />
              </div>
              <button
                type="button"
                disabled={!registrationOpen || sendingOtp || countdown > 0 || !email.includes('@')}
                onClick={handleSendOtp}
                className="g-btn-tonal px-3.5 text-[12px] inline-flex items-center gap-1 disabled:opacity-50 cursor-pointer shrink-0"
              >
                <Send className="w-3.5 h-3.5" />
                {countdown > 0 ? `${countdown}s` : '获取验证码'}
              </button>
            </div>
          </div>

          {otpHint && (
            <div className="text-[12px] text-[var(--sem-green)] bg-[var(--sem-green-bg)] px-3 py-2 rounded-lg">
              {otpHint}
            </div>
          )}

          <div className="flex flex-col gap-1">
            <label htmlFor="reg-otp" className="text-[12px] font-medium text-[var(--text-secondary)]">6 位邮箱验证码</label>
            <input
              id="reg-otp"
              type="text"
              inputMode="numeric"
              autoComplete="one-time-code"
              required
              disabled={!registrationOpen}
              maxLength={6}
              value={verificationCode}
              onChange={(e) => setVerificationCode(e.target.value)}
              placeholder="输入 6 位数字验证码"
              className={`g-input font-mono-num ${verificationCode ? 'tracking-widest' : ''}`}
            />
          </div>

          <div className="flex flex-col gap-1">
            <label htmlFor="reg-username" className="text-[12px] font-medium text-[var(--text-secondary)]">显示名称（可选）</label>
            <div className="relative">
              <User className="w-4 h-4 text-[var(--text-tertiary)] absolute left-3 top-1/2 -translate-y-1/2" />
              <input
                id="reg-username"
                type="text"
                autoComplete="name"
                disabled={!registrationOpen}
                value={username}
                onChange={(e) => setUsername(e.target.value)}
                placeholder="默认取邮箱前缀"
                className="g-input w-full pl-9"
              />
            </div>
          </div>

          <div className="flex flex-col gap-1">
            <label htmlFor="reg-password" className="text-[12px] font-medium text-[var(--text-secondary)]">设置密码（8–128 位）</label>
            <div className="relative">
              <Lock className="w-4 h-4 text-[var(--text-tertiary)] absolute left-3 top-1/2 -translate-y-1/2" />
              <input
                id="reg-password"
                type="password"
                autoComplete="new-password"
                required
                minLength={8}
                maxLength={128}
                disabled={!registrationOpen}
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
            disabled={!registrationOpen || loading}
            className="g-btn-primary py-2.5 text-[14px] mt-1 disabled:opacity-50 cursor-pointer"
          >
            {loading ? '正在注册…' : '完成注册'}
          </button>
        </form>

        <div className="text-[13px] text-center text-[var(--text-secondary)]">
          已有账号？{' '}
          <button
            type="button"
            onClick={onGoLogin}
            className="text-[var(--brand-primary)] font-medium hover:underline cursor-pointer"
          >
            直接登录
          </button>
        </div>
      </div>
    </div>
  );
}
