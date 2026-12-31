import type { QueryClient } from '@tanstack/react-query';
import { apiFetch, getStoredToken, saveMatchingAuthSnapshot, saveSnapshot } from '../api/client';
import type {
  AccountItem,
  AdminUserItem,
  ApiKeyItem,
  ChannelMonitorResponse,
  GroupItem,
  ProxyItem,
  QuotaWindow,
  TeamItem,
  UserProfile,
} from '../types';

export interface MemberKeysQuotaSnapshot {
  quota: QuotaWindow;
  concurrency_limit?: number;
  rpm_limit?: number | null;
}

export interface MemberKeysResponse {
  keys?: ApiKeyItem[];
  quota?: QuotaWindow;
  concurrency_limit?: number;
  rpm_limit?: number | null;
}

/**
 * Sync the same-snapshot personal quota returned by GET /api/v1/me/keys into both:
 * 1) ['member-keys-quota'] so MemberKeysPage always renders personal overview from the
 *    exact same PostgreSQL snapshot as the key table (immune to cold-start missing
 *    auth-me or late out-of-order /api/v1/auth/me overwrites);
 * 2) ['auth-me'] preserving its existing dataUpdatedAt so unvalidated initial snapshots
 *    (updatedAt = 0) still trigger immediate /api/v1/auth/me revalidation and never get
 *    their localStorage TTL silently extended.
 * Guarded against cross-tab account switches (FE-01).
 */
export function syncAuthMeQuotaFromKeysResponse(
  qc: QueryClient,
  reqToken: string | null,
  res: MemberKeysResponse | null | undefined,
): void {
  if (!reqToken || getStoredToken() !== reqToken || !res?.quota) return;
  const snapshot: MemberKeysQuotaSnapshot = {
    quota: res.quota,
    ...(typeof res.concurrency_limit === 'number'
      ? { concurrency_limit: res.concurrency_limit }
      : {}),
    ...(res.rpm_limit !== undefined ? { rpm_limit: res.rpm_limit } : {}),
  };
  qc.setQueryData<MemberKeysQuotaSnapshot>(['member-keys-quota'], snapshot);

  const prev = qc.getQueryData<UserProfile | null>(['auth-me']);
  if (!prev) return;
  const prevUpdatedAt = qc.getQueryState(['auth-me'])?.dataUpdatedAt;
  const next: UserProfile = {
    ...prev,
    quota: res.quota,
    ...(typeof res.concurrency_limit === 'number'
      ? { concurrency_limit: res.concurrency_limit }
      : {}),
    ...(res.rpm_limit !== undefined ? { rpm_limit: res.rpm_limit } : {}),
  };
  if (typeof prevUpdatedAt === 'number' && prevUpdatedAt > 0) {
    saveMatchingAuthSnapshot(next, reqToken);
    qc.setQueryData(['auth-me'], next, { updatedAt: prevUpdatedAt });
  } else {
    qc.setQueryData(['auth-me'], next, { updatedAt: 0 });
  }
}

export const META_STALE_TIME = 3 * 60_000;

const MONITOR_RANGES = new Set(['3h', '12h', '24h', '3d']);
const USAGE_RANGES = new Set(['all', '24h', '7d', '30d']);

/**
 * Module-scoped abort controller for in-flight private prefetches.
 * Aborted explicitly on session logout/account switch via abortAllPrefetches()
 * instead of wiring TanStack Query's observer-driven cancel signal (FE-02).
 */
let prefetchSessionController = new AbortController();

export function abortAllPrefetches(): void {
  prefetchSessionController.abort();
  prefetchSessionController = new AbortController();
}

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

function prefetchPrivate<T>(
  qc: QueryClient,
  queryKey: readonly unknown[],
  path: string,
  staleTime: number,
  select?: (raw: unknown, reqToken: string) => T,
): void {
  const reqToken = getStoredToken();
  if (!reqToken) return;
  const sessionSignal = prefetchSessionController.signal;
  void qc.prefetchQuery({
    queryKey,
    // Intentionally do not read TanStack Query's context.signal so unmounting sibling
    // pages never aborts hover prefetches; session changes cancel via sessionSignal (FE-02).
    queryFn: async () => {
      const raw = await apiFetch<unknown>(path, { signal: sessionSignal });
      if (sessionSignal.aborted || getStoredToken() !== reqToken) {
        throw new DOMException('Prefetch discarded after session change', 'AbortError');
      }
      return select ? select(raw, reqToken) : (raw as T);
    },
    staleTime,
  });
}

