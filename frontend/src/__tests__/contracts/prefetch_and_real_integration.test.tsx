import { act, render, screen, waitFor } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { QueryClientProvider } from '@tanstack/react-query';
import { describe, expect, it, vi } from 'vitest';
import type { ReactElement } from 'react';
import { setStoredToken } from '../../api/client';
import { ToastProvider } from '../../components/ToastProvider';
import { AdminAccountsPage } from '../../pages/AdminAccountsPage';
import { AdminKeysGroupsProxiesPage } from '../../pages/AdminKeysGroupsProxiesPage';
import { AdminOverviewPage } from '../../pages/AdminOverviewPage';
import { AdminSettingsLogsPage } from '../../pages/AdminSettingsLogsPage';
import { AdminTeamsUsersPage } from '../../pages/AdminTeamsUsersPage';
import { MemberDashboardPage } from '../../pages/MemberDashboardPage';
import { MemberKeysPage } from '../../pages/MemberKeysPage';
import { MemberUsageErrorsPage } from '../../pages/MemberUsageErrorsPage';
import { OnboardingTeamPage } from '../../pages/OnboardingTeamPage';
import { ProfilePage } from '../../pages/ProfilePage';
import { RegisterPage } from '../../pages/RegisterPage';
import { StatusPage } from '../../pages/StatusPage';
import { TeamPortalPage } from '../../pages/TeamPortalPage';
import { prefetchRouteData } from '../../utils/prefetch';
import type { UserProfile } from '../../types';
import {
  createAccountItem,
  createAdminUser,
  createAdminUserItem,
  createApiKeyItem,
  createChannelMonitorResponse,
  createDeferred,
  createErrorLogItem,
  createGroupItem,
  createMemberUser,
  createOnboardingMemberUser,
  createProdLikeQueryClient,
  createProxyItem,
  createPublicSettings,
  createTeamItem,
  createTeamMemberItem,
  createTeamOverview,
  createTlUser,
  createUsageLogItem,
  installFetchMock,
  jsonResponse,
} from '../../test/testUtils';

