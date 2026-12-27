import { act, fireEvent, screen, waitFor } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { getStoredToken, setStoredToken } from '../../../api/client';
import { LoginPage } from '../../../pages/LoginPage';
import { OnboardingTeamPage } from '../../../pages/OnboardingTeamPage';
import { RegisterPage } from '../../../pages/RegisterPage';
import {
  apiErrorResponse,
  createMemberUser,
  createOnboardingMemberUser,
  createPublicSettings,
  createTeamItem,
  installFetchMock,
  jsonResponse,
  renderWithProviders,
} from '../../../test/testUtils';

afterEach(() => {
  vi.useRealTimers();
  vi.unstubAllGlobals();
  Object.defineProperty(document, 'visibilityState', {
    configurable: true,
    value: 'visible',
  });
});

// ============================================================================
// LoginPage
// ============================================================================

describe('LoginPage', () => {
  it('submits trimmed email without auth header, toggles password visibility, stores token and calls callbacks', async () => {
    const member = createMemberUser({ email: 'alice@example.com' });
    const { router } = installFetchMock();
    router.post('/api/v1/auth/login', () => jsonResponse({ token: 'jwt-new-123', user: member }));

    // Pre-existing token must NOT be sent on login (skipAuth: true)
    setStoredToken('stale-old-token');
    const onSuccess = vi.fn();
    const onGoRegister = vi.fn();
    const { user } = renderWithProviders(
      <LoginPage onSuccess={onSuccess} onGoRegister={onGoRegister} />,
    );

    const emailInput = screen.getByLabelText('邮箱');
    const pwInput = screen.getByLabelText('密码');
    expect(pwInput).toHaveAttribute('type', 'password');

    await user.click(screen.getByRole('button', { name: '显示密码' }));
    expect(pwInput).toHaveAttribute('type', 'text');
    await user.click(screen.getByRole('button', { name: '隐藏密码' }));
    expect(pwInput).toHaveAttribute('type', 'password');

    await user.type(emailInput, '  alice@example.com  ');
    await user.type(pwInput, 'SecretPass!1');
    await user.click(screen.getByRole('button', { name: '登录' }));

    await waitFor(() => expect(onSuccess).toHaveBeenCalledWith(member));
    expect(getStoredToken()).toBe('jwt-new-123');

    const call = router.lastCall('/api/v1/auth/login', 'POST');
    expect(call).toBeDefined();
    expect(call?.headers.get('authorization')).toBeNull();
    expect(call?.json()).toEqual({ email: 'alice@example.com', password: 'SecretPass!1' });

    await user.click(screen.getByRole('button', { name: '使用企业邮箱注册' }));
    expect(onGoRegister).toHaveBeenCalledTimes(1);
  });

  it('prevents duplicate submission while loading and displays 401, 429, network, and non-Error failures', async () => {
    let resolvePending!: (res: Response) => void;
    const { router } = installFetchMock();
    router.once(
      'POST',
      '/api/v1/auth/login',
      () =>
        new Promise<Response>((resolve) => {
          resolvePending = resolve;
        }),
    );

    const onSuccess = vi.fn();
    const { user, container } = renderWithProviders(
      <LoginPage onSuccess={onSuccess} onGoRegister={vi.fn()} />,
    );

    await user.type(screen.getByLabelText('邮箱'), 'alice@example.com');
    await user.type(screen.getByLabelText('密码'), 'wrongpass');

    const submitBtn = screen.getByRole('button', { name: '登录' });
    await user.click(submitBtn);

    expect(screen.getByRole('button', { name: '正在验证…' })).toBeDisabled();
    // Second submit while loading must be ignored
    fireEvent.submit(container.querySelector('form')!);
    expect(router.callsFor('/api/v1/auth/login', 'POST')).toHaveLength(1);

    resolvePending(apiErrorResponse(401, 'INVALID_CREDENTIALS', 'bad creds'));
    expect(await screen.findByRole('alert')).toHaveTextContent('邮箱或密码不正确');
    expect(onSuccess).not.toHaveBeenCalled();

    // 429 with Retry-After header
    router.once('POST', '/api/v1/auth/login', () =>
      apiErrorResponse(429, 'LOGIN_RATE_LIMITED', 'too many', { 'retry-after': '45' }),
    );
    await user.click(screen.getByRole('button', { name: '登录' }));
    expect(await screen.findByRole('alert')).toHaveTextContent('登录尝试过于频繁，请稍后再试（约 45 秒后可重试）');

    // Network exception (Error instance)
    router.once('POST', '/api/v1/auth/login', () => {
      throw new TypeError('Failed to fetch');
    });
    await user.click(screen.getByRole('button', { name: '登录' }));
    expect(await screen.findByRole('alert')).toHaveTextContent('Failed to fetch');

    // Non-Error thrown value falls back to default message
    router.once('POST', '/api/v1/auth/login', () => {
      throw 'unexpected-string-error';
    });
    await user.click(screen.getByRole('button', { name: '登录' }));
    expect(await screen.findByRole('alert')).toHaveTextContent('登录失败，请检查邮箱和密码');
  });

  it('aborts in-flight login request on unmount and never invokes onSuccess or updates token (R2-166)', async () => {
    let capturedSignal: AbortSignal | null | undefined;
    let resolvePending!: (res: Response) => void;
    const { router } = installFetchMock();
    router.post('/api/v1/auth/login', (ctx) => {
      capturedSignal = ctx.init?.signal;
      return new Promise<Response>((resolve) => {
        resolvePending = resolve;
      });
    });

    const onSuccess = vi.fn();
    const { user, unmount } = renderWithProviders(
      <LoginPage onSuccess={onSuccess} onGoRegister={vi.fn()} />,
    );

    await user.type(screen.getByLabelText('邮箱'), 'alice@example.com');
    await user.type(screen.getByLabelText('密码'), 'Password123!');
    await user.click(screen.getByRole('button', { name: '登录' }));

    await waitFor(() => expect(capturedSignal).toBeDefined());
    expect(capturedSignal?.aborted).toBe(false);

    unmount();
    expect(capturedSignal?.aborted).toBe(true);

    // Resolving after unmount must not write token or call onSuccess
    resolvePending(jsonResponse({ token: 'late-token', user: createMemberUser() }));
    await Promise.resolve();
    expect(getStoredToken()).toBeNull();
    expect(onSuccess).not.toHaveBeenCalled();
  });

  it('ignores rejection after unmount without updating state', async () => {
    let rejectPending!: (err: unknown) => void;
    const { router } = installFetchMock();
    router.post('/api/v1/auth/login', () => new Promise<Response>((_res, rej) => {
      rejectPending = rej;
    }));

    const { user, unmount } = renderWithProviders(
      <LoginPage onSuccess={vi.fn()} onGoRegister={vi.fn()} />,
    );
    await user.type(screen.getByLabelText('邮箱'), 'alice@example.com');
    await user.type(screen.getByLabelText('密码'), 'Password123!');
    await user.click(screen.getByRole('button', { name: '登录' }));

    await waitFor(() => expect(rejectPending).toBeDefined());
    unmount();
    rejectPending(new Error('aborted late'));
    await Promise.resolve();
    expect(getStoredToken()).toBeNull();
  });
});