function resolveStatusPrefetchRange(): string {
  if (typeof window === 'undefined') return '3h';
  const cleanPath = window.location.pathname.replace(/\/+$/, '') || '/';
  if (cleanPath !== '/' && cleanPath !== '/status') return '3h';
  const r = new URLSearchParams(window.location.search).get('range');
  return r && MONITOR_RANGES.has(r) ? r : '3h';
}

function resolveMemberUsagePrefetchParams(): {
  range: string;
  page: number;
  errPage: number;
} {
  if (typeof window === 'undefined') {
    return { range: '7d', page: 1, errPage: 1 };
  }
  const cleanPath = window.location.pathname.replace(/\/+$/, '') || '/';
  if (cleanPath !== '/usage') {
    return { range: '7d', page: 1, errPage: 1 };
  }
  const p = new URLSearchParams(window.location.search);
  const rawRange = p.get('range');
  const range = rawRange && USAGE_RANGES.has(rawRange) ? rawRange : '7d';
  const rawPage = Number(p.get('page'));
  const page = Number.isInteger(rawPage) && rawPage > 0 ? rawPage : 1;
  const rawErrPage = Number(p.get('err_page'));
  const errPage = Number.isInteger(rawErrPage) && rawErrPage > 0 ? rawErrPage : 1;
  return { range, page, errPage };
}

function resolveAdminLogsPrefetchTab(): 'usage' | 'errors' | 'audit' {
  if (typeof window === 'undefined') return 'usage';
  const cleanPath = window.location.pathname.replace(/\/+$/, '') || '/';
  if (cleanPath !== '/admin/logs') return 'usage';
  const raw = new URLSearchParams(window.location.search).get('tab');
  if (raw === 'errors' || raw === 'audit') return raw;
  return 'usage';
}

