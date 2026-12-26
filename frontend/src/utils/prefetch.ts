import type { QueryClient } from '@tanstack/react-query';
import { apiFetch, getStoredToken, saveSnapshot } from '../api/client';
import type {
  AccountItem,
  AdminUserItem,
  ApiKeyItem,
  ChannelMonitorResponse,
  GroupItem,
  ProxyItem,
  TeamItem,
  UserProfile,
} from '../types';

export const META_STALE_TIME = 3 * 60_000;

export const pageLoaders = {
  status: () => import('../pages/StatusPage'),
  login: () => import('../pages/LoginPage'),
  register: () => import('../pages/RegisterPage'),
  onboarding: () => import('../pages/OnboardingTeamPage'),
  memberDashboard: () => import('../pages/MemberDashboardPage'),
  memberKeys: () => import('../pages/MemberKeysPage'),
  memberUsage: () => import('../pages/MemberUsageErrorsPage'),
  profile: () => import('../pages/ProfilePage'),
  teamPortal: () => import('../pages/TeamPortalPage'),
  adminOverview: () => import('../pages/AdminOverviewPage'),
  adminTeamsUsers: () => import('../pages/AdminTeamsUsersPage'),
  adminKeysGroupsProxies: () => import('../pages/AdminKeysGroupsProxiesPage'),
  adminAccounts: () => import('../pages/AdminAccountsPage'),
  adminSettingsLogs: () => import('../pages/AdminSettingsLogsPage'),
} as const;

/** Safe chunk preloader: catches chunk 404/network errors to avoid unhandledrejection (R2-158). */
export function preloadRouteChunk(route: string): void {
  const swallow = () => {};
  if (route === 'status') void pageLoaders.status().catch(swallow);
  else if (route === 'login') void pageLoaders.login().catch(swallow);
  else if (route === 'register') void pageLoaders.register().catch(swallow);
  else if (route === 'onboarding') void pageLoaders.onboarding().catch(swallow);
  else if (route === 'me-dashboard') void pageLoaders.memberDashboard().catch(swallow);
  else if (route === 'me-keys') void pageLoaders.memberKeys().catch(swallow);
  else if (route === 'me-usage') void pageLoaders.memberUsage().catch(swallow);
  else if (route === 'me-profile') void pageLoaders.profile().catch(swallow);
  else if (route.startsWith('team-')) void pageLoaders.teamPortal().catch(swallow);
  else if (route === 'admin-overview') void pageLoaders.adminOverview().catch(swallow);
  else if (route === 'admin-teams' || route === 'admin-users') {
    void pageLoaders.adminTeamsUsers().catch(swallow);
  } else if (route === 'admin-keys' || route === 'admin-groups' || route === 'admin-proxies') {
    void pageLoaders.adminKeysGroupsProxies().catch(swallow);
  } else if (route === 'admin-accounts') void pageLoaders.adminAccounts().catch(swallow);
  else if (route === 'admin-settings' || route === 'admin-logs') {
    void pageLoaders.adminSettingsLogs().catch(swallow);
  }
}

