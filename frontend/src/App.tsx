import { Component, lazy, Suspense, useCallback, useEffect, useMemo, useRef, useState, type ErrorInfo, type ReactNode } from 'react';
import { QueryClient, QueryClientProvider, useQuery, useQueryClient } from '@tanstack/react-query';
import {
  apiFetch,
  clearPrivateSnapshots,
  getStoredToken,
  isSessionInvalidError,
  loadMatchingAuthSnapshot,
  registerUnauthorizedHandler,
  saveMatchingAuthSnapshot,
  setStoredToken,
  shouldRetryQuery,
} from './api/client';
import { CodexConfigModal } from './components/CodexConfigModal';
import { PageSkeleton } from './components/PageSkeleton';
import { ToastProvider } from './components/ToastProvider';
import { I18nContext, translate, type Locale } from './i18n';
import { AppShell } from './layouts/AppShell';
import type { UserProfile } from './types';
import { pageLoaders, prefetchRouteData } from './utils/prefetch';

const StatusPage = lazy(() => pageLoaders.status().then((m) => ({ default: m.StatusPage })));
const LoginPage = lazy(() => pageLoaders.login().then((m) => ({ default: m.LoginPage })));
const RegisterPage = lazy(() => pageLoaders.register().then((m) => ({ default: m.RegisterPage })));
const OnboardingTeamPage = lazy(() =>
  pageLoaders.onboarding().then((m) => ({ default: m.OnboardingTeamPage })),
);
const MemberDashboardPage = lazy(() =>
  pageLoaders.memberDashboard().then((m) => ({ default: m.MemberDashboardPage })),
);
const MemberKeysPage = lazy(() =>
  pageLoaders.memberKeys().then((m) => ({ default: m.MemberKeysPage })),
);
const MemberUsageErrorsPage = lazy(() =>
  pageLoaders.memberUsage().then((m) => ({ default: m.MemberUsageErrorsPage })),
);
const ProfilePage = lazy(() => pageLoaders.profile().then((m) => ({ default: m.ProfilePage })));
const TeamPortalPage = lazy(() =>
  pageLoaders.teamPortal().then((m) => ({ default: m.TeamPortalPage })),
);
const AdminOverviewPage = lazy(() =>
  pageLoaders.adminOverview().then((m) => ({ default: m.AdminOverviewPage })),
);
const AdminTeamsUsersPage = lazy(() =>
  pageLoaders.adminTeamsUsers().then((m) => ({ default: m.AdminTeamsUsersPage })),
);
const AdminKeysGroupsProxiesPage = lazy(() =>
  pageLoaders.adminKeysGroupsProxies().then((m) => ({ default: m.AdminKeysGroupsProxiesPage })),
);
const AdminAccountsPage = lazy(() =>
  pageLoaders.adminAccounts().then((m) => ({ default: m.AdminAccountsPage })),
);
const AdminSettingsLogsPage = lazy(() =>
  pageLoaders.adminSettingsLogs().then((m) => ({ default: m.AdminSettingsLogsPage })),
);

class PageErrorBoundary extends Component<
  { children: ReactNode; resetKey?: string },
  { error: Error | null }
> {
  state: { error: Error | null } = { error: null };

  static getDerivedStateFromError(error: Error) {
    return { error };
  }

  componentDidUpdate(prevProps: { resetKey?: string }) {
    if (prevProps.resetKey !== this.props.resetKey && this.state.error) {
      this.setState({ error: null });
    }
  }

  componentDidCatch(error: Error, info: ErrorInfo) {
    console.error('PageErrorBoundary caught render error:', error, info);
  }

  render() {
    if (this.state.error) {
      return (
        <div className="g-card p-8 max-w-lg mx-auto mt-10 flex flex-col items-center text-center gap-3">
          <div className="text-[16px] font-semibold text-[var(--text-primary)]">
            页面渲染遇到意外错误
          </div>
          <div className="text-[13px] text-[var(--text-secondary)]">
            {this.state.error.message || '请尝试重试或刷新页面。'}
          </div>
          <div className="flex items-center gap-2 pt-2">
            <button
              type="button"
              onClick={() => this.setState({ error: null })}
              className="g-btn-outline px-4 py-1.5 text-[13px] cursor-pointer"
            >
              重试当前页
            </button>
            <button
              type="button"
              onClick={() => window.location.reload()}
              className="g-btn-primary px-4 py-1.5 text-[13px] cursor-pointer"
            >
              刷新页面
            </button>
          </div>
        </div>
      );
    }
    return this.props.children;
  }
}

