import { act, fireEvent, screen, waitFor, within } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { AdminTeamsUsersPage } from '../../../pages/AdminTeamsUsersPage';
import type { AdminUserItem, GroupItem, TeamItem } from '../../../types';
import {
  apiErrorResponse,
  createAdminUserItem,
  createGroupItem,
  createTeamItem,
  installFetchMock,
  renderWithProviders,
} from '../../../test/testUtils';

function setupTeamsMocks(options: {
  teams?: TeamItem[];
  groups?: GroupItem[];
} = {}) {
  const teams = options.teams ?? [
    createTeamItem({
      id: 10,
      name: 'Platform SRE',
      join_policy: 'approval',
      status: 'active',
      default_group_id: 1,
      default_group_name: 'Default Pool',
      group_ids: [1],
      default_quota_5h: '10.00',
      default_quota_1d: '50.00',
      default_quota_7d: '200.00',
      default_quota_total: '1000.00',
      default_concurrency: 5,
      default_rpm_limit: 120,
      member_count: 6,
      tl_count: 1,
      pending_count: 2,
    }),
    createTeamItem({
      id: 11,
      name: 'Alpha AI',
      join_policy: 'open',
      status: 'active',
      default_group_id: null,
      default_group_name: null,
      group_ids: [],
      default_quota_1d: null,
      default_quota_7d: null,
      member_count: 3,
      tl_count: 0,
      pending_count: 0,
    }),
    createTeamItem({
      id: 12,
      name: 'Invite Squad',
      join_policy: 'join_code',
      has_join_code: true,
      status: 'active',
      default_group_id: 2,
      default_group_name: 'VIP Pool',
      group_ids: [],
    }),
    createTeamItem({
      id: 13,
      name: 'Archived Ops',
      join_policy: 'closed',
      status: 'disabled',
      default_group_id: 1,
      default_group_name: 'Default Pool',
      group_ids: [1],
    }),
  ];
  const groups = options.groups ?? [
    createGroupItem({ id: 1, name: 'Default Pool' }),
    createGroupItem({ id: 2, name: 'VIP Pool' }),
  ];

  const { router } = installFetchMock([
    { method: 'GET', path: '/api/v1/admin/teams', handler: { teams } },
    { method: 'GET', path: '/api/v1/admin/groups', handler: { groups } },
  ]);

  return { router, teams, groups };
}

function setupUsersMocks(options: {
  users?: AdminUserItem[];
  teams?: TeamItem[];
} = {}) {
  const teams = options.teams ?? [
    createTeamItem({ id: 10, name: 'Platform SRE' }),
    createTeamItem({ id: 11, name: 'Alpha AI' }),
  ];
  const users = options.users ?? [
    createAdminUserItem({
      id: 1,
      username: 'Super Admin',
      email: 'admin@example.com',
      role: 'admin',
      status: 'active',
      team_id: null,
      team_name: null,
      team_role: null,
      join_status: null,
      quota_limit_1d: null,
      quota_limit_7d: null,
      concurrency_limit: 50,
    }),
    createAdminUserItem({
      id: 2,
      username: 'Alice Active',
      email: 'alice@example.com',
      role: 'member',
      status: 'active',
      team_id: 10,
      team_name: 'Platform SRE',
      team_role: 'member',
      join_status: 'active',
      quota_limit_1d: '100.00',
      quota_limit_7d: '500.00',
      concurrency_limit: 5,
    }),
    createAdminUserItem({
      id: 3,
      username: 'Bob Pending',
      email: 'bob@example.com',
      role: 'member',
      status: 'pending_team',
      team_id: 10,
      team_name: 'Platform SRE',
      team_role: 'member',
      join_status: 'pending',
    }),
    createAdminUserItem({
      id: 4,
      username: 'Carol DisabledTeam',
      email: 'carol@example.com',
      role: 'member',
      status: 'disabled',
      team_id: 10,
      team_name: 'Platform SRE',
      team_role: 'tl',
      join_status: 'active',
    }),
    createAdminUserItem({
      id: 5,
      username: 'Dave DisabledNoTeam',
      email: 'dave@example.com',
      role: 'member',
      status: 'disabled',
      team_id: null,
      team_name: null,
      team_role: null,
      join_status: null,
    }),
    createAdminUserItem({
      id: 6,
      username: 'Eve DisabledAdmin',
      email: 'eve-admin@example.com',
      role: 'admin',
      status: 'disabled',
      team_id: null,
      team_name: null,
      team_role: null,
      join_status: null,
    }),
  ];

  const { router } = installFetchMock([
    { method: 'GET', path: '/api/v1/admin/teams', handler: { teams } },
    { method: 'GET', path: '/api/v1/admin/users', handler: { users } },
  ]);

  return { router, users, teams };
}

