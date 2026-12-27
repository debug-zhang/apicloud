import { fireEvent, screen, waitFor } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { setStoredToken } from '../../../api/client';
import { AdminOverviewPage } from '../../../pages/AdminOverviewPage';
import {
  apiErrorResponse,
  createTestQueryClient,
  installFetchMock,
  renderWithProviders,
} from '../../../test/testUtils';

function createOverviewPayload(overrides: Record<string, unknown> = {}) {
  return {
    counts: {
      users: 42,
      teams: 5,
      api_keys: 18,
      groups: 3,
      proxies: 4,
      accounts_total: 10,
      accounts_active: 8,
      accounts_quota_paused: 1,
      accounts_error: 1,
      ...((overrides.counts as Record<string, unknown>) ?? {}),
    },
    last_24h: {
      requests: 12500,
      errors: 12,
      total_tokens: 9_800_000,
      real_tokens: 4_200_000,
      actual_cost: '128.45',
      avg_ttft_ms: 420,
      ...((overrides.last_24h as Record<string, unknown>) ?? {}),
    },
    registration_domains_configured:
      overrides.registration_domains_configured !== undefined
        ? Boolean(overrides.registration_domains_configured)
        : true,
  };
}

describe('AdminOverviewPage', () => {
  afterEach(() => {
    vi.useRealTimers();
    vi.unstubAllGlobals();
  });

  it('renders loading skeleton and skips fetch when no token is stored', async () => {
    const { router } = installFetchMock([
      { method: 'GET', path: '/api/v1/admin/overview', handler: createOverviewPayload() },
    ]);

    const { container } = renderWithProviders(
      <AdminOverviewPage onNavigate={vi.fn()} />,
      { token: null },
    );

    expect(container.querySelector('.g-skeleton')).toBeInTheDocument();
    expect(screen.getByLabelText('正在加载内容')).toHaveAttribute('aria-busy', 'true');
    await new Promise((r) => setTimeout(r, 20));
    expect(router.callsFor('/api/v1/admin/overview')).toHaveLength(0);
  });

  it('renders error fallback with Error message and recovers on retry', async () => {
    let attempt = 0;
    const { router } = installFetchMock([
      {
        method: 'GET',
        path: '/api/v1/admin/overview',
        handler: () => {
          attempt += 1;
          if (attempt === 1) {
            return apiErrorResponse(500, 'DB_POOL_EXHAUSTED', '数据库连接池耗尽');
          }
          return createOverviewPayload();
        },
      },
    ]);

    const { user } = renderWithProviders(<AdminOverviewPage onNavigate={vi.fn()} />, {
      token: 'admin-jwt-token',
    });

    expect(await screen.findByText('加载平台全局概览失败')).toBeInTheDocument();
    expect(screen.getByText('数据库连接池耗尽')).toBeInTheDocument();

    await user.click(screen.getByRole('button', { name: '重试' }));
    expect(await screen.findByText('平台全局概览')).toBeInTheDocument();
    expect(screen.getByText('8 / 10')).toBeInTheDocument();
    expect(router.callsFor('/api/v1/admin/overview')).toHaveLength(2);
  });

  it('renders default error message when query fails with a non-Error value', async () => {
    const mockFetch = vi.fn().mockRejectedValue('network-down-string');
    vi.stubGlobal('fetch', mockFetch);

    renderWithProviders(<AdminOverviewPage onNavigate={vi.fn()} />, {
      token: 'admin-jwt-token',
    });

    expect(await screen.findByText('加载平台全局概览失败')).toBeInTheDocument();
    expect(screen.getByText('服务暂时不可达，请稍后重试')).toBeInTheDocument();
  });

  it('renders full KPI cards, hides cold-start banners when configured, and triggers quick actions', async () => {
    const onNavigate = vi.fn();
    installFetchMock([
      { method: 'GET', path: '/api/v1/admin/overview', handler: createOverviewPayload() },
    ]);

    const { user } = renderWithProviders(<AdminOverviewPage onNavigate={onNavigate} />, {
      token: 'admin-jwt-token',
    });

    expect(await screen.findByText('平台全局概览')).toBeInTheDocument();
    expect(screen.getByText('8 / 10')).toBeInTheDocument();
    expect(screen.getByText('配额暂停 1 · 异常 1')).toBeInTheDocument();
    expect(screen.getByText('12.5K')).toBeInTheDocument();
    expect(screen.getByText(/错误 12 · 均值 TTFT 420ms/)).toBeInTheDocument();
    expect(screen.getByText('$128.45')).toBeInTheDocument();
    expect(screen.getByText('Tokens 9.80M')).toBeInTheDocument();
    expect(screen.getByText('5 / 42 / 18')).toBeInTheDocument();
    expect(screen.getByText('路由池 3 · 出口代理 4')).toBeInTheDocument();

    // No cold-start banner or checklist when all prerequisites are met
    expect(screen.queryByText(/尚未配置企业邮箱注册域名白名单/)).not.toBeInTheDocument();
    expect(screen.queryByText('初始化部署检查清单')).not.toBeInTheDocument();

    // Quick governance buttons
    await user.click(screen.getByRole('button', { name: /系统设置与调度/ }));
    await user.click(screen.getByRole('button', { name: /团队与 TL 管理/ }));
    await user.click(screen.getByRole('button', { name: /OpenAI 账号池/ }));
    await user.click(screen.getByRole('button', { name: /代理与出口 IP/ }));

    expect(onNavigate.mock.calls.map((c) => c[0])).toEqual([
      'admin-settings',
      'admin-teams',
      'admin-accounts',
      'admin-proxies',
    ]);
  });

  it('renders cold-start fail-closed alert, checklist navigation, and zero-traffic TTFT dash', async () => {
    const onNavigate = vi.fn();
    installFetchMock([
      {
        method: 'GET',
        path: '/api/v1/admin/overview',
        handler: createOverviewPayload({
          registration_domains_configured: false,
          counts: {
            users: 1,
            teams: 0,
            api_keys: 0,
            groups: 1,
            proxies: 0,
            accounts_total: 0,
            accounts_active: 0,
            accounts_quota_paused: 0,
            accounts_error: 0,
          },
          last_24h: {
            requests: 0,
            errors: 0,
            total_tokens: 0,
            real_tokens: 0,
            actual_cost: '0',
            avg_ttft_ms: 0,
          },
        }),
      },
    ]);

    const { user } = renderWithProviders(<AdminOverviewPage onNavigate={onNavigate} />, {
      token: 'admin-jwt-token',
    });

    expect(await screen.findByText(/尚未配置企业邮箱注册域名白名单/)).toBeInTheDocument();
    expect(screen.getByText(/错误 0 · 均值 TTFT —/)).toBeInTheDocument();
    expect(screen.getByText('初始化部署检查清单')).toBeInTheDocument();

    await user.click(screen.getByRole('button', { name: '前往配置注册域名' }));
    await user.click(screen.getByRole('button', { name: /1\. 配置允许注册的企业邮箱域名/ }));
    await user.click(screen.getByRole('button', { name: /2\. 接入至少 1 个 OpenAI OAuth 账号/ }));
    await user.click(screen.getByRole('button', { name: /3\. 创建团队并绑定默认路由池/ }));

    expect(onNavigate.mock.calls.map((c) => c[0])).toEqual([
      'admin-settings',
      'admin-settings',
      'admin-accounts',
      'admin-teams',
    ]);
  });

  it('shows partial cold-start checklist green icons when domains and accounts exist but teams=0', async () => {
    installFetchMock([
      {
        method: 'GET',
        path: '/api/v1/admin/overview',
        handler: createOverviewPayload({
          registration_domains_configured: true,
          counts: { teams: 0, accounts_total: 2, accounts_active: 2 },
        }),
      },
    ]);

    renderWithProviders(<AdminOverviewPage onNavigate={vi.fn()} />, {
      token: 'admin-jwt-token',
    });

    expect(await screen.findByText('初始化部署检查清单')).toBeInTheDocument();
    expect(screen.queryByText(/尚未配置企业邮箱注册域名白名单/)).not.toBeInTheDocument();

    const step1 = screen.getByRole('button', { name: /1\. 配置允许注册的企业邮箱域名/ });
    const step2 = screen.getByRole('button', { name: /2\. 接入至少 1 个 OpenAI OAuth 账号/ });
    const step3 = screen.getByRole('button', { name: /3\. 创建团队并绑定默认路由池/ });
    expect(step1.querySelector('svg')?.getAttribute('class')).toContain('sem-green');
    expect(step2.querySelector('svg')?.getAttribute('class')).toContain('sem-green');
    expect(step3.querySelector('svg')?.getAttribute('class')).toContain('text-tertiary');
  });

  it('shows green team checklist icon when teams>0 while registration domains are not configured', async () => {
    installFetchMock([
      {
        method: 'GET',
        path: '/api/v1/admin/overview',
        handler: createOverviewPayload({
          registration_domains_configured: false,
          counts: { teams: 2, accounts_total: 0, accounts_active: 0 },
        }),
      },
    ]);

    renderWithProviders(<AdminOverviewPage onNavigate={vi.fn()} />, {
      token: 'admin-jwt-token',
    });

    expect(await screen.findByText('初始化部署检查清单')).toBeInTheDocument();
    const step3 = screen.getByRole('button', { name: /3\. 创建团队并绑定默认路由池/ });
    expect(step3.querySelector('svg')?.getAttribute('class')).toContain('sem-green');
  });

  it('shows stale-snapshot alert banner when background refresh fails and recovers on immediate retry', async () => {
    let mode: 'ok' | 'err' | 'nonError' = 'ok';
    const mockFetch = vi.fn(async (input: RequestInfo | URL) => {
      const url = typeof input === 'string' ? input : input.toString();
      if (url.includes('/api/v1/admin/overview')) {
        if (mode === 'err') {
          return apiErrorResponse(503, 'UPSTREAM_BUSY', '网关轮询超时');
        }
        if (mode === 'nonError') {
          throw 'raw-non-error-failure';
        }
        return new Response(JSON.stringify(createOverviewPayload()), {
          status: 200,
          headers: { 'content-type': 'application/json' },
        });
      }
      return apiErrorResponse(404, 'NOT_FOUND', 'not found');
    });
    vi.stubGlobal('fetch', mockFetch);

    const { user } = renderWithProviders(<AdminOverviewPage onNavigate={vi.fn()} />, {
      token: 'admin-jwt-token',
    });

    expect(await screen.findByText('平台全局概览')).toBeInTheDocument();

    // Refresh fails with ApiError (Error instance)
    mode = 'err';
    await user.click(screen.getByRole('button', { name: '刷新' }));
    const alert = await screen.findByRole('alert');
    expect(alert).toHaveTextContent('最新轮询失败，当前展示最近一次缓存快照（网关轮询超时）');

    // Refresh fails with non-Error value to cover fallback message branch
    mode = 'nonError';
    await user.click(screen.getByRole('button', { name: '立即重试' }));
    await waitFor(() => {
      expect(screen.getByRole('alert')).toHaveTextContent('网络异常');
    });

    // Retry succeeds and clears banner
    mode = 'ok';
    await user.click(screen.getByRole('button', { name: '立即重试' }));
    await waitFor(() => {
      expect(screen.queryByRole('alert')).not.toBeInTheDocument();
    });
  });

  it('evaluates refetchInterval callback for both logged-in and logged-out states', async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    const { router } = installFetchMock([
      { method: 'GET', path: '/api/v1/admin/overview', handler: createOverviewPayload() },
    ]);

    const qc = createTestQueryClient();
    renderWithProviders(<AdminOverviewPage onNavigate={vi.fn()} />, {
      token: 'admin-jwt-token',
      queryClient: qc,
    });

    await waitFor(() => {
      expect(screen.getByText('平台全局概览')).toBeInTheDocument();
    });
    expect(router.callsFor('/api/v1/admin/overview')).toHaveLength(1);

    // Advance 30s with token present -> interval triggers refetch
    await vi.advanceTimersByTimeAsync(30_100);
    await waitFor(() => {
      expect(router.callsFor('/api/v1/admin/overview').length).toBeGreaterThanOrEqual(2);
    });

    // Clear token -> trigger one refetch so TanStack Query re-evaluates refetchInterval -> false
    setStoredToken(null);
    fireEvent.click(screen.getByRole('button', { name: '刷新' }));
    await vi.advanceTimersByTimeAsync(100);
    const countAfterTokenCleared = router.callsFor('/api/v1/admin/overview').length;
    await vi.advanceTimersByTimeAsync(65_000);
    expect(router.callsFor('/api/v1/admin/overview').length).toBe(countAfterTokenCleared);
  });

  it('shows spinning refresh icon while background refetch is in flight', async () => {
    let first = true;
    installFetchMock([
      {
        method: 'GET',
        path: '/api/v1/admin/overview',
        handler: () => {
          if (first) {
            first = false;
            return createOverviewPayload();
          }
          return { delayMs: 120, body: createOverviewPayload() };
        },
      },
    ]);

    const { user } = renderWithProviders(<AdminOverviewPage onNavigate={vi.fn()} />, {
      token: 'admin-jwt-token',
    });

    expect(await screen.findByText('平台全局概览')).toBeInTheDocument();
    const refreshBtn = screen.getByRole('button', { name: '刷新' });
    await user.click(refreshBtn);

    await waitFor(() => {
      expect(refreshBtn.querySelector('svg')?.getAttribute('class')).toContain('animate-spin');
    });
    await waitFor(() => {
      expect(refreshBtn.querySelector('svg')?.getAttribute('class')).not.toContain('animate-spin');
    });
  });
});
