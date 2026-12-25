import { useEffect, useMemo, useState } from 'react';
import { QueryClient, QueryClientProvider, useQuery, useQueryClient } from '@tanstack/react-query';
import { apiFetch, getStoredToken, setStoredToken } from './api/client';
import { CodexConfigModal } from './components/CodexConfigModal';
import { ToastProvider } from './components/ToastProvider';
import { I18nContext, translate, type Locale } from './i18n';
import { AppShell } from './layouts/AppShell';
import { AdminAccountsPage } from './pages/AdminAccountsPage';
import { AdminKeysGroupsProxiesPage } from './pages/AdminKeysGroupsProxiesPage';
import { AdminOverviewPage } from './pages/AdminOverviewPage';
import { AdminSettingsLogsPage } from './pages/AdminSettingsLogsPage';
import { AdminTeamsUsersPage } from './pages/AdminTeamsUsersPage';
import { LoginPage } from './pages/LoginPage';
import { MemberDashboardPage } from './pages/MemberDashboardPage';
import { MemberKeysPage } from './pages/MemberKeysPage';
import { MemberUsageErrorsPage } from './pages/MemberUsageErrorsPage';
import { OnboardingTeamPage } from './pages/OnboardingTeamPage';
import { ProfilePage } from './pages/ProfilePage';
import { RegisterPage } from './pages/RegisterPage';
import { StatusPage } from './pages/StatusPage';
import { TeamPortalPage } from './pages/TeamPortalPage';
import type { UserProfile } from './types';

const queryClient = new QueryClient({
  defaultOptions: {
    queries: {
      staleTime: 15_000,
      refetchOnWindowFocus: false,
      retry: 1,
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
  const [locale, setLocale] = useState<Locale>(() => {
    try {
      const saved = localStorage.getItem('apicloud_locale_v1');
      if (saved === 'en-US' || saved === 'zh-CN') return saved;
    } catch {
      // ignore
    }
    return 'zh-CN';
  });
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

  const navigate = (next: string) => {
    const targetPath = ROUTE_TO_PATH[next] ?? '/';
    setRoute(next);
    if (window.location.pathname !== targetPath || window.location.hash) {
      window.history.pushState(null, '', targetPath);
    }
  };

  const hasToken = Boolean(getStoredToken());
  const { data: user = null, isLoading: authLoading, refetch: refetchMe } = useQuery<UserProfile | null>({
    queryKey: ['auth-me'],
    queryFn: async () => {
      if (!getStoredToken()) return null;
      try {
        return await apiFetch<UserProfile>('/api/v1/auth/me');
      } catch {
        setStoredToken(null);
        qc.setQueryData(['auth-me'], null);
        return null;
      }
    },
    enabled: hasToken,
  });

  const handleAuthSuccess = (profile: UserProfile) => {
    qc.setQueryData(['auth-me'], profile);
    if (profile.role === 'admin') {
      navigate('admin-overview');
    } else if (!profile.team || profile.team.join_status !== 'active') {
      navigate('onboarding');
    } else {
      navigate('me-dashboard');
    }
  };

  const handleLogout = () => {
    setStoredToken(null);
    qc.clear();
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
        return (
          <div className="flex flex-col items-center justify-center min-h-[55vh] gap-3">
            <img src="/favicon.svg" alt="APICloud" className="w-10 h-10 rounded-xl animate-pulse" />
            <div className="text-[13px] text-[var(--text-secondary)]">正在加载工作台…</div>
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

  // Sync address bar URL back to `/` when an unauthorized role navigates directly to `/admin/*` or `/team/*`
  useEffect(() => {
    if (!user) return;
    const isAdminRoute = route.startsWith('admin-');
    const isTeamRoute = route.startsWith('team-');
    const canAdmin = user.role === 'admin';
    const canTeam = Boolean(user.team && (user.team.team_role === 'tl' || user.role === 'admin'));
    if ((isAdminRoute && !canAdmin) || (isTeamRoute && !canTeam)) {
      window.history.replaceState(null, '', '/');
      setRoute('status');
    }
  }, [route, user]);

  return (
    <I18nContext.Provider value={i18nValue}>
      <AppShell
        user={user}
        route={route}
        onNavigate={navigate}
        onLogout={handleLogout}
        dark={dark}
        onToggleDark={() => setDark((d) => !d)}
      >
        {renderPage()}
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