// ============================================================================
// RegisterPage
// ============================================================================

describe('RegisterPage', () => {
  it('renders loading, settings error with retry, registration disabled, and empty domain whitelist states (R2-095)', async () => {
    let resolveFirst!: (res: Response) => void;
    const { router } = installFetchMock();
    router.once(
      'GET',
      '/api/v1/settings/public',
      () =>
        new Promise<Response>((resolve) => {
          resolveFirst = resolve;
        }),
    );

    const onGoLogin = vi.fn();
    const { user, container, unmount } = renderWithProviders(
      <RegisterPage onSuccess={vi.fn()} onGoLogin={onGoLogin} />,
    );

    // 1. Loading state
    expect(screen.getByText('正在加载系统注册策略…')).toBeInTheDocument();
    expect(screen.getByLabelText('企业邮箱')).toBeDisabled();
    expect(screen.getByRole('button', { name: '完成注册' })).toBeDisabled();
    // Forced form submit while closed must not call register endpoint
    fireEvent.submit(container.querySelector('form')!);
    expect(router.callsFor('/api/v1/auth/register', 'POST')).toHaveLength(0);

    // 2. Settings fetch failure + retry button
    resolveFirst(apiErrorResponse(503, 'SERVICE_UNAVAILABLE', '后端维护中'));
    expect(await screen.findByRole('alert')).toHaveTextContent('加载注册策略失败：后端维护中');

    // Retry returns registration_enabled = false (even when domains non-empty)
    router.once('GET', '/api/v1/settings/public', () =>
      jsonResponse(createPublicSettings({ registration_enabled: false, allowed_email_domains: ['corp.com'] })),
    );
    await user.click(screen.getByRole('button', { name: '重试' }));
    expect(await screen.findByText(/管理员当前已关闭自助注册功能/)).toBeInTheDocument();
    expect(screen.getByLabelText('企业邮箱')).toBeDisabled();
    unmount();

    // Re-render with fresh queryClient: registration_enabled = true but empty allowed domains
    router.get('/api/v1/settings/public', () =>
      jsonResponse(createPublicSettings({ registration_enabled: true, allowed_email_domains: [] })),
    );
    const second = renderWithProviders(<RegisterPage onSuccess={vi.fn()} onGoLogin={onGoLogin} />);
    expect(
      await second.findByText(/管理员尚未在系统设置中配置允许注册的邮箱域名白名单/),
    ).toBeInTheDocument();

    await second.user.click(second.getByRole('button', { name: '直接登录' }));
    expect(onGoLogin).toHaveBeenCalledTimes(1);
  });

  it('validates email domains, sends OTP, resets countdown when email changes (R2-185), and handles OTP errors', async () => {
    const { router } = installFetchMock();
    router.get('/api/v1/settings/public', () =>
      jsonResponse(createPublicSettings({ allowed_email_domains: ['example.com', 'corp.dev'] })),
    );

    renderWithProviders(<RegisterPage onSuccess={vi.fn()} onGoLogin={vi.fn()} />);

    expect(await screen.findByText('@example.com, @corp.dev')).toBeInTheDocument();
    const emailInput = screen.getByLabelText('企业邮箱') as HTMLInputElement;
    expect(emailInput.placeholder).toBe('name@example.com');

    const otpBtn = screen.getByRole('button', { name: '获取验证码' });
    expect(otpBtn).toBeDisabled();

    // Non-ASCII email rejected client-side
    fireEvent.change(emailInput, { target: { value: '用户@example.com' } });
    expect(otpBtn).not.toBeDisabled();
    fireEvent.click(otpBtn);
    expect(await screen.findByRole('alert')).toHaveTextContent('请输入有效的纯 ASCII 邮箱地址');

    // Disallowed domain rejected client-side
    fireEvent.change(emailInput, { target: { value: 'alice@gmail.com' } });
    fireEvent.click(otpBtn);
    expect(await screen.findByRole('alert')).toHaveTextContent(
      '仅允许使用以下企业邮箱域名注册：@example.com, @corp.dev',
    );

    // Valid email (case-insensitive domain match) + in-flight dedup + success + countdown
    let resolveOtp!: (res: Response) => void;
    router.once(
      'POST',
      '/api/v1/auth/send-verify-code',
      () =>
        new Promise<Response>((resolve) => {
          resolveOtp = resolve;
        }),
    );

    vi.useFakeTimers();
    fireEvent.change(emailInput, { target: { value: '  Alice@CORP.DEV  ' } });
    fireEvent.click(otpBtn);
    // Duplicate click while sendingOtp=true ignored
    fireEvent.click(otpBtn);
    expect(router.callsFor('/api/v1/auth/send-verify-code', 'POST')).toHaveLength(1);
    expect(router.lastCall('/api/v1/auth/send-verify-code', 'POST')?.json()).toEqual({
      email: 'Alice@CORP.DEV',
      purpose: 'register',
    });

    await act(async () => {
      resolveOtp(jsonResponse({ sent: true }));
    });
    expect(screen.getByRole('status')).toHaveTextContent('验证码已发送，10 分钟内有效');
    expect(screen.getByRole('button', { name: '60s' })).toBeDisabled();

    // Tick 1 second -> 59s
    act(() => {
      vi.advanceTimersByTime(1000);
    });
    expect(screen.getByRole('button', { name: '59s' })).toBeDisabled();

    // Changing only case/spaces keeps countdown and hint intact
    fireEvent.change(emailInput, { target: { value: 'alice@corp.dev' } });
    expect(screen.getByRole('button', { name: '59s' })).toBeDisabled();
    expect(screen.getByRole('status')).toBeInTheDocument();

    // Changing to a different email immediately resets countdown and clears hint (R2-185)
    fireEvent.change(emailInput, { target: { value: 'bob@example.com' } });
    expect(screen.getByRole('button', { name: '获取验证码' })).not.toBeDisabled();
    expect(screen.queryByRole('status')).not.toBeInTheDocument();

    vi.useRealTimers();

    // OTP API error + non-Error fallback
    router.once('POST', '/api/v1/auth/send-verify-code', () =>
      apiErrorResponse(429, 'OTP_COOLDOWN', 'cooldown'),
    );
    fireEvent.click(screen.getByRole('button', { name: '获取验证码' }));
    expect(await screen.findByRole('alert')).toHaveTextContent('验证码发送过于频繁，请 60 秒后再试');

    router.once('POST', '/api/v1/auth/send-verify-code', () => {
      throw 'raw-otp-err';
    });
    fireEvent.click(screen.getByRole('button', { name: '获取验证码' }));
    expect(await screen.findByRole('alert')).toHaveTextContent('发送验证码失败');
  });

  it('enforces client-side OTP, Unicode password length, and username limits, then submits registration and handles errors', async () => {
    const newUser = createOnboardingMemberUser({ email: 'carol@example.com', username: 'Carol' });
    const { router } = installFetchMock();
    router.get('/api/v1/settings/public', () =>
      jsonResponse(createPublicSettings({ allowed_email_domains: ['example.com'] })),
    );

    const onSuccess = vi.fn();
    const { user, container } = renderWithProviders(
      <RegisterPage onSuccess={onSuccess} onGoLogin={vi.fn()} />,
    );
    await screen.findByText('@example.com');

    const form = container.querySelector('form')!;
    const emailInput = screen.getByLabelText('企业邮箱');
    const otpInput = screen.getByLabelText('6 位邮箱验证码') as HTMLInputElement;
    const usernameInput = screen.getByLabelText('显示名称（可选，最多 64 字符）');
    const passwordInput = screen.getByLabelText('设置密码（8–128 位）');

    // Toggle password visibility
    expect(passwordInput).toHaveAttribute('type', 'password');
    await user.click(screen.getByRole('button', { name: '显示密码' }));
    expect(passwordInput).toHaveAttribute('type', 'text');
    await user.click(screen.getByRole('button', { name: '隐藏密码' }));
    expect(passwordInput).toHaveAttribute('type', 'password');

    // 1. Invalid email on submit
    fireEvent.change(emailInput, { target: { value: 'carol@evil.com' } });
    fireEvent.submit(form);
    expect(await screen.findByRole('alert')).toHaveTextContent('仅允许使用以下企业邮箱域名注册：@example.com');

    // 2. OTP non-digits stripped and <6 rejected
    fireEvent.change(emailInput, { target: { value: 'carol@example.com' } });
    fireEvent.change(otpInput, { target: { value: '12a3b' } });
    expect(otpInput.value).toBe('123');
    fireEvent.submit(form);
    expect(await screen.findByRole('alert')).toHaveTextContent('请输入 6 位纯数字邮箱验证码');

    // 3. Password < 8 Unicode codepoints (7 Chinese chars = 21 UTF-8 bytes, still < 8 chars)
    fireEvent.change(otpInput, { target: { value: '12345699' } });
    expect(otpInput.value).toBe('123456');
    fireEvent.change(passwordInput, { target: { value: '密码测试一二三' } });
    fireEvent.submit(form);
    expect(await screen.findByRole('alert')).toHaveTextContent('密码长度需为 8 至 128 个字符');

    // 4. Password > 128 chars
    fireEvent.change(passwordInput, { target: { value: 'a'.repeat(129) } });
    fireEvent.submit(form);
    expect(await screen.findByRole('alert')).toHaveTextContent('密码长度需为 8 至 128 个字符');

    // 5. Username > 64 chars
    fireEvent.change(passwordInput, { target: { value: 'ValidPass123!' } });
    fireEvent.change(usernameInput, { target: { value: 'x'.repeat(65) } });
    fireEvent.submit(form);
    expect(await screen.findByRole('alert')).toHaveTextContent('显示名称不能超过 64 个字符');

    // 6. API error (OTP_INVALID) and non-Error fallback
    fireEvent.change(usernameInput, { target: { value: '   ' } });
    router.once('POST', '/api/v1/auth/register', () =>
      apiErrorResponse(400, 'OTP_INVALID', 'bad otp'),
    );
    fireEvent.submit(form);
    expect(await screen.findByRole('alert')).toHaveTextContent('邮箱验证码不正确，请重新核对');

    router.once('POST', '/api/v1/auth/register', () => {
      throw 'raw-register-err';
    });
    fireEvent.submit(form);
    expect(await screen.findByRole('alert')).toHaveTextContent('注册失败');

    // 7. Successful registration (with empty username omitted) + duplicate submit guard
    let resolveReg!: (res: Response) => void;
    router.once(
      'POST',
      '/api/v1/auth/register',
      () =>
        new Promise<Response>((resolve) => {
          resolveReg = resolve;
        }),
    );
    fireEvent.submit(form);
    expect(screen.getByRole('button', { name: '正在注册…' })).toBeDisabled();
    fireEvent.submit(form);
    expect(router.callsFor('/api/v1/auth/register', 'POST')).toHaveLength(3);

    await act(async () => {
      resolveReg(jsonResponse({ token: 'reg-jwt-777', user: newUser }));
    });
    await waitFor(() => expect(onSuccess).toHaveBeenCalledWith(newUser));
    expect(getStoredToken()).toBe('reg-jwt-777');
    const body = router.lastCall('/api/v1/auth/register', 'POST')?.json<Record<string, unknown>>();
    expect(body).toEqual({
      email: 'carol@example.com',
      password: 'ValidPass123!',
      verification_code: '123456',
    });
    expect('username' in (body ?? {})).toBe(false);
  });

  it('aborts in-flight OTP and register requests on unmount', async () => {
    let otpSignal: AbortSignal | null | undefined;
    let regSignal: AbortSignal | null | undefined;
    let resolveOtp!: (res: Response) => void;
    let resolveReg!: (res: Response) => void;
    const { router } = installFetchMock();
    router.get('/api/v1/settings/public', () => jsonResponse(createPublicSettings()));
    router.post('/api/v1/auth/send-verify-code', (ctx) => {
      otpSignal = ctx.init?.signal;
      return new Promise<Response>((resolve) => {
        resolveOtp = resolve;
      });
    });
    router.post('/api/v1/auth/register', (ctx) => {
      regSignal = ctx.init?.signal;
      return new Promise<Response>((resolve) => {
        resolveReg = resolve;
      });
    });

    const onSuccess = vi.fn();
    const { unmount, container } = renderWithProviders(
      <RegisterPage onSuccess={onSuccess} onGoLogin={vi.fn()} />,
    );
    await screen.findByText('@example.com');

    fireEvent.change(screen.getByLabelText('企业邮箱'), { target: { value: 'u@example.com' } });
    fireEvent.change(screen.getByLabelText('6 位邮箱验证码'), { target: { value: '123456' } });
    fireEvent.change(screen.getByLabelText('显示名称（可选，最多 64 字符）'), { target: { value: 'U' } });
    fireEvent.change(screen.getByLabelText('设置密码（8–128 位）'), { target: { value: 'ValidPass123!' } });

    fireEvent.click(screen.getByRole('button', { name: '获取验证码' }));
    fireEvent.submit(container.querySelector('form')!);

    await waitFor(() => {
      expect(otpSignal).toBeDefined();
      expect(regSignal).toBeDefined();
    });

    unmount();
    expect(otpSignal?.aborted).toBe(true);
    expect(regSignal?.aborted).toBe(true);

    resolveOtp(jsonResponse({ sent: true }));
    resolveReg(jsonResponse({ token: 'never-set', user: createOnboardingMemberUser() }));
    await Promise.resolve();
    expect(getStoredToken()).toBeNull();
    expect(onSuccess).not.toHaveBeenCalled();

    // Also cover catch branch after unmount (rejections ignored silently) + non-Error settings error fallback
    let rejectOtp!: (e: unknown) => void;
    let rejectReg!: (e: unknown) => void;
    router.post('/api/v1/auth/send-verify-code', () => new Promise<Response>((_r, rej) => {
      rejectOtp = rej;
    }));
    router.post('/api/v1/auth/register', () => new Promise<Response>((_r, rej) => {
      rejectReg = rej;
    }));
    const v2 = renderWithProviders(<RegisterPage onSuccess={vi.fn()} onGoLogin={vi.fn()} />);
    await v2.findByText('@example.com');
    fireEvent.change(v2.getByLabelText('企业邮箱'), { target: { value: 'u@example.com' } });
    fireEvent.change(v2.getByLabelText('6 位邮箱验证码'), { target: { value: '123456' } });
    fireEvent.change(v2.getByLabelText('设置密码（8–128 位）'), { target: { value: 'ValidPass123!' } });
    fireEvent.click(v2.getByRole('button', { name: '获取验证码' }));
    fireEvent.submit(v2.container.querySelector('form')!);
    await waitFor(() => {
      expect(rejectOtp).toBeDefined();
      expect(rejectReg).toBeDefined();
    });
    v2.unmount();
    rejectOtp(new Error('late otp fail'));
    rejectReg(new Error('late reg fail'));
    await Promise.resolve();

    // Non-Error rejection on public settings
    router.get('/api/v1/settings/public', () => {
      throw 'raw-settings-err';
    });
    const v3 = renderWithProviders(<RegisterPage onSuccess={vi.fn()} onGoLogin={vi.fn()} />);
    expect(await v3.findByRole('alert')).toHaveTextContent('加载注册策略失败：服务暂不可达');
  });
});