export function prefetchRouteData(
  qc: QueryClient,
  route: string,
  user?: UserProfile | null,
): void {
  preloadRouteChunk(route);

  if (route === 'status') {
    const range = resolveStatusPrefetchRange();
    const sessionSignal = prefetchSessionController.signal;
    void qc.prefetchQuery({
      queryKey: ['channel-monitor', range],
      queryFn: async () => {
        const res = await apiFetch<ChannelMonitorResponse>(
          `/api/v1/public/channel-monitor?range=${range}`,
          { skipAuth: true, signal: sessionSignal },
        );
        if (sessionSignal.aborted) {
          throw new DOMException('Prefetch discarded after session change', 'AbortError');
        }
        // Persist snapshot on cold-start prefetch too (R2-158)
        saveSnapshot(`channel-monitor:${range}`, res);
        return res;
      },
      staleTime: 15_000,
    });
    return;
  }

  if (route === 'register') {
    const sessionSignal = prefetchSessionController.signal;
    void qc.prefetchQuery({
      queryKey: ['public-settings'],
      queryFn: () =>
        apiFetch('/api/v1/settings/public', { skipAuth: true, signal: sessionSignal }),
      staleTime: 60_000,
    });
    return;
  }

  if (!getStoredToken()) return;

  if (route === 'onboarding' || route === 'me-profile') {
    prefetchPrivate<TeamItem[]>(
      qc,
      ['joinable-teams'],
      '/api/v1/teams/joinable',
      30_000,
      (raw) => (raw as { teams?: TeamItem[] }).teams ?? [],
    );
    return;
  }

  // Skip member prefetches while user still needs team onboarding to avoid caching empty groups (R2-089, R2-171)
  const needsOnboarding = Boolean(
    user && user.role !== 'admin' && (!user.team || user.team.join_status !== 'active'),
  );
  if (needsOnboarding && (route === 'me-keys' || route === 'me-usage')) {
    return;
  }

  if (route === 'me-dashboard') {
    prefetchPrivate(qc, ['member-dashboard'], '/api/v1/me/dashboard', 15_000);
    return;
  }

  if (route === 'me-keys') {
    prefetchPrivate<ApiKeyItem[]>(
      qc,
      ['member-keys'],
      '/api/v1/me/keys',
      15_000,
      (raw, reqToken) => {
        const res = raw as MemberKeysResponse;
        syncAuthMeQuotaFromKeysResponse(qc, reqToken, res);
        return res.keys ?? [];
      },
    );
    prefetchPrivate<GroupItem[]>(
      qc,
      ['member-groups'],
      '/api/v1/me/groups',
      META_STALE_TIME,
      (raw) => (raw as { groups?: GroupItem[] }).groups ?? [],
    );
    return;
  }

  if (route === 'me-usage') {
    const { range, page, errPage } = resolveMemberUsagePrefetchParams();
    prefetchPrivate<ApiKeyItem[]>(
      qc,
      ['member-keys'],
      '/api/v1/me/keys',
      15_000,
      (raw, reqToken) => {
        const res = raw as MemberKeysResponse;
        syncAuthMeQuotaFromKeysResponse(qc, reqToken, res);
        return res.keys ?? [];
      },
    );
    prefetchPrivate(
      qc,
      ['member-usage', page, range, '', '', '', 'all'],
      `/api/v1/me/usage?page=${page}&page_size=30&range=${range}`,
      15_000,
    );
    prefetchPrivate(
      qc,
      ['member-errors', errPage, range, '', '', '', '', '', ''],
      `/api/v1/me/errors?page=${errPage}&page_size=30&range=${range}`,
      15_000,
    );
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
      prefetchPrivate(qc, ['team-overview', teamId], `/api/v1/team/${teamId}/overview`, 15_000);
      prefetchPrivate(qc, ['team-members', teamId], `/api/v1/team/${teamId}/members`, 30_000);
    } else if (route === 'team-members') {
      prefetchPrivate(qc, ['team-members', teamId], `/api/v1/team/${teamId}/members`, 30_000);
    } else if (route === 'team-logs') {
      prefetchPrivate(
        qc,
        ['team-usage', teamId, 1, '7d', '', '', '', 'all'],
        `/api/v1/team/${teamId}/usage?page=1&page_size=30&range=7d`,
        15_000,
      );
      prefetchPrivate(
        qc,
        ['team-errors', teamId, 1, '7d', '', '', '', '', '', ''],
        `/api/v1/team/${teamId}/errors?page=1&page_size=30&range=7d`,
        15_000,
      );
      prefetchPrivate(qc, ['team-members', teamId], `/api/v1/team/${teamId}/members`, 30_000);
    }
    return;
  }

  if (user?.role !== 'admin') return;

  if (route === 'admin-overview') {
    prefetchPrivate(qc, ['admin-overview'], '/api/v1/admin/overview', 15_000);
  } else if (route === 'admin-teams') {
    prefetchPrivate<TeamItem[]>(
      qc,
      ['admin-teams'],
      '/api/v1/admin/teams',
      META_STALE_TIME,
      (raw) => (raw as { teams?: TeamItem[] }).teams ?? [],
    );
    prefetchPrivate<GroupItem[]>(
      qc,
      ['admin-groups'],
      '/api/v1/admin/groups',
      META_STALE_TIME,
      (raw) => (raw as { groups?: GroupItem[] }).groups ?? [],
    );
  } else if (route === 'admin-users') {
    prefetchPrivate<AdminUserItem[]>(
      qc,
      ['admin-users'],
      '/api/v1/admin/users',
      30_000,
      (raw) => (raw as { users?: AdminUserItem[] }).users ?? [],
    );
    prefetchPrivate<TeamItem[]>(
      qc,
      ['admin-teams'],
      '/api/v1/admin/teams',
      META_STALE_TIME,
      (raw) => (raw as { teams?: TeamItem[] }).teams ?? [],
    );
  } else if (route === 'admin-keys') {
    prefetchPrivate<ApiKeyItem[]>(
      qc,
      ['admin-keys'],
      '/api/v1/admin/keys',
      30_000,
      (raw) => (raw as { keys?: ApiKeyItem[] }).keys ?? [],
    );
  } else if (route === 'admin-groups') {
    prefetchPrivate<GroupItem[]>(
      qc,
      ['admin-groups'],
      '/api/v1/admin/groups',
      META_STALE_TIME,
      (raw) => (raw as { groups?: GroupItem[] }).groups ?? [],
    );
    prefetchPrivate<AccountItem[]>(
      qc,
      ['admin-accounts'],
      '/api/v1/admin/accounts',
      30_000,
      (raw) => (raw as { accounts?: AccountItem[] }).accounts ?? [],
    );
  } else if (route === 'admin-proxies') {
    prefetchPrivate<ProxyItem[]>(
      qc,
      ['admin-proxies'],
      '/api/v1/admin/proxies',
      META_STALE_TIME,
      (raw) => (raw as { proxies?: ProxyItem[] }).proxies ?? [],
    );
  } else if (route === 'admin-accounts') {
    prefetchPrivate<AccountItem[]>(
      qc,
      ['admin-accounts'],
      '/api/v1/admin/accounts',
      30_000,
      (raw) => (raw as { accounts?: AccountItem[] }).accounts ?? [],
    );
    prefetchPrivate(
      qc,
      ['admin-account-errors', 1, '7d', '', '', '', '', ''],
      '/api/v1/admin/errors?page=1&page_size=30&range=7d&has_account=true',
      15_000,
    );
    prefetchPrivate<GroupItem[]>(
      qc,
      ['admin-groups'],
      '/api/v1/admin/groups',
      META_STALE_TIME,
      (raw) => (raw as { groups?: GroupItem[] }).groups ?? [],
    );
    prefetchPrivate<ProxyItem[]>(
      qc,
      ['admin-proxies'],
      '/api/v1/admin/proxies',
      META_STALE_TIME,
      (raw) => (raw as { proxies?: ProxyItem[] }).proxies ?? [],
    );
  } else if (route === 'admin-settings') {
    prefetchPrivate(qc, ['admin-settings'], '/api/v1/admin/settings', META_STALE_TIME);
    prefetchPrivate<GroupItem[]>(
      qc,
      ['admin-groups'],
      '/api/v1/admin/groups',
      META_STALE_TIME,
      (raw) => (raw as { groups?: GroupItem[] }).groups ?? [],
    );
  } else if (route === 'admin-logs') {
    const logTab = resolveAdminLogsPrefetchTab();
    if (logTab === 'errors') {
      prefetchPrivate(
        qc,
        ['admin-errors', 1, '7d', '', '', '', ''],
        '/api/v1/admin/errors?page=1&page_size=50&range=7d',
        15_000,
      );
      return;
    }
    if (logTab === 'audit') {
      prefetchPrivate(
        qc,
        ['admin-audit', 1, ''],
        '/api/v1/admin/audit-logs?page=1&page_size=50',
        15_000,
      );
      return;
    }
    prefetchPrivate(
      qc,
      ['admin-usage', 1, '7d', '', '', '', '', '', '', 'all'],
      '/api/v1/admin/usage?page=1&page_size=30&range=7d',
      15_000,
    );
    // Prefetch all dropdown dictionaries used on mount by AdminSettingsLogsPage (R2-171, FE-05)
    prefetchPrivate<AdminUserItem[]>(
      qc,
      ['admin-users'],
      '/api/v1/admin/users',
      30_000,
      (raw) => (raw as { users?: AdminUserItem[] }).users ?? [],
    );
    prefetchPrivate<GroupItem[]>(
      qc,
      ['admin-groups'],
      '/api/v1/admin/groups',
      META_STALE_TIME,
      (raw) => (raw as { groups?: GroupItem[] }).groups ?? [],
    );
    prefetchPrivate<ApiKeyItem[]>(
      qc,
      ['admin-keys'],
      '/api/v1/admin/keys',
      30_000,
      (raw) => (raw as { keys?: ApiKeyItem[] }).keys ?? [],
    );
    prefetchPrivate<AccountItem[]>(
      qc,
      ['admin-accounts'],
      '/api/v1/admin/accounts',
      30_000,
      (raw) => (raw as { accounts?: AccountItem[] }).accounts ?? [],
    );
  }
}