describe('AdminTeamsUsersPage (teams mode)', () => {
  afterEach(() => {
    vi.unstubAllGlobals();
  });

  it('handles teams error state (Error and non-Error), retry, and empty state', async () => {
    let calls = 0;
    const mockFetch = vi.fn(async (input: RequestInfo | URL) => {
      const url = typeof input === 'string' ? input : input.toString();
      if (url.includes('/api/v1/admin/teams')) {
        calls += 1;
        if (calls === 1) return apiErrorResponse(500, 'DB_ERR', '团队服务异常');
        if (calls === 2) throw 'non-error';
        return new Response(JSON.stringify({ teams: [] }), {
          status: 200,
          headers: { 'content-type': 'application/json' },
        });
      }
      return new Response(JSON.stringify({ groups: [] }), {
        status: 200,
        headers: { 'content-type': 'application/json' },
      });
    });
    vi.stubGlobal('fetch', mockFetch);

    const { user } = renderWithProviders(<AdminTeamsUsersPage mode="teams" />, {
      token: 'admin-token',
    });

    expect(await screen.findByText(/加载团队列表失败：团队服务异常/)).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: '重试' }));
    expect(await screen.findByText(/加载团队列表失败：请重试/)).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: '重试' }));
    expect(await screen.findByText('暂无团队')).toBeInTheDocument();
    expect(screen.getByText('暂无可用路由池')).toBeInTheDocument();
  });

  it('validates and creates teams (empty name, missing join code, invalid quota, API error, and success)', async () => {
    const { router } = setupTeamsMocks();
    router.post('/api/v1/admin/teams', { id: 99 });
    router.once(
      'POST',
      '/api/v1/admin/teams',
      apiErrorResponse(409, 'TEAM_ALREADY_EXISTS', '同名团队已存在'),
    );

    const { user, container } = renderWithProviders(<AdminTeamsUsersPage mode="teams" />, {
      token: 'admin-token',
    });
    expect(await screen.findByText('Platform SRE')).toBeInTheDocument();

    const form = container.querySelector('form')!;
    const nameInput = within(form).getByLabelText('团队名称');
    const policySelect = within(form).getByLabelText('入队策略');
    const groupSelect = within(form).getByLabelText('默认路由池');
    const quota7dInput = within(form).getByLabelText('新成员默认周限额 (USD / 7d)');

    // 1. Blank name
    fireEvent.change(nameInput, { target: { value: '   ' } });
    fireEvent.submit(form);
    expect(await screen.findByRole('alert')).toHaveTextContent('团队名称不能为空');

    // 2. join_code policy missing code
    fireEvent.change(nameInput, { target: { value: 'Secret Team' } });
    await user.selectOptions(policySelect, 'join_code');
    const codeInput = within(form).getByLabelText('团队邀请码');
    fireEvent.change(codeInput, { target: { value: '  ' } });
    fireEvent.submit(form);
    expect(screen.getByRole('alert')).toHaveTextContent('选择「邀请码加入」策略时必须填写邀请码');

    // 3. Invalid 7d quota
    fireEvent.change(codeInput, { target: { value: 'JOIN2026' } });
    fireEvent.change(quota7dInput, { target: { value: '-5' } });
    fireEvent.submit(form);
    expect(screen.getByRole('alert')).toHaveTextContent(/默认 7d 周限额 需为 0 至 10,000,000/);

    // 4. API error displays inline alert
    fireEvent.change(quota7dInput, { target: { value: '' } });
    await user.selectOptions(groupSelect, '2');
    fireEvent.submit(form);
    expect(await screen.findByRole('alert')).toHaveTextContent('同名或同标识的团队已存在');

    // 5. Success
    fireEvent.submit(form);
    expect(await screen.findByText('团队创建成功')).toBeInTheDocument();
    expect(router.lastCall('/api/v1/admin/teams', 'POST')?.json()).toEqual({
      name: 'Secret Team',
      join_policy: 'join_code',
      join_code: 'JOIN2026',
      inherit_default_quota_on_open_join: true,
      default_quota_7d: null,
      default_concurrency: 5,
      default_group_id: 2,
      group_ids: [2],
    });
  });

  it('filters, searches, paginates teams, and renders status/policy/unassigned pool badges', async () => {
    const manyTeams: TeamItem[] = Array.from({ length: 23 }, (_, idx) =>
      createTeamItem({
        id: idx + 1,
        name: idx === 0 ? 'Platform SRE' : `Team-${String(idx + 1).padStart(2, '0')}`,
        join_policy: idx % 4 === 0 ? 'approval' : idx % 4 === 1 ? 'open' : idx % 4 === 2 ? 'join_code' : 'closed',
        status: idx === 3 ? 'disabled' : 'active',
        default_group_id: idx === 1 ? null : 1,
        default_group_name: idx === 1 ? null : 'Default Pool',
        pending_count: idx === 0 ? 2 : 0,
      }),
    );
    setupTeamsMocks({ teams: manyTeams });

    const { user } = renderWithProviders(<AdminTeamsUsersPage mode="teams" />, {
      token: 'admin-token',
    });

    expect(await screen.findByText('Platform SRE')).toBeInTheDocument();
    expect(screen.getByText('23 / 23 个团队')).toBeInTheDocument();
    expect(screen.getByText('第 1 / 2 页（共 23 个团队）')).toBeInTheDocument();
    expect(screen.getByText('未分配（请编辑）')).toBeInTheDocument();
    expect(screen.getByText('已停用')).toBeInTheDocument();

    // Pagination: next and previous
    await user.click(screen.getByRole('button', { name: /下一页/ }));
    expect(screen.getByText('第 2 / 2 页（共 23 个团队）')).toBeInTheDocument();
    expect(screen.getByText('Team-21')).toBeInTheDocument();

    await user.click(screen.getByRole('button', { name: /上一页/ }));
    expect(screen.getByText('第 1 / 2 页（共 23 个团队）')).toBeInTheDocument();

    // Filter by disabled teams
    const policyFilter = screen.getByLabelText('按入队策略筛选团队');
    await user.selectOptions(policyFilter, 'disabled');
    expect(screen.getByText('1 / 23 个团队')).toBeInTheDocument();

    // Filter by join_code
    await user.selectOptions(policyFilter, 'join_code');
    expect(screen.getByText('6 / 23 个团队')).toBeInTheDocument();
    await user.selectOptions(policyFilter, 'all');

    // Search -> no match -> clear search
    const searchInput = screen.getByPlaceholderText('搜索团队名称或默认路由池…');
    await user.type(searchInput, 'non-existent-team');
    expect(screen.getByText('无匹配团队')).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: '清空团队搜索' }));
    expect(screen.getByText('23 / 23 个团队')).toBeInTheDocument();
  });

  it('edits team config, validates fields, toggles multi-pools & sync_existing_members, and deletes team', async () => {
    const { router } = setupTeamsMocks();
    router.put('/api/v1/admin/teams/10', { synced_member_count: 6 });
    router.put('/api/v1/admin/teams/12', { synced_member_count: 0 });
    router.delete('/api/v1/admin/teams/11', { deleted: true });

    const { user } = renderWithProviders(<AdminTeamsUsersPage mode="teams" />, {
      token: 'admin-token',
    });

    expect(await screen.findByText('Platform SRE')).toBeInTheDocument();

    // Edit team 10 (Platform SRE)
    const sreRow = screen.getByText('Platform SRE').closest('tr')!;
    await user.click(within(sreRow).getByRole('button', { name: '编辑 / 调额' }));

    const dialog = await screen.findByRole('dialog', { name: '调整团队额度' });
    const form = dialog.querySelector('form')!;

    // Validation: empty team name
    const nameInput = within(dialog).getByLabelText('团队名称');
    fireEvent.change(nameInput, { target: { value: '  ' } });
    fireEvent.submit(form);
    expect(await screen.findByText('团队名称不能为空')).toBeInTheDocument();
    fireEvent.change(nameInput, { target: { value: 'Platform SRE v2' } });

    // Validation: switching to join_code without code when has_join_code is falsy
    const policySelect = within(dialog).getByLabelText('入队策略');
    await user.selectOptions(policySelect, 'join_code');
    fireEvent.submit(form);
    expect(await screen.findByText('切换到「邀请码加入」策略时必须设置邀请码')).toBeInTheDocument();
    fireEvent.change(within(dialog).getByLabelText(/团队邀请码/), { target: { value: 'SRE-CODE' } });

    // Validation: invalid 5h quota, concurrency, and RPM
    const q5hInput = within(dialog).getByLabelText('默认 5h 窗口限额 (USD)');
    const concInput = within(dialog).getByLabelText('默认并发上限（1–500）');
    const rpmInput = within(dialog).getByLabelText('默认 RPM 限流（留空不限）');

    fireEvent.change(q5hInput, { target: { value: '99999999' } });
    fireEvent.submit(form);
    expect(await screen.findByText(/默认 5h 限额 需为 0 至 10,000,000/)).toBeInTheDocument();
    fireEvent.change(q5hInput, { target: { value: '15' } });

    fireEvent.change(concInput, { target: { value: '501' } });
    fireEvent.submit(form);
    expect(await screen.findByText('默认并发上限 需为 1 至 500 之间的整数')).toBeInTheDocument();
    fireEvent.change(concInput, { target: { value: '12' } });

    fireEvent.change(rpmInput, { target: { value: '100001' } });
    fireEvent.submit(form);
    expect(await screen.findByText('默认 RPM 限流需为 1 至 100,000 的整数（留空不限）')).toBeInTheDocument();
    fireEvent.change(rpmInput, { target: { value: '300' } });

    // Multi-pool toggle: add VIP Pool, toggle non-default VIP Pool off (L293 false branch: default stays '1'),
    // add VIP Pool back, remove Default Pool (auto shifts default to '2'), then re-select '1' via select
    await user.click(within(dialog).getByRole('button', { name: 'VIP Pool' }));
    await user.click(within(dialog).getByRole('button', { name: 'VIP Pool' }));
    expect((within(dialog).getByLabelText('默认路由池') as HTMLSelectElement).value).toBe('1');
    await user.click(within(dialog).getByRole('button', { name: 'VIP Pool' }));
    await user.click(within(dialog).getByRole('button', { name: 'Default Pool' }));
    expect((within(dialog).getByLabelText('默认路由池') as HTMLSelectElement).value).toBe('2');
    await user.selectOptions(within(dialog).getByLabelText('默认路由池'), '1');

    // Toggle status and sync_existing_members switch
    await user.selectOptions(within(dialog).getByLabelText('团队状态'), 'active');
    await user.click(within(dialog).getByRole('switch', { name: '同步应用到现有成员' }));
    expect(
      within(dialog).getByText(
        /警告：保存后将覆盖本团队现有非超管成员的额度、并发与 RPM 上限（团队共 6 名成员，超管不会被覆盖）。/,
      ),
    ).toBeInTheDocument();

    // API error first
    router.once(
      'PUT',
      '/api/v1/admin/teams/10',
      apiErrorResponse(400, 'INVALID_JOIN_CODE', 'bad code'),
    );
    fireEvent.submit(form);
    expect(await screen.findByText('团队邀请码不正确或长度不合规（需 4–64 位）')).toBeInTheDocument();

    // Save success with sync_existing_members=true
    fireEvent.submit(form);
    expect(
      await screen.findByText('已更新团队「Platform SRE v2」配置与默认额度，并同步至 6 名现有成员'),
    ).toBeInTheDocument();
    expect(router.lastCall('/api/v1/admin/teams/10', 'PUT')?.json()).toMatchObject({
      name: 'Platform SRE v2',
      status: 'active',
      default_group_id: 1,
      group_ids: [2, 1],
      join_policy: 'join_code',
      join_code: 'SRE-CODE',
      default_quota_5h: '15',
      default_concurrency: 12,
      default_rpm_limit: 300,
      sync_existing_members: true,
    });

    // Edit team 12 (has_join_code=true, group_ids=[], default_group_id=2) without sync_existing_members
    const inviteRow = screen.getByText('Invite Squad').closest('tr')!;
    await user.click(within(inviteRow).getByRole('button', { name: '编辑 / 调额' }));
    const dialog2 = await screen.findByRole('dialog', { name: '调整团队额度' });
    expect(within(dialog2).getByLabelText(/重置邀请码（留空保持原邀请码）/)).toBeInTheDocument();
    // Edit 1d / 7d / total inputs and clear RPM to cover handlers & empty RPM branch
    fireEvent.change(within(dialog2).getByLabelText('默认 1d 日限额 (USD)'), { target: { value: '25' } });
    fireEvent.change(within(dialog2).getByLabelText('默认 7d 周限额 (USD)'), { target: { value: '150' } });
    fireEvent.change(within(dialog2).getByLabelText('默认累计总额度 (USD)'), { target: { value: '500' } });
    fireEvent.change(within(dialog2).getByLabelText('默认 RPM 限流（留空不限）'), { target: { value: '' } });
    // Cancel modal via Cancel button
    await user.click(within(dialog2).getByRole('button', { name: '取消' }));
    expect(screen.queryByRole('dialog', { name: '调整团队额度' })).not.toBeInTheDocument();

    // Re-open team 12, clear RPM to cover empty RPM branch (L327), and save without sync_existing_members
    await user.click(within(inviteRow).getByRole('button', { name: '编辑 / 调额' }));
    const dialog2b = await screen.findByRole('dialog', { name: '调整团队额度' });
    fireEvent.change(within(dialog2b).getByLabelText('默认 RPM 限流（留空不限）'), {
      target: { value: '' },
    });
    fireEvent.submit(dialog2b.querySelector('form')!);
    expect(
      await screen.findByText('已更新团队「Invite Squad」配置与默认额度（仅影响新入队成员）'),
    ).toBeInTheDocument();
    expect(router.lastCall('/api/v1/admin/teams/12', 'PUT')?.json()).toMatchObject({
      default_rpm_limit: null,
    });

    // Edit team 11 (default_group_id=null, group_ids=[]) and team 13 (disabled): toggle pools, clear default pool, close via Escape
    router.put('/api/v1/admin/teams/11', {});
    const alphaRow = screen.getByText('Alpha AI').closest('tr')!;
    await user.click(within(alphaRow).getByRole('button', { name: '编辑 / 调额' }));
    const dialog3 = await screen.findByRole('dialog', { name: '调整团队额度' });
    // Adding pool when default is empty sets default; removing sole pool clears default; selecting '' clears default
    await user.click(within(dialog3).getByRole('button', { name: 'Default Pool' }));
    expect((within(dialog3).getByLabelText('默认路由池') as HTMLSelectElement).value).toBe('1');
    await user.selectOptions(within(dialog3).getByLabelText('默认路由池'), '1');
    await user.click(within(dialog3).getByRole('button', { name: 'Default Pool' }));
    expect((within(dialog3).getByLabelText('默认路由池') as HTMLSelectElement).value).toBe('');
    await user.selectOptions(within(dialog3).getByLabelText('默认路由池'), '');
    fireEvent.submit(dialog3.querySelector('form')!);
    expect(await screen.findByText(/已更新团队「Alpha AI」/)).toBeInTheDocument();

    const archivedRow = screen.getByText('Archived Ops').closest('tr')!;
    await user.click(within(archivedRow).getByRole('button', { name: '编辑 / 调额' }));
    await screen.findByRole('dialog', { name: '调整团队额度' });
    fireEvent.keyDown(window, { key: 'Escape' });
    await waitFor(() => {
      expect(screen.queryByRole('dialog', { name: '调整团队额度' })).not.toBeInTheDocument();
    });

    // Queue legacy inconsistent team (default_group_id=2 not in group_ids=[1]) for post-delete refetch (L338 true branch)
    const legacyTeam = createTeamItem({
      id: 14,
      name: 'Legacy Pool Team',
      default_group_id: 2,
      default_group_name: 'VIP Pool',
      group_ids: [1],
      default_rpm_limit: null,
    });
    router.get('/api/v1/admin/teams', { teams: [legacyTeam] });
    router.put('/api/v1/admin/teams/14', { synced_member_count: 0 });

    // Delete team 11 with confirmation (triggers refetch which loads legacyTeam id=14)
    await user.click(screen.getByRole('button', { name: '删除团队 Alpha AI' }));
    expect(await screen.findByText('删除团队')).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: '确认删除' }));
    expect(await screen.findByText('已删除团队「Alpha AI」')).toBeInTheDocument();
    expect(router.callsFor('/api/v1/admin/teams/11', 'DELETE')).toHaveLength(1);

    const legacyRow = (await screen.findByText('Legacy Pool Team')).closest('tr')!;
    await user.click(within(legacyRow).getByRole('button', { name: '编辑 / 调额' }));
    const legacyDialog = await screen.findByRole('dialog', { name: '调整团队额度' });
    fireEvent.submit(legacyDialog.querySelector('form')!);
    expect(await screen.findByText(/已更新团队「Legacy Pool Team」/)).toBeInTheDocument();
    expect(router.lastCall('/api/v1/admin/teams/14', 'PUT')?.json()).toMatchObject({
      default_group_id: 2,
      group_ids: [1, 2],
      default_rpm_limit: null,
    });
  });

  it('covers page auto-clamp when teams shrink, creation without groups, and non-Error creation failure', async () => {
    let shrink = false;
    const manyTeams = Array.from({ length: 22 }, (_, i) =>
      createTeamItem({
        id: i + 1,
        name: `ClampTeam-${i + 1}`,
        description: undefined as unknown as string,
        member_count: undefined,
        tl_count: undefined,
        pending_count: undefined,
      }),
    );
    const mockFetch = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = typeof input === 'string' ? input : input.toString();
      if (url.includes('/api/v1/admin/teams') && init?.method === 'POST') {
        throw 'non-error-create';
      }
      if (url.includes('/api/v1/admin/teams')) {
        return new Response(JSON.stringify(shrink ? { teams: [manyTeams[0]] } : { teams: manyTeams }), {
          status: 200,
          headers: { 'content-type': 'application/json' },
        });
      }
      return new Response(JSON.stringify({}), {
        status: 200,
        headers: { 'content-type': 'application/json' },
      });
    });
    vi.stubGlobal('fetch', mockFetch);

    const { user, container, queryClient } = renderWithProviders(
      <AdminTeamsUsersPage mode="teams" />,
      { token: 'admin-token' },
    );
    expect(await screen.findByText('第 1 / 2 页（共 22 个团队）')).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: /下一页/ }));
    expect(screen.getByText('第 2 / 2 页（共 22 个团队）')).toBeInTheDocument();

    // Shrink dataset while on page 2 -> auto-clamps to page 1
    shrink = true;
    await queryClient.invalidateQueries({ queryKey: ['admin-teams'] });
    expect(await screen.findByText('1 / 1 个团队')).toBeInTheDocument();

    // Submit create team with non-Error failure
    const form = container.querySelector('form')!;
    fireEvent.change(within(form).getByLabelText('团队名称'), { target: { value: 'NoGroupTeam' } });
    fireEvent.submit(form);
    expect(await screen.findByRole('alert')).toHaveTextContent('创建团队失败');
  });
});

