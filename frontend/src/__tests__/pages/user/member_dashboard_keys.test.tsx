import { QueryClient } from '@tanstack/react-query';
import { act, fireEvent, screen, waitFor, within } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { loadMatchingAuthSnapshot, saveMatchingAuthSnapshot, setStoredToken } from '../../../api/client';
import { MemberDashboardPage } from '../../../pages/MemberDashboardPage';
import { MemberKeysPage } from '../../../pages/MemberKeysPage';
import {
  apiErrorResponse,
  createAdminUser,
  createApiKeyItem,
  createGroupItem,
  createMemberUser,
  createOnboardingMemberUser,
  createQuotaWindow,
  createTeamMembership,
  createTlUser,
  installFetchMock,
  jsonResponse,
  renderWithProviders,
} from '../../../test/testUtils';

afterEach(() => {
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

function createDashboardPayload(overrides: Record<string, unknown> = {}) {
  return {
    profile: createMemberUser(),
    today: {
      requests: 18,
      total_tokens: 120_000,
      cache_read_tokens: 60_000,
      actual_cost: '1.25',
      avg_duration_ms: 920,
    },
    total: {
      requests: 320,
      total_tokens: 2_500_000,
      actual_cost: '42.00',
      lifetime_cost: '88.50',
      window_days: 90,
    },
    daily_usage: [
      { date: '2026-04-01', requests: 10, total_tokens: 50_000, actual_cost: '1.20' },
      { date: '2026-04-03', requests: 25, total_tokens: 120_000, actual_cost: '3.50' },
    ],
    model_stats: [
      {
        model: 'gpt-5.3-codex',
        requests: 200,
        total_tokens: 1_500_000,
        cache_read_tokens: 900_000,
        actual_cost: '25.50',
      },
    ],
    ...overrides,
  };
}

// ============================================================================
// MemberDashboardPage
// ============================================================================

describe('MemberDashboardPage', () => {
  it('shows skeleton while loading, recovers from error via retry, syncs auth-me cache, and triggers quick actions', async () => {
    let resolveFirst!: (res: Response) => void;
    const { router } = installFetchMock();
    router.once(
      'GET',
      '/api/v1/me/dashboard',
      () =>
        new Promise<Response>((resolve) => {
          resolveFirst = resolve;
        }),
    );

    const onOpenCodexGuide = vi.fn();
    const onGoKeys = vi.fn();
    const qc = new QueryClient({
      defaultOptions: { queries: { retry: false, gcTime: 60_000, staleTime: 0 } },
    });
    const { user, queryClient } = renderWithProviders(
      <MemberDashboardPage onOpenCodexGuide={onOpenCodexGuide} onGoKeys={onGoKeys} />,
      { token: 'tok-dash-1', queryClient: qc },
    );

    // Loading skeleton
    expect(document.querySelector('.g-skeleton')).toBeTruthy();

    // Error state + retry
    resolveFirst(apiErrorResponse(500, 'INTERNAL', '概览服务异常'));
    expect(await screen.findByText('加载个人概览失败')).toBeInTheDocument();
    expect(screen.getByText('概览服务异常')).toBeInTheDocument();

    const payload = createDashboardPayload();
    router.get('/api/v1/me/dashboard', () => jsonResponse(payload));
    await user.click(screen.getByRole('button', { name: '重试' }));

    expect(await screen.findByText('你好，Alice Member')).toBeInTheDocument();
    expect(screen.getByText('当前团队：Platform SRE（团队成员）')).toBeInTheDocument();
    expect(screen.getByText('全周期累计 $88.50')).toBeInTheDocument();
    expect(screen.getByText('今日均值 920ms')).toBeInTheDocument();
    expect(screen.getByText('gpt-5.3-codex')).toBeInTheDocument();

    // R2-097: profile synced into ['auth-me'] cache & matching snapshot
    expect(queryClient.getQueryData(['auth-me'])).toEqual(payload.profile);
    expect(loadMatchingAuthSnapshot()?.data).toEqual(payload.profile);

    // Quick actions
    await user.click(screen.getByRole('button', { name: 'Codex / SDK 接入配置' }));
    expect(onOpenCodexGuide).toHaveBeenCalledTimes(1);
    await user.click(screen.getByRole('button', { name: '管理 API Key' }));
    expect(onGoKeys).toHaveBeenCalledTimes(1);
  });

  it('renders role variants (TL, pending team, unjoined member, admin), zero-request avg duration, and 90d fallback label', async () => {
    const { router } = installFetchMock();
    const onGoOnboarding = vi.fn();

    // 1. TL user + zero today requests + no lifetime_cost + empty model_stats
    router.get('/api/v1/me/dashboard', () =>
      jsonResponse(
        createDashboardPayload({
          profile: createTlUser(),
          today: {
            requests: 0,
            total_tokens: 0,
            cache_read_tokens: 0,
            actual_cost: '0',
            avg_duration_ms: 0,
          },
          total: {
            requests: 0,
            total_tokens: 0,
            actual_cost: '0',
          },
          daily_usage: [],
          model_stats: [],
        }),
      ),
    );
    const tlView = renderWithProviders(
      <MemberDashboardPage onOpenCodexGuide={vi.fn()} onGoKeys={vi.fn()} />,
      { token: 'tok-tl' },
    );
    expect(
      await tlView.findByText('当前团队：Platform SRE（团队 TL）'),
    ).toBeInTheDocument();
    expect(tlView.getByText('近 90 日累计 $0.00')).toBeInTheDocument();
    expect(tlView.getByText('近 90 日累计 0 次')).toBeInTheDocument();
    expect(tlView.getByText('今日均值 —')).toBeInTheDocument();
    expect(tlView.getByText('暂无历史调用趋势')).toBeInTheDocument();
    expect(tlView.getByText('暂无模型调用记录')).toBeInTheDocument();
    tlView.unmount();

    // 1b. Dynamic window_days returned by backend overrides hardcoded 90d copy
    router.get('/api/v1/me/dashboard', () =>
      jsonResponse(
        createDashboardPayload({
          total: {
            requests: 42,
            total_tokens: 100_000,
            actual_cost: '3.20',
            window_days: 30,
          },
        }),
      ),
    );
    const customWindowView = renderWithProviders(
      <MemberDashboardPage onOpenCodexGuide={vi.fn()} onGoKeys={vi.fn()} />,
      { token: 'tok-window-30' },
    );
    expect(await customWindowView.findByText('近 30 日累计 $3.20')).toBeInTheDocument();
    expect(customWindowView.getByText('近 30 日累计 42 次')).toBeInTheDocument();
    customWindowView.unmount();

    // 2. Pending onboarding member with onGoOnboarding callback
    router.get('/api/v1/me/dashboard', () =>
      jsonResponse(
        createDashboardPayload({
          profile: createOnboardingMemberUser({
            team: createTeamMembership({ join_status: 'pending', team_name: 'Infra Team' }),
          }),
        }),
      ),
    );
    const pendingView = renderWithProviders(
      <MemberDashboardPage
        onOpenCodexGuide={vi.fn()}
        onGoKeys={vi.fn()}
        onGoOnboarding={onGoOnboarding}
      />,
      { token: 'tok-pending' },
    );
    expect(await pendingView.findByText('当前团队：Infra Team（入队待审批）')).toBeInTheDocument();
    expect(pendingView.getByRole('status')).toHaveTextContent(
      '您的「Infra Team」入队申请正在等待管理员审批',
    );
    expect(pendingView.getByRole('button', { name: '完成入队以管理 Key' })).toBeInTheDocument();
    await pendingView.user.click(pendingView.getByRole('button', { name: '前往选择团队' }));
    expect(onGoOnboarding).toHaveBeenCalledTimes(1);
    pendingView.unmount();

    // 3. Member with no team
    router.get('/api/v1/me/dashboard', () =>
      jsonResponse(createDashboardPayload({ profile: createOnboardingMemberUser({ team: null }) })),
    );
    const noTeamView = renderWithProviders(
      <MemberDashboardPage onOpenCodexGuide={vi.fn()} onGoKeys={vi.fn()} />,
      { token: 'tok-no-team' },
    );
    expect(await noTeamView.findByText('尚未加入团队')).toBeInTheDocument();
    expect(noTeamView.getByRole('status')).toHaveTextContent('您尚未加入团队，加入团队后即可获得配额并创建 API Key');
    noTeamView.unmount();

    // 4. Admin with no team
    router.get('/api/v1/me/dashboard', () =>
      jsonResponse(createDashboardPayload({ profile: createAdminUser({ team: null }) })),
    );
    const adminView = renderWithProviders(
      <MemberDashboardPage onOpenCodexGuide={vi.fn()} onGoKeys={vi.fn()} />,
      { token: 'tok-admin' },
    );
    expect(await adminView.findByText('系统超级管理员')).toBeInTheDocument();
    expect(adminView.queryByRole('status')).not.toBeInTheDocument();
  });

  it('displays $0 blocked and 1d/7d exhausted quota alerts with Shanghai timezone reset hints', async () => {
    const { router } = installFetchMock();

    // 1. Blocked ($0 limit)
    router.get('/api/v1/me/dashboard', () =>
      jsonResponse(
        createDashboardPayload({
          profile: createMemberUser({
            quota: createQuotaWindow({ limit_1d: '0', usage_1d: '0' }),
          }),
        }),
      ),
    );
    const blockedView = renderWithProviders(
      <MemberDashboardPage onOpenCodexGuide={vi.fn()} onGoKeys={vi.fn()} />,
      { token: 'tok-blk' },
    );
    expect(await blockedView.findByRole('alert')).toHaveTextContent('$0（已封禁）');
    blockedView.unmount();

    // 2. Both 1d and 7d exhausted on Wednesday 23:30 Asia/Shanghai (UTC 15:30) -> minutes for 1d, days+hours for 7d
    vi.setSystemTime(new Date('2026-04-01T15:30:00.000Z')); // Wed 23:30 CST
    router.get('/api/v1/me/dashboard', () =>
      jsonResponse(
        createDashboardPayload({
          profile: createMemberUser({
            quota: createQuotaWindow({
              limit_1d: '10.00',
              usage_1d: '12.00',
              limit_7d: '50.00',
              usage_7d: '50.00',
            }),
          }),
        }),
      ),
    );
    const bothView = renderWithProviders(
      <MemberDashboardPage onOpenCodexGuide={vi.fn()} onGoKeys={vi.fn()} />,
      { token: 'tok-both' },
    );
    const bothAlert = await bothView.findByRole('alert');
    expect(bothAlert).toHaveTextContent('1d 日额度预计 30 分钟后重置');
    expect(bothAlert).toHaveTextContent('；');
    expect(bothAlert).toHaveTextContent('7d 周额度预计 4 天 0 小时后重置');
    bothView.unmount();

    // 3. Sunday 10:00 Asia/Shanghai (UTC 02:00) -> hours+mins for 1d and 7d
    vi.setSystemTime(new Date('2026-04-05T02:00:00.000Z')); // Sun 10:00 CST
    router.get('/api/v1/me/dashboard', () =>
      jsonResponse(
        createDashboardPayload({
          profile: createMemberUser({
            quota: createQuotaWindow({
              limit_1d: '10.00',
              usage_1d: '10.00',
              limit_7d: '50.00',
              usage_7d: '60.00',
            }),
          }),
        }),
      ),
    );
    const sunView = renderWithProviders(
      <MemberDashboardPage onOpenCodexGuide={vi.fn()} onGoKeys={vi.fn()} />,
      { token: 'tok-sun' },
    );
    const sunAlert = await sunView.findByRole('alert');
    expect(sunAlert).toHaveTextContent('1d 日额度预计 14 小时 0 分钟后重置');
    expect(sunAlert).toHaveTextContent('7d 周额度预计 14 小时 0 分钟后重置');
  });

  it('exercises DailyCostChart SVG branches: single point, filled multi-day gap, negative clamp, hover/focus/blur/click/mouseleave, and activeIdx out-of-bounds recovery', async () => {
    const { router } = installFetchMock();

    // 1. Multi-day with gap (2026-04-01 .. 2026-04-04 -> 4 filled points) + negative value clamped to 0 + high axis scale
    router.get('/api/v1/me/dashboard', () =>
      jsonResponse(
        createDashboardPayload({
          daily_usage: [
            { date: '2026-04-01', requests: 2, total_tokens: 1000, actual_cost: '-5.00' },
            { date: '2026-04-02', requests: 5, total_tokens: 2000, actual_cost: '0.0042' },
            { date: '2026-04-04', requests: 30, total_tokens: 900_000, actual_cost: '1200.00' },
          ],
        }),
      ),
    );

    const { queryClient } = renderWithProviders(
      <MemberDashboardPage onOpenCodexGuide={vi.fn()} onGoKeys={vi.fn()} />,
      { token: 'tok-chart' },
    );

    const svg = await screen.findByRole('img', { name: '近 30 日额度消耗趋势图' });
    // Area path + Line path both rendered for >=2 points
    expect(svg.querySelectorAll('path')).toHaveLength(2);
    // High value formats with 'k' suffix on Y axis
    expect(within(svg).getByText('$1.4k')).toBeInTheDocument();
    expect(within(svg).getByText('$0')).toBeInTheDocument();

    // 4 interactive point buttons (04-01, 04-02, gap 04-03, 04-04)
    const pt0 = screen.getByRole('button', { name: /2026-04-01/ });
    const pt1 = screen.getByRole('button', { name: /2026-04-02/ });
    const ptGap = screen.getByRole('button', { name: /2026-04-03/ });
    const ptLast = screen.getByRole('button', { name: /2026-04-04/ });

    // Negative cost clamped to $0.0000 in aria-label
    expect(pt0).toHaveAttribute('aria-label', '2026-04-01：消耗 $0.0000，请求 2 次');
    expect(ptGap).toHaveAttribute('aria-label', '2026-04-03：消耗 $0.0000，请求 0 次');

    // Default active point is last point (2026-04-04)
    expect(screen.getByText('2026-04-04')).toBeInTheDocument();

    // Hover point 1 (micro cost < 0.01 shows 4 decimal places)
    fireEvent.mouseEnter(pt1);
    expect(screen.getByText('2026-04-02')).toBeInTheDocument();
    expect(screen.getByText('$0.0042')).toBeInTheDocument();

    // Mouse leave on SVG clears activeIdx back to last point
    fireEvent.mouseLeave(svg);
    expect(screen.getByText('2026-04-04')).toBeInTheDocument();

    // Focus point 0 -> selects 2026-04-01; blur clears back to last point
    fireEvent.focus(pt0);
    expect(screen.getByText('2026-04-01')).toBeInTheDocument();
    fireEvent.blur(pt0);
    expect(screen.getByText('2026-04-04')).toBeInTheDocument();

    // Click last point (activeIdx = 3), then shrink dataset to 1 point -> activeIdx out-of-bounds guard falls back safely
    fireEvent.click(ptLast);
    expect(screen.getByText('2026-04-04')).toBeInTheDocument();

    router.get('/api/v1/me/dashboard', () =>
      jsonResponse(
        createDashboardPayload({
          daily_usage: [
            { date: '2026-04-10', requests: 3, total_tokens: 500, actual_cost: '0.00005' },
          ],
        }),
      ),
    );
    await act(async () => {
      await queryClient.invalidateQueries({ queryKey: ['member-dashboard'] });
    });

    // Single-point chart: no area/line paths, activePoint falls back safely to 2026-04-10, micro axis ticks <$0.0001
    expect(await screen.findByText('2026-04-10')).toBeInTheDocument();
    const svgSingle = screen.getByRole('img', { name: '近 30 日额度消耗趋势图' });
    expect(svgSingle.querySelectorAll('path')).toHaveLength(0);
    expect(within(svgSingle).getAllByText('<$0.0001').length).toBeGreaterThanOrEqual(1);
  });

  it('handles invalid date strings and medium/small USD axis ticks in DailyCostChart', async () => {
    const { router } = installFetchMock();
    router.get('/api/v1/me/dashboard', () =>
      jsonResponse(
        createDashboardPayload({
          daily_usage: [
            { date: 'not-a-date', requests: 1, total_tokens: 10, actual_cost: '0.002' },
            { date: 'also-invalid', requests: 2, total_tokens: 20, actual_cost: '0.004' },
          ],
        }),
      ),
    );

    const view1 = renderWithProviders(
      <MemberDashboardPage onOpenCodexGuide={vi.fn()} onGoKeys={vi.fn()} />,
      { token: 'tok-chart-2' },
    );
    const svg1 = await view1.findByRole('img', { name: '近 30 日额度消耗趋势图' });
    expect(within(svg1).getByText('$0.0046')).toBeInTheDocument();
    view1.unmount();

    // Test $10+ and $0.01..$10 axis formatting + >35 day span clamp
    router.get('/api/v1/me/dashboard', () =>
      jsonResponse(
        createDashboardPayload({
          daily_usage: [
            { date: '2026-01-01', requests: 1, total_tokens: 10, actual_cost: '12.00' },
            { date: '2026-03-01', requests: 2, total_tokens: 20, actual_cost: '15.00' },
          ],
        }),
      ),
    );
    const view2 = renderWithProviders(
      <MemberDashboardPage onOpenCodexGuide={vi.fn()} onGoKeys={vi.fn()} />,
      { token: 'tok-chart-3' },
    );
    const svg2 = await view2.findByRole('img', { name: '近 30 日额度消耗趋势图' });
    // Guard caps filled days at 35 (2026-01-01..2026-02-04; max=12 -> 12*1.15=13.8 -> $14 and $6.90)
    expect(within(svg2).getAllByRole('button')).toHaveLength(35);
    expect(within(svg2).getByText('$14')).toBeInTheDocument();
    expect(within(svg2).getByText('$6.90')).toBeInTheDocument();
    view2.unmount();

    // All-zero costs -> maxCost falls back to 1 (covers maxCost cond-expr#1)
    router.get('/api/v1/me/dashboard', () =>
      jsonResponse(
        createDashboardPayload({
          daily_usage: [
            { date: '2026-04-01', requests: 0, total_tokens: 0, actual_cost: '0' },
            { date: '2026-04-02', requests: 0, total_tokens: 0, actual_cost: '-2' },
          ],
        }),
      ),
    );
    const view3 = renderWithProviders(
      <MemberDashboardPage onOpenCodexGuide={vi.fn()} onGoKeys={vi.fn()} />,
      { token: 'tok-chart-zero' },
    );
    const svg3 = await view3.findByRole('img', { name: '近 30 日额度消耗趋势图' });
    expect(within(svg3).getByText('$1.00')).toBeInTheDocument();
    expect(within(svg3).getByText('$0.50')).toBeInTheDocument();
    view3.unmount();

    // Non-Error dashboard rejection fallback + no-token disabled state
    router.get('/api/v1/me/dashboard', () => {
      throw 'raw-dashboard-error';
    });
    const view4 = renderWithProviders(
      <MemberDashboardPage onOpenCodexGuide={vi.fn()} onGoKeys={vi.fn()} />,
      { token: 'tok-dash-nonerr' },
    );
    expect(await view4.findByText('服务暂时不可达，请稍后重试')).toBeInTheDocument();
    view4.unmount();

    // Without token: query disabled & refetchInterval returns false
    const view5 = renderWithProviders(
      <MemberDashboardPage onOpenCodexGuide={vi.fn()} onGoKeys={vi.fn()} />,
      { token: null },
    );
    expect(view5.container.querySelector('.g-skeleton')).toBeTruthy();
  });
});

// ============================================================================
// MemberKeysPage
// ============================================================================

describe('MemberKeysPage', () => {
  it('renders loading, error with retry, empty state, and empty-pools disabled state (R2-095)', async () => {
    let resolveKeys!: (res: Response) => void;
    const { router } = installFetchMock();
    router.once(
      'GET',
      '/api/v1/me/keys',
      () =>
        new Promise<Response>((resolve) => {
          resolveKeys = resolve;
        }),
    );
    router.get('/api/v1/me/groups', () => jsonResponse({ groups: [] }));

    const { user, container } = renderWithProviders(
      <MemberKeysPage user={createMemberUser()} onOpenCodexGuide={vi.fn()} />,
      { token: 'tok-keys-1' },
    );

    expect(screen.getByText('加载中…')).toBeInTheDocument();
    resolveKeys(apiErrorResponse(500, 'ERR', '读取密钥失败'));
    expect(await screen.findByText(/加载 API Key 失败：读取密钥失败/)).toBeInTheDocument();

    router.get('/api/v1/me/keys', () => jsonResponse({ keys: [] }));
    await user.click(screen.getByRole('button', { name: '重试' }));
    expect(await screen.findByText('暂无 API Key')).toBeInTheDocument();

    // Empty groups disables create button and shows amber hint
    expect(screen.getByText(/所在团队暂未分配可用路由池/)).toBeInTheDocument();
    expect(screen.getByRole('button', { name: '创建 Key' })).toBeDisabled();

    // Forced submit with valid name but empty groups triggers group validation
    fireEvent.change(screen.getByPlaceholderText('如 codex-macbook'), { target: { value: 'k1' } });
    fireEvent.submit(container.querySelector('form')!);
    expect(await screen.findByRole('alert')).toHaveTextContent('请选择有效的绑定路由池');
  });

  it('displays blocked and exhausted user-level quota alert banners', async () => {
    const { router } = installFetchMock();
    router.get('/api/v1/me/keys', () => jsonResponse({ keys: [] }));
    router.get('/api/v1/me/groups', () => jsonResponse({ groups: [createGroupItem()] }));

    const blockedView = renderWithProviders(
      <MemberKeysPage
        user={createMemberUser({ quota: createQuotaWindow({ limit_7d: '0' }) })}
        onOpenCodexGuide={vi.fn()}
      />,
      { token: 'tok-k-blk' },
    );
    expect(await blockedView.findByRole('alert')).toHaveTextContent('当前个人配额已被设为 $0（封禁）');
    blockedView.unmount();

    const exhaustedView = renderWithProviders(
      <MemberKeysPage
        user={createMemberUser({
          quota: createQuotaWindow({ limit_1d: '10', usage_1d: '10.5' }),
        })}
        onOpenCodexGuide={vi.fn()}
      />,
      { token: 'tok-k-exh' },
    );
    expect(await exhaustedView.findByRole('alert')).toHaveTextContent('个人 1d 或 7d 总额度已耗尽');
  });

  it('validates create form, handles TEAM_CHANGED_CONCURRENTLY 409, creates key, copies plaintext (success & failure), and auto-resets stale groupId', async () => {
    const poolA = createGroupItem({ id: 1, name: 'Pool Alpha', rate_multiplier: '1.0' });
    const poolB = createGroupItem({ id: 2, name: 'Pool Beta', rate_multiplier: '1.5' });
    const { router } = installFetchMock();
    router.get('/api/v1/me/keys', () => jsonResponse({ keys: [] }));
    router.get('/api/v1/me/groups', () => jsonResponse({ groups: [poolA, poolB] }));

    const onOpenCodexGuide = vi.fn();
    const { user, container, queryClient } = renderWithProviders(
      <MemberKeysPage user={createMemberUser()} onOpenCodexGuide={onOpenCodexGuide} />,
      { token: 'tok-keys-create' },
    );

    await screen.findByRole('option', { name: 'Pool Alpha (1x)' });
    const form = container.querySelector('form')!;
    const nameInput = screen.getByPlaceholderText('如 codex-macbook');
    const poolSelect = screen.getByLabelText('绑定路由池') as HTMLSelectElement;
    const limit1dInput = screen.getByPlaceholderText('留空不限');
    const limit7dInput = screen.getByPlaceholderText('周一至周日，留空不限');

    // Validation: blank spaces name
    fireEvent.change(nameInput, { target: { value: '   ' } });
    fireEvent.submit(form);
    expect(await screen.findByRole('alert')).toHaveTextContent('Key 名称不能为空或纯空格');

    // Validation: >80 chars name
    fireEvent.change(nameInput, { target: { value: 'k'.repeat(81) } });
    fireEvent.submit(form);
    expect(await screen.findByRole('alert')).toHaveTextContent('Key 名称不能超过 80 个字符');

    // Validation: negative / >10_000_000 limits
    fireEvent.change(nameInput, { target: { value: 'valid-key' } });
    fireEvent.change(limit1dInput, { target: { value: '-1' } });
    fireEvent.submit(form);
    expect(await screen.findByRole('alert')).toHaveTextContent('1d 日限额 需为 0 至 10,000,000 之间的合法数值');

    fireEvent.change(limit1dInput, { target: { value: '20' } });
    fireEvent.change(limit7dInput, { target: { value: '20000000' } });
    fireEvent.submit(form);
    expect(await screen.findByRole('alert')).toHaveTextContent('7d 周限额 需为 0 至 10,000,000 之间的合法数值');

    // Select Pool Beta, then simulate server removing Pool Beta -> groupId auto-resets to Pool Alpha (R2-095)
    await user.selectOptions(poolSelect, '2');
    expect(poolSelect.value).toBe('2');

    router.get('/api/v1/me/groups', () => jsonResponse({ groups: [poolA] }));
    await act(async () => {
      await queryClient.invalidateQueries({ queryKey: ['member-groups'] });
    });
    await waitFor(() => expect(poolSelect.value).toBe('1'));

    // 409 TEAM_CHANGED_CONCURRENTLY error handling
    fireEvent.change(limit7dInput, { target: { value: '100' } });
    router.once('POST', '/api/v1/me/keys', () =>
      apiErrorResponse(409, 'TEAM_CHANGED_CONCURRENTLY', 'team changed'),
    );
    fireEvent.submit(form);
    expect(await screen.findByRole('alert')).toHaveTextContent(
      '您的团队归属刚刚发生变更，请刷新页面后重试',
    );

    // Non-Error fallback
    router.once('POST', '/api/v1/me/keys', () => {
      throw 'raw-create-err';
    });
    fireEvent.submit(form);
    expect(await screen.findByRole('alert')).toHaveTextContent('创建 API Key 失败');

    // Successful create + duplicate submit guard
    let resolveCreate!: (res: Response) => void;
    router.once(
      'POST',
      '/api/v1/me/keys',
      () =>
        new Promise<Response>((resolve) => {
          resolveCreate = resolve;
        }),
    );
    fireEvent.submit(form);
    expect(screen.getByRole('button', { name: '创建中…' })).toBeDisabled();
    fireEvent.submit(form);
    expect(router.callsFor('/api/v1/me/keys', 'POST')).toHaveLength(3);

    const createdKeyItem = createApiKeyItem({ id: 901, name: 'valid-key', masked_key: 'sk-live…901' });
    router.get('/api/v1/me/keys', () => jsonResponse({ keys: [createdKeyItem] }));

    await act(async () => {
      resolveCreate(jsonResponse({ id: 901, key: 'sk-plain-once-901' }));
    });

    expect(await screen.findByText('sk-plain-once-901')).toBeInTheDocument();
    expect(router.lastCall('/api/v1/me/keys', 'POST')?.json()).toEqual({
      name: 'valid-key',
      group_id: 1,
      rate_limit_1d: '20',
      rate_limit_7d: '100',
    });

    // Copy failure feedback (clipboard rejects + execCommand returns false)
    vi.spyOn(navigator.clipboard, 'writeText').mockRejectedValueOnce(new Error('denied'));
    const origExec = document.execCommand;
    document.execCommand = vi.fn(() => false);
    try {
      await user.click(screen.getByRole('button', { name: '复制 Key' }));
      expect(await screen.findByText('无法访问剪贴板，请手动选中密钥复制')).toBeInTheDocument();
    } finally {
      document.execCommand = origExec;
    }

    // Copy success feedback + repeat click clears previous timer + 1800ms timer resets copied state
    vi.useFakeTimers();
    const writeSpy = vi.spyOn(navigator.clipboard, 'writeText').mockResolvedValue(undefined);
    fireEvent.click(screen.getByRole('button', { name: '复制 Key' }));
    await act(async () => {
      await Promise.resolve();
    });
    expect(writeSpy).toHaveBeenCalledWith('sk-plain-once-901');
    expect(screen.getByRole('button', { name: '已复制' })).toBeInTheDocument();

    // Second copy while timer active clears previous timer
    fireEvent.click(screen.getByRole('button', { name: '已复制' }));
    await act(async () => {
      await Promise.resolve();
    });
    act(() => {
      vi.advanceTimersByTime(1800);
    });
    expect(screen.getByRole('button', { name: '复制 Key' })).toBeInTheDocument();
    vi.useRealTimers();

    // Empty groups after selection resets groupId to '' (R2-095)
    router.get('/api/v1/me/groups', () => jsonResponse({}));
    await act(async () => {
      await queryClient.invalidateQueries({ queryKey: ['member-groups'] });
    });
    await waitFor(() => expect(poolSelect.value).toBe(''));
    // Restore groups
    router.get('/api/v1/me/groups', () => jsonResponse({ groups: [poolA] }));
    await act(async () => {
      await queryClient.invalidateQueries({ queryKey: ['member-groups'] });
    });
    await waitFor(() => expect(poolSelect.value).toBe('1'));

    // Codex guide actions pass newPlainKey while banner is open
    await user.click(screen.getByRole('button', { name: '一键生成 Codex 配置' }));
    expect(onOpenCodexGuide).toHaveBeenLastCalledWith('sk-plain-once-901');

    await user.click(screen.getByRole('button', { name: 'Codex CLI 配置模板' }));
    expect(onOpenCodexGuide).toHaveBeenLastCalledWith('sk-plain-once-901');

    // Row "使用" button passes newPlainKey when key.id === newPlainKeyId
    const rowUseBtn = await screen.findByRole('button', { name: '使用' });
    await user.click(rowUseBtn);
    expect(onOpenCodexGuide).toHaveBeenLastCalledWith('sk-plain-once-901');

    // Close plaintext banner clears newPlainKey & newPlainKeyId
    await user.click(screen.getByRole('button', { name: '关闭明文提示' }));
    expect(screen.queryByText('sk-plain-once-901')).not.toBeInTheDocument();

    await user.click(screen.getByRole('button', { name: 'Codex CLI 配置模板' }));
    expect(onOpenCodexGuide).toHaveBeenLastCalledWith(undefined);
    await user.click(rowUseBtn);
    expect(onOpenCodexGuide).toHaveBeenLastCalledWith(undefined);
  });

  it('renders active, expired, and disabled keys and handles revoke confirmation (cancel, error, success clearing plaintext banner)', async () => {
    const activeKey = createApiKeyItem({
      id: 401,
      name: 'active-dev',
      masked_key: 'sk-act…401',
      status: 'active',
      expires_at: '2099-01-01T00:00:00.000Z',
    });
    const expiredKey = createApiKeyItem({
      id: 402,
      name: 'expired-ci',
      masked_key: 'sk-exp…402',
      status: 'active',
      expires_at: '2020-01-01T00:00:00.000Z',
      group_name: '',
    });
    const disabledKey = createApiKeyItem({
      id: 403,
      name: 'disabled-old',
      masked_key: 'sk-dis…403',
      status: 'disabled',
      expires_at: null,
    });

    const { router } = installFetchMock();
    router.get('/api/v1/me/keys', () => jsonResponse({ keys: [activeKey, expiredKey, disabledKey] }));
    router.get('/api/v1/me/groups', () => jsonResponse({ groups: [createGroupItem()] }));
    router.post('/api/v1/me/keys', () => jsonResponse({ id: 401, key: 'sk-match-401' }));

    const { user } = renderWithProviders(
      <MemberKeysPage user={createMemberUser()} onOpenCodexGuide={vi.fn()} />,
      { token: 'tok-keys-del' },
    );

    expect(await screen.findByText('active-dev')).toBeInTheDocument();
    expect(screen.getByText('正常')).toBeInTheDocument();
    expect(screen.getByText('已过期')).toBeInTheDocument();
    expect(screen.getByText('已超过有效期')).toBeInTheDocument();
    expect(screen.getByText('已停用')).toBeInTheDocument();
    expect(screen.getByText(/已停用（可能因换队、路由池变更或管理员停用）/)).toBeInTheDocument();

    // Only active non-expired key has enabled "使用" button
    const useBtns = screen.getAllByRole('button', { name: '使用' });
    expect(useBtns).toHaveLength(3);
    expect(useBtns.filter((b) => !(b as HTMLButtonElement).disabled)).toHaveLength(1);

    // Create key returning id 401 so plaintext banner opens for id 401
    await user.type(screen.getByPlaceholderText('如 codex-macbook'), 'temp');
    await user.click(screen.getByRole('button', { name: '创建 Key' }));
    expect(await screen.findByText('sk-match-401')).toBeInTheDocument();

    // Open confirm dialog and cancel
    await user.click(screen.getByRole('button', { name: '吊销并删除 API Key active-dev' }));
    expect(screen.getByRole('dialog', { name: '吊销并删除 API Key' })).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: '取消' }));
    expect(screen.queryByRole('dialog')).not.toBeInTheDocument();

    // Delete failure shows error toast
    router.once('DELETE', '/api/v1/me/keys/401', () =>
      apiErrorResponse(500, 'DELETE_FAIL', '吊销失败'),
    );
    await user.click(screen.getByRole('button', { name: '吊销并删除 API Key active-dev' }));
    await user.click(screen.getByRole('button', { name: '确认吊销' }));
    expect(await screen.findByText('吊销失败')).toBeInTheDocument();

    // Delete success removes key and clears matching plaintext banner
    router.once('DELETE', '/api/v1/me/keys/401', () => jsonResponse({ deleted: true }));
    router.get('/api/v1/me/keys', () => jsonResponse({ keys: [expiredKey, disabledKey] }));
    await user.click(screen.getByRole('button', { name: '确认吊销' }));

    await waitFor(() => expect(screen.queryByRole('dialog')).not.toBeInTheDocument());
    expect(screen.queryByText('sk-match-401')).not.toBeInTheDocument();
    expect(await screen.findByText('已吊销并删除 API Key「active-dev」')).toBeInTheDocument();

    // Create key without id field + delete a different key keeps plaintext banner open
    router.post('/api/v1/me/keys', () => jsonResponse({ key: 'sk-no-id-banner' }));
    await user.type(screen.getByPlaceholderText('如 codex-macbook'), 'no-id-key');
    await user.click(screen.getByRole('button', { name: '创建 Key' }));
    expect(await screen.findByText('sk-no-id-banner')).toBeInTheDocument();

    router.once('DELETE', '/api/v1/me/keys/402', () => jsonResponse({ deleted: true }));
    router.get('/api/v1/me/keys', () => jsonResponse({}));
    await user.click(screen.getByRole('button', { name: '吊销并删除 API Key expired-ci' }));
    await user.click(screen.getByRole('button', { name: '确认吊销' }));
    await waitFor(() => expect(screen.queryByRole('dialog')).not.toBeInTheDocument());
    expect(screen.getByText('sk-no-id-banner')).toBeInTheDocument();

    // Non-Error keys fetch fallback
    router.get('/api/v1/me/keys', () => {
      throw 'raw-keys-err';
    });
    const errView = renderWithProviders(
      <MemberKeysPage user={createMemberUser()} onOpenCodexGuide={vi.fn()} />,
      { token: 'tok-keys-nonerr' },
    );
    expect(await errView.findByText(/加载 API Key 失败：请重试/)).toBeInTheDocument();
  });

  it('preserves plaintext banner when deleting a non-matching key id (L167), resets groupId on pool removal (L87-91), and clears copy timer on unmount (L53/L185)', async () => {
    const keyA = createApiKeyItem({ id: 601, name: 'key-a', masked_key: 'sk-a…601' });
    const keyB = createApiKeyItem({ id: 602, name: 'key-b', masked_key: 'sk-b…602' });
    const pool1 = createGroupItem({ id: 11, name: 'Pool One' });
    const pool2 = createGroupItem({ id: 12, name: 'Pool Two' });

    const { router } = installFetchMock();
    router.get('/api/v1/me/keys', () => jsonResponse({ keys: [keyA, keyB] }));
    router.get('/api/v1/me/groups', () => jsonResponse({ groups: [pool1, pool2] }));
    router.post('/api/v1/me/keys', () => jsonResponse({ id: 601, key: 'sk-banner-601' }));
    router.delete('/api/v1/me/keys/602', () => jsonResponse({ deleted: true }));

    const { user, queryClient, unmount } = renderWithProviders(
      <MemberKeysPage user={createMemberUser()} onOpenCodexGuide={vi.fn()} />,
      { token: 'tok-keys-edge' },
    );

    const poolSelect = (await screen.findByLabelText('绑定路由池')) as HTMLSelectElement;
    await waitFor(() => expect(poolSelect.value).toBe('11'));

    // Select pool 12, then remove all pools -> groupId resets to '' (L87-88)
    await user.selectOptions(poolSelect, '12');
    expect(poolSelect.value).toBe('12');
    router.get('/api/v1/me/groups', () => jsonResponse({ groups: [] }));
    await act(async () => {
      await queryClient.invalidateQueries({ queryKey: ['member-groups'] });
    });
    await waitFor(() => expect(poolSelect.value).toBe(''));

    // Restore pools -> auto-selects pool 11 (L91)
    router.get('/api/v1/me/groups', () => jsonResponse({ groups: [pool1] }));
    await act(async () => {
      await queryClient.invalidateQueries({ queryKey: ['member-groups'] });
    });
    await waitFor(() => expect(poolSelect.value).toBe('11'));

    // Create key returning id=601 -> banner displays sk-banner-601
    await user.type(screen.getByPlaceholderText('如 codex-macbook'), 'key-a');
    await user.click(screen.getByRole('button', { name: '创建 Key' }));
    expect(await screen.findByText('sk-banner-601')).toBeInTheDocument();

    // Delete DIFFERENT key (id=602 != newPlainKeyId 601): banner MUST remain visible (L167 false branch)
    router.get('/api/v1/me/keys', () => jsonResponse({ keys: [keyA] }));
    await user.click(screen.getByRole('button', { name: '吊销并删除 API Key key-b' }));
    await user.click(screen.getByRole('button', { name: '确认吊销' }));
    await waitFor(() => expect(screen.queryByRole('dialog')).not.toBeInTheDocument());
    expect(screen.getByText('sk-banner-601')).toBeInTheDocument();

    // Copy failure branch (L185) then copy success followed by immediate unmount to hit L53 timer cleanup
    vi.spyOn(navigator.clipboard, 'writeText').mockRejectedValueOnce(new Error('no perm'));
    const origExec = document.execCommand;
    document.execCommand = vi.fn(() => false);
    try {
      await user.click(screen.getByRole('button', { name: '复制 Key' }));
      expect(await screen.findByText('无法访问剪贴板，请手动选中密钥复制')).toBeInTheDocument();
    } finally {
      document.execCommand = origExec;
    }

    vi.spyOn(navigator.clipboard, 'writeText').mockResolvedValueOnce(undefined);
    await user.click(screen.getByRole('button', { name: '复制 Key' }));
    expect(await screen.findByRole('button', { name: '已复制' })).toBeInTheDocument();

    // Unmount while copyTimerRef is pending -> cleanly executes clearTimeout in cleanup effect
    unmount();
  });

  it('always supports revealing/copying stored plaintext keys in list, passes real key to Codex guide, and degrades legacy keys gracefully', async () => {
    const storedKey = createApiKeyItem({
      id: 701,
      name: 'persisted-key',
      key: 'sk-persisted-plaintext-701',
      masked_key: 'sk-per…0701',
      status: 'active',
      expires_at: null,
    });
    const legacyKey = createApiKeyItem({
      id: 702,
      name: 'legacy-key',
      key: null,
      masked_key: 'sk-old…0702',
      status: 'active',
      expires_at: null,
    });

    const { router } = installFetchMock();
    router.get('/api/v1/me/keys', () => jsonResponse({ keys: [storedKey, legacyKey] }));
    router.get('/api/v1/me/groups', () => jsonResponse({ groups: [createGroupItem()] }));
    router.delete('/api/v1/me/keys/701', () => jsonResponse({ deleted: true }));

    const onOpenCodexGuide = vi.fn();
    const { user, unmount } = renderWithProviders(
      <MemberKeysPage user={createMemberUser()} onOpenCodexGuide={onOpenCodexGuide} />,
      { token: 'tok-keys-reveal' },
    );

    expect(await screen.findByText('persisted-key')).toBeInTheDocument();
    expect(screen.getByText('sk-per…0701')).toBeInTheDocument();
    expect(screen.queryByText('sk-persisted-plaintext-701')).not.toBeInTheDocument();
    expect(screen.getByText('历史密钥')).toBeInTheDocument();

    // Reveal and hide plaintext inline in key list
    const revealBtn = screen.getByRole('button', { name: '显示 API Key persisted-key 明文' });
    expect(revealBtn).toHaveAttribute('aria-pressed', 'false');
    await user.click(revealBtn);
    expect(screen.getByText('sk-persisted-plaintext-701')).toBeInTheDocument();
    const hideBtn = screen.getByRole('button', { name: '隐藏 API Key persisted-key 明文' });
    expect(hideBtn).toHaveAttribute('aria-pressed', 'true');
    await user.click(hideBtn);
    expect(screen.queryByText('sk-persisted-plaintext-701')).not.toBeInTheDocument();

    // Header "Codex CLI 配置模板" and row "使用" automatically pass stored plaintext key; legacy row passes undefined
    await user.click(screen.getByRole('button', { name: 'Codex CLI 配置模板' }));
    expect(onOpenCodexGuide).toHaveBeenLastCalledWith('sk-persisted-plaintext-701');
    const useBtns = screen.getAllByRole('button', { name: '使用' });
    await user.click(useBtns[0]);
    expect(onOpenCodexGuide).toHaveBeenLastCalledWith('sk-persisted-plaintext-701');
    await user.click(useBtns[1]);
    expect(onOpenCodexGuide).toHaveBeenLastCalledWith(undefined);

    // Inline row copy failure & success + timer reset + repeat click clearing previous timer
    const copyRowBtn = screen.getByRole('button', { name: '复制 API Key persisted-key' });
    vi.spyOn(navigator.clipboard, 'writeText').mockRejectedValueOnce(new Error('denied'));
    const origExec = document.execCommand;
    document.execCommand = vi.fn(() => false);
    try {
      await user.click(copyRowBtn);
      expect(await screen.findByText('无法访问剪贴板，请手动展开明文复制')).toBeInTheDocument();
    } finally {
      document.execCommand = origExec;
    }

    vi.useFakeTimers();
    const writeSpy = vi.spyOn(navigator.clipboard, 'writeText').mockResolvedValue(undefined);
    fireEvent.click(copyRowBtn);
    await act(async () => {
      await Promise.resolve();
    });
    expect(writeSpy).toHaveBeenCalledWith('sk-persisted-plaintext-701');
    expect(copyRowBtn).toHaveAttribute('title', '已复制');

    // Second copy while timer pending clears previous timer, then 1800ms resets title
    fireEvent.click(copyRowBtn);
    await act(async () => {
      await Promise.resolve();
    });
    act(() => {
      vi.advanceTimersByTime(1800);
    });
    expect(copyRowBtn).toHaveAttribute('title', '复制完整 API Key');
    vi.useRealTimers();

    // Reveal + copy then delete key 701 -> cleans up revealedIds & copiedKeyId cleanly
    await user.click(screen.getByRole('button', { name: '显示 API Key persisted-key 明文' }));
    vi.spyOn(navigator.clipboard, 'writeText').mockResolvedValueOnce(undefined);
    await user.click(copyRowBtn);
    router.get('/api/v1/me/keys', () => jsonResponse({ keys: [legacyKey] }));
    await user.click(screen.getByRole('button', { name: '吊销并删除 API Key persisted-key' }));
    await user.click(screen.getByRole('button', { name: '确认吊销' }));
    await waitFor(() => expect(screen.queryByRole('dialog')).not.toBeInTheDocument());
    expect(screen.queryByText('sk-persisted-plaintext-701')).not.toBeInTheDocument();

    // Unmount cleans up pending rowCopyTimerRef
    unmount();
  });

  it('guards async clipboard copy against out-of-order races, unmount, and stale disabled newPlainKey in Codex guide', async () => {
    const key1 = createApiKeyItem({
      id: 801,
      name: 'first-key',
      key: 'sk-first-801',
      masked_key: 'sk-fir…0801',
      status: 'active',
    });
    const key2 = createApiKeyItem({
      id: 802,
      name: 'second-key',
      key: 'sk-second-802',
      masked_key: 'sk-sec…0802',
      status: 'active',
    });

    const { router } = installFetchMock();
    router.get('/api/v1/me/keys', () => jsonResponse({ keys: [key1, key2] }));
    router.get('/api/v1/me/groups', () => jsonResponse({ groups: [createGroupItem()] }));
    router.post('/api/v1/me/keys', () => jsonResponse({ id: 801, key: 'sk-first-801' }));

    const onOpenCodexGuide = vi.fn();
    const { user, queryClient, unmount } = renderWithProviders(
      <MemberKeysPage user={createMemberUser()} onOpenCodexGuide={onOpenCodexGuide} />,
      { token: 'tok-keys-race' },
    );

    expect(await screen.findByText('first-key')).toBeInTheDocument();

    // Out-of-order clipboard copy: click key1 (slow), then click key2 (fast) -> slow key1 resolve must NOT overwrite key2 copied state
    let resolveCopy1!: () => void;
    let resolveCopy2!: () => void;
    const writeSpy = vi
      .spyOn(navigator.clipboard, 'writeText')
      .mockImplementationOnce(
        () =>
          new Promise<void>((r) => {
            resolveCopy1 = r;
          }),
      )
      .mockImplementationOnce(
        () =>
          new Promise<void>((r) => {
            resolveCopy2 = r;
          }),
      );

    const copyBtn1 = screen.getByRole('button', { name: '复制 API Key first-key' });
    const copyBtn2 = screen.getByRole('button', { name: '复制 API Key second-key' });
    await user.click(copyBtn1);
    await user.click(copyBtn2);
    expect(writeSpy).toHaveBeenCalledTimes(2);

    await act(async () => {
      resolveCopy2();
      await Promise.resolve();
    });
    expect(copyBtn2).toHaveAttribute('title', '已复制');

    await act(async () => {
      resolveCopy1();
      await Promise.resolve();
    });
    expect(copyBtn2).toHaveAttribute('title', '已复制');
    expect(copyBtn1).toHaveAttribute('title', '复制完整 API Key');

    // Create key returning id=801, then refresh keys where id=801 becomes disabled -> header Codex guide falls back to key2 (sk-second-802)
    await user.type(screen.getByPlaceholderText('如 codex-macbook'), 'temp-banner');
    await user.click(screen.getByRole('button', { name: '创建 Key' }));
    expect(await screen.findByText('sk-first-801')).toBeInTheDocument();

    router.get('/api/v1/me/keys', () =>
      jsonResponse({ keys: [{ ...key1, status: 'disabled' }, key2] }),
    );
    await act(async () => {
      await queryClient.invalidateQueries({ queryKey: ['member-keys'] });
    });
    expect(await screen.findByText('已停用')).toBeInTheDocument();

    await user.click(screen.getByRole('button', { name: 'Codex CLI 配置模板' }));
    expect(onOpenCodexGuide).toHaveBeenLastCalledWith('sk-second-802');

    // Start banner copy, unmount before clipboard resolves -> no state update or orphan timer
    let resolveBannerCopy!: () => void;
    vi.spyOn(navigator.clipboard, 'writeText').mockImplementationOnce(
      () =>
        new Promise<void>((r) => {
          resolveBannerCopy = r;
        }),
    );
    await user.click(screen.getByRole('button', { name: '复制 Key' }));
    unmount();
    await act(async () => {
      resolveBannerCopy();
      await Promise.resolve();
    });
  });

  it('FE-01: does not poison auth-me cache or snapshot if cross-tab account switch occurs while dashboard fetch is in-flight', async () => {
    const userA = createMemberUser({ id: 101, email: 'a@example.com', username: 'UserA' });
    const userB = createMemberUser({ id: 202, email: 'b@example.com', username: 'UserB' });
    let resolveDash!: (res: Response) => void;
    const { router } = installFetchMock();
    router.get('/api/v1/me/dashboard', () => new Promise<Response>((r) => {
      resolveDash = r;
    }));

    const qc = new QueryClient({
      defaultOptions: { queries: { retry: false, gcTime: 60_000, staleTime: 0 } },
    });
    renderWithProviders(
      <MemberDashboardPage onOpenCodexGuide={vi.fn()} onGoKeys={vi.fn()} />,
      { token: 'token-A-dash', queryClient: qc },
    );

    await waitFor(() => expect(resolveDash).toBeDefined());

    // Simulate Tab 2 switching to User B while Tab 1's /me/dashboard for User A is still in-flight
    setStoredToken('token-B-dash');
    saveMatchingAuthSnapshot(userB, 'token-B-dash');
    qc.setQueryData(['auth-me'], userB);

    await act(async () => {
      resolveDash(jsonResponse(createDashboardPayload({ profile: userA })));
      await Promise.resolve();
    });

    // auth-me cache and localStorage snapshot MUST still belong to User B (not poisoned by User A)
    expect(qc.getQueryData(['auth-me'])).toEqual(userB);
    expect(loadMatchingAuthSnapshot()?.data).toEqual(userB);
  });

  it('syncs same-snapshot personal quota from GET /api/v1/me/keys into auth-me cache and guards cross-tab switch', async () => {
    const staleUser = createMemberUser({
      id: 301,
      email: 'qishu@example.com',
      username: 'qishu',
      concurrency_limit: 5,
      quota: {
        limit_5h: null,
        limit_1d: '500.00',
        limit_7d: '500.00',
        limit_total: null,
        usage_5h: '0.95',
        usage_1d: '0.95',
        usage_7d: '0.95',
        usage_total: '0.95',
      },
    });
    const freshQuota = {
      limit_5h: null,
      limit_1d: '500.00',
      limit_7d: '500.00',
      limit_total: null,
      usage_5h: '1.01',
      usage_1d: '1.01',
      usage_7d: '1.01',
      usage_total: '1.01',
    };
    const keyItem = createApiKeyItem({
      id: 901,
      name: 'codex-poolab',
      usage_1d: '1.01',
      usage_7d: '1.01',
    });

    const { router } = installFetchMock();
    router.get('/api/v1/me/keys', () =>
      jsonResponse({
        keys: [keyItem],
        quota: freshQuota,
        concurrency_limit: 8,
        rpm_limit: 60,
      }),
    );
    router.get('/api/v1/me/groups', () => jsonResponse({ groups: [createGroupItem()] }));

    const qc = new QueryClient({
      defaultOptions: { queries: { retry: false, gcTime: 60_000, staleTime: 0 } },
    });
    setStoredToken('token-qishu');
    saveMatchingAuthSnapshot(staleUser, 'token-qishu');
    const validatedUpdatedAt = Date.now() - 5_000;
    qc.setQueryData(['auth-me'], staleUser, { updatedAt: validatedUpdatedAt });

    const { unmount: unmountFirst, rerender } = renderWithProviders(
      <MemberKeysPage user={staleUser} onOpenCodexGuide={vi.fn()} />,
      { token: 'token-qishu', queryClient: qc },
    );

    await screen.findByText('codex-poolab');
    // Same-snapshot quota renders directly in DOM even while user prop still holds stale $0.95
    expect(screen.getAllByTitle('$1.01 / $500.00 (0%)')).toHaveLength(2);
    expect(screen.getByText('并发上限：8')).toBeInTheDocument();
    expect(qc.getQueryData(['auth-me'])).toEqual({
      ...staleUser,
      quota: freshQuota,
      concurrency_limit: 8,
      rpm_limit: 60,
    });
    // Preserves existing dataUpdatedAt without silently extending stale validation window
    expect(qc.getQueryState(['auth-me'])?.dataUpdatedAt).toBe(validatedUpdatedAt);
    expect(loadMatchingAuthSnapshot()?.data).toEqual({
      ...staleUser,
      quota: freshQuota,
      concurrency_limit: 8,
      rpm_limit: 60,
    });

    // Late out-of-order /api/v1/auth/me returning stale $0.95 must NOT regress MemberKeysPage DOM
    rerender(<MemberKeysPage user={staleUser} onOpenCodexGuide={vi.fn()} />);
    expect(screen.getAllByTitle('$1.01 / $500.00 (0%)')).toHaveLength(2);
    expect(screen.getByText('并发上限：8')).toBeInTheDocument();
    unmountFirst();

    // Cold-start (no ['auth-me'] cached yet) & unvalidated snapshot (updatedAt = 0):
    // MemberKeysPage still renders same-snapshot quota without extending unvalidated snapshot TTL
    const qcCold = new QueryClient({
      defaultOptions: { queries: { retry: false, gcTime: 60_000, staleTime: 0 } },
    });
    setStoredToken('token-cold');
    saveMatchingAuthSnapshot(staleUser, 'token-cold');
    qcCold.setQueryData(['auth-me'], staleUser, { updatedAt: 0 });
    const { unmount: unmountCold } = renderWithProviders(
      <MemberKeysPage user={staleUser} onOpenCodexGuide={vi.fn()} />,
      { token: 'token-cold', queryClient: qcCold },
    );
    await screen.findByText('codex-poolab');
    expect(screen.getAllByTitle('$1.01 / $500.00 (0%)')).toHaveLength(2);
    expect(qcCold.getQueryState(['auth-me'])?.dataUpdatedAt).toBe(0);
    // Unvalidated localStorage snapshot must NOT be overwritten/extended before /auth/me validates
    expect(loadMatchingAuthSnapshot()?.data).toEqual(staleUser);
    unmountCold();

    // Cross-tab account switch while /api/v1/me/keys is in-flight must NOT poison User B
    const userB = createMemberUser({ id: 302, email: 'other@example.com', username: 'Other' });
    let resolveKeys!: (res: Response) => void;
    router.get('/api/v1/me/keys', () => new Promise<Response>((r) => {
      resolveKeys = r;
    }));
    const qc2 = new QueryClient({
      defaultOptions: { queries: { retry: false, gcTime: 60_000, staleTime: 0 } },
    });
    qc2.setQueryData(['auth-me'], staleUser);
    const { unmount: unmountRace } = renderWithProviders(
      <MemberKeysPage user={staleUser} onOpenCodexGuide={vi.fn()} />,
      { token: 'token-A-keys', queryClient: qc2 },
    );
    await waitFor(() => expect(resolveKeys).toBeDefined());

    setStoredToken('token-B-keys');
    saveMatchingAuthSnapshot(userB, 'token-B-keys');
    qc2.setQueryData(['auth-me'], userB);

    await act(async () => {
      resolveKeys(jsonResponse({ keys: [keyItem], quota: freshQuota, concurrency_limit: 9 }));
      await Promise.resolve();
    });

    expect(qc2.getQueryData(['auth-me'])).toEqual(userB);
    expect(qc2.getQueryData(['member-keys-quota'])).toBeUndefined();
    expect(loadMatchingAuthSnapshot()?.data).toEqual(userB);
    unmountRace();
  });
});
