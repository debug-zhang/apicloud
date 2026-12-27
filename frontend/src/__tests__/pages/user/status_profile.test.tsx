import { QueryClient } from '@tanstack/react-query';
import { act, fireEvent, screen, waitFor } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';
import {
  getStoredToken,
  loadMatchingAuthSnapshot,
  loadSnapshot,
  saveMatchingAuthSnapshot,
  saveSnapshot,
  setStoredToken,
} from '../../../api/client';
import { ProfilePage } from '../../../pages/ProfilePage';
import { StatusPage } from '../../../pages/StatusPage';
import {
  apiErrorResponse,
  createAdminUser,
  createApiKeyItem,
  createChannelMonitorResponse,
  createMemberUser,
  createTeamItem,
  createTeamMembership,
  createTlUser,
  installFetchMock,
  jsonResponse,
  renderWithProviders,
} from '../../../test/testUtils';

afterEach(() => {
  vi.unstubAllGlobals();
});

// ============================================================================
// StatusPage
// ============================================================================

describe('StatusPage', () => {
  it('reads initial range from URL, switches ranges (syncing URL), displays KPIs, PulseMatrix, pricing table, and 3d avg TTFT mode', async () => {
    const { router } = installFetchMock();
    router.get('/api/v1/public/channel-monitor', (ctx) => {
      const range = ctx.searchParams.get('range') ?? '3h';
      if (range === '3d') {
        return jsonResponse(
          createChannelMonitorResponse({
            range: '3d',
            ttft_metric_kind: 'avg',
            kpis: {
              success_rate: 0.985,
              error_rate: 0.015,
              ttft_p50_ms: 410,
              ttft_avg_ms: 520,
              tokens_per_sec: 80,
              tpm: 24_000,
              cache_rate: 0.5,
              cache_read_tokens: 120_000,
              rpm: 20.5,
              request_count: 500,
              success_count: 492,
              error_count: 8,
            },
            pricing: [],
          }),
        );
      }
      return jsonResponse(
        createChannelMonitorResponse({
          range,
          errors: [
            {
              model: 'gpt-5.3-codex',
              status_code: 429,
              category: 'rate_limit',
              count: 3,
              message: 'rate limited',
            },
          ],
        }),
      );
    });

    const { user } = renderWithProviders(<StatusPage />, {
      initialPath: '/status?range=24h',
    });

    expect(await screen.findByText('360ms')).toBeInTheDocument();
    expect(screen.getByText('24h 综合成功率')).toBeInTheDocument();
    expect(screen.getByRole('button', { name: '24h' })).toHaveAttribute('aria-pressed', 'true');
    expect(screen.getByText('P50 首字延迟 (TTFT)')).toBeInTheDocument();
    expect(screen.getByText('$1.500')).toBeInTheDocument();
    expect(screen.getByText('$0.375')).toBeInTheDocument();
    expect(screen.getByText('$6.000')).toBeInTheDocument();
    expect(screen.getByText('rate_limit')).toBeInTheDocument();

    // Switch to 3d -> URL updates ?range=3d, KPI switches to average TTFT, empty pricing shows fallback
    await user.click(screen.getByRole('button', { name: '3d' }));
    expect(await screen.findByText('平均首字延迟 (TTFT)')).toBeInTheDocument();
    expect(screen.getByText('520ms')).toBeInTheDocument();
    expect(screen.getByText('小时级聚合平均首包')).toBeInTheDocument();
    expect(screen.getByText('暂无模型目录')).toBeInTheDocument();
    expect(window.location.search).toBe('?range=3d');

    // Switch back to 3h -> removes ?range param from URL
    await user.click(screen.getByRole('button', { name: '3h' }));
    await waitFor(() => expect(window.location.search).toBe(''));
    expect(screen.getByRole('button', { name: '3h' })).toHaveAttribute('aria-pressed', 'true');

    // Manual refresh triggers a new request
    const callsBefore = router.callsFor('/api/v1/public/channel-monitor', 'GET').length;
    await user.click(screen.getByRole('button', { name: '刷新' }));
    await waitFor(() =>
      expect(router.callsFor('/api/v1/public/channel-monitor', 'GET').length).toBeGreaterThan(
        callsBefore,
      ),
    );
  });

  it('handles zero-traffic window, invalid URL range fallback, corrupt snapshot rejection (R2-075), 3d ttft fallbacks, and network error recovery', async () => {
    // Store non-object snapshot first -> hits `!v || typeof v !== 'object'` branch in isValidMonitorSnapshot
    saveSnapshot('channel-monitor:3h', 'corrupt-primitive');
    const preView = renderWithProviders(<StatusPage />);
    preView.unmount();

    // Store object missing required fields -> validator rejects and cleans it
    saveSnapshot('channel-monitor:3h', { range: '3h', broken: true });

    const { router } = installFetchMock();
    router.once('GET', '/api/v1/public/channel-monitor', () =>
      apiErrorResponse(503, 'UPSTREAM_DOWN', '监控后端暂不可达'),
    );

    const { user } = renderWithProviders(<StatusPage />, {
      initialPath: '/status?range=bogus',
    });

    // Empty error view from PulseMatrix
    expect(await screen.findByText('暂时无法加载通道健康状态')).toBeInTheDocument();
    expect(screen.getByText('监控后端暂不可达')).toBeInTheDocument();

    // Retry returns zero-traffic response
    router.get('/api/v1/public/channel-monitor', () =>
      jsonResponse(
        createChannelMonitorResponse({
          range: '3h',
          kpis: {
            success_rate: 0,
            error_rate: 0,
            ttft_p50_ms: null,
            ttft_avg_ms: null,
            tokens_per_sec: 0,
            tpm: 0,
            cache_rate: 0,
            cache_read_tokens: 0,
            rpm: 0,
            request_count: 0,
            success_count: 0,
            error_count: 0,
          },
          models: [],
          pricing: [],
        }),
      ),
    );

    await user.click(screen.getByRole('button', { name: '重试' }));
    expect(await screen.findByText('当前窗口内暂无流量')).toBeInTheDocument();
    expect(screen.getByText('等待请求样本')).toBeInTheDocument();
    expect(screen.getByText('暂无缓存统计')).toBeInTheDocument();
    expect(screen.getByText('暂无通道监控数据')).toBeInTheDocument();

    // 3d mode with ttft_avg_ms=null falls back to ttft_p50_ms, and then to null ('—')
    router.once('GET', '/api/v1/public/channel-monitor', () =>
      jsonResponse(
        createChannelMonitorResponse({
          range: '3d',
          ttft_metric_kind: 'avg',
          kpis: {
            ...createChannelMonitorResponse().kpis,
            ttft_avg_ms: null,
            ttft_p50_ms: 415,
          },
        }),
      ),
    );
    await user.click(screen.getByRole('button', { name: '3d' }));
    expect(await screen.findByText('415ms')).toBeInTheDocument();

    router.once('GET', '/api/v1/public/channel-monitor', () =>
      jsonResponse(
        createChannelMonitorResponse({
          range: '3d',
          ttft_metric_kind: 'avg',
          kpis: {
            ...createChannelMonitorResponse().kpis,
            ttft_avg_ms: null,
            ttft_p50_ms: null,
          },
        }),
      ),
    );
    await user.click(screen.getByRole('button', { name: '刷新' }));
    await waitFor(() => expect(screen.queryByText('415ms')).not.toBeInTheDocument());
  });

  it('hydrates from valid snapshot, shows stale banner on poll failure, and purges all snapshots + stops polling on 403 PUBLIC_STATUS_DISABLED (R2-156)', async () => {
    const cached = createChannelMonitorResponse({ range: '3h' });
    saveSnapshot('channel-monitor:3h', cached);
    saveSnapshot('channel-monitor:24h', createChannelMonitorResponse({ range: '24h' }));

    const { router } = installFetchMock();
    // Initial background refetch fails with transient 429 -> stale banner appears over cached data
    router.once('GET', '/api/v1/public/channel-monitor', () =>
      apiErrorResponse(429, 'RATE_LIMIT', '请求过于频繁'),
    );

    const { user } = renderWithProviders(<StatusPage />);

    // Hydrated immediately and shows stale warning when refetch errors
    expect(await screen.findByText(/最新轮询失败，当前展示最近一次成功快照/)).toBeInTheDocument();
    expect(screen.getAllByText('gpt-5.3-codex').length).toBeGreaterThanOrEqual(1);

    // Now admin disables public status (403 PUBLIC_STATUS_DISABLED)
    router.once('GET', '/api/v1/public/channel-monitor', () =>
      apiErrorResponse(403, 'PUBLIC_STATUS_DISABLED', '管理员已关闭公共状态监控页'),
    );
    await user.click(screen.getByRole('button', { name: '立即重试' }));

    expect(await screen.findByText('公共通道状态监控已关闭')).toBeInTheDocument();
    // All range snapshots purged
    await waitFor(() => {
      expect(loadSnapshot('channel-monitor:3h')).toBeUndefined();
      expect(loadSnapshot('channel-monitor:24h')).toBeUndefined();
    });

    // Re-check loading spinner (isFetching=true on disabled view) then recover
    let resolveRecheck!: (res: Response) => void;
    router.once(
      'GET',
      '/api/v1/public/channel-monitor',
      () => new Promise<Response>((r) => {
        resolveRecheck = r;
      }),
    );
    await user.click(screen.getByRole('button', { name: '重新检查' }));
    await waitFor(() => expect(document.querySelector('.animate-spin')).toBeTruthy());

    await act(async () => {
      resolveRecheck(jsonResponse(createChannelMonitorResponse({ range: '3h' })));
    });
    expect(await screen.findByText('通道状态监控')).toBeInTheDocument();

    // Trigger PUBLIC_STATUS_DISABLED then switch range while disabled -> placeholderData must drop stale data
    router.get('/api/v1/public/channel-monitor', () =>
      apiErrorResponse(403, 'PUBLIC_STATUS_DISABLED', 'closed'),
    );
    await user.click(screen.getByRole('button', { name: '12h' }));
    expect(await screen.findByText('公共通道状态监控已关闭')).toBeInTheDocument();
  });

  it('drops placeholderData when previous query errored with PUBLIC_STATUS_DISABLED (L76-77) and skips saveSnapshot if aborted (L67)', async () => {
    const staleModelData = createChannelMonitorResponse({
      range: '3h',
      models: [
        {
          ...createChannelMonitorResponse().models[0],
          model: 'stale-3h-only-model',
        },
      ],
      pricing: [],
    });
    saveSnapshot('channel-monitor:3h', staleModelData);

    const { router } = installFetchMock();
    // Background refetch for 3h fails with code PUBLIC_STATUS_DISABLED (non-403 status keeps range bar mounted so user can switch range)
    router.once('GET', '/api/v1/public/channel-monitor', () =>
      apiErrorResponse(503, 'PUBLIC_STATUS_DISABLED', 'status disabled transiently'),
    );

    const { user, unmount } = renderWithProviders(<StatusPage />);
    expect(await screen.findByText('stale-3h-only-model')).toBeInTheDocument();
    expect(await screen.findByText(/最新轮询失败，当前展示最近一次成功快照/)).toBeInTheDocument();

    // Switch to 12h while 12h request is pending: placeholderData checks prevQuery.state.error.code === 'PUBLIC_STATUS_DISABLED' and returns undefined
    let resolve12h!: (res: Response) => void;
    router.once(
      'GET',
      '/api/v1/public/channel-monitor',
      () =>
        new Promise<Response>((resolve) => {
          resolve12h = resolve;
        }),
    );

    await user.click(screen.getByRole('button', { name: '12h' }));
    // Stale 3h model must NOT leak as placeholderData into 12h view
    await waitFor(() => {
      expect(screen.queryByText('stale-3h-only-model')).not.toBeInTheDocument();
    });

    await act(async () => {
      resolve12h(
        jsonResponse(
          createChannelMonitorResponse({
            range: '12h',
            models: [
              {
                ...createChannelMonitorResponse().models[0],
                model: 'fresh-12h-model',
              },
            ],
            pricing: [],
          }),
        ),
      );
    });
    expect(await screen.findByText('fresh-12h-model')).toBeInTheDocument();
    unmount();

    // L67: When query resolves after caller signal is already aborted, saveSnapshot must be skipped
    localStorage.clear();
    let resolveAborted!: (res: Response) => void;
    router.once(
      'GET',
      '/api/v1/public/channel-monitor',
      () =>
        new Promise<Response>((resolve) => {
          resolveAborted = resolve;
        }),
    );
    const vAbort = renderWithProviders(<StatusPage />, { initialPath: '/status?range=24h' });
    await waitFor(() => expect(resolveAborted).toBeDefined());
    // Unmount aborts TanStack Query's AbortSignal while mock response still resolves
    vAbort.unmount();
    await act(async () => {
      resolveAborted(jsonResponse(createChannelMonitorResponse({ range: '24h' })));
      await Promise.resolve();
    });
    expect(loadSnapshot('channel-monitor:24h')).toBeUndefined();
  });

  it('FE-11: reuses sibling tab fresh (<25s) localStorage snapshot on 30s poll while manual refresh forces network fetch', async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    try {
      const { router } = installFetchMock();
      router.get('/api/v1/public/channel-monitor', () =>
        jsonResponse(
          createChannelMonitorResponse({
            range: '3h',
            models: [
              {
                ...createChannelMonitorResponse().models[0],
                model: 'origin-model-v1',
              },
            ],
            pricing: [],
          }),
        ),
      );

      const qc = new QueryClient({
        defaultOptions: { queries: { retry: false, gcTime: 60_000, staleTime: 0 } },
      });
      renderWithProviders(<StatusPage />, { queryClient: qc });
      expect(await screen.findByText('origin-model-v1')).toBeInTheDocument();
      expect(router.callsFor('/api/v1/public/channel-monitor')).toHaveLength(1);

      // Advance 15s, then simulate a sibling tab writing a fresh snapshot for range=3h
      await vi.advanceTimersByTimeAsync(15_000);
      saveSnapshot(
        'channel-monitor:3h',
        createChannelMonitorResponse({
          range: '3h',
          models: [
            {
              ...createChannelMonitorResponse().models[0],
              model: 'sibling-tab-model-v2',
            },
          ],
          pricing: [],
        }),
      );

      // Advance remaining 15.5s so StatusPage's 30s poll runs -> must reuse sibling snapshot without calling network
      await vi.advanceTimersByTimeAsync(15_500);
      expect(await screen.findByText('sibling-tab-model-v2')).toBeInTheDocument();
      expect(router.callsFor('/api/v1/public/channel-monitor')).toHaveLength(1);

      // Manual click on "刷新" bypasses sibling snapshot and forces origin fetch
      router.once('GET', '/api/v1/public/channel-monitor', () =>
        jsonResponse(
          createChannelMonitorResponse({
            range: '3h',
            models: [
              {
                ...createChannelMonitorResponse().models[0],
                model: 'manual-origin-model-v3',
              },
            ],
            pricing: [],
          }),
        ),
      );
      fireEvent.click(screen.getByRole('button', { name: '刷新' }));
      expect(await screen.findByText('manual-origin-model-v3')).toBeInTheDocument();
      expect(router.callsFor('/api/v1/public/channel-monitor')).toHaveLength(2);
    } finally {
      vi.useRealTimers();
    }
  });
});

