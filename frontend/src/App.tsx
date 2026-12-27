import {
  Component,
  lazy,
  Suspense,
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
  type ErrorInfo,
  type ReactNode,
} from 'react';
import { QueryClient, QueryClientProvider, useQuery, useQueryClient } from '@tanstack/react-query';
import {
  apiFetch,
  clearPrivateSnapshots,
  getStoredToken,
  isSessionInvalidError,
  loadMatchingAuthSnapshot,
  registerPermissionChangedHandler,
  registerUnauthorizedHandler,
  saveMatchingAuthSnapshot,
  setStoredToken,
  shouldRetryQuery,
  TOKEN_STORAGE_KEY,
} from './api/client';
import { PageSkeleton, type SkeletonVariant } from './components/PageSkeleton';
import { ToastProvider } from './components/ToastProvider';
import { I18nContext, loadStoredLocale, persistLocale, translate, type Locale } from './i18n';
import { AppShell } from './layouts/AppShell';
import type { UserProfile } from './types';
import { abortAllPrefetches, pageLoaders, prefetchRouteData } from './utils/prefetch';

export const modalLoaders = {
  codexConfig: () => import('./components/CodexConfigModal'),
};

const CodexConfigModal = lazy(() =>
  modalLoaders.codexConfig().then((m) => ({ default: m.CodexConfigModal })),
);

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

function isChunkLoadError(err: Error | null): boolean {
  if (!err) return false;
  const msg = `${err.name} ${err.message}`.toLowerCase();
  return (
    msg.includes('chunkloaderror') ||
    msg.includes('failed to fetch dynamically imported module') ||
    msg.includes('importing a module script failed') ||
    msg.includes('loading chunk')
  );
}