const queryClient = new QueryClient({
  defaultOptions: {
    queries: {
      staleTime: 15_000,
      refetchOnWindowFocus: false,
      retry: shouldRetryQuery,
    },
  },
});

const ROUTE_TO_PATH: Record<string, string> = {
  status: '/',
  login: '/login',
  register: '/register',
  onboarding: '/onboarding',
  'me-dashboard': '/dashboard',
  'me-keys': '/keys',
  'me-usage': '/usage',
  'me-profile': '/profile',
  'team-overview': '/team',
  'team-members': '/team/members',
  'team-keys': '/team/keys',
  'team-logs': '/team/logs',
  'team-pools': '/team/pools',
  'admin-overview': '/admin',
  'admin-teams': '/admin/teams',
  'admin-users': '/admin/users',
  'admin-keys': '/admin/keys',
  'admin-accounts': '/admin/accounts',
  'admin-groups': '/admin/groups',
  'admin-proxies': '/admin/proxies',
  'admin-settings': '/admin/settings',
  'admin-logs': '/admin/logs',
};

const PATH_TO_ROUTE: Record<string, string> = Object.fromEntries(
  Object.entries(ROUTE_TO_PATH).map(([r, p]) => [p, r]),
);

const PUBLIC_ROUTES = new Set(['status', 'login', 'register']);