// ============================================================================
// ProfilePage
// ============================================================================

describe('ProfilePage', () => {
  it('renders identity metadata for admin, active TL, and pending TL (not shown as TL)', async () => {
    const { router } = installFetchMock();
    router.get('/api/v1/teams/joinable', () => jsonResponse({ teams: [] }));

    // 1. Admin without team
    const adminView = renderWithProviders(
      <ProfilePage user={createAdminUser()} />,
      { token: 'tok-p1' },
    );
    expect(adminView.getByText('超级管理员')).toBeInTheDocument();
    expect(adminView.getByText('未加入')).toBeInTheDocument();
    expect(await adminView.findByText('暂无其他可切换的团队')).toBeInTheDocument();
    adminView.unmount();

    // 2. Active TL
    const tlView = renderWithProviders(
      <ProfilePage user={createTlUser()} />,
      { token: 'tok-p2' },
    );
    expect(tlView.getByText('普通用户 + 团队 TL（只读）')).toBeInTheDocument();
    expect(tlView.getByText('Platform SRE')).toBeInTheDocument();
    tlView.unmount();

    // 3. Pending TL must display as 普通用户 + (待审批)
    const pendingTl = createTlUser({
      team: createTeamMembership({ team_role: 'tl', join_status: 'pending', team_name: 'SecOps' }),
    });
    const pendingView = renderWithProviders(
      <ProfilePage user={pendingTl} />,
      { token: 'tok-p3' },
    );
    expect(pendingView.getByText('普通用户')).toBeInTheDocument();
    expect(pendingView.getByText('SecOps（待审批）')).toBeInTheDocument();
  });

  it('validates and updates display name, handles API/non-Error failures, and syncs user prop changes', async () => {
    const initialUser = createMemberUser({ username: 'Alice Original' });
    const updatedUser = createMemberUser({ username: 'Alice Renamed' });
    const { router } = installFetchMock();
    router.get('/api/v1/teams/joinable', () => jsonResponse({ teams: [] }));

    const qc = new QueryClient({
      defaultOptions: { queries: { retry: false, gcTime: 60_000, staleTime: 0 } },
    });
    const { user, queryClient, rerender } = renderWithProviders(
      <ProfilePage user={initialUser} />,
      { token: 'tok-name', queryClient: qc },
    );

    const nameInput = screen.getByLabelText('展示名称（1–64 个字符）') as HTMLInputElement;
    const saveNameBtn = screen.getByRole('button', { name: '保存展示名' });
    expect(saveNameBtn).toBeDisabled();

    // Forced submit with blank spaces -> client validation alert
    fireEvent.change(nameInput, { target: { value: '   ' } });
    fireEvent.submit(nameInput.closest('form')!);
    expect(await screen.findByRole('alert')).toHaveTextContent('展示名称不能为空');

    // API failure + non-Error fallback
    fireEvent.change(nameInput, { target: { value: 'Alice Renamed' } });
    router.once('PUT', '/api/v1/auth/profile', () =>
      apiErrorResponse(400, 'INVALID_USERNAME', 'invalid name'),
    );
    await user.click(saveNameBtn);
    expect(await screen.findByRole('alert')).toHaveTextContent('展示名称长度需在 1–64 个字符之间');

    router.once('PUT', '/api/v1/auth/profile', () => {
      throw 'raw-name-err';
    });
    await user.click(saveNameBtn);
    expect(await screen.findByRole('alert')).toHaveTextContent('修改展示名失败');

    // Successful update + duplicate submit guard
    let resolveName!: (res: Response) => void;
    router.once(
      'PUT',
      '/api/v1/auth/profile',
      () => new Promise<Response>((r) => {
        resolveName = r;
      }),
    );
    await user.click(saveNameBtn);
    expect(screen.getByRole('button', { name: '保存中…' })).toBeDisabled();
    fireEvent.submit(nameInput.closest('form')!);
    expect(router.callsFor('/api/v1/auth/profile', 'PUT')).toHaveLength(3);

    await act(async () => {
      resolveName(jsonResponse(updatedUser));
    });
    expect(await screen.findByRole('status')).toHaveTextContent('展示名已更新成功');
    expect(queryClient.getQueryData(['auth-me'])).toEqual(updatedUser);

    // Rerendering with updated user prop syncs input value
    rerender(<ProfilePage user={createMemberUser({ username: 'Synced External' })} />);
    expect(nameInput.value).toBe('Synced External');
  });

  it('handles team switch: excludes current team (R2-114), lists affected active keys in ConfirmDialog (R2-170), clears stale team-* cache (R2-092), supports join_code & approval with onGoOnboarding, and handles errors', async () => {
    const currentTeam = createTeamItem({ id: 10, name: 'Platform SRE', join_policy: 'open' });
    const openTeam = createTeamItem({ id: 20, name: 'Data Eng', join_policy: 'open' });
    const codeTeam = createTeamItem({ id: 30, name: 'AI Core', join_policy: 'join_code' });
    const approvalTeam = createTeamItem({ id: 40, name: 'Security', join_policy: 'approval' });

    const { router } = installFetchMock();
    router.once('GET', '/api/v1/teams/joinable', () =>
      apiErrorResponse(500, 'TEAMS_ERR', '拉取团队失败'),
    );
    router.get('/api/v1/me/keys', () =>
      jsonResponse({
        keys: [
          createApiKeyItem({ id: 1, name: 'active-key', masked_key: 'sk-a…1', status: 'active' }),
          createApiKeyItem({ id: 2, name: 'disabled-key', masked_key: 'sk-d…2', status: 'disabled' }),
        ],
      }),
    );

    const onGoOnboarding = vi.fn();
    const qc = new QueryClient({
      defaultOptions: { queries: { retry: false, gcTime: 60_000, staleTime: 0 } },
    });
    const { user, queryClient } = renderWithProviders(
      <ProfilePage user={createMemberUser()} onGoOnboarding={onGoOnboarding} />,
      { token: 'tok-switch', queryClient: qc },
    );

    // Error state + retry
    expect(await screen.findByText(/加载团队列表失败：拉取团队失败/)).toBeInTheDocument();
    router.get('/api/v1/teams/joinable', () =>
      jsonResponse({ teams: [currentTeam, openTeam, codeTeam, approvalTeam] }),
    );
    await user.click(screen.getByRole('button', { name: '重试' }));

    const teamSelect = (await screen.findByLabelText('目标团队')) as HTMLSelectElement;
    // Current team (10) excluded (R2-114)
    expect(screen.queryByRole('option', { name: /Platform SRE/ })).not.toBeInTheDocument();
    expect(screen.getByRole('option', { name: 'Data Eng（开放加入）' })).toBeInTheDocument();
    expect(screen.getByRole('option', { name: 'AI Core（需邀请码）' })).toBeInTheDocument();
    expect(screen.getByRole('option', { name: 'Security（需管理员审批）' })).toBeInTheDocument();

    const switchBtn = screen.getByRole('button', { name: '退出当前团队并切换' });
    expect(switchBtn).toBeDisabled();

    // Select join_code team -> requires non-empty code
    await user.selectOptions(teamSelect, '30');
    expect(switchBtn).toBeDisabled();
    const codeInput = screen.getByLabelText('团队邀请码');
    await user.type(codeInput, 'TEAM-CODE');
    expect(switchBtn).toBeEnabled();

    // Open confirmation dialog -> lists affected active keys (excludes disabled) (R2-170)
    await user.click(switchBtn);
    expect(await screen.findByText(/当前名下活跃 API Key（共 1 把/)).toBeInTheDocument();
    expect(screen.getByText(/active-key/)).toBeInTheDocument();
    expect(screen.queryByText(/disabled-key/)).not.toBeInTheDocument();

    // Cancel closes dialog
    await user.click(screen.getByRole('button', { name: '取消' }));
    expect(screen.queryByRole('dialog')).not.toBeInTheDocument();

    // Seed stale team-* query cache to assert R2-092 cleanup
    queryClient.setQueryData(['team-overview', 10], { cached: true });

    // Switch failure -> error toast
    router.once('POST', '/api/v1/me/switch-team', () =>
      apiErrorResponse(403, 'INVALID_JOIN_CODE', 'bad code'),
    );
    await user.click(switchBtn);
    await user.click(screen.getByRole('button', { name: '确认切换' }));
    expect(await screen.findByText('团队邀请码不正确或长度不合规（需 4–64 位）')).toBeInTheDocument();

    // Switch success (active + disabled_key_count=2)
    const switchedProfile = createMemberUser({
      team: createTeamMembership({ team_id: 30, team_name: 'AI Core' }),
    });
    router.once('POST', '/api/v1/me/switch-team', () =>
      jsonResponse({ join_status: 'active', disabled_key_count: 2, user: switchedProfile }),
    );
    await user.click(screen.getByRole('button', { name: '确认切换' }));
    await waitFor(() => expect(screen.queryByRole('dialog')).not.toBeInTheDocument());
    expect(
      await screen.findByText('已成功切换至团队「AI Core」（已同步停用 2 把旧团队专属 Key）'),
    ).toBeInTheDocument();
    expect(queryClient.getQueryData(['team-overview', 10])).toBeUndefined();
    expect(queryClient.getQueryData(['auth-me'])).toEqual(switchedProfile);
    expect(router.lastCall('/api/v1/me/switch-team', 'POST')?.json()).toEqual({
      team_id: 30,
      join_code: 'TEAM-CODE',
    });

    // Switch to approval team -> danger confirm + join_status='pending' triggers onGoOnboarding
    await user.selectOptions(teamSelect, '40');
    await user.click(switchBtn);
    expect(screen.getByText(/该团队需要管理员审批/)).toBeInTheDocument();
    router.once('POST', '/api/v1/me/switch-team', () =>
      jsonResponse({ join_status: 'pending', disabled_key_count: 0 }),
    );
    await user.click(screen.getByRole('button', { name: '确认切换' }));
    await waitFor(() => expect(onGoOnboarding).toHaveBeenCalledTimes(1));
    expect(
      await screen.findByText('已退出原团队并提交「Security」入队申请，请等待管理员审批'),
    ).toBeInTheDocument();
  });

  it('validates and updates password (with & without rotated token), toggles visibility, handles errors, and aborts on unmount', async () => {
    const member = createMemberUser({ must_change_password: true });
    const { router } = installFetchMock();
    router.get('/api/v1/teams/joinable', () => jsonResponse({ teams: [] }));

    const qc = new QueryClient({
      defaultOptions: { queries: { retry: false, gcTime: 60_000, staleTime: 0 } },
    });
    const { user, queryClient, unmount } = renderWithProviders(
      <ProfilePage user={member} />,
      { token: 'tok-pw-old', queryClient: qc },
    );

    const curPw = screen.getByLabelText('当前密码') as HTMLInputElement;
    const newPw = screen.getByLabelText('新密码（至少 8 位）') as HTMLInputElement;
    const form = newPw.closest('form')!;

    // Toggle both password fields
    expect(curPw.type).toBe('password');
    expect(newPw.type).toBe('password');
    await user.click(screen.getByRole('button', { name: '显示当前密码' }));
    expect(curPw.type).toBe('text');
    await user.click(screen.getByRole('button', { name: '隐藏当前密码' }));
    expect(curPw.type).toBe('password');
    await user.click(screen.getByRole('button', { name: '显示新密码' }));
    expect(newPw.type).toBe('text');
    await user.click(screen.getByRole('button', { name: '隐藏新密码' }));
    expect(newPw.type).toBe('password');

    // Too short (<8 Unicode chars)
    fireEvent.change(curPw, { target: { value: 'OldPass123!' } });
    fireEvent.change(newPw, { target: { value: '七个汉字密码啊' } });
    fireEvent.submit(form);
    expect(await screen.findByRole('alert')).toHaveTextContent('新密码长度需为 8 至 128 个字符');

    // Too long (>128 chars)
    fireEvent.change(newPw, { target: { value: 'a'.repeat(129) } });
    fireEvent.submit(form);
    expect(await screen.findByRole('alert')).toHaveTextContent('新密码长度需为 8 至 128 个字符');

    // API error (WRONG_PASSWORD) & non-Error fallback
    fireEvent.change(newPw, { target: { value: 'NewStrongPass!9' } });
    router.once('PUT', '/api/v1/auth/password', () =>
      apiErrorResponse(400, 'WRONG_PASSWORD', 'wrong current password'),
    );
    fireEvent.submit(form);
    expect(await screen.findByRole('alert')).toHaveTextContent('当前密码不正确');

    router.once('PUT', '/api/v1/auth/password', () => {
      throw 'raw-pw-err';
    });
    fireEvent.submit(form);
    expect(await screen.findByRole('alert')).toHaveTextContent('修改密码失败');

    // Success WITH rotated token
    router.once('PUT', '/api/v1/auth/password', () =>
      jsonResponse({ updated: true, token: 'tok-pw-rotated' }),
    );
    fireEvent.submit(form);
    expect(await screen.findByRole('status')).toHaveTextContent(
      '密码已更新成功，其他设备的旧会话已自动失效',
    );
    expect(getStoredToken()).toBe('tok-pw-rotated');
    expect(curPw.value).toBe('');
    expect(newPw.value).toBe('');
    expect((queryClient.getQueryData(['auth-me']) as { must_change_password: boolean }).must_change_password).toBe(false);

    // Success WITHOUT rotated token (keeps existing token) + duplicate submit guard while saving
    let resolvePw!: (res: Response) => void;
    fireEvent.change(curPw, { target: { value: 'NewStrongPass!9' } });
    fireEvent.change(newPw, { target: { value: 'AnotherPass!2026' } });
    router.once(
      'PUT',
      '/api/v1/auth/password',
      () => new Promise<Response>((r) => {
        resolvePw = r;
      }),
    );
    fireEvent.submit(form);
    expect(screen.getByRole('button', { name: '保存中…' })).toBeDisabled();
    fireEvent.submit(form);
    expect(router.callsFor('/api/v1/auth/password', 'PUT')).toHaveLength(4);
    await act(async () => {
      resolvePw(jsonResponse({ updated: true }));
    });
    expect(await screen.findByRole('status')).toHaveTextContent('密码已更新成功');
    expect(getStoredToken()).toBe('tok-pw-rotated');

    // Unmount while password / profile / switch-team requests resolve or reject (mountedRef guards)
    unmount();
    let pwSignal: AbortSignal | null | undefined;
    let resolveLatePw!: (res: Response) => void;
    router.put('/api/v1/auth/password', (ctx) => {
      pwSignal = ctx.init?.signal;
      return new Promise<Response>((r) => {
        resolveLatePw = r;
      });
    });
    const unmountView = renderWithProviders(<ProfilePage user={member} />, {
      token: 'tok-pw-unmount',
    });
    const uCur = unmountView.getByLabelText('当前密码');
    const uNew = unmountView.getByLabelText('新密码（至少 8 位）');
    fireEvent.change(uCur, { target: { value: 'OldPass123!' } });
    fireEvent.change(uNew, { target: { value: 'NewValidPass!9' } });
    fireEvent.submit(uNew.closest('form')!);
    await waitFor(() => expect(pwSignal).toBeDefined());
    unmountView.unmount();
    expect(pwSignal?.aborted).toBe(true);
    resolveLatePw(jsonResponse({ updated: true, token: 'should-not-write' }));
    await Promise.resolve();
    expect(getStoredToken()).toBe('tok-pw-unmount');

    // Password reject after unmount
    let rejectLatePw!: (e: unknown) => void;
    router.put('/api/v1/auth/password', () => new Promise<Response>((_r, rej) => {
      rejectLatePw = rej;
    }));
    const vPwRej = renderWithProviders(<ProfilePage user={member} />, { token: 'tok-pw-rej' });
    fireEvent.change(vPwRej.getByLabelText('当前密码'), { target: { value: 'OldPass123!' } });
    fireEvent.change(vPwRej.getByLabelText('新密码（至少 8 位）'), { target: { value: 'NewValidPass!9' } });
    fireEvent.submit(vPwRej.getByLabelText('新密码（至少 8 位）').closest('form')!);
    await waitFor(() => expect(rejectLatePw).toBeDefined());
    vPwRej.unmount();
    rejectLatePw(new Error('late pw fail'));
    await Promise.resolve();

    // Display name resolve & reject after unmount
    let resolveLateName!: (res: Response) => void;
    router.put('/api/v1/auth/profile', () => new Promise<Response>((r) => {
      resolveLateName = r;
    }));
    const vNameRes = renderWithProviders(<ProfilePage user={member} />, { token: 'tok-nm-res' });
    fireEvent.change(vNameRes.getByLabelText('展示名称（1–64 个字符）'), { target: { value: 'LateName' } });
    fireEvent.submit(vNameRes.getByLabelText('展示名称（1–64 个字符）').closest('form')!);
    await waitFor(() => expect(resolveLateName).toBeDefined());
    vNameRes.unmount();
    resolveLateName(jsonResponse(createMemberUser({ username: 'LateName' })));
    await Promise.resolve();

    let rejectLateName!: (e: unknown) => void;
    router.put('/api/v1/auth/profile', () => new Promise<Response>((_r, rej) => {
      rejectLateName = rej;
    }));
    const vNameRej = renderWithProviders(<ProfilePage user={member} />, { token: 'tok-nm-rej' });
    fireEvent.change(vNameRej.getByLabelText('展示名称（1–64 个字符）'), { target: { value: 'LateName2' } });
    fireEvent.submit(vNameRej.getByLabelText('展示名称（1–64 个字符）').closest('form')!);
    await waitFor(() => expect(rejectLateName).toBeDefined());
    vNameRej.unmount();
    rejectLateName(new Error('late name err'));
    await Promise.resolve();

    // Switch team resolve & reject after unmount + omitted teams/keys arrays + non-Error teams error
    const otherTeam = createTeamItem({ id: 99, name: 'Late Team', join_policy: 'open' });
    router.get('/api/v1/teams/joinable', () => jsonResponse({ teams: [otherTeam] }));
    router.get('/api/v1/me/keys', () => jsonResponse({}));
    let resolveLateSwitch!: (res: Response) => void;
    router.post('/api/v1/me/switch-team', () => new Promise<Response>((r) => {
      resolveLateSwitch = r;
    }));
    const vSwRes = renderWithProviders(<ProfilePage user={member} />, { token: 'tok-sw-res' });
    await vSwRes.findByRole('option', { name: 'Late Team（开放加入）' });
    fireEvent.change(vSwRes.getByLabelText('目标团队'), { target: { value: '99' } });
    fireEvent.click(vSwRes.getByRole('button', { name: '退出当前团队并切换' }));
    fireEvent.click(vSwRes.getByRole('button', { name: '确认切换' }));
    await waitFor(() => expect(resolveLateSwitch).toBeDefined());
    vSwRes.unmount();
    resolveLateSwitch(jsonResponse({ join_status: 'active' }));
    await Promise.resolve();

    let rejectLateSwitch!: (e: unknown) => void;
    router.post('/api/v1/me/switch-team', () => new Promise<Response>((_r, rej) => {
      rejectLateSwitch = rej;
    }));
    const vSwRej = renderWithProviders(<ProfilePage user={member} />, { token: 'tok-sw-rej' });
    await vSwRej.findByRole('option', { name: 'Late Team（开放加入）' });
    fireEvent.change(vSwRej.getByLabelText('目标团队'), { target: { value: '99' } });
    fireEvent.click(vSwRej.getByRole('button', { name: '退出当前团队并切换' }));
    fireEvent.click(vSwRej.getByRole('button', { name: '确认切换' }));
    await waitFor(() => expect(rejectLateSwitch).toBeDefined());
    vSwRej.unmount();
    rejectLateSwitch(new Error('late sw err'));
    await Promise.resolve();

    // Omitted teams field -> empty state, and non-Error teams rejection
    router.get('/api/v1/teams/joinable', () => jsonResponse({}));
    const vEmptyTeams = renderWithProviders(<ProfilePage user={member} />, { token: 'tok-empty-t' });
    expect(await vEmptyTeams.findByText('暂无其他可切换的团队')).toBeInTheDocument();
    vEmptyTeams.unmount();

    router.get('/api/v1/teams/joinable', () => {
      throw 'raw-teams-err';
    });
    const vErrTeams = renderWithProviders(<ProfilePage user={member} />, { token: 'tok-err-t' });
    expect(await vErrTeams.findByText(/加载团队列表失败：请重试/)).toBeInTheDocument();
  });

  it('FE-01: discards late profile/switch-team/password responses when cross-tab account switch changes token in-flight', async () => {
    const userA = createMemberUser({ id: 10, email: 'a@example.com', username: 'UserA' });
    const userB = createMemberUser({ id: 20, email: 'b@example.com', username: 'UserB' });
    const otherTeam = createTeamItem({ id: 88, name: 'Other Team', join_policy: 'open' });

    const { router } = installFetchMock();
    router.get('/api/v1/teams/joinable', () => jsonResponse({ teams: [otherTeam] }));
    router.get('/api/v1/me/keys', () => jsonResponse({ keys: [] }));

    // 1. Update display name race
    let resolveName!: (res: Response) => void;
    router.once('PUT', '/api/v1/auth/profile', () => new Promise<Response>((r) => {
      resolveName = r;
    }));
    const qc1 = new QueryClient({
      defaultOptions: { queries: { retry: false, gcTime: 60_000, staleTime: 0 } },
    });
    const v1 = renderWithProviders(<ProfilePage user={userA} />, {
      token: 'token-A-1',
      queryClient: qc1,
    });
    fireEvent.change(v1.getByLabelText('展示名称（1–64 个字符）'), { target: { value: 'UserA-New' } });
    fireEvent.submit(v1.getByLabelText('展示名称（1–64 个字符）').closest('form')!);
    await waitFor(() => expect(resolveName).toBeDefined());

    setStoredToken('token-B-1');
    saveMatchingAuthSnapshot(userB, 'token-B-1');
    qc1.setQueryData(['auth-me'], userB);
    await act(async () => {
      resolveName(jsonResponse({ ...userA, username: 'UserA-New' }));
      await Promise.resolve();
    });
    expect(qc1.getQueryData(['auth-me'])).toEqual(userB);
    expect(loadMatchingAuthSnapshot()?.data).toEqual(userB);
    v1.unmount();

    // 2. Switch team race
    let resolveSwitch!: (res: Response) => void;
    router.once('POST', '/api/v1/me/switch-team', () => new Promise<Response>((r) => {
      resolveSwitch = r;
    }));
    const qc2 = new QueryClient({
      defaultOptions: { queries: { retry: false, gcTime: 60_000, staleTime: 0 } },
    });
    const v2 = renderWithProviders(<ProfilePage user={userA} />, {
      token: 'token-A-2',
      queryClient: qc2,
    });
    await v2.findByRole('option', { name: 'Other Team（开放加入）' });
    fireEvent.change(v2.getByLabelText('目标团队'), { target: { value: '88' } });
    fireEvent.click(v2.getByRole('button', { name: '退出当前团队并切换' }));
    fireEvent.click(v2.getByRole('button', { name: '确认切换' }));
    await waitFor(() => expect(resolveSwitch).toBeDefined());

    setStoredToken('token-B-2');
    saveMatchingAuthSnapshot(userB, 'token-B-2');
    qc2.setQueryData(['auth-me'], userB);
    await act(async () => {
      resolveSwitch(jsonResponse({ join_status: 'active', user: { ...userA, username: 'SwitchedA' } }));
      await Promise.resolve();
    });
    expect(qc2.getQueryData(['auth-me'])).toEqual(userB);
    expect(loadMatchingAuthSnapshot()?.data).toEqual(userB);
    v2.unmount();

    // 3. Password rotation race (must NOT overwrite token-B-3 with user A's rotated token!)
    let resolvePw!: (res: Response) => void;
    router.once('PUT', '/api/v1/auth/password', () => new Promise<Response>((r) => {
      resolvePw = r;
    }));
    const qc3 = new QueryClient({
      defaultOptions: { queries: { retry: false, gcTime: 60_000, staleTime: 0 } },
    });
    const v3 = renderWithProviders(<ProfilePage user={userA} />, {
      token: 'token-A-3',
      queryClient: qc3,
    });
    fireEvent.change(v3.getByLabelText('当前密码'), { target: { value: 'OldPass123!' } });
    fireEvent.change(v3.getByLabelText('新密码（至少 8 位）'), { target: { value: 'NewStrongPass!9' } });
    fireEvent.submit(v3.getByLabelText('新密码（至少 8 位）').closest('form')!);
    await waitFor(() => expect(resolvePw).toBeDefined());

    setStoredToken('token-B-3');
    saveMatchingAuthSnapshot(userB, 'token-B-3');
    qc3.setQueryData(['auth-me'], userB);
    await act(async () => {
      resolvePw(jsonResponse({ updated: true, token: 'token-A-rotated-poison' }));
      await Promise.resolve();
    });
    expect(getStoredToken()).toBe('token-B-3');
    expect(qc3.getQueryData(['auth-me'])).toEqual(userB);
    expect(loadMatchingAuthSnapshot()?.data).toEqual(userB);
    v3.unmount();
  });

  it('protects dirty username draft, merges password update onto latest cache, and resets stale selected team', async () => {
    const initialUser = createMemberUser({
      id: 2,
      username: 'Initial Name',
      team: createTeamMembership({ team_id: 1, team_name: 'Alpha' }),
    });
    const teamB = createTeamItem({ id: 2, name: 'Beta', join_policy: 'join_code' });
    const teamC = createTeamItem({ id: 3, name: 'Gamma', join_policy: 'open' });
    let currentTeams = [teamB, teamC];

    const { router } = installFetchMock([
      { method: 'GET', path: '/api/v1/teams/joinable', handler: () => ({ teams: currentTeams }) },
      { method: 'GET', path: '/api/v1/me/keys', handler: () => ({ keys: [] }) },
      { method: 'PUT', path: '/api/v1/auth/password', handler: () => ({ updated: true }) },
      {
        method: 'PUT',
        path: '/api/v1/auth/profile',
        handler: () => ({ ...initialUser, username: 'Draft Name' }),
      },
    ]);

    const qc = new QueryClient({
      defaultOptions: { queries: { retry: false, gcTime: 60_000, staleTime: 0 } },
    });
    const view = renderWithProviders(<ProfilePage user={initialUser} />, {
      token: 'tok-profile-fixes',
      queryClient: qc,
    });

    // 1. Dirty username draft must survive background auth-me prop refresh
    const nameInput = screen.getByLabelText('展示名称（1–64 个字符）') as HTMLInputElement;
    fireEvent.change(nameInput, { target: { value: 'Draft Name' } });
    view.rerender(
      <ProfilePage user={{ ...initialUser, username: 'Server Refreshed Name' }} />,
    );
    expect(nameInput.value).toBe('Draft Name');

    // Saving clears dirty flag
    fireEvent.submit(nameInput.closest('form')!);
    expect(await screen.findByText('展示名已更新成功')).toBeInTheDocument();

    // 2. Password change merges must_change_password onto latest cached auth-me (not stale user prop)
    const freshCached = {
      ...initialUser,
      username: 'Newest Cached Name',
      concurrency_limit: 99,
      must_change_password: true,
    };
    qc.setQueryData(['auth-me'], freshCached);
    fireEvent.change(screen.getByLabelText('当前密码'), { target: { value: 'OldPass123!' } });
    fireEvent.change(screen.getByLabelText('新密码（至少 8 位）'), {
      target: { value: 'NewStrongPass!9' },
    });
    fireEvent.submit(screen.getByLabelText('新密码（至少 8 位）').closest('form')!);
    expect(
      await screen.findByText('密码已更新成功，其他设备的旧会话已自动失效'),
    ).toBeInTheDocument();
    expect(qc.getQueryData(['auth-me'])).toEqual({
      ...freshCached,
      must_change_password: false,
    });

    // 3. Removing selected targetTeamId from joinableTeams resets targetTeamId, joinCode, confirmSwitch
    const select = (await screen.findByLabelText('目标团队')) as HTMLSelectElement;
    fireEvent.change(select, { target: { value: '2' } });
    const codeInput = (await screen.findByLabelText('团队邀请码')) as HTMLInputElement;
    fireEvent.change(codeInput, { target: { value: 'SECRET123' } });
    fireEvent.click(screen.getByRole('button', { name: '退出当前团队并切换' }));
    expect(await screen.findByRole('dialog', { name: '确认切换所属团队' })).toBeInTheDocument();

    currentTeams = [teamC];
    await act(async () => {
      await qc.invalidateQueries({ queryKey: ['joinable-teams'] });
    });
    await waitFor(() => {
      expect(screen.queryByRole('dialog', { name: '确认切换所属团队' })).not.toBeInTheDocument();
      expect(select.value).toBe('');
    });
    expect(screen.queryByLabelText('团队邀请码')).not.toBeInTheDocument();
    expect(router.callsFor('/api/v1/teams/joinable').length).toBeGreaterThanOrEqual(2);
  });
});