describe('AdminTeamsUsersPage (users mode)', () => {
  afterEach(() => {
    vi.unstubAllGlobals();
  });

  it('handles users load error, retry, and empty state', async () => {
    let calls = 0;
    const mockFetch = vi.fn(async (input: RequestInfo | URL) => {
      const url = typeof input === 'string' ? input : input.toString();
      if (url.includes('/api/v1/admin/users')) {
        calls += 1;
        if (calls === 1) return apiErrorResponse(500, 'DB_ERR', '用户表读取超时');
        if (calls === 2) throw 'raw-fail';
        return new Response(JSON.stringify({ users: [] }), {
          status: 200,
          headers: { 'content-type': 'application/json' },
        });
      }
      return new Response(JSON.stringify({ teams: [] }), {
        status: 200,
        headers: { 'content-type': 'application/json' },
      });
    });
    vi.stubGlobal('fetch', mockFetch);

    const { user } = renderWithProviders(<AdminTeamsUsersPage mode="users" />, {
      token: 'admin-token',
    });

    expect(await screen.findByText(/加载用户列表失败：用户表读取超时/)).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: '重试' }));
    expect(await screen.findByText(/加载用户列表失败：请重试/)).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: '重试' }));
    expect(await screen.findByText('暂无用户')).toBeInTheDocument();
  });

  it('searches, filters by all user statuses/roles, and paginates users', async () => {
    const manyUsers: AdminUserItem[] = Array.from({ length: 28 }, (_, i) =>
      createAdminUserItem({
        id: i + 1,
        username: i === 0 ? '' : `User-${String(i + 1).padStart(2, '0')}`,
        email: i === 0 ? '' : `u${i + 1}@example.com`,
        role: i === 1 ? 'admin' : 'member',
        status: i === 2 ? 'disabled' : i === 3 ? 'pending_team' : 'active',
        team_id: i === 3 ? 10 : 10,
        team_name: 'Platform SRE',
        team_role: i === 4 ? 'tl' : 'member',
        join_status: i === 3 ? 'pending' : 'active',
      }),
    );
    setupUsersMocks({ users: manyUsers });

    const { user } = renderWithProviders(<AdminTeamsUsersPage mode="users" />, {
      token: 'admin-token',
    });

    expect(await screen.findByText('28 / 28 名用户')).toBeInTheDocument();
    expect(screen.getByText('第 1 / 2 页（共 28 名用户）')).toBeInTheDocument();

    await user.click(screen.getByRole('button', { name: /下一页/ }));
    expect(screen.getByText('第 2 / 2 页（共 28 名用户）')).toBeInTheDocument();
    expect(screen.getByText('User-26')).toBeInTheDocument();

    await user.click(screen.getByRole('button', { name: /上一页/ }));
    expect(screen.getByText('第 1 / 2 页（共 28 名用户）')).toBeInTheDocument();

    const filterSelect = screen.getByLabelText('按用户状态或角色筛选');
    await user.selectOptions(filterSelect, 'pending');
    expect(screen.getByText('1 / 28 名用户')).toBeInTheDocument();
    await user.selectOptions(filterSelect, 'disabled');
    expect(screen.getByText('1 / 28 名用户')).toBeInTheDocument();
    await user.selectOptions(filterSelect, 'admin');
    expect(screen.getByText('1 / 28 名用户')).toBeInTheDocument();
    await user.selectOptions(filterSelect, 'tl');
    expect(screen.getByText('1 / 28 名用户')).toBeInTheDocument();
    await user.selectOptions(filterSelect, 'active');
    expect(screen.getByText('26 / 28 名用户')).toBeInTheDocument();
    await user.selectOptions(filterSelect, 'all');

    const searchInput = screen.getByPlaceholderText('搜索用户名、邮箱或所属团队…');
    await user.type(searchInput, 'nobody@nowhere.test');
    expect(screen.getByText('未找到匹配的用户')).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: '清空用户搜索' }));
    expect(screen.getByText('28 / 28 名用户')).toBeInTheDocument();
  });

  it('REGRESSION: user enable/disable calls PUT /api/v1/admin/users/{id}/quota with disabled, active, or pending_team for teamless members', async () => {
    const { router } = setupUsersMocks();
    router.put(/^\/api\/v1\/admin\/users\/\d+\/quota$/, { ok: true });

    const { user } = renderWithProviders(<AdminTeamsUsersPage mode="users" />, {
      token: 'admin-token',
    });

    expect(await screen.findByText('Alice Active')).toBeInTheDocument();

    // 1. Disable active member Alice (id=2) -> { status: 'disabled' }
    const aliceRow = screen.getByText('Alice Active').closest('tr')!;
    await user.click(within(aliceRow).getByRole('button', { name: /停用/ }));
    expect(await screen.findByText('停用用户账号')).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: '确认停用' }));
    expect(await screen.findByText('已停用用户「alice@example.com」')).toBeInTheDocument();
    expect(router.lastCall('/api/v1/admin/users/2/quota', 'PUT')?.json()).toEqual({
      status: 'disabled',
    });

    // 2. Re-enable disabled member Carol with active team (id=4) -> { status: 'active' }
    const carolRow = screen.getByText('Carol DisabledTeam').closest('tr')!;
    await user.click(within(carolRow).getByRole('button', { name: /启用/ }));
    expect(await screen.findByText('启用用户账号')).toBeInTheDocument();
    expect(screen.getByText(/启用后该用户可重新登录并发起请求/)).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: '确认启用' }));
    expect(await screen.findByText('已重新启用用户「carol@example.com」')).toBeInTheDocument();
    expect(router.lastCall('/api/v1/admin/users/4/quota', 'PUT')?.json()).toEqual({
      status: 'active',
    });

    // 3. CRITICAL REGRESSION: Re-enable disabled teamless member Dave (id=5) -> { status: 'pending_team' }
    const daveRow = screen.getByText('Dave DisabledNoTeam').closest('tr')!;
    await user.click(within(daveRow).getByRole('button', { name: /启用/ }));
    expect(await screen.findByText('启用用户账号')).toBeInTheDocument();
    expect(screen.getByText(/启用后将恢复为「待入队」状态/)).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: '确认启用' }));
    expect(await screen.findByText('已重新启用用户「dave@example.com」')).toBeInTheDocument();
    expect(router.lastCall('/api/v1/admin/users/5/quota', 'PUT')?.json()).toEqual({
      status: 'pending_team',
    });

    // 4. Re-enable disabled teamless admin Eve (id=6) -> { status: 'active' } (admins don't need a team)
    const eveRow = screen.getByText('Eve DisabledAdmin').closest('tr')!;
    await user.click(within(eveRow).getByRole('button', { name: /启用/ }));
    expect(await screen.findByText('启用用户账号')).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: '确认启用' }));
    expect(await screen.findByText('已重新启用用户「eve-admin@example.com」')).toBeInTheDocument();
    expect(router.lastCall('/api/v1/admin/users/6/quota', 'PUT')?.json()).toEqual({
      status: 'active',
    });
  });

  it('handles approve pending member, toggle TL role, inline quota edit & validation, admin role promote/demote, reset quota, team reassignment, and user deletion', async () => {
    const { router } = setupUsersMocks();
    router.post('/api/v1/admin/teams/10/members/3/approve', { approved: true });
    router.once(
      'POST',
      '/api/v1/admin/teams/10/members/3/approve',
      apiErrorResponse(400, 'TEAM_DISABLED', 'team disabled'),
    );
    router.put(/^\/api\/v1\/admin\/teams\/\d+\/members\/\d+\/role$/, { ok: true });
    router.once(
      'PUT',
      '/api/v1/admin/teams/10/members/2/role',
      apiErrorResponse(500, 'ERR', '角色切换失败'),
    );
    router.put('/api/v1/admin/users/2/quota', { ok: true });
    router.put('/api/v1/admin/users/1/role', apiErrorResponse(400, 'CANNOT_DEMOTE_SELF', 'self'));
    router.put('/api/v1/admin/users/2/role', { ok: true });
    router.post('/api/v1/admin/users/2/reset-quota', { ok: true });
    router.put('/api/v1/admin/users/2/team', { ok: true });
    router.delete('/api/v1/admin/users/5', { deleted: true });

    const { user } = renderWithProviders(<AdminTeamsUsersPage mode="users" />, {
      token: 'admin-token',
    });
    expect(await screen.findByText('Bob Pending')).toBeInTheDocument();

    // 1. Approve pending member (fail then succeed)
    const bobRow = screen.getByText('Bob Pending').closest('tr')!;
    await user.click(within(bobRow).getByRole('button', { name: /批准入队/ }));
    expect(await screen.findByText('目标团队已停用，无法访问、加入或分配成员')).toBeInTheDocument();

    await user.click(within(bobRow).getByRole('button', { name: /批准入队/ }));
    expect(await screen.findByText('已批准成员入队')).toBeInTheDocument();

    // 2. Toggle TL on Alice (fail then promote) and Carol (demote from tl -> member)
    const aliceRow = screen.getByText('Alice Active').closest('tr')!;
    await user.click(within(aliceRow).getByRole('button', { name: /设为 TL/ }));
    expect(await screen.findByText('角色切换失败')).toBeInTheDocument();

    await user.click(within(aliceRow).getByRole('button', { name: /设为 TL/ }));
    expect(await screen.findByText('已指派为 Team TL（只读超管视角）')).toBeInTheDocument();
    expect(router.lastCall('/api/v1/admin/teams/10/members/2/role', 'PUT')?.json()).toEqual({
      team_role: 'tl',
    });

    const carolRow = screen.getByText('Carol DisabledTeam').closest('tr')!;
    await user.click(within(carolRow).getByRole('button', { name: /Team TL/ }));
    expect(await screen.findByText('已撤销 Team TL 角色')).toBeInTheDocument();
    expect(router.lastCall('/api/v1/admin/teams/10/members/4/role', 'PUT')?.json()).toEqual({
      team_role: 'member',
    });

    // 3. Inline quota edit: cancel, validation errors (1d, 7d, concurrency), API error, then success
    await user.click(within(aliceRow).getByRole('button', { name: '调额' }));
    await user.click(within(aliceRow).getByRole('button', { name: '取消' }));
    expect(within(aliceRow).queryByRole('button', { name: '保存' })).not.toBeInTheDocument();

    await user.click(within(aliceRow).getByRole('button', { name: '调额' }));
    const q1Input = within(aliceRow).getByLabelText('1d (USD)');
    const q7Input = within(aliceRow).getByLabelText('7d (USD)');
    const concInput = within(aliceRow).getByLabelText('并发上限');

    fireEvent.change(q1Input, { target: { value: '-1' } });
    await user.click(within(aliceRow).getByRole('button', { name: '保存' }));
    expect(await screen.findByText(/1d 日限额 需为 0 至 10,000,000/)).toBeInTheDocument();
    fireEvent.change(q1Input, { target: { value: '80' } });

    fireEvent.change(q7Input, { target: { value: '99999999' } });
    await user.click(within(aliceRow).getByRole('button', { name: '保存' }));
    expect(await screen.findByText(/7d 周限额 需为 0 至 10,000,000/)).toBeInTheDocument();
    fireEvent.change(q7Input, { target: { value: '' } });

    fireEvent.change(concInput, { target: { value: '0' } });
    await user.click(within(aliceRow).getByRole('button', { name: '保存' }));
    expect(await screen.findByText('并发上限 需为 1 至 500 之间的整数')).toBeInTheDocument();
    fireEvent.change(concInput, { target: { value: '20' } });

    router.once('PUT', '/api/v1/admin/users/2/quota', apiErrorResponse(500, 'ERR', '写入 Redis 失败'));
    await user.click(within(aliceRow).getByRole('button', { name: '保存' }));
    expect(await screen.findByText('写入 Redis 失败')).toBeInTheDocument();

    await user.click(within(aliceRow).getByRole('button', { name: '保存' }));
    expect(await screen.findByText('用户限额与并发上限已更新')).toBeInTheDocument();
    expect(router.lastCall('/api/v1/admin/users/2/quota', 'PUT')?.json()).toEqual({
      quota_limit_1d: '80',
      quota_limit_7d: null,
      concurrency_limit: 20,
    });

    // 4. Promote Alice to admin + attempt self-demote on Admin (error toast)
    await user.click(within(aliceRow).getByRole('button', { name: /设为超管/ }));
    expect(await screen.findByText('授予超级管理员权限')).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: '确认设为超管' }));
    expect(await screen.findByText('已将「alice@example.com」设为超级管理员')).toBeInTheDocument();
    expect(router.lastCall('/api/v1/admin/users/2/role', 'PUT')?.json()).toEqual({ role: 'admin' });

    const adminRow = screen.getByText('Super Admin').closest('tr')!;
    await user.click(within(adminRow).getByRole('button', { name: /取消超管/ }));
    expect(await screen.findByText('撤销超级管理员权限')).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: '确认撤销超管' }));
    expect(await screen.findByText('不能取消自己的超级管理员权限')).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: '取消' }));

    // 5. Reset quota ABA fence confirmation
    await user.click(within(aliceRow).getByRole('button', { name: /清零/ }));
    expect(await screen.findByText('原子清零周期用量')).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: '确认清零' }));
    expect(await screen.findByText('已清零 alice@example.com 的 1d / 7d 周期用量')).toBeInTheDocument();

    // 6. Reassign team: same team ignored (both assigned Alice and unassigned Admin -> L531 null branch); move to Alpha AI; remove from team ('')
    const teamSelect = screen.getByLabelText('变更用户 alice@example.com 所属团队');
    fireEvent.change(teamSelect, { target: { value: '10' } });
    expect(screen.queryByText('确认变更用户所属团队')).not.toBeInTheDocument();

    const adminTeamSelect = screen.getByLabelText('变更用户 admin@example.com 所属团队');
    fireEvent.change(adminTeamSelect, { target: { value: '' } });
    expect(screen.queryByText('确认变更用户所属团队')).not.toBeInTheDocument();
    expect(router.callsFor('/api/v1/admin/users/1/team', 'PUT')).toHaveLength(0);

    await user.selectOptions(teamSelect, '11');
    expect(await screen.findByText('确认变更用户所属团队')).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: '确认变更' }));
    expect(await screen.findByText('已将「alice@example.com」变更至「Alpha AI」')).toBeInTheDocument();
    expect(router.lastCall('/api/v1/admin/users/2/team', 'PUT')?.json()).toEqual({ team_id: 11 });

    await user.selectOptions(teamSelect, '');
    expect(await screen.findByText('确认变更用户所属团队')).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: '确认变更' }));
    expect(
      await screen.findByText('已将「alice@example.com」变更至「未分配团队（移出当前团队）」'),
    ).toBeInTheDocument();
    expect(router.lastCall('/api/v1/admin/users/2/team', 'PUT')?.json()).toEqual({ team_id: null });

    // 7. Delete user Dave
    await user.click(screen.getByRole('button', { name: '删除用户 dave@example.com' }));
    expect(await screen.findByText('删除用户账号')).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: '确认删除' }));
    expect(await screen.findByText('已删除用户「dave@example.com」')).toBeInTheDocument();
    expect(router.callsFor('/api/v1/admin/users/5', 'DELETE')).toHaveLength(1);
    await waitFor(() => {
      expect(screen.queryByText('删除用户账号')).not.toBeInTheDocument();
    });

    // 8. Successful admin demotion + null-quota user inline edit init
    router.put('/api/v1/admin/users/6/role', { ok: true });
    const eveRow = screen.getByText('Eve DisabledAdmin').closest('tr')!;
    await user.click(within(eveRow).getByRole('button', { name: /取消超管/ }));
    await user.click(screen.getByRole('button', { name: '确认撤销超管' }));
    expect(await screen.findByText('已取消「eve-admin@example.com」的超级管理员权限')).toBeInTheDocument();

    await user.click(within(adminRow).getByRole('button', { name: '调额' }));
    expect((within(adminRow).getByLabelText('1d (USD)') as HTMLInputElement).value).toBe('');
    expect((within(adminRow).getByLabelText('7d (USD)') as HTMLInputElement).value).toBe('');
    await user.click(within(adminRow).getByRole('button', { name: '取消' }));
  });

  it('auto-clamps user page when dataset shrinks while on page 2', async () => {
    let shrink = false;
    const manyUsers = Array.from({ length: 27 }, (_, i) =>
      createAdminUserItem({ id: i + 1, username: `U-${i + 1}`, email: `u${i + 1}@example.com` }),
    );
    installFetchMock([
      { method: 'GET', path: '/api/v1/admin/teams', handler: {} },
      {
        method: 'GET',
        path: '/api/v1/admin/users',
        handler: () => ({ users: shrink ? [manyUsers[0]] : manyUsers }),
      },
    ]);

    const { user, queryClient } = renderWithProviders(<AdminTeamsUsersPage mode="users" />, {
      token: 'admin-token',
    });
    expect(await screen.findByText('第 1 / 2 页（共 27 名用户）')).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: /下一页/ }));
    expect(screen.getByText('第 2 / 2 页（共 27 名用户）')).toBeInTheDocument();

    shrink = true;
    await queryClient.invalidateQueries({ queryKey: ['admin-users'] });
    expect(await screen.findByText('1 / 1 名用户')).toBeInTheDocument();
  });

  it('FE-07: resets stale defaultGroupId on create-team form and renders fallback options for missing group/team IDs', async () => {
    let emptyGroups = false;
    const deletedPoolTeam = createTeamItem({
      id: 40,
      name: 'Legacy Team',
      default_group_id: 77,
      default_group_name: 'Removed Pool',
      group_ids: [77],
    });
    const unnamedPoolTeam = createTeamItem({
      id: 41,
      name: 'Unnamed Pool Team',
      default_group_id: 78,
      default_group_name: null,
      group_ids: [78],
    });

    const { router } = installFetchMock([
      {
        method: 'GET',
        path: '/api/v1/admin/teams',
        handler: { teams: [deletedPoolTeam, unnamedPoolTeam] },
      },
      {
        method: 'GET',
        path: '/api/v1/admin/groups',
        handler: () => ({
          groups: emptyGroups ? [] : [createGroupItem({ id: 1, name: 'Active Pool' })],
        }),
      },
    ]);

    const { user, queryClient, unmount } = renderWithProviders(
      <AdminTeamsUsersPage mode="teams" />,
      { token: 'admin-token' },
    );

    const createGroupSelect = (await screen.findByLabelText('默认路由池')) as HTMLSelectElement;
    await screen.findByRole('option', { name: 'Active Pool' });
    await user.selectOptions(createGroupSelect, '1');
    expect(createGroupSelect.value).toBe('1');

    // Remove all groups -> create-team defaultGroupId auto-resets to ''
    emptyGroups = true;
    await act(async () => {
      await queryClient.invalidateQueries({ queryKey: ['admin-groups'] });
    });
    await waitFor(() => expect(createGroupSelect.value).toBe(''));

    // Edit team with missing default_group_id (named & unnamed) -> fallback option preserves value
    const legacyRow = screen.getByText('Legacy Team').closest('tr')!;
    await user.click(within(legacyRow).getByRole('button', { name: '编辑 / 调额' }));
    const editDlg1 = await screen.findByRole('dialog', { name: '调整团队额度' });
    const editGroupSel1 = within(editDlg1).getByLabelText('默认路由池') as HTMLSelectElement;
    expect(editGroupSel1.value).toBe('77');
    expect(
      within(editGroupSel1).getByRole('option', { name: 'Removed Pool（已停用/已删除）' }),
    ).toBeInTheDocument();
    await user.click(within(editDlg1).getByRole('button', { name: '取消' }));

    const unnamedRow = screen.getByText('Unnamed Pool Team').closest('tr')!;
    await user.click(within(unnamedRow).getByRole('button', { name: '编辑 / 调额' }));
    const editDlg2 = await screen.findByRole('dialog', { name: '调整团队额度' });
    const editGroupSel2 = within(editDlg2).getByLabelText('默认路由池') as HTMLSelectElement;
    expect(editGroupSel2.value).toBe('78');
    expect(
      within(editGroupSel2).getByRole('option', { name: '#78（已停用/加载中）' }),
    ).toBeInTheDocument();
    unmount();

    // Users mode: user bound to a team absent from teams list renders fallback option (named & unnamed)
    router.get('/api/v1/admin/teams', { teams: [] });
    router.get('/api/v1/admin/users', {
      users: [
        createAdminUserItem({
          id: 501,
          email: 'ghost-named@example.com',
          team_id: 90,
          team_name: 'Disabled Squad',
        }),
        createAdminUserItem({
          id: 502,
          email: 'ghost-unnamed@example.com',
          team_id: 91,
          team_name: null,
        }),
      ],
    });

    renderWithProviders(<AdminTeamsUsersPage mode="users" />, { token: 'admin-token' });
    const sel1 = (await screen.findByLabelText(
      '变更用户 ghost-named@example.com 所属团队',
    )) as HTMLSelectElement;
    expect(sel1.value).toBe('90');
    expect(
      within(sel1).getByRole('option', { name: 'Disabled Squad（已停用/加载中）' }),
    ).toBeInTheDocument();

    const sel2 = screen.getByLabelText(
      '变更用户 ghost-unnamed@example.com 所属团队',
    ) as HTMLSelectElement;
    expect(sel2.value).toBe('91');
    expect(
      within(sel2).getByRole('option', { name: '#91（已停用/加载中）' }),
    ).toBeInTheDocument();
  });

  it('includes orphan pending_team users (join_status=null) under pending status filter', async () => {
    setupUsersMocks({
      users: [
        createAdminUserItem({
          id: 601,
          username: 'Orphan Pending',
          email: 'orphan@example.com',
          status: 'pending_team',
          team_id: null,
          team_name: null,
          team_role: null,
          join_status: null,
        }),
        createAdminUserItem({
          id: 602,
          username: 'Team Pending',
          email: 'teampending@example.com',
          status: 'pending_team',
          team_id: 10,
          team_name: 'Platform SRE',
          team_role: 'member',
          join_status: 'pending',
        }),
        createAdminUserItem({
          id: 603,
          username: 'Normal Active',
          email: 'normal@example.com',
          status: 'active',
          team_id: 10,
          team_name: 'Platform SRE',
          team_role: 'member',
          join_status: 'active',
        }),
      ],
    });

    const { user } = renderWithProviders(<AdminTeamsUsersPage mode="users" />, {
      token: 'admin-token',
    });

    expect(await screen.findByText('3 / 3 名用户')).toBeInTheDocument();
    await user.selectOptions(screen.getByLabelText('按用户状态或角色筛选'), 'pending');

    expect(screen.getByText('2 / 3 名用户')).toBeInTheDocument();
    expect(screen.getByText('Orphan Pending')).toBeInTheDocument();
    expect(screen.getByText('Team Pending')).toBeInTheDocument();
    expect(screen.queryByText('Normal Active')).not.toBeInTheDocument();
  });
});
