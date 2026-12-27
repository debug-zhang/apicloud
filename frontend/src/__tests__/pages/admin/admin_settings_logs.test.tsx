import { act, fireEvent, screen, waitFor, within } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { loadSnapshot, saveSnapshot } from '../../../api/client';
import { AdminSettingsLogsPage } from '../../../pages/AdminSettingsLogsPage';
import {
  apiErrorResponse,
  createAccountItem,
  createAdminUserItem,
  createApiKeyItem,
  createAuditLogItem,
  createErrorLogItem,
  createGroupItem,
  createUsageLogItem,
  installFetchMock,
  renderWithProviders,
} from '../../../test/testUtils';

function createSettingsPayload(overrides: Record<string, unknown> = {}) {
  return {
    log_level: 'info',
    public_status_enabled: true,
    curated_monitor_models: ['gpt-5.4', 'gpt-5.3-codex'],
    registration: {
      enabled: true,
      allowed_email_domains: ['example.com', 'corp.org'],
    },
    codex_client: {
      enforce_allowed_clients: true,
      enforce_codex_cli_only: false,
      default_fingerprint_mode: 'device',
    },
    quota_auto_pause: {
      default_threshold_5h: 0,
      default_threshold_7d: 85,
    },
    scheduler: {
      weighted_enabled: true,
      adaptive_concurrency_enabled: true,
      weight_priority: 3.0,
      weight_load: 2.0,
      lb_top_k: 4,
    },
    ...overrides,
  };
}

