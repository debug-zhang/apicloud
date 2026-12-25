import type { QueryClient } from '@tanstack/react-query';
import { apiFetch, getStoredToken } from '../api/client';
import type { AccountItem, ApiKeyItem, GroupItem, ProxyItem, TeamItem, UserProfile } from '../types';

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

export function preloadRouteChunk(route: string): void {
  if (route === 'status') void pageLoaders.status();
  else if (route === 'login') void pageLoaders.login();
  else if (route === 'register') void pageLoaders.register();
  else if (route === 'onboarding') void pageLoaders.onboarding();
  else if (route === 'me-dashboard') void pageLoaders.memberDashboard();
  else if (route === 'me-keys' || route === 'key-lookup') void pageLoaders.memberKeys();
  else if (route === 'me-usage') void pageLoaders.memberUsage();
  else if (route === 'me-profile') void pageLoaders.profile();
  else if (route.startsWith('team-')) void pageLoaders.teamPortal();
  else if (route === 'admin-overview') void pageLoaders.adminOverview();
  else if (route === 'admin-teams' || route === 'admin-users') void pageLoaders.adminTeamsUsers();
  else if (route === 'admin-keys' || route === 'admin-groups' || route === 'admin-proxies') {
    void pageLoaders.adminKeysGroupsProxies();
  } else if (route === 'admin-accounts') void pageLoaders.adminAccounts();
  else if (route === 'admin-settings' || route === 'admin-logs') void pageLoaders.adminSettingsLogs();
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
      queryFn: () => apiFetch('/api/v1/public/channel-monitor?range=3h', { skipAuth: true }),
      staleTime: 15_000,
    });
    return;
  }

  if (!getStoredToken()) return;

  if (route === 'me-dashboard') {
    void qc.prefetchQuery({
      queryKey: ['member-dashboard'],
      queryFn: () => apiFetch('/api/v1/me/dashboard'),
      staleTime: 15_000,
    });
    return;
  }

  if (route === 'me-keys') {
    void qc.prefetchQuery({
      queryKey: ['member-keys'],
      queryFn: async () => (await apiFetch<{ keys: ApiKeyItem[] }>('/api/v1/me/keys')).keys ?? [],
      staleTime: 15_000,
    });
    void qc.prefetchQuery({
      queryKey: ['member-groups'],
      queryFn: async () =>
        (await apiFetch<{ groups: GroupItem[] }>('/api/v1/me/groups')).groups ?? [],
      staleTime: META_STALE_TIME,
    });
    return;
  }

  if (route === 'me-usage') {
    void qc.prefetchQuery({
      queryKey: ['member-keys'],
      queryFn: async () => (await apiFetch<{ keys: ApiKeyItem[] }>('/api/v1/me/keys')).keys ?? [],
      staleTime: 15_000,
    });
    void qc.prefetchQuery({
      queryKey: ['member-usage', 1, '7d', '', '', '', 'all'],
      queryFn: () => apiFetch('/api/v1/me/usage?page=1&page_size=30&range=7d'),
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
        queryFn: () => apiFetch(`/api/v1/team/${teamId}/overview`),
        staleTime: 15_000,
      });
      void qc.prefetchQuery({
        queryKey: ['team-members', teamId],
        queryFn: () => apiFetch(`/api/v1/team/${teamId}/members`),
        staleTime: 30_000,
      });
    } else if (route === 'team-members') {
      void qc.prefetchQuery({
        queryKey: ['team-members', teamId],
        queryFn: () => apiFetch(`/api/v1/team/${teamId}/members`),
        staleTime: 30_000,
      });
    } else if (route === 'team-keys') {
      void qc.prefetchQuery({
        queryKey: ['team-keys', teamId],
        queryFn: () => apiFetch(`/api/v1/team/${teamId}/keys`),
        staleTime: 15_000,
      });
    } else if (route === 'team-pools') {
      void qc.prefetchQuery({
        queryKey: ['team-pools', teamId],
        queryFn: () => apiFetch(`/api/v1/team/${teamId}/pools`),
        staleTime: 30_000,
      });
    } else if (route === 'team-logs') {
      void qc.prefetchQuery({
        queryKey: ['team-usage', teamId, 1, '7d', '', '', '', '', 'all'],
        queryFn: () => apiFetch(`/api/v1/team/${teamId}/usage?page=1&page_size=30&range=7d`),
        staleTime: 15_000,
      });
    }
    return;
  }

  // Admin routes: only prefetch privileged admin APIs when user role is confirmed admin
  if (user?.role !== 'admin') return;

  if (route === 'admin-overview') {
    void qc.prefetchQuery({
      queryKey: ['admin-overview'],
      queryFn: () => apiFetch('/api/v1/admin/overview'),
      staleTime: 15_000,
    });
  } else if (route === 'admin-teams') {
    void qc.prefetchQuery({
      queryKey: ['admin-teams'],
      queryFn: async () => (await apiFetch<{ teams: TeamItem[] }>('/api/v1/admin/teams')).teams ?? [],
      staleTime: META_STALE_TIME,
    });
    void qc.prefetchQuery({
      queryKey: ['admin-groups'],
      queryFn: async () =>
        (await apiFetch<{ groups: GroupItem[] }>('/api/v1/admin/groups')).groups ?? [],
      staleTime: META_STALE_TIME,
    });
  } else if (route === 'admin-users') {
    void qc.prefetchQuery({
      queryKey: ['admin-users'],
      queryFn: async () =>
        (await apiFetch<{ users: Array<Record<string, unknown>> }>('/api/v1/admin/users')).users ?? [],
      staleTime: 30_000,
    });
    void qc.prefetchQuery({
      queryKey: ['admin-teams'],
      queryFn: async () => (await apiFetch<{ teams: TeamItem[] }>('/api/v1/admin/teams')).teams ?? [],
      staleTime: META_STALE_TIME,
    });
  } else if (route === 'admin-keys') {
    void qc.prefetchQuery({
      queryKey: ['admin-keys'],
      queryFn: async () => (await apiFetch<{ keys: ApiKeyItem[] }>('/api/v1/admin/keys')).keys ?? [],
      staleTime: 30_000,
    });
  } else if (route === 'admin-groups') {
    void qc.prefetchQuery({
      queryKey: ['admin-groups'],
      queryFn: async () =>
        (await apiFetch<{ groups: GroupItem[] }>('/api/v1/admin/groups')).groups ?? [],
      staleTime: META_STALE_TIME,
    });
    void qc.prefetchQuery({
      queryKey: ['admin-accounts'],
      queryFn: async () =>
        (await apiFetch<{ accounts: AccountItem[] }>('/api/v1/admin/accounts')).accounts ?? [],
      staleTime: 30_000,
    });
  } else if (route === 'admin-proxies') {
    void qc.prefetchQuery({
      queryKey: ['admin-proxies'],
      queryFn: async () =>
        (await apiFetch<{ proxies: ProxyItem[] }>('/api/v1/admin/proxies')).proxies ?? [],
      staleTime: META_STALE_TIME,
    });
  } else if (route === 'admin-accounts') {
    void qc.prefetchQuery({
      queryKey: ['admin-accounts'],
      queryFn: async () =>
        (await apiFetch<{ accounts: AccountItem[] }>('/api/v1/admin/accounts')).accounts ?? [],
      staleTime: 30_000,
    });
    void qc.prefetchQuery({
      queryKey: ['admin-groups'],
      queryFn: async () =>
        (await apiFetch<{ groups: GroupItem[] }>('/api/v1/admin/groups')).groups ?? [],
      staleTime: META_STALE_TIME,
    });
    void qc.prefetchQuery({
      queryKey: ['admin-proxies'],
      queryFn: async () =>
        (await apiFetch<{ proxies: ProxyItem[] }>('/api/v1/admin/proxies')).proxies ?? [],
      staleTime: META_STALE_TIME,
    });
  } else if (route === 'admin-settings') {
    void qc.prefetchQuery({
      queryKey: ['admin-settings'],
      queryFn: () => apiFetch('/api/v1/admin/settings'),
      staleTime: META_STALE_TIME,
    });
    void qc.prefetchQuery({
      queryKey: ['admin-groups'],
      queryFn: async () =>
        (await apiFetch<{ groups: GroupItem[] }>('/api/v1/admin/groups')).groups ?? [],
      staleTime: META_STALE_TIME,
    });
  } else if (route === 'admin-logs') {
    void qc.prefetchQuery({
      queryKey: ['admin-usage', 1, '7d', '', '', '', '', '', '', 'all'],
      queryFn: () => apiFetch('/api/v1/admin/usage?page=1&page_size=30&range=7d'),
      staleTime: 15_000,
    });
  }
}