function installCompleteStrictBackend() {
  return installFetchMock(
    [
      {
        method: 'GET',
        path: '/api/v1/public/channel-monitor',
        handler: () => createChannelMonitorResponse({ range: '3h' }),
      },
      {
        method: 'GET',
        path: '/api/v1/settings/public',
        handler: () => createPublicSettings(),
      },
      {
        method: 'GET',
        path: '/api/v1/teams/joinable',
        handler: () => ({ teams: [createTeamItem()] }),
      },
      {
        method: 'GET',
        path: '/api/v1/me/dashboard',
        handler: () => ({
          profile: createMemberUser(),
          today: {
            requests: 10,
            total_tokens: 1000,
            cache_read_tokens: 600,
            actual_cost: '0.12',
            avg_duration_ms: 350,
          },
          total: {
            requests: 50,
            total_tokens: 5000,
            actual_cost: '0.60',
            lifetime_cost: '1.20',
            window_days: 30,
          },
          daily_usage: [],
          model_stats: [],
        }),
      },
      {
        method: 'GET',
        path: '/api/v1/me/keys',
        handler: () => ({ keys: [createApiKeyItem()] }),
      },
      {
        method: 'GET',
        path: '/api/v1/me/groups',
        handler: () => ({ groups: [createGroupItem()] }),
      },
      {
        method: 'GET',
        path: '/api/v1/me/usage',
        handler: () => ({
          items: [createUsageLogItem()],
          total: 1,
          filter_options: { models: ['gpt-5.3-codex'], endpoints: ['/v1/responses'] },
        }),
      },
      {
        method: 'GET',
        path: '/api/v1/me/errors',
        handler: () => ({ items: [createErrorLogItem()], total: 1 }),
      },
      {
        method: 'GET',
        path: /^\/api\/v1\/team\/\d+\/overview$/,
        handler: () => createTeamOverview(),
      },
      {
        method: 'GET',
        path: /^\/api\/v1\/team\/\d+\/members$/,
        handler: () => ({ members: [createTeamMemberItem()] }),
      },
      {
        method: 'GET',
        path: /^\/api\/v1\/team\/\d+\/keys$/,
        handler: () => ({ keys: [createApiKeyItem()] }),
      },
      {
        method: 'GET',
        path: /^\/api\/v1\/team\/\d+\/usage$/,
        handler: () => ({
          items: [createUsageLogItem()],
          total: 1,
          filter_options: { models: ['gpt-5.3-codex'], endpoints: ['/v1/responses'] },
        }),
      },
      {
        method: 'GET',
        path: /^\/api\/v1\/team\/\d+\/errors$/,
        handler: () => ({ items: [createErrorLogItem()], total: 1 }),
      },
      {
        method: 'GET',
        path: '/api/v1/admin/overview',
        handler: () => ({
          counts: {
            users: 10,
            teams: 2,
            api_keys: 5,
            groups: 1,
            proxies: 1,
            accounts_total: 2,
            accounts_active: 2,
            accounts_quota_paused: 0,
            accounts_error: 0,
          },
          last_24h: {
            requests: 100,
            errors: 0,
            total_tokens: 50000,
            real_tokens: 20000,
            actual_cost: '1.25',
            avg_ttft_ms: 350,
          },
          registration_domains_configured: true,
        }),
      },
      {
        method: 'GET',
        path: '/api/v1/admin/teams',
        handler: () => ({ teams: [createTeamItem()] }),
      },
      {
        method: 'GET',
        path: '/api/v1/admin/users',
        handler: () => ({ users: [createAdminUserItem()] }),
      },
      {
        method: 'GET',
        path: '/api/v1/admin/keys',
        handler: () => ({ keys: [createApiKeyItem()] }),
      },
      {
        method: 'GET',
        path: '/api/v1/admin/groups',
        handler: () => ({ groups: [createGroupItem()] }),
      },
      {
        method: 'GET',
        path: '/api/v1/admin/proxies',
        handler: () => ({ proxies: [createProxyItem()] }),
      },
      {
        method: 'GET',
        path: '/api/v1/admin/accounts',
        handler: () => ({ accounts: [createAccountItem()] }),
      },
      {
        method: 'GET',
        path: '/api/v1/admin/settings',
        handler: () => ({
          registration: { enabled: true, allowed_email_domains: ['example.com'] },
          scheduler: {
            weighted_enabled: true,
            weight_priority: 3,
            weight_load: 2,
            adaptive_concurrency_enabled: true,
          },
          quota_auto_pause: { default_threshold_5h: 0, default_threshold_7d: 80 },
          codex_client: {
            enforce_allowed_clients: true,
            enforce_codex_cli_only: false,
            default_fingerprint_mode: 'off',
          },
          curated_monitor_models: ['gpt-5.3-codex'],
          public_status_enabled: true,
          log_level: 'info',
        }),
      },
      {
        method: 'GET',
        path: '/api/v1/admin/usage',
        handler: () => ({
          items: [createUsageLogItem()],
          total: 1,
          filter_options: { models: ['gpt-5.3-codex'], endpoints: ['/v1/responses'] },
        }),
      },
      {
        method: 'GET',
        path: '/api/v1/admin/errors',
        handler: () => ({ items: [], total: 0 }),
      },
      {
        method: 'GET',
        path: '/api/v1/admin/audit-logs',
        handler: () => ({ items: [], total: 0 }),
      },
    ],
    { onUnhandled: 'error' },
  );
}

interface RouteContractCase {
  route: string;
  user: UserProfile | null;
  token: string | null;
  renderPage: () => ReactElement;
}

const member = createMemberUser();
const onboarding = createOnboardingMemberUser();
const tl = createTlUser();
const admin = createAdminUser();