describe('AdminSettingsLogsPage (settings mode)', () => {
  afterEach(() => {
    vi.unstubAllGlobals();
  });

  it('handles settings load error (Error & non-Error), retry, and empty groups state', async () => {
    let calls = 0;
    const mockFetch = vi.fn(async (input: RequestInfo | URL) => {
      const url = typeof input === 'string' ? input : input.toString();
      if (url.includes('/api/v1/admin/settings')) {
        calls += 1;
        if (calls === 1) return apiErrorResponse(500, 'DB_ERR', '配置表读取失败');
        if (calls === 2) throw 'raw-err';
        return new Response(JSON.stringify(createSettingsPayload()), {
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

    const { user } = renderWithProviders(<AdminSettingsLogsPage mode="settings" />, {
      token: 'admin-token',
    });

    expect(await screen.findByRole('alert')).toHaveTextContent('加载系统配置失败：配置表读取失败');
    await user.click(screen.getByRole('button', { name: '重试' }));
    expect(await screen.findByRole('alert')).toHaveTextContent('加载系统配置失败：请重试');
    await user.click(screen.getByRole('button', { name: '重试' }));

    await waitFor(() => {
      expect(screen.queryByRole('alert')).not.toBeInTheDocument();
    });
    expect(screen.getByText('暂无可用路由池')).toBeInTheDocument();
    expect(screen.getByRole('button', { name: '试算流量分配比例' })).toBeDisabled();
  });

  it('preserves unsaved runtime draft when saving registration domains, validates thresholds/weights, saves runtime settings, and runs scheduler simulation', async () => {
    const groups = [
      createGroupItem({ id: 1, name: 'Default Pool' }),
      createGroupItem({ id: 2, name: 'Pro Pool' }),
    ];
    const { router } = installFetchMock([
      { method: 'GET', path: '/api/v1/admin/settings', handler: createSettingsPayload() },
      { method: 'GET', path: '/api/v1/admin/groups', handler: { groups } },
      { method: 'PUT', path: '/api/v1/admin/settings/registration', handler: { ok: true } },
      { method: 'PUT', path: '/api/v1/admin/settings', handler: { ok: true } },
      {
        method: 'POST',
        path: '/api/v1/admin/scheduler/simulate',
        handler: {
          accounts: [
            { account_id: 100, account_name: 'oa-1', priority: 1, probability: 0.7, load_rate: 0.1 },
            { account_id: 101, account_name: 'oa-2', priority: 2, probability: 0.3, load_rate: 0.2 },
          ],
        },
      },
    ]);

    const { user } = renderWithProviders(<AdminSettingsLogsPage mode="settings" />, {
      token: 'admin-token',
    });

    const domainsArea = (await screen.findByLabelText(/允许注册的邮箱域名列表/)) as HTMLTextAreaElement;
    await waitFor(() => {
      expect(domainsArea.value).toBe('example.com\ncorp.org');
    });

    // R2-100: Modify runtime log level first (sets runtimeDirty=true), then save registration form
    const logLevelSelect = screen.getByLabelText(/运行时日志级别/) as HTMLSelectElement;
    await user.selectOptions(logLevelSelect, 'debug');
    expect(logLevelSelect.value).toBe('debug');

    await user.click(screen.getByRole('switch', { name: '开启企业邮箱自助注册' }));
    fireEvent.change(domainsArea, { target: { value: 'team.dev, sre.io\nops.example.net' } });

    // Registration save error first
    router.once(
      'PUT',
      '/api/v1/admin/settings/registration',
      apiErrorResponse(400, 'INVALID_DOMAIN', 'invalid domain'),
    );
    await user.click(screen.getByRole('button', { name: /保存注册域名策略/ }));
    expect(await screen.findByText('邮箱域名格式无效')).toBeInTheDocument();

    // Registration save success -> must NOT clobber unsaved log_level='debug' draft
    await user.click(screen.getByRole('button', { name: /保存注册域名策略/ }));
    expect(
      await screen.findByText('企业邮箱注册域名白名单已持久化写入数据库并实时生效'),
    ).toBeInTheDocument();
    expect(router.lastCall('/api/v1/admin/settings/registration', 'PUT')?.json()).toEqual({
      enabled: false,
      allowed_email_domains: ['team.dev', 'sre.io', 'ops.example.net'],
    });
    expect(logLevelSelect.value).toBe('debug');

    // Runtime validation: invalid 5h/7d thresholds & invalid weights
    const p5hInput = screen.getByLabelText(/全局默认 5h 窗口暂停线/);
    const p7dInput = screen.getByLabelText(/全局默认 7d 窗口暂停线/);
    const wpInput = screen.getByLabelText('优先级权重');
    const wlInput = screen.getByLabelText('负载权重');

    fireEvent.change(p5hInput, { target: { value: '' } });
    await user.click(screen.getByRole('button', { name: '保存并热生效' }));
    expect(await screen.findByText(/全局配额暂停阈值需在 0–100 之间/)).toBeInTheDocument();
    fireEvent.change(p5hInput, { target: { value: '75' } });
    fireEvent.change(p7dInput, { target: { value: '90' } });

    fireEvent.change(wpInput, { target: { value: '150' } });
    await user.click(screen.getByRole('button', { name: '保存并热生效' }));
    expect(await screen.findByText('优先级权重与负载权重需为 0–100 之间的合法数值')).toBeInTheDocument();
    // Simulation also guards against invalid weights
    await user.click(screen.getByRole('button', { name: '试算流量分配比例' }));
    expect(
      (await screen.findAllByText('优先级权重与负载权重需为 0–100 之间的合法数值')).length,
    ).toBeGreaterThanOrEqual(2);

    fireEvent.change(wpInput, { target: { value: '4.5' } });
    fireEvent.change(wlInput, { target: { value: '1.5' } });

    // Toggle all runtime switches + curated models + fingerprint mode
    await user.click(screen.getByRole('switch', { name: '启用平滑加权调度' }));
    await user.click(screen.getByRole('switch', { name: '503 / 高报错账号自适应软降并发' }));
    await user.click(screen.getByRole('switch', { name: '开放未登录公共通道状态页' }));
    await user.click(screen.getByRole('switch', { name: '仅允许 Codex CLI / OpenAI SDK 访问' }));
    await user.click(screen.getByRole('switch', { name: '严格模式：全局仅允许 Codex 官方客户端' }));
    fireEvent.change(screen.getByLabelText(/推荐展示的核心监控模型/), {
      target: { value: 'gpt-6.3-astra, gpt-5.4; gpt-5.3-codex' },
    });
    await user.selectOptions(screen.getByLabelText(/全局默认设备指纹收敛策略/), 'full');

    // Runtime save failure first, then success
    router.once(
      'PUT',
      '/api/v1/admin/settings',
      apiErrorResponse(400, 'INVALID_LOG_LEVEL', 'bad level'),
    );
    await user.click(screen.getByRole('button', { name: '保存并热生效' }));
    expect(await screen.findByText('日志级别仅支持 trace、debug、info、warn 或 error')).toBeInTheDocument();

    await user.click(screen.getByRole('button', { name: '保存并热生效' }));
    expect(await screen.findByText(/运行时设置已保存并热生效/)).toBeInTheDocument();
    expect(router.lastCall('/api/v1/admin/settings', 'PUT')?.json()).toEqual({
      log_level: 'debug',
      public_status_enabled: false,
      curated_monitor_models: ['gpt-6.3-astra', 'gpt-5.4', 'gpt-5.3-codex'],
      codex_client: {
        enforce_allowed_clients: false,
        enforce_codex_cli_only: true,
        default_fingerprint_mode: 'full',
      },
      quota_auto_pause: {
        default_threshold_5h: 75,
        default_threshold_7d: 90,
      },
      scheduler: {
        weighted_enabled: false,
        adaptive_concurrency_enabled: false,
        weight_priority: 4.5,
        weight_load: 1.5,
      },
    });

    // Scheduler simulation: non-empty result, pool switch clears old result, empty result toast, API error toast
    const simGroupSelect = screen.getByLabelText('选择试算目标路由池');
    await user.selectOptions(simGroupSelect, '2');
    await user.click(screen.getByRole('button', { name: '试算流量分配比例' }));
    expect(await screen.findByText('oa-1 (P1)')).toBeInTheDocument();
    expect(screen.getByText('70.0%')).toBeInTheDocument();
    expect(router.lastCall('/api/v1/admin/scheduler/simulate', 'POST')?.json()).toMatchObject({
      group_id: 2,
    });

    // Switching pool clears displayed simResult
    await user.selectOptions(simGroupSelect, '1');
    expect(screen.queryByText('oa-1 (P1)')).not.toBeInTheDocument();

    // Empty simulation result
    router.once('POST', '/api/v1/admin/scheduler/simulate', { accounts: [] });
    await user.click(screen.getByRole('button', { name: '试算流量分配比例' }));
    expect(await screen.findByText('当前路由池暂无可调度的活跃 OpenAI 账号')).toBeInTheDocument();
    expect(
      screen.getByText(/该路由池内暂无可调度的活跃 OpenAI 账号，请先在「OpenAI 账号池」中绑定账号/),
    ).toBeInTheDocument();

    // Simulation API error
    router.once(
      'POST',
      '/api/v1/admin/scheduler/simulate',
      apiErrorResponse(500, 'SIM_ERR', '调度试算异常'),
    );
    await user.click(screen.getByRole('button', { name: '试算流量分配比例' }));
    expect(await screen.findByText('调度试算异常')).toBeInTheDocument();

    // Empty p7d, empty wp, empty wl validation branches for both runtime save and simulate
    const settingsPutCountBefore = router.callsFor('/api/v1/admin/settings', 'PUT').length;
    const simPostCountBefore = router.callsFor('/api/v1/admin/scheduler/simulate', 'POST').length;

    fireEvent.change(p7dInput, { target: { value: '' } });
    await user.click(screen.getByRole('button', { name: '保存并热生效' }));
    expect((await screen.findAllByText(/全局配额暂停阈值需在 0–100 之间/)).length).toBeGreaterThanOrEqual(1);
    fireEvent.change(p7dInput, { target: { value: '80' } });

    fireEvent.change(wpInput, { target: { value: '' } });
    fireEvent.change(wlInput, { target: { value: '' } });
    await user.click(screen.getByRole('button', { name: '保存并热生效' }));
    await user.click(screen.getByRole('button', { name: '试算流量分配比例' }));
    expect(
      (await screen.findAllByText('优先级权重与负载权重需为 0–100 之间的合法数值')).length,
    ).toBeGreaterThanOrEqual(1);
    expect(router.callsFor('/api/v1/admin/settings', 'PUT').length).toBe(settingsPutCountBefore);
    expect(router.callsFor('/api/v1/admin/scheduler/simulate', 'POST').length).toBe(simPostCountBefore);
  });

  it('hydrates defaults cleanly when settings payload omits optional nested sections and groups shrink', async () => {
    let emptyGroups = false;
    installFetchMock([
      { method: 'GET', path: '/api/v1/admin/settings', handler: {} },
      {
        method: 'GET',
        path: '/api/v1/admin/groups',
        handler: () => (emptyGroups ? {} : { groups: [createGroupItem({ id: 7, name: 'Temp Pool' })] }),
      },
      { method: 'POST', path: '/api/v1/admin/scheduler/simulate', handler: {} },
    ]);

    const { user, queryClient } = renderWithProviders(<AdminSettingsLogsPage mode="settings" />, {
      token: 'admin-token',
    });

    await waitFor(() => {
      expect((screen.getByLabelText(/运行时日志级别/) as HTMLSelectElement).value).toBe('info');
    });
    expect((screen.getByLabelText('优先级权重') as HTMLInputElement).value).toBe('3.0');
    expect((screen.getByLabelText('负载权重') as HTMLInputElement).value).toBe('2.0');
    expect((screen.getByLabelText(/全局默认 7d 窗口暂停线/) as HTMLInputElement).value).toBe('80');

    // Run simulate returning {} (no accounts field)
    await user.click(screen.getByRole('button', { name: '试算流量分配比例' }));
    expect(await screen.findByText('当前路由池暂无可调度的活跃 OpenAI 账号')).toBeInTheDocument();

    // Groups shrink to empty -> clears simGroupId & simResult (R2-172)
    emptyGroups = true;
    await queryClient.invalidateQueries({ queryKey: ['admin-groups'] });
    expect(await screen.findByText('暂无可用路由池')).toBeInTheDocument();
  });

  it('FE-06: keeps newly saved registration/runtime values during slow refetch (no stale flash-back) and purges channel-monitor snapshots', async () => {
    for (const r of ['3h', '12h', '24h', '3d']) {
      saveSnapshot(`channel-monitor:${r}`, { range: r, cached: true });
    }

    let settingsCalls = 0;
    let resolveSlowRegRefetch!: (res: Response) => void;
    let resolveSlowRuntimeRefetch!: (res: Response) => void;

    const { router } = installFetchMock([
      {
        method: 'GET',
        path: '/api/v1/admin/settings',
        handler: () => {
          settingsCalls += 1;
          if (settingsCalls === 1) return createSettingsPayload();
          if (settingsCalls === 2) {
            return new Promise<Response>((r) => {
              resolveSlowRegRefetch = r;
            });
          }
          return new Promise<Response>((r) => {
            resolveSlowRuntimeRefetch = r;
          });
        },
      },
      { method: 'GET', path: '/api/v1/admin/groups', handler: { groups: [createGroupItem()] } },
      { method: 'PUT', path: '/api/v1/admin/settings/registration', handler: { ok: true } },
      { method: 'PUT', path: '/api/v1/admin/settings', handler: { ok: true } },
    ]);

    const { user } = renderWithProviders(<AdminSettingsLogsPage mode="settings" />, {
      token: 'admin-token',
    });

    const domainsArea = (await screen.findByLabelText(/允许注册的邮箱域名列表/)) as HTMLTextAreaElement;
    await waitFor(() => expect(domainsArea.value).toBe('example.com\ncorp.org'));

    // 1. Registration save: while slow refetch is still pending, textarea must keep new value and NOT flash back to old value
    fireEvent.change(domainsArea, { target: { value: 'fresh.corp.io' } });
    fireEvent.click(screen.getByRole('button', { name: /保存注册域名策略/ }));
    await waitFor(() => expect(resolveSlowRegRefetch).toBeDefined());
    // Double-submit while savingRegRef is locked must be ignored
    fireEvent.submit(domainsArea.closest('form')!);
    expect(router.callsFor('/api/v1/admin/settings/registration', 'PUT')).toHaveLength(1);
    expect(domainsArea.value).toBe('fresh.corp.io');

    await act(async () => {
      resolveSlowRegRefetch(
        new Response(
          JSON.stringify(
            createSettingsPayload({
              registration: { enabled: true, allowed_email_domains: ['fresh.corp.io'] },
            }),
          ),
          { status: 200, headers: { 'content-type': 'application/json' } },
        ),
      );
    });
    expect(await screen.findByText(/企业邮箱注册域名白名单已持久化写入数据库/)).toBeInTheDocument();
    expect(domainsArea.value).toBe('fresh.corp.io');

    // 2. Runtime save: while slow refetch is pending, log_level stays 'debug' (no flash back to 'info') & all 4 snapshots are purged
    const logLevelSelect = screen.getByLabelText(/运行时日志级别/) as HTMLSelectElement;
    await user.selectOptions(logLevelSelect, 'debug');
    fireEvent.click(screen.getByRole('button', { name: '保存并热生效' }));
    await waitFor(() => expect(resolveSlowRuntimeRefetch).toBeDefined());
    expect(logLevelSelect.value).toBe('debug');
    for (const r of ['3h', '12h', '24h', '3d']) {
      expect(loadSnapshot(`channel-monitor:${r}`)).toBeUndefined();
    }

    await act(async () => {
      resolveSlowRuntimeRefetch(
        new Response(JSON.stringify(createSettingsPayload({ log_level: 'debug' })), {
          status: 200,
          headers: { 'content-type': 'application/json' },
        }),
      );
    });
    expect(await screen.findByText(/运行时设置已保存并热生效/)).toBeInTheDocument();
    expect(logLevelSelect.value).toBe('debug');
  });

  it('FE-06 (CR Major-2): preserves new values if follow-up refetch fails and keeps in-flight edits after save starts', async () => {
    let settingsMode: 'initial' | 'fail' | 'slow-stale' = 'initial';
    let resolveSlowRefetch!: (res: Response) => void;

    installFetchMock([
      {
        method: 'GET',
        path: '/api/v1/admin/settings',
        handler: () => {
          if (settingsMode === 'initial') return createSettingsPayload();
          if (settingsMode === 'fail') {
            return apiErrorResponse(503, 'TEMP_UNAVAILABLE', 'refetch failed');
          }
          return new Promise<Response>((r) => {
            resolveSlowRefetch = r;
          });
        },
      },
      { method: 'GET', path: '/api/v1/admin/groups', handler: { groups: [createGroupItem()] } },
      { method: 'PUT', path: '/api/v1/admin/settings/registration', handler: { ok: true } },
      { method: 'PUT', path: '/api/v1/admin/settings', handler: { ok: true } },
    ]);

    const { user } = renderWithProviders(<AdminSettingsLogsPage mode="settings" />, {
      token: 'admin-token',
    });

    const domainsArea = (await screen.findByLabelText(/允许注册的邮箱域名列表/)) as HTMLTextAreaElement;
    await waitFor(() => expect(domainsArea.value).toBe('example.com\ncorp.org'));
    const logLevelSelect = screen.getByLabelText(/运行时日志级别/) as HTMLSelectElement;

    // 1. PUT succeeds, follow-up refetch fails -> both registration and runtime must keep newly saved values
    settingsMode = 'fail';
    fireEvent.change(domainsArea, { target: { value: 'kept-on-refetch-fail.io' } });
    await user.click(screen.getByRole('button', { name: /保存注册域名策略/ }));
    expect(await screen.findByText(/企业邮箱注册域名白名单已持久化写入数据库/)).toBeInTheDocument();
    expect(domainsArea.value).toBe('kept-on-refetch-fail.io');

    await user.selectOptions(logLevelSelect, 'warn');
    await user.click(screen.getByRole('button', { name: '保存并热生效' }));
    expect(await screen.findByText(/运行时设置已保存并热生效/)).toBeInTheDocument();
    expect(logLevelSelect.value).toBe('warn');

    // 2. Edit happens while save/refetch is in-flight -> editSeq advances so refetch MUST NOT overwrite new edit
    settingsMode = 'slow-stale';
    fireEvent.change(domainsArea, { target: { value: 'v1.example.com' } });
    fireEvent.click(screen.getByRole('button', { name: /保存注册域名策略/ }));
    await waitFor(() => expect(resolveSlowRefetch).toBeDefined());

    // User keeps typing a newer draft while refetch is in flight
    fireEvent.change(domainsArea, { target: { value: 'v2-inflight-edit.example.com' } });
    await act(async () => {
      resolveSlowRefetch(
        new Response(
          JSON.stringify(
            createSettingsPayload({
              registration: { enabled: true, allowed_email_domains: ['v1.example.com'] },
            }),
          ),
          { status: 200, headers: { 'content-type': 'application/json' } },
        ),
      );
    });
    expect(domainsArea.value).toBe('v2-inflight-edit.example.com');

    // Same in-flight edit protection for runtime section
    resolveSlowRefetch = undefined as unknown as (res: Response) => void;
    await user.selectOptions(logLevelSelect, 'debug');
    fireEvent.click(screen.getByRole('button', { name: '保存并热生效' }));
    await waitFor(() => expect(resolveSlowRefetch).toBeDefined());
    await user.selectOptions(logLevelSelect, 'error');
    await act(async () => {
      resolveSlowRefetch(
        new Response(JSON.stringify(createSettingsPayload({ log_level: 'debug' })), {
          status: 200,
          headers: { 'content-type': 'application/json' },
        }),
      );
    });
    expect(logLevelSelect.value).toBe('error');
  });
});

describe('AdminSettingsLogsPage (logs mode)', () => {
  afterEach(() => {
    vi.unstubAllGlobals();
  });

  it('REGRESSION: usage tab passes range=all explicitly, preserves ghost select values across narrowed filter_options, paginates, and resets filters', async () => {
    let usageCallCount = 0;
    let returnReducedEntities = false;

    const { router } = installFetchMock([
      {
        method: 'GET',
        path: '/api/v1/admin/users',
        handler: () => ({
          users: returnReducedEntities
            ? []
            : [createAdminUserItem({ id: 2, username: 'Alice', email: 'alice@example.com' })],
        }),
      },
      {
        method: 'GET',
        path: '/api/v1/admin/keys',
        handler: () => ({
          keys: returnReducedEntities
            ? []
            : [createApiKeyItem({ id: 300, name: 'codex-laptop', masked_key: 'sk-abcd…9999' })],
        }),
      },
      {
        method: 'GET',
        path: '/api/v1/admin/accounts',
        handler: () => ({
          accounts: returnReducedEntities ? [] : [createAccountItem({ id: 100, name: 'oa-01' })],
        }),
      },
      {
        method: 'GET',
        path: '/api/v1/admin/groups',
        handler: () => ({
          groups: returnReducedEntities ? [] : [createGroupItem({ id: 1, name: 'Default Pool' })],
        }),
      },
      {
        method: 'GET',
        path: '/api/v1/admin/usage',
        handler: (ctx) => {
          usageCallCount += 1;
          const model = ctx.searchParams.get('model');
          const endpoint = ctx.searchParams.get('endpoint');
          // Narrow each filter's options independently after that filter is chosen
          const narrowModel = Boolean(model);
          const narrowEndpoint = Boolean(endpoint);
          return {
            items: [
              createUsageLogItem({
                id: `u-${usageCallCount}-1`,
                username: 'Alice',
                user_email: 'alice@example.com',
                api_key_name: 'codex-laptop',
                account_name: 'oa-01',
                group_name: 'Default Pool',
                model: 'gpt-5.4',
                stream: true,
              }),
              createUsageLogItem({
                id: `u-${usageCallCount}-2`,
                username: null,
                user_email: null,
                api_key_id: 301,
                api_key_name: null,
                account_id: 101,
                account_name: null,
                group_name: null,
                model: 'gpt-5.3-codex',
                stream: false,
              }),
            ],
            total: 65,
            filter_options: {
              models: narrowModel ? ['gpt-5.3-codex'] : ['gpt-5.4', 'gpt-5.3-codex'],
              endpoints: narrowEndpoint
                ? ['/v1/chat/completions']
                : ['/v1/responses', '/v1/chat/completions'],
            },
          };
        },
      },
    ]);

    const { user, queryClient } = renderWithProviders(<AdminSettingsLogsPage mode="logs" />, {
      token: 'admin-token',
    });

    expect(await screen.findByText('共 65 条记录')).toBeInTheDocument();
    expect(screen.getByText('第 1 / 3 页（共 65 条）')).toBeInTheDocument();
    expect(screen.getByText('#301')).toBeInTheDocument();
    expect(screen.getByText('#101')).toBeInTheDocument();
    const usageTable = screen.getByRole('table', { name: '全局调用明细日志' });
    expect(usageTable.textContent).toContain('流式');
    expect(usageTable.textContent).toContain('非流式');

    // Pagination next & prev
    await user.click(screen.getByRole('button', { name: /下一页/ }));
    await waitFor(() => {
      expect(router.lastCall('/api/v1/admin/usage')?.searchParams.get('page')).toBe('2');
    });
    await user.click(screen.getByRole('button', { name: /上一页/ }));
    await waitFor(() => {
      expect(router.lastCall('/api/v1/admin/usage')?.searchParams.get('page')).toBe('1');
    });

    // Apply all 8 filters including range=all (CRITICAL REGRESSION)
    await user.selectOptions(screen.getByLabelText('用户'), '2');
    await user.selectOptions(screen.getByLabelText('API 密钥'), '300');
    await user.selectOptions(screen.getByLabelText('模型'), 'gpt-5.4');
    await user.selectOptions(screen.getByLabelText('上游账号'), '100');
    await user.selectOptions(screen.getByLabelText('路由分组'), '1');
    await user.selectOptions(screen.getByLabelText('端点'), '/v1/responses');
    await user.selectOptions(screen.getByLabelText('请求类型'), 'false');
    await user.selectOptions(screen.getByLabelText('时间范围'), 'all');

    await waitFor(() => {
      const last = router.lastCall('/api/v1/admin/usage');
      expect(last?.searchParams.get('range')).toBe('all');
      expect(last?.searchParams.get('user_id')).toBe('2');
      expect(last?.searchParams.get('api_key_id')).toBe('300');
      expect(last?.searchParams.get('model')).toBe('gpt-5.4');
      expect(last?.searchParams.get('account_id')).toBe('100');
      expect(last?.searchParams.get('group_id')).toBe('1');
      expect(last?.searchParams.get('endpoint')).toBe('/v1/responses');
      expect(last?.searchParams.get('stream')).toBe('false');
    });

    // CRITICAL REGRESSION: Ghost option preservation for model & endpoint even when narrowed filter_options omit them
    expect((screen.getByLabelText('模型') as HTMLSelectElement).value).toBe('gpt-5.4');
    expect((screen.getByLabelText('端点') as HTMLSelectElement).value).toBe('/v1/responses');

    // Ghost option preservation for user/key/account/group when entity lists shrink after invalidation
    returnReducedEntities = true;
    await queryClient.invalidateQueries({ queryKey: ['admin-users'] });
    await queryClient.invalidateQueries({ queryKey: ['admin-keys'] });
    await queryClient.invalidateQueries({ queryKey: ['admin-accounts'] });
    await queryClient.invalidateQueries({ queryKey: ['admin-groups'] });

    expect(await screen.findByText('已删除或不在列表中的用户 (#2)')).toBeInTheDocument();
    expect(screen.getByText('已删除或不在列表中的密钥 (#300)')).toBeInTheDocument();
    expect(screen.getByText('已删除或不在列表中的账号 (#100)')).toBeInTheDocument();
    expect(screen.getByText('已删除或不在列表中的分组 (#1)')).toBeInTheDocument();

    // Refresh & Reset buttons
    const countBeforeRefresh = router.callsFor('/api/v1/admin/usage').length;
    await user.click(screen.getByRole('button', { name: '刷新' }));
    await waitFor(() => {
      expect(router.callsFor('/api/v1/admin/usage').length).toBeGreaterThan(countBeforeRefresh);
    });

    await user.click(screen.getByRole('button', { name: '重置' }));
    await waitFor(() => {
      const last = router.lastCall('/api/v1/admin/usage');
      expect(last?.searchParams.get('range')).toBe('7d');
      expect(last?.searchParams.get('user_id')).toBeNull();
      expect(last?.searchParams.get('model')).toBeNull();
    });
  });

  it('REGRESSION: errors tab filters by range=all and status_code, paginates, shows error fallback & detail priority; audit tab filters by action, renders detail variants, and paginates', async () => {
    const { router } = installFetchMock([
      { method: 'GET', path: '/api/v1/admin/users', handler: { users: [] } },
      { method: 'GET', path: '/api/v1/admin/keys', handler: { keys: [] } },
      { method: 'GET', path: '/api/v1/admin/accounts', handler: { accounts: [] } },
      { method: 'GET', path: '/api/v1/admin/groups', handler: { groups: [] } },
      { method: 'GET', path: '/api/v1/admin/usage', handler: { items: [], total: 0 } },
      {
        method: 'GET',
        path: '/api/v1/admin/errors',
        handler: {
          items: [
            createErrorLogItem({
              id: 'err-1',
              status_code: 502,
              error_phase: 'upstream',
              endpoint: '/v1/responses',
              model: 'gpt-5.4',
              internal_message: 'raw upstream TLS reset',
              user_safe_message: 'Upstream error',
            }),
            createErrorLogItem({
              id: 'err-2',
              status_code: 429,
              error_phase: '',
              category: 'rate_limit',
              endpoint: '',
              model: null,
              internal_message: undefined,
              user_safe_message: 'Rate limit exceeded',
            }),
            createErrorLogItem({
              id: 'err-3',
              status_code: 500,
              error_phase: '',
              category: '',
              internal_message: undefined,
              user_safe_message: undefined,
              message: undefined,
            }),
          ],
          total: 120,
        },
      },
      {
        method: 'GET',
        path: '/api/v1/admin/audit-logs',
        handler: {
          items: [
            createAuditLogItem({
              id: 1,
              actor_email: 'admin@example.com',
              action: 'settings.update',
              target_type: 'settings',
              target_id: 'global',
              detail: {
                log_level: 'debug',
                nested: { top_k: 4 },
                nullable: null,
              },
            }),
            createAuditLogItem({
              id: 2,
              actor_email: '',
              action: 'user.delete',
              target_type: 'user',
              target_id: '42',
              detail: 'plain detail text',
            }),
            createAuditLogItem({
              id: 3,
              actor_email: 'ops@example.com',
              action: 'key.revoke',
              target_type: 'api_key',
              target_id: '7',
              detail: null,
            }),
          ],
          total: 110,
        },
      },
    ]);

    const { user } = renderWithProviders(<AdminSettingsLogsPage mode="logs" />, {
      token: 'admin-token',
    });

    // Empty usage state
    expect(await screen.findByText('暂无匹配的调用记录')).toBeInTheDocument();

    // Switch to Errors Tab
    await user.click(screen.getByRole('button', { name: '异常诊断' }));
    expect(await screen.findByText('raw upstream TLS reset')).toBeInTheDocument();
    expect(screen.getByText('Rate limit exceeded')).toBeInTheDocument();
    expect(screen.getByText('502 · upstream')).toBeInTheDocument();
    expect(screen.getByText('429 · rate_limit')).toBeInTheDocument();
    expect(screen.getByText('500 · error')).toBeInTheDocument();
    expect(screen.getByText('第 1 / 3 页（共 120 条）')).toBeInTheDocument();

    // Pagination on Errors Tab
    await user.click(screen.getByRole('button', { name: /下一页/ }));
    await waitFor(() => {
      expect(router.lastCall('/api/v1/admin/errors')?.searchParams.get('page')).toBe('2');
    });
    await user.click(screen.getByRole('button', { name: /上一页/ }));

    // Filter errors by range=all and status_code=429 (CRITICAL REGRESSION)
    await user.selectOptions(screen.getByLabelText('按错误时间范围筛选'), 'all');
    await user.selectOptions(screen.getByLabelText('按状态码筛选'), '429');
    await waitFor(() => {
      const last = router.lastCall('/api/v1/admin/errors');
      expect(last?.searchParams.get('range')).toBe('all');
      expect(last?.searchParams.get('status_code')).toBe('429');
    });

    // Refresh errors tab
    const errCountBefore = router.callsFor('/api/v1/admin/errors').length;
    await user.click(screen.getByRole('button', { name: '刷新' }));
    await waitFor(() => {
      expect(router.callsFor('/api/v1/admin/errors').length).toBeGreaterThan(errCountBefore);
    });

    // Switch to Audit Tab
    await user.click(screen.getByRole('button', { name: '管理审计' }));
    expect(await screen.findByText('settings.update (settings:global)')).toBeInTheDocument();
    expect(screen.getByText('{"top_k":4}')).toBeInTheDocument();
    expect(screen.getByText('plain detail text')).toBeInTheDocument();
    expect(screen.getByText('第 1 / 3 页（共 110 条）')).toBeInTheDocument();

    // Pagination on Audit Tab
    await user.click(screen.getByRole('button', { name: /下一页/ }));
    await waitFor(() => {
      expect(router.lastCall('/api/v1/admin/audit-logs')?.searchParams.get('page')).toBe('2');
    });
    await user.click(screen.getByRole('button', { name: /上一页/ }));

    // Filter audit by action (CRITICAL REGRESSION)
    const actionInput = screen.getByLabelText('按审计动作过滤');
    await user.type(actionInput, ' settings.update ');
    await waitFor(() => {
      expect(router.lastCall('/api/v1/admin/audit-logs')?.searchParams.get('action')).toBe(
        'settings.update',
      );
    });

    const auditCountBefore = router.callsFor('/api/v1/admin/audit-logs').length;
    await user.click(screen.getByRole('button', { name: '刷新' }));
    await waitFor(() => {
      expect(router.callsFor('/api/v1/admin/audit-logs').length).toBeGreaterThan(auditCountBefore);
    });
  });

  it('handles error states and empty states across usage, errors, and audit tabs', async () => {
    const { router } = installFetchMock([
      { method: 'GET', path: '/api/v1/admin/users', handler: { users: [] } },
      { method: 'GET', path: '/api/v1/admin/keys', handler: { keys: [] } },
      { method: 'GET', path: '/api/v1/admin/accounts', handler: { accounts: [] } },
      { method: 'GET', path: '/api/v1/admin/groups', handler: { groups: [] } },
      { method: 'GET', path: '/api/v1/admin/usage', handler: apiErrorResponse(500, 'ERR', '调用表超时') },
      { method: 'GET', path: '/api/v1/admin/errors', handler: apiErrorResponse(500, 'ERR', '异常表超时') },
      { method: 'GET', path: '/api/v1/admin/audit-logs', handler: apiErrorResponse(500, 'ERR', '审计表超时') },
    ]);

    const { user } = renderWithProviders(<AdminSettingsLogsPage mode="logs" />, {
      token: 'admin-token',
    });

    // Usage error -> retry -> empty
    expect(await screen.findByText(/加载调用记录失败：调用表超时/)).toBeInTheDocument();
    router.get('/api/v1/admin/usage', { items: [], total: 0 });
    await user.click(screen.getByRole('button', { name: '重试' }));
    expect(await screen.findByText('暂无匹配的调用记录')).toBeInTheDocument();

    // Errors error -> retry -> empty
    await user.click(screen.getByRole('button', { name: '异常诊断' }));
    expect(await screen.findByText(/加载异常诊断失败：异常表超时/)).toBeInTheDocument();
    router.get('/api/v1/admin/errors', { items: [], total: 0 });
    await user.click(screen.getByRole('button', { name: '重试' }));
    expect(await screen.findByText('暂无异常记录')).toBeInTheDocument();

    // Audit error -> retry -> empty
    await user.click(screen.getByRole('button', { name: '管理审计' }));
    expect(await screen.findByText(/加载审计日志失败：审计表超时/)).toBeInTheDocument();
    router.get('/api/v1/admin/audit-logs', { items: [], total: 0 });
    await user.click(screen.getByRole('button', { name: '重试' }));
    expect(await screen.findByText('暂无审计日志')).toBeInTheDocument();
  });

  it('handles non-Error log failures, sparse usage items, missing items arrays, and auto-clamps pages across all 3 tabs', async () => {
    let usageMode: 'page2' | 'shrink' | 'nonError' | 'emptyObj' = 'page2';
    let errMode: 'page2' | 'shrink' | 'nonError' | 'emptyObj' = 'page2';
    let auditMode: 'page2' | 'shrink' | 'nonError' | 'emptyObj' = 'page2';

    const mockFetch = vi.fn(async (input: RequestInfo | URL) => {
      const url = typeof input === 'string' ? input : input.toString();
      if (url.includes('/api/v1/admin/users') || url.includes('/api/v1/admin/keys') || url.includes('/api/v1/admin/accounts') || url.includes('/api/v1/admin/groups')) {
        return new Response(JSON.stringify({}), { status: 200, headers: { 'content-type': 'application/json' } });
      }
      if (url.includes('/api/v1/admin/usage')) {
        if (usageMode === 'nonError') throw 'usage-raw-fail';
        if (usageMode === 'emptyObj') return new Response(JSON.stringify({}), { status: 200, headers: { 'content-type': 'application/json' } });
        const sparse = createUsageLogItem({
          id: 'sp-1',
          api_key_id: undefined as unknown as number,
          api_key_name: null,
          account_id: undefined,
          account_name: null,
          model: '',
          input_tokens: undefined as unknown as number,
          cache_read_tokens: undefined as unknown as number,
          output_tokens: undefined as unknown as number,
          actual_cost: undefined as unknown as string,
        });
        return new Response(
          JSON.stringify({ items: [sparse], total: usageMode === 'page2' ? 65 : 1 }),
          { status: 200, headers: { 'content-type': 'application/json' } },
        );
      }
      if (url.includes('/api/v1/admin/errors')) {
        if (errMode === 'nonError') throw 'err-raw-fail';
        if (errMode === 'emptyObj') return new Response(JSON.stringify({}), { status: 200, headers: { 'content-type': 'application/json' } });
        return new Response(
          JSON.stringify({ items: [createErrorLogItem({ id: 'e-1' })], total: errMode === 'page2' ? 110 : 1 }),
          { status: 200, headers: { 'content-type': 'application/json' } },
        );
      }
      if (url.includes('/api/v1/admin/audit-logs')) {
        if (auditMode === 'nonError') throw 'audit-raw-fail';
        if (auditMode === 'emptyObj') return new Response(JSON.stringify({}), { status: 200, headers: { 'content-type': 'application/json' } });
        return new Response(
          JSON.stringify({ items: [createAuditLogItem({ id: 9 })], total: auditMode === 'page2' ? 110 : 1 }),
          { status: 200, headers: { 'content-type': 'application/json' } },
        );
      }
      return new Response(JSON.stringify({}), { status: 200, headers: { 'content-type': 'application/json' } });
    });
    vi.stubGlobal('fetch', mockFetch);

    const { user, queryClient } = renderWithProviders(<AdminSettingsLogsPage mode="logs" />, {
      token: 'admin-token',
    });

    // Usage tab: page 2 -> shrink triggers clamp to page 1 -> emptyObj -> nonError
    expect(await screen.findByText('第 1 / 3 页（共 65 条）')).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: /下一页/ }));
    expect(await screen.findByText('第 2 / 3 页（共 65 条）')).toBeInTheDocument();
    usageMode = 'shrink';
    await queryClient.invalidateQueries({ queryKey: ['admin-usage'] });
    expect(await screen.findByText('共 1 条记录')).toBeInTheDocument();
    usageMode = 'emptyObj';
    await queryClient.invalidateQueries({ queryKey: ['admin-usage'] });
    expect(await screen.findByText('暂无匹配的调用记录')).toBeInTheDocument();
    usageMode = 'nonError';
    await queryClient.resetQueries({ queryKey: ['admin-usage'] });
    expect(await screen.findByText(/加载调用记录失败：请重试/)).toBeInTheDocument();

    // Errors tab: page 2 -> shrink triggers clamp -> emptyObj -> nonError
    await user.click(screen.getByRole('button', { name: '异常诊断' }));
    expect(await screen.findByText('第 1 / 3 页（共 110 条）')).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: /下一页/ }));
    expect(await screen.findByText('第 2 / 3 页（共 110 条）')).toBeInTheDocument();
    errMode = 'shrink';
    await queryClient.invalidateQueries({ queryKey: ['admin-errors'] });
    expect(await screen.findByText('共 1 条')).toBeInTheDocument();
    errMode = 'emptyObj';
    await queryClient.invalidateQueries({ queryKey: ['admin-errors'] });
    expect(await screen.findByText('暂无异常记录')).toBeInTheDocument();
    errMode = 'nonError';
    await queryClient.resetQueries({ queryKey: ['admin-errors'] });
    expect(await screen.findByText(/加载异常诊断失败：请重试/)).toBeInTheDocument();

    // Audit tab: page 2 -> shrink triggers clamp -> emptyObj -> nonError
    await user.click(screen.getByRole('button', { name: '管理审计' }));
    expect(await screen.findByText('第 1 / 3 页（共 110 条）')).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: /下一页/ }));
    expect(await screen.findByText('第 2 / 3 页（共 110 条）')).toBeInTheDocument();
    auditMode = 'shrink';
    await queryClient.invalidateQueries({ queryKey: ['admin-audit'] });
    expect(await screen.findByText('共 1 条')).toBeInTheDocument();
    auditMode = 'emptyObj';
    await queryClient.invalidateQueries({ queryKey: ['admin-audit'] });
    expect(await screen.findByText('暂无审计日志')).toBeInTheDocument();
    auditMode = 'nonError';
    await queryClient.resetQueries({ queryKey: ['admin-audit'] });
    expect(await screen.findByText(/加载审计日志失败：请重试/)).toBeInTheDocument();
  });

  it('FE-09: debounces audit action filter input by 300ms so rapid typing fires only one request', async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    try {
      const { router } = installFetchMock([
        { method: 'GET', path: '/api/v1/admin/users', handler: { users: [] } },
        { method: 'GET', path: '/api/v1/admin/keys', handler: { keys: [] } },
        { method: 'GET', path: '/api/v1/admin/accounts', handler: { accounts: [] } },
        { method: 'GET', path: '/api/v1/admin/groups', handler: { groups: [] } },
        { method: 'GET', path: '/api/v1/admin/usage', handler: { items: [], total: 0 } },
        { method: 'GET', path: '/api/v1/admin/audit-logs', handler: { items: [], total: 0 } },
      ]);

      renderWithProviders(<AdminSettingsLogsPage mode="logs" />, { token: 'admin-token' });
      fireEvent.click(screen.getByRole('button', { name: '管理审计' }));
      await waitFor(() => expect(router.callsFor('/api/v1/admin/audit-logs')).toHaveLength(1));

      const input = screen.getByLabelText('按审计动作过滤');
      // Type 5 consecutive characters within <300ms
      for (const partial of ['u', 'us', 'use', 'user', 'user.']) {
        fireEvent.change(input, { target: { value: partial } });
        await vi.advanceTimersByTimeAsync(40);
      }
      // Still within debounce window -> zero extra requests fired
      expect(router.callsFor('/api/v1/admin/audit-logs')).toHaveLength(1);

      // Cross 300ms threshold -> fires exactly 1 debounced query with final value
      await vi.advanceTimersByTimeAsync(310);
      await waitFor(() => expect(router.callsFor('/api/v1/admin/audit-logs')).toHaveLength(2));
      expect(router.lastCall('/api/v1/admin/audit-logs')?.searchParams.get('action')).toBe('user.');
    } finally {
      vi.useRealTimers();
    }
  });

  it('includes trace log_level option and deduplicates synchronous runSimulation double-clicks', async () => {
    let resolveSim!: (res: Response) => void;
    const { router } = installFetchMock([
      {
        method: 'GET',
        path: '/api/v1/admin/settings',
        handler: {
          log_level: 'trace',
          registration: { enabled: true, allowed_email_domains: ['example.com'] },
          scheduler: { weighted_enabled: true, weight_priority: 3, weight_load: 2 },
        },
      },
      {
        method: 'GET',
        path: '/api/v1/admin/groups',
        handler: { groups: [createGroupItem({ id: 1, name: 'Default' })] },
      },
      {
        method: 'POST',
        path: '/api/v1/admin/scheduler/simulate',
        handler: () =>
          new Promise<Response>((r) => {
            resolveSim = r;
          }),
      },
    ]);

    renderWithProviders(<AdminSettingsLogsPage mode="settings" />, { token: 'admin-token' });
    const logSelect = (await screen.findByLabelText(/运行时日志级别/)) as HTMLSelectElement;
    await waitFor(() => expect(logSelect.value).toBe('trace'));
    expect(within(logSelect).getByRole('option', { name: 'trace' })).toBeInTheDocument();

    const simBtn = screen.getByRole('button', { name: '试算流量分配比例' });
    fireEvent.click(simBtn);
    fireEvent.click(simBtn);
    await waitFor(() => expect(resolveSim).toBeDefined());
    expect(router.callsFor('/api/v1/admin/scheduler/simulate', 'POST')).toHaveLength(1);

    await act(async () => {
      resolveSim(
        new Response(
          JSON.stringify({
            accounts: [
              { account_id: 1, account_name: 'acc-1', priority: 1, probability: 1, load_rate: 0.1 },
            ],
          }),
          { status: 200, headers: { 'content-type': 'application/json' } },
        ),
      );
    });
    expect(await screen.findByText(/acc-1 \(P1\)/)).toBeInTheDocument();
  });
});
