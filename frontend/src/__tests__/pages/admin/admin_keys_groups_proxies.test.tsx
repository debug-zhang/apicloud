import { act, fireEvent, screen, waitFor, within } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { AdminKeysGroupsProxiesPage } from '../../../pages/AdminKeysGroupsProxiesPage';
import type { AccountItem, ApiKeyItem, GroupItem, ProxyItem } from '../../../types';
import {
  apiErrorResponse,
  createAccountItem,
  createApiKeyItem,
  createGroupItem,
  createProxyItem,
  installFetchMock,
  renderWithProviders,
} from '../../../test/testUtils';

describe('AdminKeysGroupsProxiesPage (keys mode)', () => {
  afterEach(() => {
    vi.unstubAllGlobals();
  });

  it('handles keys load error (Error & non-Error), retry, and empty state', async () => {
    let calls = 0;
    const mockFetch = vi.fn(async (input: RequestInfo | URL) => {
      const url = typeof input === 'string' ? input : input.toString();
      if (url.includes('/api/v1/admin/keys')) {
        calls += 1;
        if (calls === 1) return apiErrorResponse(500, 'DB_ERR', '密钥表异常');
        if (calls === 2) throw 'non-error';
        return new Response(JSON.stringify({ keys: [] }), {
          status: 200,
          headers: { 'content-type': 'application/json' },
        });
      }
      return new Response(JSON.stringify({}), { status: 200, headers: { 'content-type': 'application/json' } });
    });
    vi.stubGlobal('fetch', mockFetch);

    const { user } = renderWithProviders(<AdminKeysGroupsProxiesPage mode="keys" />, {
      token: 'admin-token',
    });

    expect(await screen.findByText(/加载 API Key 失败：密钥表异常/)).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: '重试' }));
    expect(await screen.findByText(/加载 API Key 失败：请重试/)).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: '重试' }));
    expect(await screen.findByText('全站暂无 API Key')).toBeInTheDocument();
  });

  it('searches, filters, paginates, resets quota, toggles status, and permanently deletes API keys', async () => {
    const keys: ApiKeyItem[] = Array.from({ length: 28 }, (_, idx) =>
      createApiKeyItem({
        id: idx + 1,
        name: idx === 0 ? 'primary-codex' : idx === 1 ? 'revoked-key' : `key-${String(idx + 1).padStart(2, '0')}`,
        masked_key: `sk-key${idx + 1}…9999`,
        status: idx === 1 ? 'disabled' : 'active',
        user_email: idx === 1 ? '' : `user${idx + 1}@example.com`,
        team_name: idx === 1 ? null : 'Platform SRE',
        group_name: idx === 1 ? '' : 'Default Pool',
        usage_1d: String(100 - idx),
        usage_7d: String(200 - idx),
      }),
    );

    const { router } = installFetchMock([
      { method: 'GET', path: '/api/v1/admin/keys', handler: { keys } },
      { method: 'POST', path: /^\/api\/v1\/admin\/keys\/\d+\/reset-quota$/, handler: { ok: true } },
      { method: 'PUT', path: /^\/api\/v1\/admin\/keys\/\d+\/status$/, handler: { ok: true } },
      { method: 'DELETE', path: /^\/api\/v1\/admin\/keys\/\d+$/, handler: { deleted: true } },
    ]);

    const { user } = renderWithProviders(<AdminKeysGroupsProxiesPage mode="keys" />, {
      token: 'admin-token',
    });

    expect(await screen.findByText('primary-codex')).toBeInTheDocument();
    expect(screen.getByText('28 / 28 把 Key')).toBeInTheDocument();
    expect(screen.getByText('第 1 / 2 页（共 28 把 Key）')).toBeInTheDocument();
    expect(screen.getByText('无团队')).toBeInTheDocument();

    // Pagination next & prev
    await user.click(screen.getByRole('button', { name: /下一页/ }));
    expect(screen.getByText('第 2 / 2 页（共 28 把 Key）')).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: /上一页/ }));
    expect(screen.getByText('第 1 / 2 页（共 28 把 Key）')).toBeInTheDocument();

    // Filter by disabled / active / search + empty match
    const statusSelect = screen.getByLabelText('按密钥状态筛选');
    await user.selectOptions(statusSelect, 'disabled');
    expect(screen.getByText('1 / 28 把 Key')).toBeInTheDocument();
    expect(screen.getByText('revoked-key')).toBeInTheDocument();

    // Re-enable disabled key (revoked-key, id=2)
    const revokedRow = screen.getByText('revoked-key').closest('tr')!;
    await user.click(within(revokedRow).getByRole('button', { name: /启用/ }));
    expect(await screen.findByText('重新启用 API Key')).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: '确认启用' }));
    expect(await screen.findByText('已启用 API Key「revoked-key」')).toBeInTheDocument();
    expect(router.lastCall('/api/v1/admin/keys/2/status', 'PUT')?.json()).toEqual({
      status: 'active',
    });

    await user.selectOptions(statusSelect, 'all');
    const searchInput = screen.getByPlaceholderText(/搜索 Key 名称/);
    await user.type(searchInput, 'no-matching-key-xyz');
    expect(screen.getByText('未找到匹配的 API Key')).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: '清空密钥搜索' }));
    expect(screen.getByText('28 / 28 把 Key')).toBeInTheDocument();

    // Reset quota on primary-codex (id=1)
    const primaryRow = screen.getByText('primary-codex').closest('tr')!;
    await user.click(within(primaryRow).getByRole('button', { name: /清零/ }));
    expect(await screen.findByText('清零 API Key 周期用量')).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: '确认清零' }));
    expect(await screen.findByText('已清零「primary-codex」的 1d / 7d 用量')).toBeInTheDocument();

    // Disable active key (primary-codex, id=1)
    await user.click(within(primaryRow).getByRole('button', { name: /停用/ }));
    expect(await screen.findByText('停用 API Key')).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: '确认停用' }));
    expect(await screen.findByText('已停用 API Key「primary-codex」')).toBeInTheDocument();
    expect(router.lastCall('/api/v1/admin/keys/1/status', 'PUT')?.json()).toEqual({
      status: 'disabled',
    });

    // Delete key with error first, cancel once to cover onCancel, then delete unknown-email key
    router.once(
      'DELETE',
      '/api/v1/admin/keys/1',
      apiErrorResponse(404, 'KEY_NOT_FOUND', 'not found'),
    );
    await user.click(screen.getByRole('button', { name: '永久删除 API Key primary-codex' }));
    expect(await screen.findByText('永久吊销并删除 API Key')).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: '确认删除' }));
    expect(await screen.findByText('目标 API Key 不存在或已被删除')).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: '取消' }));
    expect(screen.queryByText('永久吊销并删除 API Key')).not.toBeInTheDocument();

    await user.click(screen.getByRole('button', { name: '永久删除 API Key revoked-key' }));
    expect(await screen.findByText(/用户「未知」名下的 API Key/)).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: '确认删除' }));
    expect(await screen.findByText('已永久删除 API Key「revoked-key」')).toBeInTheDocument();
  });

  it('auto-clamps key page when dataset shrinks while on page 2', async () => {
    let shrink = false;
    const keys = Array.from({ length: 27 }, (_, i) =>
      createApiKeyItem({ id: i + 1, name: `k-${i + 1}`, user_email: undefined }),
    );
    installFetchMock([
      { method: 'GET', path: '/api/v1/admin/keys', handler: () => (shrink ? { keys: [keys[0]] } : { keys }) },
    ]);

    const { user, queryClient } = renderWithProviders(<AdminKeysGroupsProxiesPage mode="keys" />, {
      token: 'admin-token',
    });
    expect(await screen.findByText('第 1 / 2 页（共 27 把 Key）')).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: /下一页/ }));
    expect(screen.getByText('第 2 / 2 页（共 27 把 Key）')).toBeInTheDocument();

    shrink = true;
    await queryClient.invalidateQueries({ queryKey: ['admin-keys'] });
    expect(await screen.findByText('1 / 1 把 Key')).toBeInTheDocument();
  });
});