// ============================================================================
// OnboardingTeamPage
// ============================================================================

describe('OnboardingTeamPage', () => {
  it('renders loading, error with retry, and empty team list states', async () => {
    let resolveLoad!: (res: Response) => void;
    const { router } = installFetchMock();
    router.once(
      'GET',
      '/api/v1/teams/joinable',
      () =>
        new Promise<Response>((resolve) => {
          resolveLoad = resolve;
        }),
    );

    const { user } = renderWithProviders(
      <OnboardingTeamPage user={createOnboardingMemberUser()} onJoined={vi.fn()} />,
      { token: 'tok-onboard' },
    );

    expect(screen.getByText('正在加载可选团队…')).toBeInTheDocument();

    resolveLoad(apiErrorResponse(500, 'DB_ERROR', '查询团队失败'));
    expect(await screen.findByText('加载可选团队失败')).toBeInTheDocument();
    expect(screen.getByText('查询团队失败')).toBeInTheDocument();

    router.once('GET', '/api/v1/teams/joinable', () => jsonResponse({ teams: [] }));
    await user.click(screen.getByRole('button', { name: '重试' }));
    expect(
      await screen.findByText('管理员尚未创建开放/可申请的团队，请联系管理员。'),
    ).toBeInTheDocument();
  });

  it('handles open, join_code, and approval team selection, submission, errors, and toast feedback', async () => {
    const openTeam = createTeamItem({ id: 1, name: 'Open Squad', join_policy: 'open', description: 'Welcome' });
    const codeTeam = createTeamItem({ id: 2, name: 'Code Squad', join_policy: 'join_code', description: '' });
    const approvalTeam = createTeamItem({ id: 3, name: 'Approval Squad', join_policy: 'approval', description: 'Needs TL' });
    const joinedProfile = createMemberUser();

    const { router } = installFetchMock();
    router.get('/api/v1/teams/joinable', () =>
      jsonResponse({ teams: [openTeam, codeTeam, approvalTeam] }),
    );

    const onJoined = vi.fn();
    const { user } = renderWithProviders(
      <OnboardingTeamPage user={createOnboardingMemberUser()} onJoined={onJoined} />,
      { token: 'tok-onboard' },
    );

    expect(await screen.findByText('Open Squad')).toBeInTheDocument();
    expect(screen.getByText('开放加入')).toBeInTheDocument();
    expect(screen.getByText('需邀请码')).toBeInTheDocument();
    expect(screen.getByText('需管理员审批')).toBeInTheDocument();

    // Select join_code team: empty/whitespace code disables confirm button
    await user.click(screen.getByRole('button', { name: /Code Squad/ }));
    const codeInput = screen.getByLabelText('Code Squad 团队邀请码');
    const confirmCodeBtn = screen.getByRole('button', { name: '确认加入团队' });
    expect(confirmCodeBtn).toBeDisabled();

    await user.type(codeInput, '   ');
    expect(confirmCodeBtn).toBeDisabled();

    // Clicking already-selected card must not clear joinCode
    await user.clear(codeInput);
    await user.type(codeInput, 'INV-9999');
    await user.click(screen.getByRole('button', { name: /Code Squad/ }));
    expect(codeInput).toHaveValue('INV-9999');

    // Join with wrong code -> API error
    router.once('POST', '/api/v1/me/join-team', () =>
      apiErrorResponse(403, 'INVALID_JOIN_CODE', 'wrong code'),
    );
    await user.click(confirmCodeBtn);
    expect(await screen.findByRole('alert')).toHaveTextContent('团队邀请码不正确或长度不合规（需 4–64 位）');
    expect(router.lastCall('/api/v1/me/join-team', 'POST')?.json()).toEqual({
      team_id: 2,
      join_code: 'INV-9999',
    });

    // Non-Error failure fallback
    router.once('POST', '/api/v1/me/join-team', () => {
      throw 'raw-join-error';
    });
    await user.click(confirmCodeBtn);
    expect(await screen.findByRole('alert')).toHaveTextContent('加入团队失败');

    // Switching to Open Squad clears error and joinCode, then joins actively
    await user.click(screen.getByRole('button', { name: /Open Squad/ }));
    expect(screen.queryByRole('alert')).not.toBeInTheDocument();

    let resolveJoin!: (res: Response) => void;
    router.once(
      'POST',
      '/api/v1/me/join-team',
      () =>
        new Promise<Response>((resolve) => {
          resolveJoin = resolve;
        }),
    );
    const openJoinBtn = screen.getByRole('button', { name: '确认加入团队' });
    await user.click(openJoinBtn);
    expect(screen.getByRole('button', { name: '提交中…' })).toBeDisabled();
    // Duplicate click while submitting is ignored
    fireEvent.click(screen.getByRole('button', { name: '提交中…' }));
    expect(router.callsFor('/api/v1/me/join-team', 'POST')).toHaveLength(3);

    await act(async () => {
      resolveJoin(jsonResponse({ join_status: 'active', user: joinedProfile }));
    });
    await waitFor(() => expect(onJoined).toHaveBeenCalledWith(joinedProfile, 'tok-onboard'));
    expect(await screen.findByText('已成功加入团队「Open Squad」')).toBeInTheDocument();

    // Select Approval Squad -> returns pending toast
    await user.click(screen.getByRole('button', { name: /Approval Squad/ }));
    router.once('POST', '/api/v1/me/join-team', () =>
      jsonResponse({ join_status: 'pending', user: createOnboardingMemberUser() }),
    );
    await user.click(screen.getByRole('button', { name: '提交入队申请' }));
    expect(
      await screen.findByText('已提交「Approval Squad」入队申请，请等待管理员审批'),
    ).toBeInTheDocument();
  });

  it('shows pending banner, manual refresh dedup, switching away from pending team, and 15s polling respecting visibilityState and stable onJoinedRef (R2-169)', async () => {
    const pendingTeam = createTeamItem({ id: 10, name: 'Pending Team', join_policy: 'approval' });
    const otherApproval = createTeamItem({ id: 11, name: 'Other Approval', join_policy: 'approval' });
    const otherOpen = createTeamItem({ id: 12, name: 'Other Open', join_policy: 'open' });
    const pendingUser = createOnboardingMemberUser({
      team: {
        team_id: 10,
        team_name: 'Pending Team',
        team_slug: 'pending-team',
        team_role: 'member',
        join_status: 'pending',
        default_group_id: 1,
      },
    });

    const { router } = installFetchMock();
    router.get('/api/v1/teams/joinable', () =>
      jsonResponse({ teams: [pendingTeam, otherApproval, otherOpen] }),
    );

    let resolveManualCheck!: () => void;
    const onJoinedV1 = vi.fn(() => new Promise<void>((r) => {
      resolveManualCheck = r;
    }));
    const onJoinedV2 = vi.fn();

    const { rerender } = renderWithProviders(
      <OnboardingTeamPage user={pendingUser} onJoined={onJoinedV1} />,
      { token: 'tok-pending' },
    );

    expect(await screen.findByText(/您的入队申请正在等待管理员审批（团队：Pending Team）/)).toBeInTheDocument();
    expect(await screen.findByText('已申请 · 待审批')).toBeInTheDocument();

    // Selecting current pending team disables submit button
    fireEvent.click(screen.getByRole('button', { name: /Pending Team/ }));
    expect(screen.getByRole('button', { name: '已提交申请，等待管理员审批' })).toBeDisabled();

    // Selecting another approval team shows withdraw + apply wording
    fireEvent.click(screen.getByRole('button', { name: /Other Approval/ }));
    expect(screen.getByRole('button', { name: '撤回原申请并改投此团队' })).toBeEnabled();

    // Selecting another open team shows withdraw + immediate join wording
    fireEvent.click(screen.getByRole('button', { name: /Other Open/ }));
    expect(screen.getByRole('button', { name: '撤回原申请并立即加入' })).toBeEnabled();

    // Manual approval check prevents double-click while in flight
    const refreshBtn = screen.getByRole('button', { name: '刷新审批状态' });
    fireEvent.click(refreshBtn);
    expect(refreshBtn).toBeDisabled();
    fireEvent.click(refreshBtn);
    expect(onJoinedV1).toHaveBeenCalledTimes(1);
    await act(async () => {
      resolveManualCheck();
    });
    expect(refreshBtn).not.toBeDisabled();

    // Now test 15s polling with fake timers, visibilityState, and stable onJoinedRef
    vi.useFakeTimers();
    rerender(<OnboardingTeamPage user={pendingUser} onJoined={onJoinedV2} />);

    // Note: useEffect timer was already created before fake timers; trigger fresh mount for deterministic timer assertions
    const onPoll1 = vi.fn();
    const onPoll2 = vi.fn();
    const pollView = renderWithProviders(
      <OnboardingTeamPage user={pendingUser} onJoined={onPoll1} />,
      { token: 'tok-pending' },
    );

    // Advance 10s, then swap onJoined prop without resetting the 15s interval (R2-169)
    act(() => {
      vi.advanceTimersByTime(10_000);
    });
    expect(onPoll1).not.toHaveBeenCalled();

    pollView.rerender(<OnboardingTeamPage user={pendingUser} onJoined={onPoll2} />);

    // Remaining 5s fires the SAME timer using updated onJoinedRef.current (onPoll2)
    act(() => {
      vi.advanceTimersByTime(5_000);
    });
    expect(onPoll1).not.toHaveBeenCalled();
    expect(onPoll2).toHaveBeenCalledTimes(1);

    // Hidden tab pauses polling
    Object.defineProperty(document, 'visibilityState', {
      configurable: true,
      value: 'hidden',
    });
    act(() => {
      vi.advanceTimersByTime(30_000);
    });
    expect(onPoll2).toHaveBeenCalledTimes(1);

    // Visible tab resumes polling
    Object.defineProperty(document, 'visibilityState', {
      configurable: true,
      value: 'visible',
    });
    act(() => {
      vi.advanceTimersByTime(15_000);
    });
    expect(onPoll2).toHaveBeenCalledTimes(2);

    // Unmount clears interval
    pollView.unmount();
    act(() => {
      vi.advanceTimersByTime(30_000);
    });
    expect(onPoll2).toHaveBeenCalledTimes(2);
  });

  it('skips queries and polling when no token is stored and aborts join request on unmount', async () => {
    const { router } = installFetchMock();
    renderWithProviders(
      <OnboardingTeamPage user={createOnboardingMemberUser()} onJoined={vi.fn()} />,
    );
    expect(router.callsFor('/api/v1/teams/joinable', 'GET')).toHaveLength(0);

    // Abort in-flight join on unmount
    const team = createTeamItem({ id: 50, name: 'Abort Team', join_policy: 'open' });
    router.get('/api/v1/teams/joinable', () => jsonResponse({ teams: [team] }));
    let joinSignal: AbortSignal | null | undefined;
    let resolveJoin!: (res: Response) => void;
    router.post('/api/v1/me/join-team', (ctx) => {
      joinSignal = ctx.init?.signal;
      return new Promise<Response>((resolve) => {
        resolveJoin = resolve;
      });
    });

    const onJoined = vi.fn();
    const view = renderWithProviders(
      <OnboardingTeamPage user={createOnboardingMemberUser()} onJoined={onJoined} />,
      { token: 'tok-abort' },
    );
    await view.findByText('Abort Team');
    fireEvent.click(view.getByRole('button', { name: /Abort Team/ }));
    fireEvent.click(view.getByRole('button', { name: '确认加入团队' }));

    await waitFor(() => expect(joinSignal).toBeDefined());
    view.unmount();
    expect(joinSignal?.aborted).toBe(true);
    resolveJoin(jsonResponse({ join_status: 'active', user: createMemberUser() }));
    await Promise.resolve();
    expect(onJoined).not.toHaveBeenCalled();

    // Cover reject after unmount, missing res.teams fallback, non-Error loadError, and checkApproval unmount
    let rejectJoin!: (e: unknown) => void;
    router.post('/api/v1/me/join-team', () => new Promise<Response>((_r, rej) => {
      rejectJoin = rej;
    }));
    const v2 = renderWithProviders(
      <OnboardingTeamPage user={createOnboardingMemberUser()} onJoined={vi.fn()} />,
      { token: 'tok-abort-2' },
    );
    await v2.findByText('Abort Team');
    fireEvent.click(v2.getByRole('button', { name: /Abort Team/ }));
    fireEvent.click(v2.getByRole('button', { name: '确认加入团队' }));
    await waitFor(() => expect(rejectJoin).toBeDefined());
    v2.unmount();
    rejectJoin(new Error('late join err'));
    await Promise.resolve();

    // Pending checkApproval resolves after unmount
    let resolveCheck!: () => void;
    const pendingUser = createOnboardingMemberUser({
      team: {
        team_id: 10,
        team_name: 'Pending Team',
        team_slug: 'pending-team',
        team_role: 'member',
        join_status: 'pending',
        default_group_id: 1,
      },
    });
    router.get('/api/v1/teams/joinable', () => jsonResponse({}));
    const v3 = renderWithProviders(
      <OnboardingTeamPage
        user={pendingUser}
        onJoined={() => new Promise<void>((r) => {
          resolveCheck = r;
        })}
      />,
      { token: 'tok-abort-3' },
    );
    expect(await v3.findByText('管理员尚未创建开放/可申请的团队，请联系管理员。')).toBeInTheDocument();
    fireEvent.click(v3.getByRole('button', { name: '刷新审批状态' }));
    await waitFor(() => expect(resolveCheck).toBeDefined());
    v3.unmount();
    resolveCheck();
    await Promise.resolve();

    // Non-Error thrown by joinable teams fetch
    router.get('/api/v1/teams/joinable', () => {
      throw 'raw-joinable-fail';
    });
    const v4 = renderWithProviders(
      <OnboardingTeamPage user={createOnboardingMemberUser()} onJoined={vi.fn()} />,
      { token: 'tok-abort-4' },
    );
    expect(await v4.findByText('服务暂时不可达，请重试')).toBeInTheDocument();
  });

  it('FE-01 & FE-09: ignores late join-team response after cross-tab token switch and uses dedicated onCheckApproval callback for 15s polling', async () => {
    const team = createTeamItem({ id: 77, name: 'Race Squad', join_policy: 'open' });
    let resolveJoin!: (res: Response) => void;
    const { router } = installFetchMock();
    router.get('/api/v1/teams/joinable', () => jsonResponse({ teams: [team] }));
    router.post('/api/v1/me/join-team', () => new Promise<Response>((r) => {
      resolveJoin = r;
    }));

    const onJoined = vi.fn();
    const { unmount } = renderWithProviders(
      <OnboardingTeamPage user={createOnboardingMemberUser()} onJoined={onJoined} />,
      { token: 'token-A' },
    );

    await screen.findByText('Race Squad');
    fireEvent.click(screen.getByRole('button', { name: /Race Squad/ }));
    fireEvent.click(screen.getByRole('button', { name: '确认加入团队' }));
    await waitFor(() => expect(resolveJoin).toBeDefined());

    // Another tab logs into Account B while join-team is in-flight
    setStoredToken('token-B');
    await act(async () => {
      resolveJoin(jsonResponse({ join_status: 'active', user: createMemberUser({ email: 'a@example.com' }) }));
      await Promise.resolve();
    });
    expect(onJoined).not.toHaveBeenCalled();
    unmount();

    // FE-09: When onCheckApproval is passed, 15s polling & manual refresh invoke onCheckApproval instead of onJoined
    vi.useFakeTimers();
    const onJoined2 = vi.fn();
    const onCheckApproval = vi.fn();
    const pendingUser = createOnboardingMemberUser({
      team: {
        team_id: 77,
        team_name: 'Race Squad',
        team_slug: 'race-squad',
        team_role: 'member',
        join_status: 'pending',
        default_group_id: 1,
      },
    });
    renderWithProviders(
      <OnboardingTeamPage user={pendingUser} onJoined={onJoined2} onCheckApproval={onCheckApproval} />,
      { token: 'token-pending-fe09' },
    );
    fireEvent.click(screen.getByRole('button', { name: '刷新审批状态' }));
    expect(onCheckApproval).toHaveBeenCalledTimes(1);
    expect(onJoined2).not.toHaveBeenCalled();

    act(() => {
      vi.advanceTimersByTime(15_000);
    });
    expect(onCheckApproval).toHaveBeenCalledTimes(2);
    expect(onJoined2).not.toHaveBeenCalled();
  });
});