function resolveRouteFromLocation(): string {
  const hash = window.location.hash.replace(/^#\/?/, '');
  if (hash && ROUTE_TO_PATH[hash]) {
    window.history.replaceState(null, '', ROUTE_TO_PATH[hash]);
    return hash;
  }
  const cleanPath = window.location.pathname.replace(/\/+$/, '') || '/';
  if (cleanPath === '/status') return 'status';
  return PATH_TO_ROUTE[cleanPath] || 'status';
}

function AppContent() {
  const qc = useQueryClient();
  const [route, setRoute] = useState<string>(() => resolveRouteFromLocation());
  const routeRef = useRef(route);
  routeRef.current = route;

  const [locale, setLocale] = useState<Locale>('zh-CN');
  const [dark, setDark] = useState<boolean>(() => {
    try {
      return localStorage.getItem('apicloud_theme_v1') === 'dark';
    } catch {
      return false;
    }
  });
  const [codexModal, setCodexModal] = useState<{ open: boolean; keyHint?: string }>({ open: false });

  useEffect(() => {
    try {
      localStorage.setItem('apicloud_locale_v1', locale);
    } catch {
      // ignore
    }
  }, [locale]);

  useEffect(() => {
    const onPopState = () => setRoute(resolveRouteFromLocation());
    window.addEventListener('popstate', onPopState);
    return () => window.removeEventListener('popstate', onPopState);
  }, []);

  useEffect(() => {
    document.documentElement.classList.toggle('dark', dark);
    try {
      localStorage.setItem('apicloud_theme_v1', dark ? 'dark' : 'light');
    } catch {
      // ignore
    }
  }, [dark]);

  const navigate = useCallback((next: string) => {
    const targetPath = ROUTE_TO_PATH[next] ?? '/';
    setRoute(next);
    if (window.location.pathname !== targetPath || window.location.hash) {
      window.history.pushState(null, '', targetPath);
    }
  }, []);

  const hasToken = Boolean(getStoredToken());

  // Global 401 handler: immediately clears auth cache & stops polling storms
  useEffect(() => {
    registerUnauthorizedHandler(() => {
      clearPrivateSnapshots();
      void qc.cancelQueries({
        predicate: (q) => q.queryKey[0] !== 'channel-monitor',
      });
      qc.setQueryData(['auth-me'], null);
      qc.removeQueries({
        predicate: (q) => q.queryKey[0] !== 'channel-monitor' && q.queryKey[0] !== 'auth-me',
      });
      if (!PUBLIC_ROUTES.has(routeRef.current)) {
        window.history.replaceState(null, '', '/login');
        setRoute('login');
      }
    });
    return () => registerUnauthorizedHandler(null);
  }, [qc]);

  const {
    data: user = null,
    isLoading: authLoading,
    isError: authError,
    error: authErrObj,
    refetch: refetchMe,
  } = useQuery<UserProfile | null>({
    queryKey: ['auth-me'],
    queryFn: async () => {
      if (!getStoredToken()) return null;
      try {
        const profile = await apiFetch<UserProfile>('/api/v1/auth/me');
        saveMatchingAuthSnapshot(profile);
        return profile;
      } catch (err) {
        // Only invalidate session on explicit auth 401 codes; transient 5xx/network errors must NOT log the user out (F-020).
        if (isSessionInvalidError(err)) {
          setStoredToken(null);
          clearPrivateSnapshots();
          qc.setQueryData(['auth-me'], null);
          return null;
        }
        throw err;
      }
    },
    enabled: hasToken,
    // Evaluate dynamically so clearing token/snapshots on logout never resurrects stale user state
    initialData: () => loadMatchingAuthSnapshot()?.data,
    // Always treat cached auth snapshot as stale (ts = 0) so fresh session validation runs immediately
    initialDataUpdatedAt: () => (loadMatchingAuthSnapshot() ? 0 : undefined),
    staleTime: 30_000,
  });

  // Boot-time parallel prefetch: start target route JS chunk + API in parallel with /api/v1/auth/me
  const bootedRef = useRef(false);
  useEffect(() => {
    if (bootedRef.current) return;
    bootedRef.current = true;
    prefetchRouteData(qc, route, loadMatchingAuthSnapshot()?.data ?? null);
  }, [qc, route]);

  const handlePrefetch = useCallback(
    (targetRoute: string) => {
      prefetchRouteData(qc, targetRoute, user);
    },
    [qc, user],
  );

  const handleAuthSuccess = (profile: UserProfile) => {
    // Clear any previous user's private snapshots & query cache before switching account (F-021).
    clearPrivateSnapshots();
    void qc.cancelQueries({
      predicate: (q) => q.queryKey[0] !== 'channel-monitor' && q.queryKey[0] !== 'public-settings',
    });
    qc.removeQueries({
      predicate: (q) =>
        q.queryKey[0] !== 'channel-monitor' &&
        q.queryKey[0] !== 'public-settings' &&
        q.queryKey[0] !== 'auth-me',
    });
    saveMatchingAuthSnapshot(profile);
    qc.setQueryData(['auth-me'], profile);
    if (profile.role === 'admin') {
      prefetchRouteData(qc, 'admin-overview', profile);
      navigate('admin-overview');
    } else if (!profile.team || profile.team.join_status !== 'active') {
      navigate('onboarding');
    } else {
      prefetchRouteData(qc, 'me-dashboard', profile);
      navigate('me-dashboard');
    }
  };

  const handleLogout = () => {
    setStoredToken(null);
    clearPrivateSnapshots();
    void qc.cancelQueries({
      predicate: (q) => q.queryKey[0] !== 'channel-monitor',
    });
    qc.setQueryData(['auth-me'], null);
    qc.removeQueries({
      predicate: (q) => q.queryKey[0] !== 'channel-monitor' && q.queryKey[0] !== 'auth-me',
    });
    navigate('status');
  };

  const i18nValue = useMemo(
    () => ({ locale, setLocale, t: (k: Parameters<typeof translate>[1]) => translate(locale, k) }),
    [locale],
  );

  const needsTeamOnboarding =
    Boolean(user) &&
    user!.role !== 'admin' &&
    (!user!.team || user!.team.join_status !== 'active');

  const renderPage = () => {
    if (route === 'status') return <StatusPage />;
    if (route === 'login') {
      return <LoginPage onSuccess={handleAuthSuccess} onGoRegister={() => navigate('register')} />;
    }
    if (route === 'register') {
      return <RegisterPage onSuccess={handleAuthSuccess} onGoLogin={() => navigate('login')} />;
    }

    if (!user) {
      if (hasToken && authLoading) {
        return <PageSkeleton cards={4} rows={4} />;
      }
      if (hasToken && authError) {
        return (
          <div className="g-card p-8 max-w-lg mx-auto mt-10 flex flex-col items-center text-center gap-3">
            <div className="text-[16px] font-semibold text-[var(--text-primary)]">
              会话校验暂时不可用
            </div>
            <div className="text-[13px] text-[var(--text-secondary)]">
              {authErrObj instanceof Error ? authErrObj.message : '服务端暂时无响应，您的登录态已保留。'}
            </div>
            <div className="flex items-center gap-2 pt-2">
              <button
                type="button"
                onClick={() => void refetchMe()}
                className="g-btn-primary px-4 py-1.5 text-[13px] cursor-pointer"
              >
                重试验证
              </button>
              <button
                type="button"
                onClick={() => {
                  handleLogout();
                  navigate('login');
                }}
                className="g-btn-outline px-4 py-1.5 text-[13px] cursor-pointer"
              >
                退出重新登录
              </button>
            </div>
          </div>
        );
      }
      return <LoginPage onSuccess={handleAuthSuccess} onGoRegister={() => navigate('register')} />;
    }

    if ((route === 'onboarding' && needsTeamOnboarding) || (needsTeamOnboarding && route === 'me-keys')) {
      return (
        <OnboardingTeamPage
          user={user}
          onJoined={async (updatedProfile) => {
            if (updatedProfile) {
              saveMatchingAuthSnapshot(updatedProfile);
              qc.setQueryData(['auth-me'], updatedProfile);
              if (updatedProfile.team?.join_status === 'active') {
                navigate('me-dashboard');
                return;
              }
            }
            const refreshed = await refetchMe();
            if (refreshed.data?.team?.join_status === 'active') {
              navigate('me-dashboard');
            }
          }}
        />
      );
    }

    // Member workspace
    if (route === 'me-dashboard' || route === 'onboarding') {
      return (
        <MemberDashboardPage
          onOpenCodexGuide={() => setCodexModal({ open: true })}
          onGoKeys={() => navigate(needsTeamOnboarding ? 'onboarding' : 'me-keys')}
        />
      );
    }
    if (route === 'me-keys' || route === 'key-lookup') {
      return (
        <MemberKeysPage
          user={user}
          onOpenCodexGuide={(keyHint) => setCodexModal({ open: true, keyHint })}
        />
      );
    }
    if (route === 'me-usage') return <MemberUsageErrorsPage />;
    if (route === 'me-profile') return <ProfilePage user={user} />;

    // Team TL Read-Only views
    if (route.startsWith('team-') && user.team && (user.team.team_role === 'tl' || user.role === 'admin')) {
      const tab = route.replace('team-', '') as 'overview' | 'members' | 'keys' | 'logs' | 'pools';
      return <TeamPortalPage teamId={user.team.team_id} tab={tab} />;
    }

    // Admin views
    if (user.role === 'admin') {
      if (route === 'admin-overview') return <AdminOverviewPage onGoSettings={() => navigate('admin-settings')} />;
      if (route === 'admin-teams') return <AdminTeamsUsersPage mode="teams" />;
      if (route === 'admin-users') return <AdminTeamsUsersPage mode="users" />;
      if (route === 'admin-keys') return <AdminKeysGroupsProxiesPage mode="keys" />;
      if (route === 'admin-groups') return <AdminKeysGroupsProxiesPage mode="groups" />;
      if (route === 'admin-proxies') return <AdminKeysGroupsProxiesPage mode="proxies" />;
      if (route === 'admin-accounts') return <AdminAccountsPage />;
      if (route === 'admin-settings') return <AdminSettingsLogsPage mode="settings" />;
      if (route === 'admin-logs') return <AdminSettingsLogsPage mode="logs" />;
    }

    return <StatusPage />;
  };

  // Sync address bar URL when an unauthenticated or unauthorized user visits protected routes
  useEffect(() => {
    if (!user) {
      if (!hasToken && !PUBLIC_ROUTES.has(route)) {
        window.history.replaceState(null, '', '/login');
        setRoute('login');
      }
      return;
    }
    const isAdminRoute = route.startsWith('admin-');
    const isTeamRoute = route.startsWith('team-');
    const canAdmin = user.role === 'admin';
    const canTeam = Boolean(user.team && (user.team.team_role === 'tl' || user.role === 'admin'));
    if ((isAdminRoute && !canAdmin) || (isTeamRoute && !canTeam)) {
      window.history.replaceState(null, '', '/');
      setRoute('status');
    }
  }, [hasToken, route, user]);

  return (
    <I18nContext.Provider value={i18nValue}>
      <AppShell
        user={user}
        route={route}
        onNavigate={navigate}
        onPrefetch={handlePrefetch}
        onLogout={handleLogout}
        dark={dark}
        onToggleDark={() => setDark((d) => !d)}
      >
        <PageErrorBoundary resetKey={route}>
          <Suspense fallback={<PageSkeleton cards={4} rows={4} />}>{renderPage()}</Suspense>
        </PageErrorBoundary>
      </AppShell>
      <CodexConfigModal
        open={codexModal.open}
        keyHint={codexModal.keyHint}
        onClose={() => setCodexModal({ open: false })}
      />
    </I18nContext.Provider>
  );
}

export function App() {
  return (
    <QueryClientProvider client={queryClient}>
      <ToastProvider>
        <AppContent />
      </ToastProvider>
    </QueryClientProvider>
  );
}

export default App;