describe('AdminKeysGroupsProxiesPage (groups mode)', () => {
  afterEach(() => {
    vi.unstubAllGlobals();
  });

  it('handles groups load error, retry, and empty state', async () => {
    let calls = 0;
    const mockFetch = vi.fn(async (input: RequestInfo | URL) => {
      const url = typeof input === 'string' ? input : input.toString();
      if (url.includes('/api/v1/admin/groups')) {
        calls += 1;
        if (calls === 1) return apiErrorResponse(500, 'DB_ERR', '路由分组加载失败');
        if (calls === 2) throw 'non-error';
        return new Response(JSON.stringify({ groups: [] }), {
          status: 200,
          headers: { 'content-type': 'application/json' },
        });
      }
      return new Response(JSON.stringify({ accounts: [] }), {
        status: 200,
        headers: { 'content-type': 'application/json' },
      });
    });
    vi.stubGlobal('fetch', mockFetch);

    const { user } = renderWithProviders(<AdminKeysGroupsProxiesPage mode="groups" />, {
      token: 'admin-token',
    });

    expect(await screen.findByText(/加载路由分组失败：路由分组加载失败/)).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: '重试' }));
    expect(await screen.findByText(/加载路由分组失败：请重试/)).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: '重试' }));
    expect(await screen.findByText('暂无路由分组')).toBeInTheDocument();
  });

  it('creates groups with multiplier lower-bound 0.0001 validation, searches/paginates, edits all toggles/models/accounts, and deletes group', async () => {
    const accounts: AccountItem[] = [
      createAccountItem({ id: 101, name: 'acc-alpha', email: 'a@test.com', proxy_name: 'jp-01' }),
      createAccountItem({ id: 102, name: 'acc-beta', email: 'b@test.com', proxy_name: 'us-02' }),
      createAccountItem({ id: 103, name: 'acc-gamma', email: 'c@test.com', proxy_name: null }),
      createAccountItem({ id: 104, name: 'acc-delta', email: 'd@test.com', plan_type: null }),
      createAccountItem({ id: 105, name: 'acc-epsilon', email: 'e@test.com' }),
    ];
    const groups: GroupItem[] = Array.from({ length: 27 }, (_, idx) =>
      createGroupItem({
        id: idx + 1,
        name: idx === 0 ? 'Default Pool' : idx === 1 ? 'Disabled Pool' : `Pool-${idx + 1}`,
        description: idx === 0 ? 'Primary routing pool' : '',
        status: idx === 1 ? 'disabled' : 'active',
        rate_multiplier: idx === 0 ? '1.5' : '1.0',
        rpm_limit: idx === 0 ? 500 : null,
        model_allowlist:
          idx === 0 ? { enabled: true, models: ['gpt-5.4', 'gpt-5.3-codex'] } : { enabled: false, models: [] },
        allow_image_generation: idx === 0,
        allow_alpha_search: false,
        require_oauth_only: true,
        long_context_pricing_enabled: false,
        account_ids: idx === 0 ? [101, 102, 103, 104, 105, 998, 999] : [],
        account_count: idx === 0 ? 7 : 0,
      }),
    );

    const { router } = installFetchMock([
      { method: 'GET', path: '/api/v1/admin/groups', handler: { groups } },
      { method: 'GET', path: '/api/v1/admin/accounts', handler: { accounts } },
      { method: 'POST', path: '/api/v1/admin/groups', handler: { id: 99 } },
      { method: 'PUT', path: /^\/api\/v1\/admin\/groups\/\d+$/, handler: { ok: true } },
      { method: 'DELETE', path: /^\/api\/v1\/admin\/groups\/\d+$/, handler: { deleted: true } },
    ]);

    const { user, container } = renderWithProviders(<AdminKeysGroupsProxiesPage mode="groups" />, {
      token: 'admin-token',
    });

    expect(await screen.findByText('Default Pool')).toBeInTheDocument();
    expect(screen.getByText('27 / 27 个分组')).toBeInTheDocument();
    expect(screen.getByText('第 1 / 2 页（共 27 个分组）')).toBeInTheDocument();
    expect(screen.getByText('账号 #998')).toBeInTheDocument();
    expect(screen.getByText('+1')).toBeInTheDocument();
    expect(screen.getByText('· 500 RPM')).toBeInTheDocument();
    expect(screen.getByText('已停用')).toBeInTheDocument();

    // Pagination next/prev
    await user.click(screen.getByRole('button', { name: /下一页/ }));
    expect(screen.getByText('第 2 / 2 页（共 27 个分组）')).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: /上一页/ }));

    // Search + empty + clear
    const searchInput = screen.getByPlaceholderText('搜索分组名称或备注…');
    await user.type(searchInput, 'no-such-pool');
    expect(screen.getByText('未找到匹配的分组')).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: '清空分组搜索' }));
    expect(screen.getByText('27 / 27 个分组')).toBeInTheDocument();

    // Create group validation: empty name, multiplier < 0.0001, multiplier > 1000, API error, success
    const createForm = container.querySelector('form')!;
    const gNameInput = within(createForm).getByLabelText('分组名称');
    const gMultInput = within(createForm).getByLabelText('计费倍率');

    fireEvent.change(gNameInput, { target: { value: '   ' } });
    fireEvent.submit(createForm);
    expect(await screen.findByText('分组名称不能为空')).toBeInTheDocument();

    fireEvent.change(gNameInput, { target: { value: 'New-Codex-Pool' } });
    fireEvent.change(gMultInput, { target: { value: '0.00005' } });
    fireEvent.submit(createForm);
    expect(await screen.findByText('计费倍率需在 0.0001 至 1000 之间')).toBeInTheDocument();

    fireEvent.change(gMultInput, { target: { value: '1000.5' } });
    fireEvent.submit(createForm);
    expect(
      (await screen.findAllByText('计费倍率需在 0.0001 至 1000 之间')).length,
    ).toBeGreaterThanOrEqual(2);

    fireEvent.change(gMultInput, { target: { value: '0.0001' } });
    router.once(
      'POST',
      '/api/v1/admin/groups',
      apiErrorResponse(409, 'GROUP_ALREADY_EXISTS', 'exists'),
    );
    fireEvent.submit(createForm);
    expect(await screen.findByText('同名路由分组已存在')).toBeInTheDocument();

    fireEvent.submit(createForm);
    expect(await screen.findByText('路由分组创建成功')).toBeInTheDocument();
    expect(router.lastCall('/api/v1/admin/groups', 'POST')?.json()).toEqual({
      name: 'New-Codex-Pool',
      rate_multiplier: '0.0001',
    });

    // Edit Default Pool (id=1)
    await user.click(screen.getByRole('button', { name: '编辑分组 Default Pool' }));
    const dialog = await screen.findByRole('dialog', { name: '编辑路由分组' });
    const editForm = dialog.querySelector('form')!;

    // Validation inside edit modal: empty name, multiplier < 0.0001, invalid RPM
    const egName = within(dialog).getByLabelText('分组名称');
    const egMult = within(dialog).getByLabelText('计费倍率');
    const egRpm = within(dialog).getByLabelText('RPM 限流（留空不限）');

    fireEvent.change(egName, { target: { value: ' ' } });
    fireEvent.submit(editForm);
    expect(
      (await screen.findAllByText('分组名称不能为空')).length,
    ).toBeGreaterThanOrEqual(1);
    expect(router.callsFor('/api/v1/admin/groups/1', 'PUT')).toHaveLength(0);
    fireEvent.change(egName, { target: { value: 'Default Pool Pro' } });

    fireEvent.change(egMult, { target: { value: '0' } });
    fireEvent.submit(editForm);
    expect(
      (await screen.findAllByText('计费倍率需在 0.0001 至 1000 之间')).length,
    ).toBeGreaterThanOrEqual(1);
    expect(router.callsFor('/api/v1/admin/groups/1', 'PUT')).toHaveLength(0);
    fireEvent.change(egMult, { target: { value: '2.5' } });

    fireEvent.change(egRpm, { target: { value: '0' } });
    fireEvent.submit(editForm);
    expect(await screen.findByText('RPM 限流需为 1 至 100,000 的整数')).toBeInTheDocument();
    fireEvent.change(egRpm, { target: { value: '600' } });

    // Edit status, description, model allowlist, and all 4 capability switches
    await user.selectOptions(within(dialog).getByLabelText('分组状态'), 'active');
    fireEvent.change(within(dialog).getByLabelText('分组备注（可选）'), {
      target: { value: 'Updated pool desc' },
    });
    fireEvent.change(within(dialog).getByLabelText(/模型白名单/), {
      target: { value: 'gpt-5.4, gpt-5.3-codex; gpt-5.4-mini' },
    });

    await user.click(within(dialog).getByRole('switch', { name: '允许图像生成' }));
    await user.click(within(dialog).getByRole('switch', { name: '允许联网搜索' }));
    await user.click(within(dialog).getByRole('switch', { name: '仅允许 OAuth 账号' }));
    await user.click(within(dialog).getByRole('switch', { name: '启用长上下文阶梯计费' }));

    // Account picker: clear all, select all, then filter (R2-172: scoped select/clear)
    await user.click(within(dialog).getByRole('button', { name: '清空' }));
    await user.click(within(dialog).getByRole('button', { name: '全选' }));
    const accSearch = within(dialog).getByPlaceholderText('按账号名称、邮箱或代理筛选…');
    await user.type(accSearch, 'no-such-account-xyz');
    expect(within(dialog).queryByRole('button', { name: /acc-alpha/ })).not.toBeInTheDocument();
    await user.clear(accSearch);
    await user.type(accSearch, 'acc-beta');
    await user.click(within(dialog).getByRole('button', { name: '取消筛选结果' }));
    await user.click(within(dialog).getByRole('button', { name: '全选筛选结果' }));
    // Toggle acc-beta off individually, then toggle back on & off to cover both branches of toggleGroupAccount
    await user.click(within(dialog).getByRole('button', { name: /acc-beta/ }));
    await user.click(within(dialog).getByRole('button', { name: /acc-beta/ }));
    await user.click(within(dialog).getByRole('button', { name: /acc-beta/ }));

    // API error first, then save success
    router.once('PUT', '/api/v1/admin/groups/1', apiErrorResponse(400, 'INVALID_MULTIPLIER', 'bad'));
    fireEvent.submit(editForm);
    expect(await screen.findByText('倍率参数必须在 0.0001–1000 之间')).toBeInTheDocument();

    fireEvent.submit(editForm);
    expect(
      await screen.findByText(/已更新路由分组「Default Pool Pro」（已绑定 6 个账号）/),
    ).toBeInTheDocument();
    expect(router.lastCall('/api/v1/admin/groups/1', 'PUT')?.json()).toEqual({
      name: 'Default Pool Pro',
      description: 'Updated pool desc',
      status: 'active',
      rate_multiplier: '2.5',
      rpm_limit: 600,
      model_allowlist: {
        enabled: true,
        models: ['gpt-5.4', 'gpt-5.3-codex', 'gpt-5.4-mini'],
      },
      allow_image_generation: false,
      allow_alpha_search: true,
      require_oauth_only: false,
      long_context_pricing_enabled: true,
      account_ids: [998, 999, 101, 103, 104, 105],
    });

    // Delete group with confirm dialog
    await user.click(screen.getByRole('button', { name: '删除分组 Disabled Pool' }));
    expect(await screen.findByText('删除路由分组')).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: '确认删除' }));
    expect(await screen.findByText('已删除路由分组「Disabled Pool」')).toBeInTheDocument();

    // Edit Disabled Pool with empty RPM & default multiplier, close via Escape (covers onClose)
    await user.click(screen.getByRole('button', { name: '编辑分组 Disabled Pool' }));
    const disabledDialog = await screen.findByRole('dialog', { name: '编辑路由分组' });
    fireEvent.change(within(disabledDialog).getByLabelText('计费倍率'), { target: { value: '' } });
    fireEvent.submit(disabledDialog.querySelector('form')!);
    expect(await screen.findByText(/已更新路由分组「Disabled Pool」/)).toBeInTheDocument();

    await user.click(screen.getByRole('button', { name: '编辑分组 Disabled Pool' }));
    await screen.findByRole('dialog', { name: '编辑路由分组' });
    fireEvent.keyDown(window, { key: 'Escape' });
    await waitFor(() => {
      expect(screen.queryByRole('dialog', { name: '编辑路由分组' })).not.toBeInTheDocument();
    });

    // Create group with empty multiplier input (defaults to '1.0')
    fireEvent.change(gNameInput, { target: { value: 'Default-Mult-Pool' } });
    fireEvent.change(gMultInput, { target: { value: '' } });
    fireEvent.submit(createForm);
    expect(router.lastCall('/api/v1/admin/groups', 'POST')?.json()).toEqual({
      name: 'Default-Mult-Pool',
      rate_multiplier: '1.0',
    });
  });

  it('handles accounts loading, non-Error accounts error, sparse group fields, and group page auto-clamp', async () => {
    let accCalls = 0;
    let shrink = false;
    let releaseFirstAccounts!: () => void;
    const firstAccountsGate = new Promise<void>((resolve) => {
      releaseFirstAccounts = resolve;
    });
    const sparseGroups = Array.from({ length: 27 }, (_, i) =>
      createGroupItem({
        id: i + 1,
        name: i === 0 ? 'Solo Pool' : `G-${i + 1}`,
        description: undefined as unknown as string,
        allow_image_generation: undefined,
        allow_alpha_search: undefined,
        require_oauth_only: undefined,
        long_context_pricing_enabled: undefined,
        account_ids: undefined,
        account_count: 0,
      }),
    );
    const mockFetch = vi.fn(async (input: RequestInfo | URL) => {
      const url = typeof input === 'string' ? input : input.toString();
      if (url.includes('/api/v1/admin/groups')) {
        return new Response(
          JSON.stringify({ groups: shrink ? [sparseGroups[0]] : sparseGroups }),
          { status: 200, headers: { 'content-type': 'application/json' } },
        );
      }
      if (url.includes('/api/v1/admin/accounts')) {
        accCalls += 1;
        if (accCalls === 1) {
          await firstAccountsGate;
          return apiErrorResponse(500, 'ERR', '账号接口异常');
        }
        if (accCalls === 2) throw 'non-error-acc';
        if (accCalls === 3) {
          return new Response(
            JSON.stringify({
              accounts: [createAccountItem({ id: 501, name: 'no-email-acc', email: null })],
            }),
            { status: 200, headers: { 'content-type': 'application/json' } },
          );
        }
        return new Response(JSON.stringify({ accounts: [] }), {
          status: 200,
          headers: { 'content-type': 'application/json' },
        });
      }
      return new Response(JSON.stringify({}), { status: 200, headers: { 'content-type': 'application/json' } });
    });
    vi.stubGlobal('fetch', mockFetch);

    const { user, queryClient } = renderWithProviders(<AdminKeysGroupsProxiesPage mode="groups" />, {
      token: 'admin-token',
    });

    expect(await screen.findByText('第 1 / 2 页（共 27 个分组）')).toBeInTheDocument();

    // Open edit modal while accounts request is deterministically gated (covers L1225-1227 accountsLoading)
    await user.click(screen.getByRole('button', { name: '编辑分组 Solo Pool' }));
    const dialog = await screen.findByRole('dialog', { name: '编辑路由分组' });
    expect(within(dialog).getByText('正在加载 OpenAI 账号列表…')).toBeInTheDocument();

    releaseFirstAccounts();
    expect(await within(dialog).findByText(/加载账号列表失败：账号接口异常/)).toBeInTheDocument();
    await user.click(within(dialog).getByRole('button', { name: '重试' }));
    expect(await within(dialog).findByText(/加载账号列表失败：请重试/)).toBeInTheDocument();
    await user.click(within(dialog).getByRole('button', { name: '重试' }));
    expect(await within(dialog).findByText('no-email-acc')).toBeInTheDocument();
    await queryClient.invalidateQueries({ queryKey: ['admin-accounts'] });
    expect(
      await within(dialog).findByText(/暂无 OpenAI 账号，请先在「OpenAI 账号池」页面接入账号/),
    ).toBeInTheDocument();
    await user.click(within(dialog).getByRole('button', { name: '取消' }));

    await user.click(screen.getByRole('button', { name: /下一页/ }));
    expect(screen.getByText('第 2 / 2 页（共 27 个分组）')).toBeInTheDocument();
    shrink = true;
    await queryClient.invalidateQueries({ queryKey: ['admin-groups'] });
    expect(await screen.findByText('1 / 1 个分组')).toBeInTheDocument();
  });

  it('opens group quota planner modal from row action, applies recommendation, and invalidates admin-users/teams/groups caches', async () => {
    const groups: GroupItem[] = [
      createGroupItem({ id: 7, name: 'Codex-Pro', rate_multiplier: '1.0', account_count: 2, account_ids: [1, 2] }),
    ];

    installFetchMock([
      { method: 'GET', path: '/api/v1/admin/groups', handler: { groups } },
      { method: 'GET', path: '/api/v1/admin/accounts', handler: { accounts: [] } },
      {
        method: 'POST',
        path: '/api/v1/admin/groups/7/quota-recommendation',
        handler: {
          group: {
            id: 7,
            name: 'Codex-Pro',
            status: 'active',
            rate_multiplier: '1.0',
            peak_rate_enabled: false,
            require_oauth_only: false,
            effective_multiplier: 1.0,
          },
          params: {
            lookback_days: 14,
            effective_lookback_days: 14,
            strategy: 'balanced',
            target_utilization: 0.95,
            wake_up_prior: 0.15,
            max_oversubscription: 3.5,
            skip_customized_users: false,
            timezone: 'Asia/Shanghai',
            window_mode: 'full_days',
            window_start: '2026-12-16T00:00:00Z',
            window_end: '2026-12-30T00:00:00Z',
          },
          pool: {
            estimated_capacity_7d: '500.00',
            effective_capacity_7d: '500.00',
            manual_override_used: false,
            admin_background_7d: '0.00',
            admin_background_1d: '0.00',
            skipped_customized_background_7d: '0.00',
            skipped_customized_background_1d: '0.00',
            other_historical_7d: '0.00',
            net_allocatable_7d: '475.00',
            net_allocatable_1d: '120.00',
            total_accounts: 2,
            healthy_accounts: 2,
            observed_accounts: 2,
            median_imputed_accounts: 0,
            unestimated_accounts: 0,
            accounts: [],
          },
          recommendation: {
            recommended_1d: '60.00',
            recommended_7d: '200.00',
            raw_1d: '60.20',
            raw_7d: '200.40',
            fair_share_1d: '40.00',
            fair_share_7d: '158.33',
            oversubscription_factor_7d: 1.26,
            effective_active_users_7d: 2.38,
            effective_active_users_1d: 2.0,
            daily_to_weekly_ratio: 0.3,
            confidence: 'high',
            warnings: [],
          },
          simulation: {
            bound_user_count: 3,
            target_user_count: 3,
            active_user_count: 2,
            customized_user_count: 0,
            hist_weekly_cost: '320.00',
            hist_pool_utilization: 0.64,
            fair_share_simulated_utilization: 0.58,
            recommended_backtest_utilization: 0.64,
            recommended_theoretical_utilization: 0.95,
            capped_user_count: 0,
            hit_current_limit_count: 0,
            users: [],
          },
          bound_teams: [],
        },
      },
      {
        method: 'POST',
        path: '/api/v1/admin/groups/7/quota-recommendation/apply',
        handler: {
          applied: true,
          updated_user_count: 3,
          skipped_customized_count: 0,
          updated_team_count: 0,
          quota_limit_1d: '60',
          quota_limit_7d: '200',
        },
      },
    ]);

    const { user, queryClient } = renderWithProviders(<AdminKeysGroupsProxiesPage mode="groups" />, {
      token: 'admin-token',
    });
    const invSpy = vi.spyOn(queryClient, 'invalidateQueries');

    expect(await screen.findByText('Codex-Pro')).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: '智能配额测算 Codex-Pro' }));

    expect(await screen.findByText('智能配额测算 — Codex-Pro')).toBeInTheDocument();
    expect(await screen.findByText('$200')).toBeInTheDocument();

    await user.click(screen.getByRole('button', { name: '应用到绑定成员' }));
    await user.click(await screen.findByRole('button', { name: '确认应用' }));

    expect(await screen.findByText(/已为「Codex-Pro」更新 3 名活跃成员配额/)).toBeInTheDocument();
    expect(invSpy).toHaveBeenCalledWith({ queryKey: ['admin-users'] });
    expect(invSpy).toHaveBeenCalledWith({ queryKey: ['admin-teams'] });
    expect(invSpy).toHaveBeenCalledWith({ queryKey: ['admin-groups'] });
  });
});