class PageErrorBoundary extends Component<
  { children: ReactNode; resetKey?: string; fullScreen?: boolean },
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
      const chunkErr = isChunkLoadError(this.state.error);
      return (
        <div
          className={`g-card p-8 max-w-lg mx-auto ${this.props.fullScreen ? 'mt-20' : 'mt-10'} flex flex-col items-center text-center gap-3`}
        >
          <div className="text-[16px] font-semibold text-[var(--text-primary)]">
            {chunkErr ? '检测到应用已发布新版本' : '页面渲染遇到意外错误'}
          </div>
          <div className="text-[13px] text-[var(--text-secondary)]">
            {chunkErr
              ? '当前页面资源已更新，请刷新浏览器以加载最新前端资源。'
              : this.state.error.message || '请尝试重试或刷新页面。'}
          </div>
          <div className="flex items-center gap-2 pt-2">
            {!chunkErr && (
              <button
                type="button"
                onClick={() => this.setState({ error: null })}
                className="g-btn-outline px-4 py-1.5 text-[13px] cursor-pointer"
              >
                重试当前页
              </button>
            )}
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

class ModalErrorBoundary extends Component<
  { children: ReactNode; onClose: () => void },
  { error: Error | null }
> {
  state: { error: Error | null } = { error: null };

  static getDerivedStateFromError(error: Error) {
    return { error };
  }

  componentDidCatch(error: Error, info: ErrorInfo) {
    console.error('ModalErrorBoundary caught modal render/load error:', error, info);
  }

  render() {
    if (this.state.error) {
      const chunkErr = isChunkLoadError(this.state.error);
      return (
        <div
          role="dialog"
          aria-modal="true"
          aria-label="接入配置弹窗加载失败"
          className="fixed inset-0 z-50 flex items-center justify-center bg-black/50 p-4"
        >
          <div className="g-card p-6 max-w-md w-full flex flex-col items-center text-center gap-3">
            <div className="text-[16px] font-semibold text-[var(--text-primary)]">
              {chunkErr ? '检测到应用已发布新版本' : '加载接入配置弹窗失败'}
            </div>
            <div className="text-[13px] text-[var(--text-secondary)]">
              {chunkErr
                ? '弹窗资源已更新，请刷新浏览器加载最新资源（当前页面内容已保留）。'
                : this.state.error.message || '请关闭弹窗后重试，或刷新页面。'}
            </div>
            <div className="flex items-center gap-2 pt-2">
              <button
                type="button"
                onClick={() => {
                  this.setState({ error: null });
                  this.props.onClose();
                }}
                className="g-btn-outline px-4 py-1.5 text-[13px] cursor-pointer"
              >
                关闭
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

const PUBLIC_ROUTES = new Set(['status', 'login', 'register', 'not-found']);

function resolveRouteFromLocation(): string {
  const hash = window.location.hash.replace(/^#\/?/, '').replace(/\/+$/, '');
  if (hash) {
    if (ROUTE_TO_PATH[hash]) {
      window.history.replaceState(null, '', ROUTE_TO_PATH[hash]);
      return hash;
    }
    const hashAsPath = `/${hash}`;
    if (PATH_TO_ROUTE[hashAsPath]) {
      window.history.replaceState(null, '', hashAsPath);
      return PATH_TO_ROUTE[hashAsPath];
    }
  }
  const cleanPath = window.location.pathname.replace(/\/+$/, '') || '/';
  if (cleanPath === '/status') return 'status';
  return PATH_TO_ROUTE[cleanPath] || 'not-found';
}

function readSafeRedirectParam(): string | null {
  try {
    const params = new URLSearchParams(window.location.search);
    const raw = params.get('redirect');
    if (!raw || !raw.startsWith('/') || raw.startsWith('//')) return null;
    const clean = raw.split('?')[0].replace(/\/+$/, '') || '/';
    if (clean === '/login' || clean === '/register') return null;
    return PATH_TO_ROUTE[clean] ? raw : null;
  } catch {
    return null;
  }
}

function getSkeletonVariant(route: string): SkeletonVariant {
  if (route === 'login' || route === 'register' || route === 'onboarding') return 'auth';
  if (route === 'me-profile' || route === 'admin-settings') return 'form';
  if (
    route === 'me-keys' ||
    route === 'me-usage' ||
    route === 'team-members' ||
    route === 'team-keys' ||
    route === 'team-logs' ||
    route === 'team-pools' ||
    route === 'admin-teams' ||
    route === 'admin-users' ||
    route === 'admin-keys' ||
    route === 'admin-accounts' ||
    route === 'admin-groups' ||
    route === 'admin-proxies' ||
    route === 'admin-logs'
  ) {
    return 'table';
  }
  return 'dashboard';
}

function resolveInitialDark(): boolean {
  try {
    const stored = localStorage.getItem('apicloud_theme_v1');
    if (stored === 'dark') return true;
    if (stored === 'light') return false;
    return typeof window !== 'undefined' && window.matchMedia?.('(prefers-color-scheme: dark)').matches;
  } catch {
    return false;
  }
}

function AppContent() {
  const qc = useQueryClient();
  const [route, setRoute] = useState<string>(() => resolveRouteFromLocation());
  const routeRef = useRef(route);
  routeRef.current = route;

  const [locale, setLocale] = useState<Locale>(() => loadStoredLocale());
  const [dark, setDark] = useState<boolean>(() => resolveInitialDark());
  const [codexModal, setCodexModal] = useState<{ open: boolean; keyHint?: string }>({ open: false });
  const [hasToken, setHasToken] = useState<boolean>(() => Boolean(getStoredToken()));

  useEffect(() => {
    persistLocale(locale);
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

  const navigate = useCallback((next: string, options?: { replace?: boolean }) => {
    const targetPath = ROUTE_TO_PATH[next] ?? '/';
    setRoute(next);
    if (window.location.pathname !== targetPath || window.location.hash || window.location.search) {
      if (options?.replace) {
        window.history.replaceState(null, '', targetPath);
      } else {
        window.history.pushState(null, '', targetPath);
      }
    }
  }, []);

  const clearPrivateSessionCache = useCallback(() => {
    abortAllPrefetches();
    setCodexModal((prev) => (prev.open ? { open: false } : prev));
    clearPrivateSnapshots();
    void qc.cancelQueries({
      predicate: (q) => q.queryKey[0] !== 'channel-monitor' && q.queryKey[0] !== 'public-settings',
    });
    qc.setQueryData(['auth-me'], null);
    qc.removeQueries({
      predicate: (q) =>
        q.queryKey[0] !== 'channel-monitor' &&
        q.queryKey[0] !== 'public-settings' &&
        q.queryKey[0] !== 'auth-me',
    });
  }, [qc]);

  const redirectToLoginPreservingTarget = useCallback(() => {
    const curPath = window.location.pathname + window.location.search;
    const isSafeTarget =
      curPath.startsWith('/') &&
      !curPath.startsWith('//') &&
      curPath !== '/login' &&
      curPath !== '/register' &&
      curPath !== '/';
    const loginUrl = isSafeTarget ? `/login?redirect=${encodeURIComponent(curPath)}` : '/login';
    window.history.replaceState(null, '', loginUrl);
    setRoute('login');
  }, []);

  // Global 401/403-inactive handler: immediately clears auth cache, closes plaintext modal & stops polling storms
  useEffect(() => {
    registerUnauthorizedHandler(() => {
      setHasToken(false);
      clearPrivateSessionCache();
      if (!PUBLIC_ROUTES.has(routeRef.current)) {
        redirectToLoginPreservingTarget();
      }
    });
    return () => registerUnauthorizedHandler(null);
  }, [clearPrivateSessionCache, redirectToLoginPreservingTarget]);

  // Global 403 permission-changed handler: re-validate auth-me so demoted/removed users stop polling 403
  useEffect(() => {
    registerPermissionChangedHandler(() => {
      if (getStoredToken()) {
        void qc.invalidateQueries({ queryKey: ['auth-me'] });
      }
    });
    return () => registerPermissionChangedHandler(null);
  }, [qc]);

  // Cross-tab auth synchronization via storage event (R2-077, FE-10)
  useEffect(() => {
    const onStorage = (e: StorageEvent) => {
      if (e.key !== null && e.key !== TOKEN_STORAGE_KEY) return;
      const nextToken = getStoredToken();
      setHasToken(Boolean(nextToken));
      clearPrivateSessionCache();
      if (!nextToken) {
        if (!PUBLIC_ROUTES.has(routeRef.current)) {
          redirectToLoginPreservingTarget();
        }
      } else {
        void qc.invalidateQueries({ queryKey: ['auth-me'] });
      }
    };
    window.addEventListener('storage', onStorage);
    return () => window.removeEventListener('storage', onStorage);
  }, [clearPrivateSessionCache, qc, redirectToLoginPreservingTarget]);

  const {
    data: user = null,
    isLoading: authLoading,
    isFetching: authFetching,
    isError: authError,
    error: authErrObj,
    refetch: refetchMe,
  } = useQuery<UserProfile | null>({
    queryKey: ['auth-me'],
    queryFn: async ({ signal }) => {
      const reqToken = getStoredToken();
      if (!reqToken) return null;
      try {
        const profile = await apiFetch<UserProfile>('/api/v1/auth/me', { signal });
        // Guard against race where another login/logout replaced the token while this request was in-flight (R2-075)
        if (getStoredToken() !== reqToken) {
          return qc.getQueryData<UserProfile | null>(['auth-me']) ?? null;
        }
        saveMatchingAuthSnapshot(profile, reqToken);
        return profile;
      } catch (err) {
        if (getStoredToken() !== reqToken) {
          return qc.getQueryData<UserProfile | null>(['auth-me']) ?? null;
        }
        // Only invalidate session on explicit auth 401/403 codes; transient 5xx/network errors must NOT log the user out.
        if (isSessionInvalidError(err)) {
          setStoredToken(null);
          setHasToken(false);
          clearPrivateSessionCache();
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

  // Post-auth cold-start prefetch when initial snapshot was absent (R2-171)
  const postAuthPrefetchedRef = useRef<string | null>(null);
  useEffect(() => {
    if (!user) {
      postAuthPrefetchedRef.current = null;
      return;
    }
    const key = `${user.id}:${route}`;
    if (postAuthPrefetchedRef.current === key) return;
    postAuthPrefetchedRef.current = key;
    prefetchRouteData(qc, route, user);
  }, [qc, route, user]);

  const handlePrefetch = useCallback(
    (targetRoute: string) => {
      prefetchRouteData(qc, targetRoute, user);
    },
    [qc, user],
  );

  const handleAuthSuccess = (profile: UserProfile) => {
    const activeToken = getStoredToken();
    abortAllPrefetches();
    setHasToken(Boolean(activeToken));
    setCodexModal((prev) => (prev.open ? { open: false } : prev));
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
    saveMatchingAuthSnapshot(profile, activeToken);
    qc.setQueryData(['auth-me'], profile);

    const pendingRedirect = readSafeRedirectParam();
    if (profile.role !== 'admin' && (!profile.team || profile.team.join_status !== 'active')) {
      navigate('onboarding', { replace: true });
      return;
    }
    if (pendingRedirect) {
      const cleanPath = pendingRedirect.split('?')[0].replace(/\/+$/, '') || '/';
      const targetRoute = PATH_TO_ROUTE[cleanPath];
      const allowed =
        targetRoute &&
        (!targetRoute.startsWith('admin-') || profile.role === 'admin') &&
        (!targetRoute.startsWith('team-') ||
          Boolean(
            profile.team &&
              profile.team.join_status === 'active' &&
              (profile.team.team_role === 'tl' || profile.role === 'admin'),
          ));
      if (allowed) {
        window.history.replaceState(null, '', pendingRedirect);
        setRoute(targetRoute);
        prefetchRouteData(qc, targetRoute, profile);
        return;
      }
    }

    if (profile.role === 'admin') {
      prefetchRouteData(qc, 'admin-overview', profile);
      navigate('admin-overview', { replace: true });
    } else {
      navigate('me-dashboard', { replace: true });
    }
  };

  const handleLogout = (targetRoute: 'status' | 'login' = 'status') => {
    // Best-effort server-side session revocation (bumps token_version, R2-015)
    if (getStoredToken()) {
      void apiFetch('/api/v1/auth/logout', { method: 'POST' }).catch(() => {});
    }
    setStoredToken(null);
    setHasToken(false);
    clearPrivateSessionCache();
    navigate(targetRoute, { replace: true });
  };

  const i18nValue = useMemo(
    () => ({ locale, setLocale, t: (k: Parameters<typeof translate>[1]) => translate(locale, k) }),
    [locale],
  );

  const needsTeamOnboarding =
    Boolean(user) &&
    user!.role !== 'admin' &&
    (!user!.team || user!.team.join_status !== 'active');

  const canAccessTeamPortal = Boolean(
    user?.team &&
      user.team.join_status === 'active' &&
      (user.team.team_role === 'tl' || user.role === 'admin'),
  );

  // Synchronize URL and prevent stale route/URL mismatch (R2-096, R2-163)
  useEffect(() => {
    if (!user) {
      if (!hasToken && !PUBLIC_ROUTES.has(route)) {
        redirectToLoginPreservingTarget();
      }
      return;
    }

    // Redirect already-authenticated users away from login/register
    if (route === 'login' || route === 'register') {
      const dest =
        user.role === 'admin'
          ? 'admin-overview'
          : needsTeamOnboarding
            ? 'onboarding'
            : 'me-dashboard';
      navigate(dest, { replace: true });
      return;
    }

    // Keep onboarding & me-keys URLs synchronized
    if (needsTeamOnboarding && route === 'me-keys') {
      navigate('onboarding', { replace: true });
      return;
    }
    if (!needsTeamOnboarding && route === 'onboarding') {
      navigate(user.role === 'admin' ? 'admin-overview' : 'me-dashboard', { replace: true });
      return;
    }

    const isAdminRoute = route.startsWith('admin-');
    const isTeamRoute = route.startsWith('team-');
    if ((isAdminRoute && user.role !== 'admin') || (isTeamRoute && !canAccessTeamPortal)) {
      navigate('status', { replace: true });
    }
  }, [canAccessTeamPortal, hasToken, navigate, needsTeamOnboarding, redirectToLoginPreservingTarget, route, user]);

  const renderPage = () => {
    if (route === 'not-found') {
      return (
        <div className="g-card p-8 max-w-lg mx-auto mt-10 flex flex-col items-center text-center gap-3">
          <div className="font-mono-num text-[32px] font-semibold text-[var(--text-tertiary)]">404</div>
          <div className="text-[16px] font-semibold text-[var(--text-primary)]">未找到请求的页面</div>
          <div className="text-[13px] text-[var(--text-secondary)]">
            路径 <code className="font-mono-num">{window.location.pathname}</code> 不存在或已迁移。
          </div>
          <div className="pt-2">
            <button
              type="button"
              onClick={() => navigate('status', { replace: true })}
              className="g-btn-primary px-4 py-1.5 text-[13px] cursor-pointer"
            >
              返回首页
            </button>
          </div>
        </div>
      );
    }
    if (route === 'status') return <StatusPage />;
    if (route === 'login') {
      return <LoginPage onSuccess={handleAuthSuccess} onGoRegister={() => navigate('register')} />;
    }
    if (route === 'register') {
      return <RegisterPage onSuccess={handleAuthSuccess} onGoLogin={() => navigate('login')} />;
    }

    if (!user) {
      if (hasToken && (authLoading || authFetching)) {
        return <PageSkeleton variant={getSkeletonVariant(route)} />;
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
                onClick={() => handleLogout('login')}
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
          onCheckApproval={async () => {
            const reqToken = getStoredToken();
            if (!reqToken) return;
            const refreshed = await refetchMe();
            if (getStoredToken() !== reqToken) return;
            if (refreshed.data?.team?.join_status === 'active') {
              await Promise.all([
                qc.invalidateQueries({ queryKey: ['member-groups'] }),
                qc.invalidateQueries({ queryKey: ['member-dashboard'] }),
                qc.invalidateQueries({ queryKey: ['member-keys'] }),
                qc.invalidateQueries({ queryKey: ['joinable-teams'] }),
              ]);
              if (
                getStoredToken() === reqToken &&
                (routeRef.current === 'onboarding' || routeRef.current === 'me-keys')
              ) {
                navigate('me-dashboard', { replace: true });
              }
            }
          }}
          onJoined={async (updatedProfile, reqToken) => {
            const expectedToken = reqToken !== undefined ? reqToken : getStoredToken();
            if (!expectedToken || getStoredToken() !== expectedToken) return;
            await Promise.all([
              qc.invalidateQueries({ queryKey: ['member-groups'] }),
              qc.invalidateQueries({ queryKey: ['member-dashboard'] }),
              qc.invalidateQueries({ queryKey: ['member-keys'] }),
              qc.invalidateQueries({ queryKey: ['joinable-teams'] }),
            ]);
            if (getStoredToken() !== expectedToken) return;
            if (updatedProfile) {
              saveMatchingAuthSnapshot(updatedProfile, expectedToken);
              qc.setQueryData(['auth-me'], updatedProfile);
              if (updatedProfile.team?.join_status === 'active') {
                if (routeRef.current === 'onboarding' || routeRef.current === 'me-keys') {
                  navigate('me-dashboard', { replace: true });
                }
                return;
              }
            }
            const refreshed = await refetchMe();
            if (
              getStoredToken() === expectedToken &&
              refreshed.data?.team?.join_status === 'active' &&
              (routeRef.current === 'onboarding' || routeRef.current === 'me-keys')
            ) {
              navigate('me-dashboard', { replace: true });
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
          onGoOnboarding={() => navigate('onboarding')}
        />
      );
    }
    if (route === 'me-keys') {
      return (
        <MemberKeysPage
          user={user}
          onOpenCodexGuide={(keyHint) => setCodexModal({ open: true, keyHint })}
        />
      );
    }
    if (route === 'me-usage') return <MemberUsageErrorsPage />;
    if (route === 'me-profile') {
      return <ProfilePage user={user} onGoOnboarding={() => navigate('onboarding', { replace: true })} />;
    }

    // Team TL Read-Only views (requires active join_status, R2-092)
    if (route.startsWith('team-') && canAccessTeamPortal && user.team) {
      const tab = route.replace('team-', '') as 'overview' | 'members' | 'keys' | 'logs' | 'pools';
      return <TeamPortalPage key={user.team.team_id} teamId={user.team.team_id} tab={tab} />;
    }

    // Admin views (key={mode} resets modal/dialog state on cross-mode navigation, R2-163/R2-172)
    if (user.role === 'admin') {
      if (route === 'admin-overview') {
        return <AdminOverviewPage onNavigate={(r) => navigate(r)} />;
      }
      if (route === 'admin-teams') return <AdminTeamsUsersPage key="teams" mode="teams" />;
      if (route === 'admin-users') return <AdminTeamsUsersPage key="users" mode="users" />;
      if (route === 'admin-keys') return <AdminKeysGroupsProxiesPage key="keys" mode="keys" />;
      if (route === 'admin-groups') return <AdminKeysGroupsProxiesPage key="groups" mode="groups" />;
      if (route === 'admin-proxies') return <AdminKeysGroupsProxiesPage key="proxies" mode="proxies" />;
      if (route === 'admin-accounts') {
        return <AdminAccountsPage onGoSettings={() => navigate('admin-settings')} />;
      }
      if (route === 'admin-settings') return <AdminSettingsLogsPage key="settings" mode="settings" />;
      if (route === 'admin-logs') return <AdminSettingsLogsPage key="logs" mode="logs" />;
    }

    return <StatusPage />;
  };

  return (
    <I18nContext.Provider value={i18nValue}>
      <AppShell
        user={user}
        route={route}
        onNavigate={(r) => navigate(r)}
        onPrefetch={handlePrefetch}
        onLogout={() => handleLogout('status')}
        dark={dark}
        onToggleDark={() => setDark((d) => !d)}
      >
        <PageErrorBoundary resetKey={route}>
          <Suspense fallback={<PageSkeleton variant={getSkeletonVariant(route)} />}>
            {renderPage()}
          </Suspense>
        </PageErrorBoundary>
      </AppShell>
      {codexModal.open && (
        <ModalErrorBoundary onClose={() => setCodexModal({ open: false })}>
          <Suspense fallback={null}>
            <CodexConfigModal
              open={codexModal.open}
              keyHint={codexModal.keyHint}
              onClose={() => setCodexModal({ open: false })}
            />
          </Suspense>
        </ModalErrorBoundary>
      )}
    </I18nContext.Provider>
  );
}

export function App() {
  return (
    <PageErrorBoundary fullScreen>
      <QueryClientProvider client={queryClient}>
        <ToastProvider>
          <AppContent />
        </ToastProvider>
      </QueryClientProvider>
    </PageErrorBoundary>
  );
}

export default App;
