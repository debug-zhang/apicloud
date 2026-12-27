import { act, screen, waitFor, within } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { TeamPortalPage, type TeamViewTab } from '../../../pages/TeamPortalPage';
import {
  apiErrorResponse,
  createApiKeyItem,
  createErrorLogItem,
  createTeamMemberItem,
  createTeamOverview,
  createTeamPoolItem,
  createUsageLogItem,
  installFetchMock,
  jsonResponse,
  renderWithProviders,
} from '../../../test/testUtils';

afterEach(() => {
  vi.unstubAllGlobals();
});

const MUTATION_BUTTON_PATTERNS = /创建|新建|添加|编辑|修改|保存|删除|吊销|停用|启用|审批|批准|拒绝|调队|清零/;

function assertStrictlyReadOnly(container: HTMLElement) {
  expect(within(container).getByTestId('team-tl-readonly-view')).toBeInTheDocument();
  expect(within(container).getByText('团队 TL · 仅查看（只读）')).toBeInTheDocument();
  const buttons = within(container).queryAllByRole('button');
  for (const btn of buttons) {
    expect(btn.textContent ?? '').not.toMatch(MUTATION_BUTTON_PATTERNS);
  }
}

describe('TeamPortalPage (TL Strictly Read-Only)', () => {
  it('enforces read-only view across all 5 tabs and issues zero mutating HTTP requests', async () => {
    const { router } = installFetchMock();
    router.get('/api/v1/team/10/overview', () => jsonResponse(createTeamOverview()));
    router.get('/api/v1/team/10/members', () =>
      jsonResponse({ members: [createTeamMemberItem()] }),
    );
    router.get('/api/v1/team/10/keys', () =>
      jsonResponse({ keys: [createApiKeyItem({ masked_key: 'sk-mask…9999' })] }),
    );
    router.get('/api/v1/team/10/usage', () =>
      jsonResponse({ items: [createUsageLogItem()], total: 1 }),
    );
    router.get('/api/v1/team/10/errors', () =>
      jsonResponse({ items: [createErrorLogItem()], total: 1 }),
    );
    router.get('/api/v1/team/10/pools', () =>
      jsonResponse({ pools: [createTeamPoolItem()] }),
    );

    const tabs: TeamViewTab[] = ['overview', 'members', 'keys', 'logs', 'pools'];
    for (const tab of tabs) {
      const view = renderWithProviders(<TeamPortalPage teamId={10} tab={tab} />, {
        token: 'tok-tl-ro',
      });
      await waitFor(() => expect(view.container.textContent).not.toContain('加载中…'));
      assertStrictlyReadOnly(view.container);
      // Anonymized pool/key assertions: no plaintext sk-full or proxy IP leaked
      expect(view.container.textContent).not.toContain('203.0.113.10');
      expect(view.container.textContent).not.toContain('acct01@openai.example');
      view.unmount();
    }

    expect(router.calls.every((c) => c.method === 'GET')).toBe(true);
  });

  it('covers overview tab: skeleton, overview error+retry, KPIs, ranked active top-6 excluding disabled/pending (R2-160), sub-query errors/empty, and header refresh', async () => {
    let resolveOverview!: (res: Response) => void;
    const { router } = installFetchMock();
    router.once(
      'GET',
      '/api/v1/team/10/overview',
      () =>
        new Promise<Response>((resolve) => {
          resolveOverview = resolve;
        }),
    );
    router.once('GET', '/api/v1/team/10/members', () =>
      apiErrorResponse(500, 'MEM_ERR', '成员排行查询失败'),
    );
    router.once('GET', '/api/v1/team/10/pools', () =>
      apiErrorResponse(500, 'POOL_ERR', '号池查询失败'),
    );

    const { user } = renderWithProviders(<TeamPortalPage teamId={10} tab="overview" />, {
      token: 'tok-tl-ov',
    });

    // Skeleton while overview loading
    expect(screen.getByLabelText('加载团队总览中')).toBeInTheDocument();

    // Overview error -> retry
    resolveOverview(apiErrorResponse(500, 'OV_ERR', '总览接口故障'));
    expect(await screen.findByText('加载团队总览失败')).toBeInTheDocument();
    expect(screen.getByText('总览接口故障')).toBeInTheDocument();

    router.get('/api/v1/team/10/overview', () => jsonResponse(createTeamOverview()));
    await user.click(screen.getByRole('button', { name: '重试' }));

    expect(await screen.findByText('Platform SRE')).toBeInTheDocument();
    expect(screen.getByText('$24.80')).toBeInTheDocument();

    // Sub-cards show membersError and poolsError with individual retry buttons
    expect(await screen.findByText(/加载成员失败：成员排行查询失败/)).toBeInTheDocument();
    expect(await screen.findByText(/加载号池失败：号池查询失败/)).toBeInTheDocument();

    // Retry members -> returns 7 active + 1 disabled + 1 pending (R2-160: only top 6 active shown)
    const sevenActive = Array.from({ length: 7 }, (_, i) =>
      createTeamMemberItem({
        user_id: i + 1,
        username: `Active-${i + 1}`,
        email: `active${i + 1}@example.com`,
        usage_7d: String((i + 1) * 10),
        status: 'active',
        join_status: 'active',
      }),
    );
    const disabledHuge = createTeamMemberItem({
      user_id: 98,
      username: 'Disabled-Whale',
      email: 'dis@example.com',
      usage_7d: '9999.00',
      status: 'disabled',
      join_status: 'active',
    });
    const pendingUser = createTeamMemberItem({
      user_id: 99,
      username: 'Pending-Newbie',
      email: 'pend@example.com',
      usage_7d: '5000.00',
      status: 'active',
      join_status: 'pending',
    });

    router.get('/api/v1/team/10/members', () =>
      jsonResponse({ members: [...sevenActive, disabledHuge, pendingUser] }),
    );
    router.get('/api/v1/team/10/pools', () => jsonResponse({ pools: [createTeamPoolItem()] }));

    const retryButtons = screen.getAllByRole('button', { name: '重试' });
    await user.click(retryButtons[0]);
    await user.click(retryButtons[1]);

    expect(await screen.findByText('Active-7')).toBeInTheDocument();
    expect(screen.getByText('Active-2')).toBeInTheDocument();
    // Active-1 (lowest 7d usage) sliced out of top 6; disabled and pending excluded
    expect(screen.queryByText('Active-1')).not.toBeInTheDocument();
    expect(screen.queryByText('Disabled-Whale')).not.toBeInTheDocument();
    expect(screen.queryByText('Pending-Newbie')).not.toBeInTheDocument();
    expect(screen.getByText('共 7 位活跃成员')).toBeInTheDocument();
    expect(screen.getByText('Node #1')).toBeInTheDocument();

    // Header refresh refetches overview, members, and pools
    const beforeOv = router.callsFor('/api/v1/team/10/overview', 'GET').length;
    const beforeMem = router.callsFor('/api/v1/team/10/members', 'GET').length;
    const beforePools = router.callsFor('/api/v1/team/10/pools', 'GET').length;
    await user.click(screen.getByRole('button', { name: '刷新' }));
    await waitFor(() => {
      expect(router.callsFor('/api/v1/team/10/overview', 'GET').length).toBeGreaterThan(beforeOv);
      expect(router.callsFor('/api/v1/team/10/members', 'GET').length).toBeGreaterThan(beforeMem);
      expect(router.callsFor('/api/v1/team/10/pools', 'GET').length).toBeGreaterThan(beforePools);
    });

    // Empty sub-cards
    router.get('/api/v1/team/10/members', () => jsonResponse({ members: [] }));
    router.get('/api/v1/team/10/pools', () => jsonResponse({ pools: [] }));
    await user.click(screen.getByRole('button', { name: '刷新' }));
    expect(await screen.findByText('暂无活跃成员数据')).toBeInTheDocument();
    expect(await screen.findByText('暂未分配可用路由池')).toBeInTheDocument();
  });

  it('covers members tab: loading, error+retry, empty, disabled precedence (R2-090), TL badge, and pending member placeholder', async () => {
    let resolveMem!: (res: Response) => void;
    const { router } = installFetchMock();
    router.once(
      'GET',
      '/api/v1/team/10/members',
      () =>
        new Promise<Response>((resolve) => {
          resolveMem = resolve;
        }),
    );

    const { user } = renderWithProviders(<TeamPortalPage teamId={10} tab="members" />, {
      token: 'tok-tl-mem',
    });

    expect(screen.getByText('加载团队成员中…')).toBeInTheDocument();
    resolveMem(apiErrorResponse(500, 'MEM_FAIL', '读取成员失败'));
    expect(await screen.findByText(/加载团队成员失败：读取成员失败/)).toBeInTheDocument();

    router.once('GET', '/api/v1/team/10/members', () => jsonResponse({ members: [] }));
    await user.click(screen.getByRole('button', { name: '重试' }));
    expect(await screen.findByText('暂无团队成员')).toBeInTheDocument();

    // Refresh with all status combinations
    router.get('/api/v1/team/10/members', () =>
      jsonResponse({
        members: [
          createTeamMemberItem({
            user_id: 1,
            username: 'Lead Alice',
            team_role: 'tl',
            status: 'active',
            join_status: 'active',
          }),
          createTeamMemberItem({
            user_id: 2,
            username: 'Disabled Bob',
            team_role: 'member',
            status: 'disabled',
            join_status: 'active',
          }),
          createTeamMemberItem({
            user_id: 3,
            username: 'Pending Carol',
            team_role: 'member',
            status: 'active',
            join_status: 'pending',
          }),
          createTeamMemberItem({
            user_id: 4,
            username: '',
            email: '',
            team_role: 'member',
            status: 'active',
            join_status: 'custom_state',
          }),
        ],
      }),
    );
    await user.click(screen.getByRole('button', { name: '刷新' }));

    expect(await screen.findByText('团队 TL · 正常')).toBeInTheDocument();
    // R2-090: disabled status takes precedence over join_status='active'
    expect(screen.getByText('成员 · 账号已停用')).toBeInTheDocument();
    expect(screen.getByText('成员 · 待审批')).toBeInTheDocument();
    expect(screen.getByText('待审批，审批后自动下发默认额度')).toBeInTheDocument();
    expect(screen.getByText('成员 · custom_state')).toBeInTheDocument();
  });

  it('covers keys tab: loading, error+retry, empty, data rendering with fallbacks, and refresh', async () => {
    let resolveKeys!: (res: Response) => void;
    const { router } = installFetchMock();
    router.once(
      'GET',
      '/api/v1/team/10/keys',
      () =>
        new Promise<Response>((resolve) => {
          resolveKeys = resolve;
        }),
    );

    const { user } = renderWithProviders(<TeamPortalPage teamId={10} tab="keys" />, {
      token: 'tok-tl-keys',
    });

    expect(screen.getByText('加载团队 Key 中…')).toBeInTheDocument();
    resolveKeys(apiErrorResponse(500, 'KEY_ERR', '读取团队 Key 失败'));
    expect(await screen.findByText(/加载团队 Key 失败：读取团队 Key 失败/)).toBeInTheDocument();

    router.once('GET', '/api/v1/team/10/keys', () => jsonResponse({ keys: [] }));
    await user.click(screen.getByRole('button', { name: '重试' }));
    expect(await screen.findByText('暂无团队 API Key')).toBeInTheDocument();

    router.get('/api/v1/team/10/keys', () =>
      jsonResponse({
        keys: [
          createApiKeyItem({
            id: 501,
            name: 'prod-bot',
            masked_key: 'sk-prod…501',
            username: '',
            user_email: '',
            group_name: '',
          }),
        ],
      }),
    );
    await user.click(screen.getByRole('button', { name: '刷新' }));
    expect(await screen.findByText('prod-bot')).toBeInTheDocument();
    expect(screen.getByText('sk-prod…501')).toBeInTheDocument();
  });

  it('covers logs tab: all 6 filters + range=all sync to errors (R2-092), ghost options & auto page clamp (R2-091), teamId switch isolation (R2-160), pagination, error recovery, and reset', async () => {
    const member1 = createTeamMemberItem({ user_id: 21, username: 'Dev One', email: 'd1@example.com' });
    const member2 = createTeamMemberItem({ user_id: 22, username: 'Dev Two', email: 'd2@example.com' });
    const key1 = createApiKeyItem({ id: 701, name: 'key-one', masked_key: 'sk-1…701' });
    const key2 = createApiKeyItem({ id: 702, name: 'key-two', masked_key: 'sk-2…702' });

    const { router } = installFetchMock();
    router.get('/api/v1/team/10/members', () => jsonResponse({ members: [member1, member2] }));
    router.get('/api/v1/team/10/keys', () => jsonResponse({ keys: [key1, key2] }));
    router.once('GET', '/api/v1/team/10/usage', () =>
      apiErrorResponse(500, 'U_ERR', '团队调用读取失败'),
    );
    router.once('GET', '/api/v1/team/10/errors', () =>
      apiErrorResponse(500, 'E_ERR', '团队错误读取失败'),
    );

    const { user, queryClient, rerender } = renderWithProviders(
      <TeamPortalPage teamId={10} tab="logs" />,
      { token: 'tok-tl-logs' },
    );

    expect(await screen.findByText(/加载团队调用记录失败：团队调用读取失败/)).toBeInTheDocument();
    expect(await screen.findByText(/加载团队错误记录失败：团队错误读取失败/)).toBeInTheDocument();

    // Retry both tables with 2 pages of usage & errors
    router.get('/api/v1/team/10/usage', (ctx) => {
      const p = Number(ctx.searchParams.get('page') ?? '1');
      return jsonResponse({
        items: [
          createUsageLogItem({
            id: `tu-${p}`,
            username: p === 1 ? 'Dev One' : '',
            user_email: p === 1 ? 'd1@example.com' : '',
            api_key_name: p === 1 ? 'key-one' : null,
            api_key_id: p === 1 ? 701 : 888,
            model: p === 1 ? 'gpt-5.4' : '',
            stream: p === 1,
          }),
        ],
        total: 45,
        filter_options: {
          models: ['gpt-5.3-codex', 'gpt-5.4'],
          endpoints: ['/v1/responses', '/v1/chat/completions'],
        },
      });
    });
    router.get('/api/v1/team/10/errors', (ctx) => {
      const p = Number(ctx.searchParams.get('page') ?? '1');
      return jsonResponse({
        items: [
          createErrorLogItem({
            id: `te-${p}`,
            user_email: p === 1 ? 'd1@example.com' : '',
            status_code: 429,
            category: p === 1 ? 'rate_limit' : '',
            message: `Team err page ${p}`,
          }),
        ],
        total: 40,
      });
    });

    const retries = screen.getAllByRole('button', { name: '重试' });
    await user.click(retries[0]);
    await user.click(retries[1]);

    expect(await screen.findByText('Team err page 1')).toBeInTheDocument();
    expect(screen.getByText('第 1 / 2 页（共 45 条）')).toBeInTheDocument();
    expect(screen.getByText('第 1 / 2 页（共 40 条）')).toBeInTheDocument();

    // Paginate usage & errors to page 2
    const nextBtns = screen.getAllByRole('button', { name: /下一页/ });
    await user.click(nextBtns[0]);
    await user.click(nextBtns[1]);
    expect(await screen.findByText('#888')).toBeInTheDocument();
    expect(await screen.findByText('Team err page 2')).toBeInTheDocument();

    // Navigate back to page 1 via 上一页
    const prevBtns = screen.getAllByRole('button', { name: /上一页/ });
    await user.click(prevBtns[0]);
    await user.click(prevBtns[1]);
    expect(await screen.findByText('Team err page 1')).toBeInTheDocument();

    // Select all 6 filters including range=all -> verifies sync to both /usage and /errors (R2-092)
    const memberSelect = screen.getByLabelText('成员') as HTMLSelectElement;
    const keySelect = screen.getByLabelText('API 密钥') as HTMLSelectElement;
    const modelSelect = screen.getByLabelText('模型') as HTMLSelectElement;
    const endpointSelect = screen.getByLabelText('端点') as HTMLSelectElement;
    const streamSelect = screen.getByLabelText('请求类型') as HTMLSelectElement;
    const rangeSelect = screen.getByLabelText('时间范围') as HTMLSelectElement;

    await user.selectOptions(memberSelect, '22');
    await user.selectOptions(keySelect, '702');
    await user.selectOptions(modelSelect, 'gpt-5.4');
    await user.selectOptions(endpointSelect, '/v1/chat/completions');
    await user.selectOptions(streamSelect, 'false');
    await user.selectOptions(rangeSelect, 'all');

    await waitFor(() => {
      const lastUsage = router.lastCall('/api/v1/team/10/usage', 'GET');
      expect(lastUsage?.searchParams.get('user_id')).toBe('22');
      expect(lastUsage?.searchParams.get('api_key_id')).toBe('702');
      expect(lastUsage?.searchParams.get('model')).toBe('gpt-5.4');
      expect(lastUsage?.searchParams.get('endpoint')).toBe('/v1/chat/completions');
      expect(lastUsage?.searchParams.get('stream')).toBe('false');
      expect(lastUsage?.searchParams.get('range')).toBe('all');

      const lastErr = router.lastCall('/api/v1/team/10/errors', 'GET');
      expect(lastErr?.searchParams.get('user_id')).toBe('22');
      expect(lastErr?.searchParams.get('range')).toBe('all');
    });

    // Narrow options + remove member 22 & key 702 -> ghost options MUST be preserved (R2-091)
    router.get('/api/v1/team/10/members', () => jsonResponse({ members: [member1] }));
    router.get('/api/v1/team/10/keys', () => jsonResponse({ keys: [key1] }));
    router.get('/api/v1/team/10/usage', () =>
      jsonResponse({
        items: [],
        total: 0,
        filter_options: { models: ['gpt-5.3-codex'], endpoints: ['/v1/responses'] },
      }),
    );
    router.get('/api/v1/team/10/errors', () => jsonResponse({ items: [], total: 0 }));

    await act(async () => {
      await queryClient.invalidateQueries({ queryKey: ['team-members'] });
      await queryClient.invalidateQueries({ queryKey: ['team-keys'] });
      await queryClient.invalidateQueries({ queryKey: ['team-usage'] });
      await queryClient.invalidateQueries({ queryKey: ['team-errors'] });
    });

    expect(await screen.findByText('未找到匹配的团队调用记录')).toBeInTheDocument();
    expect(screen.getByText('无错误记录')).toBeInTheDocument();
    expect(screen.getByRole('option', { name: '已离队或不在列表中的成员 (#22)' })).toBeInTheDocument();
    expect(screen.getByRole('option', { name: '已删除或不在列表中的密钥 (#702)' })).toBeInTheDocument();
    expect(screen.getByRole('option', { name: 'gpt-5.4' })).toBeInTheDocument();
    expect(screen.getByRole('option', { name: '/v1/chat/completions' })).toBeInTheDocument();

    // Refresh buttons (header, refresh-all, error-card refresh)
    const errCountBefore = router.callsFor('/api/v1/team/10/errors', 'GET').length;
    await user.click(screen.getByRole('button', { name: '刷新全部' }));
    await waitFor(() =>
      expect(router.callsFor('/api/v1/team/10/errors', 'GET').length).toBeGreaterThan(errCountBefore),
    );
    const refreshBtns = screen.getAllByRole('button', { name: '刷新' });
    await user.click(refreshBtns[0]); // header refresh
    await user.click(refreshBtns[1]); // error card refresh

    // Reset button clears filters
    await user.click(screen.getByRole('button', { name: '重置' }));
    expect(memberSelect.value).toBe('');
    expect(keySelect.value).toBe('');
    expect(modelSelect.value).toBe('');
    expect(endpointSelect.value).toBe('');
    expect(streamSelect.value).toBe('all');
    expect(rangeSelect.value).toBe('7d');

    // Switch teamId 10 -> 20: old team data must NOT leak as placeholder while team 20 loads (R2-160)
    router.get('/api/v1/team/20/members', () => jsonResponse({ members: [] }));
    router.get('/api/v1/team/20/keys', () => jsonResponse({ keys: [] }));
    let resolveTeam20Usage!: (res: Response) => void;
    let resolveTeam20Err!: (res: Response) => void;
    router.get(
      '/api/v1/team/20/usage',
      () => new Promise<Response>((r) => {
        resolveTeam20Usage = r;
      }),
    );
    router.get(
      '/api/v1/team/20/errors',
      () => new Promise<Response>((r) => {
        resolveTeam20Err = r;
      }),
    );

    rerender(<TeamPortalPage teamId={20} tab="logs" />);
    expect(await screen.findByText('加载团队调用记录中…')).toBeInTheDocument();
    expect(screen.getByText('加载团队错误记录中…')).toBeInTheDocument();

    await act(async () => {
      resolveTeam20Usage(jsonResponse({ items: [], total: 0 }));
      resolveTeam20Err(jsonResponse({ items: [], total: 0 }));
    });
    expect(await screen.findByText('未找到匹配的团队调用记录')).toBeInTheDocument();
  });

  it('auto-clamps logPage and errPage when filtered totals drop below current page (R2-091)', async () => {
    const { router } = installFetchMock();
    router.get('/api/v1/team/10/members', () => jsonResponse({ members: [] }));
    router.get('/api/v1/team/10/keys', () => jsonResponse({ keys: [] }));
    router.get('/api/v1/team/10/usage', (ctx) =>
      jsonResponse({
        items: [createUsageLogItem({ id: `u-${ctx.searchParams.get('page')}` })],
        total: 60,
      }),
    );
    router.get('/api/v1/team/10/errors', (ctx) =>
      jsonResponse({
        items: [createErrorLogItem({ id: `e-${ctx.searchParams.get('page')}` })],
        total: 60,
      }),
    );

    const { user, queryClient } = renderWithProviders(
      <TeamPortalPage teamId={10} tab="logs" />,
      { token: 'tok-tl-clamp' },
    );

    expect(await screen.findAllByText('第 1 / 2 页（共 60 条）')).toHaveLength(2);
    const nextBtns = screen.getAllByRole('button', { name: /下一页/ });
    await user.click(nextBtns[0]);
    await user.click(nextBtns[1]);
    await waitFor(() => {
      expect(router.lastCall('/api/v1/team/10/usage', 'GET')?.searchParams.get('page')).toBe('2');
      expect(router.lastCall('/api/v1/team/10/errors', 'GET')?.searchParams.get('page')).toBe('2');
    });

    router.get('/api/v1/team/10/usage', () =>
      jsonResponse({ items: [createUsageLogItem({ id: 'u-shrunk', model: 'shrunk-ok' })], total: 1 }),
    );
    router.get('/api/v1/team/10/errors', () =>
      jsonResponse({ items: [createErrorLogItem({ id: 'e-shrunk', message: 'err-shrunk-ok' })], total: 1 }),
    );
    await act(async () => {
      await queryClient.invalidateQueries({ queryKey: ['team-usage'] });
      await queryClient.invalidateQueries({ queryKey: ['team-errors'] });
    });

    expect(await screen.findByText('shrunk-ok')).toBeInTheDocument();
    expect(await screen.findByText('err-shrunk-ok')).toBeInTheDocument();
    await waitFor(() => {
      expect(router.lastCall('/api/v1/team/10/usage', 'GET')?.searchParams.get('page')).toBe('1');
      expect(router.lastCall('/api/v1/team/10/errors', 'GET')?.searchParams.get('page')).toBe('1');
    });
  });

  it('covers pools tab: loading, error+retry, empty pools, empty nodes pool, and anonymized nodes with null metrics', async () => {
    let resolvePools!: (res: Response) => void;
    const { router } = installFetchMock();
    router.once(
      'GET',
      '/api/v1/team/10/pools',
      () =>
        new Promise<Response>((resolve) => {
          resolvePools = resolve;
        }),
    );

    const { user } = renderWithProviders(<TeamPortalPage teamId={10} tab="pools" />, {
      token: 'tok-tl-pools',
    });

    expect(screen.getByText('加载路由池健康水位中…')).toBeInTheDocument();
    resolvePools(apiErrorResponse(503, 'POOL_DOWN', '号池服务不可达'));
    expect(await screen.findByText('加载号池健康状态失败')).toBeInTheDocument();
    expect(screen.getByText('号池服务不可达')).toBeInTheDocument();

    router.once('GET', '/api/v1/team/10/pools', () => jsonResponse({ pools: [] }));
    await user.click(screen.getByRole('button', { name: '重试' }));
    expect(await screen.findByText('当前团队暂未分配可用路由池')).toBeInTheDocument();

    router.get('/api/v1/team/10/pools', () =>
      jsonResponse({
        pools: [
          createTeamPoolItem({
            group_id: 1,
            group_name: 'Primary Anon Pool',
            rate_multiplier: '1.25',
            nodes: [
              {
                alias: 'Node #1',
                runtime_status: 'active',
                sort_tier: 0,
                reason: null,
                usage_5h_percent: 33.4,
                usage_7d_percent: 77.8,
                concurrency_active: 2,
                concurrency_limit: 10,
              },
              {
                alias: 'Node #2',
                runtime_status: 'rate_limited',
                sort_tier: 2,
                reason: '429',
                usage_5h_percent: null,
                usage_7d_percent: null,
                concurrency_active: 0,
                concurrency_limit: 5,
              },
            ],
          }),
          createTeamPoolItem({
            group_id: 2,
            group_name: 'Empty Backup Pool',
            rate_multiplier: '1.0',
            nodes: [],
          }),
        ],
      }),
    );

    await user.click(screen.getByRole('button', { name: '刷新' }));
    expect(await screen.findByText('Primary Anon Pool')).toBeInTheDocument();
    expect(screen.getByText('倍率 1.25x · 2 个匿名节点')).toBeInTheDocument();
    expect(screen.getByText('5h: 33%')).toBeInTheDocument();
    expect(screen.getByText('7d: 78%')).toBeInTheDocument();
    expect(screen.getByText('5h: —')).toBeInTheDocument();
    expect(screen.getByText('7d: —')).toBeInTheDocument();
    expect(screen.getByText('并发: 2/10')).toBeInTheDocument();
    expect(screen.getByText('该路由池暂未分配活跃上游节点')).toBeInTheDocument();
  });

  it('covers sub-card loading states, sparse/null payload fallbacks, and non-Error fallbacks across all tabs', async () => {
    const { router } = installFetchMock();

    // 1. Overview with sparse payload while members & pools are still loading
    router.get('/api/v1/team/30/overview', () => jsonResponse({ readonly: true }));
    router.get('/api/v1/team/30/members', () => new Promise<Response>(() => {}));
    router.get('/api/v1/team/30/pools', () => new Promise<Response>(() => {}));
    const ovLoad = renderWithProviders(<TeamPortalPage teamId={30} tab="overview" />, {
      token: 'tok-sparse-tl',
    });
    expect(await ovLoad.findByText('正在加载成员排行…')).toBeInTheDocument();
    expect(ovLoad.getByText('正在加载号池健康…')).toBeInTheDocument();
    ovLoad.unmount();

    // 2. Overview with empty username/email in ranked members & omitted pools array
    router.get('/api/v1/team/31/overview', () => jsonResponse(createTeamOverview()));
    router.get('/api/v1/team/31/members', () =>
      jsonResponse({
        members: [
          createTeamMemberItem({
            user_id: 9,
            username: '',
            email: '',
            status: 'active',
            join_status: 'active',
          }),
        ],
      }),
    );
    router.get('/api/v1/team/31/pools', () => jsonResponse({}));
    const ovSparse = renderWithProviders(<TeamPortalPage teamId={31} tab="overview" />, {
      token: 'tok-sparse-tl-2',
    });
    expect(await ovSparse.findByText('暂未分配可用路由池')).toBeInTheDocument();
    ovSparse.unmount();

    // 3. Members tab with empty join_status and undefined counts
    router.get('/api/v1/team/32/members', () =>
      jsonResponse({
        members: [
          {
            ...createTeamMemberItem({ user_id: 1, join_status: '' }),
            key_count: undefined,
            concurrency_limit: undefined,
          },
        ],
      }),
    );
    const memSparse = renderWithProviders(<TeamPortalPage teamId={32} tab="members" />, {
      token: 'tok-sparse-tl-3',
    });
    expect(await memSparse.findByText('成员 · —')).toBeInTheDocument();
    expect(memSparse.getByText('0 个 Key · 并发 0')).toBeInTheDocument();
    memSparse.unmount();

    // 4. Logs tab with sparse usage & error rows and omitted items arrays
    router.get('/api/v1/team/33/members', () => jsonResponse({ members: [] }));
    router.get('/api/v1/team/33/keys', () => jsonResponse({ keys: [] }));
    router.get('/api/v1/team/33/usage', () =>
      jsonResponse({
        items: [
          {
            ...createUsageLogItem({ id: 'sp-1' }),
            api_key_name: null,
            api_key_id: null,
            input_tokens: undefined,
            cache_read_tokens: undefined,
            output_tokens: undefined,
            actual_cost: undefined,
          },
        ],
      }),
    );
    router.get('/api/v1/team/33/errors', () =>
      jsonResponse({ items: [createErrorLogItem({ id: 'se-1', message: '' })] }),
    );
    const logsSparse = renderWithProviders(<TeamPortalPage teamId={33} tab="logs" />, {
      token: 'tok-sparse-tl-4',
    });
    expect(await logsSparse.findByText('$0.0000')).toBeInTheDocument();

    router.get('/api/v1/team/33/usage', () => jsonResponse({ total: 0 }));
    router.get('/api/v1/team/33/errors', () => jsonResponse({ total: 0 }));
    await logsSparse.user.click(logsSparse.getByRole('button', { name: '刷新全部' }));
    expect(await logsSparse.findByText('未找到匹配的团队调用记录')).toBeInTheDocument();
    expect(logsSparse.getByText('无错误记录')).toBeInTheDocument();
    logsSparse.unmount();

    // 5. Pools tab with omitted pools field
    router.get('/api/v1/team/34/pools', () => jsonResponse({}));
    const poolsEmpty = renderWithProviders(<TeamPortalPage teamId={34} tab="pools" />, {
      token: 'tok-sparse-tl-5',
    });
    expect(await poolsEmpty.findByText('当前团队暂未分配可用路由池')).toBeInTheDocument();
    poolsEmpty.unmount();

    // 6. Non-Error fetch rejections across all tabs
    router.get(/\/api\/v1\/team\/35\//, () => {
      throw 'raw-team-err';
    });
    for (const tab of ['overview', 'members', 'keys', 'logs', 'pools'] as TeamViewTab[]) {
      const v = renderWithProviders(<TeamPortalPage teamId={35} tab={tab} />, {
        token: 'tok-nonerr-tl',
      });
      await waitFor(() => expect(v.container.textContent).toMatch(/请重试|服务暂时不可达/));
      v.unmount();
    }

    // Overview sub-query non-Error fallback (overview succeeds, members & pools throw string)
    router.get('/api/v1/team/36/overview', () => jsonResponse(createTeamOverview()));
    router.get('/api/v1/team/36/members', () => {
      throw 'raw-mem-sub';
    });
    router.get('/api/v1/team/36/pools', () => {
      throw 'raw-pool-sub';
    });
    const ovSubErr = renderWithProviders(<TeamPortalPage teamId={36} tab="overview" />, {
      token: 'tok-nonerr-tl-sub',
    });
    expect(await ovSubErr.findByText(/加载成员失败：请重试/)).toBeInTheDocument();
    expect(await ovSubErr.findByText(/加载号池失败：请重试/)).toBeInTheDocument();
  });

  it('FE-14: displays filter scope hint on team error diagnostics header', async () => {
    const { router } = installFetchMock();
    router.get('/api/v1/team/10/members', () => jsonResponse({ members: [] }));
    router.get('/api/v1/team/10/keys', () => jsonResponse({ keys: [] }));
    router.get('/api/v1/team/10/usage', () => jsonResponse({ items: [], total: 0 }));
    router.get('/api/v1/team/10/errors', () => jsonResponse({ items: [], total: 0 }));

    renderWithProviders(<TeamPortalPage teamId={10} tab="logs" />, { token: 'tok-tl-scope' });
    expect(await screen.findByText('按上方「成员」与「时间范围」筛选')).toBeInTheDocument();
  });
});
