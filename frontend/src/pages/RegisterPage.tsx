import { useEffect, useRef, useState, type FormEvent } from 'react';
import { useQuery } from '@tanstack/react-query';
import { CheckCircle2, Eye, EyeOff, Lock, Mail, RefreshCw, Send, User } from 'lucide-react';
import { apiFetch, setStoredToken } from '../api/client';
import type { PublicSettings, UserProfile } from '../types';

interface RegisterPageProps {
  onSuccess: (user: UserProfile) => void;
  onGoLogin: () => void;
}

const ASCII_EMAIL_RE = /^[\x21-\x7e]+@[\x21-\x7e]+\.[\x21-\x7e]+$/;

export function RegisterPage({ onSuccess, onGoLogin }: RegisterPageProps) {
  const [email, setEmail] = useState('');
  const [username, setUsername] = useState('');
  const [password, setPassword] = useState('');
  const [showPassword, setShowPassword] = useState(false);
  const [verificationCode, setVerificationCode] = useState('');
  const [countdown, setCountdown] = useState(0);
  const [sendingOtp, setSendingOtp] = useState(false);
  const [otpHint, setOtpHint] = useState<string | null>(null);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const mountedRef = useRef(true);
  const sendingOtpRef = useRef(false);
  const submittingRef = useRef(false);
  const otpAbortRef = useRef<AbortController | null>(null);
  const submitAbortRef = useRef<AbortController | null>(null);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      otpAbortRef.current?.abort();
      submitAbortRef.current?.abort();
    };
  }, []);

  // Dynamically read allowed registration email domains from DB settings (NEVER hardcoded!)
  const {
    data: settings,
    isLoading: settingsLoading,
    isError: settingsError,
    error: settingsErrObj,
    refetch: refetchSettings,
  } = useQuery<PublicSettings>({
    queryKey: ['public-settings'],
    queryFn: ({ signal }) =>
      apiFetch<PublicSettings>('/api/v1/settings/public', { skipAuth: true, signal }),
    staleTime: 60_000,
  });

  useEffect(() => {
    if (countdown <= 0) return;
    const t = setTimeout(() => setCountdown((c) => c - 1), 1000);
    return () => clearTimeout(t);
  }, [countdown]);

  const allowedDomains = settings?.allowed_email_domains ?? [];
  const registrationEnabled = Boolean(settings?.registration_enabled);
  const registrationOpen = Boolean(settings && registrationEnabled && allowedDomains.length > 0);

  const validateEmailAgainstDomains = (rawEmail: string): string | null => {
    const trimmed = rawEmail.trim();
    if (!ASCII_EMAIL_RE.test(trimmed)) {
      return '请输入有效的纯 ASCII 邮箱地址';
    }
    const domain = trimmed.slice(trimmed.lastIndexOf('@') + 1).toLowerCase();
    if (
      allowedDomains.length > 0 &&
      !allowedDomains.some((d) => d.trim().toLowerCase() === domain)
    ) {
      return `仅允许使用以下企业邮箱域名注册：${allowedDomains.map((d) => `@${d}`).join(', ')}`;
    }
    return null;
  };

  const handleEmailChange = (nextEmail: string) => {
    if (nextEmail.trim().toLowerCase() !== email.trim().toLowerCase()) {
      setCountdown(0);
      setOtpHint(null);
    }
    setEmail(nextEmail);
  };

  const handleSendOtp = async () => {
    if (sendingOtpRef.current) return;
    const emailErr = validateEmailAgainstDomains(email);
    if (emailErr) {
      setError(emailErr);
      return;
    }
    sendingOtpRef.current = true;
    otpAbortRef.current?.abort();
    const ctrl = new AbortController();
    otpAbortRef.current = ctrl;
    setSendingOtp(true);
    setError(null);
    setOtpHint(null);
    try {
      await apiFetch<{ sent: boolean }>('/api/v1/auth/send-verify-code', {
        method: 'POST',
        skipAuth: true,
        signal: ctrl.signal,
        body: JSON.stringify({ email: email.trim(), purpose: 'register' }),
      });
      if (!mountedRef.current || ctrl.signal.aborted) return;
      setCountdown(60);
      setOtpHint('验证码已发送，10 分钟内有效（若处于开发模式请查看服务端日志）');
    } catch (err) {
      if (!mountedRef.current || ctrl.signal.aborted) return;
      setError(err instanceof Error ? err.message : '发送验证码失败');
    } finally {
      if (otpAbortRef.current === ctrl) {
        sendingOtpRef.current = false;
        if (mountedRef.current) setSendingOtp(false);
        otpAbortRef.current = null;
      }
    }
  };

  const handleSubmit = async (e: FormEvent) => {
    e.preventDefault();
    if (submittingRef.current || !registrationOpen) return;
    const emailErr = validateEmailAgainstDomains(email);
    if (emailErr) {
      setError(emailErr);
      return;
    }
    const otpClean = verificationCode.trim();
    if (!/^\d{6}$/.test(otpClean)) {
      setError('请输入 6 位纯数字邮箱验证码');
      return;
    }
    const pwLen = [...password].length;
    if (pwLen < 8 || pwLen > 128) {
      setError('密码长度需为 8 至 128 个字符');
      return;
    }
    if (username.trim().length > 64) {
      setError('显示名称不能超过 64 个字符');
      return;
    }

    submittingRef.current = true;
    submitAbortRef.current?.abort();
    const ctrl = new AbortController();
    submitAbortRef.current = ctrl;
    setLoading(true);
    setError(null);
    try {
      const res = await apiFetch<{ token: string; user: UserProfile }>('/api/v1/auth/register', {
        method: 'POST',
        skipAuth: true,
        signal: ctrl.signal,
        body: JSON.stringify({
          email: email.trim(),
          username: username.trim() || undefined,
          password,
          verification_code: otpClean,
        }),
      });
      if (!mountedRef.current || ctrl.signal.aborted) return;
      setStoredToken(res.token);
      onSuccess(res.user);
    } catch (err) {
      if (!mountedRef.current || ctrl.signal.aborted) return;
      setError(err instanceof Error ? err.message : '注册失败');
    } finally {
      if (submitAbortRef.current === ctrl) {
        submittingRef.current = false;
        if (mountedRef.current) setLoading(false);
        submitAbortRef.current = null;
      }
    }
  };

  return (
    <div className="g-auth-stage rounded-[22px] sm:rounded-[28px] border border-[var(--border-hairline)] min-h-[calc(100vh-9.5rem)] flex items-center justify-center p-3 sm:p-8">
      <div
        className="g-card g-modal-enter w-full max-w-md rounded-[22px] sm:rounded-[24px] p-5 sm:p-8 flex flex-col gap-5 bg-[var(--bg-surface)]/95 backdrop-blur-md"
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
          <h1 className="text-[24px] font-semibold tracking-tight leading-tight">邮箱注册</h1>
          <p className="text-[13px] text-[var(--text-secondary)]">
            每个邮箱永久仅允许注册一个账号；注册后请选择所属团队。
          </p>
        </div>

        {settingsLoading ? (
          <div className="rounded-xl bg-[var(--bg-surface-alt)] px-3.5 py-3 text-[13px] text-[var(--text-secondary)]">
            正在加载系统注册策略…
          </div>
        ) : settingsError ? (
          <div
            role="alert"
            className="rounded-xl bg-[var(--sem-red-bg)] text-[var(--sem-red)] p-3.5 text-[13px] flex items-center justify-between gap-2"
          >
            <span>
              加载注册策略失败：{settingsErrObj instanceof Error ? settingsErrObj.message : '服务暂不可达'}
            </span>
            <button
              type="button"
              onClick={() => void refetchSettings()}
              className="underline font-medium inline-flex items-center gap-1 shrink-0 cursor-pointer"
            >
              <RefreshCw className="w-3.5 h-3.5" />
              重试
            </button>
          </div>
        ) : !registrationEnabled ? (
          <div className="rounded-xl bg-[var(--sem-amber-bg)] text-[var(--sem-amber)] p-3.5 text-[13px]">
            管理员当前已关闭自助注册功能，如需开通账号请联系管理员。
          </div>
        ) : allowedDomains.length === 0 ? (
          <div className="rounded-xl bg-[var(--sem-amber-bg)] text-[var(--sem-amber)] p-3.5 text-[13px]">
            管理员尚未在系统设置中配置允许注册的邮箱域名白名单，暂无法自助注册，请联系管理员。
          </div>
        ) : (
          <div className="rounded-xl bg-[var(--brand-pill-bg)] text-[var(--brand-pill-text)] px-3.5 py-2.5 text-[12px] flex items-center gap-2">
            <CheckCircle2 className="w-4 h-4 shrink-0" />
            <span className="break-words">
              当前仅支持以下企业邮箱域名注册：
              <strong className="font-mono-num ml-1">
                {allowedDomains.map((d) => `@${d}`).join(', ')}
              </strong>
            </span>
          </div>
        )}

        <form onSubmit={handleSubmit} className="flex flex-col gap-3.5">
          <div className="flex flex-col gap-1">
            <label htmlFor="reg-email" className="text-[12px] font-medium text-[var(--text-secondary)]">
              企业邮箱
            </label>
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
                  onChange={(e) => handleEmailChange(e.target.value)}
                  placeholder={allowedDomains[0] ? `name@${allowedDomains[0]}` : 'name@company.com'}
                  className="g-input w-full pl-9"
                />
              </div>
              <button
                type="button"
                disabled={!registrationOpen || sendingOtp || countdown > 0 || !email.includes('@')}
                onClick={() => void handleSendOtp()}
                className="g-btn-tonal px-3.5 text-[12px] inline-flex items-center gap-1 disabled:opacity-50 cursor-pointer shrink-0"
              >
                <Send className="w-3.5 h-3.5" />
                {countdown > 0 ? `${countdown}s` : '获取验证码'}
              </button>
            </div>
          </div>

          {otpHint && (
            <div role="status" className="text-[12px] text-[var(--sem-green)] bg-[var(--sem-green-bg)] px-3 py-2 rounded-lg">
              {otpHint}
            </div>
          )}

          <div className="flex flex-col gap-1">
            <label htmlFor="reg-otp" className="text-[12px] font-medium text-[var(--text-secondary)]">
              6 位邮箱验证码
            </label>
            <input
              id="reg-otp"
              type="text"
              inputMode="numeric"
              pattern="[0-9]{6}"
              autoComplete="one-time-code"
              required
              disabled={!registrationOpen}
              maxLength={6}
              value={verificationCode}
              onChange={(e) => setVerificationCode(e.target.value.replace(/\D/g, '').slice(0, 6))}
              placeholder="输入 6 位数字验证码"
              className={`g-input font-mono-num ${verificationCode ? 'tracking-widest' : ''}`}
            />
          </div>

          <div className="flex flex-col gap-1">
            <label htmlFor="reg-username" className="text-[12px] font-medium text-[var(--text-secondary)]">
              显示名称（可选，最多 64 字符）
            </label>
            <div className="relative">
              <User className="w-4 h-4 text-[var(--text-tertiary)] absolute left-3 top-1/2 -translate-y-1/2" />
              <input
                id="reg-username"
                type="text"
                autoComplete="name"
                maxLength={64}
                disabled={!registrationOpen}
                value={username}
                onChange={(e) => setUsername(e.target.value)}
                placeholder="默认取邮箱前缀"
                className="g-input w-full pl-9"
              />
            </div>
          </div>

          <div className="flex flex-col gap-1">
            <label htmlFor="reg-password" className="text-[12px] font-medium text-[var(--text-secondary)]">
              设置密码（8–128 位）
            </label>
            <div className="relative">
              <Lock className="w-4 h-4 text-[var(--text-tertiary)] absolute left-3 top-1/2 -translate-y-1/2" />
              <input
                id="reg-password"
                type={showPassword ? 'text' : 'password'}
                autoComplete="new-password"
                required
                minLength={8}
                maxLength={128}
                disabled={!registrationOpen}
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