describe('AdminKeysGroupsProxiesPage (proxies mode)', () => {
  afterEach(() => {
    vi.unstubAllGlobals();
  });

  it('handles proxies load error, retry, and empty state with add button', async () => {
    let calls = 0;
    const mockFetch = vi.fn(async (input: RequestInfo | URL) => {
      const url = typeof input === 'string' ? input : input.toString();
      if (url.includes('/api/v1/admin/proxies')) {
        calls += 1;
        if (calls === 1) return apiErrorResponse(500, 'DB_ERR', '代理表不可达');
        if (calls === 2) throw 'non-error';
        return new Response(JSON.stringify({ proxies: [] }), {
          status: 200,
          headers: { 'content-type': 'application/json' },
        });
      }
      return new Response(JSON.stringify({}), { status: 200, headers: { 'content-type': 'application/json' } });
    });
    vi.stubGlobal('fetch', mockFetch);

    const { user } = renderWithProviders(<AdminKeysGroupsProxiesPage mode="proxies" />, {
      token: 'admin-token',
    });

    expect(await screen.findByText(/加载出口代理失败：代理表不可达/)).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: '重试' }));
    expect(await screen.findByText(/加载出口代理失败：请重试/)).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: '重试' }));
    expect(await screen.findByText('暂未配置出口代理')).toBeInTheDocument();
    expect(screen.getByRole('button', { name: '检测全部 IP 画像' })).toBeDisabled();

    // Open modal from EmptyState button
    const emptyBlock = screen.getByText('暂未配置出口代理').closest('div')!;
    await user.click(within(emptyBlock).getByRole('button', { name: /添加代理/ }));
    expect(await screen.findByRole('dialog', { name: '添加代理' })).toBeInTheDocument();
  });

  it('renders grades A/B/C/D, risk badges, fallback hints, high-density alerts, filters, paginates, and probes (single + batch + 429 + abort)', async () => {
    const proxies: ProxyItem[] = [
      createProxyItem({
        id: 20,
        name: 'jp-res-a',
        protocol: 'socks5',
        host: 'jp-a.example.com',
        port: 1080,
        account_count: 6,
        max_accounts: 5,
        last_quality_grade: 'A',
        last_quality_score: 98,
        last_geo: 'JP · Tokyo · 住宅/ISP',
        last_exit_ip: '203.0.113.10',
        last_latency_ms: 55,
        fallback_mode: 'proxy',
        backup_proxy_id: 21,
        h1_fallback_remaining_secs: 412,
      }),
      createProxyItem({
        id: 21,
        name: 'us-dc-b',
        protocol: 'http',
        host: 'us-b.example.com',
        port: 8080,
        account_count: 2,
        max_accounts: 5,
        last_quality_grade: 'B',
        last_quality_score: 82,
        last_geo: 'US · San Jose · DC/机房',
        fallback_mode: 'direct',
        h1_fallback_remaining_secs: 0,
      }),
      createProxyItem({
        id: 22,
        name: 'sg-vpn-c',
        last_quality_grade: 'C',
        last_quality_score: 65,
        last_geo: 'SG · Proxy/VPN · OpenAI受限',
      }),
      createProxyItem({
        id: 23,
        name: 'eu-bad-d',
        last_quality_grade: 'D',
        last_quality_score: null,
        last_geo: null,
        account_count: undefined,
        max_accounts: undefined,
        fallback_mode: 'proxy',
        backup_proxy_id: null,
      }),
      createProxyItem({
        id: 25,
        name: 'mobile-proxy',
        last_quality_grade: 'A',
        last_quality_score: 90,
        last_geo: 'DE · Mobile',
      }),
      createProxyItem({
        id: 24,
        name: 'unprobed-edge',
        last_quality_grade: null,
        last_quality_score: null,
        last_geo: null,
        last_exit_ip: null,
        last_latency_ms: null,
        last_checked_at: null,
      }),
      ...Array.from({ length: 22 }, (_, i) =>
        createProxyItem({ id: 30 + i, name: `extra-proxy-${i + 1}`, last_quality_grade: 'A' }),
      ),
    ];

    const { router } = installFetchMock([
      { method: 'GET', path: '/api/v1/admin/proxies', handler: { proxies } },
      {
        method: 'POST',
        path: /^\/api\/v1\/admin\/proxies\/\d+\/probe$/,
        handler: { last_quality_grade: 'A', last_latency_ms: 48, last_geo: 'JP · Tokyo' },
      },
    ]);

    const { user } = renderWithProviders(<AdminKeysGroupsProxiesPage mode="proxies" />, {
      token: 'admin-token',
    });

    expect(await screen.findByText('jp-res-a')).toBeInTheDocument();
    expect(screen.getByText('28 / 28 个代理')).toBeInTheDocument();
    expect(screen.getByText('第 1 / 2 页（共 28 个代理）')).toBeInTheDocument();
    expect(screen.getByText('容灾回退：备用代理 #21')).toBeInTheDocument();
    expect(screen.getByText('H1 降级中（剩 412s）')).toBeInTheDocument();
    expect(screen.getAllByText(/H1 降级中/)).toHaveLength(1);
    expect(screen.getByText('容灾回退：备用代理 #—')).toBeInTheDocument();
    expect(screen.getByText('容灾回退：直连')).toBeInTheDocument();
    expect(screen.getByText('住宅/ISP')).toBeInTheDocument();
    expect(screen.getByText('DC/机房')).toBeInTheDocument();
    expect(screen.getByText('Proxy/VPN')).toBeInTheDocument();
    expect(screen.getByText('OpenAI受限')).toBeInTheDocument();
    expect(screen.getByText('Mobile')).toBeInTheDocument();
    expect(screen.getByText('6 / 5 账号')).toBeInTheDocument();
    expect(screen.getByText('未检测（点击右侧检测）')).toBeInTheDocument();

    // Pagination next & prev
    await user.click(screen.getByRole('button', { name: /下一页/ }));
    expect(screen.getByText('第 2 / 2 页（共 28 个代理）')).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: /上一页/ }));

    // Filter high_density -> batch probe 1 item success
    const filterSelect = screen.getByLabelText('按代理状态筛选');
    await user.selectOptions(filterSelect, 'high_density');
    expect(screen.getByText('1 / 28 个代理')).toBeInTheDocument();
    expect(screen.getByRole('button', { name: '检测筛选结果 (1)' })).toBeInTheDocument();

    await user.click(screen.getByRole('button', { name: '检测筛选结果 (1)' }));
    expect(await screen.findByText('已完成 1 个代理的出口 IP 画像检测')).toBeInTheDocument();

    // Single probe success (with full payload & empty payload) & failure
    const jpRow = screen.getByText('jp-res-a').closest('tr')!;
    await user.click(within(jpRow).getByRole('button', { name: /检测/ }));
    expect(await screen.findByText('代理「jp-res-a」检测完成：等级 A · 48ms')).toBeInTheDocument();

    router.once('POST', '/api/v1/admin/proxies/20/probe', {});
    await user.click(within(jpRow).getByRole('button', { name: /检测/ }));
    expect(await screen.findByText('代理「jp-res-a」检测完成：等级 — · 0ms')).toBeInTheDocument();

    router.once(
      'POST',
      '/api/v1/admin/proxies/20/probe',
      apiErrorResponse(429, 'PROXY_PROBE_RATE_LIMITED', 'slow down'),
    );
    await user.click(within(jpRow).getByRole('button', { name: /检测/ }));
    expect(await screen.findByText('代理探测过于频繁，请稍后再试')).toBeInTheDocument();

    // Filter unprobed
    await user.selectOptions(filterSelect, 'unprobed');
    expect(screen.getByText('1 / 28 个代理')).toBeInTheDocument();
    expect(screen.getByText('unprobed-edge')).toBeInTheDocument();

    // Search + empty + clear
    await user.selectOptions(filterSelect, 'all');
    const searchInput = screen.getByPlaceholderText(/搜索代理名称/);
    await user.type(searchInput, 'ghost-proxy');
    expect(screen.getByText('未找到匹配的出口代理')).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: '清空代理搜索' }));

    // Batch probe partial failure (filter to 2 proxies via search)
    await user.type(searchInput, 'example.com');
    router.post('/api/v1/admin/proxies/20/probe', { last_quality_grade: 'A' });
    router.post('/api/v1/admin/proxies/21/probe', apiErrorResponse(502, 'PROBE_ERR', 'timeout'));
    await user.click(screen.getByRole('button', { name: /检测筛选结果/ }));
    expect(await screen.findByText(/代理检测完成：成功 \d+ 个，失败 1 个/)).toBeInTheDocument();

    // Batch probe hits 429 with Retry-After and without Retry-After -> stops immediately (R2-098)
    router.post(
      '/api/v1/admin/proxies/20/probe',
      apiErrorResponse(429, 'PROXY_PROBE_RATE_LIMITED', 'rate limited', { 'retry-after': '15' }),
    );
    await user.click(screen.getByRole('button', { name: /检测筛选结果/ }));
    expect(
      await screen.findByText('触发探测频率限制 (429)，请在 15 秒后重试，已暂停后续批量探测'),
    ).toBeInTheDocument();

    router.post(
      '/api/v1/admin/proxies/20/probe',
      apiErrorResponse(429, 'PROXY_PROBE_RATE_LIMITED', 'rate limited'),
    );
    await user.click(screen.getByRole('button', { name: /检测筛选结果/ }));
    expect(
      await screen.findByText('触发探测频率限制 (429)，已暂停后续批量探测'),
    ).toBeInTheDocument();

    // Batch probe abort mid-flight
    router.post(/^\/api\/v1\/admin\/proxies\/\d+\/probe$/, { delayMs: 250, body: { ok: true } });
    await user.click(screen.getByRole('button', { name: /检测筛选结果/ }));
    const stopBtn = await screen.findByRole('button', { name: /停止检测/ });
    await user.click(stopBtn);
    await waitFor(() => {
      expect(screen.getByRole('button', { name: /检测筛选结果/ })).toBeInTheDocument();
    });
  });

  it('imports quick proxies (complex password #/@ encoding, errors, partial/all fail/success), creates standard proxy, edits proxy, and handles delete reference error', async () => {
    const proxies: ProxyItem[] = [
      createProxyItem({
        id: 20,
        name: 'jp-primary',
        protocol: 'socks5',
        host: 'jp.example.com',
        port: 1080,
        username: 'u1',
        has_password: true,
        max_accounts: 5,
        fallback_mode: 'none',
      }),
      createProxyItem({
        id: 21,
        name: 'us-backup',
        protocol: 'http',
        host: 'us.example.com',
        port: 8080,
        fallback_mode: 'proxy',
        backup_proxy_id: 20,
      }),
    ];

    const { router } = installFetchMock([
      { method: 'GET', path: '/api/v1/admin/proxies', handler: { proxies } },
      { method: 'POST', path: '/api/v1/admin/proxies', handler: { id: 99 } },
      { method: 'PUT', path: '/api/v1/admin/proxies/20', handler: { ok: true } },
      { method: 'DELETE', path: '/api/v1/admin/proxies/20', handler: { deleted: true } },
    ]);

    const { user } = renderWithProviders(<AdminKeysGroupsProxiesPage mode="proxies" />, {
      token: 'admin-token',
    });
    expect(await screen.findByText('jp-primary')).toBeInTheDocument();

    // 1. Open quick import modal
    await user.click(screen.getByRole('button', { name: /添加代理/ }));
    const dialog = await screen.findByRole('dialog', { name: '添加代理' });

    const quickTextarea = within(dialog).getByLabelText('代理列表');
    // Include 4 invalid lines (>3 triggers "另有 1 行格式有误") + 1 private IP warning + 2 valid lines with complex password (# / @)
    fireEvent.change(quickTextarea, {
      target: {
        value: [
          'socks5://user:p@ss#1/2@jp-complex.example.com:1080 #jp-complex',
          'http://us-clean.example.com:8080',
          'http://127.0.0.1:8080',
          'bad-line-1',
          'ftp://bad-proto.example.com:21',
          'http://missing-port.example.com',
          'http://bad-port.example.com:99999',
        ].join('\n'),
      },
    });
    expect(within(dialog).getByText(/另有 1 行格式有误/)).toBeInTheDocument();
    expect(within(dialog).getByText(/疑似内网\/保留地址/)).toBeInTheDocument();

    // Test quick import: all fail
    const validText = [
      'socks5://user:p%40ss%231%2F2@jp-complex.example.com:1080 #jp-complex',
      'http://us-clean.example.com:8080',
    ].join('\n');
    fireEvent.change(quickTextarea, { target: { value: validText } });
    expect(within(dialog).getByRole('button', { name: '导入 2 个代理' })).toBeEnabled();

    router.post(
      '/api/v1/admin/proxies',
      apiErrorResponse(409, 'PROXY_ALREADY_EXISTS', 'exists'),
    );
    await user.click(within(dialog).getByRole('button', { name: '导入 2 个代理' }));
    expect(await screen.findByText(/jp-complex: 同名代理已存在/)).toBeInTheDocument();

    // Test quick import: partial success (1 ok, 1 fail)
    let importIdx = 0;
    router.post('/api/v1/admin/proxies', () => {
      importIdx += 1;
      if (importIdx === 1) return { id: 101 };
      return apiErrorResponse(400, 'FORBIDDEN_OUTBOUND_HOST', 'forbidden');
    });
    await user.click(within(dialog).getByRole('button', { name: '导入 2 个代理' }));
    expect(await screen.findByText(/已导入 1 个代理，1 个失败/)).toBeInTheDocument();

    // Test quick import: all succeed -> closes modal
    router.post('/api/v1/admin/proxies', { id: 102 });
    await user.click(within(dialog).getByRole('button', { name: '导入 2 个代理' }));
    expect(await screen.findByText('已成功导入 2 个出口代理')).toBeInTheDocument();
    expect(screen.queryByRole('dialog', { name: '添加代理' })).not.toBeInTheDocument();

    // 2. Standard add tab: switch tab via click & WAI-ARIA keyboard nav (ArrowRight/ArrowLeft/Home/End), validation (port & max_accounts), error, and success
    await user.click(screen.getByRole('button', { name: /添加代理/ }));
    const addDialog = await screen.findByRole('dialog', { name: '添加代理' });
    const quickTab = within(addDialog).getByRole('tab', { name: /快捷添加/ });
    const stdTab = within(addDialog).getByRole('tab', { name: /标准添加/ });
    expect(quickTab).toHaveAttribute('aria-selected', 'true');
    expect(quickTab).toHaveAttribute('aria-controls', 'proxy-add-panel-quick');
    expect(stdTab).toHaveAttribute('aria-selected', 'false');

    fireEvent.keyDown(quickTab, { key: 'ArrowRight' });
    expect(stdTab).toHaveAttribute('aria-selected', 'true');
    expect(stdTab).toHaveAttribute('aria-controls', 'proxy-add-panel-standard');
    expect(document.activeElement).toBe(stdTab);
    fireEvent.keyDown(stdTab, { key: 'Home' });
    expect(quickTab).toHaveAttribute('aria-selected', 'true');
    expect(document.activeElement).toBe(quickTab);
    fireEvent.keyDown(quickTab, { key: 'End' });
    expect(stdTab).toHaveAttribute('aria-selected', 'true');
    expect(document.activeElement).toBe(stdTab);
    fireEvent.keyDown(stdTab, { key: 'ArrowLeft' });
    expect(quickTab).toHaveAttribute('aria-selected', 'true');
    expect(document.activeElement).toBe(quickTab);
    fireEvent.keyDown(quickTab, { key: 'Tab' }); // non-nav key ignored
    expect(quickTab).toHaveAttribute('aria-selected', 'true');

    await user.click(stdTab);
    await user.click(quickTab);
    await user.click(stdTab);

    const stdForm = addDialog.querySelector('form')!;
    fireEvent.change(within(addDialog).getByLabelText('代理别名'), { target: { value: 'hk-edge-01' } });
    await user.selectOptions(within(addDialog).getByLabelText('协议'), 'socks5h');
    fireEvent.change(within(addDialog).getByLabelText('公网 Host / IP'), {
      target: { value: 'hk.example.com' },
    });
    fireEvent.change(within(addDialog).getByLabelText('用户名（可选）'), { target: { value: 'hkuser' } });
    fireEvent.change(within(addDialog).getByLabelText('密码（可选）'), { target: { value: 'sec#pass/1' } });

    const portInput = within(addDialog).getByLabelText('端口');
    const maxAccInput = within(addDialog).getByLabelText(/绑定账号密度上限/);

    fireEvent.change(portInput, { target: { value: '70000' } });
    fireEvent.submit(stdForm);
    expect(await screen.findByText('端口需为 1 至 65535 之间的整数')).toBeInTheDocument();
    fireEvent.change(portInput, { target: { value: '1080' } });

    fireEvent.change(maxAccInput, { target: { value: '101' } });
    fireEvent.submit(stdForm);
    expect(await screen.findByText('绑定账号密度上限需为 1 至 100 的整数')).toBeInTheDocument();
    fireEvent.change(maxAccInput, { target: { value: '5' } });

    router.once(
      'POST',
      '/api/v1/admin/proxies',
      apiErrorResponse(400, 'FORBIDDEN_OUTBOUND_HOST', 'forbidden'),
    );
    fireEvent.submit(stdForm);
    expect(
      await screen.findByText('主机地址不能指向本机回环、私网、CGNAT 或内网保留地址'),
    ).toBeInTheDocument();

    fireEvent.submit(stdForm);
    expect(await screen.findByText('静态出口代理已添加')).toBeInTheDocument();
    expect(router.lastCall('/api/v1/admin/proxies', 'POST')?.json()).toEqual({
      name: 'hk-edge-01',
      protocol: 'socks5h',
      host: 'hk.example.com',
      port: 1080,
      username: 'hkuser',
      password: 'sec#pass/1',
      max_accounts: 5,
    });

    // 3. Edit proxy: validation (port, max_accounts, missing backup_proxy_id), clear password switch, fallback=proxy
    const jpRow = screen.getByText('jp-primary').closest('tr')!;
    await user.click(within(jpRow).getByRole('button', { name: '编辑' }));
    const editDialog = await screen.findByRole('dialog', { name: '编辑出口代理' });
    const editForm = editDialog.querySelector('form')!;

    const ePort = within(editDialog).getByLabelText('端口');
    const eMax = within(editDialog).getByLabelText(/绑定账号密度上限/);
    const eFallback = within(editDialog).getByLabelText('故障容灾模式');

    fireEvent.change(ePort, { target: { value: '0' } });
    fireEvent.submit(editForm);
    expect(await screen.findByText('端口需为 1 至 65535 之间的整数')).toBeInTheDocument();
    fireEvent.change(ePort, { target: { value: '2080' } });

    fireEvent.change(eMax, { target: { value: '0' } });
    fireEvent.submit(editForm);
    expect(await screen.findByText('绑定账号密度上限需为 1 至 100 的整数')).toBeInTheDocument();
    fireEvent.change(eMax, { target: { value: '4' } });

    await user.selectOptions(eFallback, 'proxy');
    fireEvent.submit(editForm);
    expect(
      await screen.findByText('容灾回退模式选择「切换备用代理」时必须指定备用代理'),
    ).toBeInTheDocument();

    // Backup select excludes self (jp-primary) and lists us-backup
    const backupSelect = within(editDialog).getByLabelText('备用代理');
    expect(within(backupSelect).queryByText(/jp-primary/)).not.toBeInTheDocument();
    await user.selectOptions(backupSelect, '21');

    // Type password then toggle clear password switch ON -> OFF -> ON, plus edit name/proto/host/user
    fireEvent.change(within(editDialog).getByLabelText('代理名称'), { target: { value: 'jp-primary-v2' } });
    await user.selectOptions(within(editDialog).getByLabelText('协议'), 'https');
    fireEvent.change(within(editDialog).getByLabelText('公网 Host / IP'), {
      target: { value: 'jp2.example.com' },
    });
    fireEvent.change(within(editDialog).getByLabelText('用户名（可选）'), { target: { value: '' } });

    const ePass = within(editDialog).getByLabelText('新密码（留空保持原密码）') as HTMLInputElement;
    await user.type(ePass, 'temp');
    const clearPassSwitch = within(editDialog).getByRole('switch', { name: '清空当前保存的代理密码' });
    await user.click(clearPassSwitch);
    expect(ePass).toBeDisabled();
    expect(ePass.value).toBe('');
    await user.click(clearPassSwitch);
    expect(ePass).not.toBeDisabled();
    await user.click(clearPassSwitch);

    router.once(
      'PUT',
      '/api/v1/admin/proxies/20',
      apiErrorResponse(400, 'BACKUP_PROXY_CYCLE', 'cycle'),
    );
    fireEvent.submit(editForm);
    expect(await screen.findByText('备用代理配置存在自引用或循环依赖')).toBeInTheDocument();

    fireEvent.submit(editForm);
    expect(await screen.findByText('已更新代理「jp-primary-v2」')).toBeInTheDocument();
    expect(router.lastCall('/api/v1/admin/proxies/20', 'PUT')?.json()).toEqual({
      name: 'jp-primary-v2',
      protocol: 'https',
      host: 'jp2.example.com',
      port: 2080,
      username: null,
      password: '',
      max_accounts: 4,
      fallback_mode: 'proxy',
      backup_proxy_id: 21,
    });

    // Also edit us-backup with pre-existing backup_proxy_id=20 (L505 true branch),
    // enter new password (L535 ePass truthy), then save once with blank password (L535 undefined)
    router.put('/api/v1/admin/proxies/21', { ok: true });
    const usRow = screen.getByText('us-backup').closest('tr')!;
    await user.click(within(usRow).getByRole('button', { name: '编辑' }));
    const editUsDialog = await screen.findByRole('dialog', { name: '编辑出口代理' });
    expect((within(editUsDialog).getByLabelText('备用代理') as HTMLSelectElement).value).toBe('20');
    await user.type(within(editUsDialog).getByLabelText('新密码（留空保持原密码）'), 'new-secret-pw');
    fireEvent.submit(editUsDialog.querySelector('form')!);
    expect(await screen.findByText('已更新代理「us-backup」')).toBeInTheDocument();
    expect(router.lastCall('/api/v1/admin/proxies/21', 'PUT')?.json()).toMatchObject({
      fallback_mode: 'proxy',
      backup_proxy_id: 20,
      password: 'new-secret-pw',
    });

    await user.click(within(usRow).getByRole('button', { name: '编辑' }));
    const editUsDialog2 = await screen.findByRole('dialog', { name: '编辑出口代理' });
    await user.selectOptions(within(editUsDialog2).getByLabelText('故障容灾模式'), 'none');
    fireEvent.submit(editUsDialog2.querySelector('form')!);
    await waitFor(() => {
      expect(screen.queryByRole('dialog', { name: '编辑出口代理' })).not.toBeInTheDocument();
    });
    const lastUsPayload = router.lastCall('/api/v1/admin/proxies/21', 'PUT')?.json() as Record<
      string,
      unknown
    >;
    expect(lastUsPayload.fallback_mode).toBe('none');
    expect(lastUsPayload.backup_proxy_id).toBeNull();
    expect('password' in lastUsPayload).toBe(false);

    // 4. Delete proxy blocked by PROXY_IN_USE reference error, then succeed
    router.once(
      'DELETE',
      '/api/v1/admin/proxies/20',
      apiErrorResponse(409, 'PROXY_IN_USE', 'in use'),
    );
    await user.click(screen.getByRole('button', { name: '删除代理 jp-primary' }));
    expect(await screen.findByText('删除出口代理')).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: '确认删除' }));
    expect(
      await screen.findByText('该代理仍绑定有活跃账号，请先解除账号绑定后再删除'),
    ).toBeInTheDocument();

    await user.click(screen.getByRole('button', { name: '确认删除' }));
    expect(await screen.findByText('已删除代理「jp-primary」')).toBeInTheDocument();
  });

  it('auto-clamps proxy page when dataset shrinks while on page 2 and creates proxy without credentials', async () => {
    let shrink = false;
    const proxies = Array.from({ length: 27 }, (_, i) =>
      createProxyItem({ id: i + 1, name: `p-${i + 1}`, username: null, max_accounts: undefined, fallback_mode: '', backup_proxy_id: 2 }),
    );
    const { router } = installFetchMock([
      { method: 'GET', path: '/api/v1/admin/proxies', handler: () => ({ proxies: shrink ? [proxies[0]] : proxies }) },
      { method: 'POST', path: '/api/v1/admin/proxies', handler: { id: 99 } },
    ]);

    const { user, queryClient } = renderWithProviders(<AdminKeysGroupsProxiesPage mode="proxies" />, {
      token: 'admin-token',
    });
    expect(await screen.findByText('第 1 / 2 页（共 27 个代理）')).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: /下一页/ }));
    expect(screen.getByText('第 2 / 2 页（共 27 个代理）')).toBeInTheDocument();

    shrink = true;
    await queryClient.invalidateQueries({ queryKey: ['admin-proxies'] });
    expect(await screen.findByText('1 / 1 个代理')).toBeInTheDocument();

    // Standard add with blank username/password -> null
    await user.click(screen.getByRole('button', { name: /添加代理/ }));
    const dlg = await screen.findByRole('dialog', { name: '添加代理' });
    await user.click(within(dlg).getByRole('tab', { name: /标准添加/ }));
    fireEvent.change(within(dlg).getByLabelText('代理别名'), { target: { value: 'noauth-p' } });
    fireEvent.change(within(dlg).getByLabelText('公网 Host / IP'), { target: { value: 'noauth.example.com' } });
    fireEvent.submit(dlg.querySelector('form')!);
    expect(await screen.findByText('静态出口代理已添加')).toBeInTheDocument();
    expect(router.lastCall('/api/v1/admin/proxies', 'POST')?.json()).toMatchObject({
      username: null,
      password: null,
    });
  });

  it('FE-04, FE-07 & FE-08: restores trigger focus on Add Proxy modal Escape without autoFocus, renders deleted backup proxy fallback, and guards quick-import double-submit', async () => {
    const primaryWithDeletedBackup = createProxyItem({
      id: 30,
      name: 'edge-orphan-backup',
      fallback_mode: 'proxy',
      backup_proxy_id: 999,
    });
    let resolveQuickPost!: (res: Response) => void;
    const { router } = installFetchMock([
      {
        method: 'GET',
        path: '/api/v1/admin/proxies',
        handler: { proxies: [primaryWithDeletedBackup] },
      },
      {
        method: 'POST',
        path: '/api/v1/admin/proxies',
        handler: () => new Promise<Response>((r) => {
          resolveQuickPost = r;
        }),
      },
    ]);

    const { user } = renderWithProviders(<AdminKeysGroupsProxiesPage mode="proxies" />, {
      token: 'admin-token',
    });

    expect(await screen.findByText('edge-orphan-backup')).toBeInTheDocument();

    // 1. FE-04: Focus trigger button -> click to open modal -> textarea has NO autoFocus and receives focus -> switch tab and back -> Escape restores focus to trigger button
    const addBtn = screen.getByRole('button', { name: /添加代理/ });
    addBtn.focus();
    expect(document.activeElement).toBe(addBtn);

    fireEvent.click(addBtn);
    const dlg = await screen.findByRole('dialog', { name: '添加代理' });
    const textarea = within(dlg).getByLabelText('代理列表') as HTMLTextAreaElement;
    expect(textarea.hasAttribute('autofocus')).toBe(false);
    expect(document.activeElement).toBe(textarea);

    // Switching to standard tab then back to quick tab refocuses textarea via ref effect
    await user.click(within(dlg).getByRole('tab', { name: /标准添加/ }));
    await user.click(within(dlg).getByRole('tab', { name: /快捷添加/ }));
    const textareaAfterTab = within(dlg).getByLabelText('代理列表') as HTMLTextAreaElement;
    expect(document.activeElement).toBe(textareaAfterTab);

    // Pressing Home on quick tab or End on standard tab (no-op key nav) must NOT leave
    // keyboardTabSwitchRef stale so a subsequent pointer click to quick tab still focuses textarea
    const quickTabEl = within(dlg).getByRole('tab', { name: /快捷添加/ });
    const stdTabEl = within(dlg).getByRole('tab', { name: /标准添加/ });
    fireEvent.keyDown(quickTabEl, { key: 'Home' });
    expect(document.activeElement).toBe(quickTabEl);
    await user.click(stdTabEl);
    fireEvent.keyDown(stdTabEl, { key: 'End' });
    expect(document.activeElement).toBe(stdTabEl);
    await user.click(quickTabEl);
    expect(document.activeElement).toBe(within(dlg).getByLabelText('代理列表'));

    // Press Escape -> modal closes and focus is precisely restored to the trigger button
    fireEvent.keyDown(window, { key: 'Escape' });
    await waitFor(() => expect(screen.queryByRole('dialog', { name: '添加代理' })).not.toBeInTheDocument());
    expect(document.activeElement).toBe(addBtn);

    // 2. FE-08: Synchronous double-submit on handleQuickImportProxies fires only 1 POST
    fireEvent.click(addBtn);
    const dlg2 = await screen.findByRole('dialog', { name: '添加代理' });
    const ta2 = within(dlg2).getByLabelText('代理列表');
    fireEvent.change(ta2, { target: { value: 'socks5://jp.example.com:1080 #jp-once' } });
    const quickForm = ta2.closest('form')!;
    fireEvent.submit(quickForm);
    fireEvent.submit(quickForm);
    await waitFor(() => expect(resolveQuickPost).toBeDefined());
    expect(router.callsFor('/api/v1/admin/proxies', 'POST')).toHaveLength(1);
    await act(async () => {
      resolveQuickPost(
        new Response(JSON.stringify({ id: 31 }), {
          status: 200,
          headers: { 'content-type': 'application/json' },
        }),
      );
    });
    expect(await screen.findByText('已成功导入 1 个出口代理')).toBeInTheDocument();

    // 3. FE-07: Edit proxy with deleted backup_proxy_id=999 renders fallback <option>
    await user.click(screen.getByRole('button', { name: '编辑' }));
    const editDlg = await screen.findByRole('dialog', { name: '编辑出口代理' });
    const backupSelect = within(editDlg).getByLabelText('备用代理') as HTMLSelectElement;
    expect(backupSelect.value).toBe('999');
    expect(
      within(backupSelect).getByRole('option', { name: '#999（已停用或已删除）' }),
    ).toBeInTheDocument();
  });

  it('enforces sync ref dedup on probeSingleProxy/probeAllProxies and 429 circuit breaker on handleQuickImportProxies', async () => {
    let resolveProbe!: (res: Response) => void;
    const { router } = installFetchMock([
      {
        method: 'GET',
        path: '/api/v1/admin/proxies',
        handler: { proxies: [createProxyItem({ id: 51, name: 'sg-edge' })] },
      },
      {
        method: 'POST',
        path: '/api/v1/admin/proxies/51/probe',
        handler: () =>
          new Promise<Response>((r) => {
            resolveProbe = r;
          }),
      },
      {
        method: 'POST',
        path: '/api/v1/admin/proxies',
        handler: () =>
          apiErrorResponse(429, 'PROXY_CREATE_RATE_LIMITED', 'too many', {
            'Retry-After': '15',
          }),
      },
    ]);

    renderWithProviders(<AdminKeysGroupsProxiesPage mode="proxies" />, {
      token: 'admin-tok-proxies-dedup',
    });

    const probeBtn = await screen.findByRole('button', { name: '检测' });
    act(() => {
      probeBtn.click();
      probeBtn.click();
    });
    await waitFor(() => expect(resolveProbe).toBeDefined());
    expect(router.callsFor('/api/v1/admin/proxies/51/probe', 'POST')).toHaveLength(1);
    await act(async () => {
      resolveProbe(
        new Response(JSON.stringify({ last_quality_grade: 'A', last_latency_ms: 42 }), {
          status: 200,
          headers: { 'content-type': 'application/json' },
        }),
      );
    });
    expect(await screen.findByText(/等级 A · 42ms/)).toBeInTheDocument();

    // Sync ref dedup on probeAllProxies
    router.clearCalls();
    let resolveProbeAll!: (res: Response) => void;
    router.post('/api/v1/admin/proxies/51/probe', () =>
      new Promise<Response>((r) => {
        resolveProbeAll = r;
      }),
    );
    const probeAllBtn = screen.getByRole('button', { name: /检测全部 IP 画像/ });
    act(() => {
      probeAllBtn.click();
      probeAllBtn.click();
    });
    await waitFor(() => expect(resolveProbeAll).toBeDefined());
    expect(router.callsFor('/api/v1/admin/proxies/51/probe', 'POST')).toHaveLength(1);
    await act(async () => {
      resolveProbeAll(
        new Response(JSON.stringify({ last_quality_grade: 'A', last_latency_ms: 30 }), {
          status: 200,
          headers: { 'content-type': 'application/json' },
        }),
      );
    });
    expect(await screen.findByText('已完成 1 个代理的出口 IP 画像检测')).toBeInTheDocument();

    // Quick import 429 circuit breaker aborts remaining items and surfaces retryAfterSec hint
    fireEvent.click(screen.getByRole('button', { name: /添加代理/ }));
    const dlg = await screen.findByRole('dialog', { name: '添加代理' });
    const ta = within(dlg).getByLabelText('代理列表');
    fireEvent.change(ta, {
      target: {
        value: 'socks5://a.example.com:1080 #pa\nsocks5://b.example.com:1080 #pb',
      },
    });
    fireEvent.submit(ta.closest('form')!);
    expect(
      await screen.findByText('触发导入频率限制 (429)（约 15 秒后可重试），已暂停后续批量导入'),
    ).toBeInTheDocument();
    expect(router.callsFor('/api/v1/admin/proxies', 'POST')).toHaveLength(1);
  });

  it('displays proxy expiry column with tiered countdown badges, sorting, expiring filter, and create/edit expiry payloads', async () => {
    const now = Date.now();
    const proxies = [
      createProxyItem({
        id: 61,
        name: 'my-permanent',
        expires_at: null,
        expiry_warn_days: 7,
      }),
      createProxyItem({
        id: 62,
        name: 'my-normal-12d',
        expires_at: new Date(now + 12 * 86_400_000 + 37_456).toISOString(),
        expiry_warn_days: 7,
      }),
      createProxyItem({
        id: 63,
        name: 'my-warn-7d',
        expires_at: new Date(now + 7 * 86_400_000).toISOString(),
        expiry_warn_days: 7,
      }),
      createProxyItem({
        id: 64,
        name: 'my-urgent-3d',
        expires_at: new Date(now + 3 * 86_400_000).toISOString(),
        expiry_warn_days: 7,
      }),
      createProxyItem({
        id: 65,
        name: 'my-expired',
        expires_at: new Date(now - 2 * 86_400_000 - 1000).toISOString(),
        expiry_warn_days: 7,
      }),
    ];

    const { router } = installFetchMock([
      { method: 'GET', path: '/api/v1/admin/proxies', handler: { proxies } },
      { method: 'POST', path: '/api/v1/admin/proxies', handler: { id: 66 } },
      { method: 'PUT', path: '/api/v1/admin/proxies/62', handler: { ok: true } },
      { method: 'PUT', path: '/api/v1/admin/proxies/63', handler: { ok: true } },
    ]);

    const { user } = renderWithProviders(<AdminKeysGroupsProxiesPage mode="proxies" />, {
      token: 'admin-token',
    });

    expect(await screen.findByText('my-permanent')).toBeInTheDocument();
    const table = screen.getByRole('table', { name: '静态代理与出口 IP 列表' });
    expect(within(table).getByText('长期有效')).toBeInTheDocument();
    expect(within(table).getByText('剩余 13 天')).toBeInTheDocument();
    expect(within(table).getByText('7 天后到期')).toBeInTheDocument();
    expect(within(table).getByText('3 天后到期')).toBeInTheDocument();
    expect(within(table).getByText('已过期 2 天')).toBeInTheDocument();

    // Sort by expiry asc (earliest first, null last) -> desc (latest first, null last) -> none, verifying aria-sort
    const sortBtn = within(table).getByRole('button', { name: '有效期' });
    const expiryTh = sortBtn.closest('th')!;
    expect(expiryTh).toHaveAttribute('aria-sort', 'none');

    await user.click(sortBtn);
    expect(expiryTh).toHaveAttribute('aria-sort', 'ascending');
    const ascRows = within(table).getAllByRole('row').slice(1);
    expect(ascRows[0].textContent).toContain('my-expired');
    expect(ascRows[1].textContent).toContain('my-urgent-3d');
    expect(ascRows[ascRows.length - 1].textContent).toContain('my-permanent');

    await user.click(sortBtn);
    expect(expiryTh).toHaveAttribute('aria-sort', 'descending');
    const descRows = within(table).getAllByRole('row').slice(1);
    expect(descRows[0].textContent).toContain('my-normal-12d');
    expect(descRows[descRows.length - 1].textContent).toContain('my-permanent');

    await user.click(sortBtn);
    expect(expiryTh).toHaveAttribute('aria-sort', 'none');

    // Quick expiring pill switches filter to expiring (3 items: warn, urgent, expired)
    await user.click(screen.getByRole('button', { name: /3 个临期或已过期/ }));
    expect(screen.getByText('3 / 5 个代理')).toBeInTheDocument();
    expect(screen.queryByText('my-normal-12d')).not.toBeInTheDocument();
    expect(screen.queryByText('my-permanent')).not.toBeInTheDocument();

    // Reset filter to all and test creating proxy with expiry + custom warn days + out-of-range warnDays guard
    await user.selectOptions(screen.getByLabelText('按代理状态筛选'), 'all');
    await user.click(screen.getByRole('button', { name: /添加代理/ }));
    const createDlg = await screen.findByRole('dialog', { name: '添加代理' });

    // Quick import: out-of-range warnDays fails fast without POST, then valid +30天 + 14 succeeds
    const quickForm = within(createDlg).getByLabelText('代理列表').closest('form')!;
    fireEvent.change(within(createDlg).getByLabelText('代理列表'), {
      target: { value: 'http://q-exp.example.com:8080 #q-exp' },
    });
    const quickWarnInput = within(createDlg).getByLabelText(/提前预警天数/);
    fireEvent.change(quickWarnInput, { target: { value: '91' } });
    fireEvent.submit(quickForm);
    expect(await screen.findByText('到期预警天数需为 1 至 90 的整数')).toBeInTheDocument();
    expect(router.callsFor('/api/v1/admin/proxies', 'POST')).toHaveLength(0);

    await user.click(within(createDlg).getByRole('button', { name: '+30天' }));
    fireEvent.change(quickWarnInput, { target: { value: '14' } });
    fireEvent.submit(quickForm);
    expect(await screen.findByText('已成功导入 1 个出口代理')).toBeInTheDocument();
    const quickPost = router.lastCall('/api/v1/admin/proxies', 'POST')?.json() as Record<string, unknown>;
    expect(typeof quickPost.expires_at).toBe('string');
    expect(quickPost.expiry_warn_days).toBe(14);

    // Standard add: out-of-range warnDays fails fast without POST, then valid +90天 + 10 succeeds
    await user.click(screen.getByRole('button', { name: /添加代理/ }));
    const createDlg2 = await screen.findByRole('dialog', { name: '添加代理' });
    await user.click(within(createDlg2).getByRole('tab', { name: /标准添加/ }));
    const stdForm = within(createDlg2).getByLabelText('代理别名').closest('form')!;
    fireEvent.change(within(createDlg2).getByLabelText('代理别名'), { target: { value: 'std-exp-01' } });
    fireEvent.change(within(createDlg2).getByLabelText('公网 Host / IP'), { target: { value: 'std.example.com' } });
    fireEvent.change(within(createDlg2).getByLabelText(/提前预警天数/), { target: { value: '0' } });
    fireEvent.submit(stdForm);
    expect((await screen.findAllByText('到期预警天数需为 1 至 90 的整数')).length).toBeGreaterThanOrEqual(1);
    expect(router.callsFor('/api/v1/admin/proxies', 'POST')).toHaveLength(1);

    await user.click(within(createDlg2).getByRole('button', { name: '+90天' }));
    fireEvent.change(within(createDlg2).getByLabelText(/提前预警天数/), { target: { value: '10' } });
    fireEvent.submit(stdForm);
    expect(await screen.findByText('静态出口代理已添加')).toBeInTheDocument();
    const stdPost = router.lastCall('/api/v1/admin/proxies', 'POST')?.json() as Record<string, unknown>;
    expect(typeof stdPost.expires_at).toBe('string');
    expect(stdPost.expiry_warn_days).toBe(10);

    // Edit proxy with sub-minute seconds in expires_at without touching expiry: PUT omits expires_at & expiry_warn_days
    const normalRow = screen.getByText('my-normal-12d').closest('tr')!;
    await user.click(within(normalRow).getByRole('button', { name: '编辑' }));
    const editDlgKeep = await screen.findByRole('dialog', { name: '编辑出口代理' });
    const editFormKeep = editDlgKeep.querySelector('form')!;
    fireEvent.change(within(editDlgKeep).getByLabelText('代理名称'), { target: { value: 'my-normal-12d-renamed' } });
    fireEvent.change(within(editDlgKeep).getByLabelText(/到期提前预警天数/), { target: { value: '99' } });
    fireEvent.submit(editFormKeep);
    expect(router.callsFor('/api/v1/admin/proxies/62', 'PUT')).toHaveLength(0);
    fireEvent.change(within(editDlgKeep).getByLabelText(/到期提前预警天数/), { target: { value: '7' } });
    fireEvent.submit(editFormKeep);
    expect(await screen.findByText('已更新代理「my-normal-12d-renamed」')).toBeInTheDocument();
    const keepPut = router.lastCall('/api/v1/admin/proxies/62', 'PUT')?.json() as Record<string, unknown>;
    expect(keepPut).not.toHaveProperty('expires_at');
    expect(keepPut).not.toHaveProperty('expiry_warn_days');

    // Edit proxy: clear existing expiry -> sends expires_at: null & updated expiry_warn_days
    const warnRow = screen.getByText('my-warn-7d').closest('tr')!;
    await user.click(within(warnRow).getByRole('button', { name: '编辑' }));
    const editDlg = await screen.findByRole('dialog', { name: '编辑出口代理' });
    const editForm = editDlg.querySelector('form')!;
    await user.click(within(editDlg).getByRole('button', { name: '清空' }));
    fireEvent.change(within(editDlg).getByLabelText(/到期提前预警天数/), { target: { value: '15' } });
    fireEvent.submit(editForm);
    expect(await screen.findByText('已更新代理「my-warn-7d」')).toBeInTheDocument();
    expect(router.lastCall('/api/v1/admin/proxies/63', 'PUT')?.json()).toMatchObject({
      expires_at: null,
      expiry_warn_days: 15,
    });
  });
});
