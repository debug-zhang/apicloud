import { act, fireEvent, screen, waitFor, within } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { AdminAccountsPage, parseOAuthCallback } from '../../../pages/AdminAccountsPage';
import type { AccountItem, ErrorLogItem, GroupItem, ProxyItem } from '../../../types';
import {
  apiErrorResponse,
  createAccountItem,
  createErrorLogItem,
  createGroupItem,
  createProxyItem,
  installFetchMock,
  jsonResponse,
  renderWithProviders,
} from '../../../test/testUtils';

afterEach(() => {
  window.history.replaceState(null, '', '/');
});

function setupAdminAccountsMocks(options: {
  accounts?: AccountItem[];
  groups?: GroupItem[];
  proxies?: ProxyItem[];
  errors?: ErrorLogItem[];
  errorsTotal?: number;
} = {}) {
  const accounts = options.accounts ?? [createAccountItem()];
  const groups = options.groups ?? [
    createGroupItem({ id: 1, name: 'Default Pool' }),
    createGroupItem({ id: 2, name: 'VIP Pool' }),
  ];
  const proxies = options.proxies ?? [
    createProxyItem({ id: 20, name: 'jp-edge-01' }),
    createProxyItem({ id: 21, name: 'sg-edge-02' }),
  ];
  const errors = options.errors ?? [];
  const errorsTotal = options.errorsTotal ?? errors.length;

  const { router, mockFetch } = installFetchMock([
    { method: 'GET', path: '/api/v1/admin/accounts', handler: { accounts } },
    { method: 'GET', path: '/api/v1/admin/groups', handler: { groups } },
    { method: 'GET', path: '/api/v1/admin/proxies', handler: { proxies } },
    { method: 'GET', path: '/api/v1/admin/errors', handler: { items: errors, total: errorsTotal } },
  ]);

  return { router, mockFetch, accounts, groups, proxies };
}

describe('parseOAuthCallback (unit)', () => {
  it('handles empty input, full callback URLs, scheme-less localhost, and query-only strings', () => {
    expect(parseOAuthCallback('   ')).toEqual({ code: '', error: null, stateMismatch: false });
    expect(
      parseOAuthCallback('HTTP://localhost:1455/auth/callback?code=auth_123&state=st_1', 'st_1'),
    ).toEqual({ code: 'auth_123', error: null, stateMismatch: false });
    expect(parseOAuthCallback('localhost:1455/auth/callback?code=auth_local')).toEqual({
      code: 'auth_local',
      error: null,
      stateMismatch: false,
    });
    expect(parseOAuthCallback('?code=query_only_code&state=st_2', 'st_2')).toEqual({
      code: 'query_only_code',
      error: null,
      stateMismatch: false,
    });
    expect(parseOAuthCallback('code=bare_query_code')).toEqual({
      code: 'bare_query_code',
      error: null,
      stateMismatch: false,
    });
  });

  it('detects OAuth error callbacks, state mismatch, missing code, malformed URLs, and raw codes with spaces', () => {
    expect(
      parseOAuthCallback('http://localhost:1455/auth/callback?error=access_denied&error_description=User+denied'),
    ).toEqual({
      code: '',
      error: 'access_denied: User denied',
      stateMismatch: false,
    });
    expect(parseOAuthCallback('http://localhost:1455/auth/callback?error=server_error')).toEqual({
      code: '',
      error: 'server_error',
      stateMismatch: false,
    });
    expect(
      parseOAuthCallback('http://localhost:1455/auth/callback?code=abc&state=wrong', 'expected'),
    ).toEqual({
      code: '',
      error: '回调链接中的 state 与当前授权会话不匹配，请使用本次生成的链接重试',
      stateMismatch: true,
    });
    expect(parseOAuthCallback('http://localhost:1455/auth/callback?state=st_1', 'st_1')).toEqual({
      code: '',
      error: '回调链接中未包含有效的 code 参数',
      stateMismatch: false,
    });
    expect(parseOAuthCallback('http://[::1/auth/callback?code=bad')).toEqual({
      code: '',
      error: '无法解析回调链接格式，请粘贴完整回调 URL 或纯 code 值',
      stateMismatch: false,
    });
    expect(parseOAuthCallback('raw code with space')).toEqual({
      code: '',
      error: '授权码不能包含空白字符，请检查粘贴内容',
      stateMismatch: false,
    });
    expect(parseOAuthCallback('pure_oauth_code_999')).toEqual({
      code: 'pure_oauth_code_999',
      error: null,
      stateMismatch: false,
    });
  });
});