const ROUTE_CASES: RouteContractCase[] = [
  { route: 'status', user: null, token: null, renderPage: () => <StatusPage /> },
  {
    route: 'register',
    user: null,
    token: null,
    renderPage: () => <RegisterPage onSuccess={vi.fn()} onGoLogin={vi.fn()} />,
  },
  {
    route: 'onboarding',
    user: onboarding,
    token: 'tok-onboard',
    renderPage: () => <OnboardingTeamPage user={onboarding} onJoined={vi.fn()} />,
  },
  {
    route: 'me-dashboard',
    user: member,
    token: 'tok-member',
    renderPage: () => (
      <MemberDashboardPage
        onOpenCodexGuide={vi.fn()}
        onGoKeys={vi.fn()}
        onGoOnboarding={vi.fn()}
      />
    ),
  },
  {
    route: 'me-keys',
    user: member,
    token: 'tok-member',
    renderPage: () => <MemberKeysPage user={member} onOpenCodexGuide={vi.fn()} />,
  },
  {
    route: 'me-usage',
    user: member,
    token: 'tok-member',
    renderPage: () => <MemberUsageErrorsPage />,
  },
  {
    route: 'me-profile',
    user: member,
    token: 'tok-member',
    renderPage: () => <ProfilePage user={member} />,
  },
  {
    route: 'team-overview',
    user: tl,
    token: 'tok-tl',
    renderPage: () => <TeamPortalPage key={tl.team!.team_id} teamId={tl.team!.team_id} tab="overview" />,
  },
  {
    route: 'team-members',
    user: tl,
    token: 'tok-tl',
    renderPage: () => <TeamPortalPage key={tl.team!.team_id} teamId={tl.team!.team_id} tab="members" />,
  },
  {
    route: 'team-logs',
    user: tl,
    token: 'tok-tl',
    renderPage: () => <TeamPortalPage key={tl.team!.team_id} teamId={tl.team!.team_id} tab="logs" />,
  },
  {
    route: 'admin-overview',
    user: admin,
    token: 'tok-admin',
    renderPage: () => <AdminOverviewPage onNavigate={vi.fn()} />,
  },
  {
    route: 'admin-teams',
    user: admin,
    token: 'tok-admin',
    renderPage: () => <AdminTeamsUsersPage key="teams" mode="teams" />,
  },
  {
    route: 'admin-users',
    user: admin,
    token: 'tok-admin',
    renderPage: () => <AdminTeamsUsersPage key="users" mode="users" />,
  },
  {
    route: 'admin-keys',
    user: admin,
    token: 'tok-admin',
    renderPage: () => <AdminKeysGroupsProxiesPage key="keys" mode="keys" />,
  },
  {
    route: 'admin-groups',
    user: admin,
    token: 'tok-admin',
    renderPage: () => <AdminKeysGroupsProxiesPage key="groups" mode="groups" />,
  },
  {
    route: 'admin-proxies',
    user: admin,
    token: 'tok-admin',
    renderPage: () => <AdminKeysGroupsProxiesPage key="proxies" mode="proxies" />,
  },
  {
    route: 'admin-accounts',
    user: admin,
    token: 'tok-admin',
    renderPage: () => <AdminAccountsPage onGoSettings={vi.fn()} />,
  },
  {
    route: 'admin-settings',
    user: admin,
    token: 'tok-admin',
    renderPage: () => <AdminSettingsLogsPage key="settings" mode="settings" />,
  },
  {
    route: 'admin-logs',
    user: admin,
    token: 'tok-admin',
    renderPage: () => <AdminSettingsLogsPage key="logs" mode="logs" />,
  },
];

