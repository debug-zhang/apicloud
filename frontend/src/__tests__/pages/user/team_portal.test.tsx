import { act, screen, waitFor, within } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { TeamPortalPage, type TeamViewTab } from '../../../pages/TeamPortalPage';
import {
  apiErrorResponse,
  createErrorLogItem,
  createTeamMemberItem,
  createTeamOverview,
  createUsageLogItem,
  installFetchMock,
  jsonResponse,
  renderWithProviders,
} from '../../../test/testUtils';

afterEach(() => {
  vi.unstubAllGlobals();
  window.history.replaceState(null, '', '/');
});

const MUTATION_BUTTON_PATTERNS = /创建|新建|添加|编辑|修改|保存|删除|吊销|停用|启用|审批|批准|拒绝|调队|清零/;

function assertStreamlinedReadOnly(container: HTMLElement) {
  expect(within(container).getByTestId('team-portal-view')).toBeInTheDocument();
  // No "只读", "团队 Key", or "号池健康" labels anywhere in streamlined Team View
  expect(container.textContent).not.toContain('只读');
  expect(container.textContent).not.toContain('团队 Key');
  expect(container.textContent).not.toContain('号池健康');
  const buttons = within(container).queryAllByRole('button');
  for (const btn of buttons) {
    const label = btn.textContent ?? '';
    if (/^(?:全部|正常|待审批|已停用)\s*\(\d+\)$/.test(label)) continue;
    expect(label).not.toMatch(MUTATION_BUTTON_PATTERNS);
  }
}