export function prefetchRouteData(
  qc: QueryClient,
  route: string,
  user?: UserProfile | null,
): void {
  preloadRouteChunk(route);

  if (route === 'status') {
    void qc.prefetchQuery({
      queryKey: ['channel-monitor', '3h'],
      queryFn: async ({ signal }) => {
        const res = await apiFetch<ChannelMonitorResponse>(
          '/api/v1/public/channel-monitor?range=3h',
          { skipAuth: true, signal },
        );
        // Persist snapshot on cold-start prefetch too (R2-158)
        saveSnapshot('channel-monitor:3h', res);
        return res;
      },
      staleTime: 15_000,
    });
    return;
  }

  if (!getStoredToken()) return;

  // Skip member prefetches while user still needs team onboarding to avoid caching empty groups (R2-089, R2-171)
  const needsOnboarding = Boolean(
    user && user.role !== 'admin' && (!user.team || user.team.join_status !== 'active'),
  );
  if (needsOnboarding && (route === 'me-keys' || route === 'me-usage')) {
    return;
  }

  if (route === 'me-dashboard') {
    void qc.prefetchQuery({
      queryKey: ['member-dashboard'],
      queryFn: ({ signal }) => apiFetch('/api/v1/me/dashboard', { signal }),
      staleTime: 15_000,
    });
    return;
  }

  if (route === 'me-keys') {
    void qc.prefetchQuery({
      queryKey: ['member-keys'],
      queryFn: async ({ signal }) =>
        (await apiFetch<{ keys: ApiKeyItem[] }>('/api/v1/me/keys', { signal })).keys ?? [],
      staleTime: 15_000,
    });
    void qc.prefetchQuery({
      queryKey: ['member-groups'],
      queryFn: async ({ signal }) =>
        (await apiFetch<{ groups: GroupItem[] }>('/api/v1/me/groups', { signal })).groups ?? [],
      staleTime: META_STALE_TIME,
    });
    return;
  }

  if (route === 'me-usage') {
    void qc.prefetchQuery({
      queryKey: ['member-keys'],
      queryFn: async ({ signal }) =>
        (await apiFetch<{ keys: ApiKeyItem[] }>('/api/v1/me/keys', { signal })).keys ?? [],
      staleTime: 15_000,
    });
    void qc.prefetchQuery({
      queryKey: ['member-usage', 1, '7d', '', '', '', 'all'],
      queryFn: ({ signal }) =>
        apiFetch('/api/v1/me/usage?page=1&page_size=30&range=7d', { signal }),
      staleTime: 15_000,
    });
    return;
  }

  if (route.startsWith('team-')) {
    const teamId = user?.team?.team_id;
    const canTeam = Boolean(
      teamId &&
        user?.team?.join_status === 'active' &&
        (user.team.team_role === 'tl' || user.role === 'admin'),
    );
    if (!canTeam || !teamId) return;
    if (route === 'team-overview') {
      void qc.prefetchQuery({
        queryKey: ['team-overview', teamId],
        queryFn: ({ signal }) => apiFetch(`/api/v1/team/${teamId}/overview`, { signal }),
        staleTime: 15_000,
      });
      void qc.prefetchQuery({
        queryKey: ['team-members', teamId],
        queryFn: ({ signal }) => apiFetch(`/api/v1/team/${teamId}/members`, { signal }),
        staleTime: 30_000,
      });
    } else if (route === 'team-members') {
      void qc.prefetchQuery({
        queryKey: ['team-members', teamId],
        queryFn: ({ signal }) => apiFetch(`/api/v1/team/${teamId}/members`, { signal }),
        staleTime: 30_000,
      });
    } else if (route === 'team-keys') {
      void qc.prefetchQuery({
        queryKey: ['team-keys', teamId],
        queryFn: ({ signal }) => apiFetch(`/api/v1/team/${teamId}/keys`, { signal }),
        staleTime: 15_000,
      });
    } else if (route === 'team-pools') {
      void qc.prefetchQuery({
        queryKey: ['team-pools', teamId],
        queryFn: ({ signal }) => apiFetch(`/api/v1/team/${teamId}/pools`, { signal }),
        staleTime: 30_000,
      });
    } else if (route === 'team-logs') {
      void qc.prefetchQuery({
        queryKey: ['team-usage', teamId, 1, '7d', '', '', '', '', 'all'],
        queryFn: ({ signal }) =>
          apiFetch(`/api/v1/team/${teamId}/usage?page=1&page_size=30&range=7d`, { signal }),
        staleTime: 15_000,
      });
      void qc.prefetchQuery({
        queryKey: ['team-members', teamId],
        queryFn: ({ signal }) => apiFetch(`/api/v1/team/${teamId}/members`, { signal }),
        staleTime: 30_000,
      });
      void qc.prefetchQuery({
        queryKey: ['team-keys', teamId],
        queryFn: ({ signal }) => apiFetch(`/api/v1/team/${teamId}/keys`, { signal }),
        staleTime: 15_000,
      });
    }
    return;
  }

  if (user?.role !== 'admin') return;

  if (route === 'admin-overview') {
    void qc.prefetchQuery({
      queryKey: ['admin-overview'],
      queryFn: ({ signal }) => apiFetch('/api/v1/admin/overview', { signal }),
      staleTime: 15_000,
    });
  } else if (route === 'admin-teams') {
    void qc.prefetchQuery({
      queryKey: ['admin-teams'],
      queryFn: async ({ signal }) =>
        (await apiFetch<{ teams: TeamItem[] }>('/api/v1/admin/teams', { signal })).teams ?? [],
      staleTime: META_STALE_TIME,
    });
    void qc.prefetchQuery({
      queryKey: ['admin-groups'],
      queryFn: async ({ signal }) =>
        (await apiFetch<{ groups: GroupItem[] }>('/api/v1/admin/groups', { signal })).groups ?? [],
      staleTime: META_STALE_TIME,
    });
  } else if (route === 'admin-users') {
    void qc.prefetchQuery({
      queryKey: ['admin-users'],
      queryFn: async ({ signal }) =>
        (await apiFetch<{ users: AdminUserItem[] }>('/api/v1/admin/users', { signal })).users ?? [],
      staleTime: 30_000,
    });
    void qc.prefetchQuery({
      queryKey: ['admin-teams'],
      queryFn: async ({ signal }) =>
        (await apiFetch<{ teams: TeamItem[] }>('/api/v1/admin/teams', { signal })).teams ?? [],
      staleTime: META_STALE_TIME,
    });
  } else if (route === 'admin-keys') {
    void qc.prefetchQuery({
      queryKey: ['admin-keys'],
      queryFn: async ({ signal }) =>
        (await apiFetch<{ keys: ApiKeyItem[] }>('/api/v1/admin/keys', { signal })).keys ?? [],
      staleTime: 30_000,
    });
  } else if (route === 'admin-groups') {
    void qc.prefetchQuery({
      queryKey: ['admin-groups'],
      queryFn: async ({ signal }) =>
        (await apiFetch<{ groups: GroupItem[] }>('/api/v1/admin/groups', { signal })).groups ?? [],
      staleTime: META_STALE_TIME,
    });
    void qc.prefetchQuery({
      queryKey: ['admin-accounts'],
      queryFn: async ({ signal }) =>
        (await apiFetch<{ accounts: AccountItem[] }>('/api/v1/admin/accounts', { signal }))
          .accounts ?? [],
      staleTime: 30_000,
    });
  } else if (route === 'admin-proxies') {
    void qc.prefetchQuery({
      queryKey: ['admin-proxies'],
      queryFn: async ({ signal }) =>
        (await apiFetch<{ proxies: ProxyItem[] }>('/api/v1/admin/proxies', { signal })).proxies ??
        [],
      staleTime: META_STALE_TIME,
    });
  } else if (route === 'admin-accounts') {
    void qc.prefetchQuery({
      queryKey: ['admin-accounts'],
      queryFn: async ({ signal }) =>
        (await apiFetch<{ accounts: AccountItem[] }>('/api/v1/admin/accounts', { signal }))
          .accounts ?? [],
      staleTime: 30_000,
    });
    void qc.prefetchQuery({
      queryKey: ['admin-groups'],
      queryFn: async ({ signal }) =>
        (await apiFetch<{ groups: GroupItem[] }>('/api/v1/admin/groups', { signal })).groups ?? [],
      staleTime: META_STALE_TIME,
    });
    void qc.prefetchQuery({
      queryKey: ['admin-proxies'],
      queryFn: async ({ signal }) =>
        (await apiFetch<{ proxies: ProxyItem[] }>('/api/v1/admin/proxies', { signal })).proxies ??
        [],
      staleTime: META_STALE_TIME,
    });
  } else if (route === 'admin-settings') {
    void qc.prefetchQuery({
      queryKey: ['admin-settings'],
      queryFn: ({ signal }) => apiFetch('/api/v1/admin/settings', { signal }),
      staleTime: META_STALE_TIME,
    });
    void qc.prefetchQuery({
      queryKey: ['admin-groups'],
      queryFn: async ({ signal }) =>
        (await apiFetch<{ groups: GroupItem[] }>('/api/v1/admin/groups', { signal })).groups ?? [],
      staleTime: META_STALE_TIME,
    });
  } else if (route === 'admin-logs') {
    void qc.prefetchQuery({
      queryKey: ['admin-usage', 1, '7d', '', '', '', '', '', '', 'all'],
      queryFn: ({ signal }) =>
        apiFetch('/api/v1/admin/usage?page=1&page_size=30&range=7d', { signal }),
      staleTime: 15_000,
    });
    // Prefetch dropdown dictionaries used on mount by AdminSettingsLogsPage (R2-171)
    void qc.prefetchQuery({
      queryKey: ['admin-users'],
      queryFn: async ({ signal }) =>
        (await apiFetch<{ users: AdminUserItem[] }>('/api/v1/admin/users', { signal })).users ?? [],
      staleTime: 30_000,
    });
    void qc.prefetchQuery({
      queryKey: ['admin-groups'],
      queryFn: async ({ signal }) =>
        (await apiFetch<{ groups: GroupItem[] }>('/api/v1/admin/groups', { signal })).groups ?? [],
      staleTime: META_STALE_TIME,
    });
  }
}