describe('Prefetch zero-extra-request contract & real page integrations', () => {
  it.each(ROUTE_CASES)(
    'triggers 0 extra network requests on mount after prefetchRouteData($route)',
    async ({ route, user, token, renderPage }) => {
      const { router } = installCompleteStrictBackend();
      setStoredToken(token);
      const qc = createProdLikeQueryClient();

      prefetchRouteData(qc, route, user);
      await waitFor(() => {
        const queries = qc.getQueryCache().getAll();
        expect(queries.length).toBeGreaterThan(0);
        expect(queries.every((q) => q.state.fetchStatus === 'idle' && q.state.status === 'success')).toBe(true);
      });

      expect(router.unhandledCalls).toEqual([]);
      router.clearCalls();

      const view = render(
        <QueryClientProvider client={qc}>
          <ToastProvider>{renderPage()}</ToastProvider>
        </QueryClientProvider>,
      );

      // Flush React effects and query observer mounts
      await act(async () => {
        await Promise.resolve();
      });

      expect(
        router.calls.map((c) => `${c.method} ${c.pathname}${c.url.search}`),
        `unexpected extra requests after prefetch for route "${route}"`,
      ).toEqual([]);
      expect(router.unhandledCalls).toEqual([]);
      view.unmount();
    },
  );

  it.each(['errors', 'audit'] as const)(
    'triggers 0 extra network requests on mount for /admin/logs?tab=%s after prefetchRouteData("admin-logs")',
    async (tab) => {
      const { router } = installCompleteStrictBackend();
      setStoredToken('tok-admin');
      const qc = createProdLikeQueryClient();
      window.history.replaceState(null, '', `/admin/logs?tab=${tab}`);
      try {
        prefetchRouteData(qc, 'admin-logs', admin);
        await waitFor(() => {
          const queries = qc.getQueryCache().getAll();
          expect(queries).toHaveLength(1);
          expect(queries[0].state.fetchStatus).toBe('idle');
          expect(queries[0].state.status).toBe('success');
        });
        expect(router.unhandledCalls).toEqual([]);
        router.clearCalls();

        const view = render(
          <QueryClientProvider client={qc}>
            <ToastProvider>
              <AdminSettingsLogsPage key={`logs-${tab}`} mode="logs" />
            </ToastProvider>
          </QueryClientProvider>,
        );
        await act(async () => {
          await Promise.resolve();
        });
        expect(
          router.calls.map((c) => `${c.method} ${c.pathname}${c.url.search}`),
        ).toEqual([]);
        view.unmount();
      } finally {
        window.history.replaceState(null, '', '/');
      }
    },
  );

  it('does not abort or double-fetch on multi-mode hover -> switch (users↔teams, keys↔groups↔proxies, settings↔logs)', async () => {
    const { router } = installCompleteStrictBackend();
    setStoredToken('tok-admin-mm');
    const qc = createProdLikeQueryClient();

    // 1. users -> teams (intercept /admin/groups, uniquely prefetched for admin-teams)
    let groupsCallsForTeams = 0;
    let groupsAbortedForTeams = 0;
    const teamsGroupsDeferred = createDeferred<Response>();
    router.get('/api/v1/admin/groups', (ctx) => {
      groupsCallsForTeams += 1;
      ctx.init?.signal?.addEventListener('abort', () => {
        groupsAbortedForTeams += 1;
      });
      return teamsGroupsDeferred.promise;
    });

    const v1 = render(
      <QueryClientProvider client={qc}>
        <ToastProvider>
          <AdminTeamsUsersPage key="users" mode="users" />
        </ToastProvider>
      </QueryClientProvider>,
    );
    await waitFor(() => {
      expect(router.callsFor('/api/v1/admin/users')).toHaveLength(1);
      expect(router.callsFor('/api/v1/admin/teams')).toHaveLength(1);
    });
    prefetchRouteData(qc, 'admin-teams', admin);
    await waitFor(() => expect(groupsCallsForTeams).toBe(1));
    v1.rerender(
      <QueryClientProvider client={qc}>
        <ToastProvider>
          <AdminTeamsUsersPage key="teams" mode="teams" />
        </ToastProvider>
      </QueryClientProvider>,
    );
    expect(groupsAbortedForTeams).toBe(0);
    expect(groupsCallsForTeams).toBe(1);
    await act(async () => {
      teamsGroupsDeferred.resolve(jsonResponse({ groups: [createGroupItem()] }));
    });
    await waitFor(() => expect(qc.getQueryState(['admin-groups'])?.status).toBe('success'));
    expect(groupsCallsForTeams).toBe(1);
    expect(groupsAbortedForTeams).toBe(0);
    v1.unmount();

    // 2. keys -> groups -> proxies
    const qc2 = createProdLikeQueryClient();
    let groupsCalls = 0;
    let groupsAborted = 0;
    const groupsDeferred = createDeferred<Response>();
    router.get('/api/v1/admin/groups', (ctx) => {
      groupsCalls += 1;
      ctx.init?.signal?.addEventListener('abort', () => {
        groupsAborted += 1;
      });
      return groupsDeferred.promise;
    });
    let proxiesCalls = 0;
    let proxiesAborted = 0;
    const proxiesDeferred = createDeferred<Response>();
    router.get('/api/v1/admin/proxies', (ctx) => {
      proxiesCalls += 1;
      ctx.init?.signal?.addEventListener('abort', () => {
        proxiesAborted += 1;
      });
      return proxiesDeferred.promise;
    });

    const v2 = render(
      <QueryClientProvider client={qc2}>
        <ToastProvider>
          <AdminKeysGroupsProxiesPage key="keys" mode="keys" />
        </ToastProvider>
      </QueryClientProvider>,
    );
    await waitFor(() => expect(router.callsFor('/api/v1/admin/keys')).toHaveLength(1));
    prefetchRouteData(qc2, 'admin-groups', admin);
    await waitFor(() => expect(groupsCalls).toBe(1));
    v2.rerender(
      <QueryClientProvider client={qc2}>
        <ToastProvider>
          <AdminKeysGroupsProxiesPage key="groups" mode="groups" />
        </ToastProvider>
      </QueryClientProvider>,
    );
    expect(groupsAborted).toBe(0);
    expect(groupsCalls).toBe(1);
    await act(async () => {
      groupsDeferred.resolve(jsonResponse({ groups: [createGroupItem()] }));
    });
    await waitFor(() => expect(qc2.getQueryState(['admin-groups'])?.status).toBe('success'));

    prefetchRouteData(qc2, 'admin-proxies', admin);
    await waitFor(() => expect(proxiesCalls).toBe(1));
    v2.rerender(
      <QueryClientProvider client={qc2}>
        <ToastProvider>
          <AdminKeysGroupsProxiesPage key="proxies" mode="proxies" />
        </ToastProvider>
      </QueryClientProvider>,
    );
    expect(proxiesAborted).toBe(0);
    expect(proxiesCalls).toBe(1);
    await act(async () => {
      proxiesDeferred.resolve(jsonResponse({ proxies: [createProxyItem()] }));
    });
    await waitFor(() => expect(qc2.getQueryState(['admin-proxies'])?.status).toBe('success'));
    expect(proxiesCalls).toBe(1);
    v2.unmount();

    // 3. settings -> logs
    const qc3 = createProdLikeQueryClient();
    let usageCalls = 0;
    let usageAborted = 0;
    const usageDeferred = createDeferred<Response>();
    router.get('/api/v1/admin/usage', (ctx) => {
      usageCalls += 1;
      ctx.init?.signal?.addEventListener('abort', () => {
        usageAborted += 1;
      });
      return usageDeferred.promise;
    });
    const v3 = render(
      <QueryClientProvider client={qc3}>
        <ToastProvider>
          <AdminSettingsLogsPage key="settings" mode="settings" />
        </ToastProvider>
      </QueryClientProvider>,
    );
    await waitFor(() => expect(router.callsFor('/api/v1/admin/settings')).toHaveLength(1));
    prefetchRouteData(qc3, 'admin-logs', admin);
    await waitFor(() => expect(usageCalls).toBe(1));
    v3.rerender(
      <QueryClientProvider client={qc3}>
        <ToastProvider>
          <AdminSettingsLogsPage key="logs" mode="logs" />
        </ToastProvider>
      </QueryClientProvider>,
    );
    expect(usageAborted).toBe(0);
    expect(usageCalls).toBe(1);
    await act(async () => {
      usageDeferred.resolve(
        jsonResponse({
          items: [createUsageLogItem()],
          total: 1,
          filter_options: { models: ['gpt-5.3-codex'], endpoints: ['/v1/responses'] },
        }),
      );
    });
    await waitFor(() =>
      expect(
        qc3.getQueryState(['admin-usage', 1, '7d', '', '', '', '', '', '', 'all'])?.status,
      ).toBe('success'),
    );
    expect(usageCalls).toBe(1);
    v3.unmount();
  });

  it('prevents cross-account plaintext API key leak when token switches during create', async () => {
    const createDeferredRes = createDeferred<Response>();
    const { router } = installCompleteStrictBackend();
    router.post('/api/v1/me/keys', () => createDeferredRes.promise);

    setStoredToken('token-account-A');
    const qc = createProdLikeQueryClient();
    const user = userEvent.setup();

    render(
      <QueryClientProvider client={qc}>
        <ToastProvider>
          <MemberKeysPage user={member} onOpenCodexGuide={vi.fn()} />
        </ToastProvider>
      </QueryClientProvider>,
    );

    const nameInput = await screen.findByPlaceholderText('如 codex-macbook');
    await user.type(nameInput, 'cross-tab-race-key');
    await user.click(screen.getByRole('button', { name: /创建 Key/ }));

    await waitFor(() => expect(router.callsFor('/api/v1/me/keys', 'POST')).toHaveLength(1));

    // Switch session to account B before account A's POST resolves
    setStoredToken('token-account-B');
    await act(async () => {
      createDeferredRes.resolve(
        jsonResponse({ id: 999, key: 'sk-LEAKED-FROM-ACCOUNT-A' }),
      );
    });
    await waitFor(() =>
      expect(screen.getByRole('button', { name: /创建 Key/ })).not.toBeDisabled(),
    );

    expect(screen.queryByText('sk-LEAKED-FROM-ACCOUNT-A')).not.toBeInTheDocument();
  });
});