describe('TeamPortalPage (Streamlined Material 3 Team View)', () => {
  it('enforces read-only GET requests across all 3 streamlined tabs with zero keys/pools fetches', async () => {
    const { router } = installFetchMock();
    router.get('/api/v1/team/10/overview', () => jsonResponse(createTeamOverview()));
    router.get('/api/v1/team/10/members', () =>
      jsonResponse({ members: [createTeamMemberItem()] }),
    );
    router.get('/api/v1/team/10/usage', () =>
      jsonResponse({ items: [createUsageLogItem()], total: 1 }),
    );
    router.get('/api/v1/team/10/errors', () =>
      jsonResponse({ items: [createErrorLogItem()], total: 1 }),
    );

    const tabs: TeamViewTab[] = ['overview', 'members', 'logs'];
    for (const tab of tabs) {
      const view = renderWithProviders(
        <TeamPortalPage teamId={10} teamName="Platform SRE" tab={tab} />,
        { token: 'tok-tl-ro' },
      );
      await waitFor(() => expect(view.container.textContent).not.toContain('加载中…'));
      assertStreamlinedReadOnly(view.container);
      view.unmount();
    }

    expect(router.calls.every((c) => c.method === 'GET')).toBe(true);
    expect(router.callsFor('/api/v1/team/10/keys')).toHaveLength(0);
    expect(router.callsFor('/api/v1/team/10/pools')).toHaveLength(0);
  });

  it('covers overview tab: skeleton, overview error+retry, KPIs, ranked active top-8 excluding disabled/pending, composition & high-usage alerts, and header refresh', async () => {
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

    const { user } = renderWithProviders(<TeamPortalPage teamId={10} tab="overview" />, {
      token: 'tok-tl-ov',
    });

    expect(screen.getByLabelText('加载团队总览中')).toBeInTheDocument();

    resolveOverview(apiErrorResponse(500, 'OV_ERR', '总览接口故障'));
    expect(await screen.findByText('加载团队总览失败')).toBeInTheDocument();
    expect(screen.getByText('总览接口故障')).toBeInTheDocument();

    router.get('/api/v1/team/10/overview', () => jsonResponse(createTeamOverview()));
    await user.click(screen.getAllByRole('button', { name: '重试' })[0]);

    expect(await screen.findAllByText('Platform SRE')).toHaveLength(2);
    expect(screen.getByText('$24.80')).toBeInTheDocument();
    expect(await screen.findByText(/加载成员失败：成员排行查询失败/)).toBeInTheDocument();
    expect(screen.getByText(/加载团队构成失败：成员排行查询失败/)).toBeInTheDocument();
    expect(screen.queryByText(/当前所有活跃成员 7d 额度水位均低于 80%/)).not.toBeInTheDocument();

    const nineActive = Array.from({ length: 9 }, (_, i) =>
      createTeamMemberItem({
        user_id: i + 1,
        username: `Active-${i + 1}`,
        email: `active${i + 1}@example.com`,
        team_role: i === 8 ? 'tl' : 'member',
        usage_1d: String(i + 1),
        usage_7d: String((i + 1) * 10),
        quota_limit_7d: '100.00',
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
      jsonResponse({ members: [...nineActive, disabledHuge, pendingUser] }),
    );

    await user.click(screen.getAllByRole('button', { name: '重试' })[0]);

    expect(await screen.findAllByText('Active-9')).toHaveLength(2); // leaderboard + >=80% alert
    expect(screen.getByText('Active-2')).toBeInTheDocument();
    expect(screen.queryByText('Active-1')).not.toBeInTheDocument();
    expect(screen.queryByText('Disabled-Whale')).not.toBeInTheDocument();
    expect(screen.queryByText('Pending-Newbie')).not.toBeInTheDocument();
    expect(screen.getByText('共 9 位活跃')).toBeInTheDocument();
    expect(screen.getByText('90%')).toBeInTheDocument();
    expect(screen.getByText('80%')).toBeInTheDocument();

    const beforeOv = router.callsFor('/api/v1/team/10/overview', 'GET').length;
    const beforeMem = router.callsFor('/api/v1/team/10/members', 'GET').length;
    await user.click(screen.getByRole('button', { name: '刷新' }));
    await waitFor(() => {
      expect(router.callsFor('/api/v1/team/10/overview', 'GET').length).toBeGreaterThan(beforeOv);
      expect(router.callsFor('/api/v1/team/10/members', 'GET').length).toBeGreaterThan(beforeMem);
    });

    router.get('/api/v1/team/10/members', () => jsonResponse({ members: [] }));
    await user.click(screen.getByRole('button', { name: '刷新' }));
    expect(await screen.findByText('暂无活跃成员数据')).toBeInTheDocument();
    expect(screen.getByText(/当前所有活跃成员 7d 额度水位均低于 80%/)).toBeInTheDocument();
  });

  it('covers members tab: loading, error+retry, empty, search & status filters, disabled precedence, TL badge, and pending member placeholder', async () => {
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
    await user.click(screen.getAllByRole('button', { name: '重试' })[0]);
    expect(await screen.findByText('暂无团队成员')).toBeInTheDocument();

    router.get('/api/v1/team/10/members', () =>
      jsonResponse({
        members: [
          createTeamMemberItem({
            user_id: 1,
            username: 'Lead Alice',
            email: 'alice@example.com',
            team_role: 'tl',
            status: 'active',
            join_status: 'active',
          }),
          createTeamMemberItem({
            user_id: 2,
            username: 'Disabled Bob',
            email: 'bob@example.com',
            team_role: 'member',
            status: 'disabled',
            join_status: 'active',
          }),
          createTeamMemberItem({
            user_id: 3,
            username: 'Pending Carol',
            email: 'carol@example.com',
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

    expect(await screen.findByText('团队 TL')).toBeInTheDocument();
    expect(screen.getByText('账号已停用')).toBeInTheDocument();
    expect(screen.getByText('待审批')).toBeInTheDocument();
    expect(screen.getByText('待审批，审批后自动下发默认额度')).toBeInTheDocument();
    expect(screen.getByText('custom_state')).toBeInTheDocument();

    // Filter by status chips
    await user.click(screen.getByRole('button', { name: '待审批 (1)' }));
    expect(screen.getByText('Pending Carol')).toBeInTheDocument();
    expect(screen.queryByText('Lead Alice')).not.toBeInTheDocument();

    await user.click(screen.getByRole('button', { name: '已停用 (1)' }));
    expect(screen.getByText('Disabled Bob')).toBeInTheDocument();

    await user.click(screen.getByRole('button', { name: '正常 (1)' }));
    expect(screen.getByText('Lead Alice')).toBeInTheDocument();

    await user.click(screen.getByRole('button', { name: '全部 (4)' }));

    // Search filter + empty search recovery + clear button
    const searchInput = screen.getByPlaceholderText('搜索成员名称或邮箱…');
    await user.type(searchInput, 'nobody-here');
    expect(screen.getByText('未找到匹配的团队成员')).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: '清空筛选' }));
    expect(screen.getByText('Lead Alice')).toBeInTheDocument();

    await user.type(searchInput, 'alice');
    expect(screen.getByText('Lead Alice')).toBeInTheDocument();
    expect(screen.queryByText('Disabled Bob')).not.toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: '清空成员搜索' }));
    expect(screen.getByText('Disabled Bob')).toBeInTheDocument();
  });

  it('covers logs tab: top segmented tabs with live error badge, ?tab=errors URL sync, adaptive 5/4 filters syncing model/endpoint to errors, ghost options & auto page clamp, teamId switch isolation, pagination, error recovery, and reset', async () => {
    const member1 = createTeamMemberItem({ user_id: 21, username: 'Dev One', email: 'd1@example.com' });
    const member2 = createTeamMemberItem({ user_id: 22, username: 'Dev Two', email: 'd2@example.com' });

    const { router } = installFetchMock();
    router.get('/api/v1/team/10/members', () => jsonResponse({ members: [member1, member2] }));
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

    // Default active tab is 团队调用明细
    const usageTab = screen.getByRole('tab', { name: /团队调用明细/ });
    const errTab = screen.getByRole('tab', { name: /团队错误诊断/ });
    expect(usageTab).toHaveAttribute('aria-selected', 'true');
    expect(errTab).toHaveAttribute('aria-selected', 'false');

    expect(await screen.findByText(/加载团队调用记录失败：团队调用读取失败/)).toBeInTheDocument();
    expect(screen.queryByLabelText('API 密钥')).not.toBeInTheDocument();

    router.get('/api/v1/team/10/usage', (ctx) => {
      const p = Number(ctx.searchParams.get('page') ?? '1');
      return jsonResponse({
        items: [
          createUsageLogItem({
            id: `tu-${p}`,
            username: p === 1 ? 'Dev One' : '',
            user_email: p === 1 ? 'd1@example.com' : '',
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
            model: p === 1 ? 'gpt-5.4' : null,
            endpoint: p === 1 ? '/v1/responses' : '',
            duration_ms: p === 1 ? 350 : 0,
            status_code: 429,
            category: p === 1 ? 'rate_limit' : '',
            message: `Team err page ${p}`,
          }),
        ],
        total: 40,
      });
    });

    // Retry usage tab
    await user.click(screen.getByRole('button', { name: '重试' }));
    expect(await screen.findByText('第 1 / 2 页（共 45 条）')).toBeInTheDocument();

    // Switch to error tab -> initial error state -> retry
    await user.click(errTab);
    expect(errTab).toHaveAttribute('aria-selected', 'true');
    expect(window.location.search).toBe('?tab=errors');
    expect(await screen.findByText(/加载团队错误记录失败：团队错误读取失败/)).toBeInTheDocument();
    // Stream filter hidden in error diagnostics tab
    expect(screen.queryByLabelText('请求类型')).not.toBeInTheDocument();

    await user.click(screen.getByRole('button', { name: '重试' }));
    expect(await screen.findByText('Team err page 1')).toBeInTheDocument();
    expect(screen.getByText('第 1 / 2 页（共 40 条）')).toBeInTheDocument();
    expect(screen.getByText('350ms')).toBeInTheDocument();

    // Paginate errors to page 2 and back to page 1
    await user.click(screen.getByRole('button', { name: /下一页/ }));
    expect(await screen.findByText('Team err page 2')).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: /上一页/ }));
    expect(await screen.findByText('Team err page 1')).toBeInTheDocument();

    // Switch back to usage tab -> URL clears ?tab=errors & shortcut badge shows error count
    await user.click(usageTab);
    expect(window.location.search).toBe('');
    expect(screen.getByRole('button', { name: /查看 40 条错误诊断/ })).toBeInTheDocument();

    // Paginate usage to page 2 and back
    await user.click(screen.getByRole('button', { name: /下一页/ }));
    await waitFor(() =>
      expect(router.lastCall('/api/v1/team/10/usage', 'GET')?.searchParams.get('page')).toBe('2'),
    );
    await user.click(screen.getByRole('button', { name: /上一页/ }));
    await waitFor(() =>
      expect(router.lastCall('/api/v1/team/10/usage', 'GET')?.searchParams.get('page')).toBe('1'),
    );

    // Select all 5 filters including range=all -> verifies sync of user_id/model/endpoint/range to BOTH /usage and /errors
    const memberSelect = screen.getByLabelText('成员') as HTMLSelectElement;
    const modelSelect = screen.getByLabelText('模型') as HTMLSelectElement;
    const endpointSelect = screen.getByLabelText('端点') as HTMLSelectElement;
    const streamSelect = screen.getByLabelText('请求类型') as HTMLSelectElement;
    const rangeSelect = screen.getByLabelText('时间范围') as HTMLSelectElement;

    await user.selectOptions(memberSelect, '22');
    await user.selectOptions(modelSelect, 'gpt-5.4');
    await user.selectOptions(endpointSelect, '/v1/chat/completions');
    await user.selectOptions(streamSelect, 'false');
    await user.selectOptions(rangeSelect, 'all');

    await waitFor(() => {
      const lastUsage = router.lastCall('/api/v1/team/10/usage', 'GET');
      expect(lastUsage?.searchParams.get('user_id')).toBe('22');
      expect(lastUsage?.searchParams.get('model')).toBe('gpt-5.4');
      expect(lastUsage?.searchParams.get('endpoint')).toBe('/v1/chat/completions');
      expect(lastUsage?.searchParams.get('stream')).toBe('false');
      expect(lastUsage?.searchParams.get('range')).toBe('all');

      const lastErr = router.lastCall('/api/v1/team/10/errors', 'GET');
      expect(lastErr?.searchParams.get('user_id')).toBe('22');
      expect(lastErr?.searchParams.get('model')).toBe('gpt-5.4');
      expect(lastErr?.searchParams.get('endpoint')).toBe('/v1/chat/completions');
      expect(lastErr?.searchParams.get('range')).toBe('all');
    });

    // Click shortcut button to jump directly to error tab while preserving shared filter context
    await user.click(screen.getByRole('button', { name: /查看 40 条错误诊断/ }));
    expect(errTab).toHaveAttribute('aria-selected', 'true');
    expect(memberSelect.value).toBe('22');
    expect(modelSelect.value).toBe('gpt-5.4');

    // Narrow options + remove member 22 -> ghost options preserved (R2-091)
    router.get('/api/v1/team/10/members', () => jsonResponse({ members: [member1] }));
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
      await queryClient.invalidateQueries({ queryKey: ['team-usage'] });
      await queryClient.invalidateQueries({ queryKey: ['team-errors'] });
    });

    expect(await screen.findByText('无错误记录')).toBeInTheDocument();
    expect(screen.getByRole('option', { name: '已离队或不在列表中的成员 (#22)' })).toBeInTheDocument();
    expect(screen.getByRole('option', { name: 'gpt-5.4' })).toBeInTheDocument();
    expect(screen.getByRole('option', { name: '/v1/chat/completions' })).toBeInTheDocument();

    // Refresh buttons (header refresh & toolbar refresh-all)
    const errCountBefore = router.callsFor('/api/v1/team/10/errors', 'GET').length;
    await user.click(screen.getByRole('button', { name: '刷新全部' }));
    await waitFor(() =>
      expect(router.callsFor('/api/v1/team/10/errors', 'GET').length).toBeGreaterThan(errCountBefore),
    );
    await user.click(screen.getByRole('button', { name: '刷新' }));

    // Switch back to usage tab -> shows empty state and resets all filters cleanly
    await user.click(usageTab);
    expect(await screen.findByText('未找到匹配的团队调用记录')).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: '重置' }));
    expect(memberSelect.value).toBe('');
    expect(modelSelect.value).toBe('');
    expect(endpointSelect.value).toBe('');
    expect((screen.getByLabelText('请求类型') as HTMLSelectElement).value).toBe('all');
    expect(rangeSelect.value).toBe('7d');

    // Switch teamId 10 -> 20: old team data must NOT leak as placeholder while team 20 loads (R2-160)
    router.get('/api/v1/team/20/members', () => jsonResponse({ members: [] }));
    let resolveTeam20Usage!: (res: Response) => void;
    let resolveTeam20Err!: (res: Response) => void;
    router.get(
      '/api/v1/team/20/usage',
      () =>
        new Promise<Response>((r) => {
          resolveTeam20Usage = r;
        }),
    );
    router.get(
      '/api/v1/team/20/errors',
      () =>
        new Promise<Response>((r) => {
          resolveTeam20Err = r;
        }),
    );

    rerender(<TeamPortalPage teamId={20} tab="logs" />);
    expect(await screen.findByText('加载团队调用记录中…')).toBeInTheDocument();
    // While team 20 queries are loading, tab badges show '—' instead of flashing '0'
    expect(usageTab).toHaveTextContent('—');
    expect(errTab).toHaveTextContent('—');
    await user.click(errTab);
    expect(await screen.findByText('加载团队错误记录中…')).toBeInTheDocument();

    await act(async () => {
      resolveTeam20Usage(jsonResponse({ items: [], total: 0 }));
      resolveTeam20Err(jsonResponse({ items: [], total: 0 }));
    });
    expect(await screen.findByText('无错误记录')).toBeInTheDocument();
    expect(errTab).toHaveTextContent('0');
  });

  it('auto-clamps logPage and errPage when filtered totals drop below current page (R2-091)', async () => {
    const { router } = installFetchMock();
    router.get('/api/v1/team/10/members', () => jsonResponse({ members: [] }));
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

    expect(await screen.findByText('第 1 / 2 页（共 60 条）')).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: /下一页/ }));
    await waitFor(() => {
      expect(router.lastCall('/api/v1/team/10/usage', 'GET')?.searchParams.get('page')).toBe('2');
    });

    await user.click(screen.getByRole('tab', { name: /团队错误诊断/ }));
    expect(await screen.findByText('第 1 / 2 页（共 60 条）')).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: /下一页/ }));
    await waitFor(() => {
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

    expect(await screen.findByText('err-shrunk-ok')).toBeInTheDocument();
    await user.click(screen.getByRole('tab', { name: /团队调用明细/ }));
    expect(await screen.findByText('shrunk-ok')).toBeInTheDocument();
    await waitFor(() => {
      expect(router.lastCall('/api/v1/team/10/usage', 'GET')?.searchParams.get('page')).toBe('1');
      expect(router.lastCall('/api/v1/team/10/errors', 'GET')?.searchParams.get('page')).toBe('1');
    });
  });

  it('covers sub-card loading states, sparse/null payload fallbacks, and non-Error fallbacks across all 3 tabs', async () => {
    const { router } = installFetchMock();

    // 1. Overview with sparse payload while members are still loading
    router.get('/api/v1/team/30/overview', () => jsonResponse({ readonly: true }));
    router.get('/api/v1/team/30/members', () => new Promise<Response>(() => {}));
    const ovLoad = renderWithProviders(<TeamPortalPage teamId={30} tab="overview" />, {
      token: 'tok-sparse-tl',
    });
    expect(await ovLoad.findByText('正在加载成员排行…')).toBeInTheDocument();
    ovLoad.unmount();

    // 2. Overview with empty username/email in ranked members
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
    const ovSparse = renderWithProviders(<TeamPortalPage teamId={31} tab="overview" />, {
      token: 'tok-sparse-tl-2',
    });
    expect(await ovSparse.findByText('共 1 位活跃')).toBeInTheDocument();
    ovSparse.unmount();

    // 3. Members tab with empty join_status and undefined concurrency_limit
    router.get('/api/v1/team/32/members', () =>
      jsonResponse({
        members: [
          {
            ...createTeamMemberItem({ user_id: 1, join_status: '' }),
            concurrency_limit: undefined,
          },
        ],
      }),
    );
    const memSparse = renderWithProviders(<TeamPortalPage teamId={32} tab="members" />, {
      token: 'tok-sparse-tl-3',
    });
    expect(await memSparse.findByText('0 并发')).toBeInTheDocument();
    memSparse.unmount();

    // 4. Logs tab with sparse usage & error rows and omitted items arrays
    router.get('/api/v1/team/33/members', () => jsonResponse({ members: [] }));
    router.get('/api/v1/team/33/usage', () =>
      jsonResponse({
        items: [
          {
            ...createUsageLogItem({ id: 'sp-1' }),
            input_tokens: undefined,
            cache_read_tokens: undefined,
            output_tokens: undefined,
            actual_cost: undefined,
          },
        ],
      }),
    );
    router.get('/api/v1/team/33/errors', () =>
      jsonResponse({
        items: [
          {
            ...createErrorLogItem({ id: 'se-1', message: '' }),
            status_code: undefined as unknown as number,
          },
        ],
      }),
    );
    const logsSparse = renderWithProviders(<TeamPortalPage teamId={33} tab="logs" />, {
      token: 'tok-sparse-tl-4',
    });
    expect(await logsSparse.findByText('$0.0000')).toBeInTheDocument();
    await logsSparse.user.click(logsSparse.getByRole('tab', { name: /团队错误诊断/ }));
    expect(await logsSparse.findByText('— · rate_or_capacity')).toBeInTheDocument();
    await logsSparse.user.click(logsSparse.getByRole('tab', { name: /团队调用明细/ }));

    router.get('/api/v1/team/33/usage', () => jsonResponse({ total: 0 }));
    router.get('/api/v1/team/33/errors', () => jsonResponse({ total: 0 }));
    await logsSparse.user.click(logsSparse.getByRole('button', { name: '刷新全部' }));
    expect(await logsSparse.findByText('未找到匹配的团队调用记录')).toBeInTheDocument();
    await logsSparse.user.click(logsSparse.getByRole('tab', { name: /团队错误诊断/ }));
    expect(await logsSparse.findByText('无错误记录')).toBeInTheDocument();
    logsSparse.unmount();
  });

  it('covers non-Error fetch rejections across all 3 tabs and overview member sub-query', async () => {
    const { router } = installFetchMock();
    router.get(/\/api\/v1\/team\/35\//, () => {
      throw 'raw-team-err';
    });
    for (const tab of ['overview', 'members', 'logs'] as TeamViewTab[]) {
      const v = renderWithProviders(<TeamPortalPage teamId={35} tab={tab} />, {
        token: 'tok-nonerr-tl',
      });
      await waitFor(() => expect(v.container.textContent).toMatch(/请重试|服务暂时不可达/));
      if (tab === 'logs') {
        expect(v.getByRole('tab', { name: /团队调用明细/ })).toHaveTextContent('!');
        expect(v.getByRole('tab', { name: /团队错误诊断/ })).toHaveTextContent('!');
        await v.user.click(v.getByRole('tab', { name: /团队错误诊断/ }));
        await waitFor(() => expect(v.container.textContent).toMatch(/请重试/));
      }
      v.unmount();
    }

    // Overview sub-query non-Error fallback (overview succeeds, members throws string)
    router.get('/api/v1/team/36/overview', () => jsonResponse(createTeamOverview()));
    router.get('/api/v1/team/36/members', () => {
      throw 'raw-mem-sub';
    });
    const ovSubErr = renderWithProviders(<TeamPortalPage teamId={36} tab="overview" />, {
      token: 'tok-nonerr-tl-sub',
    });
    expect(await ovSubErr.findByText(/加载成员失败：请重试/)).toBeInTheDocument();
  });

  it('syncs ?tab=errors cleanly when reusing TeamPortalPage across routes and browser popstate', async () => {
    window.history.replaceState(null, '', '/team/logs');
    const { router } = installFetchMock();
    router.get('/api/v1/team/10/overview', () => jsonResponse(createTeamOverview()));
    router.get('/api/v1/team/10/members', () => jsonResponse({ members: [] }));
    router.get('/api/v1/team/10/usage', () => jsonResponse({ items: [], total: 0 }));
    router.get('/api/v1/team/10/errors', () => jsonResponse({ items: [], total: 0 }));

    const { user, rerender } = renderWithProviders(
      <TeamPortalPage teamId={10} tab="logs" />,
      { token: 'tok-tl-url-sync' },
    );

    // User switches to errors sub-tab -> URL updated to ?tab=errors
    await user.click(screen.getByRole('tab', { name: /团队错误诊断/ }));
    expect(window.location.search).toBe('?tab=errors');

    // Navigate to /team (overview) reusing the same TeamPortalPage instance
    window.history.pushState(null, '', '/team');
    rerender(<TeamPortalPage teamId={10} tab="overview" />);
    expect(await screen.findByText('团队总览')).toBeInTheDocument();

    // Navigate back via sidebar to /team/logs (no query param) -> must open usage tab, NOT hijack URL back to ?tab=errors
    window.history.pushState(null, '', '/team/logs');
    rerender(<TeamPortalPage teamId={10} tab="logs" />);
    expect(screen.getByRole('tab', { name: /团队调用明细/ })).toHaveAttribute('aria-selected', 'true');
    expect(window.location.search).toBe('');

    // Simulate browser back/popstate returning to /team/logs?tab=errors
    window.history.replaceState(null, '', '/team/logs?tab=errors');
    act(() => {
      window.dispatchEvent(new PopStateEvent('popstate'));
    });
    expect(screen.getByRole('tab', { name: /团队错误诊断/ })).toHaveAttribute('aria-selected', 'true');
    expect(window.location.search).toBe('?tab=errors');

    // Navigate to overview then back to /team/logs?tab=errors -> preserves ?tab=errors
    window.history.pushState(null, '', '/team');
    rerender(<TeamPortalPage teamId={10} tab="overview" />);
    window.history.replaceState(null, '', '/team/logs?tab=errors');
    rerender(<TeamPortalPage teamId={10} tab="logs" />);
    expect(screen.getByRole('tab', { name: /团队错误诊断/ })).toHaveAttribute('aria-selected', 'true');
    expect(window.location.search).toBe('?tab=errors');
  });

  it('surfaces error-query failure on usage tab badge/banner instead of displaying 0 errors, and supports WAI-ARIA keyboard navigation', async () => {
    window.history.replaceState(null, '', '/team/logs');
    const { router } = installFetchMock();
    router.get('/api/v1/team/10/members', () => jsonResponse({ members: [] }));
    router.get('/api/v1/team/10/usage', () =>
      jsonResponse({ items: [createUsageLogItem({ id: 'u-ok' })], total: 1 }),
    );
    router.get('/api/v1/team/10/errors', () =>
      apiErrorResponse(500, 'TEAM_ERR_FAILED', 'team errors backend failure'),
    );

    const { user } = renderWithProviders(<TeamPortalPage teamId={10} tab="logs" />, {
      token: 'tok-tl-err-badge',
    });

    const usageTab = screen.getByRole('tab', { name: /团队调用明细/ });
    const errTab = screen.getByRole('tab', { name: /团队错误诊断/ });

    // Error badge must display '!' (not '0') when /errors fails on first load
    await waitFor(() => {
      expect(errTab).toHaveTextContent('!');
      expect(errTab).not.toHaveTextContent('0');
    });
    expect(screen.getByText(/错误记录加载失败/)).toBeInTheDocument();

    // WAI-ARIA roving tabIndex & aria-controls only point to mounted panel
    expect(usageTab).toHaveAttribute('tabindex', '0');
    expect(usageTab).toHaveAttribute('aria-controls', 'team-logs-panel-usage');
    expect(errTab).toHaveAttribute('tabindex', '-1');
    expect(errTab).not.toHaveAttribute('aria-controls');

    // Keyboard navigation: ArrowRight -> errors, Home -> usage, End -> errors, ArrowLeft -> usage
    usageTab.focus();
    await user.keyboard('{ArrowRight}');
    expect(errTab).toHaveAttribute('aria-selected', 'true');
    expect(errTab).toHaveFocus();
    expect(errTab).toHaveAttribute('tabindex', '0');
    expect(errTab).toHaveAttribute('aria-controls', 'team-logs-panel-errors');
    expect(usageTab).not.toHaveAttribute('aria-controls');
    expect(await screen.findByText(/team errors backend failure/)).toBeInTheDocument();

    await user.keyboard('{Home}');
    expect(usageTab).toHaveAttribute('aria-selected', 'true');
    expect(usageTab).toHaveFocus();

    await user.keyboard('{End}');
    expect(errTab).toHaveAttribute('aria-selected', 'true');
    expect(errTab).toHaveFocus();

    await user.keyboard('{ArrowLeft}');
    expect(usageTab).toHaveAttribute('aria-selected', 'true');
    expect(usageTab).toHaveFocus();

    // Unhandled key does not change tab
    await user.keyboard('{Escape}');
    expect(usageTab).toHaveAttribute('aria-selected', 'true');

    // Shortcut button on usage tab jumps to error tab to inspect/retry failure
    await user.click(screen.getByRole('button', { name: /查看错误诊断异常/ }));
    expect(errTab).toHaveAttribute('aria-selected', 'true');
  });

  it('FE-14: opens directly on error diagnostics tab via ?tab=errors and displays 4-dimension filter scope hint', async () => {
    window.history.replaceState(null, '', '/team/logs?tab=errors');
    const { router } = installFetchMock();
    router.get('/api/v1/team/10/members', () => jsonResponse({ members: [] }));
    router.get('/api/v1/team/10/usage', () => jsonResponse({ items: [], total: 0 }));
    router.get('/api/v1/team/10/errors', () => jsonResponse({ items: [], total: 0 }));

    renderWithProviders(<TeamPortalPage teamId={10} tab="logs" />, { token: 'tok-tl-scope' });
    expect(screen.getByRole('tab', { name: /团队错误诊断/ })).toHaveAttribute('aria-selected', 'true');
    expect(
      await screen.findByText('按上方「成员」「模型」「端点」与「时间范围」筛选'),
    ).toBeInTheDocument();
  });
});