describe('AdminAccountsPage', () => {
  afterEach(() => {
    vi.useRealTimers();
    vi.unstubAllGlobals();
  });

  it('renders error state (Error and non-Error) and recovers on retry', async () => {
    let calls = 0;
    const mockFetch = vi.fn(async (input: RequestInfo | URL) => {
      const url = typeof input === 'string' ? input : input.toString();
      if (url.includes('/api/v1/admin/accounts')) {
        calls += 1;
        if (calls === 1) {
          return apiErrorResponse(500, 'DB_ERR', '账号池查询失败');
        }
        if (calls === 2) {
          throw 'non-error-throw';
        }
        return new Response(JSON.stringify({ accounts: [] }), {
          status: 200,
          headers: { 'content-type': 'application/json' },
        });
      }
      return new Response(JSON.stringify({ groups: [], proxies: [] }), {
        status: 200,
        headers: { 'content-type': 'application/json' },
      });
    });
    vi.stubGlobal('fetch', mockFetch);

    const { user } = renderWithProviders(<AdminAccountsPage />, { token: 'admin-token' });

    expect(await screen.findByText(/加载 OpenAI 账号池失败：账号池查询失败/)).toBeInTheDocument();

    await user.click(screen.getByRole('button', { name: '重试' }));
    expect(await screen.findByText(/加载 OpenAI 账号池失败：请重试/)).toBeInTheDocument();

    await user.click(screen.getByRole('button', { name: '重试' }));
    expect(await screen.findByText('账号池暂无 OpenAI OAuth 账号')).toBeInTheDocument();
  });

  it('renders empty state and launches OAuth modal from EmptyState action button', async () => {
    const { router } = setupAdminAccountsMocks({ accounts: [], groups: [], proxies: [] });
    router.post('/api/v1/admin/openai/oauth/url', {
      auth_url: 'https://auth.openai.com/oauth/authorize?state=st_empty',
      state: 'st_empty',
    });

    const { user } = renderWithProviders(<AdminAccountsPage />, { token: 'admin-token' });

    expect(await screen.findByText('账号池暂无 OpenAI OAuth 账号')).toBeInTheDocument();
    // Refresh all button disabled when 0 refreshable accounts
    expect(screen.getByRole('button', { name: '刷新全部配额' })).toBeDisabled();

    const emptyCard = screen.getByText('账号池暂无 OpenAI OAuth 账号').closest('div')!;
    await user.click(within(emptyCard).getByRole('button', { name: /OAuth PKCE 授权接入/ }));

    expect(await screen.findByRole('dialog', { name: 'OpenAI OAuth PKCE 授权接入' })).toBeInTheDocument();
    expect(screen.getByText('暂未创建路由池')).toBeInTheDocument();
  });

  it('filters accounts by search, status (all 6 variants), group, clears filters, and renders all row metadata', async () => {
    const accounts: AccountItem[] = [
      createAccountItem({
        id: 1,
        name: 'acct-active',
        email: 'active@openai.example',
        auth_type: 'oauth',
        plan_type: 'plus',
        runtime_status: 'active',
        status: 'active',
        schedulable: true,
        effective_fingerprint_mode: 'session',
        auto_pause_5h_threshold: 80,
        auto_pause_7d_threshold: 0,
        effective_pause_5h_threshold: 80,
        effective_pause_7d_threshold: 0,
        usage_5h_percent: 33.4,
        usage_7d_percent: 61.9,
        concurrency: 10,
        effective_concurrency: 4,
        rate_multiplier: '1.5',
        group_ids: [1, 999],
        proxy_id: 20,
        proxy_name: 'jp-edge-01',
        expires_at: '2026-12-30T00:00:00Z',
        health_metrics: {
          rpm_1m: 15,
          ttft_ms: 350,
          error_rate: 0.3,
          samples: 20,
          overload_count: 3,
          overload_streak: 1,
          effective_concurrency: 4,
        },
      }),
      createAccountItem({
        id: 2,
        name: 'acct-quota-paused',
        email: null,
        auth_type: 'codex_pat',
        plan_type: null,
        runtime_status: 'quota_paused',
        runtime_reason: '7d quota reached 95%',
        effective_fingerprint_mode: 'off',
        auto_pause_5h_threshold: null,
        auto_pause_7d_threshold: null,
        effective_pause_5h_threshold: 0,
        effective_pause_7d_threshold: 95,
        usage_5h_percent: null,
        usage_7d_percent: null,
        group_ids: [2],
        proxy_id: null,
        proxy_name: null,
        health_metrics: {
          rpm_1m: 0,
          ttft_ms: 0,
          error_rate: 0,
          samples: 0,
          overload_count: 0,
          overload_streak: 0,
          effective_concurrency: 10,
        },
      }),
      createAccountItem({
        id: 3,
        name: 'acct-cooling',
        auth_type: 'setup_token',
        effective_fingerprint_mode: 'off',
        runtime_status: 'rate_limited',
        rate_limit_reset_at: new Date(Date.now() + 10 * 60_000).toISOString(),
        group_ids: [1],
      }),
      createAccountItem({
        id: 4,
        name: 'acct-error',
        auth_type: 'apikey',
        effective_fingerprint_mode: 'off',
        runtime_status: 'error',
        runtime_reason: null,
        error_message: 'HTTP 401 unauthorized key',
        group_ids: [2],
        health_metrics: {
          rpm_1m: 5,
          ttft_ms: 200,
          error_rate: 0.05,
          samples: 10,
          overload_count: 0,
          overload_streak: 0,
          effective_concurrency: 10,
        },
      }),
      createAccountItem({
        id: 5,
        name: 'acct-disabled',
        auth_type: 'oauth',
        effective_fingerprint_mode: 'off',
        runtime_status: 'disabled',
        status: 'disabled',
        schedulable: false,
        group_ids: [1],
      }),
    ];

    setupAdminAccountsMocks({ accounts });

    const { user } = renderWithProviders(<AdminAccountsPage />, { token: 'admin-token' });

    expect(await screen.findByText('acct-active')).toBeInTheDocument();
    expect(screen.getByText('5 / 5 个账号')).toBeInTheDocument();

    // Verify rich metadata rendering on rows
    expect(screen.getByText('FP:session')).toBeInTheDocument();
    expect(screen.getByText('软降载→4')).toBeInTheDocument();
    expect(screen.getByText('报错 30%')).toBeInTheDocument();
    expect(screen.getByText('503×3')).toBeInTheDocument();
    expect(screen.getByText('倍率 1.5x')).toBeInTheDocument();
    expect(screen.getByText('仅 OAuth 生效')).toBeInTheDocument();
    expect(screen.getByText('7d quota reached 95%')).toBeInTheDocument();
    expect(screen.getByText('HTTP 401 unauthorized key')).toBeInTheDocument();
    expect(screen.getByText(/限流恢复：/)).toBeInTheDocument();
    expect(screen.queryByText(/Token 过期：/)).not.toBeInTheDocument();
    expect(screen.getByText(/订阅至|订阅已到期/)).toBeInTheDocument();
    expect(screen.getByText('33%')).toBeInTheDocument();
    expect(screen.getByText('62%')).toBeInTheDocument();

    const statusSelect = screen.getByLabelText('按状态筛选');
    const groupSelect = screen.getByLabelText('按路由分组筛选');
    const searchInput = screen.getByPlaceholderText(/搜索账号名称/);

    // Status filter: active
    await user.selectOptions(statusSelect, 'active');
    expect(screen.getByText('1 / 5 个账号')).toBeInTheDocument();
    expect(screen.getByText('acct-active')).toBeInTheDocument();
    expect(screen.getByRole('button', { name: '刷新筛选配额 (1)' })).toBeInTheDocument();

    // Status filter: quota_paused
    await user.selectOptions(statusSelect, 'quota_paused');
    expect(screen.getByText('acct-quota-paused')).toBeInTheDocument();

    // Status filter: cooling
    await user.selectOptions(statusSelect, 'cooling');
    expect(screen.getByText('acct-cooling')).toBeInTheDocument();

    // Status filter: error
    await user.selectOptions(statusSelect, 'error');
    expect(screen.getByText('acct-error')).toBeInTheDocument();

    // Status filter: disabled
    await user.selectOptions(statusSelect, 'disabled');
    expect(screen.getByText('acct-disabled')).toBeInTheDocument();

    // Reset filter button
    await user.click(screen.getByRole('button', { name: '重置筛选' }));
    expect(screen.getByText('5 / 5 个账号')).toBeInTheDocument();

    // Group filter
    await user.selectOptions(groupSelect, '2');
    expect(screen.getByText('2 / 5 个账号')).toBeInTheDocument();

    // Search filter + empty match + clear button in EmptyState
    await user.type(searchInput, 'no-such-account');
    expect(screen.getByText('未找到匹配的账号')).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: '清空筛选条件' }));
    expect(screen.getByText('5 / 5 个账号')).toBeInTheDocument();

    // Search by error message and clear via inline X button
    await user.type(searchInput, 'unauthorized');
    expect(screen.getByText('1 / 5 个账号')).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: '清空搜索' }));
    expect(screen.getByText('5 / 5 个账号')).toBeInTheDocument();

    // Defensive fallback in matchesStatusFilter (L140): unexpected empty/unknown filter value falls back to showing all
    fireEvent.change(statusSelect, { target: { value: '' } });
    expect(screen.getByText('5 / 5 个账号')).toBeInTheDocument();

    // Filter to apikey-only account (acct-error): refreshableCount===0 disables batch refresh button
    await user.selectOptions(statusSelect, 'error');
    const refreshFilteredBtn = screen.getByRole('button', {
      name: '刷新筛选配额 (0)',
    }) as HTMLButtonElement;
    expect(refreshFilteredBtn).toBeDisabled();
  });

  it('handles inline Codex-only toggle, proxy change lock confirmation, reset-status variants, and deletion', async () => {
    const acc = createAccountItem({
      id: 101,
      name: 'prod-oauth-1',
      auth_type: 'oauth',
      codex_cli_only: false,
      proxy_id: 20,
    });
    const { router } = setupAdminAccountsMocks({ accounts: [acc] });

    // 1. Toggle codex_cli_only fail then succeed (LIFO router: persistent route first, once override last)
    router.put('/api/v1/admin/accounts/101', { ok: true });
    router.once('PUT', '/api/v1/admin/accounts/101', apiErrorResponse(500, 'ERR', '开关保存失败'));

    const { user } = renderWithProviders(<AdminAccountsPage />, { token: 'admin-token' });
    expect(await screen.findByText('prod-oauth-1')).toBeInTheDocument();

    const codexSwitch = screen.getByRole('switch', { name: '仅允许 Codex 官方客户端 (prod-oauth-1)' });
    await user.click(codexSwitch);
    expect(await screen.findByText('开关保存失败')).toBeInTheDocument();

    await user.click(codexSwitch);
    expect(await screen.findByText(/已开启「仅允许 Codex 官方客户端」/)).toBeInTheDocument();
    expect(router.lastCall('/api/v1/admin/accounts/101', 'PUT')?.json()).toEqual({
      codex_cli_only: true,
    });

    // 2. Proxy防呆锁: selecting same proxy does nothing; changing triggers ConfirmDialog
    const proxySelect = screen.getByLabelText('账号 prod-oauth-1 出口代理');
    fireEvent.change(proxySelect, { target: { value: '20' } });
    expect(screen.queryByText('安全确认：变更出口代理')).not.toBeInTheDocument();

    await user.selectOptions(proxySelect, '21');
    expect(await screen.findByText('安全确认：变更出口代理')).toBeInTheDocument();
    // Cancel once
    await user.click(screen.getByRole('button', { name: '取消' }));
    expect(screen.queryByText('安全确认：变更出口代理')).not.toBeInTheDocument();

    // Change to direct ('') and confirm
    await user.selectOptions(proxySelect, '');
    expect(await screen.findByText('安全确认：变更出口代理')).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: '确认变更' }));
    expect(await screen.findByText('已更新账号「prod-oauth-1」的出口代理')).toBeInTheDocument();
    expect(router.lastCall('/api/v1/admin/accounts/101', 'PUT')?.json()).toEqual({
      proxy_id: null,
      confirm_proxy_change: true,
    });

    // 3. Reset status: normal reset, quota_paused info toast, and error toast
    router.once('POST', '/api/v1/admin/accounts/101/reset-status', { reset: true, quota_paused: false });
    await user.click(screen.getByRole('button', { name: '重置账号 prod-oauth-1 状态' }));
    expect(await screen.findByText('重置账号运行状态')).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: '确认重置' }));
    expect(await screen.findByText('已重置账号「prod-oauth-1」运行状态')).toBeInTheDocument();

    router.once('POST', '/api/v1/admin/accounts/101/reset-status', { reset: true, quota_paused: true });
    await user.click(screen.getByRole('button', { name: '重置账号 prod-oauth-1 状态' }));
    await user.click(screen.getByRole('button', { name: '确认重置' }));
    expect(
      await screen.findByText(/该账号当前仍处于配额自动暂停，待窗口重置后自动恢复/),
    ).toBeInTheDocument();

    router.once(
      'POST',
      '/api/v1/admin/accounts/101/reset-status',
      apiErrorResponse(400, 'ACCOUNT_MANUALLY_DISABLED', '手动停用'),
    );
    await user.click(screen.getByRole('button', { name: '重置账号 prod-oauth-1 状态' }));
    await user.click(screen.getByRole('button', { name: '确认重置' }));
    expect(
      await screen.findByText('账号处于手动停用状态，请在编辑弹窗中显式启用'),
    ).toBeInTheDocument();
    // Dismiss dialog after error
    await user.click(screen.getByRole('button', { name: '取消' }));

    // 4. Delete account confirmation
    router.delete('/api/v1/admin/accounts/101', { deleted: true });
    await user.click(screen.getByRole('button', { name: '删除账号 prod-oauth-1' }));
    expect(await screen.findByText('删除 OpenAI 账号')).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: '确认删除' }));
    expect(await screen.findByText('已删除账号「prod-oauth-1」')).toBeInTheDocument();
    expect(router.callsFor('/api/v1/admin/accounts/101', 'DELETE')).toHaveLength(1);
  });

  it('handles single quota refresh, batch quota refresh (all ok, partial fail, and abort)', async () => {
    const accounts = [
      createAccountItem({ id: 10, name: 'oa-1', auth_type: 'oauth' }),
      createAccountItem({ id: 11, name: 'oa-2', auth_type: 'codex_pat' }),
      createAccountItem({ id: 12, name: 'ak-3', auth_type: 'apikey' }),
    ];
    const { router } = setupAdminAccountsMocks({ accounts });

    // Single refresh success + failure (LIFO: register second once first, first once last)
    router.once(
      'POST',
      '/api/v1/admin/accounts/10/quota/refresh',
      apiErrorResponse(429, 'QUOTA_REFRESH_RATE_LIMITED', 'rate limited'),
    );
    router.once('POST', '/api/v1/admin/accounts/10/quota/refresh', { ok: true });

    const { user } = renderWithProviders(<AdminAccountsPage />, { token: 'admin-token' });
    expect(await screen.findByText('oa-1')).toBeInTheDocument();

    // apikey account has no refresh button
    expect(screen.queryByRole('button', { name: '刷新账号 ak-3 配额' })).not.toBeInTheDocument();

    await user.click(screen.getByRole('button', { name: '刷新账号 oa-1 配额' }));
    expect(await screen.findByText('已刷新账号「oa-1」配额快照')).toBeInTheDocument();

    await user.click(screen.getByRole('button', { name: '刷新账号 oa-1 配额' }));
    expect(await screen.findByText('配额刷新过于频繁，请稍后再试')).toBeInTheDocument();

    // Batch refresh: all succeed
    router.post(/^\/api\/v1\/admin\/accounts\/\d+\/quota\/refresh$/, { ok: true });
    await user.click(screen.getByRole('button', { name: '刷新全部配额' }));
    expect(await screen.findByText('已刷新 2 个账号的配额快照')).toBeInTheDocument();

    // Batch refresh: 1 ok, 1 fail
    router.post('/api/v1/admin/accounts/10/quota/refresh', { ok: true });
    router.post(
      '/api/v1/admin/accounts/11/quota/refresh',
      apiErrorResponse(502, 'UPSTREAM_ERR', 'upstream fail'),
    );
    await user.click(screen.getByRole('button', { name: '刷新全部配额' }));
    expect(await screen.findByText('配额刷新完成：成功 1 个，失败 1 个')).toBeInTheDocument();

    // Batch refresh: abort mid-flight via "停止刷新"
    router.post(/^\/api\/v1\/admin\/accounts\/\d+\/quota\/refresh$/, { delayMs: 250, body: { ok: true } });
    await user.click(screen.getByRole('button', { name: '刷新全部配额' }));
    const stopBtn = await screen.findByRole('button', { name: /停止刷新/ });
    await user.click(stopBtn);
    await waitFor(() => {
      expect(screen.getByRole('button', { name: '刷新全部配额' })).toBeInTheDocument();
    });
  });

  it('completes OAuth PKCE modal: generate/regenerate, copy ok/fail, invalid URLs, 1..=500 concurrency validation, and exchange', async () => {
    const { router } = setupAdminAccountsMocks();

    // LIFO router order: persistent safe URL first, then malformed URL once, then insecure once, then error once on top
    router.post('/api/v1/admin/openai/oauth/url', {
      auth_url: 'https://auth.openai.com/oauth/authorize?state=st_safe_1',
      state: 'st_safe_1',
    });
    router.once('POST', '/api/v1/admin/openai/oauth/url', {
      auth_url: 'not-a-valid-url',
      state: 'st_malformed',
    });
    router.once('POST', '/api/v1/admin/openai/oauth/url', {
      auth_url: 'http://insecure.example/oauth',
      state: 'st_insecure',
    });
    router.once(
      'POST',
      '/api/v1/admin/openai/oauth/url',
      apiErrorResponse(500, 'OAUTH_INIT_FAIL', '生成授权地址失败'),
    );

    const { user } = renderWithProviders(<AdminAccountsPage />, { token: 'admin-token' });
    expect(await screen.findByText('openai-oauth-01')).toBeInTheDocument();

    // Error toast on startOAuth failure
    await user.click(screen.getByRole('button', { name: /OAuth PKCE 授权接入/ }));
    expect(await screen.findByText('生成授权地址失败')).toBeInTheDocument();

    // Open with non-https URL -> no external "打开" link
    await user.click(screen.getByRole('button', { name: /OAuth PKCE 授权接入/ }));
    const dialog = await screen.findByRole('dialog', { name: 'OpenAI OAuth PKCE 授权接入' });
    expect(within(dialog).queryByRole('link', { name: /打开/ })).not.toBeInTheDocument();

    // Regenerate -> malformed URL (hits isSafeHttpsUrl catch branch -> still no "打开" link)
    await user.click(within(dialog).getByRole('button', { name: /重新生成/ }));
    await waitFor(() => {
      expect((within(dialog).getByLabelText('OAuth 授权链接') as HTMLInputElement).value).toBe(
        'not-a-valid-url',
      );
    });
    expect(within(dialog).queryByRole('link', { name: /打开/ })).not.toBeInTheDocument();

    // Regenerate -> safe https URL -> "打开" link appears
    await user.click(within(dialog).getByRole('button', { name: /重新生成/ }));
    await waitFor(() => {
      expect(within(dialog).getByRole('link', { name: /打开/ })).toHaveAttribute(
        'href',
        'https://auth.openai.com/oauth/authorize?state=st_safe_1',
      );
    });

    // Focus readonly URL input selects text
    const urlInput = within(dialog).getByLabelText('OAuth 授权链接') as HTMLInputElement;
    const selectSpy = vi.spyOn(urlInput, 'select');
    fireEvent.focus(urlInput);
    expect(selectSpy).toHaveBeenCalled();

    // Copy link success
    await user.click(within(dialog).getByRole('button', { name: /复制链接/ }));
    expect(await screen.findByText('已复制授权链接，可直接分享给账号持有人')).toBeInTheDocument();
    expect(within(dialog).getByRole('button', { name: /已复制/ })).toBeInTheDocument();

    // Copy link failure (clipboard rejects + execCommand fails)
    vi.spyOn(navigator.clipboard, 'writeText').mockRejectedValueOnce(new Error('denied'));
    const origExec = document.execCommand;
    document.execCommand = vi.fn(() => false);
    try {
      await user.click(within(dialog).getByRole('button', { name: /已复制|复制链接/ }));
      expect(await screen.findByText('复制失败，请手动选中链接复制')).toBeInTheDocument();
    } finally {
      document.execCommand = origExec;
    }

    // Paste error callback -> alert shown & submit disabled
    const codeArea = within(dialog).getByLabelText(/授权回调链接或 Code/);
    await user.type(codeArea, 'http://localhost:1455/auth/callback?error=access_denied');
    expect(within(dialog).getByRole('alert')).toHaveTextContent('回调无效：access_denied');
    expect(within(dialog).getByRole('button', { name: '完成授权并接入' })).toBeDisabled();

    // Force form submit while callback is invalid to hit completeOAuth validation guard
    const form = dialog.querySelector('form')!;
    fireEvent.submit(form);
    expect(await screen.findByText('access_denied')).toBeInTheDocument();

    // Paste valid callback URL with matching state
    await user.clear(codeArea);
    await user.type(
      codeArea,
      'http://localhost:1455/auth/callback?code=valid_code_123456&state=st_safe_1',
    );
    expect(within(dialog).getByText(/已识别授权码：valid_code_1…/)).toBeInTheDocument();

    const nameInput = within(dialog).getByLabelText('账号别名');
    const prioInput = within(dialog).getByLabelText('优先级（1 最高）');
    const concInput = within(dialog).getByLabelText('并发上限（1–500）');
    const groupSelect = within(dialog).getByLabelText('绑定路由池');
    const proxySelect = within(dialog).getByLabelText('绑定出口代理');

    await user.type(nameInput, 'team-oauth-new');
    await user.selectOptions(groupSelect, '2');
    await user.selectOptions(proxySelect, '21');

    // Invalid priority (101)
    fireEvent.change(prioInput, { target: { value: '101' } });
    fireEvent.submit(form);
    expect(await screen.findByText('优先级需为 1 至 100 之间的整数')).toBeInTheDocument();
    fireEvent.change(prioInput, { target: { value: '3' } });

    // Invalid concurrency (501 & 0) - regression check for 1..=500
    fireEvent.change(concInput, { target: { value: '501' } });
    fireEvent.submit(form);
    expect(await screen.findByText('并发上限需为 1 至 500 之间的整数')).toBeInTheDocument();

    fireEvent.change(concInput, { target: { value: '0' } });
    fireEvent.submit(form);
    expect(
      (await screen.findAllByText('并发上限需为 1 至 500 之间的整数')).length,
    ).toBeGreaterThanOrEqual(2);
    expect(router.callsFor('/api/v1/admin/openai/oauth/exchange', 'POST')).toHaveLength(0);

    fireEvent.change(concInput, { target: { value: '500' } });

    // Exchange failure first, then success (LIFO)
    router.post('/api/v1/admin/openai/oauth/exchange', { id: 999 });
    router.once(
      'POST',
      '/api/v1/admin/openai/oauth/exchange',
      apiErrorResponse(400, 'INVALID_OAUTH_STATE', 'expired'),
    );
    fireEvent.submit(form);
    expect(
      await screen.findByText('OAuth 授权状态已过期或无效，请重新生成授权链接'),
    ).toBeInTheDocument();

    // Exchange success
    fireEvent.submit(form);
    expect(await screen.findByText('OpenAI OAuth 账号授权接入成功')).toBeInTheDocument();
    expect(router.lastCall('/api/v1/admin/openai/oauth/exchange', 'POST')?.json()).toEqual({
      name: 'team-oauth-new',
      state: 'st_safe_1',
      code: 'valid_code_123456',
      proxy_id: 21,
      priority: 3,
      concurrency: 500,
      group_ids: [2],
    });
    expect(screen.queryByRole('dialog', { name: 'OpenAI OAuth PKCE 授权接入' })).not.toBeInTheDocument();
  });

  it('edits OAuth and API-key accounts with full validation (name, priority, concurrency 1..=500, multiplier, thresholds, fingerprint, groups, onGoSettings)', async () => {
    const oauthAcc = createAccountItem({
      id: 201,
      name: 'edit-oauth',
      auth_type: 'oauth',
      status: 'active',
      schedulable: true,
      codex_cli_only: false,
      priority: 5,
      concurrency: 10,
      rate_multiplier: 'bad-nan',
      group_ids: [1],
      auto_pause_5h_threshold: 75,
      auto_pause_7d_threshold: 90,
      codex_fingerprint_mode: 'device',
    });
    const apiKeyAcc = createAccountItem({
      id: 202,
      name: 'edit-apikey',
      auth_type: 'apikey',
      status: 'disabled',
      schedulable: false,
      priority: 1,
      concurrency: 5,
      rate_multiplier: '1.2',
      group_ids: [],
      auto_pause_5h_threshold: null,
      auto_pause_7d_threshold: null,
      codex_fingerprint_mode: null,
    });
    const { router } = setupAdminAccountsMocks({ accounts: [oauthAcc, apiKeyAcc] });
    router.put('/api/v1/admin/accounts/201', { ok: true });
    router.put('/api/v1/admin/accounts/202', { ok: true });

    const onGoSettings = vi.fn();
    const { user } = renderWithProviders(<AdminAccountsPage onGoSettings={onGoSettings} />, {
      token: 'admin-token',
    });
    expect(await screen.findByText('edit-oauth')).toBeInTheDocument();

    // Open edit modal for OAuth account
    await user.click(screen.getByRole('button', { name: '编辑账号 edit-oauth' }));
    const dialog = await screen.findByRole('dialog', { name: '编辑 OpenAI 账号' });
    const form = dialog.querySelector('form')!;

    // NaN rate_multiplier falls back to '1'
    const multInput = within(dialog).getByLabelText('计费倍率') as HTMLInputElement;
    expect(multInput.value).toBe('1');

    // Validation: empty name
    const nameInput = within(dialog).getByLabelText('账号名称');
    fireEvent.change(nameInput, { target: { value: '   ' } });
    fireEvent.submit(form);
    expect(await screen.findByText('账号名称不能为空')).toBeInTheDocument();
    fireEvent.change(nameInput, { target: { value: 'edit-oauth-updated' } });

    // Validation: priority out of 1..100
    const prioInput = within(dialog).getByLabelText('优先级（1 最高）');
    fireEvent.change(prioInput, { target: { value: '0' } });
    fireEvent.submit(form);
    expect(await screen.findByText('优先级需为 1 至 100 之间的整数')).toBeInTheDocument();
    fireEvent.change(prioInput, { target: { value: '8' } });

    // Validation: concurrency out of 1..500
    const concInput = within(dialog).getByLabelText('并发上限（1–500）');
    fireEvent.change(concInput, { target: { value: '501' } });
    fireEvent.submit(form);
    expect(await screen.findByText('并发上限需为 1 至 500 之间的整数')).toBeInTheDocument();
    fireEvent.change(concInput, { target: { value: '250' } });

    // Validation: rate multiplier out of 0.0001..1000
    fireEvent.change(multInput, { target: { value: '0.00001' } });
    fireEvent.submit(form);
    expect(await screen.findByText('计费倍率需在 0.0001 至 1000 之间')).toBeInTheDocument();
    fireEvent.change(multInput, { target: { value: '1.25' } });

    // Validation: 5h & 7d pause threshold bounds (0..100)
    const p5hInput = within(dialog).getByLabelText(/5h 窗口暂停线/);
    const p7dInput = within(dialog).getByLabelText(/7d 窗口暂停线/);
    fireEvent.change(p5hInput, { target: { value: '105' } });
    fireEvent.submit(form);
    expect(await screen.findByText(/5h 配额暂停阈值需在 0–100 之间/)).toBeInTheDocument();
    fireEvent.change(p5hInput, { target: { value: '70' } });

    fireEvent.change(p7dInput, { target: { value: '-1' } });
    fireEvent.submit(form);
    expect(await screen.findByText(/7d 配额暂停阈值需在 0–100 之间/)).toBeInTheDocument();

    // Reset thresholds to inherit global default
    await user.click(within(dialog).getByRole('button', { name: '恢复继承全局默认' }));
    expect((p5hInput as HTMLInputElement).value).toBe('');
    expect((p7dInput as HTMLInputElement).value).toBe('');

    // Toggle status, fingerprint, groups, and switches
    await user.selectOptions(within(dialog).getByLabelText('账号状态'), 'disabled');
    await user.selectOptions(within(dialog).getByLabelText(/设备指纹收敛策略/), 'full');
    await user.click(within(dialog).getByRole('button', { name: 'VIP Pool' }));
    await user.click(within(dialog).getByRole('button', { name: 'Default Pool' }));
    await user.click(within(dialog).getByRole('switch', { name: '允许参与调度' }));
    await user.click(within(dialog).getByRole('switch', { name: '仅允许 Codex 官方客户端' }));

    // API failure toast first
    router.once(
      'PUT',
      '/api/v1/admin/accounts/201',
      apiErrorResponse(409, 'ACCOUNT_ALREADY_EXISTS', 'exists'),
    );
    fireEvent.submit(form);
    expect(await screen.findByText('同名账号已存在')).toBeInTheDocument();

    // Save success
    fireEvent.submit(form);
    expect(await screen.findByText('已保存账号「edit-oauth-updated」配置')).toBeInTheDocument();
    expect(router.lastCall('/api/v1/admin/accounts/201', 'PUT')?.json()).toEqual({
      name: 'edit-oauth-updated',
      status: 'disabled',
      schedulable: false,
      priority: 8,
      concurrency: 250,
      rate_multiplier: '1.25',
      group_ids: [2],
      auto_pause_5h_threshold: null,
      auto_pause_7d_threshold: null,
      codex_fingerprint_mode: 'full',
      codex_cli_only: true,
    });

    // Open again and click "系统设置" link -> calls onGoSettings and closes modal
    await user.click(screen.getByRole('button', { name: '编辑账号 edit-oauth' }));
    const dialog2 = await screen.findByRole('dialog', { name: '编辑 OpenAI 账号' });
    await user.click(within(dialog2).getByRole('button', { name: '系统设置' }));
    expect(onGoSettings).toHaveBeenCalledTimes(1);
    expect(screen.queryByRole('dialog', { name: '编辑 OpenAI 账号' })).not.toBeInTheDocument();

    // Edit API-key account: hides fingerprint and codex_cli_only, payload omits codex_cli_only
    await user.click(screen.getByRole('button', { name: '编辑账号 edit-apikey' }));
    const apiDialog = await screen.findByRole('dialog', { name: '编辑 OpenAI 账号' });
    expect(within(apiDialog).queryByLabelText(/设备指纹收敛策略/)).not.toBeInTheDocument();
    expect(
      within(apiDialog).queryByRole('switch', { name: '仅允许 Codex 官方客户端' }),
    ).not.toBeInTheDocument();

    fireEvent.submit(apiDialog.querySelector('form')!);
    expect(await screen.findByText('已保存账号「edit-apikey」配置')).toBeInTheDocument();
    const apiKeyPayload = router.lastCall('/api/v1/admin/accounts/202', 'PUT')?.json() as Record<
      string,
      unknown
    >;
    expect('codex_cli_only' in apiKeyPayload).toBe(false);
    expect(apiKeyPayload.codex_fingerprint_mode).toBeNull();
  });

  it('renders plain text settings hint when onGoSettings is omitted and shows empty groups notice', async () => {
    setupAdminAccountsMocks({ groups: [] });
    const { user } = renderWithProviders(<AdminAccountsPage />, { token: 'admin-token' });

    expect(await screen.findByText('openai-oauth-01')).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: '编辑账号 openai-oauth-01' }));
    const dialog = await screen.findByRole('dialog', { name: '编辑 OpenAI 账号' });
    expect(within(dialog).getByText('暂无路由分组')).toBeInTheDocument();
    expect(within(dialog).queryByRole('button', { name: '系统设置' })).not.toBeInTheDocument();
    await user.click(within(dialog).getByRole('button', { name: '取消' }));
    expect(screen.queryByRole('dialog', { name: '编辑 OpenAI 账号' })).not.toBeInTheDocument();
  });

  it('covers fallback fields, modal Escape close, codex-only disable, OAuth defaults/empty submit, copy timer reset, and re-entrancy guards', async () => {
    const sparseAccount = createAccountItem({
      id: 301,
      name: 'sparse-oauth',
      auth_type: 'oauth',
      codex_cli_only: true,
      group_ids: undefined as unknown as number[],
      default_pause_5h_threshold: undefined,
      default_pause_7d_threshold: undefined,
      effective_pause_5h_threshold: undefined,
      effective_pause_7d_threshold: undefined,
      default_fingerprint_mode: undefined,
      effective_fingerprint_mode: undefined,
      codex_fingerprint_mode: null,
    });

    const { router } = installFetchMock([
      { method: 'GET', path: '/api/v1/admin/accounts', handler: { accounts: [sparseAccount] } },
      { method: 'GET', path: '/api/v1/admin/groups', handler: {} },
      { method: 'GET', path: '/api/v1/admin/proxies', handler: {} },
      { method: 'PUT', path: '/api/v1/admin/accounts/301', handler: { ok: true } },
      {
        method: 'POST',
        path: '/api/v1/admin/openai/oauth/url',
        handler: {
          delayMs: 40,
          body: { auth_url: 'https://auth.openai.com/oauth?state=st_def', state: 'st_def' },
        },
      },
      { method: 'POST', path: '/api/v1/admin/openai/oauth/exchange', handler: { id: 401 } },
      {
        method: 'POST',
        path: '/api/v1/admin/accounts/301/quota/refresh',
        handler: { delayMs: 60, body: { ok: true } },
      },
    ]);

    const { user, unmount } = renderWithProviders(<AdminAccountsPage />, { token: 'admin-token' });
    expect(await screen.findByText('sparse-oauth')).toBeInTheDocument();

    // Disable codex_cli_only (covers "关闭" branch)
    await user.click(screen.getByRole('switch', { name: '仅允许 Codex 官方客户端 (sparse-oauth)' }));
    expect(
      await screen.findByText('账号「sparse-oauth」已关闭「仅允许 Codex 官方客户端」'),
    ).toBeInTheDocument();

    // Trigger single quota refresh twice rapidly to hit refreshingIds re-entrancy guard
    const refreshRowBtn = screen.getByRole('button', { name: '刷新账号 sparse-oauth 配额' });
    fireEvent.click(refreshRowBtn);
    fireEvent.click(refreshRowBtn);
    expect(await screen.findByText('已刷新账号「sparse-oauth」配额快照')).toBeInTheDocument();

    // Edit modal: open sparse account (covers fallback thresholds/fingerprint), test 7d > 100, close via Escape (covers onClose)
    await user.click(screen.getByRole('button', { name: '编辑账号 sparse-oauth' }));
    const editDialog = await screen.findByRole('dialog', { name: '编辑 OpenAI 账号' });
    fireEvent.change(within(editDialog).getByLabelText(/7d 窗口暂停线/), { target: { value: '120' } });
    fireEvent.submit(editDialog.querySelector('form')!);
    expect(await screen.findByText(/7d 配额暂停阈值需在 0–100 之间/)).toBeInTheDocument();
    fireEvent.keyDown(window, { key: 'Escape' });
    await waitFor(() => {
      expect(screen.queryByRole('dialog', { name: '编辑 OpenAI 账号' })).not.toBeInTheDocument();
    });

    // Double-click startOAuth to cover startingOAuthRef guard
    const oauthBtn = screen.getByRole('button', { name: /OAuth PKCE 授权接入/ });
    fireEvent.click(oauthBtn);
    fireEvent.click(oauthBtn);
    const oauthDialog = await screen.findByRole('dialog', { name: 'OpenAI OAuth PKCE 授权接入' });

    // Click copy twice to cover clearing previous copyTimerRef, then submit empty code to cover fallback error message
    const copyBtn = within(oauthDialog).getByRole('button', { name: /复制链接/ });
    await user.click(copyBtn);
    await user.click(within(oauthDialog).getByRole('button', { name: /已复制/ }));

    const oauthForm = oauthDialog.querySelector('form')!;
    fireEvent.submit(oauthForm);
    expect(await screen.findByText('请粘贴有效的授权回调链接或 Code')).toBeInTheDocument();

    // Submit with valid pure code, blank oauthName (defaults to 'Codex OAuth Account'), no proxy, no groups
    await user.type(within(oauthDialog).getByLabelText(/授权回调链接或 Code/), 'raw_code_only');
    fireEvent.submit(oauthForm);
    expect(await screen.findByText('OpenAI OAuth 账号授权接入成功')).toBeInTheDocument();
    expect(router.lastCall('/api/v1/admin/openai/oauth/exchange', 'POST')?.json()).toEqual({
      name: 'Codex OAuth Account',
      state: 'st_def',
      code: 'raw_code_only',
      proxy_id: null,
      priority: 1,
      concurrency: 5,
      group_ids: [],
    });

    // Re-open OAuth, modify priority/concurrency, cancel, then re-open -> resets to defaults (1 / 5)
    vi.useFakeTimers({ shouldAdvanceTime: true });
    await user.click(screen.getByRole('button', { name: /OAuth PKCE 授权接入/ }));
    const oauthDialog2 = await screen.findByRole('dialog', { name: 'OpenAI OAuth PKCE 授权接入' });
    const prio2 = within(oauthDialog2).getByLabelText('优先级（1 最高）') as HTMLInputElement;
    const conc2 = within(oauthDialog2).getByLabelText('并发上限（1–500）') as HTMLInputElement;
    expect(prio2.value).toBe('1');
    expect(conc2.value).toBe('5');
    await user.clear(prio2);
    await user.type(prio2, '9');
    await user.clear(conc2);
    await user.type(conc2, '25');
    await user.click(within(oauthDialog2).getByRole('button', { name: '取消' }));

    await user.click(screen.getByRole('button', { name: /OAuth PKCE 授权接入/ }));
    const oauthDialog3 = await screen.findByRole('dialog', { name: 'OpenAI OAuth PKCE 授权接入' });
    expect((within(oauthDialog3).getByLabelText('优先级（1 最高）') as HTMLInputElement).value).toBe('1');
    expect((within(oauthDialog3).getByLabelText('并发上限（1–500）') as HTMLInputElement).value).toBe('5');

    await user.click(within(oauthDialog3).getByRole('button', { name: /复制链接/ }));
    expect(within(oauthDialog3).getByRole('button', { name: /已复制/ })).toBeInTheDocument();
    await vi.advanceTimersByTimeAsync(2100);
    await waitFor(() => {
      expect(within(oauthDialog3).getByRole('button', { name: /复制链接/ })).toBeInTheDocument();
    });
    await user.click(within(oauthDialog3).getByRole('button', { name: /复制链接/ }));
    unmount();
  });

  it('FE-13: parseOAuthCallback supports scheme-less 127.0.0.1, [::1], relative /auth/callback, path?query, and rejects non-http(s)/protocol-relative schemes', () => {
    expect(
      parseOAuthCallback('127.0.0.1:1455/auth/callback?code=code_ip4&state=s1', 's1'),
    ).toEqual({ code: 'code_ip4', error: null, stateMismatch: false });
    expect(parseOAuthCallback('127.0.0.1:1455?code=ok')).toEqual({
      code: 'ok',
      error: null,
      stateMismatch: false,
    });
    expect(
      parseOAuthCallback('[::1]:1455/auth/callback?code=code_ip6&state=s2', 's2'),
    ).toEqual({ code: 'code_ip6', error: null, stateMismatch: false });
    expect(
      parseOAuthCallback('/auth/callback?code=code_rel&state=s3', 's3'),
    ).toEqual({ code: 'code_rel', error: null, stateMismatch: false });
    expect(parseOAuthCallback('callback/path?code=code_q')).toEqual({
      code: 'code_q',
      error: null,
      stateMismatch: false,
    });

    // Security protocol whitelist (CR Major-1)
    for (const malicious of [
      'javascript://alert(1)/?code=x',
      'javascript:alert(1)?code=x',
      'file:///auth/callback?code=x',
      '//evil.com/auth/callback?code=x',
    ]) {
      expect(parseOAuthCallback(malicious), `expected ${malicious} rejected`).toEqual({
        code: '',
        error: '回调链接仅支持 http 或 https 协议',
        stateMismatch: false,
      });
    }
  });

  it('FE-07 & FE-08: renders fallback select options, resets stale OAuth IDs, locks inline codex Switch & OAuth submit, and aborts refreshAllQuotas on 429', async () => {
    let shrinkMeta = false;
    const acc1 = createAccountItem({
      id: 501,
      name: 'acc-alpha',
      auth_type: 'oauth',
      codex_cli_only: false,
      group_ids: [1],
      proxy_id: 99,
      proxy_name: 'deleted-jp-proxy',
    });
    const acc2 = createAccountItem({
      id: 502,
      name: 'acc-beta',
      auth_type: 'oauth',
      codex_cli_only: false,
      group_ids: [1],
      proxy_id: 98,
      proxy_name: null,
    });
    const acc3 = createAccountItem({
      id: 503,
      name: 'acc-gamma',
      auth_type: 'oauth',
      codex_cli_only: false,
      group_ids: [1],
      proxy_id: null,
      proxy_name: null,
    });

    let resolveSwitch!: (res: Response) => void;
    let resolveExchange!: (res: Response) => void;

    const { router } = installFetchMock([
      { method: 'GET', path: '/api/v1/admin/accounts', handler: { accounts: [acc1, acc2, acc3] } },
      {
        method: 'GET',
        path: '/api/v1/admin/groups',
        handler: () => ({
          groups: shrinkMeta ? [] : [createGroupItem({ id: 1, name: 'Pool One' })],
        }),
      },
      {
        method: 'GET',
        path: '/api/v1/admin/proxies',
        handler: () => ({
          proxies: shrinkMeta ? [] : [createProxyItem({ id: 20, name: 'active-proxy' })],
        }),
      },
      {
        method: 'PUT',
        path: '/api/v1/admin/accounts/501',
        handler: () => new Promise<Response>((r) => {
          resolveSwitch = r;
        }),
      },
      {
        method: 'POST',
        path: '/api/v1/admin/openai/oauth/url',
        handler: { auth_url: 'https://auth.openai.com/oauth?state=st_lock', state: 'st_lock' },
      },
      {
        method: 'POST',
        path: '/api/v1/admin/openai/oauth/exchange',
        handler: () => new Promise<Response>((r) => {
          resolveExchange = r;
        }),
      },
      {
        method: 'POST',
        path: /^\/api\/v1\/admin\/accounts\/\d+\/quota\/refresh$/,
        handler: () =>
          apiErrorResponse(429, 'QUOTA_REFRESH_RATE_LIMITED', 'too fast', { 'retry-after': '12' }),
      },
    ]);

    const { user, queryClient } = renderWithProviders(<AdminAccountsPage />, {
      token: 'admin-token',
    });

    expect(await screen.findByText('acc-alpha')).toBeInTheDocument();

    // 1. FE-07: Inline proxy select renders fallback option for deleted/missing proxy IDs (both named and unnamed)
    const alphaProxySelect = screen.getByLabelText('账号 acc-alpha 出口代理') as HTMLSelectElement;
    expect(alphaProxySelect.value).toBe('99');
    expect(
      within(alphaProxySelect).getByRole('option', { name: 'deleted-jp-proxy（已停用/加载中）' }),
    ).toBeInTheDocument();

    const betaProxySelect = screen.getByLabelText('账号 acc-beta 出口代理') as HTMLSelectElement;
    expect(betaProxySelect.value).toBe('98');
    expect(
      within(betaProxySelect).getByRole('option', { name: '#98（已停用/加载中）' }),
    ).toBeInTheDocument();

    // 2. FE-07: groupFilter preserves fallback option + OAuth modal resets deleted groupId & proxyId
    const groupFilterSelect = screen.getByLabelText('按路由分组筛选') as HTMLSelectElement;
    await user.selectOptions(groupFilterSelect, '1');
    expect(groupFilterSelect.value).toBe('1');

    // Open OAuth modal and select group 1 & proxy 20, then shrink both lists
    await user.click(screen.getByRole('button', { name: /OAuth PKCE 授权接入/ }));
    const oauthDlg = await screen.findByRole('dialog', { name: 'OpenAI OAuth PKCE 授权接入' });
    await user.selectOptions(within(oauthDlg).getByLabelText('绑定路由池'), '1');
    await user.selectOptions(within(oauthDlg).getByLabelText('绑定出口代理'), '20');

    shrinkMeta = true;
    await act(async () => {
      await queryClient.invalidateQueries({ queryKey: ['admin-groups'] });
      await queryClient.invalidateQueries({ queryKey: ['admin-proxies'] });
    });

    await waitFor(() => {
      expect((within(oauthDlg).getByLabelText('绑定出口代理') as HTMLSelectElement).value).toBe('');
      expect((within(oauthDlg).getByLabelText('绑定路由池') as HTMLSelectElement).value).toBe('');
    });
    expect(
      within(groupFilterSelect).getByRole('option', { name: '路由分组 #1（已删除/加载中）' }),
    ).toBeInTheDocument();

    // 3. FE-08: Synchronous double-submit on completeOAuth sends only ONE exchange request
    fireEvent.change(within(oauthDlg).getByLabelText(/授权回调链接或 Code/), {
      target: { value: '127.0.0.1:1455/auth/callback?code=once_code&state=st_lock' },
    });
    fireEvent.change(within(oauthDlg).getByLabelText('账号别名'), { target: { value: 'once-acc' } });
    const oauthForm = oauthDlg.querySelector('form')!;
    fireEvent.submit(oauthForm);
    fireEvent.submit(oauthForm);
    await waitFor(() => expect(resolveExchange).toBeDefined());
    expect(router.callsFor('/api/v1/admin/openai/oauth/exchange', 'POST')).toHaveLength(1);
    await act(async () => {
      resolveExchange(
        new Response(JSON.stringify({ id: 999 }), {
          status: 200,
          headers: { 'content-type': 'application/json' },
        }),
      );
    });
    await waitFor(() =>
      expect(screen.queryByRole('dialog', { name: 'OpenAI OAuth PKCE 授权接入' })).not.toBeInTheDocument(),
    );

    // 4. FE-08: Inline codex_cli_only Switch disables while toggling and blocks duplicate PUT
    const codexSwitch = screen.getByRole('switch', { name: '仅允许 Codex 官方客户端 (acc-alpha)' });
    fireEvent.click(codexSwitch);
    await waitFor(() => expect(codexSwitch).toBeDisabled());
    fireEvent.click(codexSwitch);
    expect(router.callsFor('/api/v1/admin/accounts/501', 'PUT')).toHaveLength(1);
    await act(async () => {
      resolveSwitch(
        new Response(JSON.stringify({ ok: true }), {
          status: 200,
          headers: { 'content-type': 'application/json' },
        }),
      );
    });
    await waitFor(() => expect(codexSwitch).not.toBeDisabled());

    // 5. FE-08: refreshAllQuotas immediately aborts queue on 429 and surfaces retryAfterSec hint
    await user.click(screen.getByRole('button', { name: /刷新筛选配额|刷新全部配额/ }));
    expect(
      await screen.findByText('触发配额刷新频率限制 (429)（约 12 秒后可重试），已暂停后续批量刷新'),
    ).toBeInTheDocument();
  });

  it('deduplicates synchronous double-clicks on refreshSingleQuota and refreshAllQuotas via ref locks', async () => {
    let resolveQuota!: (res: Response) => void;
    const { router } = installFetchMock([
      {
        method: 'GET',
        path: '/api/v1/admin/accounts',
        handler: {
          accounts: [createAccountItem({ id: 701, name: 'acc-dedup', auth_type: 'oauth' })],
        },
      },
      { method: 'GET', path: '/api/v1/admin/groups', handler: { groups: [] } },
      { method: 'GET', path: '/api/v1/admin/proxies', handler: { proxies: [] } },
      {
        method: 'POST',
        path: '/api/v1/admin/accounts/701/quota/refresh',
        handler: () =>
          new Promise<Response>((r) => {
            resolveQuota = r;
          }),
      },
    ]);

    renderWithProviders(<AdminAccountsPage onGoSettings={vi.fn()} />, {
      token: 'admin-tok-quota-dedup',
    });

    const singleBtn = await screen.findByRole('button', { name: '刷新账号 acc-dedup 配额' });
    act(() => {
      singleBtn.click();
      singleBtn.click();
    });
    await waitFor(() => expect(resolveQuota).toBeDefined());
    expect(router.callsFor('/api/v1/admin/accounts/701/quota/refresh', 'POST')).toHaveLength(1);

    await act(async () => {
      resolveQuota(
        new Response(JSON.stringify({ ok: true }), {
          status: 200,
          headers: { 'content-type': 'application/json' },
        }),
      );
    });
    expect(await screen.findByText('已刷新账号「acc-dedup」配额快照')).toBeInTheDocument();

    router.clearCalls();
    let resolveBatch!: (res: Response) => void;
    router.post('/api/v1/admin/accounts/701/quota/refresh', () =>
      new Promise<Response>((r) => {
        resolveBatch = r;
      }),
    );
    const batchBtn = screen.getByRole('button', { name: /刷新筛选配额|刷新全部配额/ });
    act(() => {
      batchBtn.click();
      batchBtn.click();
    });
    await waitFor(() => expect(resolveBatch).toBeDefined());
    expect(router.callsFor('/api/v1/admin/accounts/701/quota/refresh', 'POST')).toHaveLength(1);
    await act(async () => {
      resolveBatch(
        new Response(JSON.stringify({ ok: true }), {
          status: 200,
          headers: { 'content-type': 'application/json' },
        }),
      );
    });
    expect(await screen.findByText('已刷新 1 个账号的配额快照')).toBeInTheDocument();
  });

  it('displays sub2api-style detailed 7d usage, estimated full cost, credits, sampling time, and supports reset-credits query & consume', async () => {
    const future7d = new Date(Date.now() + 6 * 86400_000).toISOString();
    const past5h = new Date(Date.now() - 10_000).toISOString();
    const { router } = setupAdminAccountsMocks({
      accounts: [
        createAccountItem({
          id: 801,
          name: 'codex-pro-alpha',
          plan_type: 'pro',
          auth_type: 'oauth',
          usage_5h_percent: 0,
          usage_7d_percent: 80,
          codex_5h_reset_at: past5h,
          codex_7d_reset_at: future7d,
          codex_usage_updated_at: '2026-12-26T13:00:35Z',
          codex_credits: 0,
          codex_reset_credits_count: 2,
          codex_reset_credits_next_expires_at: '2027-01-10T00:00:00Z',
          window_7d_usage: {
            requests: 199,
            total_tokens: 26_500_000,
            real_tokens: 4_200_000,
            cache_read_tokens: 22_300_000,
            account_cost: '22.58',
            actual_cost: '22.58',
            total_cost: '22.58',
          },
        }),
        createAccountItem({
          id: 802,
          name: 'codex-unlimited',
          plan_type: 'team',
          auth_type: 'oauth',
          runtime_status: 'quota_paused',
          usage_5h_percent: 95,
          usage_7d_percent: 100,
          codex_credits: null,
          codex_credits_unlimited: true,
          codex_reset_credits_count: null,
          expires_at: '2020-01-01T00:00:00Z',
        }),
      ],
    });

    router.post('/api/v1/admin/accounts/801/reset-credits/query', {
      queried: true,
      available_count: 3,
      next_expires_at: '2027-01-12T00:00:00Z',
      credits: [],
    });
    router.post('/api/v1/admin/accounts/801/reset-credits/consume', {
      consumed: true,
      available_count: 2,
      quota_refreshed: true,
    });
    router.post('/api/v1/admin/accounts/802/reset-credits/query', () =>
      apiErrorResponse(429, 'RESET_CREDITS_RATE_LIMITED', 'rate limited'),
    );

    const { user } = renderWithProviders(<AdminAccountsPage />, { token: 'admin-token' });

    expect(await screen.findByText('codex-pro-alpha')).toBeInTheDocument();
    expect(screen.getByText('199 req')).toBeInTheDocument();
    expect(screen.getByText('26.50M')).toBeInTheDocument();
    expect(screen.getByText('A $22.58')).toBeInTheDocument();
    expect(screen.getAllByText('U $22.58').length).toBeGreaterThanOrEqual(1);
    expect(screen.getByText('预计总费用 $28.22')).toBeInTheDocument();
    expect(screen.getAllByText('现在').length).toBeGreaterThanOrEqual(1);
    expect(screen.getByText('点数 0')).toBeInTheDocument();
    expect(screen.getByText('点数 ∞')).toBeInTheDocument();
    expect(screen.getByText('次数 2')).toBeInTheDocument();
    expect(screen.getByText(/订阅已到期/)).toBeInTheDocument();

    // Query reset credits (success & error branches)
    await user.click(screen.getByRole('button', { name: '查询账号 codex-pro-alpha 重置次数' }));
    expect(await screen.findByText(/账号「codex-pro-alpha」可用重置次数：3 次/)).toBeInTheDocument();

    await user.click(screen.getByRole('button', { name: '查询账号 codex-unlimited 重置次数' }));
    expect(await screen.findByText('重置卡查询或消耗过于频繁，请稍后再试')).toBeInTheDocument();

    // Consume reset credit via ConfirmDialog
    await user.click(screen.getByRole('button', { name: '消耗账号 codex-pro-alpha 重置卡' }));
    expect(await screen.findByText('消耗上游重置卡重置额度')).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: '确认消耗重置' }));
    expect(
      await screen.findByText('账号「codex-pro-alpha」已完成上游配额重置，剩余可用重置次数：2 次'),
    ).toBeInTheDocument();
    expect(router.callsFor('/api/v1/admin/accounts/801/reset-credits/consume', 'POST')).toHaveLength(1);

    // Clicking pool summary filter cards toggles status filter & aria-pressed
    const activeCard = screen.getByRole('button', { name: /活跃可调度账号/ });
    const issueCard = screen.getByRole('button', { name: /配额暂停 \/ 异常冷却/ });
    await user.click(activeCard);
    expect(activeCard).toHaveAttribute('aria-pressed', 'true');
    expect(screen.getByText('1 / 2 个账号')).toBeInTheDocument();
    await user.click(issueCard);
    expect(issueCard).toHaveAttribute('aria-pressed', 'true');
    expect(screen.getByText('1 / 2 个账号')).toBeInTheDocument();
    await user.click(issueCard);
    expect(issueCard).toHaveAttribute('aria-pressed', 'false');
    expect(screen.getByText('2 / 2 个账号')).toBeInTheDocument();
  });

  it('toggles summary issue card cleanly across cooling-only and error-only pools (m1)', async () => {
    setupAdminAccountsMocks({
      accounts: [
        createAccountItem({
          id: 901,
          name: 'acc-cool',
          runtime_status: 'rate_limited',
          rate_limit_reset_at: new Date(Date.now() + 5 * 60_000).toISOString(),
        }),
        createAccountItem({
          id: 902,
          name: 'acc-ok',
          runtime_status: 'active',
          rate_limit_reset_at: '2026-01-01T00:00:00Z', // expired historical timestamp must NOT be rendered
        }),
      ],
    });
    const { user } = renderWithProviders(<AdminAccountsPage />, { token: 'admin-token' });
    expect(await screen.findByText('acc-cool')).toBeInTheDocument();
    // Only the active future rate_limit_reset_at should render (1 match, not 2)
    expect(screen.getAllByText(/限流恢复：/)).toHaveLength(1);
    const issueCard = screen.getByRole('button', { name: /配额暂停 \/ 异常冷却/ });
    await user.click(issueCard);
    expect(issueCard).toHaveAttribute('aria-pressed', 'true');
    expect(screen.getByText('1 / 2 个账号')).toBeInTheDocument();
    expect(screen.getByText('acc-cool')).toBeInTheDocument();
    await user.click(issueCard);
    expect(issueCard).toHaveAttribute('aria-pressed', 'false');
    expect(screen.getByText('2 / 2 个账号')).toBeInTheDocument();
  });

  it('supports pool error diagnostics tab (7d default, has_account=true, filters, pagination, keyboard nav, popstate, error/empty states)', async () => {
    const accounts = [
      createAccountItem({ id: 4, name: '青觉', proxy_id: 20 }),
      createAccountItem({ id: 5, name: '汉连', proxy_id: null }),
    ];
    const errItem1: ErrorLogItem = {
      ...createErrorLogItem({
        id: 'pool-e-1',
        request_id: 'req_pool_01',
        status_code: 503,
        model: 'gpt-6.3-astra',
        endpoint: '/v1/responses',
        duration_ms: 12400,
      }),
      account_id: 4,
      account_name: '青觉',
      proxy_id: 20,
      proxy_name: 'tokyo-01',
      upstream_status_code: 529,
      error_phase: 'upstream',
      error_category: 'rate_or_capacity',
      internal_message: 'Upstream SSE stream overloaded',
      cf_ray: 'ray-sin-001',
    };
    const errItem2: ErrorLogItem = {
      ...createErrorLogItem({
        id: 'pool-e-2',
        request_id: 'req_pool_02',
        status_code: 429,
        model: null,
        endpoint: '',
        duration_ms: 0,
      }),
      account_id: 5,
      account_name: null, // falls back to local accountNameMap
      proxy_id: null,
      proxy_name: null,
      upstream_status_code: 429,
      error_phase: '',
      error_category: '',
      internal_message: '',
      user_safe_message: 'Rate limited',
    };

    const { router } = setupAdminAccountsMocks({
      accounts,
      errors: [errItem1, errItem2],
      errorsTotal: 40,
    });

    const { user, queryClient } = renderWithProviders(<AdminAccountsPage />, {
      token: 'admin-token',
      initialPath: '/admin/accounts',
    });

    const poolTab = screen.getByRole('tab', { name: /账号池明细/ });
    const errTab = screen.getByRole('tab', { name: /号池错误诊断/ });

    // Initial request queries /api/v1/admin/errors with range=7d & has_account=true
    await waitFor(() => {
      const firstErr = router.lastCall('/api/v1/admin/errors', 'GET');
      expect(firstErr?.searchParams.get('range')).toBe('7d');
      expect(firstErr?.searchParams.get('has_account')).toBe('true');
      expect(errTab).toHaveTextContent('40');
    });

    // Quick jump pill from pool tab opens error diagnostics tab and updates URL to ?tab=errors
    await user.click(screen.getByRole('button', { name: /查看 最近 7 天 40 条错误/ }));
    expect(errTab).toHaveAttribute('aria-selected', 'true');
    expect(window.location.search).toBe('?tab=errors');

    const errTable = screen.getByRole('table', { name: '账号池错误诊断' });
    expect(within(errTable).getByText('青觉')).toBeInTheDocument();
    expect(within(errTable).getByText('tokyo-01')).toBeInTheDocument();
    expect(within(errTable).getByText('上游 529')).toBeInTheDocument();
    expect(within(errTable).getByText('Upstream SSE stream overloaded')).toBeInTheDocument();
    expect(within(errTable).getByText('req_pool_01')).toBeInTheDocument();
    expect(within(errTable).getByText(/CF-Ray ray-sin-001/)).toBeInTheDocument();
    expect(within(errTable).getByText('汉连')).toBeInTheDocument();
    expect(within(errTable).getByText('直连')).toBeInTheDocument();
    expect(within(errTable).getByText('Rate limited')).toBeInTheDocument();

    // Filter by account, status code, and time range
    const accSelect = screen.getByLabelText('账号') as HTMLSelectElement;
    const statusSelect = screen.getByLabelText('状态码') as HTMLSelectElement;
    const rangeSelect = screen.getByLabelText('时间范围') as HTMLSelectElement;
    await user.selectOptions(accSelect, '4');
    await user.selectOptions(statusSelect, '503');
    await user.selectOptions(rangeSelect, '30d');
    await waitFor(() => {
      const last = router.lastCall('/api/v1/admin/errors', 'GET');
      expect(last?.searchParams.get('account_id')).toBe('4');
      expect(last?.searchParams.get('status_code')).toBe('503');
      expect(last?.searchParams.get('range')).toBe('30d');
      expect(last?.searchParams.get('has_account')).toBe('true');
    });

    // Switching back to pool tab while error filters are active annotates quick-jump pill with "（已筛选）"
    await user.click(poolTab);
    expect(screen.getByRole('button', { name: /查看 最近 30 天（已筛选） 40 条错误/ })).toBeInTheDocument();
    await user.click(errTab);

    // Pagination + real auto-clamp from page 2 -> page 1 when filtered total shrinks to 0
    await user.click(screen.getByRole('button', { name: /下一页/ }));
    await waitFor(() => {
      expect(router.lastCall('/api/v1/admin/errors', 'GET')?.searchParams.get('page')).toBe('2');
    });
    await user.click(screen.getByRole('button', { name: /上一页/ }));
    await user.click(screen.getByRole('button', { name: /下一页/ }));
    await waitFor(() => {
      expect(router.lastCall('/api/v1/admin/errors', 'GET')?.searchParams.get('page')).toBe('2');
    });

    // Shrink total to 0 while on page 2 -> auto-clamps errPage back to 1 and displays empty state
    router.get('/api/v1/admin/errors', () => jsonResponse({ items: [], total: 0 }));
    await act(async () => {
      await queryClient.invalidateQueries({ queryKey: ['admin-account-errors'] });
    });
    expect(await screen.findByText('无号池错误记录')).toBeInTheDocument();
    await waitFor(() => {
      expect(router.lastCall('/api/v1/admin/errors', 'GET')?.searchParams.get('page')).toBe('1');
    });

    // Header refresh & toolbar refresh-all both refresh accounts + errors together
    const accountsBefore = router.callsFor('/api/v1/admin/accounts', 'GET').length;
    const errorsBefore = router.callsFor('/api/v1/admin/errors', 'GET').length;
    await user.click(screen.getByRole('button', { name: '刷新全部' }));
    await waitFor(() => {
      expect(router.callsFor('/api/v1/admin/accounts', 'GET').length).toBeGreaterThan(accountsBefore);
      expect(router.callsFor('/api/v1/admin/errors', 'GET').length).toBeGreaterThan(errorsBefore);
    });
    await user.click(screen.getByRole('button', { name: '刷新' }));

    // Reset restores account/status/range filters cleanly
    await user.click(screen.getByRole('button', { name: '重置' }));
    expect((screen.getByLabelText('账号') as HTMLSelectElement).value).toBe('');
    expect((screen.getByLabelText('状态码') as HTMLSelectElement).value).toBe('');
    expect((screen.getByLabelText('时间范围') as HTMLSelectElement).value).toBe('7d');

    // WAI-ARIA keyboard navigation & popstate
    errTab.focus();
    await user.keyboard('{Home}');
    expect(poolTab).toHaveAttribute('aria-selected', 'true');
    expect(poolTab).toHaveFocus();
    expect(window.location.search).toBe('');

    await user.keyboard('{End}');
    expect(errTab).toHaveAttribute('aria-selected', 'true');
    expect(errTab).toHaveFocus();
    expect(window.location.search).toBe('?tab=errors');

    await user.keyboard('{ArrowLeft}');
    expect(poolTab).toHaveAttribute('aria-selected', 'true');
    await user.keyboard('{ArrowRight}');
    expect(errTab).toHaveAttribute('aria-selected', 'true');
    await user.keyboard('{Escape}');
    expect(errTab).toHaveAttribute('aria-selected', 'true');

    window.history.replaceState(null, '', '/admin/accounts');
    act(() => {
      window.dispatchEvent(new PopStateEvent('popstate'));
    });
    await waitFor(() => expect(poolTab).toHaveAttribute('aria-selected', 'true'));
  });

  it('surfaces pool error-query failure badge on pool tab and retries cleanly', async () => {
    const { router } = setupAdminAccountsMocks();
    router.once('GET', '/api/v1/admin/errors', () =>
      apiErrorResponse(500, 'POOL_ERR_FAIL', '号池错误查询失败'),
    );

    const { user } = renderWithProviders(<AdminAccountsPage />, {
      token: 'admin-token',
      initialPath: '/admin/accounts',
    });

    const errTab = screen.getByRole('tab', { name: /号池错误诊断/ });
    await waitFor(() => {
      expect(errTab).toHaveTextContent('!');
    });

    await user.click(screen.getByRole('button', { name: /查看号池错误异常/ }));
    expect(await screen.findByText(/加载号池错误记录失败：号池错误查询失败/)).toBeInTheDocument();

    router.get('/api/v1/admin/errors', () => jsonResponse({ items: [], total: 0 }));
    await user.click(screen.getByRole('button', { name: '重试' }));
    expect(await screen.findByText('无号池错误记录')).toBeInTheDocument();
  });

  it('preserves status="error" on edit without silent disable, renders cooldown/sliding-window badges, supports 504 + count_in_sla filter, and invalidates admin-overview on quota refresh', async () => {
    const futureIso = new Date(Date.now() + 10 * 60_000).toISOString();
    const pastIso = '2025-01-01T00:00:00Z';
    const errAccount = createAccountItem({
      id: 951,
      name: 'acct-err-state',
      auth_type: 'oauth',
      status: 'error',
      runtime_status: 'error',
      overload_until: futureIso,
      temp_unschedulable_until: futureIso,
      health_metrics: {
        rpm_1m: 2,
        ttft_ms: null,
        error_rate: 0.4,
        samples: 5,
        overload_count: 2,
        overload_streak: 2,
        effective_concurrency: 2,
        stream_timeout_10m: 2,
        forbidden_403_3h: 1,
      },
    });
    const staleCoolAcc = createAccountItem({
      id: 952,
      name: 'acct-past-cool',
      auth_type: 'oauth',
      status: 'active',
      runtime_status: 'active',
      overload_until: pastIso,
      temp_unschedulable_until: pastIso,
    });
    const retryHopErr: ErrorLogItem = {
      ...createErrorLogItem({
        id: 'err-retry-hop',
        status_code: 503,
        error_category: 'capacity_shed',
        internal_message: 'Upstream temporary capacity shed',
      }),
      account_id: 951,
      account_name: 'acct-err-state',
      count_in_sla: false,
    };
    const terminalTimeoutErr: ErrorLogItem = {
      ...createErrorLogItem({
        id: 'err-timeout-504',
        status_code: 504,
        error_category: 'timeout',
        internal_message: 'First output timeout',
      }),
      account_id: 951,
      account_name: 'acct-err-state',
      count_in_sla: true,
    };

    const { router } = setupAdminAccountsMocks({
      accounts: [errAccount, staleCoolAcc],
      errors: [retryHopErr, terminalTimeoutErr],
      errorsTotal: 2,
    });
    router.put('/api/v1/admin/accounts/951', { ok: true });
    router.post(/^\/api\/v1\/admin\/accounts\/\d+\/quota\/refresh$/, { ok: true });

    const { user, queryClient } = renderWithProviders(<AdminAccountsPage />, {
      token: 'admin-token',
    });
    const invalidateSpy = vi.spyOn(queryClient, 'invalidateQueries');

    expect(await screen.findByText('acct-err-state')).toBeInTheDocument();
    // Future overload_until / temp_unschedulable_until render once (past timestamps filtered out)
    expect(screen.getAllByText(/过载冷却：/)).toHaveLength(1);
    expect(screen.getAllByText(/临时冷却：/)).toHaveLength(1);
    // Sliding-window early warning badges & accurate backend action tooltips
    const badge403 = screen.getByText('403 滑窗 1/3');
    expect(badge403).toHaveAttribute(
      'title',
      '3 小时内真实 403 滑窗计数（累计满 3 次自动标记异常并停止调度）',
    );
    const badgeTimeout = screen.getByText('超时滑窗 2/3');
    expect(badgeTimeout).toHaveAttribute(
      'title',
      '10 分钟内流超时滑窗计数（累计满 3 次触发 5 分钟临时冷却）',
    );

    // Edit error account -> dropdown preserves 'error' ('异常（保持原状）') and omits status on save
    await user.click(screen.getByRole('button', { name: '编辑账号 acct-err-state' }));
    const editDlg = await screen.findByRole('dialog', { name: '编辑 OpenAI 账号' });
    const nameInput = within(editDlg).getByLabelText('账号名称') as HTMLInputElement;
    expect(nameInput.maxLength).toBe(100);
    const statusSel = within(editDlg).getByLabelText('账号状态') as HTMLSelectElement;
    expect(statusSel.value).toBe('error');
    expect(within(statusSel).getByRole('option', { name: '异常（保持原状）' })).toBeInTheDocument();

    fireEvent.submit(editDlg.querySelector('form')!);
    expect(await screen.findByText('已保存账号「acct-err-state」配置')).toBeInTheDocument();
    const keepPayload = router.lastCall('/api/v1/admin/accounts/951', 'PUT')?.json() as Record<
      string,
      unknown
    >;
    expect('status' in keepPayload).toBe(false);

    // Re-open edit modal and explicitly switch error -> active -> submits status: 'active'
    await user.click(screen.getByRole('button', { name: '编辑账号 acct-err-state' }));
    const editDlg2 = await screen.findByRole('dialog', { name: '编辑 OpenAI 账号' });
    await user.selectOptions(within(editDlg2).getByLabelText('账号状态'), 'active');
    fireEvent.submit(editDlg2.querySelector('form')!);
    expect(await screen.findByText('已保存账号「acct-err-state」配置')).toBeInTheDocument();
    const activePayload = router.lastCall('/api/v1/admin/accounts/951', 'PUT')?.json() as Record<
      string,
      unknown
    >;
    expect(activePayload.status).toBe('active');

    // Quota refresh (single + batch) invalidates ['admin-overview']
    invalidateSpy.mockClear();
    await user.click(screen.getByRole('button', { name: '刷新账号 acct-err-state 配额' }));
    await waitFor(() => {
      expect(invalidateSpy).toHaveBeenCalledWith({ queryKey: ['admin-overview'] });
    });
    invalidateSpy.mockClear();
    await user.click(screen.getByRole('button', { name: '刷新全部配额' }));
    await waitFor(() => {
      expect(invalidateSpy).toHaveBeenCalledWith({ queryKey: ['admin-overview'] });
    });

    // Pool error diagnostics tab: count_in_sla badges + 504 & count_in_sla filters
    await user.click(screen.getByRole('tab', { name: /号池错误诊断/ }));
    const errTable = await screen.findByRole('table', { name: '账号池错误诊断' });
    expect(within(errTable).getByText('自动重试跳（非 SLA）')).toBeInTheDocument();
    expect(within(errTable).getByText('终端失败')).toBeInTheDocument();

    await user.selectOptions(screen.getByLabelText('状态码'), '504');
    await user.selectOptions(screen.getByLabelText('SLA 归类'), 'false');
    await waitFor(() => {
      const last = router.lastCall('/api/v1/admin/errors', 'GET');
      expect(last?.searchParams.get('status_code')).toBe('504');
      expect(last?.searchParams.get('count_in_sla')).toBe('false');
    });

    // Reset clears SLA filter too
    await user.click(screen.getByRole('button', { name: '重置' }));
    expect((screen.getByLabelText('SLA 归类') as HTMLSelectElement).value).toBe('');
  });

  it.each(['active', 'disabled', 'error'] as const)(
    'preserves initial status "%s" in edit account modal without binary folding',
    async (initialStatus) => {
      const acc = createAccountItem({
        id: 960,
        name: `acct-matrix-${initialStatus}`,
        status: initialStatus,
        runtime_status: initialStatus,
        schedulable: initialStatus === 'active',
      });
      const { router } = setupAdminAccountsMocks({ accounts: [acc] });
      router.put('/api/v1/admin/accounts/960', { ok: true });

      const { user } = renderWithProviders(<AdminAccountsPage />, { token: 'admin-token' });
      expect(await screen.findByText(`acct-matrix-${initialStatus}`)).toBeInTheDocument();

      await user.click(
        screen.getByRole('button', { name: `编辑账号 acct-matrix-${initialStatus}` }),
      );
      const editDlg = await screen.findByRole('dialog', { name: '编辑 OpenAI 账号' });
      const statusSel = within(editDlg).getByLabelText('账号状态') as HTMLSelectElement;
      expect(statusSel.value).toBe(initialStatus);

      if (initialStatus === 'error') {
        expect(within(statusSel).getByRole('option', { name: '异常（保持原状）' })).toBeInTheDocument();
      } else {
        expect(
          within(statusSel).queryByRole('option', { name: '异常（保持原状）' }),
        ).not.toBeInTheDocument();
      }

      fireEvent.submit(editDlg.querySelector('form')!);
      expect(
        await screen.findByText(`已保存账号「acct-matrix-${initialStatus}」配置`),
      ).toBeInTheDocument();

      const payload = router.lastCall('/api/v1/admin/accounts/960', 'PUT')?.json() as Record<
        string,
        unknown
      >;
      if (initialStatus === 'error') {
        expect('status' in payload).toBe(false);
      } else {
        expect(payload.status).toBe(initialStatus);
      }
    },
  );

  it('transitions active cooldown RelativeTime countdowns across 0 without past-tense regression under fake timers', async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    const baseMs = Date.parse('2026-06-01T15:00:00.000Z');
    vi.setSystemTime(baseMs);
    const soonIso = new Date(baseMs + 2_000).toISOString();

    setupAdminAccountsMocks({
      accounts: [
        createAccountItem({
          id: 970,
          name: 'acct-cooldown-zero',
          runtime_status: 'rate_limited',
          rate_limit_reset_at: soonIso,
          overload_until: soonIso,
          temp_unschedulable_until: soonIso,
        }),
      ],
    });

    const { container } = renderWithProviders(<AdminAccountsPage />, { token: 'admin-token' });
    expect(await screen.findByText('acct-cooldown-zero')).toBeInTheDocument();

    const row = screen.getByText('acct-cooldown-zero').closest('tr')!;
    expect(within(row).getByText(/限流恢复：/)).toBeInTheDocument();
    expect(within(row).getByText(/过载冷却：/)).toBeInTheDocument();
    expect(within(row).getByText(/临时冷却：/)).toBeInTheDocument();

    // Advance past 0s boundary and beyond (-60s)
    act(() => {
      vi.advanceTimersByTime(2_500);
    });
    const timesAfterZero = Array.from(row.querySelectorAll('time'));
    expect(timesAfterZero.length).toBe(3);
    for (const t of timesAfterZero) {
      expect(t.textContent).toBe('即将恢复');
      expect(t.textContent).not.toMatch(/刚刚|秒前|分钟前/);
    }

    act(() => {
      vi.advanceTimersByTime(60_000);
    });
    expect(container.textContent).not.toMatch(/限流恢复：\s*(刚刚|\d+\s*(秒前|分钟前))/);
    expect(container.textContent).not.toMatch(/过载冷却：\s*(刚刚|\d+\s*(秒前|分钟前))/);
    expect(container.textContent).not.toMatch(/临时冷却：\s*(刚刚|\d+\s*(秒前|分钟前))/);
  });

  it('supports inline status and schedulable switches with re-entrancy locks, error toasts, and inactive hints', async () => {
    const accActive = createAccountItem({
      id: 981,
      name: 'acct-inline-active',
      status: 'active',
      runtime_status: 'active',
      schedulable: true,
    });
    const accDisabled = createAccountItem({
      id: 982,
      name: 'acct-inline-disabled',
      status: 'disabled',
      runtime_status: 'inactive_or_expired',
      schedulable: true,
    });
    const accError = createAccountItem({
      id: 983,
      name: 'acct-inline-error',
      status: 'error',
      runtime_status: 'error',
      schedulable: false,
    });
    const accExpired = createAccountItem({
      id: 984,
      name: 'acct-inline-expired',
      status: 'expired',
      runtime_status: 'inactive_or_expired',
      schedulable: true,
    });

    const { router } = setupAdminAccountsMocks({
      accounts: [accActive, accDisabled, accError, accExpired],
    });
    const { user } = renderWithProviders(<AdminAccountsPage />, { token: 'admin-token' });

    expect(await screen.findByText('acct-inline-active')).toBeInTheDocument();

    // Non-active rows render clear inline status labels & "停用未生效" hint when disabled + schedulable=true
    const disabledStatusCell = screen
      .getByRole('switch', { name: '启用账号 (acct-inline-disabled)' })
      .closest('td')!;
    const disabledSchedCell = screen
      .getByRole('switch', { name: '允许参与调度 (acct-inline-disabled)' })
      .closest('td')!;
    const errorStatusCell = screen
      .getByRole('switch', { name: '启用账号 (acct-inline-error)' })
      .closest('td')!;
    const expiredStatusCell = screen
      .getByRole('switch', { name: '启用账号 (acct-inline-expired)' })
      .closest('td')!;
    const expiredSchedCell = screen
      .getByRole('switch', { name: '允许参与调度 (acct-inline-expired)' })
      .closest('td')!;
    expect(within(disabledStatusCell).getByText('已停用')).toBeInTheDocument();
    expect(within(disabledSchedCell).getByText('停用未生效')).toBeInTheDocument();
    expect(within(errorStatusCell).getByText('异常')).toBeInTheDocument();
    expect(within(expiredStatusCell).getByText('已过期')).toBeInTheDocument();
    expect(within(expiredSchedCell).getByText('过期未生效')).toBeInTheDocument();

    // Toggle status active -> disabled with in-flight re-entrancy guard & dependent invalidation
    const accountsCallsBeforeStatus = router.callsFor('/api/v1/admin/accounts', 'GET').length;
    const proxiesCallsBeforeStatus = router.callsFor('/api/v1/admin/proxies', 'GET').length;
    let resolveStatus!: (res: Response) => void;
    router.put('/api/v1/admin/accounts/981', () => new Promise<Response>((r) => { resolveStatus = r; }));
    const statusSwitch = screen.getByRole('switch', { name: '启用账号 (acct-inline-active)' });
    expect(statusSwitch).toHaveAttribute('aria-checked', 'true');
    await user.click(statusSwitch);
    expect(statusSwitch).toBeDisabled();
    fireEvent.click(statusSwitch);
    expect(router.callsFor('/api/v1/admin/accounts/981', 'PUT')).toHaveLength(1);
    expect(router.lastCall('/api/v1/admin/accounts/981', 'PUT')?.json()).toEqual({ status: 'disabled' });
    resolveStatus(jsonResponse({ updated: true }));
    expect(await screen.findByText('已手动停用账号「acct-inline-active」')).toBeInTheDocument();
    await waitFor(() => {
      expect(router.callsFor('/api/v1/admin/accounts', 'GET').length).toBeGreaterThan(
        accountsCallsBeforeStatus,
      );
      expect(router.callsFor('/api/v1/admin/proxies', 'GET').length).toBeGreaterThan(
        proxiesCallsBeforeStatus,
      );
    });

    // Toggle disabled -> active
    router.put('/api/v1/admin/accounts/982', () => jsonResponse({ updated: true }));
    const enableSwitch = screen.getByRole('switch', { name: '启用账号 (acct-inline-disabled)' });
    expect(enableSwitch).toHaveAttribute('aria-checked', 'false');
    await user.click(enableSwitch);
    expect(router.lastCall('/api/v1/admin/accounts/982', 'PUT')?.json()).toEqual({ status: 'active' });
    expect(await screen.findByText('已启用账号「acct-inline-disabled」')).toBeInTheDocument();

    // Toggle schedulable true -> false with in-flight re-entrancy guard & dependent invalidation
    const accountsCallsBeforeSched = router.callsFor('/api/v1/admin/accounts', 'GET').length;
    let resolveSched!: (res: Response) => void;
    router.put('/api/v1/admin/accounts/981', () => new Promise<Response>((r) => { resolveSched = r; }));
    const schedSwitch = screen.getByRole('switch', { name: '允许参与调度 (acct-inline-active)' });
    expect(schedSwitch).toHaveAttribute('aria-checked', 'true');
    await user.click(schedSwitch);
    expect(schedSwitch).toBeDisabled();
    fireEvent.click(schedSwitch);
    expect(router.callsFor('/api/v1/admin/accounts/981', 'PUT')).toHaveLength(2);
    expect(router.lastCall('/api/v1/admin/accounts/981', 'PUT')?.json()).toEqual({ schedulable: false });
    resolveSched(jsonResponse({ updated: true }));
    expect(await screen.findByText('账号「acct-inline-active」已暂停参与调度')).toBeInTheDocument();
    await waitFor(() => {
      expect(router.callsFor('/api/v1/admin/accounts', 'GET').length).toBeGreaterThan(
        accountsCallsBeforeSched,
      );
    });

    // Toggle schedulable false -> true & handle API errors gracefully
    router.put('/api/v1/admin/accounts/983', () => jsonResponse({ updated: true }));
    await user.click(screen.getByRole('switch', { name: '允许参与调度 (acct-inline-error)' }));
    expect(router.lastCall('/api/v1/admin/accounts/983', 'PUT')?.json()).toEqual({ schedulable: true });
    expect(await screen.findByText('账号「acct-inline-error」已开启参与调度')).toBeInTheDocument();

    router.once('PUT', '/api/v1/admin/accounts/984', () => apiErrorResponse(400, 'STATUS_ERR', 'status-boom'));
    await user.click(screen.getByRole('switch', { name: '启用账号 (acct-inline-expired)' }));
    expect(await screen.findByText('status-boom')).toBeInTheDocument();
    router.once('PUT', '/api/v1/admin/accounts/984', () => apiErrorResponse(400, 'SCHED_ERR', 'sched-boom'));
    await user.click(screen.getByRole('switch', { name: '允许参与调度 (acct-inline-expired)' }));
    expect(await screen.findByText('sched-boom')).toBeInTheDocument();
  });
});
